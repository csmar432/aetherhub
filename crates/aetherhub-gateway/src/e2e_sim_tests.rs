//! Real-HTTP/SSE local mock-upstream end-to-end simulation tests.
//!
//! Every test spins up a real `tokio::net::TcpListener` (`127.0.0.1:0`) + `axum::Router`
//! and exercises the production `GatewayService`, `daily_tasks`, `provider::doubao`,
//! `provider::wire`, `proxy_allocator`, and `ZcodeService` code paths end-to-end
//! with zero external network calls and deterministic assertions.

use crate::daily_tasks;
use crate::error::UpstreamKind;
use crate::normalized::{ChatRequest, Delta, Message, Role};
use crate::outbound;
use crate::priority::RoutingPolicy;
use crate::provider::{codearts, doubao, loomy, raccoon, trae, wire, workbuddy};
use crate::proxy_allocator::{
    collect_account_priority_profiles, compute_smart_assignments, AccountValueTier,
};
use crate::service::{GatewayService, SETTING_ROUTING_POLICY};
use aetherhub_accounts::AccountsService;
use aetherhub_chatgpt::ChatGptService;
use aetherhub_core::{ErrorCode, ZcodeAccountId};
use aetherhub_cursor::Cursor;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use aetherhub_store::proxy_nodes::{
    BindingAllocationMode, IpPurityClass, NodeQualityGrade, ProxyNode, ProxyNodeQuality,
    ServiceReachability, SmartAssignOptions,
};
use aetherhub_store::{settings, Db, MemorySecrets, SecretStore};
use aetherhub_zcode::model::{ZcodePlan, ZcodeProvider, ZcodeStatus};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Serialize E2E simulation tests that touch process-global `outbound` state
/// (`strict_proxy_isolation`, global proxy, machine pins) so parallel test runs are 100% deterministic.
fn sim_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn enter_sim_env() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = sim_lock().lock().await;
    {
        let _pm = outbound::TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _mp = outbound::TEST_MACHINE_PIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        outbound::set_strict_proxy_isolation(false);
        outbound::set_outbound_proxy(None);
        outbound::set_account_proxy_map(BTreeMap::new());
        outbound::set_account_machine_pins(HashMap::new());
    }
    guard
}

async fn spawn_mock_server(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn make_gateway_service() -> GatewayService {
    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::new());
    let cursor = Arc::new(Cursor::at("/tmp/definitely-not-a-cursor-dir-e2e-sim"));
    let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
    let chatgpt = Arc::new(ChatGptService::new(db.clone(), secrets.clone()));
    GatewayService::new(db, secrets, cursor, accounts, chatgpt)
}

fn save_pool_provider(
    svc: &GatewayService,
    name: &str,
    base_url: &str,
    api_format: ApiFormat,
    api_key: &str,
    models: Vec<&str>,
) -> KeyProvider {
    key_providers::save(
        &svc.db,
        svc.secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: name.to_string(),
            website: Some(base_url.to_string()),
            base_url: base_url.to_string(),
            api_format,
            auth_field: AuthField::AuthToken,
            api_key: Some(api_key.to_string()),
            models: models.into_iter().map(str::to_string).collect(),
            enabled: Some(true),
        },
    )
    .expect("save pool provider")
}

fn set_provider_base_url(db: &Db, provider_id: &str, base_url: &str) {
    db.with(|conn| {
        conn.execute(
            "UPDATE key_providers SET base_url = ?1 WHERE id = ?2",
            rusqlite::params![base_url, provider_id],
        )?;
        Ok(())
    })
    .expect("update provider base_url");
}

fn parse_query_params(uri: &Uri) -> HashMap<String, String> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

