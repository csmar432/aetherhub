//! Cursor 客户端原生接入与 Connect-RPC 转译模块。
//!
//! 提供两大核心能力：
//! - Target 1: Cursor-to-Cursor 原生直通（本地号池自动轮询 / 跨机云端 Mesh 透传，伴随指纹归一化）
//! - Target 2: 跨协议模型转译（将 Claude Messages / OpenAI / DeepSeek 原生接入 Cursor Composer Agent，
//!   完整保留思考签名、Tool Calling 与 FastApply 混合分流保护）

pub mod agent_server;
pub mod control_plane;
pub mod cors;
pub mod mock_server;
pub mod model_catalog;
pub mod native_relay;
pub mod proto;
pub mod proto_bridge;
pub mod router;
pub mod split_tunnel;

use crate::channel::{Capability, ChannelRegistry, CHATGPT, CLAUDE, KIRO, MESH};
use crate::ledger::{BillingMeta, RequestRecord};
use crate::normalized::Usage;
use crate::pricing;
use crate::reqlog::LogEntry;
use crate::routes::ClientRoute;
use crate::server::Gateway;
use crate::sub_keys::AuthPrincipal;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{any, post};
use axum::{Extension, Router};
use std::sync::Arc;

/// 解析 Cursor 模型名字符串（支持剥离 `[context=...,effort=...,fast=...]` 变体参数与 `(Nexus)` / `[Nexus]` 标记，顺序不限）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedCursorModelSpec {
    pub model_id: String,
    pub has_nexus_tag: bool,
    pub context: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
}

fn strip_trailing_nexus_tags(mut s: &str) -> (&str, bool) {
    let mut found = false;
    loop {
        let trimmed = s.trim_end();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(prefix_len) = lower
            .strip_suffix("(aetherhub)")
            .or_else(|| lower.strip_suffix("[aetherhub]"))
            .or_else(|| lower.strip_suffix("(nexus)"))
            .or_else(|| lower.strip_suffix("[nexus]"))
            .map(|p| p.len())
        {
            s = &trimmed[..prefix_len];
            found = true;
        } else {
            return (trimmed, found);
        }
    }
}

pub fn parse_cursor_model_spec(raw: &str) -> ParsedCursorModelSpec {
    let (after_tail_tag, tag_tail) = strip_trailing_nexus_tags(raw.trim());
    let mut context = None;
    let mut effort = None;
    let mut fast = None;

    let base_slice = if after_tail_tag.ends_with(']') {
        if let Some(open_idx) = after_tail_tag.rfind('[') {
            let inside = &after_tail_tag[open_idx + 1..after_tail_tag.len() - 1];
            if inside.contains('=') {
                for part in inside.split(',') {
                    if let Some((k, v)) = part.split_once('=') {
                        let k_low = k.trim().to_ascii_lowercase();
                        let v_low = v.trim().to_ascii_lowercase();
                        match k_low.as_str() {
                            "context" if !v_low.is_empty() => context = Some(v_low),
                            "effort" | "reasoning" if !v_low.is_empty() => effort = Some(v_low),
                            "fast" => {
                                fast = match v_low.as_str() {
                                    "true" | "1" => Some(true),
                                    "false" | "0" => Some(false),
                                    _ => None,
                                };
                            }
                            _ => {}
                        }
                    }
                }
                &after_tail_tag[..open_idx]
            } else {
                after_tail_tag
            }
        } else {
            after_tail_tag
        }
    } else {
        after_tail_tag
    };

    let (clean_base, tag_head) = strip_trailing_nexus_tags(base_slice);

    ParsedCursorModelSpec {
        model_id: clean_base.trim().to_string(),
        has_nexus_tag: tag_tail || tag_head,
        context,
        effort,
        fast,
    }
}

/// 将 Cursor 的 `effort` 档位（`low`/`medium`/`high`/`max`）归一化为上游标准 `reasoning_effort` 值。
pub fn normalize_reasoning_effort(raw_effort: &str) -> String {
    match raw_effort.trim().to_ascii_lowercase().as_str() {
        "max" | "xhigh" | "extra_high" | "extra-high" => "xhigh".to_string(),
        "high" => "high".to_string(),
        "medium" | "med" => "medium".to_string(),
        "low" => "low".to_string(),
        other => other.to_string(),
    }
}

