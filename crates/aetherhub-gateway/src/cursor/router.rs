//! Cursor 智能双轨路由分流器（Hybrid Smart Router）。
//!
//! 监听端点：
//! - `ALL /cursor/route/{*path}`
//!
//! 核心路由原则：
//! 1. 【辅助 RPC 100% 直通】：非推理类 RPC（如 FastApply, RepositoryService, Ping 等）永远
//!    直通官方底座（通过 `native_relay`），不被任何转译逻辑干扰；
//! 2. 【官方模型原生直通】：当用户在 Cursor 中选用官方模型（如 claude-3.7-sonnet, gpt-4o,
//!    cursor-small 等）时，100% 走 `native_relay`，直通官方或本地号池；
//! 3. 【扩展模型跨协议转译】：只有当用户在 Cursor 模型菜单中显式选用通过 Nexus 接入的扩展模型
//!    （如 deepseek-r1, claude-sonnet-4-6 等）时，才由 `mock_server` 拦截并转译为目标通道协议。

use super::agent_server;
use super::mock_server;
use super::model_catalog;
use super::native_relay;
use super::proto::agent::v1 as agent;
use crate::connect::EnvelopeDecoder;
use crate::proto::InferenceStreamRequest;
use crate::server::Gateway;
use crate::sub_keys::AuthPrincipal;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use prost::Message as _;
use std::sync::Arc;
use tracing::{info, warn};

/// 判断是否为 Cursor 官方原生内置模型名。
pub fn is_official_model_name(name: &str) -> bool {
    let m = name.trim().to_ascii_lowercase();
    if m.is_empty() {
        return true;
    }
    const OFFICIAL_MODELS: &[&str] = &[
        "default",
        "auto",
        "cursor-small",
        "cursor-fast",
        "cursor-default",
        "composer-default",
        "claude-3-5-sonnet",
        "claude-3-5-sonnet-20241022",
        "claude-3.5-sonnet",
        "claude-3.5-sonnet-thinking",
        "claude-3-7-sonnet",
        "claude-3.7-sonnet",
        "claude-3-7-sonnet-thinking",
        "claude-3.7-sonnet-thinking",
        "claude-3-opus",
        "claude-3.5-haiku",
        "gpt-4o",
        "gpt-4o-mini",
        "gpt-4",
        "gpt-4.5",
        "gpt-4.5-preview",
        "o1",
        "o1-mini",
        "o1-preview",
        "o3-mini",
        "gemini-2.0-flash",
        "gemini-2.5-pro",
    ];

    OFFICIAL_MODELS.contains(&m.as_str())
}

/// 检查网关 `routes["cursor"]`（或子密钥专属路由）是否处于原生直通或远端 Mesh Cursor 出借模式（而非异构自定义模型转译模式）。
pub fn is_cursor_route_direct_or_mesh(gw: &Gateway) -> bool {
    is_cursor_route_direct_or_mesh_for(gw, &AuthPrincipal::Anonymous)
}

pub fn is_cursor_route_direct_or_mesh_for(gw: &Gateway, principal: &AuthPrincipal) -> bool {
    if super::native_relay::resolve_mesh_cursor_peer_for(gw, principal).is_some() {
        return true;
    }
    super::effective_cursor_route(gw, principal)
        .map(|cr| {
            let m = cr.model.trim();
            m.is_empty() || m.starts_with("cursor:mesh:") || m.eq_ignore_ascii_case("cursor")
        })
        .unwrap_or(true)
}

/// 判断给定的模型标识是否属于 Nexus 注入 / 自定义模型。
pub fn is_custom_model_id(gw: &Gateway, raw: &str) -> bool {
    is_custom_model_id_for(gw, &AuthPrincipal::Anonymous, raw)
}