fn make_a_tier_node(id: &str, country: &str, exit_ip: &str) -> ProxyNode {
    ProxyNode {
        id: id.to_string(),
        name: format!("{country}-{id}"),
        url: format!("socks5h://127.0.0.1:19{}", 100 + id.len()),
        region: Some(country.to_string()),
        enabled: true,
        note: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
        source: None,
        clash_proxy_name: None,
        clash_listener_port: None,
        quality: Some(ProxyNodeQuality {
            grade: NodeQualityGrade::A,
            score: 88,
            latency_ms: Some(72),
            exit_ip: Some(exit_ip.to_string()),
            country: Some(country.to_string()),
            colo: None,
            asn: None,
            org: None,
            purity: IpPurityClass::Isp,
            services: ServiceReachability {
                openai: Some(true),
                claude: Some(true),
                google: Some(true),
                cursor: Some(true),
                cn: Some(true),
            },
            geo_risk: "low".to_string(),
            checked_at: "2026-12-24T00:00:00Z".to_string(),
            summary: String::new(),
        }),
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// 1. Doubao full lifecycle: login, multi-account, quota, checkin, models, Work SSE, allocator
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DoubaoMockState {
    passport_hits: AtomicUsize,
    pref_hits: AtomicUsize,
    quota_hits: AtomicUsize,
    chat_page_hits: AtomicUsize,
    brief_list_hits: AtomicUsize,
    launch_hits: AtomicUsize,
    detail_hits: AtomicUsize,
    completion_hits: AtomicUsize,
    forbidden_checkin_hits: AtomicUsize,
    quota_accounts_seen: Mutex<Vec<String>>,
    assertions: Mutex<Vec<String>>,
}

impl DoubaoMockState {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

#[tokio::test]
async fn sim_doubao_full_lifecycle_login_multi_account_quota_checkin_models_and_work_sse() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(DoubaoMockState::default());

    let app = Router::new()
        .route(
            "/passport/account/info/v2/",
            get(|State(st): State<Arc<DoubaoMockState>>, headers: HeaderMap| async move {
                st.passport_hits.fetch_add(1, Ordering::SeqCst);
                let cookie = header_str(&headers, "cookie");
                if cookie.contains("sess_c_invalid") {
                    Json(json!({
                        "data": { "description": "用户未登录", "error_code": 13 },
                        "message": "error"
                    }))
                } else {
                    Json(json!({
                        "data": { "description": "该应用无权限", "error_code": 16 },
                        "message": "error"
                    }))
                }
            }),
        )
        .route(
            "/samantha/user/preference/get",
            post(|State(st): State<Arc<DoubaoMockState>>, headers: HeaderMap| async move {
                st.pref_hits.fetch_add(1, Ordering::SeqCst);
                let cookie = header_str(&headers, "cookie");
                if cookie.contains("sess_c_invalid") {
                    Json(json!({ "code": 710012001, "msg": "登录已过期" }))
                } else {
                    Json(json!({ "code": 0, "data": {} }))
                }
            }),
        )
        .route(
            "/alice/membership/get_user_quota_summary",
            post(
                |State(st): State<Arc<DoubaoMockState>>,
                 uri: Uri,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.quota_hits.fetch_add(1, Ordering::SeqCst);
                    let params = parse_query_params(&uri);
                    for (k, want) in [
                        ("real_aid", "497858"),
                        ("version_code", "20800"),
                        ("pc_version", "3.45.7"),
                        ("doubao_device_platform", "web"),
                    ] {
                        if params.get(k).map(String::as_str) != Some(want) {
                            st.fail(format!(
                                "quota query param {k} mismatch: got {:?}, want {want}",
                                params.get(k)
                            ));
                        }
                    }
                    if body.get("product_line").and_then(Value::as_str) != Some("membership") {
                        st.fail(format!("quota body product_line mismatch: {body}"));
                    }
                    let cookie = header_str(&headers, "cookie");
                    if cookie.contains("sess_a_") {
                        st.quota_accounts_seen.lock().unwrap().push("A".to_string());
                        Json(json!({
                            "code": 0,
                            "data": {
                                "membership_window_limit_section": {
                                    "usage_exhausted": false,
                                    "window_limit_groups": [{
                                        "feature_group_name": "套餐",
                                        "window_limits": [{
                                            "window_type": 4,
                                            "total_quota": 2000,
                                            "used_quota": 1000,
                                            "remaining_quota": 1000
                                        }]
                                    }]
                                },
                                "enterprise_window_limit_section": {
                                    "usage_exhausted": false,
                                    "window_limit_groups": [{
                                        "feature_group_name": "企业",
                                        "window_limits": [{
                                            "total_quota": 500,
                                            "used_quota": 220,
                                            "remaining_quota": 280
                                        }]
                                    }]
                                },
                                "quota_blance_usage": [{
                                    "title": "总余额",
                                    "total_amount": 2500,
                                    "used_amount": 1220,
                                    "remaining_amount": 1280
                                }]
                            }
                        }))
                    } else if cookie.contains("sess_b_") {
                        st.quota_accounts_seen.lock().unwrap().push("B".to_string());
                        Json(json!({
                            "code": 0,
                            "data": {
                                "membership_window_limit_section": {
                                    "usage_exhausted": true,
                                    "window_limit_groups": [{
                                        "feature_group_name": "套餐",
                                        "window_limits": [{
                                            "window_type": 4,
                                            "total_quota": 1000,
                                            "used_quota": 1000,
                                            "remaining_quota": 0,
                                            "usage_exhausted": true
                                        }]
                                    }]
                                },
                                "enterprise_window_limit_section": {
                                    "usage_exhausted": true,
                                    "window_limit_groups": []
                                },
                                "quota_blance_usage": [{
                                    "title": "套餐",
                                    "total_amount": 1000,
                                    "used_amount": 1000,
                                    "remaining_amount": 0
                                }]
                            }
                        }))
                    } else {
                        st.fail(format!("unexpected cookie on quota endpoint: {cookie}"));
                        Json(json!({ "code": 710012001, "msg": "登录已过期" }))
                    }
                },
            ),
        )
        .route(
            "/chat/",
            get(|State(st): State<Arc<DoubaoMockState>>| async move {
                st.chat_page_hits.fetch_add(1, Ordering::SeqCst);
                let ssr_json = json!({
                    "menuConfV2": {
                        "mode_list": {
                            "item_list": [{
                                "default_conversation_mode": "office",
                                "mode_id": "3",
                                "agent_mode": 1,
                                "model_list": {
                                    "item_list": [
                                        { "model_item_key": "person-deepseek-v4-pro-ga-260813" },
                                        { "model_item_key": "person-kimi-k3-1-pro-261111" },
                                        { "model_item_key": "person-glm-5-4" },
                                        { "model_item_key": "person-doubao-sim-work-v9" }
                                    ]
                                }
                            }]
                        }
                    }
                });
                let html = format!(
                    "<html><body><script>window.__DATA__ = {{\"modeSelectData\": {}}};</script></body></html>",
                    ssr_json
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/html; charset=utf-8")
                    .body(Body::from(html))
                    .unwrap()
            }),
        )
        .route(
            "/alice/slot/action_bar_v3/brief_list",
            post(|State(st): State<Arc<DoubaoMockState>>| async move {
                st.brief_list_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "entry_list": [{
                            "action_bar_key": "coco_deep_thinking",
                            "active_switch_conf": {
                                "menu_conf_v2": {
                                    "model_list": {
                                        "item_list": [
                                            { "model_item_key": "person-kimi-k3-1-pro-261111" },
                                            { "model_item_key": "person-deepseek-v4-pro-ga-260813" }
                                        ]
                                    }
                                }
                            }
                        }]
                    }
                }))
            }),
        )
        .route(
            "/alice/agent/brief_list",
            post(|State(st): State<Arc<DoubaoMockState>>| async move {
                st.brief_list_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "entry_list": [{
                            "action_bar_key": "coco_deep_thinking",
                            "active_switch_conf": {
                                "menu_conf_v2": {
                                    "model_list": {
                                        "item_list": [
                                            { "model_item_key": "person-kimi-k3-1-pro-261111" },
                                            { "model_item_key": "person-deepseek-v4-pro-ga-260813" }
                                        ]
                                    }
                                }
                            }
                        }]
                    }
                }))
            }),
        )
        .route(
            "/alice/user/launch",
            post(|State(st): State<Arc<DoubaoMockState>>| async move {
                st.launch_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({}))
            }),
        )
        .route(
            "/alice/ug/campaign/landing/v3/detail",
            post(
                |State(st): State<Arc<DoubaoMockState>>, Json(body): Json<Value>| async move {
                    st.detail_hits.fetch_add(1, Ordering::SeqCst);
                    if body.get("campaign_group_code").and_then(Value::as_str)
                        != Some("pc_incentive_task_mvp_v3")
                    {
                        st.fail(format!(
                            "detail expected fallback campaign_group_code=pc_incentive_task_mvp_v3, got {body}"
                        ));
                    }
                    Json(json!({
                        "code": 0,
                        "data": {
                            "campaign_task_data": {
                                "checked_in_today": false,
                                "continuous_days": 2
                            }
                        }
                    }))
                },
            ),
        )
        .route(
            "/alice/ug/campaign/landing/checkin",
            post(|State(st): State<Arc<DoubaoMockState>>| async move {
                st.forbidden_checkin_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "code": 710010702, "msg": "forbidden web checkin" }))
            }),
        )
        .route(
            "/chat/completion",
            post(
                |State(st): State<Arc<DoubaoMockState>>, Json(body): Json<Value>| async move {
                    st.completion_hits.fetch_add(1, Ordering::SeqCst);
                    if body.pointer("/option/agent_mode").and_then(Value::as_i64) != Some(1) {
                        st.fail(format!("expected option.agent_mode == 1, got {body}"));
                    }
                    if body
                        .pointer("/option/conversation_mode")
                        .and_then(Value::as_i64)
                        != Some(2)
                    {
                        st.fail(format!("expected option.conversation_mode == 2, got {body}"));
                    }
                    if body
                        .pointer("/option/model_config/model_item_key")
                        .and_then(Value::as_str)
                        != Some("person-kimi-k3-1-pro-261111")
                    {
                        st.fail(format!(
                            "expected model_config.model_item_key == person-kimi-k3-1-pro-261111, got {:?}",
                            body.pointer("/option/model_config/model_item_key")
                        ));
                    }
                    let sse = concat!(
                        "event: CHUNK_DELTA\n",
                        "data: {\"text\":\"Hello \"}\n\n",
                        "event: CHUNK_DELTA\n",
                        "data: {\"text\":\"from Doubao Work!\"}\n\n",
                        "event: STREAM_CHUNK\n",
                        "data: {\"patch_op\":[{\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"Hello from Doubao Work!\"}}}]}}]}\n\n",
                        "event: SSE_REPLY_END\n",
                        "data: {\"msg_finish_attr\":{\"brief\":\"Hello from Doubao Work!\"}}\n\n",
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let cookie_c = "multi_sids=333333%3Asess_c_invalid; sessionid=sess_c_invalid; sid_tt=sid_c_bad";
    let cookie_a_v1 = "multi_sids=111111%3Asess_a_v1; sessionid=sess_a_v1; sid_tt=sid_a_v1; passport_csrf_token=csrf_a";
    let cookie_a_v2 = "multi_sids=111111%3Asess_a_v2; sessionid=sess_a_v2; sid_tt=sid_a_v2; passport_csrf_token=csrf_a2";
    let cookie_b = "multi_sids=222222%3Asess_b_v1; sessionid=sess_b_v1; sid_tt=sid_b_v1; passport_csrf_token=csrf_b";

    // Step 1: Invalid cookie C returns Err and leaves DB at 0 rows.
    let err_c = doubao::complete_webview_cookie_login_with_origin(
        &svc.db,
        &svc.secrets,
        &base_url,
        cookie_c,
        Some("豆包主力号"),
        None,
        true,
    )
    .await
    .expect_err("invalid cookie C must be rejected so WebView keeps waiting");
    assert!(
        err_c.contains("13") || err_c.contains("未登录") || err_c.contains("尚未完成校验"),
        "unexpected error for cookie C: {err_c}"
    );
    assert_eq!(key_providers::list(&svc.db).unwrap().len(), 0);

    // Step 2: Valid cookie A (UID 111111, despite error_code 16 on passport/v2) succeeds and pins 64-char machine ID!
    let saved_a = doubao::complete_webview_cookie_login_with_origin(
        &svc.db,
        &svc.secrets,
        &base_url,
        cookie_a_v1,
        Some("豆包主力号"),
        None,
        true,
    )
    .await
    .expect("valid cookie A should succeed via preference/get fallback");
    assert!(
        saved_a.verified,
        "Account A should be verified via Step B preference/get"
    );
    let policy: RoutingPolicy =
        settings::get_or(&svc.db, SETTING_ROUTING_POLICY, RoutingPolicy::default());
    let pin_a = policy
        .account_machine_pins
        .get(&saved_a.name.to_ascii_lowercase())
        .or_else(|| {
            policy
                .account_machine_pins
                .get(&saved_a.provider_id.to_ascii_lowercase())
        })
        .expect("Account A should have a pinned machine ID");
    assert_eq!(pin_a.len(), 64, "pinned machine ID must be 64-char hex");
    assert!(pin_a.chars().all(|c| c.is_ascii_hexdigit()));

    // Step 3: Valid cookie B (UID 222222, SAME requested name!) creates a 2nd distinct DB row (zero overwrite).
    let saved_b = doubao::complete_webview_cookie_login_with_origin(
        &svc.db,
        &svc.secrets,
        &base_url,
        cookie_b,
        Some("豆包主力号"),
        None,
        true,
    )
    .await
    .expect("valid cookie B should save as second distinct account");
    assert_ne!(saved_a.provider_id, saved_b.provider_id);
    assert_ne!(saved_a.name, saved_b.name);
    assert_eq!(key_providers::list(&svc.db).unwrap().len(), 2);

    // Step 4: Re-login cookie A (same UID 111111) updates Account A in-place (still 2 rows in DB).
    let relogin_a = doubao::complete_webview_cookie_login_with_origin(
        &svc.db,
        &svc.secrets,
        &base_url,
        cookie_a_v2,
        Some("豆包主力号"),
        None,
        true,
    )
    .await
    .expect("re-login cookie A should update existing row in place");
    assert_eq!(relogin_a.provider_id, saved_a.provider_id);
    assert_eq!(key_providers::list(&svc.db).unwrap().len(), 2);

    // Point both saved accounts' base_url at local mock server for live sync / daily tasks / SSE streaming.
    set_provider_base_url(&svc.db, &saved_a.provider_id, &base_url);
    set_provider_base_url(&svc.db, &saved_b.provider_id, &base_url);

    // Step 5: sync_provider_models on Account A discovers & persists real Work models from mock upstream!
    let sync_out = svc
        .sync_provider_models(&saved_a.provider_id)
        .await
        .expect("sync_provider_models on Doubao Account A");
    assert!(
        state.brief_list_hits.load(Ordering::SeqCst) >= 1,
        "brief_list endpoint must be called"
    );
    assert!(
        state.chat_page_hits.load(Ordering::SeqCst) >= 1,
        "/chat/ SSR endpoint must be called"
    );
    let persisted_a = key_providers::get(&svc.db, &saved_a.provider_id).unwrap();
    for expected_model in [
        "kimi-k3.1-pro",
        "deepseek-v4-pro",
        "glm-5.4",
        "person-doubao-sim-work-v9",
    ] {
        assert!(
            persisted_a.models.iter().any(|m| m == expected_model),
            "expected synced model {expected_model} in {:?}",
            persisted_a.models
        );
    }
    assert!(sync_out.total >= 4);

    // Step 6: Single-account credits_sync for Account A -> queries ONLY Account A, stores 1,280 in ledger.
    let rep_a = svc
        .keepalive_run_daily_now(
            Some("doubao"),
            Some("credits_sync"),
            Some(&saved_a.provider_id),
        )
        .await;
    assert_eq!(rep_a.checked, 1);
    assert_eq!(rep_a.done, 1);
    assert_eq!(
        *state.quota_accounts_seen.lock().unwrap(),
        vec!["A".to_string()],
        "single-account credits_sync must query ONLY Account A"
    );
    let ledger_a = daily_tasks::load_daily_ledger(&svc.db);
    let key_a_credits = daily_tasks::ledger_key("doubao", &saved_a.provider_id, "credits_sync");
    let bal_a_before = ledger_a
        .get(&key_a_credits)
        .and_then(|e| e.balance_text.clone())
        .expect("Account A credits_sync balance_text must be stored");
    assert!(
        bal_a_before.contains("1,280"),
        "expected 1,280 in Account A balance_text, got: {bal_a_before}"
    );

    // Step 7: Single-account credits_sync for Account B -> stores 0 exhausted in ledger.
    let rep_b = svc
        .keepalive_run_daily_now(
            Some("doubao"),
            Some("credits_sync"),
            Some(&saved_b.provider_id),
        )
        .await;
    assert_eq!(rep_b.checked, 1);
    assert_eq!(rep_b.done, 1);
    assert_eq!(
        *state.quota_accounts_seen.lock().unwrap(),
        vec!["A".to_string(), "B".to_string()]
    );
    let ledger_b = daily_tasks::load_daily_ledger(&svc.db);
    let key_b_credits = daily_tasks::ledger_key("doubao", &saved_b.provider_id, "credits_sync");
    let bal_b = ledger_b
        .get(&key_b_credits)
        .and_then(|e| e.balance_text.clone())
        .expect("Account B credits_sync balance_text must be stored");
    assert!(
        bal_b.contains('0') && bal_b.contains("已耗尽"),
        "expected exhausted 0 balance for Account B, got: {bal_b}"
    );

    // Step 8: Single-account daily_checkin for Account A -> hits /chat/, preference/get, launch, v3/detail;
    // asserts forbidden_checkin_hits == 0 AND Account A's balance_text was NOT clobbered!
    let chat_hits_before = state.chat_page_hits.load(Ordering::SeqCst);
    let pref_hits_before = state.pref_hits.load(Ordering::SeqCst);
    let rep_checkin = svc
        .keepalive_run_daily_now(
            Some("doubao"),
            Some("daily_checkin"),
            Some(&saved_a.provider_id),
        )
        .await;
    assert_eq!(rep_checkin.checked, 1);
    assert_eq!(rep_checkin.done, 1);
    assert!(state.chat_page_hits.load(Ordering::SeqCst) > chat_hits_before);
    assert!(state.pref_hits.load(Ordering::SeqCst) > pref_hits_before);
    assert_eq!(state.launch_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.detail_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        state.forbidden_checkin_hits.load(Ordering::SeqCst),
        0,
        "MUST NEVER call POST /alice/ug/campaign/landing/checkin from web!"
    );

    let ledger_after = daily_tasks::load_daily_ledger(&svc.db);
    let bal_a_after = ledger_after
        .get(&key_a_credits)
        .and_then(|e| e.balance_text.clone())
        .expect("Account A credits_sync balance_text must survive daily_checkin");
    assert_eq!(bal_a_after, bal_a_before);
    let key_a_checkin = daily_tasks::ledger_key("doubao", &saved_a.provider_id, "daily_checkin");
    assert_eq!(
        ledger_after
            .get(&key_a_checkin)
            .and_then(|e| e.balance_text.as_deref()),
        None,
        "daily_checkin must not write fake balance_text"
    );

    // Step 9: Doubao streaming chat (kimi-k3.1-pro) via wire::execute against mock /chat/completion.
    let target = wire::Target {
        name: saved_a.name.clone(),
        provider_id: Some(saved_a.provider_id.clone()),
        secrets: Some(svc.secrets.clone()),
        scope_key: Some(format!("doubao:{}", saved_a.provider_id)),
        base_url: base_url.clone(),
        api_key: cookie_a_v2.to_string(),
        format: ApiFormat::Doubao,
        auth: AuthField::AuthToken,
        upstream_model: "kimi-k3.1-pro".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let req = ChatRequest {
        model: "kimi-k3.1-pro".to_string(),
        messages: vec![Message::text(Role::User, "ping work mode")],
        ..Default::default()
    };
    let mut streamed_text = String::new();
    let completion = wire::execute(&target, &req, &mut |delta| {
        if let Delta::Text(chunk) = delta {
            streamed_text.push_str(&chunk);
        }
    })
    .await
    .expect("Doubao Work SSE streaming must succeed");
    assert_eq!(state.completion_hits.load(Ordering::SeqCst), 1);
    assert_eq!(streamed_text, "Hello from Doubao Work!");
    assert_eq!(completion.text, "Hello from Doubao Work!");

    // Step 10: proxy_allocator preview with 1 A-tier proxy node -> Account A Exclusive, Account B LowQuotaOverflow!
    let profiles = collect_account_priority_profiles(&svc, "doubao");
    assert_eq!(profiles.len(), 2);
    let prof_a = profiles
        .iter()
        .find(|p| p.account_id == saved_a.provider_id)
        .expect("profile A");
    let prof_b = profiles
        .iter()
        .find(|p| p.account_id == saved_b.provider_id)
        .expect("profile B");
    assert!(
        prof_a.value_tier >= AccountValueTier::Standard,
        "funded Account A must be Standard/HighValue, got {:?}",
        prof_a.value_tier
    );
    assert_eq!(
        prof_b.value_tier,
        AccountValueTier::LowQuotaOverflow,
        "exhausted Account B (0) must be downgraded to LowQuotaOverflow"
    );

    let nodes = vec![make_a_tier_node("node_a1", "JP", "198.51.100.11")];
    let plan = compute_smart_assignments(
        &profiles,
        &nodes,
        &[],
        &SmartAssignOptions {
            platform: "doubao".to_string(),
            ..Default::default()
        },
    );
    assert_eq!(plan.exclusive_assigned, 1);
    let binding_a = plan
        .bindings
        .iter()
        .find(|b| b.account_id == saved_a.provider_id)
        .expect("Account A should be assigned");
    assert_eq!(binding_a.allocation_mode, BindingAllocationMode::Exclusive);
    assert_eq!(binding_a.node_id, "node_a1");
    assert!(
        plan.bindings
            .iter()
            .all(|b| b.account_id != saved_b.provider_id
                || b.allocation_mode != BindingAllocationMode::Exclusive),
        "exhausted Account B must NOT steal Exclusive node"
    );

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "mock server assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. WorkBuddy personal & enterprise quota, check-in, benefits, and streak redeem
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WorkBuddyMockState {
    user_resource_hits: AtomicUsize,
    enterprise_usage_hits: AtomicUsize,
    comp_claim_hits: AtomicUsize,
    gift_claim_hits: AtomicUsize,
    checkin_hits: AtomicUsize,
    enterprise_checkin_hits: AtomicUsize,
    redeem_hits: AtomicUsize,
    assertions: Mutex<Vec<String>>,
}

#[tokio::test]
async fn sim_workbuddy_personal_and_enterprise_quota_checkin_benefits_and_redeem() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(WorkBuddyMockState::default());

    let app = Router::new()
        .route(
            "/v2/billing/meter/get-user-resource",
            post(|State(st): State<Arc<WorkBuddyMockState>>| async move {
                st.user_resource_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "Response": {
                            "Data": {
                                "Accounts": [
                                    {
                                        "CapacityUnit": "credit",
                                        "CapacityType": 1,
                                        "CapacityRemainPrecise": 500,
                                        "ExpiredTime": "2099-12-31 23:59:59"
                                    },
                                    {
                                        "CapacityUnit": "credit",
                                        "CapacityType": 1,
                                        "CapacityRemainPrecise": 9999,
                                        "ExpiredTime": "2020-01-01 00:00:00"
                                    }
                                ]
                            }
                        }
                    }
                }))
            }),
        )
        .route(
            "/billing/meter/get-enterprise-user-usage",
            post(
                |State(st): State<Arc<WorkBuddyMockState>>, Json(body): Json<Value>| async move {
                    st.enterprise_usage_hits.fetch_add(1, Ordering::SeqCst);
                    if body.get("enterprise_id").and_then(Value::as_str) != Some("ent_99") {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("expected enterprise_id=ent_99, got {body}"));
                    }
                    Json(json!({
                        "code": 0,
                        "data": {
                            "limitNum": 1000,
                            "credit": 250
                        }
                    }))
                },
            ),
        )
        .route(
            "/billing/meter/compensation-status",
            post(|| async {
                Json(json!({
                    "code": 0,
                    "data": { "active": true, "claimed": false, "claimable": true, "credit_num": 30 }
                }))
            }),
        )
        .route(
            "/billing/meter/claim-compensation",
            post(|State(st): State<Arc<WorkBuddyMockState>>| async move {
                st.comp_claim_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "code": 0, "data": { "credit": 30 } }))
            }),
        )
        .route(
            "/billing/meter/check-gift-claimed",
            post(|| async {
                Json(json!({
                    "code": 0,
                    "data": { "active": true, "claimed": false, "claimable": true, "credit_num": 70 }
                }))
            }),
        )
        .route(
            "/billing/meter/claim-gift",
            post(|State(st): State<Arc<WorkBuddyMockState>>| async move {
                st.gift_claim_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "code": 0, "data": { "credit": 70 } }))
            }),
        )
        .route(
            "/v2/billing/meter/checkin-activity-status",
            post(
                |State(st): State<Arc<WorkBuddyMockState>>, headers: HeaderMap| async move {
                    let auth = header_str(&headers, "authorization");
                    if auth.contains("wb_ent_tok") {
                        st.enterprise_checkin_hits.fetch_add(1, Ordering::SeqCst);
                        return Json(json!({ "code": 10001, "msg": "enterprise unsupported" }));
                    }
                    Json(json!({ "code": 0, "data": { "checkedIn": false } }))
                },
            ),
        )
        .route(
            "/v2/billing/meter/daily-checkin",
            post(
                |State(st): State<Arc<WorkBuddyMockState>>, headers: HeaderMap| async move {
                    let auth = header_str(&headers, "authorization");
                    if auth.contains("wb_ent_tok") {
                        st.enterprise_checkin_hits.fetch_add(1, Ordering::SeqCst);
                        return Json(json!({ "code": 10001, "msg": "enterprise unsupported" }));
                    }
                    st.checkin_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "code": 0, "data": { "credit": 50 } }))
                },
            ),
        )
        .route(
            "/v2/activity/growth/tasks",
            get(|| async { Json(json!({ "code": 0, "data": { "tasks": [] } })) }),
        )
        .route(
            "/v2/activity/growth/streak",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "streak": { "days": 7 },
                        "redemption_status": {
                            "tier_7d_status": "available",
                            "tier_14d_status": "locked"
                        }
                    }
                }))
            }),
        )
        .route(
            "/activity/growth/redeem",
            post(
                |State(st): State<Arc<WorkBuddyMockState>>, Json(body): Json<Value>| async move {
                    st.redeem_hits.fetch_add(1, Ordering::SeqCst);
                    let tok = body
                        .get("client_token")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if tok.trim().is_empty() {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("redeem missing client_token: {body}"));
                    }
                    if body.get("tier").and_then(Value::as_str) != Some("7d") {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("redeem expected tier=7d, got {body}"));
                    }
                    Json(json!({ "code": 0, "data": { "credit_granted": 120 } }))
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let personal_key = json!({
        "access_token": "wb_personal_tok",
        "uid": "wb_uid_personal",
        "expires_at": 4102444800_i64
    })
    .to_string();
    let ent_key = json!({
        "access_token": "wb_ent_tok",
        "uid": "wb_uid_ent",
        "enterprise_id": "ent_99",
        "expires_at": 4102444800_i64
    })
    .to_string();

    let personal = save_pool_provider(
        &svc,
        "WorkBuddy-Personal",
        &base_url,
        ApiFormat::Workbuddy,
        &personal_key,
        vec!["glm-5"],
    );
    let enterprise = save_pool_provider(
        &svc,
        "WorkBuddy-Enterprise",
        &base_url,
        ApiFormat::Workbuddy,
        &ent_key,
        vec!["glm-5"],
    );

    // Personal: credits_sync -> active 500 only (expired 9999 excluded!).
    let r_cred = svc
        .keepalive_run_daily_now(Some("workbuddy"), Some("credits_sync"), Some(&personal.id))
        .await;
    assert_eq!(r_cred.done, 1);
    assert_eq!(r_cred.entries[0].balance_text.as_deref(), Some("500 积分"));

    // Personal: benefits_claim -> compensation (30) + gift (70) = +100.
    let r_ben = svc
        .keepalive_run_daily_now(
            Some("workbuddy"),
            Some("benefits_claim"),
            Some(&personal.id),
        )
        .await;
    assert_eq!(r_ben.done, 1);
    assert_eq!(state.comp_claim_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.gift_claim_hits.load(Ordering::SeqCst), 1);
    assert_eq!(r_ben.entries[0].reward_delta.as_deref(), Some("+100 积分"));

    // Personal: daily_checkin -> +50 credits.
    let r_chk = svc
        .keepalive_run_daily_now(Some("workbuddy"), Some("daily_checkin"), Some(&personal.id))
        .await;
    assert_eq!(r_chk.done, 1);
    assert_eq!(state.checkin_hits.load(Ordering::SeqCst), 1);
    assert_eq!(r_chk.entries[0].reward_delta.as_deref(), Some("+50 积分"));

    // Personal: growth_tasks -> streak 7d available -> /activity/growth/redeem with client_token!
    let r_grow = svc
        .keepalive_run_daily_now(Some("workbuddy"), Some("growth_tasks"), Some(&personal.id))
        .await;
    assert_eq!(r_grow.done, 1);
    assert_eq!(state.redeem_hits.load(Ordering::SeqCst), 1);
    assert_eq!(r_grow.entries[0].reward_delta.as_deref(), Some("+120 积分"));
    assert!(r_grow.entries[0].summary.contains("7d"));

    // Enterprise: credits_sync -> hits /billing/meter/get-enterprise-user-usage (no /v2) -> 750 remaining.
    let r_ent_cred = svc
        .keepalive_run_daily_now(
            Some("workbuddy"),
            Some("credits_sync"),
            Some(&enterprise.id),
        )
        .await;
    assert_eq!(r_ent_cred.done, 1);
    assert_eq!(state.enterprise_usage_hits.load(Ordering::SeqCst), 1);
    let ent_bal = r_ent_cred.entries[0].balance_text.as_deref().unwrap_or("");
    assert!(
        ent_bal.contains("750") && ent_bal.contains("1000"),
        "expected enterprise balance 750 / 1000, got: {ent_bal}"
    );

    // Enterprise: daily_checkin -> Skipped cleanly without hitting upstream (zero 10001 errors!).
    let r_ent_chk = svc
        .keepalive_run_daily_now(
            Some("workbuddy"),
            Some("daily_checkin"),
            Some(&enterprise.id),
        )
        .await;
    assert_eq!(r_ent_chk.skipped, 1);
    assert_eq!(r_ent_chk.failed, 0);
    assert_eq!(r_ent_chk.entries[0].status, "skipped");
    assert_eq!(state.enterprise_checkin_hits.load(Ordering::SeqCst), 0);

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "WorkBuddy mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Trae checkin 9074 retry with distinct 16-digit numeric x-device-id + quota usage
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TraeMockState {
    status_hits: AtomicUsize,
    claim_hits: AtomicUsize,
    usage_hits: AtomicUsize,
    claim_device_ids: Mutex<Vec<String>>,
    assertions: Mutex<Vec<String>>,
}

fn is_16_digits(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_digit())
}