/// Cursor 发来的裸模型名补上通道前缀：
/// - `kiro-*` → Kiro
/// - `gpt-4*` / `gpt-5*` / `gpt-6*` / `o1` / `o3` / `o4` / `codex` → ChatGPT
/// - `claude-*` → Claude
/// - `gemini-*` → Antigravity / Gemini
/// - `grok-*` → Grok / xAI
/// - `glm-*` → GLM / Zhipu
///
/// Mesh 认领的（对端节点共享的模型）不动。对应平台一条通道都没有时补的是平台自己的前缀墓碑。
pub fn qualify_bare(reg: &ChannelRegistry, model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.contains('/') {
        return trimmed.to_string();
    }
    let m_lower = trimmed.to_ascii_lowercase();
    let mesh_owns = || {
        reg.get(MESH)
            .is_some_and(|c| c.gate.owns(Capability::Chat, trimmed))
    };
    let find_extra_owner = || {
        for ch in reg.extras() {
            if ch.id != crate::channel::CURSOR
                && ch.id != MESH
                && ch.gate.ready()
                && (ch.gate.claims_bare(trimmed) || ch.gate.owns(Capability::Chat, trimmed))
            {
                return Some(ch.id);
            }
        }
        None
    };
    let first_of_candidates = |platforms: &[&str], fallback: &'static str| -> &str {
        if let Some(extra_id) = find_extra_owner() {
            return extra_id;
        }
        for &p in platforms {
            if let Some(ch) = reg.first_of_platform(p) {
                return ch.id;
            }
            if let Some(ch) = reg.get(p) {
                return ch.id;
            }
        }
        fallback
    };

    let head: &str = if m_lower.starts_with("kiro-") {
        if mesh_owns() {
            return trimmed.to_string();
        }
        reg.first_of_platform(KIRO).map_or(KIRO, |ch| ch.id)
    } else if m_lower.contains("gpt-6")
        || m_lower.contains("gpt-5")
        || m_lower.contains("gpt-4")
        || m_lower.starts_with("o1")
        || m_lower.starts_with("o3")
        || m_lower.starts_with("o4")
        || m_lower.contains("codex")
    {
        if mesh_owns() && reg.first_of_platform(CHATGPT).is_none() {
            return trimmed.to_string();
        }
        reg.first_of_platform(CHATGPT).map_or(CHATGPT, |ch| ch.id)
    } else if m_lower.contains("claude-") {
        if mesh_owns() {
            return trimmed.to_string();
        }
        reg.first_of_platform(CLAUDE).map_or(CLAUDE, |ch| ch.id)
    } else if m_lower.starts_with("gemini-") || m_lower.contains("gemini-") {
        if mesh_owns() {
            return trimmed.to_string();
        }
        first_of_candidates(&["antigravity", "gemini", "google"], "gemini")
    } else if m_lower.starts_with("grok-") || m_lower.contains("grok-") {
        if mesh_owns() {
            return trimmed.to_string();
        }
        first_of_candidates(&["grok", "xai"], "grok")
    } else if m_lower.starts_with("glm-") || m_lower.contains("glm-") {
        if mesh_owns() {
            return trimmed.to_string();
        }
        first_of_candidates(&["glm", "zhipu", "bigmodel"], "glm")
    } else if let Some(extra_id) = find_extra_owner() {
        extra_id
    } else {
        return trimmed.to_string();
    };

    format!("{head}/{trimmed}")
}

/// 读取当前请求身份（优先子密钥专属 `client_routes["cursor"]`，回退全局 `gw.routes["cursor"]`）对应的 Cursor 路由配置。
pub fn effective_cursor_route(gw: &Gateway, principal: &AuthPrincipal) -> Option<ClientRoute> {
    if let Some(route) = principal
        .sub_key()
        .and_then(|sk| sk.client_routes.as_ref())
        .and_then(|r| r.get("cursor"))
    {
        return Some(route.clone());
    }
    gw.routes.read().ok().and_then(|r| r.get("cursor").cloned())
}