pub fn is_custom_model_id_for(gw: &Gateway, principal: &AuthPrincipal, raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. 先剥离 `[context=...,effort=...,fast=...]` 变体参数，再识别并剥离 `(Nexus)` / `[Nexus]` 标识
    let spec = super::parse_cursor_model_spec(trimmed);
    if spec.has_nexus_tag {
        return true;
    }

    let clean = spec.model_id.as_str();
    if clean.is_empty() {
        return false;
    }

    // 2. 带有异构通道前缀，如 chatgpt/..., claude-work/..., kiro/..., antigravity/..., mesh/... 且网关认这个前缀
    let reg = gw.registry();
    if let Some((channel, _)) = clean.split_once('/') {
        if reg.claims_prefix(channel) || channel.starts_with("node_") {
            return true;
        }
    }

    // 3. 检查 Cursor 客户端接入模式：
    // 当配置为 Direct Gateway 模式（如 cursor:mesh:<node_id> 或本地 Cursor 号池）时：
    // 未加 (Nexus) 标识且无通道前缀的，明确 100% 判定为 Cursor 官方原生模型，
    // 始终透明走 Direct 号池或 Mesh 出借节点，绝不被本地其它异构通道截胡！
    if is_cursor_route_direct_or_mesh_for(gw, principal) {
        return false;
    }

    // 4. 显式配置了将 Cursor 异构转译至某个具体模型（优先子密钥路由，回退全局路由）
    if let Some(cursor_route) = super::effective_cursor_route(gw, principal) {
        let bare_requested = aetherhub_store::key_providers::bare_model(clean);
        let model_requested = bare_requested
            .split_once('/')
            .map(|(_, r)| r)
            .unwrap_or(bare_requested);

        let configured = cursor_route.model.trim();
        if !configured.is_empty() && !configured.starts_with("cursor:mesh:") {
            let bare_configured = aetherhub_store::key_providers::bare_model(configured);
            let model_configured = bare_configured
                .split_once('/')
                .map(|(_, r)| r)
                .unwrap_or(bare_configured);
            if clean.eq_ignore_ascii_case(configured)
                || bare_requested.eq_ignore_ascii_case(bare_configured)
                || model_requested.eq_ignore_ascii_case(model_configured)
            {
                return true;
            }
            // 若 routes["cursor"].model 指定了目标异构通道（如 antigravity/...），且该通道认领 clean，归属该通道
            if let Some((target_ch, _)) = configured.split_once('/') {
                if target_ch != crate::channel::CURSOR {
                    if let Some(ch) = reg.get(target_ch) {
                        if ch.gate.ready()
                            && (ch.gate.claims_bare(clean)
                                || ch.gate.owns(crate::channel::Capability::Chat, clean))
                        {
                            return true;
                        }
                    }
                }
            }
        }

        for alias in &cursor_route.aliases {
            let alias_clean = alias.trim();
            if alias_clean.is_empty() {
                continue;
            }
            let bare_alias = aetherhub_store::key_providers::bare_model(alias_clean);
            let model_alias = bare_alias
                .split_once('/')
                .map(|(_, r)| r)
                .unwrap_or(bare_alias);
            if clean.eq_ignore_ascii_case(alias_clean)
                || bare_requested.eq_ignore_ascii_case(bare_alias)
                || model_requested.eq_ignore_ascii_case(model_alias)
            {
                return true;
            }
        }
    }

    // 5. 自定义转译模式激活时，先检查就绪异构通道认领（避免 antigravity/gemini-2.5-pro 等与官方同名模型被截胡回官方）
    for ch in reg.extras() {
        if ch.id != crate::channel::CURSOR
            && ch.gate.ready()
            && (ch.gate.claims_bare(clean) || ch.gate.owns(crate::channel::Capability::Chat, clean))
        {
            return true;
        }
    }

    // 6. 官方白名单模型：在未被自选路由及就绪异构通道认领时，直通官方底座
    if is_official_model_name(clean) {
        return false;
    }

    false
}

/// 判断该推理请求是否应当被拦截并转译为异构通道模型。
pub fn is_custom_model_request(gw: &Gateway, req: &InferenceStreamRequest) -> bool {
    is_custom_model_request_for(gw, &AuthPrincipal::Anonymous, req)
}