#[tokio::test]
async fn sim_trae_checkin_9074_retry_and_quota_usage() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(TraeMockState::default());

    let app = Router::new()
        .route(
            "/trae/api/v2/ug/checkin_credits/status",
            post(
                |State(st): State<Arc<TraeMockState>>, headers: HeaderMap| async move {
                    st.status_hits.fetch_add(1, Ordering::SeqCst);
                    let auth = header_str(&headers, "authorization");
                    let did = header_str(&headers, "x-device-id");
                    if auth != "Cloud-IDE-JWT trae_jwt_secret_123" {
                        st.assertions.lock().unwrap().push(format!(
                            "expected Authorization: Cloud-IDE-JWT header, got {auth:?}"
                        ));
                    }
                    if !is_16_digits(&did) {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("status x-device-id must be 16 digits, got {did:?}"));
                    }
                    Json(json!({
                        "code": 0,
                        "data": {
                            "enable": true,
                            "checked_in": false,
                            "credits": 25,
                            "continuous_days": 3
                        }
                    }))
                },
            ),
        )
        .route(
            "/trae/api/v2/ug/checkin_credits/claim",
            post(
                |State(st): State<Arc<TraeMockState>>, headers: HeaderMap| async move {
                    let n = st.claim_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let auth = header_str(&headers, "authorization");
                    let did = header_str(&headers, "x-device-id");
                    if auth != "Cloud-IDE-JWT trae_jwt_secret_123" {
                        st.assertions.lock().unwrap().push(format!(
                            "claim expected Authorization: Cloud-IDE-JWT, got {auth:?}"
                        ));
                    }
                    if !is_16_digits(&did) {
                        st.assertions.lock().unwrap().push(format!(
                            "claim #{n} x-device-id must be 16 digits, got {did:?}"
                        ));
                    }
                    st.claim_device_ids.lock().unwrap().push(did);
                    if n == 1 {
                        Json(json!({ "code": 9074, "message": "人数过多，请稍后再试" }))
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "credits": 25,
                                "total_credits": 325
                            }
                        }))
                    }
                },
            ),
        )
        .route(
            "/trae/api/v2/pay/ide_user_ent_usage",
            post(
                |State(st): State<Arc<TraeMockState>>, Json(body): Json<Value>| async move {
                    st.usage_hits.fetch_add(1, Ordering::SeqCst);
                    if body.get("require_usage").and_then(Value::as_bool) != Some(true)
                        || body.get("req_source").and_then(Value::as_i64) != Some(2)
                    {
                        st.assertions.lock().unwrap().push(format!(
                            "expected {{\"require_usage\":true,\"req_source\":2}}, got {body}"
                        ));
                    }
                    Json(json!({
                        "user_entitlement_pack_list": [
                            {
                                "entitlement_base_info": {
                                    "display_desc": "Pro 月包",
                                    "quota": { "credits_limit": 600 }
                                },
                                "usage": { "credits_amount": 150 }
                            },
                            {
                                "entitlement_base_info": {
                                    "display_desc": "签到积分",
                                    "quota": { "credits_limit": 100 }
                                },
                                "usage": { "credits_amount": 25 }
                            }
                        ]
                    }))
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let trae_key = json!({
        "token": "trae_jwt_secret_123",
        "user_id": "trae_user_42",
        "device_id": "seed_device_42"
    })
    .to_string();
    let provider = save_pool_provider(
        &svc,
        "Trae-CN-Sim",
        &base_url,
        ApiFormat::Trae,
        &trae_key,
        vec!["doubao-seed-code"],
    );

    let r_chk = svc
        .keepalive_run_daily_now(Some("trae"), Some("checkin_credits"), Some(&provider.id))
        .await;
    assert_eq!(r_chk.done, 1);
    assert_eq!(state.status_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.claim_hits.load(Ordering::SeqCst), 2);
    let dids = state.claim_device_ids.lock().unwrap().clone();
    assert_eq!(dids.len(), 2);
    assert_ne!(
        dids[0], dids[1],
        "9074 retry MUST rotate to a DIFFERENT 16-digit x-device-id"
    );

    let r_quota = svc
        .keepalive_run_daily_now(Some("trae"), Some("credits_sync"), Some(&provider.id))
        .await;
    assert_eq!(r_quota.done, 1);
    assert_eq!(state.usage_hits.load(Ordering::SeqCst), 1);
    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let bal = ledger
        .get(&daily_tasks::ledger_key(
            "trae",
            &provider.id,
            "credits_sync",
        ))
        .and_then(|e| e.balance_text.as_deref())
        .expect("Trae ledger balance_text");
    assert!(
        bal.contains("525") && bal.contains("700"),
        "expected 525 / 700 in Trae ledger balance, got: {bal}"
    );

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "Trae mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Loomy boolean-map onboarding tasks & first-login alreadyProcessed
// ---------------------------------------------------------------------------

#[derive(Default)]
struct LoomyMockState {
    completed_keys: Mutex<Vec<String>>,
    first_login_hits: AtomicUsize,
}

#[tokio::test]
async fn sim_loomy_boolean_map_onboarding_and_first_login() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(LoomyMockState::default());

    let app = Router::new()
        .route(
            "/api/v1/onboarding/tasks",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "tasks": {
                            "first_message": true,
                            "pick_skill": false
                        }
                    }
                }))
            }),
        )
        .route(
            "/api/v1/onboarding/tasks/complete",
            post(
                |State(st): State<Arc<LoomyMockState>>, Json(body): Json<Value>| async move {
                    let key = body
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    st.completed_keys.lock().unwrap().push(key);
                    Json(json!({ "code": 0, "data": { "balance": 250 } }))
                },
            ),
        )
        .route(
            "/api/v1/points/first-login",
            post(|State(st): State<Arc<LoomyMockState>>| async move {
                st.first_login_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "alreadyProcessed": true,
                        "dailyBalance": 200
                    }
                }))
            }),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let loomy_key = json!({
        "session": "loomy_sess_sim_001",
        "userid": "u_loomy_sim"
    })
    .to_string();
    let provider = save_pool_provider(
        &svc,
        "Loomy-Sim",
        &format!("{base_url}/api/v1"),
        ApiFormat::Loomy,
        &loomy_key,
        vec!["deepseek-v3"],
    );

    let r_tasks = svc
        .keepalive_run_daily_now(Some("loomy"), Some("onboarding_tasks"), Some(&provider.id))
        .await;
    assert_eq!(r_tasks.done, 1);
    assert_eq!(
        *state.completed_keys.lock().unwrap(),
        vec!["pick_skill".to_string()],
        "must complete ONLY pick_skill and NEVER send first_message"
    );
    assert_eq!(r_tasks.entries[0].balance_text.as_deref(), Some("250 积分"));

    let r_login = svc
        .keepalive_run_daily_now(Some("loomy"), Some("first_login"), Some(&provider.id))
        .await;
    assert_eq!(r_login.already_done, 1);
    assert_eq!(state.first_login_hits.load(Ordering::SeqCst), 1);
    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let entry = ledger
        .get(&daily_tasks::ledger_key(
            "loomy",
            &provider.id,
            "first_login",
        ))
        .expect("loomy first_login ledger entry");
    assert_eq!(entry.status, "already_done");
    assert_eq!(entry.balance_text.as_deref(), Some("200 积分"));
}

// ---------------------------------------------------------------------------
// 5. Raccoon real points endpoints & zero hallucinated endpoints
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RaccoonMockState {
    balance_hits: AtomicUsize,
    setting_hits: AtomicUsize,
    grant_hits: AtomicUsize,
    forbidden_hits: AtomicUsize,
    unexpected_paths: Mutex<Vec<String>>,
}

#[tokio::test]
async fn sim_raccoon_real_points_and_zero_hallucinated_endpoints() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(RaccoonMockState::default());

    let app = Router::new()
        .route(
            "/api/web/points/v1/balance",
            get(|State(st): State<Arc<RaccoonMockState>>| async move {
                st.balance_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "available_points": 420,
                        "daily_points": 30
                    }
                }))
            }),
        )
        .route(
            "/api/web/points/v1/bills",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": { "items": [{ "id": 1, "delta": 30 }] }
                }))
            }),
        )
        .route(
            "/api/web/office/v3/setting_info",
            get(|State(st): State<Arc<RaccoonMockState>>| async move {
                st.setting_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "daily_point_claim": {
                            "status": "claimed",
                            "points": 30
                        }
                    }
                }))
            }),
        )
        .route(
            "/api/web/desktop/v1/login/points/grant",
            post(|State(st): State<Arc<RaccoonMockState>>| async move {
                st.grant_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "popup": { "points": 30 }
                    }
                }))
            }),
        )
        .fallback(
            |State(st): State<Arc<RaccoonMockState>>, uri: Uri| async move {
                st.forbidden_hits.fetch_add(1, Ordering::SeqCst);
                st.unexpected_paths
                    .lock()
                    .unwrap()
                    .push(uri.path().to_string());
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "forbidden hallucinated endpoint" })),
                )
            },
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let raccoon_key = json!({ "access_token": "raccoon_tok_sim_123" }).to_string();
    let provider = save_pool_provider(
        &svc,
        "Raccoon-Sim",
        &format!("{base_url}/api/web/llm/v2"),
        ApiFormat::Raccoon,
        &raccoon_key,
        vec!["SenseChat-Code-Excel"],
    );

    // Run ALL Raccoon daily actions (daily_checkin + credits_sync) on this account.
    let rep = svc
        .keepalive_run_daily_now(Some("raccoon"), None, Some(&provider.id))
        .await;
    assert_eq!(rep.checked, 2);
    assert_eq!(rep.done, 2);
    assert_eq!(rep.failed, 0);

    assert_eq!(state.setting_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.grant_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.balance_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        state.forbidden_hits.load(Ordering::SeqCst),
        0,
        "hallucinated endpoints (e.g. /sash/api/v1/me/campaigns, /api/v2/quota/usage) must NEVER be called; got: {:?}",
        *state.unexpected_paths.lock().unwrap()
    );

    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let chk = ledger
        .get(&daily_tasks::ledger_key(
            "raccoon",
            &provider.id,
            "daily_checkin",
        ))
        .expect("raccoon daily_checkin entry");
    assert_eq!(chk.reward_delta.as_deref(), Some("+30 积分"));
    let bal = ledger
        .get(&daily_tasks::ledger_key(
            "raccoon",
            &provider.id,
            "credits_sync",
        ))
        .and_then(|e| e.balance_text.as_deref())
        .expect("raccoon balance_text");
    assert!(bal.contains("420"), "expected 420 in balance, got: {bal}");
}

// ---------------------------------------------------------------------------
// 6. CodeArts quota sync + USER_LOGIN ops delivery -> claim -> confirm in order
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CodeArtsMockState {
    stats_hits: AtomicUsize,
    ops_order: Mutex<Vec<&'static str>>,
    assertions: Mutex<Vec<String>>,
}

#[tokio::test]
async fn sim_codearts_quota_and_user_login_ops_delivery_claim_confirm() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(CodeArtsMockState::default());

    let app = Router::new()
        .route(
            "/snap-manager/v1/statistics/plugin",
            get(|State(st): State<Arc<CodeArtsMockState>>| async move {
                st.stats_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "metrics": [{
                            "name": "usageTotalPackageCredit",
                            "package_credit_amount": 1000,
                            "package_credit_used": 220,
                            "package_credit_remain": 780
                        }]
                    }
                }))
            }),
        )
        .route(
            "/v1/ops/delivery",
            get(
                |State(st): State<Arc<CodeArtsMockState>>, uri: Uri| async move {
                    st.ops_order.lock().unwrap().push("delivery");
                    let params = parse_query_params(&uri);
                    if params.get("channel").map(String::as_str) != Some("IDE") {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("expected channel=IDE, got {params:?}"));
                    }
                    Json(json!({
                        "code": 0,
                        "data": {
                            "items": [{
                                "campaignId": "camp_user_login_01",
                                "type": "USER_LOGIN",
                                "claimable": true,
                                "status": "UNCLAIMED",
                                "benefitAmount": 50
                            }]
                        }
                    }))
                },
            ),
        )
        .route(
            "/v1/ops/claim",
            post(
                |State(st): State<Arc<CodeArtsMockState>>, Json(body): Json<Value>| async move {
                    st.ops_order.lock().unwrap().push("claim");
                    if body.get("campaignId").and_then(Value::as_str) != Some("camp_user_login_01")
                        || body.get("channel").and_then(Value::as_str) != Some("IDE")
                    {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("unexpected claim body: {body}"));
                    }
                    Json(json!({ "code": 0, "data": { "benefitAmount": 50 } }))
                },
            ),
        )
        .route(
            "/v1/ops/confirm",
            post(
                |State(st): State<Arc<CodeArtsMockState>>, Json(body): Json<Value>| async move {
                    st.ops_order.lock().unwrap().push("confirm");
                    if body.get("campaignId").and_then(Value::as_str) != Some("camp_user_login_01")
                    {
                        st.assertions
                            .lock()
                            .unwrap()
                            .push(format!("unexpected confirm body: {body}"));
                    }
                    Json(json!({ "code": 0, "data": { "confirmed": true } }))
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let codearts_key = json!({
        "access_key": "AK_SIM_001",
        "secret_key": "SK_SIM_001",
        "auth_token": "codearts_auth_tok"
    })
    .to_string();
    let provider = save_pool_provider(
        &svc,
        "CodeArts-Sim",
        &base_url,
        ApiFormat::Codearts,
        &codearts_key,
        vec!["glm-5"],
    );

    let r_quota = svc
        .keepalive_run_daily_now(Some("codearts"), Some("credits_sync"), Some(&provider.id))
        .await;
    assert_eq!(r_quota.done, 1);
    assert_eq!(state.stats_hits.load(Ordering::SeqCst), 1);
    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    assert_eq!(
        ledger
            .get(&daily_tasks::ledger_key(
                "codearts",
                &provider.id,
                "credits_sync"
            ))
            .and_then(|e| e.balance_text.as_deref()),
        Some("剩余 780 / 1000 积分")
    );

    let r_chk = svc
        .keepalive_run_daily_now(Some("codearts"), Some("daily_checkin"), Some(&provider.id))
        .await;
    assert_eq!(r_chk.done, 1);
    assert_eq!(r_chk.entries[0].reward_delta.as_deref(), Some("+50 积分"));
    assert_eq!(
        *state.ops_order.lock().unwrap(),
        vec!["delivery", "claim", "confirm"],
        "CodeArts USER_LOGIN flow must execute delivery -> claim -> confirm in exact order"
    );

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "CodeArts mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. ZCode multi-account multiline paste + live billing balance + proxy allocator
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ZcodeMockState {
    balance_hits: AtomicUsize,
}

#[tokio::test]
async fn sim_zcode_multi_account_paste_and_live_billing_balance_allocator() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(ZcodeMockState::default());

    let app = Router::new()
        .route(
            "/api/v1/zcode-plan/billing/balance",
            get(
                |State(st): State<Arc<ZcodeMockState>>, headers: HeaderMap| async move {
                    st.balance_hits.fetch_add(1, Ordering::SeqCst);
                    let auth = header_str(&headers, "authorization");
                    if auth.contains("sig_start_rich") {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "balances": [{
                                    "plan_id": "start_plan_rich",
                                    "show_name": "Start Plan",
                                    "total_units": 2000,
                                    "used_units": 0,
                                    "remaining_units": 2000,
                                    "available_units": 2000
                                }]
                            }
                        }))
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "balances": [{
                                    "plan_id": "start_plan_empty",
                                    "show_name": "Start Plan",
                                    "total_units": 2000,
                                    "used_units": 2000,
                                    "remaining_units": 0,
                                    "available_units": 0
                                }]
                            }
                        }))
                    }
                },
            ),
        )
        .with_state(state.clone());

    let base_url = spawn_mock_server(app).await;

    // -----------------------------------------------------------------------
    // (a) 3-line CodingPlan API key paste -> 3 distinct DB rows with unique
    // account_refs, AND refresh_quota returns UnsupportedPlatform WITHOUT
    // hitting zcode.z.ai or bricking the account to NeedsLogin (stays Active).
    // -----------------------------------------------------------------------
    let svc_coding = make_gateway_service();
    svc_coding
        .zcode
        .set_balance_base_override(Some(base_url.clone()));

    let multiline =
        "keyalpha11.secretalpha1111\nkeybeta22.secretbeta2222\nkeygamma33.secretgamma3333";
    let import_report = svc_coding
        .zcode
        .import_text(multiline, ZcodeProvider::Zai, None)
        .expect("multiline paste of 3 ZCode CodingPlan API keys");
    assert_eq!(import_report.created, 3);
    assert_eq!(import_report.updated, 0);

    let coding_accounts = svc_coding.zcode.list().expect("list zcode coding accounts");
    assert_eq!(
        coding_accounts.len(),
        3,
        "must persist 3 distinct ZCode CodingPlan DB rows"
    );
    let unique_refs: HashSet<&str> = coding_accounts
        .iter()
        .map(|a| a.account_ref.as_str())
        .collect();
    assert_eq!(
        unique_refs.len(),
        3,
        "all 3 ZCode CodingPlan accounts must have unique account_refs (zero overwrite)"
    );
    assert!(
        coding_accounts
            .iter()
            .all(|a| a.plan == ZcodePlan::CodingPlan && a.status == ZcodeStatus::Active),
        "all pasted CodingPlan keys must start Active"
    );

    let coding_acct1 = &import_report.accounts[0];
    let err = svc_coding
        .zcode
        .refresh_quota(coding_acct1.id.as_str())
        .await
        .expect_err("CodingPlan API-key account must not query zcode.z.ai StartPlan balance");
    assert_eq!(
        err.code,
        ErrorCode::UnsupportedPlatform,
        "CodingPlan refresh_quota must return UnsupportedPlatform, got: {err:?}"
    );
    assert_eq!(
        state.balance_hits.load(Ordering::SeqCst),
        0,
        "CodingPlan API-key refresh_quota must NOT send HTTP request to zcode.z.ai"
    );
    let reloaded_coding1 = svc_coding
        .zcode
        .repo
        .get(&ZcodeAccountId::from_raw(coding_acct1.id.as_str()))
        .expect("reload CodingPlan account #1");
    assert_eq!(
        reloaded_coding1.status,
        ZcodeStatus::Active,
        "CodingPlan API-key account must remain Active (never bricked to NeedsLogin)"
    );

    // -----------------------------------------------------------------------
    // (b) Two JWT (StartPlan) ZCode accounts hitting local mock
    // GET /api/v1/zcode-plan/billing/balance (2000 vs 0) persist into
    // daily_ledger, and proxy_allocator assigns Exclusive to the 2000 account
    // and LowQuotaOverflow (non-Exclusive) to the 0 account.
    // -----------------------------------------------------------------------
    let svc = make_gateway_service();
    svc.zcode.set_balance_base_override(Some(base_url));

    let jwt_rich = format!(
        "eyJhbGciOiJIUzI1NiJ9.{}.sig_start_rich",
        URL_SAFE_NO_PAD.encode(r#"{"sub":"zcode_start_rich_1"}"#)
    );
    let jwt_empty = format!(
        "eyJhbGciOiJIUzI1NiJ9.{}.sig_start_empty",
        URL_SAFE_NO_PAD.encode(r#"{"sub":"zcode_start_empty_2"}"#)
    );
    let jwt_import = svc
        .zcode
        .import_text(
            &format!("{jwt_rich}\n{jwt_empty}"),
            ZcodeProvider::Zai,
            None,
        )
        .expect("import 2 ZCode StartPlan JWT accounts");
    assert_eq!(jwt_import.created, 2);
    assert_eq!(jwt_import.updated, 0);

    let jwt_accounts = svc.zcode.list().expect("list zcode JWT accounts");
    assert_eq!(jwt_accounts.len(), 2);
    assert!(
        jwt_accounts
            .iter()
            .all(|a| a.plan == ZcodePlan::StartPlan && a.status == ZcodeStatus::Active),
        "both JWT accounts must be StartPlan + Active"
    );
    let jwt_refs: HashSet<&str> = jwt_accounts
        .iter()
        .map(|a| a.account_ref.as_str())
        .collect();
    assert_eq!(
        jwt_refs.len(),
        2,
        "JWT accounts must have unique account_refs"
    );

    let acct1 = &jwt_import.accounts[0];
    let acct2 = &jwt_import.accounts[1];

    let rep1 = svc
        .keepalive_run_daily_now(Some("zcode"), Some("credits_sync"), Some(acct1.id.as_str()))
        .await;
    assert_eq!(rep1.done, 1);
    let rep2 = svc
        .keepalive_run_daily_now(Some("zcode"), Some("credits_sync"), Some(acct2.id.as_str()))
        .await;
    assert_eq!(rep2.done, 1);
    assert_eq!(state.balance_hits.load(Ordering::SeqCst), 2);

    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let bal1 = ledger
        .get(&daily_tasks::ledger_key(
            "zcode",
            acct1.id.as_str(),
            "credits_sync",
        ))
        .and_then(|e| e.balance_text.as_deref())
        .expect("ZCode StartPlan Account #1 balance_text");
    let bal2 = ledger
        .get(&daily_tasks::ledger_key(
            "zcode",
            acct2.id.as_str(),
            "credits_sync",
        ))
        .and_then(|e| e.balance_text.as_deref())
        .expect("ZCode StartPlan Account #2 balance_text");
    assert!(
        bal1.contains("2000") && bal1.contains("剩余"),
        "expected 2000 remaining for StartPlan Account #1, got: {bal1}"
    );
    assert!(
        bal2.contains('0') && bal2.contains("已耗尽"),
        "expected 0 exhausted for StartPlan Account #2, got: {bal2}"
    );

    // Run proxy_allocator with 1 A-tier US node -> Account #1 Exclusive, Account #2 LowQuotaOverflow!
    let profiles = collect_account_priority_profiles(&svc, "zcode");
    let p1 = profiles
        .iter()
        .find(|p| p.account_id == acct1.id.as_str())
        .expect("profile #1");
    let p2 = profiles
        .iter()
        .find(|p| p.account_id == acct2.id.as_str())
        .expect("profile #2");
    assert!(
        p1.value_tier >= AccountValueTier::Standard,
        "funded StartPlan Account #1 (2000) must be promoted to Standard/HighValue, got {:?}",
        p1.value_tier
    );
    assert_eq!(p2.value_tier, AccountValueTier::LowQuotaOverflow);

    let nodes = vec![make_a_tier_node("zcode_us_a1", "US", "203.0.113.10")];
    let plan = compute_smart_assignments(
        &profiles,
        &nodes,
        &[],
        &SmartAssignOptions {
            platform: "zcode".to_string(),
            ..Default::default()
        },
    );
    assert_eq!(plan.exclusive_assigned, 1);
    let b1 = plan
        .bindings
        .iter()
        .find(|b| b.account_id == acct1.id.as_str())
        .expect("StartPlan Account #1 binding");
    assert_eq!(b1.allocation_mode, BindingAllocationMode::Exclusive);
    assert_eq!(b1.node_id, "zcode_us_a1");
    assert!(
        plan.bindings
            .iter()
            .all(|b| b.account_id != acct2.id.as_str()
                || b.allocation_mode != BindingAllocationMode::Exclusive),
        "StartPlan Account #2 (0) must NOT receive Exclusive allocation"
    );
}

// ---------------------------------------------------------------------------
// 8. WorkBuddy OAuth state/poll + 3 surfaces + $wbEncrypted:1 harvest + 11128 sanitizer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WorkBuddyWave3State {
    state_hits: AtomicUsize,
    token_polls: AtomicUsize,
    account_hits: AtomicUsize,
    chat_hits: AtomicUsize,
    assertions: Mutex<Vec<String>>,
}

