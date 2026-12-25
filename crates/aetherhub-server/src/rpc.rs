//! Web 管理控制台 JSON-RPC 分发器（`POST /api/rpc/{cmd}`）。
//!
//! 保持与桌面端 Tauri `invoke(cmd, args)` 100% 相同的命令名、入参字段（camelCase）与返回结构，
//! 让同一套 React 管理界面无需分叉即可在无头服务端完成加号、查额度、建通道、配路由、Mesh 与游乐场验证。

use crate::admin::AuthIdentity;
use crate::connect_ops;
use crate::providers::{self, ModelsQuery, PingQuery};
use crate::state::{write_private_file, ServerState};
use aetherhub_accounts::{
    Account, AccountPatch, NewAccount, OauthSession, OauthState, ProvisionPlan,
};
use aetherhub_chatgpt::LocalTraffic;
use aetherhub_core::{
    AccountId, AppError, ChatGptAccountId, ClaudeAccountId, Clock, ErrorCode, KiroAccountId,
    QoderAccountId, Result, ZcodeAccountId,
};
use aetherhub_gateway::playground::{self, TryEvent};
use aetherhub_gateway::routes::ClientRoute;
use aetherhub_gateway::sub_keys::{SubKeyInput, SubKeyPatch};
use aetherhub_gateway::{ChannelInput, ChannelPatch, SettingsPatch};
use aetherhub_mesh::{HostChannel, MeshConfig};
use aetherhub_playground::{Attachment, Endpoint, ImageRequest, Kind, Source, VideoRequest};
use aetherhub_qoder::QoderBackend;
use aetherhub_store::keys::AccountSecret;
use aetherhub_store::{activity, key_providers, settings};
use aetherhub_zcode::ZcodeProvider;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub mod events {
    pub const OAUTH_STATE: &str = "oauth://state";
    pub const CHATGPT_LOGIN: &str = "chatgpt://login";
    pub const CLAUDE_LOGIN: &str = "claude://login";
    pub const ANTIGRAVITY_LOGIN: &str = "antigravity://login";
    pub const KIRO_LOGIN: &str = "kiro://login";
    pub const ACCOUNT_REFRESHED: &str = "accounts://refreshed";
    pub const ACCOUNT_PROVISIONED: &str = "accounts://provisioned";
    pub const GATEWAY_TRY: &str = "gateway://try";
    pub const PLAYGROUND_CHAT: &str = "playground://chat";
}

#[derive(Debug, Clone, Serialize)]
struct TryFrame {
    id: String,
    #[serde(flatten)]
    event: TryEvent,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum SecretKind {
    Refresh,
    Access,
    Web,
    CursorPassword,
    EmailPassword,
    RecoveryEmail,
    ApiKey,
}

impl From<SecretKind> for AccountSecret {
    fn from(k: SecretKind) -> Self {
        match k {
            SecretKind::Refresh => AccountSecret::Refresh,
            SecretKind::Access => AccountSecret::Access,
            SecretKind::Web => AccountSecret::Web,
            SecretKind::CursorPassword => AccountSecret::CursorPassword,
            SecretKind::EmailPassword => AccountSecret::EmailPassword,
            SecretKind::RecoveryEmail => AccountSecret::RecoveryEmail,
            SecretKind::ApiKey => AccountSecret::ApiKey,
        }
    }
}

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T> {
    let val = args.get(key).cloned().unwrap_or(Value::Null);
    serde_json::from_value(val)
        .map_err(|e| AppError::invalid(format!("参数 `{key}` 格式错误：{e}")))
}

fn opt_arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| AppError::invalid(format!("参数 `{key}` 格式错误：{e}"))),
    }
}

fn ok<T: Serialize>(v: T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| AppError::internal(format!("序列化响应失败：{e}")))
}

fn owner_tag(identity: &AuthIdentity) -> Option<String> {
    match identity {
        AuthIdentity::Admin => None,
        AuthIdentity::SubKey { id, .. } => Some(format!("subkey:{id}")),
    }
}

fn playground_request_owners() -> &'static std::sync::Mutex<HashMap<String, Option<String>>> {
    static OWNERS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Option<String>>>> =
        std::sync::OnceLock::new();
    OWNERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

struct PlaygroundRequestGuard {
    request_id: String,
}

impl PlaygroundRequestGuard {
    fn acquire(request_id: &str, identity: &AuthIdentity) -> Result<Self> {
        let mut map = playground_request_owners()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.contains_key(request_id) {
            return Err(AppError::invalid(
                "相同 request_id 的游乐场请求正在进行中。",
            ));
        }
        map.insert(request_id.to_string(), owner_tag(identity));
        Ok(Self {
            request_id: request_id.to_string(),
        })
    }
}

impl Drop for PlaygroundRequestGuard {
    fn drop(&mut self) {
        playground_request_owners()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.request_id);
    }
}

fn ensure_thread_owner(
    state: &ServerState,
    identity: &AuthIdentity,
    thread_id: &str,
) -> Result<aetherhub_playground::ThreadDetail> {
    let detail = state.playground.thread(thread_id)?;
    if let Some(expected) = owner_tag(identity) {
        if detail.thread.token_id.as_deref() != Some(expected.as_str()) {
            return Err(AppError::unauthorized("无权访问其他用户的游乐场会话。"));
        }
    }
    Ok(detail)
}

fn ensure_message_owner(
    state: &ServerState,
    identity: &AuthIdentity,
    message_id: &str,
) -> Result<()> {
    let Some(expected) = owner_tag(identity) else {
        return Ok(());
    };
    let owner = state.db.read(|c| {
        let mut stmt = c.prepare(
            "SELECT t.token_id
             FROM playground_messages m
             JOIN playground_threads t ON t.id = m.thread_id
             WHERE m.id = ?1",
        )?;
        let mut rows = stmt.query_map([message_id], |r| r.get::<_, Option<String>>(0))?;
        match rows.next() {
            Some(res) => res,
            None => Ok(None),
        }
    })?;
    if owner.as_deref() != Some(expected.as_str()) {
        return Err(AppError::unauthorized("无权操作其他用户的游乐场消息。"));
    }
    Ok(())
}

fn ensure_image_owner(state: &ServerState, identity: &AuthIdentity, image_id: &str) -> Result<()> {
    let Some(expected) = owner_tag(identity) else {
        return Ok(());
    };
    let owner = state.db.read(|c| {
        let mut stmt = c.prepare(
            "SELECT t.token_id
             FROM playground_images i
             JOIN playground_threads t ON t.id = i.thread_id
             WHERE i.id = ?1",
        )?;
        let mut rows = stmt.query_map([image_id], |r| r.get::<_, Option<String>>(0))?;
        match rows.next() {
            Some(res) => res,
            None => Ok(None),
        }
    })?;
    if owner.as_deref() != Some(expected.as_str()) {
        return Err(AppError::unauthorized("无权操作其他用户的图片资产。"));
    }
    Ok(())
}

fn local_endpoint_for(state: &ServerState, identity: &AuthIdentity) -> Result<Endpoint> {
    let status = state.gateway.status()?;
    let Some(running) = status.running else {
        return Err(AppError::invalid("本地网关没开。").with_hint("先在左下角开启网关。"));
    };
    let api_key = match identity {
        AuthIdentity::Admin => state.gateway.api_key()?,
        AuthIdentity::SubKey { id, .. } => state.gateway.sub_key_reveal(id)?,
    };
    Ok(Endpoint {
        base_url: running.base_url,
        api_key,
    })
}

fn app_status_json(state: &ServerState) -> Result<Value> {
    let paths = &state.cursor.paths;
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "runtimeMode": "server",
        "dataDir": state.data_dir.display().to_string(),
        "cursor": state.cursor.check(),
        "cursorUserDir": paths.user_dir.display().to_string(),
        "cursorAppDir": paths.app.as_ref().map(|p| p.display().to_string()),
        "cursorAppDirSetting": settings::get_raw(&state.db, settings::CURSOR_APP_DIR)?.unwrap_or_default(),
        "cursorVersion": paths.version(),
        "switchMachineIds": settings::get_or(&state.db, settings::SWITCH_MACHINE_IDS, false),
        "backupKeep": settings::get_or(&state.db, settings::BACKUP_KEEP, 10u32),
    }))
}

pub async fn dispatch(state: Arc<ServerState>, cmd: &str, args: Value) -> Result<Value> {
    dispatch_with_identity(state, &AuthIdentity::Admin, cmd, args).await
}