pub fn is_custom_model_request_for(
    gw: &Gateway,
    principal: &AuthPrincipal,
    req: &InferenceStreamRequest,
) -> bool {
    let raw = req
        .requested_model
        .as_ref()
        .map(|m| m.model_id.as_str())
        .or(req.model_id.as_deref())
        .unwrap_or("");
    is_custom_model_id_for(gw, principal, raw)
}

fn extract_raw_model_from_run_req(req: &agent::AgentRunRequest) -> &str {
    req.requested_model
        .as_ref()
        .map(|m| m.model_id.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            req.model_details
                .as_ref()
                .map(|m| m.model_id.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            req.dev_raw_model_slug
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
}

/// 判断 AgentRunRequest（含无 `requested_model` 的后续 `ConversationAction`）是否属于自定义模型会话。
pub fn is_custom_agent_run_request(gw: &Gateway, req: &agent::AgentRunRequest) -> bool {
    is_custom_agent_run_request_for(gw, &AuthPrincipal::Anonymous, req)
}

pub fn is_custom_agent_run_request_for(
    gw: &Gateway,
    principal: &AuthPrincipal,
    req: &agent::AgentRunRequest,
) -> bool {
    let raw = extract_raw_model_from_run_req(req);
    if !raw.is_empty() {
        return is_custom_model_id_for(gw, principal, raw);
    }

    // ConversationAction（如续写、总结、取消、执行计划）往往不带 requested_model：
    // 优先按 conversation_id / session_id 查会话注册表与内存历史池，再检查网关是否配置了自定义模型路由
    for cid_opt in [
        req.conversation_id.as_deref(),
        req.agent_session_id.as_deref(),
        req.conversation_group_id.as_deref(),
    ] {
        if let Some(cid) = cid_opt.map(str::trim).filter(|s| !s.is_empty()) {
            if agent_server::GLOBAL_SESSIONS
                .lookup_custom_model(cid)
                .is_some()
            {
                return true;
            }
            if agent_server::COMPOSER_CONVERSATION_HISTORY
                .read()
                .ok()
                .is_some_and(|h| h.contains_key(cid))
            {
                return true;
            }
        }
    }

    req.action.is_some() && !is_cursor_route_direct_or_mesh_for(gw, principal)
}

/// 结合请求头与会话注册表解析 `AgentRunRequest` 是否走自定义模型引擎，并自动补全缺失的 `conversation_id` 与模型名。
pub fn resolve_custom_agent_run_routing(
    gw: &Gateway,
    req: &mut agent::AgentRunRequest,
    headers: &HeaderMap,
    request_id_hint: Option<&str>,
) -> bool {
    resolve_custom_agent_run_routing_for(
        gw,
        &AuthPrincipal::Anonymous,
        req,
        headers,
        request_id_hint,
    )
}

pub fn resolve_custom_agent_run_routing_for(
    gw: &Gateway,
    principal: &AuthPrincipal,
    req: &mut agent::AgentRunRequest,
    headers: &HeaderMap,
    request_id_hint: Option<&str>,
) -> bool {
    let header_req_id = request_id_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get("x-request-id")
                .or_else(|| headers.get("x-cursor-request-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    let header_conv_id = headers
        .get("x-cursor-conversation-id")
        .or_else(|| headers.get("x-conversation-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if req
        .conversation_id
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        if let Some(ref hcid) = header_conv_id {
            req.conversation_id = Some(hcid.clone());
        } else if let Some(rid) = header_req_id {
            if let Some(mapped_cid) = agent_server::GLOBAL_SESSIONS.lookup_conversation_id(rid) {
                req.conversation_id = Some(mapped_cid);
            }
        }
    }

    let conv_id = req
        .conversation_id
        .clone()
        .or_else(|| req.agent_session_id.clone())
        .or_else(|| req.conversation_group_id.clone());

    let raw = extract_raw_model_from_run_req(req).to_string();
    if !raw.is_empty() {
        let is_custom = is_custom_model_id_for(gw, principal, &raw);
        if is_custom {
            agent_server::GLOBAL_SESSIONS.record_custom_conversation(
                conv_id.as_deref(),
                header_req_id,
                &raw,
            );
        }
        return is_custom;
    }

    // 未携带模型字段（如 ConversationAction）：按 conversation_id / request_id 查找已记录的自定义会话模型
    let saved_model = conv_id
        .as_deref()
        .and_then(|cid| agent_server::GLOBAL_SESSIONS.lookup_custom_model(cid))
        .or_else(|| {
            header_req_id.and_then(|rid| agent_server::GLOBAL_SESSIONS.lookup_custom_model(rid))
        });

    if let Some(model_name) = saved_model {
        if !model_name.is_empty() {
            req.dev_raw_model_slug = Some(model_name.clone());
        }
        agent_server::GLOBAL_SESSIONS.record_custom_conversation(
            conv_id.as_deref(),
            header_req_id,
            &model_name,
        );
        return true;
    }

    if let Some(ref cid) = conv_id {
        if agent_server::COMPOSER_CONVERSATION_HISTORY
            .read()
            .ok()
            .is_some_and(|h| h.contains_key(cid))
        {
            return true;
        }
    }

    if !is_cursor_route_direct_or_mesh_for(gw, principal) {
        if let Some(cr) = super::effective_cursor_route(gw, principal) {
            let m = cr.model.trim();
            if !m.is_empty() {
                req.dev_raw_model_slug = Some(m.to_string());
                agent_server::GLOBAL_SESSIONS.record_custom_conversation(
                    conv_id.as_deref(),
                    header_req_id,
                    m,
                );
            }
        }
        return true;
    }

    false
}

/// 判断子路径是否属于需要网关本地即时响应的 Agent 一元辅助元数据 RPC。
pub fn is_agent_unary_metadata_subpath(subpath: &str) -> bool {
    let lower_sub = subpath.to_ascii_lowercase();
    lower_sub.contains("agent.v1.agentservice/updateconversationmetadata")
        || lower_sub.contains("agent.v1.agentservice/nameagent")
        || lower_sub.contains("agent.v1.agentservice/createtranscriptoverview")
        || lower_sub.contains("agent.v1.agentservice/getallowedmodelintents")
        || lower_sub.contains("agent.v1.agentservice/getdefaultmodelforcli")
        || lower_sub.contains("agent.v1.agentservice/getpromptcontextusage")
        || lower_sub.contains("getdefaultmodelnudgedata")
        || lower_sub.contains("checkprivacymode")
        || lower_sub.contains("getprivacymode")
        || lower_sub.contains("getteams")
        || lower_sub.contains("realtimevoice")
}

/// 处理来自 Cursor IDE 的双轨智能请求分流。
pub async fn handle_cursor_route(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    req: Request,
) -> Response {
    let principal = req
        .extensions()
        .get::<AuthPrincipal>()
        .cloned()
        .unwrap_or(AuthPrincipal::Anonymous);
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let stripped = path
        .strip_prefix("/cursor/route")
        .or_else(|| path.strip_prefix("/route"))
        .unwrap_or(&path);
    let subpath = if stripped.is_empty() || !stripped.starts_with('/') {
        format!("/{stripped}")
    } else {
        stripped.to_string()
    };
    let path_and_query = match req.uri().query() {
        Some(q) => format!("{subpath}?{q}"),
        None => subpath.clone(),
    };

    info!(
        method = %method,
        subpath = %subpath,
        "Cursor 网关分流收到请求"
    );

    // 1. 一元辅助元数据（立即响应，无需拉取或阻塞 body，规避官方 502 / 未授权重试导致 Composer 规划卡死）
    if is_agent_unary_metadata_subpath(&subpath) {
        return agent_server::handle_agent_unary_metadata(&subpath, &headers);
    }

    // 2. RunSSE 是服务端流：请求体只有一个 BidiRequestId，读完整体后建立本地下行管道，
    //    模型归属由随后的 BidiAppend 判定。必须排在 Run 之前，否则会被 "Run" 前缀吞掉。
    if subpath.contains("agent.v1.AgentService/RunSSE") {
        let body = match axum::body::to_bytes(req.into_body(), crate::server::MAX_BODY_BYTES).await
        {
            Ok(b) => b,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        };
        return agent_server::handle_run_sse(State(gw), headers, body).await;
    }

    // 3. Connect-RPC 双向流式 Agent 运行流 (AgentService/Run)
    // 注意：双向流式客户端在接收到服务端首个响应前不会发送 EOF，绝不能在入口通过 to_bytes 阻塞等待整个 body！
    if subpath.contains("agent.v1.AgentService/Run") {
        return handle_agent_service_run_stream(State(gw), headers, req).await;
    }

    // 其他非双向长流端点，安全读取完整 body
    let body = match axum::body::to_bytes(req.into_body(), crate::server::MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    // 4. 动态模型目录与能力查询（Module 2）
    if subpath.contains("AvailableModels") {
        return model_catalog::handle_available_models_for(
            State(gw),
            principal,
            headers,
            body,
            &path_and_query,
        )
        .await;
    }
    if subpath.contains("GetUsableModels") {
        return model_catalog::handle_usable_models_for(
            State(gw),
            principal,
            headers,
            body,
            &path_and_query,
        )
        .await;
    }

    // 5. 原生 Agent 会话引擎（BidiAppend 上行）
    if subpath.contains("aiserver.v1.BidiService/BidiAppend") {
        return agent_server::handle_bidi_append_for(State(gw), principal, headers, body).await;
    }

    let is_inference_rpc = subpath.contains("aiserver.v1.InferenceService/Stream");

    if !is_inference_rpc {
        // 辅助 RPC（FastApply, RepositoryService, CmdK 等）直接经 native_relay 换取号池凭证或走 Mesh 透传官方底座
        return native_relay::handle_native_relay_for(
            State(gw),
            principal,
            headers,
            body,
            &path_and_query,
        )
        .await;
    }

    // 6. 检查 InferenceStreamRequest 推理请求中的模型信息
    let mut decoder = EnvelopeDecoder::default();
    decoder.push(&body);

    let is_custom = match decoder.next_envelope() {
        Ok(Some(env)) => match InferenceStreamRequest::decode(&env.data[..]) {
            Ok(stream_req) => is_custom_model_request_for(&gw, &principal, &stream_req),
            Err(_) => false,
        },
        _ => false,
    };

    if is_custom {
        mock_server::handle_inference_stream_for(State(gw), principal, headers, body).await
    } else {
        native_relay::handle_native_relay_for(State(gw), principal, headers, body, &path_and_query)
            .await
    }
}

/// 处理 Connect-RPC 双向流式 `agent.v1.AgentService/Run` 请求（同时支持 `/route/...`、`/mock/...` 及根路径回退）。
/// 客户端建立双向流后，会先推入首个包含 AgentClientMessage (RunRequest / ConversationAction) 的 Envelope。
/// 服务端异步读取首包以判断模型归属：
/// - 自定义模型 (Nexus 注入 / `/mock` 显式路由 / 已记录自定义会话)：由 `agent_server` 实时接管；
/// - 官方底座模型：拼装已读数据并透明反向代理流至 Cursor 官方。
pub async fn handle_agent_service_run_stream(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    req: Request,
) -> Response {
    use futures_util::TryStreamExt;
    use tokio_stream::StreamExt;

    let principal = req
        .extensions()
        .get::<AuthPrincipal>()
        .cloned()
        .unwrap_or(AuthPrincipal::Anonymous);
    let raw_path = req.uri().path().to_string();
    let force_mock = raw_path.starts_with("/cursor/mock/") || raw_path.starts_with("/mock/");
    let stripped = raw_path
        .strip_prefix("/cursor/route")
        .or_else(|| raw_path.strip_prefix("/route"))
        .or_else(|| raw_path.strip_prefix("/cursor/mock"))
        .or_else(|| raw_path.strip_prefix("/mock"))
        .unwrap_or(&raw_path);
    let subpath = if stripped.is_empty() || !stripped.starts_with('/') {
        format!("/{stripped}")
    } else {
        stripped.to_string()
    };
    let path_and_query = match req.uri().query() {
        Some(q) => format!("{subpath}?{q}"),
        None => subpath,
    };

    let mut stream = req.into_body().into_data_stream();
    let mut buffered = Vec::new();
    let mut decoder = EnvelopeDecoder::default();
    let mut run_request = None;
    let mut bidi_request = None;

    // 快速读取首个完整 Envelope（超时 3 秒兜底）
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(chunk_res) = stream.next().await {
            if let Ok(chunk) = chunk_res {
                decoder.push(&chunk);
                buffered.extend_from_slice(&chunk);

                while let Ok(Some(env)) = decoder.next_envelope() {
                    if env.flags & agent_server::CONNECT_END_STREAM_FLAG == 0 {
                        // 1. 尝试从 AgentClientMessage 解码
                        if let Ok(client_msg) = agent::AgentClientMessage::decode(&env.data[..]) {
                            match client_msg.message {
                                Some(agent::agent_client_message::Message::RunRequest(r)) => {
                                    info!("AgentService/Run: 从 AgentClientMessage 成功解析 RunRequest");
                                    run_request = Some(r);
                                    return;
                                }
                                Some(agent::agent_client_message::Message::ConversationAction(act)) => {
                                    info!("AgentService/Run: 从 AgentClientMessage 成功解析 ConversationAction");
                                    run_request = Some(agent::AgentRunRequest {
                                        action: Some(act),
                                        ..Default::default()
                                    });
                                    return;
                                }
                                _ => {}
                            }
                        }

                        // 2. 尝试解压后从 AgentClientMessage 解码
                        let decompressed = agent_server::decompress_if_needed(&env.data);
                        if let Ok(client_msg) = agent::AgentClientMessage::decode(decompressed.as_slice()) {
                            match client_msg.message {
                                Some(agent::agent_client_message::Message::RunRequest(r)) => {
                                    info!("AgentService/Run: 从解压后 AgentClientMessage 成功解析 RunRequest");
                                    run_request = Some(r);
                                    return;
                                }
                                Some(agent::agent_client_message::Message::ConversationAction(act)) => {
                                    info!("AgentService/Run: 从解压后 AgentClientMessage 成功解析 ConversationAction");
                                    run_request = Some(agent::AgentRunRequest {
                                        action: Some(act),
                                        ..Default::default()
                                    });
                                    return;
                                }
                                _ => {}
                            }
                        }

                        // 3. 尝试直接从 Envelope 解码 AgentRunRequest
                        if let Ok(r) = agent::AgentRunRequest::decode(&env.data[..]) {
                            if r.requested_model.is_some() || r.dev_raw_model_slug.is_some() || r.conversation_id.is_some() {
                                info!("AgentService/Run: 直接从 Envelope 成功解析 AgentRunRequest");
                                run_request = Some(r);
                                return;
                            }
                        }
                        if let Ok(r) = agent::AgentRunRequest::decode(decompressed.as_slice()) {
                            if r.requested_model.is_some() || r.dev_raw_model_slug.is_some() || r.conversation_id.is_some() {
                                info!("AgentService/Run: 从解压后 Envelope 成功解析 AgentRunRequest");
                                run_request = Some(r);
                                return;
                            }
                        }

                        // 4. 尝试解码 BidiRequestId
                        if let Ok(bidi) = agent::BidiRequestId::decode(&env.data[..]) {
                            if !bidi.request_id.trim().is_empty() {
                                info!("AgentService/Run: 成功解析 BidiRequestId");
                                bidi_request = Some(bidi);
                                return;
                            }
                        }
                        if let Ok(bidi) = agent::BidiRequestId::decode(decompressed.as_slice()) {
                            if !bidi.request_id.trim().is_empty() {
                                info!("AgentService/Run: 从解压后成功解析 BidiRequestId");
                                bidi_request = Some(bidi);
                                return;
                            }
                        }
                    }
                }
            } else {
                break;
            }
        }
    }).await;

    // 如果客户端发送的是 BidiRequestId (RunSSE 协议变体)
    if let Some(bidi_req) = bidi_request {
        if !bidi_req.request_id.trim().is_empty() {
            return agent_server::handle_run_sse(State(gw), headers, Bytes::from(buffered)).await;
        }
    }

    if let Some(mut run_req) = run_request {
        let is_custom = force_mock
            || resolve_custom_agent_run_routing_for(&gw, &principal, &mut run_req, &headers, None);
        info!(
            requested_model = ?run_req.requested_model.as_ref().map(|m| &m.model_id),
            dev_slug = ?run_req.dev_raw_model_slug,
            conversation_id = ?run_req.conversation_id,
            force_mock = force_mock,
            is_custom = is_custom,
            "AgentRunRequest 模型路由判定"
        );
        if is_custom {
            let pending = decoder.unconsumed();
            let chunk_vec = if pending.is_empty() {
                vec![]
            } else {
                vec![Ok(Bytes::from(pending))]
            };
            let inbound = tokio_stream::StreamExt::chain(tokio_stream::iter(chunk_vec), stream);
            return agent_server::handle_agent_run_direct_for(
                State(gw),
                principal,
                headers,
                run_req,
                inbound,
            )
            .await;
        }
    } else {
        warn!("AgentService/Run: 未能在首帧中解析出 AgentRunRequest 或 BidiRequestId，将透传至官方底座");
    }

    // 官方底座模型或未识别流：无缝拼装已读数据与后续流，直通 Cursor 官方
    let initial = tokio_stream::once(Ok(Bytes::from(buffered)));
    let rest = stream.map_err(std::io::Error::other);
    let full_stream = initial.chain(rest);

    native_relay::handle_native_relay_stream_for(
        State(gw),
        principal,
        headers,
        full_stream,
        &path_and_query,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::InferenceRequestedModel;

    #[test]
    fn test_is_official_model_name() {
        assert!(is_official_model_name("claude-3.7-sonnet"));
        assert!(is_official_model_name("claude-3-7-sonnet"));
        assert!(is_official_model_name("claude-3.5-sonnet"));
        assert!(is_official_model_name("gpt-4o"));
        assert!(is_official_model_name("cursor-small"));
        assert!(is_official_model_name("auto"));
        assert!(is_official_model_name("default"));

        assert!(!is_official_model_name("deepseek-r1"));
        assert!(!is_official_model_name("claude-sonnet-4-6"));
        assert!(!is_official_model_name("gpt-5.6-luna"));
    }

    #[test]
    fn test_is_custom_model_request_checks_builtin() {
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
        let gw = Arc::new(Gateway::single(lane, Arc::new(DummyUpstream)));

        let official_req = InferenceStreamRequest {
            requested_model: Some(InferenceRequestedModel {
                model_id: "claude-3.7-sonnet".to_string(),
                built_in_model: true,
                max_mode: false,
                parameters: vec![],
                is_variant_string_representation: false,
            }),
            ..Default::default()
        };
        assert!(!is_custom_model_request(&gw, &official_req));

        let custom_req = InferenceStreamRequest {
            requested_model: Some(InferenceRequestedModel {
                model_id: "deepseek-r1".to_string(),
                built_in_model: false,
                max_mode: false,
                parameters: vec![],
                is_variant_string_representation: false,
            }),
            ..Default::default()
        };
        // Without cursor route configured, should return false (native fallback)
        assert!(!is_custom_model_request(&gw, &custom_req));

        // When cursor route is set
        gw.routes.write().unwrap().insert(
            "cursor".to_string(),
            crate::routes::ClientRoute {
                model: "deepseek/deepseek-r1".to_string(),
                opus: None,
                haiku: None,
                fable: None,
                context1m: false,
                aliases: vec![],
            },
        );
        assert!(is_custom_model_request(&gw, &custom_req));

        // Even if built_in_model was set to true on custom model name, it should still route to custom
        let custom_req_with_builtin_flag = InferenceStreamRequest {
            requested_model: Some(InferenceRequestedModel {
                model_id: "deepseek-r1".to_string(),
                built_in_model: true,
                max_mode: false,
                parameters: vec![],
                is_variant_string_representation: false,
            }),
            ..Default::default()
        };
        assert!(is_custom_model_request(&gw, &custom_req_with_builtin_flag));

        // Explicit (Nexus) suffix — including with trailing variant `[context=...,effort=...,fast=...]` — always routes to custom
        for variant_id in [
            "gpt-5.6-luna (Nexus)",
            "gpt-5.6-luna (Nexus)[context=200k,effort=high,fast=false]",
            "claude-sonnet-4-6[context=1m,effort=max,fast=true] (Nexus)",
        ] {
            let nexus_tagged_req = InferenceStreamRequest {
                requested_model: Some(InferenceRequestedModel {
                    model_id: variant_id.to_string(),
                    built_in_model: true,
                    max_mode: false,
                    parameters: vec![],
                    is_variant_string_representation: true,
                }),
                ..Default::default()
            };
            assert!(
                is_custom_model_request(&gw, &nexus_tagged_req),
                "expected {variant_id} to be recognized as custom Nexus model"
            );
        }

        // Official collision regression: when routes["cursor"] = "antigravity/gemini-2.5-pro",
        // bare "gemini-2.5-pro" and variant "gemini-2.5-pro[context=200k,effort=high,fast=false]" stay custom!
        gw.routes.write().unwrap().insert(
            "cursor".to_string(),
            crate::routes::ClientRoute {
                model: "antigravity/gemini-2.5-pro".to_string(),
                opus: None,
                haiku: None,
                fable: None,
                context1m: false,
                aliases: vec![],
            },
        );
        assert!(is_custom_model_id(&gw, "gemini-2.5-pro"));
        assert!(is_custom_model_id(
            &gw,
            "gemini-2.5-pro[context=200k,effort=high,fast=false]"
        ));
        assert_eq!(
            crate::cursor::resolve_cursor_custom_model(&gw, "gemini-2.5-pro"),
            "antigravity/gemini-2.5-pro"
        );

        // ConversationAction follow-up (no requested_model) stays sticky to custom conversation in GLOBAL_SESSIONS
        let mut init_run = agent::AgentRunRequest {
            conversation_id: Some("conv-sticky-router-test".into()),
            requested_model: Some(agent::RequestedModel {
                model_id: "chatgpt/gpt-5.6-luna (Nexus)[context=200k,effort=max,fast=false]".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let empty_headers = HeaderMap::new();
        assert!(resolve_custom_agent_run_routing(
            &gw,
            &mut init_run,
            &empty_headers,
            Some("req-router-1")
        ));

        // Even if routes["cursor"] is cleared back to direct mode, an active custom conversation stays in agent_server
        gw.routes.write().unwrap().clear();
        let mut followup_action = agent::AgentRunRequest {
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::SummarizeAction(
                    agent::SummarizeAction::default(),
                )),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut h = HeaderMap::new();
        h.insert(
            "x-cursor-conversation-id",
            axum::http::HeaderValue::from_static("conv-sticky-router-test"),
        );
        assert!(resolve_custom_agent_run_routing(
            &gw,
            &mut followup_action,
            &h,
            None
        ));
        assert_eq!(
            followup_action.conversation_id.as_deref(),
            Some("conv-sticky-router-test")
        );
        assert!(followup_action
            .dev_raw_model_slug
            .as_deref()
            .unwrap_or("")
            .contains("gpt-5.6-luna"));
    }

    #[test]
    fn test_agent_client_message_run_request_decoding() {
        let run_req = agent::AgentRunRequest {
            requested_model: Some(agent::RequestedModel {
                model_id: "chatgpt/gpt-5.6-luna (Nexus)".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let client_msg = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(run_req)),
        };
        let bytes = client_msg.encode_to_vec();

        let decoded = agent::AgentClientMessage::decode(&bytes[..]).expect("decode client msg");
        if let Some(agent::agent_client_message::Message::RunRequest(req)) = decoded.message {
            assert_eq!(
                req.requested_model.unwrap().model_id,
                "chatgpt/gpt-5.6-luna (Nexus)"
            );
        } else {
            panic!("expected RunRequest");
        }
    }
}