impl WorkBuddyWave3State {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

fn encrypt_wb_at_rest_envelope(plaintext: &str) -> Value {
    const FALLBACK_SECRET: &str = "Sik9U5aXhCdwTVEwsEySDOmDoB9r9ntFxHF1fst9LQI=";
    let key_digest = Sha256::digest(FALLBACK_SECRET.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&key_digest);
    let id_digest = Sha256::digest(key);
    let mut key_id = String::with_capacity(16);
    for b in &id_digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(key_id, "{b:02x}");
    }

    let push_lp = |buf: &mut Vec<u8>, s: &str| {
        let bytes = s.as_bytes();
        buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        buf.extend_from_slice(bytes);
    };
    let mut aad = Vec::with_capacity(64 + key_id.len());
    aad.extend_from_slice(b"WB-AAD\0");
    aad.push(0x01);
    push_lp(&mut aad, "WBEV1");
    push_lp(&mut aad, "sym-v1");
    aad.extend_from_slice(&1u32.to_be_bytes());
    push_lp(&mut aad, &key_id);
    aad.push(0x02);
    aad.push(0x00);
    aad.push(0x00);

    let nonce_bytes: [u8; 12] = [7, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    let unbound = UnboundKey::new(&AES_256_GCM, &key).expect("unbound AES-256-GCM key");
    let less_safe = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut buf = plaintext.as_bytes().to_vec();
    let tag = less_safe
        .seal_in_place_separate_tag(nonce, Aad::from(&aad), &mut buf)
        .expect("seal wb at-rest envelope");
    let env = json!({
        "suite": 1,
        "keyId": key_id,
        "nonce": B64_STD.encode(nonce_bytes),
        "authTag": B64_STD.encode(tag.as_ref()),
        "ciphertext": B64_STD.encode(&buf),
    });
    json!({
        "$wbEncrypted": 1,
        "envelope": B64_STD.encode(env.to_string().as_bytes()),
    })
}

fn find_header<'a>(hdrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    hdrs.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

#[tokio::test]
async fn sim_workbuddy_oauth_state_poll_3_surfaces_encrypted_harvest_and_11128_sanitizer() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(WorkBuddyWave3State::default());