/// 按当前请求身份（子密钥优先）与通道注册表把清洗后的模型名解析为带通道前缀的目标模型 ID。
pub fn resolve_cursor_custom_model_for(
    gw: &Gateway,
    principal: &AuthPrincipal,
    clean_model: &str,
) -> String {
    let trimmed = clean_model.trim();
    if let Some(cr) = effective_cursor_route(gw, principal) {
        let configured = cr.model.trim();
        if !configured.is_empty()
            && !configured.starts_with("cursor:mesh:")
            && !configured.eq_ignore_ascii_case("cursor")
        {
            let lower = trimmed.to_ascii_lowercase();
            if trimmed.is_empty()
                || matches!(
                    lower.as_str(),
                    "default" | "auto" | "composer-default" | "cursor-default"
                )
            {
                return configured.to_string();
            }

            let bare_req = aetherhub_store::key_providers::bare_model(trimmed);
            let tail_req = bare_req.split_once('/').map(|(_, r)| r).unwrap_or(bare_req);

            for cand in std::iter::once(configured).chain(
                cr.aliases
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty()),
            ) {
                if cand.contains('/') {
                    let bare_cand = aetherhub_store::key_providers::bare_model(cand);
                    let tail_cand = bare_cand
                        .split_once('/')
                        .map(|(_, r)| r)
                        .unwrap_or(bare_cand);
                    if trimmed.eq_ignore_ascii_case(cand)
                        || bare_req.eq_ignore_ascii_case(bare_cand)
                        || tail_req.eq_ignore_ascii_case(tail_cand)
                    {
                        return cand.to_string();
                    }
                }
            }
        }
    }

    let mut resolved = gw.scoped_model_for(principal, Some("cursor"), trimmed);
    let reg = gw.registry();
    if !resolved.contains('/') {
        resolved = qualify_bare(&reg, &resolved);
    }
    resolved
}

/// 按网关全局 `routes["cursor"]` 与通道注册表把清洗后的模型名解析为带通道前缀的目标模型 ID。
pub fn resolve_cursor_custom_model(gw: &Gateway, clean_model: &str) -> String {
    resolve_cursor_custom_model_for(gw, &AuthPrincipal::Anonymous, clean_model)
}

pub(crate) struct CursorTurnSettlement<'a> {
    pub dialect: &'static str,
    pub channel_id: &'a str,
    pub account: &'a str,
    pub requested: &'a str,
    pub model: &'a str,
    pub routed: Option<&'a str>,
    pub ok: bool,
    pub status: u16,
    pub error_kind: Option<&'a str>,
    pub error_msg: Option<&'a str>,
    pub usage: Usage,
    pub usage_measured: bool,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub attempt: u8,
}

/// 统一完成 Cursor 专属路由（`agent_server` / `mock_server` / `native_relay`）的子密钥扣费、请求日志与账本落库。
pub(crate) fn settle_cursor_turn(
    gw: &Gateway,
    principal: &AuthPrincipal,
    s: CursorTurnSettlement<'_>,
) {
    if let Some(log) = &gw.log {
        log.push(LogEntry {
            client: Some("cursor".to_string()),
            dialect: s.dialect.to_string(),
            stream: true,
            requested: s.requested.to_string(),
            target: (s.model != s.requested).then(|| s.model.to_string()),
            channel: Some(s.channel_id.to_string()),
            account: Some(s.account.to_string()),
            routed: s.routed.map(str::to_string),
            ok: s.ok,
            status: s.status,
            kind: s.error_kind.map(str::to_string),
            error: s.error_msg.map(str::to_string),
            input_tokens: s.usage.input_tokens,
            output_tokens: s.usage.output_tokens,
            cache_read_tokens: s.usage.cache_read_tokens,
            ttft_ms: s.ttft_ms,
            duration_ms: s.duration_ms,
            attempt: s.attempt.max(1),
            ..LogEntry::default()
        });
    }

    let (base_cost_micros, billed_micros) = if s.ok {
        let uncached = u64::from(s.usage.uncached_input());
        let priced_model = s.routed.unwrap_or(s.model);
        let base = pricing::chat_cost_micros(
            priced_model,
            uncached,
            u64::from(s.usage.output_tokens),
            u64::from(s.usage.cache_read_tokens),
            u64::from(s.usage.cache_write_tokens),
        );
        crate::server::compute_and_charge_billing(gw, s.channel_id, principal, base)
    } else {
        (0, 0)
    };

    if let Some(ledger) = &gw.ledger {
        let sk_meta = principal.sub_key();
        ledger.record_billed(
            RequestRecord {
                channel: s.channel_id,
                account: s.account,
                model: s.model,
                routed: s.routed,
                dialect: s.dialect,
                ok: s.ok,
                status: s.status,
                kind: s.error_kind,
                usage: s.usage,
                usage_measured: s.usage_measured,
                ttft_ms: s.ttft_ms,
                duration_ms: s.duration_ms,
            },
            BillingMeta {
                sub_key_id: sk_meta.map(|sk| sk.id.as_str()),
                sub_key_label: sk_meta.map(|sk| sk.label.as_str()),
                client: Some("cursor"),
                base_cost_micros,
                billed_micros,
            },
        );
    }
}