pub async fn dispatch_with_identity(
    state: Arc<ServerState>,
    identity: &AuthIdentity,
    cmd: &str,
    args: Value,
) -> Result<Value> {
    match cmd {
        // ── 应用与系统状态 ──────────────────────────────────────────────────
        "app_status" => app_status_json(&state),
        "app_activity" => {
            let limit: Option<u32> = opt_arg(&args, "limit")?;
            ok(activity::recent(&state.db, limit.unwrap_or(100).min(500))?)
        }
        "app_update_settings" => {
            if let Some(v) = opt_arg::<bool>(&args, "switchMachineIds")? {
                settings::set(&state.db, settings::SWITCH_MACHINE_IDS, &v)?;
            }
            if let Some(v) = opt_arg::<u32>(&args, "backupKeep")? {
                settings::set(&state.db, settings::BACKUP_KEEP, &v.clamp(1, 200))?;
            }
            app_status_json(&state)
        }
        "app_pick_dir" => Ok(Value::Null),

        // ── 权限预检（无头服务端全部免弹窗）────────────────────────────────
        "perms_check" | "perms_request" => Ok(json!({
            "platform": if cfg!(target_os = "macos") { "macos" } else if cfg!(target_os = "windows") { "windows" } else { "linux" },
            "preflightDone": true,
            "items": [],
        })),
        "perms_mark_preflight" | "perms_open_settings" => Ok(Value::Null),

        // ── 整库备份 ────────────────────────────────────────────────────────
        "backup_list" => ok(state.backups.list()?),
        "backup_create" => {
            let made = state.backups.create(&state.db)?;
            activity::info(&state.db, "app", None, format!("已备份到 {}", made.path));
            ok(made)
        }
        "backup_restore" => {
            let file_name: String = arg(&args, "fileName")?;
            let outcome = state.backups.restore(&state.db, &file_name)?;
            activity::warn(
                &state.db,
                "app",
                None,
                format!(
                    "已从备份 {} 还原（还原前状态另存为 {}）",
                    outcome.restored, outcome.safety.file_name
                ),
            );
            ok(outcome)
        }
        "backup_remove" => {
            let file_name: String = arg(&args, "fileName")?;
            state.backups.remove(&file_name)?;
            activity::info(&state.db, "app", None, format!("已删除备份 {file_name}"));
            Ok(Value::Null)
        }
        "backup_reveal" => Err(AppError::invalid("服务端 Web 模式无法打开桌面文件管理器。")
            .with_hint(format!(
                "备份文件位于服务器目录：{}",
                state.backups.dir().display()
            ))),

        // ── 统一网关与通道路由 ──────────────────────────────────────────────
        "gateway_status" => ok(state.gateway.status()?),
        "gateway_usage" => {
            let days: u32 = opt_arg(&args, "days")?.unwrap_or(7);
            let tz_offset_min: i32 = opt_arg(&args, "tzOffsetMin")?.unwrap_or(0);
            ok(state.gateway.usage(days, tz_offset_min)?)
        }
        "gateway_recent_usage" => {
            let limit: usize = arg(&args, "limit")?;
            ok(state.gateway.recent_usage(limit)?)
        }
        "gateway_models" => {
            let mut catalog = state.gateway.catalog();
            if let AuthIdentity::SubKey { id, .. } = identity {
                let keyring = state.gateway.keyring();
                let sub = keyring
                    .read()
                    .ok()
                    .and_then(|kr| kr.sub_key_by_id(id))
                    .ok_or_else(|| AppError::unauthorized("子密钥不存在或已失效。"))?;
                catalog.retain(|entry| {
                    let ch = if entry.vendor == "aetherhub-mesh" {
                        "mesh"
                    } else {
                        entry
                            .id
                            .split_once('/')
                            .map(|(head, _)| head)
                            .unwrap_or("cursor")
                    };
                    sub.allows_channel(ch)
                });
            }
            ok(catalog)
        }
        "gateway_refresh_all_catalogs" => {
            let out = state.gateway.refresh_all_catalogs().await;
            activity::info(
                &state.db,
                "gateway",
                None,
                format!(
                    "全渠道模型目录同步完成：更新 {} 个号池 / {} 个账号（合计 {} 个模型，异常 {}）",
                    out.refreshed_pools,
                    out.refreshed_providers,
                    out.total_models,
                    out.errors.len()
                ),
            );
            ok(out)
        }
        "gateway_local_ips" => ok(aetherhub_gateway::local_lan_ipv4s()),
        "bundle_import" => {
            let opts: aetherhub_gateway::BundleImportOptions = serde_json::from_value(args)
                .map_err(|e| AppError::invalid(format!("导入参数格式错误：{e}")))?;
            let res = state.gateway.import_bundle(opts).await?;
            activity::info(
                &state.db,
                "accounts",
                None,
                format!(
                    "统一 JSON 导入：成功 {} 个账号（跳过 {}，就绪通道 {:?}）",
                    res.accepted, res.failed, res.ensured_channels
                ),
            );
            ok(res)
        }
        "bundle_export" => {
            let opts: aetherhub_gateway::BundleExportOptions =
                serde_json::from_value(args).unwrap_or_default();
            let res = state.gateway.export_bundle(opts)?;
            activity::warn(
                &state.db,
                "accounts",
                None,
                format!("已导出 {} 个账号的明文 JSON 凭证包", res.total),
            );
            ok(res)
        }
        "gateway_start" => {
            let status = state.gateway.start().await?;
            if let Some(r) = &status.running {
                activity::info(&state.db, "gateway", None, format!("网关已开：{}", r.addr));
            }
            ok(status)
        }
        "gateway_stop" => {
            let status = state.gateway.stop().await?;
            activity::info(&state.db, "gateway", None, "网关已关");
            ok(status)
        }
        "gateway_update_settings" => {
            let patch: SettingsPatch = arg(&args, "patch")?;
            let status = state.gateway.update_settings(patch)?;
            state
                .playground
                .set_outbound_proxy(state.gateway.settings().proxy_url);
            ok(status)
        }
        "gateway_test_proxy" => {
            let proxy_url: String = arg(&args, "proxyUrl")?;
            ok(state.gateway.test_proxy(&proxy_url).await?)
        }
        "gateway_proxy_nodes_list" => ok(state.gateway.list_proxy_nodes()),
        "gateway_proxy_node_upsert" => {
            let input: aetherhub_store::proxy_nodes::ProxyNodeInput = arg(&args, "input")?;
            ok(state.gateway.upsert_proxy_node(input)?)
        }
        "gateway_proxy_node_delete" => {
            let node_id: String = arg(&args, "nodeId")?;
            ok(state.gateway.delete_proxy_node(&node_id)?)
        }
        "gateway_account_proxy_bindings_list" => ok(state.gateway.list_account_proxy_bindings()),
        "gateway_account_proxy_bind" => {
            let platform: String = arg(&args, "platform")?;
            let account_id: String = arg(&args, "accountId")?;
            let node_id: Option<String> = opt_arg(&args, "nodeId")?;
            ok(state
                .gateway
                .bind_account_proxy(&platform, &account_id, node_id.as_deref())?)
        }
        "gateway_account_proxy_auto_assign" => {
            let platform: String = arg(&args, "platform")?;
            let mode: Option<aetherhub_store::proxy_nodes::AutoAssignMode> =
                opt_arg(&args, "mode")?;
            ok(state
                .gateway
                .auto_assign_account_proxies(&platform, mode.unwrap_or_default())?)
        }
        "gateway_clash_verge_detect" => {
            let custom_dir: Option<String> = opt_arg(&args, "customDir")?;
            ok(state
                .gateway
                .clash_verge_detect(custom_dir.as_deref())
                .await?)
        }
        "gateway_clash_verge_import_nodes" => {
            let options: Option<aetherhub_gateway::clash_verge::ClashImportOptions> =
                opt_arg(&args, "options")?;
            ok(state
                .gateway
                .clash_verge_import_nodes(options.unwrap_or_default())
                .await?)
        }
        "gateway_clash_verge_apply_listeners" => {
            let options: Option<aetherhub_gateway::clash_verge::ClashApplyListenersOptions> =
                opt_arg(&args, "options")?;
            ok(state
                .gateway
                .clash_verge_apply_listeners(options.unwrap_or_default())
                .await?)
        }
        "gateway_clash_verge_rollback_listeners" => {
            let custom_dir: Option<String> = opt_arg(&args, "customDir")?;
            ok(state
                .gateway
                .clash_verge_rollback_listeners(custom_dir.as_deref())
                .await?)
        }
        "gateway_proxy_nodes_evaluate" => {
            let node_ids: Option<Vec<String>> = opt_arg(&args, "nodeIds")?;
            let concurrency: Option<usize> = opt_arg(&args, "concurrency")?;
            ok(state
                .gateway
                .evaluate_proxy_nodes(node_ids, concurrency)
                .await?)
        }
        "gateway_account_proxy_smart_assign" => {
            let options: Option<aetherhub_store::proxy_nodes::SmartAssignOptions> =
                opt_arg(&args, "options")?;
            ok(state
                .gateway
                .smart_auto_assign_account_proxies(options.unwrap_or_default())?)
        }
        "gateway_account_priority_profiles" => {
            let platform: Option<String> = opt_arg(&args, "platform")?;
            ok(state
                .gateway
                .list_account_priority_profiles(platform.as_deref().unwrap_or("all")))
        }
        "keepalive_run_daily_now" => {
            let platform: Option<String> = opt_arg(&args, "platform")?;
            let action: Option<String> = opt_arg(&args, "action")?;
            let account_id: Option<String> = opt_arg(&args, "accountId")?;
            ok(state
                .gateway
                .keepalive_run_daily_now(
                    platform.as_deref(),
                    action.as_deref(),
                    account_id.as_deref(),
                )
                .await)
        }
        "keepalive_daily_ledger" => {
            let platform: Option<String> = opt_arg(&args, "platform")?;
            ok(state.gateway.keepalive_daily_ledger(platform.as_deref()))
        }
        "keepalive_set_daily_config" => {
            let daily_tasks_enabled: Option<bool> = opt_arg(&args, "dailyTasksEnabled")?;
            let daily_start_hour: Option<u8> = opt_arg(&args, "dailyStartHour")?;
            let daily_end_hour: Option<u8> = opt_arg(&args, "dailyEndHour")?;
            ok(state.gateway.keepalive_set_daily_config(
                daily_tasks_enabled,
                daily_start_hour,
                daily_end_hour,
            )?)
        }
        "gateway_set_route" => {
            let client: String = arg(&args, "client")?;
            let route: Option<ClientRoute> = opt_arg(&args, "route")?;
            state.gateway.set_route(&client, route, None)?;
            ok(state.gateway.status()?)
        }
        "gateway_enroll" => {
            let labels: Vec<String> = arg(&args, "labels")?;
            for l in &labels {
                activity::info(&state.db, "gateway", Some(l.as_str()), "加入网关号池");
            }
            ok(state.gateway.enroll(&labels)?)
        }
        "gateway_unenroll" => {
            let label: String = arg(&args, "label")?;
            activity::info(&state.db, "gateway", Some(label.as_str()), "移出网关号池");
            ok(state.gateway.unenroll(&label)?)
        }
        "gateway_set_current" => {
            let label: String = arg(&args, "label")?;
            activity::info(
                &state.db,
                "gateway",
                Some(label.as_str()),
                "手动指定网关当前号",
            );
            ok(state.gateway.set_current(&label)?)
        }
        "gateway_reset_lane" => ok(state.gateway.reset_lane()?),
        "gateway_channel_set_current" => {
            let channel: String = arg(&args, "channel")?;
            let label: String = arg(&args, "label")?;
            activity::info(
                &state.db,
                &channel,
                Some(label.as_str()),
                "手动指定通道当前号",
            );
            ok(state.gateway.channel_set_current(&channel, &label)?)
        }
        "gateway_channel_reset_lane" => {
            let channel: String = arg(&args, "channel")?;
            ok(state.gateway.channel_reset_lane(&channel)?)
        }
        "gateway_channel_accounts" => {
            let platform: String = arg(&args, "platform")?;
            ok(state.gateway.channel_accounts(&platform)?)
        }
        "gateway_channel_create" => {
            let input: ChannelInput = arg(&args, "input")?;
            let platform = input.platform.clone();
            let members = input.members.len();
            let status = state.gateway.create_channel(input)?;
            if let Some(ch) = status.channels.last() {
                activity::info(
                    &state.db,
                    "gateway",
                    None,
                    format!(
                        "新建通道「{}」（{}/，{platform}，{members} 个号）",
                        ch.label, ch.id
                    ),
                );
            }
            ok(status)
        }
        "gateway_channel_update" => {
            let id: String = arg(&args, "id")?;
            let patch: ChannelPatch = arg(&args, "patch")?;
            let status = state.gateway.update_channel(&id, patch)?;
            activity::info(&state.db, "gateway", None, format!("修改了通道 {id}/"));
            ok(status)
        }
        "gateway_channel_delete" => {
            let id: String = arg(&args, "id")?;
            let key = id.trim().to_ascii_lowercase();
            let status = state.gateway.delete_channel(&key)?;
            let lent = state
                .mesh
                .get_status()
                .await
                .host_channels
                .into_iter()
                .find(|h| h.channel_id.eq_ignore_ascii_case(&key) && h.enabled);
            if let Some(mut host) = lent {
                host.enabled = false;
                host.allowed_models.clear();
                state.mesh.update_host_channel(host).await;
            }
            activity::info(&state.db, "gateway", None, format!("删除了通道 {key}/"));
            ok(status)
        }
        "gateway_account_channels" => {
            let platform: String = arg(&args, "platform")?;
            let account_id: String = arg(&args, "accountId")?;
            let channels: Vec<String> = arg(&args, "channels")?;
            ok(state
                .gateway
                .set_account_channels(&platform, &account_id, &channels)?)
        }
        "gateway_platform_set_current" => {
            let platform: String = arg(&args, "platform")?;
            let label: String = arg(&args, "label")?;
            activity::info(
                &state.db,
                &platform,
                Some(label.as_str()),
                "手动指定通道当前号",
            );
            ok(state.gateway.platform_set_current(&platform, &label)?)
        }
        "gateway_platform_reset_lane" => {
            let platform: String = arg(&args, "platform")?;
            ok(state.gateway.platform_reset_lane(&platform)?)
        }
        "gateway_media_jobs" => {
            let limit: Option<usize> = opt_arg(&args, "limit")?;
            ok(state.gateway.media_jobs(limit.unwrap_or(20)))
        }
        "gateway_requests" => {
            let limit: Option<usize> = opt_arg(&args, "limit")?;
            ok(state.gateway.requests(limit.unwrap_or(100)))
        }
        "gateway_clear_requests" => {
            state.gateway.clear_requests();
            Ok(Value::Null)
        }
        "gateway_reveal_key" => {
            activity::info(&state.db, "gateway", None, "查看网关口令");
            ok(state.gateway.api_key()?)
        }
        "gateway_rotate_key" => {
            activity::info(&state.db, "gateway", None, "更换网关口令");
            ok(state.gateway.rotate_api_key()?)
        }
        "gateway_try" => {
            let request_id: String = arg(&args, "requestId")?;
            let model: String = arg(&args, "model")?;
            let prompt: String = arg(&args, "prompt")?;
            let ep = local_endpoint_for(&state, identity)?;
            let prompt = prompt.trim().to_string();
            if prompt.is_empty() {
                return Err(AppError::invalid("说点什么再试。"));
            }
            let hub = state.events.clone();
            let id = request_id.clone();
            playground::run(&ep.base_url, &ep.api_key, &model, &prompt, |event| {
                hub.emit(
                    events::GATEWAY_TRY,
                    TryFrame {
                        id: id.clone(),
                        event,
                    },
                );
            })
            .await?;
            Ok(Value::Null)
        }

        "gateway_sub_keys_list" => ok(state.gateway.sub_keys_list()?),
        "gateway_sub_key_create" => {
            let input: SubKeyInput = arg(&args, "input")?;
            let created = state.gateway.sub_key_create(input)?;
            activity::info(
                &state.db,
                "gateway",
                Some(&created.sub_key.label),
                format!("新建分发子密钥（{}）", created.sub_key.key_hint),
            );
            ok(created)
        }
        "gateway_sub_key_update" => {
            let id: String = arg(&args, "id")?;
            let patch: SubKeyPatch = arg(&args, "patch")?;
            let updated = state.gateway.sub_key_update(&id, patch)?;
            activity::info(
                &state.db,
                "gateway",
                Some(&updated.label),
                format!("修改了分发子密钥（{}）", updated.key_hint),
            );
            ok(updated)
        }
        "gateway_sub_key_delete" => {
            let id: String = arg(&args, "id")?;
            state.gateway.sub_key_delete(&id)?;
            activity::info(&state.db, "gateway", None, format!("已删除子密钥 {id}"));
            ok(())
        }
        "gateway_sub_key_reveal" => {
            let id: String = arg(&args, "id")?;
            ok(state.gateway.sub_key_reveal(&id)?)
        }
        "gateway_sub_key_settle_reset" => {
            let id: String = arg(&args, "id")?;
            let view = state.gateway.sub_key_settle_reset(&id)?;
            activity::info(
                &state.db,
                "gateway",
                Some(&view.label),
                "已结清并重置子密钥当前计费周期",
            );
            ok(view)
        }
        "gateway_sub_key_statement" => {
            let id: String = match identity {
                AuthIdentity::SubKey { id, .. } => id.clone(),
                AuthIdentity::Admin => arg(&args, "id")?,
            };
            let cny_rate: Option<f64> = opt_arg(&args, "cnyRate")?;
            ok(state.gateway.sub_key_statement(&id, cny_rate)?)
        }
        "gateway_mint_cursor_jwt" => {
            let sub_key_id: Option<String> = opt_arg(&args, "subKeyId")?;
            ok(state.gateway.mint_cursor_jwt(sub_key_id.as_deref())?)
        }

        // ── Cursor 账号池 ───────────────────────────────────────────────────
        "accounts_list" => ok(state.accounts.repo.list_all()?),
        "accounts_set_archived" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            let archived: bool = arg(&args, "archived")?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let account = state
                    .accounts
                    .repo
                    .set_archived(&AccountId::from_raw(id), archived)?;
                activity::info(
                    &state.db,
                    "accounts",
                    Some(&account.email),
                    if archived {
                        "已归档"
                    } else {
                        "已取消归档"
                    },
                );
                out.push(account);
            }
            ok(out)
        }
        "accounts_add" => {
            let email: String = arg(&args, "email")?;
            let refresh_token: Option<String> = opt_arg(&args, "refreshToken")?;
            let access_token: Option<String> = opt_arg(&args, "accessToken")?;
            let cursor_password: Option<String> = opt_arg(&args, "cursorPassword")?;
            let email_password: Option<String> = opt_arg(&args, "emailPassword")?;
            let recovery_email: Option<String> = opt_arg(&args, "recoveryEmail")?;
            let api_key: Option<String> = opt_arg(&args, "apiKey")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let tag: Option<String> = opt_arg(&args, "tag")?;
            let tags = tag
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .map(|t| vec![t])
                .unwrap_or_default();
            let account = state.accounts.repo.upsert(NewAccount {
                email,
                refresh_token,
                access_token,
                cursor_password,
                email_password,
                recovery_email,
                api_key,
                note,
                source: None,
                tags,
            })?;
            activity::info(&state.db, "accounts", Some(&account.email), "已添加账号");
            ok(account)
        }
        "accounts_parse_dump" => {
            let text: String = arg(&args, "text")?;
            ok(aetherhub_accounts::preview_import(&text).1)
        }
        "accounts_import_dump" => {
            let text: String = arg(&args, "text")?;
            let tag: Option<String> = opt_arg(&args, "tag")?;
            let (accepted, report) = aetherhub_accounts::preview_import(&text);
            let mut imported = 0u32;
            let skipped = report.rejected_count;
            let mut failures = Vec::new();
            let mut ids = Vec::new();
            let tag = tag.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
            for parsed in accepted {
                let email = parsed.email.clone();
                let mut new_account: NewAccount = parsed.into();
                if let Some(ref t) = tag {
                    new_account.tags = vec![t.clone()];
                }
                match state.accounts.repo.upsert(new_account) {
                    Ok(account) => {
                        imported += 1;
                        ids.push(account.id.to_string());
                    }
                    Err(err) => failures.push(format!("{email}：{}", err.message)),
                }
            }
            activity::info(
                &state.db,
                "accounts",
                None,
                format!(
                    "批量导入：收下 {imported}，跳过 {}",
                    skipped + failures.len() as u32
                ),
            );
            Ok(json!({
                "imported": imported,
                "skipped": skipped,
                "failures": failures,
                "ids": ids,
            }))
        }
        "accounts_copy_selected" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            let format: String = arg(&args, "format")?;
            let info: Option<HashMap<String, String>> = opt_arg(&args, "info")?;
            let ids: Vec<AccountId> = ids.into_iter().map(AccountId::from_raw).collect();
            if format == "email_session" {
                for id in &ids {
                    let _ = state.accounts.session(id).await;
                }
                activity::warn(
                    &state.db,
                    "accounts",
                    None,
                    format!("已批量复制 {} 个账号的会话 token", ids.len()),
                );
            }
            ok(state
                .accounts
                .repo
                .copy_selected(&ids, &format, &info.unwrap_or_default())?)
        }
        "accounts_export_dump" => {
            let export = state.accounts.repo.export_dump()?;
            let path = state.exports_dir.join(format!(
                "aetherhub-accounts-{}.json",
                aetherhub_core::file_stamp(aetherhub_core::SystemClock.now())
            ));
            write_private_file(&path, export.json.as_bytes())?;
            activity::warn(
                &state.db,
                "accounts",
                None,
                format!(
                    "已导出 {} 个账号的明文凭证：{}",
                    export.count,
                    path.display()
                ),
            );
            Ok(json!({
                "path": path.display().to_string(),
                "count": export.count as u32,
            }))
        }
        "accounts_patch" => {
            let id: String = arg(&args, "id")?;
            let patch: AccountPatch = arg(&args, "patch")?;
            ok(state.accounts.repo.patch(&AccountId::from_raw(id), patch)?)
        }
        "accounts_remove" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let email = state.accounts.repo.get(&id)?.email;
            state.accounts.repo.remove(&id)?;
            activity::info(&state.db, "accounts", Some(&email), "已删除账号");
            Ok(Value::Null)
        }
        "accounts_refresh_usage" => {
            let id: String = arg(&args, "id")?;
            let day_start_ms: Option<i64> = opt_arg(&args, "dayStartMs")?;
            ok(state
                .accounts
                .refresh_usage(&AccountId::from_raw(id), day_start_ms)
                .await?)
        }
        "accounts_refresh_billing" => {
            let id: String = arg(&args, "id")?;
            ok(state
                .accounts
                .refresh_billing(&AccountId::from_raw(id))
                .await?)
        }
        "accounts_list_usage_events" => {
            let id: String = arg(&args, "id")?;
            let page: Option<u32> = opt_arg(&args, "page")?;
            let page_size: Option<u32> = opt_arg(&args, "pageSize")?;
            let start_ms: Option<i64> = opt_arg(&args, "startMs")?;
            let end_ms: Option<i64> = opt_arg(&args, "endMs")?;
            ok(state
                .accounts
                .list_usage_events(
                    &AccountId::from_raw(id),
                    page.unwrap_or(1),
                    page_size.unwrap_or(50),
                    start_ms,
                    end_ms,
                )
                .await?)
        }
        "accounts_set_on_demand" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let limit_cents: Option<f64> = opt_arg(&args, "limitCents")?;
            let day_start_ms: Option<i64> = opt_arg(&args, "dayStartMs")?;
            let usage = state
                .accounts
                .set_on_demand(&id, enabled, limit_cents, day_start_ms)
                .await?;
            let email = state.accounts.repo.get(&id).ok().map(|a| a.email);
            let summary = if !enabled {
                "已关闭按需计费".to_string()
            } else if let Some(cents) = limit_cents.filter(|c| *c > 0.0) {
                format!("已开启按需计费（上限 ${:.0}）", cents / 100.0)
            } else {
                "已开启按需计费（不封顶）".to_string()
            };
            activity::info(&state.db, "accounts", email.as_deref(), summary);
            ok(usage)
        }
        "accounts_refresh_all" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            let day_start_ms: Option<i64> = opt_arg(&args, "dayStartMs")?;
            let ids: Vec<AccountId> = match ids {
                Some(list) => list.into_iter().map(AccountId::from_raw).collect(),
                None => state
                    .accounts
                    .repo
                    .list()?
                    .into_iter()
                    .filter(Account::can_query_usage)
                    .map(|a| a.id)
                    .collect(),
            };
            let hub = state.events.clone();
            let results = state
                .accounts
                .refresh_all(&ids, day_start_ms, &|id, outcome| {
                    hub.emit(
                        events::ACCOUNT_REFRESHED,
                        json!({
                            "id": id.to_string(),
                            "ok": outcome.is_ok(),
                            "message": outcome.err().map(|e| e.message.clone()),
                        }),
                    );
                })
                .await?;
            ok(results.iter().filter(|(_, r)| r.is_ok()).count() as u32)
        }
        "accounts_provision" => {
            let id: String = arg(&args, "id")?;
            let plan: Option<ProvisionPlan> = opt_arg(&args, "plan")?;
            let day_start_ms: Option<i64> = opt_arg(&args, "dayStartMs")?;
            let plan = plan.unwrap_or_default();
            if plan.is_empty() {
                return Err(
                    AppError::invalid("没勾任何要配置的项。").with_hint("至少勾一项再开始。")
                );
            }
            let report = state
                .accounts
                .provision(&AccountId::from_raw(id), &plan, day_start_ms)
                .await?;
            let log = if report.ok() {
                activity::info
            } else {
                activity::warn
            };
            log(&state.db, "accounts", Some(&report.email), report.summary());
            ok(report)
        }
        "accounts_provision_all" => {
            let ids: Option<Vec<String>> = opt_arg(&args, "ids")?;
            let plan: Option<ProvisionPlan> = opt_arg(&args, "plan")?;
            let day_start_ms: Option<i64> = opt_arg(&args, "dayStartMs")?;
            let ids: Vec<AccountId> = match ids {
                Some(list) => list.into_iter().map(AccountId::from_raw).collect(),
                None => state
                    .accounts
                    .repo
                    .list()?
                    .into_iter()
                    .filter(Account::has_usable_session)
                    .map(|a| a.id)
                    .collect(),
            };
            let hub = state.events.clone();
            let reports = state
                .accounts
                .provision_all(&ids, &plan.unwrap_or_default(), day_start_ms, &|report| {
                    hub.emit(events::ACCOUNT_PROVISIONED, report);
                })
                .await?;
            for report in &reports {
                let log = if report.ok() {
                    activity::info
                } else {
                    activity::warn
                };
                log(&state.db, "accounts", Some(&report.email), report.summary());
            }
            ok(reports)
        }
        "accounts_convert_web_to_session" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let before = state.accounts.repo.get(&id)?;
            if before.has_refresh {
                return Err(AppError::invalid(format!(
                    "{} 已经有 refresh_token，不用转换。",
                    before.email
                )));
            }
            let account = state.accounts.convert_web_to_session(&id).await?;
            activity::info(
                &state.db,
                "accounts",
                Some(&account.email),
                "已把 web token 转成桌面 session",
            );
            ok(account)
        }
        "accounts_start_oauth" => {
            let email: String = arg(&args, "email")?;
            let session = Arc::new(OauthSession::start());
            let handle = session.handle();
            state
                .oauth
                .lock()
                .expect("oauth lock")
                .insert(handle.uuid.clone(), session.clone());
            let state_bg = state.clone();
            let uuid = handle.uuid.clone();
            tokio::spawn(async move {
                let http = state_bg.accounts.http().clone();
                let hub = state_bg.events.clone();
                let result = session
                    .poll(
                        &http,
                        aetherhub_accounts::DEFAULT_TIMEOUT,
                        &|st: OauthState| {
                            hub.emit(events::OAUTH_STATE, st);
                        },
                    )
                    .await;
                state_bg.oauth.lock().expect("oauth lock").remove(&uuid);
                match result {
                    Ok(tokens) => match state_bg.accounts.complete_oauth(&email, &tokens).await {
                        Ok(account) => {
                            activity::info(
                                &state_bg.db,
                                "accounts",
                                Some(&account.email),
                                "已通过授权获取 token",
                            );
                            state_bg.events.emit(
                                events::OAUTH_STATE,
                                OauthState::Succeeded {
                                    uuid,
                                    email: Some(account.email),
                                },
                            );
                        }
                        Err(err) => {
                            activity::error(
                                &state_bg.db,
                                "accounts",
                                Some(&email),
                                format!("授权后落库失败：{}", err.message),
                            );
                            state_bg.events.emit(
                                events::OAUTH_STATE,
                                OauthState::Failed {
                                    uuid,
                                    message: err.message,
                                },
                            );
                        }
                    },
                    Err(err) if err.code != ErrorCode::Cancelled => {
                        activity::warn(
                            &state_bg.db,
                            "accounts",
                            Some(&email),
                            format!("授权未完成：{}", err.message),
                        );
                    }
                    Err(_) => {}
                }
            });
            Ok(json!({
                "uuid": handle.uuid,
                "loginUrl": handle.login_url,
                "openedPrivate": false,
            }))
        }
        "accounts_cancel_oauth" => {
            let uuid: String = arg(&args, "uuid")?;
            if let Some(session) = state.oauth.lock().expect("oauth lock").remove(&uuid) {
                session.cancel();
            }
            Ok(Value::Null)
        }
        "accounts_list_sessions" => {
            let id: String = arg(&args, "id")?;
            ok(state
                .accounts
                .list_sessions(&AccountId::from_raw(id))
                .await?)
        }
        "accounts_kick_sessions" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let email = state.accounts.repo.get(&id)?.email;
            let outcome = state.accounts.kick_other_sessions(&id).await?;
            activity::info(
                &state.db,
                "accounts",
                Some(&email),
                format!("已踢掉 {} 个会话", outcome.revoked),
            );
            ok(outcome)
        }
        "accounts_reveal_secret" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let kind: SecretKind = arg(&args, "kind")?;
            let account = state.accounts.repo.get(&id)?;
            let secret = state.accounts.repo.require_secret(&id, kind.into())?;
            activity::warn(
                &state.db,
                "accounts",
                Some(&account.email),
                format!("已查看明文凭证（{:?}）", kind),
            );
            ok(secret.expose().to_string())
        }
        "accounts_reveal_session" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let account = state.accounts.repo.get(&id)?;
            let session = state.accounts.session(&id).await?;
            activity::warn(
                &state.db,
                "accounts",
                Some(&account.email),
                "已查看会话 token（user_id::access）",
            );
            ok(session.session_token.expose().to_string())
        }
        "accounts_mint_api_key" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let account = state.accounts.repo.get(&id)?;
            let minted = state.accounts.mint_api_key(&id).await?;
            activity::info(
                &state.db,
                "accounts",
                Some(&account.email),
                format!("已铸一把 crsr_ API Key（{}）", minted.masked),
            );
            ok(minted)
        }
        "accounts_set_secret" => {
            let id = AccountId::from_raw(arg::<String>(&args, "id")?);
            let kind: SecretKind = arg(&args, "kind")?;
            let value: Option<String> = opt_arg(&args, "value")?;
            let account = state.accounts.repo.get(&id)?;
            let trimmed = value.as_deref().map(str::trim).unwrap_or("");
            if trimmed.is_empty() {
                state.accounts.repo.clear_secret(&id, kind.into())?;
                activity::warn(
                    &state.db,
                    "accounts",
                    Some(&account.email),
                    format!("已清除凭证（{:?}）", kind),
                );
            } else {
                match kind {
                    SecretKind::Access => state.accounts.repo.put_access(&id, trimmed)?,
                    SecretKind::Web => state.accounts.repo.put_web(&id, trimmed)?,
                    _ => state
                        .accounts
                        .repo
                        .put_secret(&id, kind.into(), Some(trimmed))?,
                }
                activity::info(
                    &state.db,
                    "accounts",
                    Some(&account.email),
                    format!("已更新凭证（{:?}）", kind),
                );
            }
            ok(state.accounts.repo.get(&id)?)
        }

        // ── ChatGPT 账号池 ──────────────────────────────────────────────────
        "chatgpt_list" => {
            let mut list = state.chatgpt.list()?;
            if let Ok(rows) = state.gateway.platform_account_totals("chatgpt", 90) {
                let by_name: HashMap<String, _> =
                    rows.into_iter().map(|r| (r.name.clone(), r)).collect();
                for account in &mut list {
                    let key = account.label().to_ascii_lowercase();
                    if let Some(row) = by_name.get(&key) {
                        account.traffic = Some(LocalTraffic {
                            requests: row.calls,
                            tokens: row.tokens,
                            errors: row.errors,
                            days: 90,
                        });
                    }
                }
            }
            ok(list)
        }
        "chatgpt_models" => ok(state.chatgpt.models()),
        "chatgpt_refresh_models" => {
            let models = state.chatgpt.refresh_models_any().await?;
            activity::info(
                &state.db,
                "chatgpt",
                None,
                format!("拉到 Codex 模型目录：{} 个", models.len()),
            );
            ok(models)
        }
        "chatgpt_login_start" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let handle = state.chatgpt.start_login(note).await?;
            activity::info(&state.db, "chatgpt", None, "发起 ChatGPT 授权");
            if handle.callback_listening {
                let chatgpt = state.chatgpt.clone();
                let db = state.db.clone();
                let hub = state.events.clone();
                let session_id = handle.session_id.clone();
                tokio::spawn(async move {
                    let result = chatgpt
                        .wait_login(&session_id, &|st| {
                            hub.emit(events::CHATGPT_LOGIN, st);
                        })
                        .await;
                    if let Ok(up) = result {
                        activity::info(
                            &db,
                            "chatgpt",
                            Some(&up.account.label()),
                            "已通过授权添加 ChatGPT 账号",
                        );
                        let _ = chatgpt.refresh_models(&up.account.id).await;
                    }
                });
            }
            ok(handle)
        }
        "chatgpt_login_complete" => {
            let session_id: String = arg(&args, "sessionId")?;
            let callback: String = arg(&args, "callback")?;
            let up = state.chatgpt.complete_login(&session_id, &callback).await?;
            activity::info(
                &state.db,
                "chatgpt",
                Some(&up.account.label()),
                "已通过回调地址添加 ChatGPT 账号",
            );
            let chatgpt = state.chatgpt.clone();
            let id = up.account.id.clone();
            tokio::spawn(async move {
                let _ = chatgpt.refresh_models(&id).await;
            });
            ok(up.account)
        }
        "chatgpt_login_cancel" => {
            let session_id: String = arg(&args, "sessionId")?;
            state.chatgpt.cancel_login(&session_id);
            Ok(Value::Null)
        }
        "chatgpt_import_codex_cli" => {
            let home = std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| state.home_dir.join(".codex"));
            let up = state.chatgpt.import_codex_cli(&home).await?;
            activity::info(
                &state.db,
                "chatgpt",
                Some(&up.account.label()),
                "从本机 Codex CLI 导入了 ChatGPT 账号",
            );
            ok(up.account)
        }
        "chatgpt_import_text" => {
            let text: String = arg(&args, "text")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let out = state.chatgpt.import_dump(&text, note.as_deref()).await?;
            activity::info(
                &state.db,
                "chatgpt",
                None,
                format!(
                    "导入 ChatGPT 账号：新建 {}，更新 {}",
                    out.created, out.updated
                ),
            );
            if out.accepted() > 0 {
                let chatgpt = state.chatgpt.clone();
                tokio::spawn(async move {
                    let _ = chatgpt.refresh_models_any().await;
                });
            }
            ok(out)
        }
        "chatgpt_remove" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            let label = state.chatgpt.get(&id)?.label();
            state.chatgpt.remove(&id)?;
            state.gateway.forget_account("chatgpt", id.as_str(), &label);
            activity::info(&state.db, "chatgpt", Some(&label), "已删除 ChatGPT 账号");
            Ok(Value::Null)
        }
        "chatgpt_set_enabled" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.chatgpt.set_enabled(&id, enabled)?;
            if !enabled {
                state.gateway.platform_forget("chatgpt", &account.label());
            }
            ok(account)
        }
        "chatgpt_set_note" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.chatgpt.set_note(&id, note.as_deref())?)
        }
        "chatgpt_refresh_usage" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.chatgpt.refresh_usage(&id).await?)
        }
        "chatgpt_refresh_billing" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.chatgpt.refresh_billing(&id).await?)
        }
        "chatgpt_codex_status" => {
            let paths = aetherhub_chatgpt::CodexPaths::detect(
                state.client_backups_dir.join("codex-switch"),
            )?;
            ok(state.chatgpt.codex_switch_status(&paths)?)
        }
        "chatgpt_codex_device_ids" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.chatgpt.codex_device_ids(&id)?)
        }
        "chatgpt_codex_switch" => {
            let id = ChatGptAccountId::from_raw(arg::<String>(&args, "id")?);
            let options: Option<aetherhub_chatgpt::CodexSwitchOptions> = opt_arg(&args, "options")?;
            let paths = aetherhub_chatgpt::CodexPaths::detect(
                state.client_backups_dir.join("codex-switch"),
            )?;
            let out = state
                .chatgpt
                .switch_codex_account(&id, &paths, options.unwrap_or_default())
                .await?;
            activity::info(
                &state.db,
                "chatgpt",
                out.email.as_deref(),
                "已切换本机 Codex 账号（固定机器码已应用）",
            );
            ok(out)
        }
        "chatgpt_codex_restore" => {
            let paths = aetherhub_chatgpt::CodexPaths::detect(
                state.client_backups_dir.join("codex-switch"),
            )?;
            let st = state.chatgpt.restore_codex_original(&paths).await?;
            activity::info(
                &state.db,
                "chatgpt",
                None,
                "已还原切号前的原始 Codex 登录态与机器码",
            );
            ok(st)
        }

        // ── Kiro 账号池 ─────────────────────────────────────────────────────
        "kiro_list" => ok(state.kiro.list()?),
        "kiro_social_start" => {
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let prov = provider.unwrap_or_else(|| "Google".to_string());
            let handle = state.kiro.start_social_login(&prov, note)?;
            activity::info(
                &state.db,
                "kiro",
                None,
                format!("发起 Kiro {} 授权登录", handle.provider),
            );
            ok(handle)
        }
        "kiro_social_complete" => {
            let session_id: String = arg(&args, "sessionId")?;
            let callback: String = arg(&args, "callback")?;
            let up = state
                .kiro
                .complete_social_login(&session_id, &callback)
                .await?;
            activity::info(
                &state.db,
                "kiro",
                Some(&up.account.label()),
                "已通过社交登录添加 Kiro 账号",
            );
            ok(up.account)
        }
        "kiro_social_cancel" => {
            let session_id: String = arg(&args, "sessionId")?;
            state.kiro.cancel_social_login(&session_id);
            Ok(Value::Null)
        }
        "kiro_login_start" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let handle = state.kiro.start_login(note).await?;
            activity::info(&state.db, "kiro", None, "发起 Kiro 设备码授权");
            let kiro = state.kiro.clone();
            let db = state.db.clone();
            let hub = state.events.clone();
            let session_id = handle.session_id.clone();
            tokio::spawn(async move {
                if let Ok(up) = kiro
                    .wait_login(&session_id, &|st| {
                        hub.emit(events::KIRO_LOGIN, st);
                    })
                    .await
                {
                    activity::info(&db, "kiro", Some(&up.account.label()), "已添加 Kiro 账号");
                }
            });
            ok(handle)
        }
        "kiro_login_cancel" => {
            let session_id: String = arg(&args, "sessionId")?;
            state.kiro.cancel_login(&session_id);
            Ok(Value::Null)
        }
        "kiro_import_cli" => {
            let path = state
                .home_dir
                .join(".aws")
                .join("sso")
                .join("cache")
                .join("kiro-auth-token.json");
            let up = state.kiro.import_kiro_cli(&path).await?;
            activity::info(
                &state.db,
                "kiro",
                Some(&up.account.label()),
                "从本机 Kiro 导入了账号",
            );
            ok(up.account)
        }
        "kiro_import_text" => {
            let text: String = arg(&args, "text")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let report = state.kiro.import_dump(&text, note.as_deref()).await?;
            activity::info(
                &state.db,
                "kiro",
                Some(&report.account.label()),
                format!("已导入 {} 个 Kiro 账号", report.accepted.max(1)),
            );
            ok(report.account)
        }
        "kiro_remove" => {
            let id = KiroAccountId::from_raw(arg::<String>(&args, "id")?);
            let account = state.kiro.get(&id)?;
            state
                .gateway
                .forget_account("kiro", id.as_str(), &account.label());
            state.kiro.remove(&id)?;
            activity::info(
                &state.db,
                "kiro",
                Some(&account.label()),
                "已删除 Kiro 账号",
            );
            Ok(Value::Null)
        }
        "kiro_set_enabled" => {
            let id = KiroAccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.kiro.set_enabled(&id, enabled)?;
            if !enabled {
                state.gateway.platform_forget("kiro", &account.label());
            }
            ok(account)
        }
        "kiro_set_note" => {
            let id = KiroAccountId::from_raw(arg::<String>(&args, "id")?);
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.kiro.set_note(&id, note.as_deref())?)
        }
        "kiro_refresh_usage" => {
            let id = KiroAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.kiro.refresh_usage(&id).await?)
        }
        "kiro_active_client" => ok(state.kiro.active_client(&state.home_dir)?),
        "kiro_switch_to_client" => {
            let id = KiroAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.kiro.switch_to_client(&id, &state.home_dir).await?)
        }

        // ── ZCode 账号池 ────────────────────────────────────────────────────
        "zcode_list" => ok(state.zcode.list()?),
        "zcode_probe_client" => Ok(json!({
            "present": state.zcode.client_credentials_present(),
            "path": state.zcode.client_credentials_path().display().to_string(),
        })),
        "zcode_import_client" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let report = state.zcode.import_from_client(note.as_deref())?;
            for a in &report.accounts {
                activity::info(
                    &state.db,
                    "zcode",
                    Some(&a.label()),
                    "从本机 ZCode 客户端导入",
                );
            }
            ok(report)
        }
        "zcode_import_text" => {
            let text: String = arg(&args, "text")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let provider = provider
                .as_deref()
                .map(ZcodeProvider::parse)
                .unwrap_or(ZcodeProvider::Zai);
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let report = state.zcode.import_text(&text, provider, note.as_deref())?;
            for a in &report.accounts {
                activity::info(&state.db, "zcode", Some(&a.label()), "已导入 ZCode 账号");
            }
            ok(report)
        }
        "zcode_remove" => {
            let id = ZcodeAccountId::from_raw(arg::<String>(&args, "id")?);
            let account = state.zcode.get(&id)?;
            state
                .gateway
                .forget_account("zcode", id.as_str(), &account.label());
            state.zcode.remove(&id)?;
            activity::info(
                &state.db,
                "zcode",
                Some(&account.label()),
                "已删除 ZCode 账号",
            );
            Ok(Value::Null)
        }
        "zcode_set_enabled" => {
            let id = ZcodeAccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.zcode.set_enabled(&id, enabled)?;
            if !enabled {
                state.gateway.platform_forget("zcode", &account.label());
            }
            ok(account)
        }
        "zcode_set_note" => {
            let id = ZcodeAccountId::from_raw(arg::<String>(&args, "id")?);
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.zcode.set_note(&id, note.as_deref())?)
        }
        "zcode_refresh_quota" => {
            let id: String = arg(&args, "id")?;
            ok(state.zcode.refresh_quota(&id).await?)
        }

        // ── Qoder 账号池 ────────────────────────────────────────────────────
        "qoder_list" => ok(state.qoder.list()?),
        "qoder_import_text" => {
            let text: String = arg(&args, "text")?;
            let backend: Option<String> = opt_arg(&args, "backend")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let backend = backend
                .as_deref()
                .map(QoderBackend::parse)
                .unwrap_or(QoderBackend::Global);
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let report = state
                .qoder
                .import_text(&text, backend, note.as_deref())
                .await?;
            for a in &report.accounts {
                activity::info(&state.db, "qoder", Some(&a.label()), "已导入 Qoder 账号");
            }
            ok(report)
        }
        "qoder_remove" => {
            let id = QoderAccountId::from_raw(arg::<String>(&args, "id")?);
            let account = state.qoder.get(&id)?;
            state
                .gateway
                .forget_account("qoder", id.as_str(), &account.label());
            state.qoder.remove(&id)?;
            activity::info(
                &state.db,
                "qoder",
                Some(&account.label()),
                "已删除 Qoder 账号",
            );
            Ok(Value::Null)
        }
        "qoder_set_enabled" => {
            let id = QoderAccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.qoder.set_enabled(&id, enabled)?;
            if !enabled {
                state.gateway.platform_forget("qoder", &account.label());
            }
            ok(account)
        }
        "qoder_set_note" => {
            let id = QoderAccountId::from_raw(arg::<String>(&args, "id")?);
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.qoder.set_note(&id, note.as_deref())?)
        }
        "qoder_refresh_usage" => {
            let id = QoderAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.qoder.refresh_usage(&id).await?)
        }

        // ── Claude 账号池 ───────────────────────────────────────────────────
        "claude_list" => ok(state.claude.list()?),
        "claude_login_start" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let started = state.claude.start_login(note).await?;
            activity::info(&state.db, "claude", None, "发起 Claude 授权");
            if started.callback_listening {
                let claude = state.claude.clone();
                let db = state.db.clone();
                let hub = state.events.clone();
                let session_id = started.login_id.clone();
                tokio::spawn(async move {
                    if let Ok(account) = claude
                        .wait_login(&session_id, &|st| {
                            hub.emit(events::CLAUDE_LOGIN, st);
                        })
                        .await
                    {
                        activity::info(
                            &db,
                            "claude",
                            Some(&account.label),
                            "已通过授权添加 Claude 账号",
                        );
                    }
                });
            }
            ok(started)
        }
        "claude_login_cancel" => {
            state.claude.cancel_login();
            Ok(Value::Null)
        }
        "claude_import_text" => {
            let text: String = arg(&args, "text")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let report = state.claude.import_text(&text, note.as_deref()).await?;
            for a in &report.accounts {
                activity::info(&state.db, "claude", Some(&a.label), "已添加 Claude 账号");
            }
            ok(report)
        }
        "claude_probe_local" => ok(state.claude.probe_local()),
        "claude_import_local" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let report = state.claude.import_local(note.as_deref()).await?;
            for a in &report.accounts {
                activity::info(
                    &state.db,
                    "claude",
                    Some(&a.label),
                    "已从本机 Claude Code 导入账号",
                );
            }
            ok(report)
        }
        "claude_refresh_quota" => {
            let id = ClaudeAccountId::from_raw(arg::<String>(&args, "id")?);
            ok(state.claude.refresh_quota(&id).await?)
        }
        "claude_remove" => {
            let id = ClaudeAccountId::from_raw(arg::<String>(&args, "id")?);
            let label = state
                .claude
                .list()?
                .into_iter()
                .find(|a| a.id == id)
                .map(|a| a.label);
            state.claude.remove(&id)?;
            state
                .gateway
                .forget_account("claude", id.as_str(), label.as_deref().unwrap_or(""));
            activity::info(&state.db, "claude", label.as_deref(), "已删除 Claude 账号");
            Ok(Value::Null)
        }
        "claude_set_enabled" => {
            let id = ClaudeAccountId::from_raw(arg::<String>(&args, "id")?);
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.claude.set_enabled(&id, enabled)?;
            if !enabled {
                state.gateway.platform_forget("claude", &account.label);
            }
            ok(account)
        }
        "claude_set_note" => {
            let id = ClaudeAccountId::from_raw(arg::<String>(&args, "id")?);
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.claude.set_note(&id, note.as_deref())?)
        }

        // ── Google Antigravity 账号池 ───────────────────────────────────────
        "antigravity_list" => ok(state.antigravity.list()?),
        "antigravity_login_start" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let started = state.antigravity.start_login(note).await?;
            activity::info(
                &state.db,
                "antigravity",
                None,
                "发起 Google Antigravity 授权",
            );
            if started.callback_listening {
                let antigravity = state.antigravity.clone();
                let db = state.db.clone();
                let hub = state.events.clone();
                let session_id = started.login_id.clone();
                tokio::spawn(async move {
                    if let Ok(account) = antigravity
                        .wait_login(&session_id, &|st| {
                            hub.emit(events::ANTIGRAVITY_LOGIN, st);
                        })
                        .await
                    {
                        activity::info(
                            &db,
                            "antigravity",
                            Some(&account.label),
                            "已通过授权添加 Google Antigravity 账号",
                        );
                    }
                });
            }
            ok(started)
        }
        "antigravity_login_cancel" => {
            state.antigravity.cancel_login();
            Ok(Value::Null)
        }
        "antigravity_import_text" => {
            let text: String = arg(&args, "text")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let account = state.antigravity.import_text(&text, note).await?;
            activity::info(
                &state.db,
                "antigravity",
                Some(&account.label),
                "已添加 Google Antigravity 账号",
            );
            ok(account)
        }
        "antigravity_probe_local" => ok(state.antigravity.probe_local().await?),
        "antigravity_import_local" => {
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let account = state.antigravity.import_local(note).await?;
            activity::info(
                &state.db,
                "antigravity",
                Some(&account.label),
                "已从本机导入 Google Antigravity 账号",
            );
            ok(account)
        }
        "antigravity_remove" => {
            let id: String = arg(&args, "id")?;
            let label = state
                .antigravity
                .list()?
                .into_iter()
                .find(|a| a.id.as_str() == id)
                .map(|a| a.label);
            state.antigravity.remove(&id)?;
            state
                .gateway
                .forget_account("antigravity", &id, label.as_deref().unwrap_or(""));
            activity::info(
                &state.db,
                "antigravity",
                label.as_deref(),
                "已删除 Google Antigravity 账号",
            );
            Ok(Value::Null)
        }
        "antigravity_set_enabled" => {
            let id: String = arg(&args, "id")?;
            let enabled: bool = arg(&args, "enabled")?;
            let account = state.antigravity.set_enabled(&id, enabled)?;
            if !enabled {
                state
                    .gateway
                    .platform_forget("antigravity", &account.label());
            }
            ok(account)
        }
        "antigravity_set_note" => {
            let id: String = arg(&args, "id")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            ok(state.antigravity.set_note(&id, note)?)
        }
        "antigravity_refresh_quota" => {
            let id: String = arg(&args, "id")?;
            ok(state.antigravity.refresh_quota(&id).await?)
        }
        "antigravity_active_client" => ok(state.antigravity.active_client()?),
        "antigravity_switch_to_client" => {
            let id: String = arg(&args, "id")?;
            ok(state.antigravity.switch_to_client(&id).await?)
        }

        // ── Gemini Web 账号池 ───────────────────────────────────────────────
        "gemini_web_list" => ok(state.gemini_web.list()?),
        "gemini_web_import" => {
            let cookie: String = arg(&args, "cookie")?;
            let email: Option<String> = opt_arg(&args, "email")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            ok(state.gemini_web.import_cookie(&cookie, email, note)?)
        }
        "gemini_web_remove" => {
            let id: String = arg(&args, "id")?;
            let label = state
                .gemini_web
                .list()?
                .into_iter()
                .find(|a| a.id.as_str() == id)
                .map(|a| a.label);
            state.gemini_web.remove(&id)?;
            state
                .gateway
                .forget_account("gemini-web", &id, label.as_deref().unwrap_or(""));
            Ok(Value::Null)
        }
        "gemini_web_set_enabled" => {
            let id: String = arg(&args, "id")?;
            let enabled: bool = arg(&args, "enabled")?;
            ok(state.gemini_web.set_enabled(&id, enabled)?)
        }
        "gemini_web_set_note" => {
            let id: String = arg(&args, "id")?;
            let note: Option<String> = opt_arg(&args, "note")?;
            ok(state.gemini_web.set_note(&id, note)?)
        }

        // ── API Key 供应商 ──────────────────────────────────────────────────
        "key_providers_list" => ok(key_providers::list(&state.db)?),
        "key_providers_save" => {
            let input: key_providers::KeyProviderInput = arg(&args, "input")?;
            let before = input
                .id
                .as_deref()
                .and_then(|id| key_providers::get(&state.db, id).ok());
            let saved = key_providers::save(&state.db, state.secrets.as_ref(), input)?;
            if let Some(old) = &before {
                state.gateway.platform_forget("provider", &old.name);
            }
            state.gateway.platform_forget("provider", &saved.name);
            activity::info(
                &state.db,
                "provider",
                None,
                format!(
                    "已保存供应商「{}」（{} 个模型）",
                    saved.name,
                    saved.models.len()
                ),
            );
            ok(saved)
        }
        "key_providers_set_enabled" => {
            let id: String = arg(&args, "id")?;
            let enabled: bool = arg(&args, "enabled")?;
            let saved = key_providers::set_enabled(&state.db, &id, enabled)?;
            state.gateway.platform_forget("provider", &saved.name);
            ok(saved)
        }
        "key_providers_delete" => {
            let id: String = arg(&args, "id")?;
            let name = key_providers::get(&state.db, &id).map(|p| p.name).ok();
            key_providers::delete(&state.db, state.secrets.as_ref(), &id)?;
            state
                .gateway
                .forget_account("provider", &id, name.as_deref().unwrap_or(""));
            activity::info(
                &state.db,
                "provider",
                None,
                format!("已删除供应商 {}", name.unwrap_or_default()),
            );
            Ok(Value::Null)
        }
        "key_providers_reveal" => {
            let id: String = arg(&args, "id")?;
            let provider = key_providers::get(&state.db, &id)?;
            let secret = key_providers::load_key(state.secrets.as_ref(), &provider.id)?;
            activity::info(
                &state.db,
                "provider",
                None,
                format!("查看了供应商「{}」的 API Key", provider.name),
            );
            ok(secret.expose().to_string())
        }
        "key_providers_models" => {
            let query: ModelsQuery = arg(&args, "query")?;
            ok(providers::fetch_models(&state, query).await?)
        }
        "key_providers_sync_models" => {
            let provider_id: String = arg(&args, "providerId")?;
            let out = state.gateway.sync_provider_models(&provider_id).await?;
            state
                .gateway
                .platform_forget("provider", &out.provider.name);
            if let Some(pool_id) = out.provider.api_format.builtin_pool_id() {
                state.gateway.platform_forget(pool_id, &out.provider.name);
            }
            activity::info(
                &state.db,
                "provider",
                Some(out.provider.name.as_str()),
                format!(
                    "已同步模型目录：共 {} 个（新增 {}，来源：{}）",
                    out.total, out.added, out.source
                ),
            );
            ok(out)
        }
        "key_providers_ping" => {
            let query: PingQuery = arg(&args, "query")?;
            ok(providers::ping_provider(&state, query).await?)
        }

        // ── 本机客户端一键接入 ──────────────────────────────────────────────
        "connect_inspect" => {
            let tool: String = arg(&args, "tool")?;
            ok(connect_ops::inspect(&state, &tool)?)
        }
        "connect_inspect_all" => ok(connect_ops::inspect_all(&state)?),
        "connect_apply" => {
            let tool: String = arg(&args, "tool")?;
            let route: ClientRoute = arg(&args, "route")?;
            ok(connect_ops::apply(&state, &tool, route).await?)
        }
        "connect_revert" => {
            let tool: String = arg(&args, "tool")?;
            ok(connect_ops::revert(&state, &tool)?)
        }
        "connect_test" => {
            let tool: String = arg(&args, "tool")?;
            let prompt: Option<String> = opt_arg(&args, "prompt")?;
            ok(connect_ops::test(&state, &tool, prompt).await?)
        }

        // ── Nexus Mesh 去中心化网络 ─────────────────────────────────────────
        "mesh_get_status" => ok(state.mesh.get_status().await),
        "mesh_set_sharing" => {
            let enabled: bool = arg(&args, "enabled")?;
            state.mesh.set_sharing_enabled(enabled).await;
            ok(state.mesh.get_status().await)
        }
        "mesh_update_config" => {
            let config: MeshConfig = arg(&args, "config")?;
            state.mesh.update_config(config).await;
            ok(state.mesh.get_status().await)
        }
        "mesh_generate_pairing_code" => {
            let max_uses: Option<u32> = opt_arg(&args, "maxUses")?;
            let ttl_secs: Option<u64> = opt_arg(&args, "ttlSecs")?;
            let res = if max_uses.is_some() || ttl_secs.is_some() {
                state
                    .mesh
                    .generate_pairing_code_with_options(
                        max_uses.unwrap_or(1),
                        ttl_secs.unwrap_or(600),
                    )
                    .await
            } else {
                state.mesh.generate_pairing_code().await
            };
            ok(res.map_err(AppError::network)?)
        }
        "mesh_pair_device" => {
            let code: String = arg(&args, "code")?;
            let peer_name: Option<String> = opt_arg(&args, "peerName")?;
            ok(state
                .mesh
                .pair_device(&code, peer_name)
                .await
                .map_err(AppError::invalid)?)
        }
        "mesh_unpair_device" => {
            let peer_node_id: String = arg(&args, "peerNodeId")?;
            ok(state.mesh.unpair_device(&peer_node_id).await)
        }
        "mesh_revoke_authorized_peer" => {
            let pubkey: String = arg(&args, "pubkey")?;
            ok(state.mesh.revoke_authorized_peer(&pubkey).await)
        }
        "mesh_update_peer_channels" => {
            let peer_node_id: String = arg(&args, "peerNodeId")?;
            let shared_channels: Vec<String> = arg(&args, "sharedChannels")?;
            ok(state
                .mesh
                .update_peer_channels(&peer_node_id, shared_channels)
                .await)
        }
        "mesh_update_authorized_peer_channels" => {
            let pubkey: String = arg(&args, "pubkey")?;
            let channels: Vec<String> = arg(&args, "channels")?;
            ok(state
                .mesh
                .update_authorized_peer_channels(&pubkey, channels)
                .await)
        }
        "mesh_sync_peer" => {
            let peer_node_id: String = arg(&args, "peerNodeId")?;
            ok(state
                .mesh
                .sync_peer_catalog(&peer_node_id)
                .await
                .map_err(AppError::network)?)
        }
        "mesh_update_host_channel" => {
            let channel: HostChannel = arg(&args, "channel")?;
            ok(state.mesh.update_host_channel(channel).await)
        }
        "mesh_update_device_name" => {
            let name: String = arg(&args, "name")?;
            state.mesh.update_device_name(name).await;
            ok(state.mesh.get_status().await)
        }

        // ── 游乐场（体验工作台）────────────────────────────────────────────
        "playground_threads" => {
            let kind: Option<Kind> = opt_arg(&args, "kind")?;
            let mut threads = state.playground.threads(kind)?;
            if let Some(expected) = owner_tag(identity) {
                threads.retain(|t| t.thread.token_id.as_deref() == Some(expected.as_str()));
            }
            ok(threads)
        }
        "playground_thread" => {
            let id: String = arg(&args, "id")?;
            ok(ensure_thread_owner(&state, identity, &id)?)
        }
        "playground_thread_create" => {
            let kind: Kind = arg(&args, "kind")?;
            let model: String = arg(&args, "model")?;
            let owner = owner_tag(identity);
            ok(state
                .playground
                .create_thread(kind, Source::Local, &model, owner.as_deref())?)
        }
        "playground_thread_seed" => {
            let model: String = arg(&args, "model")?;
            let prompt: String = arg(&args, "prompt")?;
            let reply: String = arg(&args, "reply")?;
            let owner = owner_tag(identity);
            ok(state.playground.seed_thread(
                Source::Local,
                &model,
                &prompt,
                &reply,
                owner.as_deref(),
            )?)
        }
        "playground_thread_rename" => {
            let id: String = arg(&args, "id")?;
            let title: String = arg(&args, "title")?;
            ensure_thread_owner(&state, identity, &id)?;
            ok(state.playground.rename_thread(&id, &title)?)
        }
        "playground_thread_set_target" => {
            let id: String = arg(&args, "id")?;
            let model: String = arg(&args, "model")?;
            ensure_thread_owner(&state, identity, &id)?;
            let owner = owner_tag(identity);
            ok(state
                .playground
                .set_target(&id, Source::Local, &model, owner.as_deref())?)
        }
        "playground_thread_delete" => {
            let id: String = arg(&args, "id")?;
            ensure_thread_owner(&state, identity, &id)?;
            state.playground.delete_thread(&id)?;
            Ok(Value::Null)
        }
        "playground_message_delete" => {
            let id: String = arg(&args, "id")?;
            ensure_message_owner(&state, identity, &id)?;
            state.playground.delete_message(&id)?;
            Ok(Value::Null)
        }
        "playground_active" => {
            let thread_id: String = arg(&args, "threadId")?;
            ensure_thread_owner(&state, identity, &thread_id)?;
            ok(state.playground.active(&thread_id))
        }
        "playground_chat_send" => {
            let request_id: String = arg(&args, "requestId")?;
            let thread_id: String = arg(&args, "threadId")?;
            let prompt: Option<String> = opt_arg(&args, "prompt")?;
            let attachments: Option<Vec<Attachment>> = opt_arg(&args, "attachments")?;
            if request_id.trim().is_empty() {
                return Err(AppError::invalid("缺少 request_id。"));
            }
            ensure_thread_owner(&state, identity, &thread_id)?;
            let ep = local_endpoint_for(&state, identity)?;
            let hub = state.events.clone();
            let id = request_id.clone();
            let _req_guard = PlaygroundRequestGuard::acquire(&request_id, identity)?;
            let res = state
                .playground
                .chat(
                    &request_id,
                    &thread_id,
                    prompt.as_deref(),
                    attachments.as_deref().unwrap_or(&[]),
                    &ep,
                    |event| {
                        hub.emit(
                            events::PLAYGROUND_CHAT,
                            TryFrame {
                                id: id.clone(),
                                event,
                            },
                        );
                    },
                )
                .await;
            ok(res?)
        }
        "playground_stop" => {
            let request_id: String = arg(&args, "requestId")?;
            if let Some(expected) = owner_tag(identity) {
                let allowed = playground_request_owners()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&request_id)
                    .and_then(|o| o.as_deref())
                    .is_some_and(|o| o == expected);
                if !allowed {
                    return Err(AppError::unauthorized("无权停止其他用户的游乐场请求。"));
                }
            }
            ok(state.playground.stop(&request_id))
        }
        "playground_image_generate" => {
            let request_id: String = arg(&args, "requestId")?;
            let thread_id: String = arg(&args, "threadId")?;
            let request: ImageRequest = arg(&args, "request")?;
            if request_id.trim().is_empty() {
                return Err(AppError::invalid("缺少 request_id。"));
            }
            ensure_thread_owner(&state, identity, &thread_id)?;
            let ep = local_endpoint_for(&state, identity)?;
            let _req_guard = PlaygroundRequestGuard::acquire(&request_id, identity)?;
            ok(state
                .playground
                .generate_image(&request_id, &thread_id, request, &ep)
                .await?)
        }
        "playground_video_generate" => {
            let request_id: String = arg(&args, "requestId")?;
            let thread_id: String = arg(&args, "threadId")?;
            let request: VideoRequest = arg(&args, "request")?;
            if request_id.trim().is_empty() {
                return Err(AppError::invalid("缺少 request_id。"));
            }
            ensure_thread_owner(&state, identity, &thread_id)?;
            let ep = local_endpoint_for(&state, identity)?;
            let _req_guard = PlaygroundRequestGuard::acquire(&request_id, identity)?;
            ok(state
                .playground
                .generate_video(&request_id, &thread_id, request, &ep)
                .await?)
        }
        "playground_assets" => {
            let mut assets = state.playground.assets()?;
            if let Some(expected) = owner_tag(identity) {
                let owned_threads: std::collections::HashSet<String> = state
                    .playground
                    .threads(None)?
                    .into_iter()
                    .filter(|t| t.thread.token_id.as_deref() == Some(expected.as_str()))
                    .map(|t| t.thread.id)
                    .collect();
                assets.retain(|a| owned_threads.contains(&a.thread_id));
            }
            ok(assets)
        }
        "playground_image_delete" => {
            let id: String = arg(&args, "id")?;
            ensure_image_owner(&state, identity, &id)?;
            state.playground.delete_image(&id)?;
            Ok(Value::Null)
        }
        "playground_image_reveal" => Err(AppError::invalid(
            "服务端 Web 模式无法打开桌面文件管理器，可直接右键图片另存为。",
        )),

        // ── 桌面专属页面只读安全兜底（防止手动输 hash 崩溃）────────────────
        "crsr_status" => Ok(json!({
            "cursorVersion": null,
            "supportedVersion": "server",
            "versionSupported": false,
            "installed": false,
            "complete": false,
            "hits": 0,
            "expectedHits": 0,
            "anchors": 0,
            "patchedFiles": [],
            "sandConflict": null,
            "backups": 0,
            "credential": null,
        })),
        "cursor_direct_status" => Ok(json!({
            "cursorRunning": false,
            "activeBackendUrl": null,
            "attachedToGateway": false,
            "http2DisabledInSettings": false,
            "remoteExtensionInstalled": false,
        })),
        "cursor_direct_launch_remote" => {
            let backend_url: String = arg(&args, "backendUrl")?;
            let access_jwt: Option<String> = opt_arg(&args, "accessJwt")?;
            let res = aetherhub_cursor::launch_with_backend_url(
                &state.cursor,
                &backend_url,
                access_jwt.as_deref(),
            )?;
            ok(res)
        }
        "switcher_overview" => Ok(json!({
            "current": null,
            "machineIdShort": null,
            "machineIdOwner": null,
            "hasOriginalMachine": false,
            "cursorRunning": false,
            "check": state.cursor.check(),
        })),
        "switcher_list" | "switcher_backups" | "crsr_backups" | "crsr_get_custom_models" => {
            Ok(json!([]))
        }

        other => Err(AppError::new(
            ErrorCode::UnsupportedPlatform,
            format!("无头服务端不支持桌面专属命令 `{other}`。"),
        )),
    }
}