    let app = Router::new()
        .route(
            "/v2/plugin/auth/state",
            post(|State(st): State<Arc<WorkBuddyWave3State>>, uri: Uri| async move {
                st.state_hits.fetch_add(1, Ordering::SeqCst);
                let params = parse_query_params(&uri);
                if params.get("platform").map(String::as_str) != Some("CLI") {
                    st.fail(format!(
                        "expected auth/state ?platform=CLI, got {:?}",
                        params.get("platform")
                    ));
                }
                Json(json!({
                    "code": 0,
                    "data": {
                        "state": "st_cli_1",
                        "authUrl": "https://www.codebuddy.cn/login?state=st_cli_1"
                    }
                }))
            }),
        )
        .route(
            "/v2/plugin/auth/token",
            get(|State(st): State<Arc<WorkBuddyWave3State>>, uri: Uri, headers: HeaderMap| async move {
                let n = st.token_polls.fetch_add(1, Ordering::SeqCst) + 1;
                let params = parse_query_params(&uri);
                if params.get("state").map(String::as_str) != Some("st_cli_1") {
                    st.fail(format!(
                        "expected auth/token ?state=st_cli_1, got {:?}",
                        params.get("state")
                    ));
                }
                if headers.get("x-domain").is_some() {
                    st.fail("auth/token polling must NOT send X-Domain header");
                }
                if n == 1 {
                    Json(json!({ "code": 11217, "msg": "waiting for user authorization" }))
                } else {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "accessToken": "wb_cli_access_tok_1",
                            "refreshToken": "wb_cli_refresh_tok_1",
                            "expiresIn": 2592000,
                            "domain": "www.codebuddy.cn"
                        }
                    }))
                }
            }),
        )
        .route(
            "/v2/plugin/account",
            get(|State(st): State<Arc<WorkBuddyWave3State>>, headers: HeaderMap| async move {
                st.account_hits.fetch_add(1, Ordering::SeqCst);
                if header_str(&headers, "authorization") != "Bearer wb_cli_access_tok_1" {
                    st.fail(format!(
                        "unexpected account Authorization: {}",
                        header_str(&headers, "authorization")
                    ));
                }
                Json(json!({
                    "code": 0,
                    "data": {
                        "uid": "wb_uid_1",
                        "nickname": "CLITester"
                    }
                }))
            }),
        )
        .route(
            "/workbuddy.ai/v2/chat/completions",
            post(
                |State(st): State<Arc<WorkBuddyWave3State>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.chat_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "x-conversation-id") != "conv_wb_global_42" {
                        st.fail(format!(
                            "expected X-Conversation-ID == conv_wb_global_42, got {:?}",
                            header_str(&headers, "x-conversation-id")
                        ));
                    }
                    let msgs = body
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if msgs.len() < 2 {
                        st.fail(format!(
                            "Global WorkBuddy must prepend system message before user message, got {msgs:?}"
                        ));
                    } else {
                        if msgs[0].get("role").and_then(Value::as_str) != Some("system") {
                            st.fail(format!(
                                "expected messages[0].role == system, got {:?}",
                                msgs[0]
                            ));
                        }
                        let user_text = msgs[1]
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !user_text.contains("11-128") || user_text.contains("11128") {
                            st.fail(format!(
                                "expected 11128 sanitizer rewrite to 11-128, got: {user_text}"
                            ));
                        }
                    }
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl_wb_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Sanitized \"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl_wb_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"global ok\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl_wb_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(app).await;

    // 1. OAuth start -> poll #1 (Pending on 11217) -> poll #2 (Completed + account profile)
    let started = workbuddy::start_oauth_login("cn", Some("codebuddy-cli"), None, Some(&origin))
        .await
        .expect("workbuddy start_oauth_login");
    assert_eq!(started.state, "st_cli_1");
    assert_eq!(started.client_surface, "codebuddy-cli");
    assert_eq!(started.realm, "cn");
    assert_eq!(state.state_hits.load(Ordering::SeqCst), 1);

    let poll1 = workbuddy::poll_oauth_login(
        &started.state,
        &started.realm,
        Some("codebuddy-cli"),
        &started.base_url,
        None,
    )
    .await
    .expect("workbuddy poll #1");
    assert!(
        matches!(poll1, workbuddy::WorkBuddyOAuthPoll::Pending),
        "1st poll (code 11217) must be Pending"
    );

    let poll2 = workbuddy::poll_oauth_login(
        &started.state,
        &started.realm,
        Some("codebuddy-cli"),
        &started.base_url,
        None,
    )
    .await
    .expect("workbuddy poll #2");
    let creds = match poll2 {
        workbuddy::WorkBuddyOAuthPoll::Completed {
            credentials,
            display_name,
            ..
        } => {
            assert_eq!(display_name.as_deref(), Some("CLITester"));
            credentials
        }
        other => panic!("2nd poll must complete OAuth, got: {other:?}"),
    };
    assert_eq!(creds.client_surface.as_deref(), Some("codebuddy-cli"));
    assert_eq!(creds.uid.as_deref(), Some("wb_uid_1"));
    assert_eq!(creds.access_token, "wb_cli_access_tok_1");
    assert_eq!(creds.refresh_token.as_deref(), Some("wb_cli_refresh_tok_1"));
    assert_eq!(state.token_polls.load(Ordering::SeqCst), 2);
    assert_eq!(state.account_hits.load(Ordering::SeqCst), 1);

    // 2. Verify 3 coherent client surface header profiles (zero cross-surface header mixing)
    let cli_raw = creds.to_stored_json();
    let cli_hdrs = workbuddy::build_headers_for_scope_with_conv(
        "https://www.codebuddy.cn",
        &cli_raw,
        None,
        Some("conv_cli_1"),
    );
    assert_eq!(find_header(&cli_hdrs, "X-IDE-Type"), Some("cli"));
    assert_eq!(
        find_header(&cli_hdrs, "X-Feature-Module"),
        Some("cli_local")
    );
    assert_eq!(
        find_header(&cli_hdrs, "User-Agent"),
        Some("CLI/2.185.0 CodeBuddy/2.185.0")
    );
    assert_eq!(
        find_header(&cli_hdrs, "X-Conversation-ID"),
        Some("conv_cli_1")
    );

    let desktop_raw = json!({
        "accessToken": "wb_desk_tok",
        "uid": "wb_desk_uid",
        "clientSurface": "workbuddy"
    })
    .to_string();
    let desktop_hdrs = workbuddy::build_headers_for_scope_with_conv(
        "https://www.workbuddy.cn",
        &desktop_raw,
        None,
        Some("conv_desk_1"),
    );
    assert_eq!(find_header(&desktop_hdrs, "X-IDE-Type"), Some("WorkBuddy"));
    assert_eq!(
        find_header(&desktop_hdrs, "X-Feature-Module"),
        None,
        "WorkBuddy Desktop must NOT emit CLI-only X-Feature-Module"
    );

    let ide_raw = json!({
        "accessToken": "wb_ide_tok",
        "uid": "wb_ide_uid",
        "clientSurface": "codebuddy-ide"
    })
    .to_string();
    let ide_hdrs = workbuddy::build_headers_for_scope_with_conv(
        "https://www.codebuddy.cn",
        &ide_raw,
        None,
        Some("conv_ide_1"),
    );
    assert_eq!(find_header(&ide_hdrs, "X-IDE-Type"), Some("VSCode"));
    assert_eq!(
        find_header(&ide_hdrs, "X-Feature-Module"),
        None,
        "CodeBuddy IDE must NOT emit CLI-only X-Feature-Module"
    );

    // 3. Verify `$wbEncrypted:1` AES-256-GCM + WB-AAD\0 + Node Buffer transparent harvest decryption
    let token_bytes: Vec<u8> = b"harvested_wb_secret_tok".to_vec();
    let inner_payload = json!({
        "accessToken": { "type": "Buffer", "data": token_bytes },
        "uid": "wb_harvest_uid_9"
    })
    .to_string();
    let encrypted_envelope = encrypt_wb_at_rest_envelope(&inner_payload);
    let decrypted = workbuddy::decrypt_wb_encrypted_value(&encrypted_envelope)
        .expect("$wbEncrypted:1 envelope must decrypt cleanly");
    assert_eq!(
        decrypted.get("accessToken").and_then(Value::as_str),
        Some("harvested_wb_secret_tok")
    );
    assert_eq!(
        decrypted.get("uid").and_then(Value::as_str),
        Some("wb_harvest_uid_9")
    );

    // 4. Real HTTP/SSE wire::execute against Global base -> prepends system, rewrites 11128 -> 11-128,
    // forwards X-Conversation-ID, and streams cleanly.
    let global_base = format!("{origin}/workbuddy.ai");
    let target = wire::Target {
        name: "WorkBuddy Global Sim".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some("workbuddy:sim_global_1".to_string()),
        base_url: global_base,
        api_key: cli_raw,
        format: ApiFormat::Workbuddy,
        auth: AuthField::AuthToken,
        upstream_model: "gpt-5.4".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let req = ChatRequest {
        model: "gpt-5.4".to_string(),
        messages: vec![Message::text(Role::User, "Please diagnose error 11128 now")],
        conversation_id: Some("conv_wb_global_42".to_string()),
        ..Default::default()
    };

    let mut streamed = String::new();
    let completion = wire::execute(&target, &req, &mut |d| {
        if let Delta::Text(t) = d {
            streamed.push_str(&t);
        }
    })
    .await
    .expect("WorkBuddy Global wire::execute must stream cleanly");
    assert_eq!(streamed, "Sanitized global ok");
    assert_eq!(completion.text, "Sanitized global ok");
    assert_eq!(state.chat_hits.load(Ordering::SeqCst), 1);

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "WorkBuddy Wave-3 mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 9. Doubao 10082 no-hang + SSE_ACK conv reuse + CoT isolation + 710020202 clear + commerce quota
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DoubaoWave3State {
    completion_turns: AtomicUsize,
    commerce_quota_hits: AtomicUsize,
    assertions: Mutex<Vec<String>>,
}

impl DoubaoWave3State {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

#[tokio::test]
async fn sim_doubao_10082_no_hang_sse_ack_reuse_cot_isolation_and_commerce_quota() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(DoubaoWave3State::default());

    let app = Router::new()
        .route(
            "/chat/completion",
            post(
                |State(st): State<Arc<DoubaoWave3State>>, Json(body): Json<Value>| async move {
                    let turn = st.completion_turns.fetch_add(1, Ordering::SeqCst) + 1;
                    if turn == 1 {
                        if body
                            .pointer("/option/need_create_conversation")
                            .and_then(Value::as_bool)
                            != Some(true)
                        {
                            st.fail(format!(
                                "Turn 1 expected option.need_create_conversation == true, got {body}"
                            ));
                        }
                        let (tx, rx) = tokio::sync::mpsc::channel::<
                            std::result::Result<bytes::Bytes, std::io::Error>,
                        >(16);
                        tokio::spawn(async move {
                            let frames = [
                                "event: SSE_ACK\ndata: {\"ack_client_meta\":{\"conversation_id\":\"conv_reuse_99\"}}\n\n",
                                "event: STREAM_CHUNK\ndata: {\"message_id\":\"m1\",\"patch_op\":[{\"patch_type\":0,\"patch_value\":{\"content_block\":[{\"block_type\":10040,\"block_id\":\"blk_think_1\",\"content\":{\"thinking_block\":{\"streaming_title\":\"思考中\"}}}]}}]}\n\n",
                                "event: STREAM_CHUNK\ndata: {\"message_id\":\"m1\",\"patch_op\":[{\"patch_type\":0,\"patch_value\":{\"content_block\":[{\"block_type\":10040,\"block_id\":\"blk_think_1\",\"content\":{\"thinking_block\":{\"text\":\"real thought\"}}}]}}]}\n\n",
                                "event: CHUNK_DELTA\ndata: {\"message_id\":\"m1\",\"block_id\":\"blk_think_1\",\"text\":\" more thought\"}\n\n",
                                "event: STREAM_CHUNK\ndata: {\"message_id\":\"m1\",\"patch_op\":[{\"patch_type\":0,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"block_id\":\"blk_text_1\",\"content\":{\"text_block\":{\"text\":\"Hello\"}}}]}}]}\n\n",
                                "event: STREAM_CHUNK\ndata: {\"message_id\":\"m1\",\"patch_op\":[{\"patch_type\":0,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"block_id\":\"blk_text_1\",\"content\":{\"text_block\":{\"text\":\"Hello world\"}}}]}}]}\n\n",
                                "event: STREAM_CHUNK\ndata: {\"message_id\":\"m1\",\"patch_op\":[{\"patch_type\":0,\"patch_value\":{\"content_block\":[{\"block_type\":10082,\"block_id\":\"blk_ask_1\",\"content\":{\"interaction_ask_block\":{\"questions\":[{\"title\":\"Which option?\"}]}}}]}}]}\n\n",
                            ];
                            for frame in frames {
                                if tx.send(Ok(bytes::Bytes::from_static(frame.as_bytes()))).await.is_err() {
                                    return;
                                }
                            }
                            // Intentionally keep socket open WITHOUT SSE_REPLY_END to prove 10082 exits immediately!
                            tokio::time::sleep(Duration::from_secs(15)).await;
                            drop(tx);
                        });
                        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Body::from_stream(stream))
                            .unwrap()
                    } else if turn == 2 {
                        // Stateless isolation invariant (FIX-3): encode_doubao carries full
                        // multi-turn history in the prompt and MUST keep conversation_id empty
                        // with need_create_conversation == true so concurrent clients sharing a
                        // Doubao pool account never leak server-side context across sessions.
                        if !body
                            .pointer("/client_meta/conversation_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .is_empty()
                        {
                            st.fail(format!(
                                "Turn 2 expected stateless client_meta.conversation_id == \"\", got {:?}",
                                body.pointer("/client_meta/conversation_id")
                            ));
                        }
                        if body
                            .pointer("/option/need_create_conversation")
                            .and_then(Value::as_bool)
                            != Some(true)
                        {
                            st.fail(format!(
                                "Turn 2 expected stateless option.need_create_conversation == true, got {:?}",
                                body.pointer("/option/need_create_conversation")
                            ));
                        }
                        let raw_prompt = body.to_string();
                        if !raw_prompt.contains("Hello world") || !raw_prompt.contains("Option A") {
                            st.fail(format!(
                                "Turn 2 expected multi-turn history carried in prompt, got {raw_prompt}"
                            ));
                        }
                        let sse = concat!(
                            "event: CHUNK_DELTA\n",
                            "data: {\"text\":\"Followup ok\"}\n\n",
                            "event: SSE_REPLY_END\n",
                            "data: {\"msg_finish_attr\":{\"brief\":\"Followup ok\"}}\n\n",
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    } else {
                        let err_json = json!({
                            "error_code": 710020202,
                            "error_msg": "common invalid param"
                        })
                        .to_string();
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(Body::from(err_json))
                            .unwrap()
                    }
                },
            ),
        )
        .route(
            "/alice/commerce/sale/subscription/quota/summary/",
            post(|State(st): State<Arc<DoubaoWave3State>>| async move {
                st.commerce_quota_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "membership_window_limit_section": {
                            "window_limit_groups": [{
                                "feature_group_name": "Pro",
                                "window_limits": [{
                                    "window_type": 2,
                                    "total_quota": 500,
                                    "remaining_quota": 420,
                                    "usage_exhausted": false
                                }]
                            }]
                        }
                    }
                }))
            }),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(app).await;
    let svc = make_gateway_service();

    let scope = "doubao:wave3_sim_10082";
    doubao::clear_conversation_id(scope, "");

    let target = wire::Target {
        name: "Doubao Wave3 Sim".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some(scope.to_string()),
        base_url: origin.clone(),
        api_key: "multi_sids=999111%3Asess_w3; sessionid=sess_w3; sid_tt=sid_w3".to_string(),
        format: ApiFormat::Doubao,
        auth: AuthField::AuthToken,
        upstream_model: "doubao-2.1-pro".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };

    // Turn 1: must complete in < 3s despite open socket without SSE_REPLY_END!
    let req1 = ChatRequest {
        model: "doubao-2.1-pro".to_string(),
        messages: vec![Message::text(Role::User, "Hello?")],
        ..Default::default()
    };
    let mut thinking_buf = String::new();
    let mut answer_buf = String::new();
    let turn1_res = tokio::time::timeout(
        Duration::from_secs(3),
        wire::execute(&target, &req1, &mut |d| match d {
            Delta::Thinking(t) => thinking_buf.push_str(&t),
            Delta::Text(t) => answer_buf.push_str(&t),
            _ => {}
        }),
    )
    .await
    .expect("Turn 1 must finish in < 3s (10082 must NOT hang waiting for SSE_REPLY_END)")
    .expect("Turn 1 wire::execute should succeed");

    assert!(
        thinking_buf.contains("real thought more thought"),
        "thinking must concatenate 10040 + CHUNK_DELTA with thinking block_id, got: {thinking_buf:?}"
    );
    assert!(
        !thinking_buf.contains("思考中"),
        "thinking must filter UI placeholder '思考中', got: {thinking_buf:?}"
    );
    assert!(
        !answer_buf.contains("real thought") && !answer_buf.contains("more thought"),
        "CoT thinking must NEVER leak into answer text, got: {answer_buf:?}"
    );
    assert!(
        answer_buf.contains("Hello world"),
        "answer must contain cumulative replacement 'Hello world', got: {answer_buf:?}"
    );
    assert_eq!(
        answer_buf.matches("Hello").count(),
        1,
        "cumulative replace must NOT duplicate 'Hello', got: {answer_buf:?}"
    );
    assert!(turn1_res.text.contains("Hello world"));
    assert_eq!(
        doubao::cached_conversation_id(scope, "doubao-2.1-pro").as_deref(),
        Some("conv_reuse_99"),
        "SSE_ACK conversation_id must be cached for reuse"
    );

    // Turn 2: multi-turn continuation stays stateless (empty conversation_id + full prompt context)
    let req2 = ChatRequest {
        model: "doubao-2.1-pro".to_string(),
        messages: vec![
            Message::text(Role::User, "Hello?"),
            Message::text(Role::Assistant, "Hello world"),
            Message::text(Role::User, "Option A"),
        ],
        ..Default::default()
    };
    let mut turn2_text = String::new();
    wire::execute(&target, &req2, &mut |d| {
        if let Delta::Text(t) = d {
            turn2_text.push_str(&t);
        }
    })
    .await
    .expect("Turn 2 should succeed");
    assert_eq!(turn2_text, "Followup ok");

    // Turn 3: 710020202 -> BadRequest (400, NOT RateLimit) AND clears cached_conversation_id!
    let req3 = ChatRequest {
        model: "doubao-2.1-pro".to_string(),
        messages: vec![
            Message::text(Role::User, "Hello?"),
            Message::text(Role::Assistant, "Hello world"),
            Message::text(Role::User, "Option A"),
            Message::text(Role::Assistant, "Followup ok"),
            Message::text(Role::User, "Trigger stale conv"),
        ],
        ..Default::default()
    };
    let err3 = wire::execute(&target, &req3, &mut |_| {})
        .await
        .expect_err("Turn 3 (710020202) must return error");
    assert_eq!(
        err3.kind,
        UpstreamKind::BadRequest,
        "710020202 must classify as BadRequest (NEVER RateLimit), got: {err3:?}"
    );
    assert_eq!(err3.status, 400);
    assert!(
        doubao::cached_conversation_id(scope, "doubao-2.1-pro").is_none(),
        "710020202 must clear stale cached_conversation_id"
    );

    // Commerce quota primary endpoint verification via keepalive_run_daily_now
    let prov = save_pool_provider(
        &svc,
        "Doubao Commerce Quota Sim",
        &origin,
        ApiFormat::Doubao,
        "multi_sids=999111%3Asess_w3; sessionid=sess_w3; sid_tt=sid_w3",
        vec!["doubao-2.1-pro"],
    );
    let q_rep = svc
        .keepalive_run_daily_now(Some("doubao"), Some("credits_sync"), Some(&prov.id))
        .await;
    assert_eq!(q_rep.done, 1);
    assert!(
        state.commerce_quota_hits.load(Ordering::SeqCst) >= 1,
        "credits_sync must hit primary /alice/commerce/sale/subscription/quota/summary/"
    );
    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let bal = ledger
        .get(&daily_tasks::ledger_key("doubao", &prov.id, "credits_sync"))
        .and_then(|e| e.balance_text.as_deref())
        .expect("Doubao commerce quota balance_text in daily_ledger");
    assert!(
        bal.contains("420"),
        "expected commerce quota 420 recorded in ledger, got: {bal}"
    );

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "Doubao Wave-3 mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 10. Trae + CodeArts DPoP/APIG.0602 + Raccoon + Loomy HMAC-SHA1 + Kimi Code OAuth/Quota
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MultiChannelWave3State {
    trae_exchange_hits: AtomicUsize,
    trae_userinfo_hits: AtomicUsize,
    codearts_token_hits: AtomicUsize,
    codearts_chat_hits: AtomicUsize,
    raccoon_login_hits: AtomicUsize,
    raccoon_userinfo_hits: AtomicUsize,
    loomy_send_hits: AtomicUsize,
    loomy_verify_hits: AtomicUsize,
    kimi_usage_hits: AtomicUsize,
    kimi_seen_device_id: Mutex<Option<String>>,
    assertions: Mutex<Vec<String>>,
}

impl MultiChannelWave3State {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

#[tokio::test]
async fn sim_trae_codearts_dpop_raccoon_loomy_and_kimicode_oauth_and_quota() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(MultiChannelWave3State::default());

    let app = Router::new()
        // --- Trae OAuth ---
        .route(
            "/trae/api/v3/oauth/ExchangeToken",
            post(|State(st): State<Arc<MultiChannelWave3State>>, Json(body): Json<Value>| async move {
                st.trae_exchange_hits.fetch_add(1, Ordering::SeqCst);
                if body.get("AuthCode").and_then(Value::as_str) != Some("trae_code_1") {
                    st.fail(format!("Trae ExchangeToken AuthCode mismatch: {body}"));
                }
                if body
                    .get("CodeVerifier")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.is_empty())
                {
                    st.fail("Trae ExchangeToken missing CodeVerifier");
                }
                if body
                    .pointer("/DeviceInfo/DevicePublicKey")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !s.contains("PUBLIC KEY"))
                {
                    st.fail("Trae ExchangeToken missing PEM DevicePublicKey");
                }
                Json(json!({
                    "Result": {
                        "Token": "trae_jwt_tok_1",
                        "RefreshToken": "trae_rt_1",
                        "UserID": "trae_uid_1"
                    }
                }))
            }),
        )
        .route(
            "/cloudide/api/v3/trae/GetUserInfo",
            post(|State(st): State<Arc<MultiChannelWave3State>>, headers: HeaderMap| async move {
                st.trae_userinfo_hits.fetch_add(1, Ordering::SeqCst);
                if header_str(&headers, "x-cloudide-token") != "trae_jwt_tok_1" {
                    st.fail(format!(
                        "Trae GetUserInfo missing X-Cloudide-Token: {}",
                        header_str(&headers, "x-cloudide-token")
                    ));
                }
                Json(json!({
                    "Result": {
                        "UserID": "trae_uid_1",
                        "Email": "trae_ide_tester@example.com"
                    }
                }))
            }),
        )
        // --- CodeArts DPoP OAuth + APIG.0602 HTTP 400 ---
        .route(
            "/v1/oauth2/tokens",
            post(
                |State(st): State<Arc<MultiChannelWave3State>>,
                 headers: HeaderMap,
                 body: String| async move {
                    st.codearts_token_hits.fetch_add(1, Ordering::SeqCst);
                    let dpop = header_str(&headers, "dpop");
                    let parts: Vec<&str> = dpop.split('.').collect();
                    if parts.len() != 3 {
                        st.fail(format!("CodeArts DPoP must be 3-part JWT, got: {dpop}"));
                    } else if let Ok(hdr_bytes) = URL_SAFE_NO_PAD.decode(parts[0]) {
                        if let Ok(hdr_json) = serde_json::from_slice::<Value>(&hdr_bytes) {
                            if hdr_json.get("alg").and_then(Value::as_str) != Some("ES256") {
                                st.fail(format!("CodeArts DPoP alg must be ES256: {hdr_json}"));
                            }
                            if hdr_json.get("typ").and_then(Value::as_str) != Some("dpop+jwt") {
                                st.fail(format!("CodeArts DPoP typ must be dpop+jwt: {hdr_json}"));
                            }
                            if hdr_json.get("jwk").and_then(Value::as_object).is_none() {
                                st.fail(format!("CodeArts DPoP missing jwk header: {hdr_json}"));
                            }
                        } else {
                            st.fail("CodeArts DPoP header JSON invalid");
                        }
                    } else {
                        st.fail("CodeArts DPoP header base64url invalid");
                    }
                    if !body.contains("code_verifier=") || !body.contains("code=ca_code_9") {
                        st.fail(format!("CodeArts token form missing code_verifier/code: {body}"));
                    }
                    Json(json!({
                        "access_key_id": "AK_CA_SIM_1",
                        "secret_access_key": "SK_CA_SIM_1",
                        "security_token": "STS_CA_SIM_1",
                        "refresh_token": "RT_CA_SIM_1"
                    }))
                },
            ),
        )
        .route(
            "/api/v2/chat/completions",
            post(|State(st): State<Arc<MultiChannelWave3State>>| async move {
                st.codearts_chat_hits.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "error_code": "APIG.0602",
                            "error_msg": "Temporary security token expired"
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }),
        )
        // --- Raccoon Loopback OAuth ---
        .route(
            "/api/web/auth/v1/login_with_authorization_code",
            post(|State(st): State<Arc<MultiChannelWave3State>>, Json(body): Json<Value>| async move {
                st.raccoon_login_hits.fetch_add(1, Ordering::SeqCst);
                if body.get("authorization_code").and_then(Value::as_str) != Some("rac_code_42") {
                    st.fail(format!("Raccoon authorization_code mismatch: {body}"));
                }
                Json(json!({
                    "code": 0,
                    "data": {
                        "access_token": "rac_at_42",
                        "refresh_token": "rac_rt_42",
                        "expires_in": 3600
                    }
                }))
            }),
        )
        .route(
            "/api/web/auth/v1/user_info",
            get(|State(st): State<Arc<MultiChannelWave3State>>, headers: HeaderMap| async move {
                st.raccoon_userinfo_hits.fetch_add(1, Ordering::SeqCst);
                if header_str(&headers, "authorization") != "Bearer rac_at_42" {
                    st.fail(format!(
                        "Raccoon user_info Authorization mismatch: {}",
                        header_str(&headers, "authorization")
                    ));
                }
                Json(json!({
                    "code": 0,
                    "data": {
                        "office_identity": "org_42",
                        "trusted_device": { "device_id": "rac_dev_42" }
                    }
                }))
            }),
        )
        .route(
            "/api/web/auth/v1/devices_current_bind",
            post(|| async { Json(json!({ "code": 0, "data": { "device_id": "rac_dev_42" } })) }),
        )
        .route(
            "/api/web/desktop/v1/login/points/grant",
            post(|| async { Json(json!({ "code": 0, "data": {} })) }),
        )
        // --- Loomy HMAC-SHA1 SMS Login ---
        .route(
            "/login/phone/sendMsgCode",
            post(
                |State(st): State<Arc<MultiChannelWave3State>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.loomy_send_hits.fetch_add(1, Ordering::SeqCst);
                    let auth = header_str(&headers, "authorization");
                    if !auth.starts_with("account 2thryby66wxi53sk:")
                        || auth.len() <= "account 2thryby66wxi53sk:".len() + 8
                    {
                        st.fail(format!(
                            "Loomy sendMsgCode missing HMAC-SHA1 Authorization header: {auth}"
                        ));
                    }
                    if body.pointer("/param/phone").and_then(Value::as_str) != Some("13800138000") {
                        st.fail(format!("Loomy sendMsgCode phone mismatch: {body}"));
                    }
                    Json(json!({
                        "code": "000000",
                        "data": { "msgid": "loomy_msgid_77" }
                    }))
                },
            ),
        )
        .route(
            "/login/phone/checkCode",
            post(
                |State(st): State<Arc<MultiChannelWave3State>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.loomy_verify_hits.fetch_add(1, Ordering::SeqCst);
                    let auth = header_str(&headers, "authorization");
                    if !auth.starts_with("account 2thryby66wxi53sk:")
                        || auth.len() <= "account 2thryby66wxi53sk:".len() + 8
                    {
                        st.fail(format!(
                            "Loomy checkCode missing HMAC-SHA1 Authorization header: {auth}"
                        ));
                    }
                    if body.pointer("/param/msgid").and_then(Value::as_str)
                        != Some("loomy_msgid_77")
                        || body.pointer("/param/mcode").and_then(Value::as_str) != Some("654321")
                    {
                        st.fail(format!("Loomy checkCode body mismatch: {body}"));
                    }
                    Json(json!({
                        "code": "000000",
                        "data": {
                            "session": "loomy_sess_77",
                            "userid": "loomy_uid_77"
                        }
                    }))
                },
            ),
        )
        // --- Kimi Code /coding/v1/usages ---
        .route(
            "/coding/v1/usages",
            get(|State(st): State<Arc<MultiChannelWave3State>>, headers: HeaderMap| async move {
                st.kimi_usage_hits.fetch_add(1, Ordering::SeqCst);
                let dev_id = header_str(&headers, "x-msh-device-id");
                *st.kimi_seen_device_id.lock().unwrap() = Some(dev_id);
                if header_str(&headers, "authorization") != "Bearer kimi_at_sim_99" {
                    st.fail(format!(
                        "Kimi usages Authorization mismatch: {}",
                        header_str(&headers, "authorization")
                    ));
                }
                Json(json!({
                    "limits": [
                        {
                            "window": { "duration": 300, "timeUnit": "TIME_UNIT_MINUTE" },
                            "detail": { "limit": 100, "used": 20, "remaining": 80 }
                        },
                        {
                            "window": { "duration": 7, "timeUnit": "TIME_UNIT_DAY" },
                            "detail": { "limit": 1000, "used": 150, "remaining": 850 }
                        }
                    ]
                }))
            }),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(app).await;

    // 1. Trae OAuth PKCE + P-256 device keypair + GetUserInfo
    let trae_start =
        trae::prepare_oauth_login("cn", Some("trae-ide"), 18080).expect("trae prepare_oauth_login");
    let trae_cb = format!(
        "http://127.0.0.1:18080/authorize?code=trae_code_1&state={}",
        trae_start.state
    );
    let trae_creds = trae::complete_oauth_callback(&trae_start, &trae_cb, None, Some(&origin))
        .await
        .expect("trae complete_oauth_callback");
    assert_eq!(trae_creds.token, "trae_jwt_tok_1");
    assert_eq!(trae_creds.refresh_token.as_deref(), Some("trae_rt_1"));
    assert_eq!(trae_creds.client_surface.as_deref(), Some("trae-ide"));
    assert_eq!(
        trae_creds.device_private_key_pem.as_deref(),
        Some(trae_start.device_private_key_pem.as_str())
    );
    assert_eq!(trae_creds.user_id.as_deref(), Some("trae_uid_1"));
    assert_eq!(
        trae_creds.email.as_deref(),
        Some("trae_ide_tester@example.com")
    );
    assert_eq!(state.trae_exchange_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.trae_userinfo_hits.load(Ordering::SeqCst), 1);

    // 2. CodeArts OAuth PKCE + ES256 DPoP + HTTP 400 APIG.0602 -> UpstreamKind::Auth (401)
    let ca_start = codearts::prepare_oauth_login(18421).expect("codearts prepare_oauth_login");
    let ca_creds = codearts::complete_oauth_callback(
        &ca_start,
        "http://127.0.0.1:18421/oauth/callback?code=ca_code_9",
        None,
        Some(&format!("{origin}/v1/oauth2/tokens")),
    )
    .await
    .expect("codearts complete_oauth_callback");
    assert!(
        ca_creds.dpop_private_key_jwk.is_some(),
        "CodeArts credentials must persist dpop_private_key_jwk"
    );
    assert_eq!(
        ca_creds.code_verifier.as_deref(),
        Some(ca_start.code_verifier.as_str())
    );
    assert_eq!(state.codearts_token_hits.load(Ordering::SeqCst), 1);

    let ca_target = wire::Target {
        name: "CodeArts APIG.0602 Sim".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some("codearts:sim_apig_0602".to_string()),
        base_url: origin.clone(),
        api_key: serde_json::to_string(&ca_creds).expect("serialize CodeArtsCredentials"),
        format: ApiFormat::Codearts,
        auth: AuthField::AuthToken,
        upstream_model: "deepseek-v3.2".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let ca_req = ChatRequest {
        model: "deepseek-v3.2".to_string(),
        messages: vec![Message::text(Role::User, "hi")],
        ..Default::default()
    };
    let ca_err = wire::execute(&ca_target, &ca_req, &mut |_| {})
        .await
        .expect_err("HTTP 400 APIG.0602 must fail as Auth");
    assert_eq!(
        ca_err.kind,
        UpstreamKind::Auth,
        "CodeArts HTTP 400 APIG.0602 must classify as UpstreamKind::Auth, got: {ca_err:?}"
    );
    assert_eq!(ca_err.status, 401);
    assert_eq!(state.codearts_chat_hits.load(Ordering::SeqCst), 1);

    // 3. Raccoon Loopback OAuth -> persists office_identity & emits X-Org-Code
    let rac_start = raccoon::prepare_loopback_oauth(18422);
    let rac_cb = format!(
        "http://127.0.0.1:18422/auth/callback?authorization_code=rac_code_42&state={}",
        rac_start.state
    );
    let rac_creds =
        raccoon::complete_loopback_oauth(&rac_cb, &rac_start.state, None, Some(&origin))
            .await
            .expect("raccoon complete_loopback_oauth");
    assert_eq!(rac_creds.office_identity.as_deref(), Some("org_42"));
    let rac_hdrs = raccoon::build_headers(&rac_creds);
    assert_eq!(
        find_header(&rac_hdrs, "X-Org-Code"),
        Some("org_42"),
        "Raccoon build_headers must send X-Org-Code: org_42"
    );
    assert_eq!(state.raccoon_login_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.raccoon_userinfo_hits.load(Ordering::SeqCst), 1);

    // 4. Loomy SMS HMAC-SHA1 sendMsgCode + checkCode
    let msgid = loomy::sms_send_code("13800138000", None, Some(&origin))
        .await
        .expect("loomy sms_send_code");
    assert_eq!(msgid, "loomy_msgid_77");
    let loomy_creds = loomy::sms_login_verify("13800138000", "654321", &msgid, None, Some(&origin))
        .await
        .expect("loomy sms_login_verify");
    assert_eq!(loomy_creds.session, "loomy_sess_77");
    assert_eq!(loomy_creds.userid.as_deref(), Some("loomy_uid_77"));
    assert_eq!(state.loomy_send_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.loomy_verify_hits.load(Ordering::SeqCst), 1);

    // 5. Kimi Code /coding/v1/usages -> daily_ledger + OAuth-bound device_id beats pinned_machine_id
    let svc = make_gateway_service();
    let future_ms = 4_102_444_800_000i64; // 2100-01-01 UTC
    let kimi_cred_json = json!({
        "access_token": "kimi_at_sim_99",
        "refresh_token": "kimi_rt_sim_99",
        "expires_at": future_ms,
        "device_id": "oauth_bound_kimi_dev_777"
    })
    .to_string();
    let kimi_prov = save_pool_provider(
        &svc,
        "Kimi Code Sim",
        &origin,
        ApiFormat::Kimicode,
        &kimi_cred_json,
        vec!["kimi-for-coding"],
    );

    // Explicitly pin a DIFFERENT machine ID for this Kimi Code account; OAuth-bound device_id must win!
    let mut pins = HashMap::new();
    pins.insert(
        format!("kimicode:{}", kimi_prov.id),
        "different_pinned_machine_999".to_string(),
    );
    pins.insert(
        kimi_prov.id.clone(),
        "different_pinned_machine_999".to_string(),
    );
    outbound::set_account_machine_pins(pins);

    let kimi_rep = svc
        .keepalive_run_daily_now(Some("kimicode"), Some("credits_sync"), Some(&kimi_prov.id))
        .await;
    assert_eq!(kimi_rep.done, 1);
    assert_eq!(state.kimi_usage_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        state.kimi_seen_device_id.lock().unwrap().as_deref(),
        Some("oauth_bound_kimi_dev_777"),
        "Kimi Code must send OAuth-bound device_id in X-Msh-Device-Id even when pinned_machine_id differs"
    );
    let ledger = daily_tasks::load_daily_ledger(&svc.db);
    let kimi_bal = ledger
        .get(&daily_tasks::ledger_key(
            "kimicode",
            &kimi_prov.id,
            "credits_sync",
        ))
        .and_then(|e| e.balance_text.as_deref())
        .expect("Kimi Code balance_text in daily_ledger");
    assert!(
        kimi_bal.contains("80/100") && kimi_bal.contains("850/1000"),
        "expected Kimi 5h 80/100 and weekly 850/1000 in ledger, got: {kimi_bal}"
    );

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "Multi-channel Wave-3 mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 11. WorkBuddy 11140 dual semantics (60s soft rate-limit vs 24h restricted) & 11158 + CodeArts TM.00001041
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ErrorClassWave3State {
    wb_hits: AtomicUsize,
    ca_hits: AtomicUsize,
}

#[tokio::test]
async fn sim_workbuddy_11140_dual_semantics_and_codearts_concurrent_tm_1041_e2e() {
    let _guard = enter_sim_env().await;

    let state = Arc::new(ErrorClassWave3State::default());

    let app = Router::new()
        .route(
            "/v2/chat/completions",
            post(|State(st): State<Arc<ErrorClassWave3State>>| async move {
                let n = st.wb_hits.fetch_add(1, Ordering::SeqCst) + 1;
                let body = match n {
                    1 => json!({
                        "code": 11140,
                        "choices": null,
                        "msg": "upstream rate-limit exceeded, try again later"
                    }),
                    2 => json!({
                        "code": 11140,
                        "choices": null,
                        "msg": "request illegal: account restricted"
                    }),
                    _ => json!({
                        "code": 11158,
                        "choices": null,
                        "msg": "free account cannot access pro model"
                    }),
                };
                Json(body)
            }),
        )
        .route(
            "/api/v2/chat/completions",
            post(|State(st): State<Arc<ErrorClassWave3State>>| async move {
                st.ca_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "error_code": "TM.00001041",
                    "error_msg": "concurrent session limit reached (max 3)"
                }))
            }),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(app).await;

    let wb_target = wire::Target {
        name: "WorkBuddy Error Sim".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some("workbuddy:sim_err_1".to_string()),
        base_url: origin.clone(),
        api_key: json!({"accessToken": "wb_err_tok", "uid": "wb_err_uid"}).to_string(),
        format: ApiFormat::Workbuddy,
        auth: AuthField::AuthToken,
        upstream_model: "deepseek-v4-pro".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let wb_req = ChatRequest {
        model: "deepseek-v4-pro".to_string(),
        messages: vec![Message::text(Role::User, "ping")],
        ..Default::default()
    };

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    // 1. WorkBuddy 11140 soft rate-limit -> RateLimit + ~60s cooldown (NOT 24h!)
    let err_soft = wire::execute(&wb_target, &wb_req, &mut |_| {})
        .await
        .expect_err("WorkBuddy 11140 rate-limit must error");
    assert_eq!(err_soft.kind, UpstreamKind::RateLimit);
    let soft_delta_ms = err_soft
        .reset_at_ms
        .expect("soft 11140 must set reset_at_ms")
        - now_ms;
    assert!(
        (30_000..=120_000).contains(&soft_delta_ms),
        "soft 11140 cooldown must be ~60s (never 24h), got {soft_delta_ms}ms"
    );

    // 2. WorkBuddy 11140 account restricted -> Quota + ~24h cooldown
    let err_restricted = wire::execute(&wb_target, &wb_req, &mut |_| {})
        .await
        .expect_err("WorkBuddy 11140 restricted must error");
    assert_eq!(err_restricted.kind, UpstreamKind::Quota);
    let restricted_delta_ms = err_restricted
        .reset_at_ms
        .expect("restricted 11140 must set reset_at_ms")
        - now_ms;
    assert!(
        restricted_delta_ms > 80_000_000,
        "restricted 11140 cooldown must be ~24h, got {restricted_delta_ms}ms"
    );

    // 3. WorkBuddy 11158 free-tier entitlement gate -> ModelUnsupported
    let err_ent = wire::execute(&wb_target, &wb_req, &mut |_| {})
        .await
        .expect_err("WorkBuddy 11158 must error");
    assert_eq!(err_ent.kind, UpstreamKind::ModelUnsupported);
    assert_eq!(state.wb_hits.load(Ordering::SeqCst), 3);

    // 4. CodeArts HTTP 200 TM.00001041 -> RateLimit (429, 30s backoff)
    let ca_target = wire::Target {
        name: "CodeArts TM.00001041 Sim".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some("codearts:sim_tm_1041".to_string()),
        base_url: origin,
        api_key: json!({
            "access_key_id": "AK_TM_1",
            "secret_access_key": "SK_TM_1",
            "security_token": "STS_TM_1"
        })
        .to_string(),
        format: ApiFormat::Codearts,
        auth: AuthField::AuthToken,
        upstream_model: "deepseek-v3.2".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let ca_req = ChatRequest {
        model: "deepseek-v3.2".to_string(),
        messages: vec![Message::text(Role::User, "hi")],
        ..Default::default()
    };
    let ca_err = wire::execute(&ca_target, &ca_req, &mut |_| {})
        .await
        .expect_err("CodeArts TM.00001041 must error");
    assert_eq!(ca_err.kind, UpstreamKind::RateLimit);
    assert_eq!(ca_err.status, 429);
    assert_eq!(state.ca_hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 12. Wave-4 E2E: qwen-code, iFlow BXAuth exchange, Gemini v1beta & /v1/embeddings
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Wave4MockState {
    qwen_chat_hits: AtomicUsize,
    iflow_exchange_hits: AtomicUsize,
    iflow_chat_hits: AtomicUsize,
    gemini_chat_hits: AtomicUsize,
    emb_hits: AtomicUsize,
    assertions: Mutex<Vec<String>>,
}

impl Wave4MockState {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

#[tokio::test]
async fn sim_wave4_qwen_code_iflow_gemini_v1beta_and_embeddings() {
    use crate::channel::{self, ChannelRegistry};
    use crate::channel_store::ChannelStore;
    use crate::lane::Member;
    use crate::ledger::Ledger;
    use crate::provider::{self, ProviderLane};
    use crate::reqlog::RequestLog;
    use crate::server::{self, Gateway};
    use crate::sub_keys::{SubKeyInput, SubKeyStore};

    let _guard = enter_sim_env().await;

    let state = Arc::new(Wave4MockState::default());

    let mock_app = Router::new()
        .route(
            "/qwen/v1/chat/completions",
            post(
                |State(st): State<Arc<Wave4MockState>>, headers: HeaderMap| async move {
                    st.qwen_chat_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "x-dashscope-authtype") != "qwen-oauth" {
                        st.fail(format!(
                            "qwen-code missing X-DashScope-AuthType=qwen-oauth, got {:?}",
                            header_str(&headers, "x-dashscope-authtype")
                        ));
                    }
                    if header_str(&headers, "authorization") != "Bearer tok_w4_qwen" {
                        st.fail(format!(
                            "qwen-code unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if header_str(&headers, "x-dashscope-cachecontrol") != "enable" {
                        st.fail("qwen-code missing X-DashScope-CacheControl: enable");
                    }
                    if !header_str(&headers, "user-agent").starts_with("QwenCode/") {
                        st.fail(format!(
                            "qwen-code unexpected User-Agent: {:?}",
                            header_str(&headers, "user-agent")
                        ));
                    }
                    if header_str(&headers, "x-device-id").is_empty() {
                        st.fail("qwen-code missing X-Device-Id");
                    }
                    let sse = concat!(
                        "data: {\"id\":\"q1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                        "data: {\"id\":\"q1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Qwen\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/api/openapi/apikey",
            get(
                |State(st): State<Arc<Wave4MockState>>, headers: HeaderMap| async move {
                    st.iflow_exchange_hits.fetch_add(1, Ordering::SeqCst);
                    let cookie = header_str(&headers, "cookie");
                    if !cookie.contains("BXAuth=bx_w4_iflow") {
                        st.fail(format!(
                            "iflow exchange expected BXAuth=bx_w4_iflow cookie, got {cookie:?}"
                        ));
                    }
                    Json(json!({
                        "success": true,
                        "code": "0",
                        "data": {
                            "apiKey": "sk_w4_iflow",
                            "expireTime": 4_102_444_800i64
                        }
                    }))
                },
            ),
        )
        .route(
            "/iflow/v1/chat/completions",
            post(
                |State(st): State<Arc<Wave4MockState>>, headers: HeaderMap| async move {
                    st.iflow_chat_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "authorization") != "Bearer sk_w4_iflow" {
                        st.fail(format!(
                            "iflow chat expected Bearer sk_w4_iflow, got {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if header_str(&headers, "user-agent") != "iFlow-Cli" {
                        st.fail(format!(
                            "iflow chat expected User-Agent iFlow-Cli, got {:?}",
                            header_str(&headers, "user-agent")
                        ));
                    }
                    if header_str(&headers, "session-id").is_empty() {
                        st.fail("iflow chat missing session-id");
                    }
                    let sse = concat!(
                        "data: {\"id\":\"i1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                        "data: {\"id\":\"i1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"iFlow\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/gemini-up/v1/chat/completions",
            post(
                |State(st): State<Arc<Wave4MockState>>, Json(body): Json<Value>| async move {
                    st.gemini_chat_hits.fetch_add(1, Ordering::SeqCst);
                    let has_sys = body
                        .get("messages")
                        .and_then(Value::as_array)
                        .is_some_and(|msgs| {
                            msgs.iter().any(|m| {
                                m.get("role").and_then(Value::as_str) == Some("system")
                                    && m.get("content")
                                        .and_then(Value::as_str)
                                        .is_some_and(|s| s.contains("Be concise W4."))
                            })
                        });
                    if !has_sys {
                        st.fail(format!(
                            "gemini upstream missing systemInstruction message: {body}"
                        ));
                    }
                    let sse = concat!(
                        "data: {\"id\":\"g1\",\"object\":\"chat.completion.chunk\",\"model\":\"w4-gemini\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"plan step\"}}]}\n\n",
                        "data: {\"id\":\"g1\",\"object\":\"chat.completion.chunk\",\"model\":\"w4-gemini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"final reply\"}}]}\n\n",
                        "data: {\"id\":\"g1\",\"object\":\"chat.completion.chunk\",\"model\":\"w4-gemini\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w4\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: {\"id\":\"g1\",\"object\":\"chat.completion.chunk\",\"model\":\"w4-gemini\",\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":10,\"total_tokens\":18,\"completion_tokens_details\":{\"reasoning_tokens\":4}}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/emb/v1/embeddings",
            post(
                |State(st): State<Arc<Wave4MockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let hit = st.emb_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    if header_str(&headers, "authorization") != "Bearer sk_w4_emb" {
                        st.fail(format!(
                            "embeddings unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if hit == 1 {
                        Json(json!({
                            "object": "list",
                            "model": body["model"],
                            "data": [{ "object": "embedding", "index": 0, "embedding": [0.25, 0.5, 0.75] }],
                            "usage": { "prompt_tokens": 12, "total_tokens": 12 }
                        }))
                    } else {
                        // Omit usage on 2nd hit to verify per_request_micros still bills on HTTP 200.
                        Json(json!({
                            "object": "list",
                            "model": body["model"],
                            "data": [{ "object": "embedding", "index": 0, "embedding": [0.5, 0.25, 0.0] }]
                        }))
                    }
                },
            ),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(mock_app).await;

    // 1. qwen-code headers + SSE streaming
    let qwen_cred = json!({
        "access_token": "tok_w4_qwen",
        "refresh_token": "rt-qwen-0123456789abcdef",
        "expiry_date": 4_102_444_800_000i64
    })
    .to_string();
    let qwen_target = wire::Target {
        name: "Qwen Code W4".to_string(),
        provider_id: None,
        secrets: None,
        scope_key: Some("qwen-code:w4_sim".to_string()),
        base_url: format!("{origin}/qwen/v1"),
        api_key: qwen_cred,
        format: ApiFormat::QwenCode,
        auth: AuthField::AuthToken,
        upstream_model: "qwen3-coder-plus".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let qwen_req = ChatRequest {
        model: "qwen3-coder-plus".to_string(),
        messages: vec![Message::text(Role::User, "ping qwen")],
        ..Default::default()
    };
    let mut qwen_text = String::new();
    let qwen_done = wire::execute(&qwen_target, &qwen_req, &mut |delta| {
        if let Delta::Text(chunk) = delta {
            qwen_text.push_str(&chunk);
        }
    })
    .await
    .expect("qwen-code streaming must succeed");
    assert_eq!(state.qwen_chat_hits.load(Ordering::SeqCst), 1);
    assert_eq!(qwen_text, "Hello Qwen");
    assert_eq!(qwen_done.text, "Hello Qwen");

    // 2. iFlow BXAuth cookie -> /api/openapi/apikey exchange -> SSE streaming
    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::durable_for_tests());
    let iflow_cred = json!({ "bxAuth": "bx_w4_iflow" }).to_string();
    let iflow_prov = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "iFlow W4".to_string(),
            website: Some(origin.clone()),
            base_url: format!("{origin}/iflow/v1"),
            api_format: ApiFormat::Iflow,
            auth_field: AuthField::AuthToken,
            api_key: Some(iflow_cred.clone()),
            models: vec!["qwen3-coder".to_string()],
            enabled: Some(true),
        },
    )
    .expect("save iflow provider");
    let iflow_target = wire::Target {
        name: iflow_prov.name.clone(),
        provider_id: Some(iflow_prov.id.clone()),
        secrets: Some(secrets.clone()),
        scope_key: Some(format!("iflow:{}", iflow_prov.id)),
        base_url: format!("{origin}/iflow/v1"),
        api_key: iflow_cred,
        format: ApiFormat::Iflow,
        auth: AuthField::AuthToken,
        upstream_model: "qwen3-coder".to_string(),
        extra_headers: Vec::new(),
        claude_oauth: None,
    };
    let iflow_req = ChatRequest {
        model: "qwen3-coder".to_string(),
        messages: vec![Message::text(Role::User, "ping iflow")],
        ..Default::default()
    };
    let mut iflow_text = String::new();
    let iflow_done = wire::execute(&iflow_target, &iflow_req, &mut |delta| {
        if let Delta::Text(chunk) = delta {
            iflow_text.push_str(&chunk);
        }
    })
    .await
    .expect("iflow exchange + streaming must succeed");
    assert_eq!(state.iflow_exchange_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.iflow_chat_hits.load(Ordering::SeqCst), 1);
    assert_eq!(iflow_text, "Hello iFlow");
    assert_eq!(iflow_done.text, "Hello iFlow");
    let persisted_iflow = secrets
        .get(&aetherhub_store::keys::key_provider_secret(&iflow_prov.id))
        .expect("read persisted iflow secret")
        .expect("iflow secret present");
    assert!(
        persisted_iflow.expose().contains("sk_w4_iflow"),
        "exchanged iFlow apiKey must be persisted"
    );

    // 3 & 4. Stand up real Gateway HTTP server for Gemini /v1beta & /v1/embeddings
    let gem_prov = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "w4-gem-up".to_string(),
            website: None,
            base_url: format!("{origin}/gemini-up/v1"),
            api_format: ApiFormat::OpenaiChat,
            auth_field: AuthField::AuthToken,
            api_key: Some("sk_w4_gem".to_string()),
            models: vec!["w4-gemini".to_string()],
            enabled: Some(true),
        },
    )
    .expect("save gemini upstream provider");
    let emb_prov = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "w4-emb-up".to_string(),
            website: None,
            base_url: format!("{origin}/emb/v1"),
            api_format: ApiFormat::OpenaiChat,
            auth_field: AuthField::AuthToken,
            api_key: Some("sk_w4_emb".to_string()),
            models: vec!["text-embedding-w4".to_string()],
            enabled: Some(true),
        },
    )
    .expect("save embeddings provider");

    let ch_store = Arc::new(ChannelStore::load(db.clone()));
    let stored_prov = ch_store
        .create(
            channel::PROVIDER,
            channel::PROVIDER,
            "Default Provider",
            vec![Member {
                id: gem_prov.id.clone(),
                label: gem_prov.name.clone(),
            }],
        )
        .expect("create provider channel");
    let stored_emb = ch_store
        .create(
            "emb-team",
            channel::PROVIDER,
            "Embedding Team",
            vec![Member {
                id: emb_prov.id.clone(),
                label: emb_prov.name.clone(),
            }],
        )
        .expect("create emb-team channel");

    let prov_lane = Arc::new(ProviderLane::bound(
        db.clone(),
        secrets.clone(),
        stored_prov.members.clone(),
    ));
    let prov_ch = provider::provider_channel(prov_lane, db.clone());

    let emb_lane = Arc::new(ProviderLane::bound(
        db.clone(),
        secrets.clone(),
        stored_emb.members.clone(),
    ));
    let emb_prefixes = channel::intern_prefixes(&["emb-team/".to_string()]);
    emb_lane.set_prefixes(emb_prefixes);
    let mut emb_ch = provider::provider_channel(emb_lane, db.clone());
    emb_ch.id = channel::intern("emb-team");
    emb_ch.label = channel::intern("Embedding Team");
    emb_ch.prefixes = emb_prefixes;

    let reg = ChannelRegistry::new(channel::unavailable_cursor_channel(
        Arc::new(ProviderLane::new(db.clone(), secrets.clone())),
        Arc::new(crate::upstream::CursorUpstream::new(Default::default())),
        None,
    ))
    .with(prov_ch)
    .with(emb_ch);

    let log = Arc::new(RequestLog::new());
    let ledger = Arc::new(Ledger::new(db.clone()));
    let sk_store = Arc::new(SubKeyStore::load(
        db.clone(),
        secrets.clone(),
        Some("tok_w4_master".to_string()),
    ));
    let gem_sub = sk_store
        .create(SubKeyInput {
            label: "W4 Gemini Key".to_string(),
            allowed_channels: Some(vec![channel::PROVIDER.to_string()]),
            ..Default::default()
        })
        .expect("create gem_sub");
    let emb_sub = sk_store
        .create(SubKeyInput {
            label: "W4 Embeddings Key".to_string(),
            allowed_channels: Some(vec!["emb-team".to_string()]),
            per_request_micros: Some(500),
            ..Default::default()
        })
        .expect("create emb_sub");

    let gw = Arc::new(Gateway {
        channels: reg.into(),
        api_key: None,
        keyring: sk_store.keyring(),
        sub_keys: Some(sk_store.clone()),
        channel_store: Some(ch_store),
        ledger: Some(ledger),
        media_jobs: None,
        routes: Arc::default(),
        log: Some(log.clone()),
        mesh: None,
        bound_port: None,
        public_url: Arc::default(),
        response_cache: Arc::default(),
        session_affinity: Arc::default(),
    });
    let gw_listener = server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    tokio::spawn(server::serve(
        gw_listener,
        server::router(gw),
        std::future::pending(),
    ));
    let gw_base = format!("http://{gw_addr}");
    let client = reqwest::Client::new();

    // Unauthenticated action probe must return 401 before path/action validation.
    let unauth = client
        .post(format!("{gw_base}/v1beta/models/bad:unknownAction"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let gem_req_body = json!({
        "systemInstruction": {
            "parts": [{ "text": "Be concise W4." }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": "lookup rust" }]
        }],
        "tools": [{
            "functionDeclarations": [{
                "name": "lookup",
                "description": "Lookup",
                "parameters": {
                    "type": "OBJECT",
                    "properties": { "q": { "type": "STRING" } }
                }
            }]
        }]
    });

    // 3a. :generateContent via x-goog-api-key
    let gen_res = client
        .post(format!(
            "{gw_base}/v1beta/models/provider/w4-gemini:generateContent"
        ))
        .header("x-goog-api-key", &gem_sub.key)
        .json(&gem_req_body)
        .send()
        .await
        .unwrap();
    assert_eq!(gen_res.status(), 200);
    let gen_json: Value = gen_res.json().await.unwrap();
    assert_eq!(
        gen_json["candidates"][0]["content"]["parts"],
        json!([
            { "text": "plan step", "thought": true },
            { "text": "final reply" },
            { "functionCall": { "name": "lookup", "args": { "q": "rust" } } }
        ])
    );
    assert_eq!(gen_json["usageMetadata"]["promptTokenCount"], 8);
    assert_eq!(gen_json["usageMetadata"]["candidatesTokenCount"], 6);
    assert_eq!(gen_json["usageMetadata"]["thoughtsTokenCount"], 4);
    assert_eq!(gen_json["usageMetadata"]["totalTokenCount"], 18);

    // 3b. :streamGenerateContent?alt=sse&key=...
    let sse_res = client
        .post(format!(
            "{gw_base}/v1beta/models/provider/w4-gemini:streamGenerateContent?alt=sse&key={}",
            gem_sub.key
        ))
        .json(&gem_req_body)
        .send()
        .await
        .unwrap();
    assert_eq!(sse_res.status(), 200);
    assert!(sse_res.headers()["content-type"]
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    let sse_body = sse_res.text().await.unwrap();
    assert!(!sse_body.contains("[DONE]"), "{sse_body}");
    assert!(sse_body.contains("\"thought\":true"), "{sse_body}");
    assert!(sse_body.contains("plan step"), "{sse_body}");
    assert!(sse_body.contains("final reply"), "{sse_body}");
    assert!(sse_body.contains("\"functionCall\""), "{sse_body}");
    assert!(sse_body.contains("\"lookup\""), "{sse_body}");
    assert_eq!(state.gemini_chat_hits.load(Ordering::SeqCst), 2);

    // 4. POST /v1/embeddings with custom provider channel ACL & usage-less billing
    let emb1 = client
        .post(format!("{gw_base}/v1/embeddings"))
        .bearer_auth(&emb_sub.key)
        .json(&json!({ "model": "text-embedding-w4", "input": "hello w4" }))
        .send()
        .await
        .unwrap();
    assert_eq!(emb1.status(), 200);
    let emb1_json: Value = emb1.json().await.unwrap();
    assert_eq!(emb1_json["data"][0]["embedding"], json!([0.25, 0.5, 0.75]));
    let used_after_1 = sk_store.get(&emb_sub.sub_key.id).unwrap().used_micros;
    assert!(
        used_after_1 >= 500,
        "expected per_request_micros charge on hit 1, got {used_after_1}"
    );

    let emb2 = client
        .post(format!("{gw_base}/v1/embeddings"))
        .bearer_auth(&emb_sub.key)
        .json(&json!({ "model": "emb-team/text-embedding-w4", "input": "no usage" }))
        .send()
        .await
        .unwrap();
    assert_eq!(emb2.status(), 200);
    let emb2_json: Value = emb2.json().await.unwrap();
    assert_eq!(emb2_json["data"][0]["embedding"], json!([0.5, 0.25, 0.0]));
    let used_after_2 = sk_store.get(&emb_sub.sub_key.id).unwrap().used_micros;
    assert_eq!(
        used_after_2,
        used_after_1 + 500,
        "embeddings 200 OK without usage must still charge per_request_micros"
    );
    assert_eq!(state.emb_hits.load(Ordering::SeqCst), 2);

    // Sub-key scoped to "provider" must be 403-blocked from "emb-team".
    let emb_denied = client
        .post(format!("{gw_base}/v1/embeddings"))
        .bearer_auth(&gem_sub.key)
        .json(&json!({ "model": "emb-team/text-embedding-w4", "input": "denied" }))
        .send()
        .await
        .unwrap();
    assert_eq!(emb_denied.status(), 403);

    let entries = log.recent(30);
    assert!(entries.iter().any(|e| e.dialect == "gemini" && e.ok));
    assert!(entries.iter().any(|e| {
        e.dialect == "embeddings" && e.ok && e.channel.as_deref() == Some("emb-team")
    }));
    let log_dump = serde_json::to_string(&entries).unwrap();
    assert!(!log_dump.contains(&gem_sub.key));
    assert!(!log_dump.contains(&emb_sub.key));

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "Wave-4 mock assertions failed: {mock_errors:?}"
    );
}

// ---------------------------------------------------------------------------
// 13. Wave-5 E2E: bailian-coding, opencode-zen (free & keyed), Sub-Key model
//     ACL + daily quota rollover, /v1/rerank, binary-safe /v1/audio/*
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Wave5MockState {
    bailian_chat_hits: AtomicUsize,
    zen_chat_hits: AtomicUsize,
    zen_auth_headers: Mutex<Vec<String>>,
    rerank_hits: AtomicUsize,
    stt_hits: AtomicUsize,
    tts_hits: AtomicUsize,
    assertions: Mutex<Vec<String>>,
}

impl Wave5MockState {
    fn fail(&self, msg: impl Into<String>) {
        self.assertions.lock().unwrap().push(msg.into());
    }
}

#[tokio::test]
async fn sim_wave5_bailian_coding_opencode_zen_subkey_model_acl_daily_quota_rerank_and_audio() {
    use crate::channel::{self, ChannelRegistry};
    use crate::ledger::{self, Ledger};
    use crate::provider::{self, bailian_coding, opencode_zen, ProviderLane};
    use crate::reqlog::RequestLog;
    use crate::routes::ClientRoute;
    use crate::server::{self, Gateway};
    use crate::sub_keys::{utc_day, SubKeyInput, SubKeyStore};
    use axum::body::Bytes;

    let _guard = enter_sim_env().await;

    let state = Arc::new(Wave5MockState::default());
    const TTS_AUDIO_BYTES: &[u8] = b"\x49\x44\x33\x04\x00\xff\xfb\x90\x64MP3W5";
    const STT_BIN_MARKER: &[u8] = b"\xff\xfb\x90\x64\x00\xfe";

    let mock_app = Router::new()
        .route(
            "/bailian/v1/chat/completions",
            post(
                |State(st): State<Arc<Wave5MockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.bailian_chat_hits.fetch_add(1, Ordering::SeqCst);
                    let ua = header_str(&headers, "user-agent");
                    if ua != bailian_coding::CODING_USER_AGENT {
                        st.fail(format!(
                            "bailian-coding unexpected User-Agent: got {ua:?}, want {:?}",
                            bailian_coding::CODING_USER_AGENT
                        ));
                    }
                    let ds_ua = header_str(&headers, "x-dashscope-useragent");
                    if ds_ua != bailian_coding::DASH_SCOPE_USER_AGENT {
                        st.fail(format!(
                            "bailian-coding unexpected X-DashScope-UserAgent: got {ds_ua:?}, want {:?}",
                            bailian_coding::DASH_SCOPE_USER_AGENT
                        ));
                    }
                    if header_str(&headers, "authorization") != "Bearer sk-sp-test1" {
                        st.fail(format!(
                            "bailian-coding unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if body.get("model").and_then(Value::as_str) != Some("qwen3-coder-plus") {
                        st.fail(format!(
                            "bailian-coding unexpected model in body: {:?}",
                            body.get("model")
                        ));
                    }
                    let sse = concat!(
                        "data: {\"id\":\"b1\",\"object\":\"chat.completion.chunk\",\"model\":\"qwen3-coder-plus\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                        "data: {\"id\":\"b1\",\"object\":\"chat.completion.chunk\",\"model\":\"qwen3-coder-plus\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Bailian\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"id\":\"b1\",\"object\":\"chat.completion.chunk\",\"model\":\"qwen3-coder-plus\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/zen/v1/chat/completions",
            post(
                |State(st): State<Arc<Wave5MockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let hit = st.zen_chat_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let ua = header_str(&headers, "user-agent");
                    if ua != opencode_zen::OPENCODE_USER_AGENT {
                        st.fail(format!(
                            "opencode-zen unexpected User-Agent: got {ua:?}, want {:?}",
                            opencode_zen::OPENCODE_USER_AGENT
                        ));
                    }
                    let referer = header_str(&headers, "http-referer");
                    if referer != opencode_zen::OPENCODE_REFERER {
                        st.fail(format!(
                            "opencode-zen unexpected HTTP-Referer: got {referer:?}, want {:?}",
                            opencode_zen::OPENCODE_REFERER
                        ));
                    }
                    let auth = header_str(&headers, "authorization").to_string();
                    let label = if auth == "Bearer public" {
                        "Zen Free"
                    } else if auth == "Bearer oc_test_1" {
                        "Zen Key"
                    } else {
                        st.fail(format!(
                            "opencode-zen unexpected authorization on hit {hit}: {auth:?}"
                        ));
                        "Zen Unknown"
                    };
                    st.zen_auth_headers.lock().unwrap().push(auth);
                    let model = body
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("deepseek-v4-flash-free");
                    let sse = format!(
                        "data: {{\"id\":\"z{hit}\",\"object\":\"chat.completion.chunk\",\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"Hello \"}}}}]}}\n\n\
data: {{\"id\":\"z{hit}\",\"object\":\"chat.completion.chunk\",\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{label}\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
data: {{\"id\":\"z{hit}\",\"object\":\"chat.completion.chunk\",\"model\":\"{model}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":6,\"completion_tokens\":4,\"total_tokens\":10}}}}\n\n\
data: [DONE]\n\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/mm/v1/rerank",
            post(
                |State(st): State<Arc<Wave5MockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.rerank_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "authorization") != "Bearer tok_test_mm" {
                        st.fail(format!(
                            "rerank unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if body.get("model").and_then(Value::as_str) != Some("bge-reranker-v2-m3") {
                        st.fail(format!(
                            "rerank expected stripped model bge-reranker-v2-m3, got {:?}",
                            body.get("model")
                        ));
                    }
                    Json(json!({
                        "model": body["model"],
                        "results": [
                            { "index": 0, "relevance_score": 0.96 },
                            { "index": 1, "relevance_score": 0.11 }
                        ],
                        "usage": { "total_tokens": 120 }
                    }))
                },
            ),
        )
        .route(
            "/mm/v1/audio/transcriptions",
            post(
                |State(st): State<Arc<Wave5MockState>>, headers: HeaderMap, body: Bytes| async move {
                    st.stt_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "authorization") != "Bearer tok_test_mm" {
                        st.fail(format!(
                            "audio STT unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    let ct = header_str(&headers, "content-type");
                    if !ct.starts_with("multipart/form-data; boundary=w5bnd") {
                        st.fail(format!("audio STT unexpected content-type: {ct:?}"));
                    }
                    if !body.windows(STT_BIN_MARKER.len()).any(|w| w == STT_BIN_MARKER) {
                        st.fail("audio STT corrupted non-UTF8 binary audio bytes");
                    }
                    if body.windows(18).any(|w| w == b"local-mm/whisper-1") {
                        st.fail("audio STT leaked internal routing prefix local-mm/whisper-1");
                    }
                    if !body.windows(9).any(|w| w == b"whisper-1") {
                        st.fail("audio STT missing rewritten upstream model whisper-1");
                    }
                    Json(json!({
                        "text": "wave5 audio",
                        "usage": { "input_tokens": 30, "output_tokens": 8 }
                    }))
                },
            ),
        )
        .route(
            "/mm/v1/audio/speech",
            post(
                |State(st): State<Arc<Wave5MockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.tts_hits.fetch_add(1, Ordering::SeqCst);
                    if header_str(&headers, "authorization") != "Bearer tok_test_mm" {
                        st.fail(format!(
                            "audio TTS unexpected authorization: {:?}",
                            header_str(&headers, "authorization")
                        ));
                    }
                    if body.get("model").and_then(Value::as_str) != Some("tts-1") {
                        st.fail(format!(
                            "audio TTS expected stripped model tts-1, got {:?}",
                            body.get("model")
                        ));
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "audio/mpeg")
                        .body(Body::from(TTS_AUDIO_BYTES))
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let origin = spawn_mock_server(mock_app).await;

    let db = Arc::new(Db::open_in_memory().expect("open in-memory db"));
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::durable_for_tests());

    // 1. 保存 bailian-coding、opencode-zen (免费 public) 与 local-mm 供应商。
    let _bc_prov = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "Bailian W5".to_string(),
            website: Some(origin.clone()),
            base_url: format!("{origin}/bailian/v1"),
            api_format: ApiFormat::BailianCoding,
            auth_field: AuthField::AuthToken,
            api_key: Some("sk-sp-test1".to_string()),
            models: vec!["qwen3-coder-plus".to_string(), "claude-opus-5".to_string()],
            enabled: Some(true),
        },
    )
    .expect("save bailian-coding provider");

    let zen_free = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "OpenCode Zen Free W5".to_string(),
            website: Some(origin.clone()),
            base_url: format!("{origin}/zen/v1"),
            api_format: ApiFormat::OpencodeZen,
            auth_field: AuthField::AuthToken,
            api_key: Some(opencode_zen::PUBLIC_FREE_KEY.to_string()),
            models: vec![
                "deepseek-v4-flash-free".to_string(),
                "claude-opus-5".to_string(),
            ],
            enabled: Some(true),
        },
    )
    .expect("save opencode-zen free provider");

    let _mm_prov = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "local-mm".to_string(),
            website: None,
            base_url: format!("{origin}/mm/v1"),
            api_format: ApiFormat::OpenaiChat,
            auth_field: AuthField::AuthToken,
            api_key: Some("tok_test_mm".to_string()),
            models: vec![
                "bge-reranker-v2-m3".to_string(),
                "whisper-1".to_string(),
                "tts-1".to_string(),
            ],
            enabled: Some(true),
        },
    )
    .expect("save local-mm provider");

    let bc_spec = provider::builtin_pool_spec(channel::BAILIAN_CODING).expect("bailian spec");
    let bc_lane = Arc::new(ProviderLane::with_format(
        db.clone(),
        secrets.clone(),
        bc_spec.format,
        bc_spec.prefixes,
    ));
    let bc_ch = provider::builtin_pool_channel_with_lane(bc_spec, bc_lane, db.clone());

    let oz_spec = provider::builtin_pool_spec(channel::OPENCODE_ZEN).expect("opencode-zen spec");
    let oz_lane = Arc::new(ProviderLane::with_format(
        db.clone(),
        secrets.clone(),
        oz_spec.format,
        oz_spec.prefixes,
    ));
    let oz_ch = provider::builtin_pool_channel_with_lane(oz_spec, oz_lane, db.clone());

    let prov_lane = Arc::new(ProviderLane::new(db.clone(), secrets.clone()));
    let prov_ch = provider::provider_channel(prov_lane, db.clone());

    let reg = ChannelRegistry::new(channel::unavailable_cursor_channel(
        Arc::new(ProviderLane::new(db.clone(), secrets.clone())),
        Arc::new(crate::upstream::CursorUpstream::new(Default::default())),
        None,
    ))
    .with(bc_ch)
    .with(oz_ch)
    .with(prov_ch);

    let log = Arc::new(RequestLog::new());
    let ledger = Arc::new(Ledger::new(db.clone()));
    let sk_store = Arc::new(SubKeyStore::load(
        db.clone(),
        secrets.clone(),
        Some("tok_w5_master".to_string()),
    ));

    let acl_sub = sk_store
        .create(SubKeyInput {
            label: "W5 Model ACL".to_string(),
            allowed_models: Some(vec!["*-free".to_string(), "qwen3-*".to_string()]),
            ..Default::default()
        })
        .expect("create acl_sub");

    let mut claude_routes = BTreeMap::new();
    claude_routes.insert(
        "claude".to_string(),
        ClientRoute {
            model: "bailian-coding/qwen3-coder-plus".to_string(),
            ..Default::default()
        },
    );
    let home_scoped_sub = sk_store
        .create(SubKeyInput {
            label: "W5 Scoped Home".to_string(),
            allowed_models: Some(vec!["bailian-coding/*".to_string()]),
            client_routes: Some(claude_routes),
            ..Default::default()
        })
        .expect("create home_scoped_sub");

    let daily_sub = sk_store
        .create(SubKeyInput {
            label: "W5 Daily Cap".to_string(),
            allowed_models: Some(vec!["qwen3-*".to_string()]),
            per_request_micros: Some(1_000),
            daily_quota_micros: Some(1_000),
            ..Default::default()
        })
        .expect("create daily_sub");

    let rerank_only = sk_store
        .create(SubKeyInput {
            label: "W5 Rerank Only".to_string(),
            allowed_channels: Some(vec![channel::PROVIDER.to_string()]),
            allowed_models: Some(vec!["*rerank*".to_string()]),
            ..Default::default()
        })
        .expect("create rerank_only");

    let gw = Arc::new(Gateway {
        channels: reg.into(),
        api_key: None,
        keyring: sk_store.keyring(),
        sub_keys: Some(sk_store.clone()),
        channel_store: None,
        ledger: Some(ledger),
        media_jobs: None,
        routes: Arc::default(),
        log: Some(log.clone()),
        mesh: None,
        bound_port: None,
        public_url: Arc::default(),
        response_cache: Arc::default(),
        session_affinity: Arc::default(),
    });
    let gw_listener = server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    tokio::spawn(server::serve(
        gw_listener,
        server::router(gw),
        std::future::pending(),
    ));
    let gw_base = format!("http://{gw_addr}");
    let client = reqwest::Client::new();

    // 2. bailian-coding SSE 流式请求（验证 User-Agent coding header）。
    let bc_res = client
        .post(format!("{gw_base}/v1/chat/completions"))
        .bearer_auth(&acl_sub.key)
        .json(&json!({
            "model": "bailian-coding/qwen3-coder-plus",
            "stream": true,
            "messages": [{ "role": "user", "content": "ping bailian" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bc_res.status(), 200);
    let bc_sse = bc_res.text().await.unwrap();
    assert!(bc_sse.contains("Hello "), "{bc_sse}");
    assert!(bc_sse.contains("Bailian"), "{bc_sse}");
    assert_eq!(state.bailian_chat_hits.load(Ordering::SeqCst), 1);

    // 3a. opencode-zen 免费 public 池 SSE 流式请求。
    let zen_free_res = client
        .post(format!("{gw_base}/v1/chat/completions"))
        .bearer_auth(&acl_sub.key)
        .json(&json!({
            "model": "opencode-zen/deepseek-v4-flash-free",
            "stream": true,
            "messages": [{ "role": "user", "content": "ping zen free" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(zen_free_res.status(), 200);
    let zen_free_sse = zen_free_res.text().await.unwrap();
    assert!(zen_free_sse.contains("Zen Free"), "{zen_free_sse}");

    // 3b. 切换到 opencode-zen API Key（oc_test_1）并再次验证 SSE 流式请求。
    key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: Some(zen_free.id.clone()),
            name: "OpenCode Zen Free W5".to_string(),
            website: Some(origin.clone()),
            base_url: format!("{origin}/zen/v1"),
            api_format: ApiFormat::OpencodeZen,
            auth_field: AuthField::AuthToken,
            api_key: Some(opencode_zen::PUBLIC_FREE_KEY.to_string()),
            models: vec![
                "deepseek-v4-flash-free".to_string(),
                "claude-opus-5".to_string(),
            ],
            enabled: Some(false),
        },
    )
    .expect("disable zen_free provider");
    let _zen_keyed = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "OpenCode Zen Key W5".to_string(),
            website: Some(origin.clone()),
            base_url: format!("{origin}/zen/v1"),
            api_format: ApiFormat::OpencodeZen,
            auth_field: AuthField::AuthToken,
            api_key: Some("oc_test_1".to_string()),
            models: vec![
                "deepseek-v4-flash-free".to_string(),
                "claude-opus-5".to_string(),
            ],
            enabled: Some(true),
        },
    )
    .expect("save opencode-zen keyed provider");

    let zen_key_res = client
        .post(format!("{gw_base}/v1/chat/completions"))
        .bearer_auth(&acl_sub.key)
        .json(&json!({
            "model": "opencode-zen/deepseek-v4-flash-free",
            "stream": true,
            "messages": [{ "role": "user", "content": "ping zen key" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(zen_key_res.status(), 200);
    let zen_key_sse = zen_key_res.text().await.unwrap();
    assert!(zen_key_sse.contains("Zen Key"), "{zen_key_sse}");
    assert_eq!(state.zen_chat_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        *state.zen_auth_headers.lock().unwrap(),
        vec!["Bearer public".to_string(), "Bearer oc_test_1".to_string()]
    );

    // 4. Sub-Key allowed_models (["*-free", "qwen3-*"]) 过滤 /v1/models 并拦截 claude-opus-5。
    let models_json: Value = client
        .get(format!("{gw_base}/v1/models"))
        .bearer_auth(&acl_sub.key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = models_json["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        ids.contains(&"bailian-coding/qwen3-coder-plus"),
        "expected qwen3-coder-plus in filtered /v1/models: {ids:?}"
    );
    assert!(
        ids.contains(&"opencode-zen/deepseek-v4-flash-free"),
        "expected deepseek-v4-flash-free in filtered /v1/models: {ids:?}"
    );
    assert!(
        !ids.iter().any(|id| id.contains("claude-opus-5")),
        "claude-opus-5 must be filtered out: {ids:?}"
    );

    for denied_model in ["bailian-coding/claude-opus-5", "opencode-zen/claude-opus-5"] {
        let denied = client
            .post(format!("{gw_base}/v1/chat/completions"))
            .bearer_auth(&acl_sub.key)
            .json(&json!({
                "model": denied_model,
                "messages": [{ "role": "user", "content": "blocked" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 403, "{denied_model}");
        let body = denied.text().await.unwrap();
        assert!(
            body.contains("sub-key is not allowed to access model"),
            "{body}"
        );
    }

    // 4b. 验证 client home-route 裸模型名按 qualify(ch.id, id) 放行（ATK-03 P1/P2）。
    let home_models: Value = client
        .get(format!("{gw_base}/client/claude/v1/models"))
        .bearer_auth(&home_scoped_sub.key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let home_ids: Vec<&str> = home_models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        home_ids.contains(&"qwen3-coder-plus"),
        "expected bare qwen3-coder-plus under bailian-coding/* whitelist: {home_ids:?}"
    );
    let home_chat = client
        .post(format!("{gw_base}/client/claude/v1/chat/completions"))
        .bearer_auth(&home_scoped_sub.key)
        .json(&json!({
            "model": "qwen3-coder-plus",
            "messages": [{ "role": "user", "content": "bare home route" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(home_chat.status(), 200);

    // 5. daily_quota_micros 在当日消费达上限后立即 402 拦停，并在跨 UTC 午夜后恢复。
    let daily_ok = client
        .post(format!("{gw_base}/v1/chat/completions"))
        .bearer_auth(&daily_sub.key)
        .json(&json!({
            "model": "bailian-coding/qwen3-coder-plus",
            "messages": [{ "role": "user", "content": "spend daily cap" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(daily_ok.status(), 200);
    let daily_view = sk_store.get(&daily_sub.sub_key.id).unwrap();
    assert_eq!(daily_view.used_micros, 1_000);
    assert_eq!(daily_view.daily_used_micros, 1_000);

    let daily_blocked = client
        .post(format!("{gw_base}/v1/chat/completions"))
        .bearer_auth(&daily_sub.key)
        .json(&json!({
            "model": "bailian-coding/qwen3-coder-plus",
            "messages": [{ "role": "user", "content": "over daily cap" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(daily_blocked.status(), 402);
    let daily_err = daily_blocked.text().await.unwrap();
    assert!(
        daily_err.contains("sub-key daily quota exceeded"),
        "{daily_err}"
    );
    let daily_rt = sk_store
        .keyring()
        .read()
        .unwrap()
        .sub_key_by_id(&daily_sub.sub_key.id)
        .unwrap();
    let next_day_ms = (utc_day(ledger::now_ms()) + 1) * 86_400_000 + 1_000;
    assert_eq!(daily_rt.current_daily_used(next_day_ms), 0);
    assert!(daily_rt.check_quota_at(next_day_ms).is_ok());

    // 6. POST /v1/rerank、二进制安全 multipart POST /v1/audio/transcriptions 与 POST /v1/audio/speech。
    let rerank_res = client
        .post(format!("{gw_base}/v1/rerank"))
        .bearer_auth(&rerank_only.key)
        .json(&json!({
            "model": "local-mm/bge-reranker-v2-m3",
            "query": "aetherhub",
            "documents": ["aetherhub gateway", "unrelated"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rerank_res.status(), 200);
    let rerank_json: Value = rerank_res.json().await.unwrap();
    assert_eq!(rerank_json["model"], "bge-reranker-v2-m3");
    assert_eq!(rerank_json["results"][0]["index"], 0);
    assert_eq!(state.rerank_hits.load(Ordering::SeqCst), 1);

    let mut stt_body = Vec::new();
    stt_body.extend_from_slice(
        b"--w5bnd\r\nContent-Disposition: form-data; name=\"model\"; filename*=UTF-8''decoy.wav\r\nContent-Type: audio/mpeg\r\n\r\n",
    );
    stt_body.extend_from_slice(STT_BIN_MARKER);
    stt_body.extend_from_slice(
        b"\r\n--w5bnd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nlocal-mm/whisper-1\r\n--w5bnd--\r\n",
    );
    let stt_res = client
        .post(format!("{gw_base}/v1/audio/transcriptions"))
        .bearer_auth("tok_w5_master")
        .header("content-type", "multipart/form-data; boundary=w5bnd")
        .body(stt_body)
        .send()
        .await
        .unwrap();
    assert_eq!(stt_res.status(), 200);
    let stt_json: Value = stt_res.json().await.unwrap();
    assert_eq!(stt_json["text"], "wave5 audio");
    assert_eq!(state.stt_hits.load(Ordering::SeqCst), 1);

    let tts_res = client
        .post(format!("{gw_base}/v1/audio/speech"))
        .bearer_auth("tok_w5_master")
        .json(&json!({
            "model": "local-mm/tts-1",
            "input": "hello wave5",
            "voice": "alloy"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(tts_res.status(), 200);
    assert_eq!(
        tts_res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/mpeg")
    );
    assert_eq!(tts_res.bytes().await.unwrap().as_ref(), TTS_AUDIO_BYTES);
    assert_eq!(state.tts_hits.load(Ordering::SeqCst), 1);

    // 7. *rerank* 裸通配不得误放行显示名含 rerank 的供应商下的 whisper-1（ATK-04 P2）。
    let _rerank_hub = key_providers::save(
        &db,
        secrets.as_ref(),
        KeyProviderInput {
            id: None,
            name: "rerank-hub".to_string(),
            website: None,
            base_url: format!("{origin}/mm/v1"),
            api_format: ApiFormat::OpenaiChat,
            auth_field: AuthField::AuthToken,
            api_key: Some("tok_test_rh".to_string()),
            models: vec!["whisper-1".to_string()],
            enabled: Some(true),
        },
    )
    .expect("save rerank-hub provider");
    let spoof_denied = client
        .post(format!("{gw_base}/v1/audio/transcriptions"))
        .bearer_auth(&rerank_only.key)
        .header("content-type", "multipart/form-data; boundary=w5bnd")
        .body(b"--w5bnd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nrerank-hub/whisper-1\r\n--w5bnd--\r\n".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(spoof_denied.status(), 403);
    assert_eq!(state.stt_hits.load(Ordering::SeqCst), 1);

    let entries = log.recent(40);
    assert!(entries.iter().any(|e| e.dialect == "rerank" && e.ok));
    assert!(entries.iter().any(|e| e.dialect == "audio_stt" && e.ok));
    assert!(entries.iter().any(|e| e.dialect == "audio_tts" && e.ok));
    assert!(entries
        .iter()
        .any(|e| e.dialect == "audio_stt" && e.status == 403));
    let log_dump = serde_json::to_string(&entries).unwrap();
    assert!(!log_dump.contains(&acl_sub.key));
    assert!(!log_dump.contains(&daily_sub.key));
    assert!(!log_dump.contains(&home_scoped_sub.key));
    assert!(!log_dump.contains(&rerank_only.key));

    let mock_errors = state.assertions.lock().unwrap();
    assert!(
        mock_errors.is_empty(),
        "Wave-5 mock assertions failed: {mock_errors:?}"
    );
}