/// 构建 Cursor 专属路由树。
pub fn cursor_routes(gw: Arc<Gateway>) -> Router {
    Router::new()
        // Target 1 + 2: 智能双轨路由（官方模型直通，扩展模型转译，辅助 RPC 自动分流）
        .route("/route", any(router::handle_cursor_route))
        .route("/route/{*path}", any(router::handle_cursor_route))
        // Target 2: Connect-RPC 推理与 Composer Agent 转译服务
        .route(
            "/mock/aiserver.v1.InferenceService/Stream",
            post(
                |State(gw): State<Arc<Gateway>>,
                 principal_ext: Option<Extension<AuthPrincipal>>,
                 headers: HeaderMap,
                 body: axum::body::Bytes| async move {
                    let principal = principal_ext
                        .map(|Extension(p)| p)
                        .unwrap_or(AuthPrincipal::Anonymous);
                    mock_server::handle_inference_stream_for(State(gw), principal, headers, body)
                        .await
                },
            ),
        )
        .route(
            "/mock/agent.v1.AgentService/RunSSE",
            post(agent_server::handle_run_sse),
        )
        .route(
            "/mock/agent.v1.AgentService/Run",
            post(router::handle_agent_service_run_stream),
        )
        .route(
            "/mock/aiserver.v1.BidiService/BidiAppend",
            post(
                |State(gw): State<Arc<Gateway>>,
                 principal_ext: Option<Extension<AuthPrincipal>>,
                 headers: HeaderMap,
                 body: axum::body::Bytes| async move {
                    let principal = principal_ext
                        .map(|Extension(p)| p)
                        .unwrap_or(AuthPrincipal::Anonymous);
                    agent_server::handle_bidi_append_for(State(gw), principal, headers, body).await
                },
            ),
        )
        // Target 2 混合分流：非推理辅助 RPC（FastApply, RepositoryService 等）经 native_relay 归一化凭证后透传给官方底座
        .route(
            "/mock/{*path}",
            any(
                |State(gw): State<Arc<Gateway>>,
                 principal_ext: Option<Extension<AuthPrincipal>>,
                 headers: HeaderMap,
                 req: Request| async move {
                    let principal = principal_ext
                        .map(|Extension(p)| p)
                        .unwrap_or(AuthPrincipal::Anonymous);
                    let path = req.uri().path().to_string();
                    let stripped = path
                        .strip_prefix("/cursor/mock")
                        .or_else(|| path.strip_prefix("/mock"))
                        .unwrap_or(&path);
                    let subpath = if stripped.is_empty() || !stripped.starts_with('/') {
                        format!("/{stripped}")
                    } else {
                        stripped.to_string()
                    };
                    if router::is_agent_unary_metadata_subpath(&subpath) {
                        return agent_server::handle_agent_unary_metadata(&subpath, &headers);
                    }
                    let path_and_query = match req.uri().query() {
                        Some(q) => format!("{subpath}?{q}"),
                        None => subpath,
                    };
                    let body = axum::body::to_bytes(req.into_body(), crate::server::MAX_BODY_BYTES)
                        .await
                        .unwrap_or_default();
                    native_relay::handle_native_relay_for(
                        State(gw),
                        principal,
                        headers,
                        body,
                        &path_and_query,
                    )
                    .await
                },
            ),
        )
        // Target 1: 原生 Connect-RPC 透明中继与指纹归一化
        .route(
            "/native/{*path}",
            any(
                |State(gw): State<Arc<Gateway>>,
                 principal_ext: Option<Extension<AuthPrincipal>>,
                 headers: HeaderMap,
                 req: Request| async move {
                    let principal = principal_ext
                        .map(|Extension(p)| p)
                        .unwrap_or(AuthPrincipal::Anonymous);
                    let path = req.uri().path().to_string();
                    let stripped = path
                        .strip_prefix("/cursor/native")
                        .or_else(|| path.strip_prefix("/native"))
                        .unwrap_or(&path);
                    let subpath = if stripped.is_empty() || !stripped.starts_with('/') {
                        format!("/{stripped}")
                    } else {
                        stripped.to_string()
                    };
                    let path_and_query = match req.uri().query() {
                        Some(q) => format!("{subpath}?{q}"),
                        None => subpath,
                    };
                    let body = axum::body::to_bytes(req.into_body(), crate::server::MAX_BODY_BYTES)
                        .await
                        .unwrap_or_default();
                    native_relay::handle_native_relay_for(
                        State(gw),
                        principal,
                        headers,
                        body,
                        &path_and_query,
                    )
                    .await
                },
            ),
        )
        .layer(middleware::from_fn(cors::cursor_cors_middleware))
        .with_state(gw)
}

/// 供 `--test-backend-url=http://localhost:<port>` 使用的根路径回退服务：
/// 只有明确属于 Cursor 原生协议的路径（`/aiserver.v1.*`、`/agent.v1.*`、`/auth/*` 或带
/// `connect-protocol-version` / `x-cursor-*` 头的请求）才进入 Cursor 双轨路由，
/// 其余未知路径保持 404（由外层 `rewrite_payload_too_large` 翻成标准方言错误 JSON）。
pub fn cursor_direct_fallback(gw: Arc<Gateway>) -> Router {
    Router::new()
        .fallback(any(
            |State(gw): State<Arc<Gateway>>, headers: HeaderMap, req: Request| async move {
                let p = req.uri().path();
                let looks_cursor = p.starts_with("/aiserver.v1.")
                    || p.starts_with("/agent.v1.")
                    || p.starts_with("/auth/")
                    || p.starts_with("/oauth/")
                    || headers.contains_key("connect-protocol-version")
                    || headers.keys().any(|k| k.as_str().starts_with("x-cursor-"));
                if !looks_cursor {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                router::handle_cursor_route(State(gw), headers, req).await
            },
        ))
        .layer(middleware::from_fn(cors::cursor_cors_middleware))
        .with_state(gw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cursor_model_spec_with_variant_brackets_and_nexus_tags() {
        let s1 =
            parse_cursor_model_spec("gpt-5.6-luna (Nexus)[context=200k,effort=max,fast=false]");
        assert_eq!(s1.model_id, "gpt-5.6-luna");
        assert!(s1.has_nexus_tag);
        assert_eq!(s1.context.as_deref(), Some("200k"));
        assert_eq!(s1.effort.as_deref(), Some("max"));
        assert_eq!(s1.fast, Some(false));
        assert_eq!(
            normalize_reasoning_effort(s1.effort.as_deref().unwrap()),
            "xhigh"
        );

        let s2 =
            parse_cursor_model_spec("claude-sonnet-4-6[context=1m,effort=high,fast=true] (Nexus)");
        assert_eq!(s2.model_id, "claude-sonnet-4-6");
        assert!(s2.has_nexus_tag);
        assert_eq!(s2.context.as_deref(), Some("1m"));
        assert_eq!(s2.effort.as_deref(), Some("high"));
        assert_eq!(s2.fast, Some(true));
        assert_eq!(
            normalize_reasoning_effort(s2.effort.as_deref().unwrap()),
            "high"
        );

        let s3 =
            parse_cursor_model_spec("claude-3.7-sonnet[context=200k,effort=medium,fast=false]");
        assert_eq!(s3.model_id, "claude-3.7-sonnet");
        assert!(!s3.has_nexus_tag);
        assert_eq!(s3.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn qualifies_bare_models_across_gpt6_gemini_grok_and_glm() {
        struct DummyUpstream;
        impl crate::upstream::Upstream for DummyUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a crate::lane::Credential,
                _request: &'a crate::normalized::ChatRequest,
                _on_delta: crate::upstream::DeltaSink<'a>,
            ) -> crate::lane::BoxFuture<
                'a,
                Result<crate::normalized::Completion, crate::error::UpstreamError>,
            > {
                Box::pin(async { unimplemented!() })
            }
        }
        let lane = Arc::new(crate::lane::StaticLane::new(crate::lane::Credential {
            label: "test".into(),
            access_token: "".into(),
            identity: crate::identity::DeviceIdentity::derived("tok"),
        }));
        let gw = Gateway::single(lane, Arc::new(DummyUpstream));
        let reg = gw.registry();

        assert!(qualify_bare(&reg, "gpt-6-preview").ends_with("/gpt-6-preview"));
        assert!(qualify_bare(&reg, "gemini-2.5-pro").ends_with("/gemini-2.5-pro"));
        assert!(qualify_bare(&reg, "grok-3-beta").ends_with("/grok-3-beta"));
        assert!(qualify_bare(&reg, "glm-4.6").ends_with("/glm-4.6"));
        assert_eq!(
            qualify_bare(&reg, "antigravity/gemini-2.5-pro"),
            "antigravity/gemini-2.5-pro"
        );
    }
}
