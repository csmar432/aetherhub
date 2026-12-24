//! Nexus Mesh (去中心化共享网络) 通道后端与门禁。

pub mod codex_bidi;

use crate::channel::{Capability, Channel, ChannelGate, MESH};
use crate::error::UpstreamError;
use crate::lane::{BoxFuture, Credential, Lane};
use crate::normalized::{ChatRequest, Completion, Delta};
use crate::upstream::{CompactResponse, DeltaSink, Upstream};
use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::MeshService;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

pub const ROUTE_PREFIXES: &[&str] = &["mesh/", "p2p/"];

pub const DEFAULT_MESH_MODELS: &[&str] = &["auto/smart"];

pub struct MeshGate {
    service: Arc<MeshService>,
}

impl MeshGate {
    pub fn new(service: Arc<MeshService>) -> Self {
        Self { service }
    }
}

impl ChannelGate for MeshGate {
    fn ready(&self) -> bool {
        true
    }

    fn owns(&self, cap: Capability, base_model: &str) -> bool {
        if cap != Capability::Chat {
            return false;
        }
        let m = base_model.trim().to_ascii_lowercase();
        let stripped = m.strip_prefix("mesh/").unwrap_or(&m);
        if stripped == "auto/smart" {
            return true;
        }
        for peer in self.service.blocking_peers() {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let prefix = format!("{name_clean}/");
            let prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            if stripped.starts_with(&prefix) || stripped.starts_with(&prefix_slug) {
                return true;
            }
            let id_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            if stripped.starts_with(&id_prefix) {
                return true;
            }
            for rm in &peer.remote_models {
                let rm_clean = rm.trim().to_ascii_lowercase();
                if stripped == rm_clean || stripped.ends_with(&format!("/{rm_clean}")) {
                    return true;
                }
            }
        }
        false
    }

    fn claims_bare(&self, base_model: &str) -> bool {
        let m = base_model.trim().to_ascii_lowercase();
        let stripped = m.strip_prefix("mesh/").unwrap_or(&m);
        for peer in self.service.blocking_peers() {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let prefix = format!("{name_clean}/");
            let prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            if stripped.starts_with(&prefix) || stripped.starts_with(&prefix_slug) {
                return true;
            }
            let id_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            if stripped.starts_with(&id_prefix) {
                return true;
            }
        }
        false
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        if cap != Capability::Chat {
            return Vec::new();
        }
        let peers = self.service.blocking_peers();
        let mut list: Vec<String> = Vec::new();
        for peer in &peers {
            let peer_clean = peer.device_name.trim().to_ascii_lowercase();
            for rm in &peer.remote_models {
                let scoped = if rm
                    .to_ascii_lowercase()
                    .starts_with(&format!("{peer_clean}/"))
                {
                    rm.clone()
                } else {
                    format!("{}/{}", peer_clean, rm)
                };
                if !list.contains(&scoped) {
                    list.push(scoped);
                }
            }
        }
        if list.is_empty() {
            list.push("auto/smart".to_string());
        }
        list
    }
}

/// 一条消息（或一条工具结果）的 `content`。没有图就是字符串，有图就是 OpenAI 的内容块数组：
/// 出借方的解析器认这种写法，图跟着各自的消息 / 工具结果走。
fn content_with_images(text: &str, images: &[crate::normalized::ImageInput]) -> serde_json::Value {
    if images.is_empty() {
        return serde_json::Value::String(text.to_string());
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        parts.push(serde_json::json!({ "type": "text", "text": text }));
    }
    for img in images {
        parts.push(serde_json::json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{};base64,{}", img.mime_type, img.data) },
        }));
    }
    serde_json::Value::Array(parts)
}

pub fn serialize_chat_request_to_mesh_payload(
    request: &ChatRequest,
    model: &str,
) -> serde_json::Value {
    let mut messages_json = Vec::new();
    for m in &request.messages {
        match m.role {
            crate::normalized::Role::System => {
                messages_json.push(serde_json::json!({
                    "role": "system",
                    "content": m.text,
                }));
            }
            crate::normalized::Role::User => {
                messages_json.push(serde_json::json!({
                    "role": "user",
                    "content": content_with_images(&m.text, &m.images),
                }));
            }
            crate::normalized::Role::Assistant => {
                let mut asst = serde_json::json!({
                    "role": "assistant",
                    "content": m.text,
                });
                if !m.tool_calls.is_empty() {
                    asst["tool_calls"] = serde_json::json!(m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            serde_json::json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                }
                            })
                        })
                        .collect::<Vec<_>>());
                }
                messages_json.push(asst);
            }
            crate::normalized::Role::Tool => {
                if !m.tool_results.is_empty() {
                    for r in &m.tool_results {
                        messages_json.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": r.tool_call_id,
                            "name": r.tool_name,
                            "content": content_with_images(&r.text, &r.images),
                        }));
                    }
                } else {
                    messages_json.push(serde_json::json!({
                        "role": "tool",
                        "content": content_with_images(&m.text, &m.images),
                    }));
                }
            }
        }
    }

    let mut body = serde_json::json!({
        "model": model,
        "messages": messages_json,
        "stream": true,
    });

    if !request.tools.is_empty() {
        body["tools"] = serde_json::json!(request
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect::<Vec<_>>());
    }

    body
}

pub struct MeshUpstream {
    service: Arc<MeshService>,
}

impl MeshUpstream {
    pub fn new(service: Arc<MeshService>) -> Self {
        Self { service }
    }

    fn resolve_peer_and_channel(
        &self,
        raw_m: &str,
    ) -> Result<(aetherhub_mesh::MeshPeer, String, String), UpstreamError> {
        let stripped = raw_m.trim().strip_prefix("mesh/").unwrap_or(raw_m.trim());
        let m_lower = stripped.to_ascii_lowercase();

        let peers = self.service.blocking_peers();
        let mut target_peer: Option<aetherhub_mesh::MeshPeer> = None;
        let mut sub_model = stripped.to_string();

        for peer in &peers {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let dev_prefix = format!("{name_clean}/");
            let dev_prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            let node_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            if m_lower.starts_with(&dev_prefix) {
                sub_model = stripped[dev_prefix.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            } else if m_lower.starts_with(&dev_prefix_slug) {
                sub_model = stripped[dev_prefix_slug.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            } else if m_lower.starts_with(&node_prefix) {
                sub_model = stripped[node_prefix.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            }
        }

        if target_peer.is_none() {
            for peer in &peers {
                if peer
                    .remote_models
                    .iter()
                    .any(|rm| rm.trim().eq_ignore_ascii_case(stripped))
                {
                    target_peer = Some(peer.clone());
                    break;
                }
            }
        }
        // 当出借方以 `allowed_models = ["*"]` 共享整条通道且远端刚新增模型尚未同步进 `remote_models` 时，
        // 按模型家族匹配共享了对应平台通道的已配对节点兜底。
        if target_peer.is_none() {
            for peer in &peers {
                if !peer.shared_channels.is_empty() {
                    let guessed = aetherhub_mesh::guess_channel(&peer.shared_channels, stripped);
                    if peer
                        .shared_channels
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&guessed))
                    {
                        target_peer = Some(peer.clone());
                        break;
                    }
                }
            }
        }

        let Some(peer) = target_peer else {
            return Err(UpstreamError::new(
                crate::error::UpstreamKind::BadRequest,
                400,
                format!(
                    "模型 {raw_m} 没有对应的 Mesh 节点。请先在「通道」页配对一台出借设备，\
                     再用「设备名/模型名」调用"
                ),
            ));
        };
        let channel_id = aetherhub_mesh::guess_channel(&peer.shared_channels, &sub_model);
        Ok((peer, sub_model, channel_id))
    }
}

/// 一次调用里收齐的内容。本机回环与远端节点产出的是同一种事件流，走同一套收集逻辑。
#[derive(Default)]
struct Collected {
    text: String,
    thinking: String,
    tool_calls: Vec<crate::normalized::ToolCall>,
    finish_reason: Option<crate::normalized::FinishReason>,
    thinking_signature: Option<String>,
    output_tokens: Option<u32>,
    ttft_ms: Option<u64>,
    finished: bool,
}

fn parse_finish(reason: &str) -> crate::normalized::FinishReason {
    match reason {
        "tool_calls" | "tool_use" => crate::normalized::FinishReason::ToolCalls,
        "length" | "max_tokens" => crate::normalized::FinishReason::Length,
        "content_filter" => crate::normalized::FinishReason::ContentFilter,
        _ => crate::normalized::FinishReason::Stop,
    }
}

/// 出借方（或中继）报的错，翻成对客户端有意义的错误。
///
/// 不能把 401 / 403 原样往外传：Claude Code 见到 401 就让人 `/login`，而这里的问题是 Mesh 的
/// 授权，跟 Claude 登录毫无关系。一律是 502。
pub(crate) fn remote_error(code: &str, message: &str) -> UpstreamError {
    match code {
        "CONCURRENCY_LIMIT" | "BUSY" | "CHANNEL_BUSY" => UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            format!("出借方的这条通道正忙：{message}"),
        )
        .with_reset_at_ms(crate::ledger::now_ms() + 2_000),
        "UNAUTHORIZED" | "CHANNEL_DENIED" | "FORBIDDEN" => UpstreamError::new(
            crate::error::UpstreamKind::Upstream,
            502,
            format!("出借方拒绝了这次调用：{message}"),
        ),
        "CLOCK_SKEW"
        | "TRUNCATED"
        | "E2E_FAILED"
        | "INCOMPLETE"
        | "REPLAY"
        | "PROVIDER_DISCONNECTED"
        | "TIMEOUT" => UpstreamError::new(
            crate::error::UpstreamKind::Upstream,
            502,
            message.to_string(),
        ),
        _ => UpstreamError::new(
            crate::error::UpstreamKind::Upstream,
            502,
            format!("Mesh 对端出错：{message}"),
        ),
    }
}

/// 发起调用本身就失败了（还没有任何事件）。
pub(crate) fn invoke_error(message: &str) -> UpstreamError {
    let status = if message.contains("离线") { 503 } else { 502 };
    UpstreamError::new(
        crate::error::UpstreamKind::Upstream,
        status,
        format!("Mesh 出借节点不可用：{message}"),
    )
}

impl Upstream for MeshUpstream {
    fn stream<'a>(
        &'a self,
        _credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            let raw_m = request.model.trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;

            // 原生 Codex Responses 隧道：只要目标为远端 ChatGPT 通道（无论借用方客户端使用
            // `/v1/responses`、Claude Code `/v1/messages` 还是 OpenAI Chat `/v1/chat/completions`），
            // 统一优先走 E2EE `SealedStream` 原生 Codex 通道：
            // - 原生 Responses 入站：无损保留 `encrypted_content` / `apply_patch`；
            // - Messages / Chat 入站：由 `build_bridge_body` 无损携带 `reasoning_effort`、`tool_choice`、
            //   PDF/图片附件与会话缓存键，并拿回精确测量的 `input_tokens` / `cached_tokens` / `reasoning_tokens`。
            // 若对端为旧版本未注册原生钩子，自动无缝回退至下方 `invoke_remote`。
            if !peer.is_self && codex_bidi::is_chatgpt_mesh_channel(&channel_id, &sub_model) {
                let raw_responses_body = request.raw_responses.as_deref().or_else(|| {
                    request
                        .raw_inbound
                        .as_ref()
                        .filter(|r| r.dialect == crate::inbound::Dialect::OpenAiResponses)
                        .map(|r| r.body.as_ref())
                });
                let emit_raw = raw_responses_body.is_some()
                    && request
                        .raw_inbound
                        .as_ref()
                        .is_none_or(|r| r.dialect == crate::inbound::Dialect::OpenAiResponses);

                let mut bridged_aliases: HashMap<String, String> = HashMap::new();
                let mut synthesized_req: Option<ChatRequest> = None;
                let synthesized_body: Option<serde_json::Value> = if raw_responses_body.is_none() {
                    let sess_key = request
                        .conversation_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&peer.node_id);
                    let opts = crate::codex::protocol::PrepareOptions {
                        model: &sub_model,
                        session_key: sess_key,
                        namespace: "mesh-borrower",
                        client_headers: &request.client_headers,
                        identity_mode: crate::codex::protocol::IdentityMode::Scope,
                    };
                    let prep = crate::codex::protocol::build_bridge_body(request, &opts);
                    bridged_aliases = prep.tool_aliases;
                    let mut req_copy = request.clone();
                    for (k, v) in prep.headers {
                        req_copy.client_headers.entry(k).or_insert(v);
                    }
                    synthesized_req = Some(req_copy);
                    Some(serde_json::Value::Object(prep.body))
                } else {
                    None
                };

                let body_ref = raw_responses_body
                    .or(synthesized_body.as_ref())
                    .expect("either raw or synthesized");
                let req_ref = synthesized_req.as_ref().unwrap_or(request);

                match codex_bidi::stream_codex_via_bidi(
                    &self.service,
                    &peer.node_id,
                    &channel_id,
                    &sub_model,
                    raw_m,
                    req_ref,
                    body_ref,
                    emit_raw,
                    started,
                    &mut *on_delta,
                )
                .await?
                {
                    codex_bidi::BidiStreamAttempt::Completed(mut done) => {
                        if !bridged_aliases.is_empty() {
                            for tc in &mut done.tool_calls {
                                if let Some(orig) = bridged_aliases.get(&tc.name) {
                                    tc.name = orig.clone();
                                }
                            }
                        }
                        return Ok(*done);
                    }
                    codex_bidi::BidiStreamAttempt::FallbackLegacy => {}
                }
            }

            // 本机自配（回环）直接在本地执行钩子，免去云端跳数与离线隐患；
            // 其余走端到端加密的中继。两条路产出同一种事件流。
            let mut hook_task: Option<tokio::task::JoinHandle<Result<(), String>>> = None;
            let (origin, mut frames) = if peer.is_self {
                let Some(hook) = self.service.get_invoke_hook() else {
                    return Err(UpstreamError::new(
                        crate::error::UpstreamKind::Upstream,
                        503,
                        "Mesh 本机回环还没有就绪（网关尚未接入通道钩子）",
                    ));
                };
                let (frame_tx, frame_rx) = mpsc::channel(1024);
                let payload_str = if let Some(raw) = &request.raw_inbound {
                    let mut v = (*raw.body).clone();
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "model".to_string(),
                            serde_json::Value::String(sub_model.clone()),
                        );
                    }
                    v.to_string()
                } else {
                    serialize_chat_request_to_mesh_payload(request, &sub_model).to_string()
                };
                let model = sub_model.clone();
                hook_task = Some(tokio::spawn(async move {
                    hook(channel_id, model, payload_str, frame_tx, 1).await
                }));
                ("Mesh 本机回环调用错误", frame_rx)
            } else {
                let payload = serialize_chat_request_to_mesh_payload(request, &sub_model);
                let rx = self
                    .service
                    .invoke_remote(&peer.node_id, &channel_id, &sub_model, payload.to_string())
                    .await
                    .map_err(|e| invoke_error(&e))?;
                ("Mesh 对端出错", rx)
            };

            let mut got = Collected::default();
            while let Some(frame) = frames.recv().await {
                match frame {
                    TunnelFrame::Delta {
                        text, is_thinking, ..
                    } => {
                        got.ttft_ms
                            .get_or_insert(started.elapsed().as_millis() as u64);
                        if is_thinking {
                            on_delta(Delta::Thinking(text.clone()));
                            got.thinking.push_str(&text);
                        } else {
                            on_delta(Delta::Text(text.clone()));
                            got.text.push_str(&text);
                        }
                    }
                    TunnelFrame::Finish {
                        total_tokens,
                        finish_reason,
                        tool_calls,
                        thinking_signature,
                        ..
                    } => {
                        got.finished = true;
                        got.output_tokens = total_tokens;
                        if let Some(sig) = thinking_signature {
                            on_delta(Delta::ThinkingSignature(sig.clone()));
                            got.thinking_signature = Some(sig);
                        }
                        if let Some(tcs) = tool_calls {
                            got.tool_calls = tcs
                                .into_iter()
                                .map(|w| crate::normalized::ToolCall {
                                    id: w.id,
                                    name: w.name,
                                    arguments: w.arguments,
                                })
                                .collect();
                        }
                        got.finish_reason = Some(if !got.tool_calls.is_empty() {
                            crate::normalized::FinishReason::ToolCalls
                        } else {
                            finish_reason
                                .as_deref()
                                .map(parse_finish)
                                .unwrap_or(crate::normalized::FinishReason::Stop)
                        });
                        break;
                    }
                    TunnelFrame::Error { code, message, .. } => {
                        return Err(if peer.is_self {
                            UpstreamError::new(
                                crate::error::UpstreamKind::Upstream,
                                500,
                                format!("{origin}: {message}"),
                            )
                        } else {
                            remote_error(&code, &message)
                        });
                    }
                    _ => {}
                }
            }

            if let Some(task) = hook_task {
                match task.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        return Err(UpstreamError::new(
                            crate::error::UpstreamKind::Upstream,
                            500,
                            format!("{origin}: {e}"),
                        ));
                    }
                    Err(e) => {
                        return Err(UpstreamError::new(
                            crate::error::UpstreamKind::Upstream,
                            500,
                            format!("Mesh 本机回环任务异常: {e}"),
                        ));
                    }
                }
            }
            // 没有收到收尾帧：回复是不完整的，不能当成功。
            if !got.finished {
                return Err(UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    if peer.is_self {
                        "Mesh 本机回环没有收到完整的回复"
                    } else {
                        "Mesh 对端连接中断，回复不完整"
                    },
                ));
            }

            Ok(Completion {
                // 出借方只回了输出 token，输入是按请求估的：不能标成"已测量"。
                usage: mesh_usage(request, &got.text, got.output_tokens),
                usage_measured: false,
                text: got.text,
                thinking: got.thinking,
                tool_calls: got.tool_calls,
                finish_reason: got
                    .finish_reason
                    .unwrap_or(crate::normalized::FinishReason::Stop),
                routed_model: Some(raw_m.to_string()),
                ttft_ms: got.ttft_ms,
                turn_ms: started.elapsed().as_millis() as u64,
                raw_response: None,
                thinking_signature: got.thinking_signature,
                redacted_thinking: None,
            })
        })
    }

    fn compact_responses<'a>(
        &'a self,
        _credential: &'a Credential,
        raw_body: &'a serde_json::Value,
        client_headers: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<CompactResponse, UpstreamError>> {
        Box::pin(async move {
            let raw_m = raw_body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;
            codex_bidi::compact_codex_via_bidi(
                &self.service,
                &peer.node_id,
                &channel_id,
                &sub_model,
                raw_body,
                client_headers,
            )
            .await
        })
    }
}

/// Mesh 回包里的用量。输出 token 有出借方上报的就用它，否则按文本估；输入没有回传，按请求估。
/// 一律是估算，调用方要把 `usage_measured` 标成 false。
pub(crate) fn mesh_usage(
    request: &ChatRequest,
    reply: &str,
    reported_output: Option<u32>,
) -> crate::normalized::Usage {
    let input: String = request
        .messages
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    crate::normalized::Usage {
        input_tokens: crate::normalized::estimate_tokens(&input),
        output_tokens: reported_output.unwrap_or_else(|| crate::normalized::estimate_tokens(reply)),
        ..Default::default()
    }
}

pub fn mesh_channel(lane: Arc<dyn Lane>, service: Arc<MeshService>) -> Channel {
    Channel {
        id: MESH,
        platform: MESH,
        label: "Mesh 共享网络",
        vendor: "aetherhub-mesh",
        prefixes: ROUTE_PREFIXES,
        lane,
        upstream: Arc::new(MeshUpstream::new(service.clone())),
        gate: Arc::new(MeshGate::new(service)),
        passthrough: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_mesh::types::{HostChannel, MeshConfig, MeshPeer, MeshRole};
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn test_mesh_gate_owns_and_claims_bare() {
        let mut config = MeshConfig::default();
        config.peers = vec![
            MeshPeer {
                node_id: "node_remote_999".to_string(),
                device_name: "Kiro-share".to_string(),
                status: "connected".to_string(),
                latency_ms: 12,
                is_self: false,
                shared_channels: vec!["kiro".to_string()],
                remote_models: vec!["kiro-claude-sonnet-5".to_string()],
                pubkey: "cd".repeat(32),
                fingerprint: String::new(),
                paired_at: 0,
                last_seen_at: 0,
            },
            MeshPeer {
                node_id: "node_remote_888".to_string(),
                device_name: "Nexus afb8dc4".to_string(),
                status: "connected".to_string(),
                latency_ms: 30,
                is_self: false,
                shared_channels: vec!["kiro".to_string()],
                remote_models: vec!["kro-claude-opus-4.5".to_string()],
                // 远端节点必有配对时钉住的公钥(没有公钥的是旧协议留下的，加载时会被清掉)。
                pubkey: "ab".repeat(32),
                fingerprint: String::new(),
                paired_at: 0,
                last_seen_at: 0,
            },
        ];

        let service = Arc::new(MeshService::new(config));
        let gate = MeshGate::new(service);

        // 1. 带别名前缀（含连字符与空格兼容）
        assert!(gate.owns(Capability::Chat, "kiro-share/kiro-claude-sonnet-5"));
        assert!(gate.owns(Capability::Chat, "mesh/kiro-share/kiro-claude-sonnet-5"));
        assert!(gate.claims_bare("kiro-share/kiro-claude-sonnet-5"));

        assert!(gate.owns(Capability::Chat, "nexus-afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.owns(Capability::Chat, "nexus afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.claims_bare("nexus-afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.claims_bare("nexus afb8dc4/kro-claude-opus-4.5"));

        // 2. 带 node_id 前缀
        assert!(gate.owns(Capability::Chat, "node_remote_999/kiro-claude-sonnet-5"));
        assert!(gate.claims_bare("node_remote_999/kiro-claude-sonnet-5"));

        // 3. 裸模型名
        assert!(gate.owns(Capability::Chat, "kiro-claude-sonnet-5"));

        // 4. models 导出清单包含正确别名且无双重前缀
        let models = gate.models(Capability::Chat);
        assert!(models.contains(&"kiro-share/kiro-claude-sonnet-5".to_string()));
    }

    #[tokio::test]
    async fn test_mesh_upstream_local_loopback_execution() {
        let mut config = MeshConfig::default();
        config.role = MeshRole::Provider;
        config.host_channels = vec![HostChannel {
            channel_id: "kiro".to_string(),
            label: "Kiro".to_string(),
            tier: "tier1_local".to_string(),
            enabled: true,
            max_concurrency: 2,
            allowed_models: vec!["kiro-claude-sonnet-5".to_string()],
        }];
        config.peers = vec![MeshPeer {
            node_id: config.node_id.0.clone(),
            device_name: "Kiro-share".to_string(),
            status: "connected".to_string(),
            latency_ms: 2,
            is_self: true,
            shared_channels: vec!["kiro".to_string()],
            remote_models: vec!["kiro-claude-sonnet-5".to_string()],
            pubkey: String::new(),
            fingerprint: String::new(),
            paired_at: 0,
            last_seen_at: 0,
        }];

        let service = Arc::new(MeshService::new(config));

        // 模拟本地 hook
        let hook_called = Arc::new(AtomicUsize::new(0));
        let hook_called_clone = hook_called.clone();
        let hook: aetherhub_mesh::tunnel::client::MeshInvokeHook =
            Arc::new(move |channel_id, model, _payload, outbound_tx, stream_id| {
                let called = hook_called_clone.clone();
                Box::pin(async move {
                    assert_eq!(channel_id, "kiro");
                    assert_eq!(model, "kiro-claude-sonnet-5");
                    called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                    let _ = outbound_tx
                        .send(TunnelFrame::Delta {
                            stream_id,
                            text: "hello from local loopback".to_string(),
                            is_thinking: false,
                        })
                        .await;
                    let _ = outbound_tx
                        .send(TunnelFrame::Finish {
                            stream_id,
                            total_tokens: Some(10),
                            finish_reason: Some("stop".to_string()),
                            tool_calls: None,
                            thinking_signature: None,
                        })
                        .await;
                    Ok(())
                })
            });

        service.set_invoke_hook(Some(hook));

        let upstream = MeshUpstream::new(service);
        let cred = Credential {
            label: "test".to_string(),
            access_token: "test".to_string(),
            identity: crate::identity::DeviceIdentity::derived("test"),
        };
        let req = ChatRequest {
            model: "kiro-share/kiro-claude-sonnet-5".to_string(),
            messages: vec![crate::normalized::Message::text(
                crate::normalized::Role::User,
                "hi",
            )],
            ..Default::default()
        };

        let mut received_deltas = Vec::new();
        let mut sink = |d: Delta| {
            if let Delta::Text(t) = d {
                received_deltas.push(t);
            }
        };

        let result = upstream.stream(&cred, &req, &mut sink).await.unwrap();
        assert_eq!(result.text, "hello from local loopback");
        assert_eq!(
            received_deltas,
            vec!["hello from local loopback".to_string()]
        );
        assert_eq!(hook_called.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_mesh_upstream_tool_calls_and_thinking_propagation() {
        let mut config = MeshConfig::default();
        config.role = MeshRole::Provider;
        config.host_channels = vec![HostChannel {
            channel_id: "kiro".to_string(),
            label: "Kiro".to_string(),
            tier: "tier1_local".to_string(),
            enabled: true,
            max_concurrency: 2,
            allowed_models: vec!["kiro-claude-sonnet-5".to_string()],
        }];
        config.peers = vec![MeshPeer {
            node_id: config.node_id.0.clone(),
            device_name: "Kiro-share".to_string(),
            status: "connected".to_string(),
            latency_ms: 2,
            is_self: true,
            shared_channels: vec!["kiro".to_string()],
            remote_models: vec!["kiro-claude-sonnet-5".to_string()],
            pubkey: String::new(),
            fingerprint: String::new(),
            paired_at: 0,
            last_seen_at: 0,
        }];

        let service = Arc::new(MeshService::new(config));

        // 模拟产生 thinking 和 tool_calls
        let hook: aetherhub_mesh::tunnel::client::MeshInvokeHook = Arc::new(
            move |_channel_id, _model, _payload, outbound_tx, stream_id| {
                Box::pin(async move {
                    let _ = outbound_tx
                        .send(TunnelFrame::Delta {
                            stream_id,
                            text: "thinking step 1...".to_string(),
                            is_thinking: true,
                        })
                        .await;
                    let _ = outbound_tx
                        .send(TunnelFrame::Finish {
                            stream_id,
                            total_tokens: Some(42),
                            finish_reason: Some("tool_use".to_string()),
                            tool_calls: Some(vec![aetherhub_mesh::protocol::ToolCallWire {
                                id: "call_tool_01".to_string(),
                                name: "bash".to_string(),
                                arguments: r#"{"command":"git status"}"#.to_string(),
                            }]),
                            thinking_signature: Some("sig_valid_123".to_string()),
                        })
                        .await;
                    Ok(())
                })
            },
        );

        service.set_invoke_hook(Some(hook));

        let upstream = MeshUpstream::new(service);
        let cred = Credential {
            label: "test".to_string(),
            access_token: "test".to_string(),
            identity: crate::identity::DeviceIdentity::derived("test"),
        };
        let req = ChatRequest {
            model: "kiro-share/kiro-claude-sonnet-5".to_string(),
            messages: vec![crate::normalized::Message::text(
                crate::normalized::Role::User,
                "查看本地改动",
            )],
            ..Default::default()
        };

        let mut received_thinking = Vec::new();
        let mut received_sigs = Vec::new();
        let mut sink = |d: Delta| match d {
            Delta::Thinking(t) => received_thinking.push(t),
            Delta::ThinkingSignature(s) => received_sigs.push(s),
            _ => {}
        };

        let result = upstream.stream(&cred, &req, &mut sink).await.unwrap();
        assert_eq!(received_thinking, vec!["thinking step 1...".to_string()]);
        assert_eq!(received_sigs, vec!["sig_valid_123".to_string()]);
        assert_eq!(
            result.finish_reason,
            crate::normalized::FinishReason::ToolCalls
        );
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "bash");
        assert_eq!(
            result.tool_calls[0].arguments,
            r#"{"command":"git status"}"#
        );
        assert_eq!(result.thinking_signature.as_deref(), Some("sig_valid_123"));
    }

    // ── 远端路径：真的 Broker + 真的出借方 MeshService，请求端到端加密后往返 ──

    use aetherhub_mesh::broker::server::{start, BrokerConfig, RunningBroker};
    use aetherhub_mesh::tunnel::client::MeshInvokeHook;

    /// 一张完整的网：Broker、一个出借方、一个已配对的使用方（`MeshUpstream`）。
    struct Net {
        _broker: RunningBroker,
        provider: Arc<MeshService>,
        upstream: MeshUpstream,
    }

    fn frame_finish(stream_id: u64) -> TunnelFrame {
        TunnelFrame::Finish {
            stream_id,
            total_tokens: None,
            finish_reason: Some("stop".into()),
            tool_calls: None,
            thinking_signature: None,
        }
    }

    fn delta(stream_id: u64, text: &str) -> TunnelFrame {
        TunnelFrame::Delta {
            stream_id,
            text: text.to_string(),
            is_thinking: false,
        }
    }

    async fn net(hook: MeshInvokeHook) -> Net {
        let broker = start(BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            // 默认部署形态：出借隧道经 HTTP 升级建立，没有独立端口。
            tunnel_addr: None,
            tls: None,
            allow_plaintext_tunnel: false,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: std::time::Duration::from_secs(60),
        })
        .await
        .unwrap();
        let cfg = |name: &str| MeshConfig {
            broker_url: format!("http://{}", broker.http_addr),
            device_name: name.to_string(),
            ..MeshConfig::default()
        };

        let provider = Arc::new(MeshService::new(cfg("home-pc")));
        provider
            .update_host_channel(HostChannel {
                channel_id: "claude".into(),
                label: "Claude".into(),
                tier: "tier1_local".into(),
                enabled: true,
                max_concurrency: 4,
                allowed_models: vec!["claude-sonnet-5".into()],
            })
            .await;
        provider.set_invoke_hook(Some(hook));
        for _ in 0..300 {
            if provider.get_status().await.connected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(provider.get_status().await.connected, "出借隧道应当连上");

        let consumer = Arc::new(MeshService::new(cfg("laptop")));
        let code = provider.generate_pairing_code().await.unwrap().code;
        consumer
            .pair_device(&code, Some("home-pc".into()))
            .await
            .unwrap();
        let upstream = MeshUpstream::new(Arc::clone(&consumer));
        Net {
            _broker: broker,
            provider,
            upstream,
        }
    }

    fn remote_request() -> ChatRequest {
        ChatRequest {
            model: "home-pc/claude-sonnet-5".to_string(),
            messages: vec![crate::normalized::Message::text(
                crate::normalized::Role::User,
                "你好，帮我看一下这个仓库有哪些改动",
            )],
            ..Default::default()
        }
    }

    fn cred() -> Credential {
        Credential {
            label: "t".to_string(),
            access_token: "t".to_string(),
            identity: crate::identity::DeviceIdentity::derived("t"),
        }
    }

    async fn run_remote(
        hook: MeshInvokeHook,
    ) -> (Result<Completion, UpstreamError>, Vec<String>, Net) {
        let n = net(hook).await;
        let mut texts = Vec::new();
        let mut sink = |d: Delta| {
            if let Delta::Text(t) = d {
                texts.push(t);
            }
        };
        let res = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await;
        (res, texts, n)
    }

    #[tokio::test]
    async fn a_complete_remote_reply_succeeds_and_never_claims_measured_usage() {
        let seen_payload = Arc::new(std::sync::Mutex::new(String::new()));
        let seen = Arc::clone(&seen_payload);
        let hook: MeshInvokeHook = Arc::new(move |channel, model, payload, tx, stream_id| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                assert_eq!(channel, "claude");
                assert_eq!(model, "claude-sonnet-5", "出借方收到的是裸模型名");
                *seen.lock().unwrap() = payload;
                let _ = tx.send(delta(stream_id, "你")).await;
                let _ = tx.send(delta(stream_id, "好")).await;
                let _ = tx.send(frame_finish(stream_id)).await;
                Ok(())
            })
        });
        let (res, texts, _n) = run_remote(hook).await;
        let done = res.expect("完整的流应当成功");
        assert_eq!(done.text, "你好");
        assert_eq!(texts, vec!["你".to_string(), "好".to_string()]);
        // 出借方真的拿到了完整的提示词(OpenAI 对话格式)。
        let payload: serde_json::Value =
            serde_json::from_str(&seen_payload.lock().unwrap()).unwrap();
        assert_eq!(payload["model"], "claude-sonnet-5");
        assert_eq!(
            payload["messages"][0]["content"],
            "你好，帮我看一下这个仓库有哪些改动"
        );
        // 回归：旧版写死 input 50 / output 150 / ttft 150ms / turn 400ms 并标成"已测量"，污染账本。
        assert!(!done.usage_measured, "Mesh 没回传真实用量，不能标成已测量");
        assert_ne!(done.usage.output_tokens, 150, "不能是写死的 150");
        assert_ne!(done.usage.input_tokens, 50, "不能是写死的 50");
        assert!(done.usage.input_tokens > 0, "输入按请求估，不是 0");
        assert_ne!(done.turn_ms, 400, "耗时来自真实计时");
        assert_eq!(
            done.routed_model.as_deref(),
            Some("home-pc/claude-sonnet-5")
        );
    }

    /// 整条链路上的回归：使用方请求里的图，经协调服务器和端到端加密，到出借方钩子手里还在。
    /// 以前序列化只带文字，用户在 Claude Code 里贴的截图悄悄消失，出借方的模型对着空气作答，没有任何报错。
    #[tokio::test]
    async fn an_image_in_the_request_reaches_the_lender_through_the_encrypted_hop() {
        use crate::inbound::{parse::parse_request, Dialect};
        let seen_payload = Arc::new(std::sync::Mutex::new(String::new()));
        let seen = Arc::clone(&seen_payload);
        let hook: MeshInvokeHook = Arc::new(move |_c, _m, payload, tx, stream_id| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                *seen.lock().unwrap() = payload;
                let _ = tx.send(delta(stream_id, "红色")).await;
                let _ = tx.send(frame_finish(stream_id)).await;
                Ok(())
            })
        });
        let n = net(hook).await;
        let mut request = remote_request();
        request.messages[0].images = vec![crate::normalized::ImageInput {
            data: "iVBORw0KGgo=".into(),
            mime_type: "image/png".into(),
        }];
        let mut sink = |_d: Delta| {};
        let done = n
            .upstream
            .stream(&cred(), &request, &mut sink)
            .await
            .expect("带图的请求应当成功");
        assert_eq!(done.text, "红色");

        // 用出借方自己的解析器读它收到的请求体：图要原样在。
        let payload: serde_json::Value =
            serde_json::from_str(&seen_payload.lock().unwrap()).unwrap();
        let lender_view = parse_request(Dialect::OpenAiChat, &payload, None)
            .expect("出借方必须能解析")
            .request;
        assert_eq!(lender_view.messages[0].images, request.messages[0].images);
        assert_eq!(lender_view.messages[0].text, request.messages[0].text);
    }

    #[tokio::test]
    async fn an_error_from_the_lender_is_an_error_not_a_truncated_success() {
        let hook: MeshInvokeHook = Arc::new(|_c, _m, _p, tx, stream_id| {
            Box::pin(async move {
                let _ = tx.send(delta(stream_id, "半截")).await;
                let _ = tx
                    .send(TunnelFrame::Error {
                        stream_id,
                        code: "500".into(),
                        message: "出借节点的号被限流了".into(),
                    })
                    .await;
                Ok(())
            })
        });
        let (res, _, _n) = run_remote(hook).await;
        let err = res.expect_err("出借方报错必须传给调用方");
        assert!(
            err.message.contains("出借节点的号被限流了"),
            "{}",
            err.message
        );
        assert_eq!(err.status, 502);
    }

    #[tokio::test]
    async fn a_reply_that_stops_without_a_finish_is_not_a_success() {
        let hook: MeshInvokeHook = Arc::new(|_c, _m, _p, tx, stream_id| {
            Box::pin(async move {
                let _ = tx.send(delta(stream_id, "说到一半")).await;
                Ok(()) // 钩子正常返回,却没送出收尾帧
            })
        });
        let (res, _, _n) = run_remote(hook).await;
        let err = res.expect_err("回复不完整");
        assert!(err.message.contains("完整"), "{}", err.message);
        assert_eq!(err.status, 502);
    }

    #[tokio::test]
    async fn tool_calls_thinking_and_signatures_cross_the_encrypted_hop() {
        let hook: MeshInvokeHook = Arc::new(|_c, _m, _p, tx, stream_id| {
            Box::pin(async move {
                let _ = tx
                    .send(TunnelFrame::Delta {
                        stream_id,
                        text: "先想一想".into(),
                        is_thinking: true,
                    })
                    .await;
                let _ = tx
                    .send(TunnelFrame::Finish {
                        stream_id,
                        total_tokens: Some(33),
                        finish_reason: Some("tool_use".into()),
                        tool_calls: Some(vec![aetherhub_mesh::protocol::ToolCallWire {
                            id: "call_1".into(),
                            name: "bash".into(),
                            arguments: "{\"c\":1}".into(),
                        }]),
                        thinking_signature: Some("sig_1".into()),
                    })
                    .await;
                Ok(())
            })
        });
        let (res, _, _n) = run_remote(hook).await;
        let done = res.unwrap();
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "bash");
        assert_eq!(done.tool_calls[0].arguments, "{\"c\":1}");
        assert_eq!(
            done.finish_reason,
            crate::normalized::FinishReason::ToolCalls
        );
        assert_eq!(done.thinking, "先想一想");
        assert_eq!(done.thinking_signature.as_deref(), Some("sig_1"));
        assert_eq!(done.usage.output_tokens, 33, "出借方上报的输出 token 优先");
    }

    #[tokio::test]
    async fn the_lenders_refusals_never_surface_as_401_to_the_client() {
        // 401 在 Claude Code 里的意思是"去 /login"，而这里的问题是 Mesh 授权，跟 Claude 登录无关。
        let hook: MeshInvokeHook = Arc::new(|_c, _m, _p, tx, stream_id| {
            Box::pin(async move {
                let _ = tx.send(frame_finish(stream_id)).await;
                Ok(())
            })
        });
        let n = net(hook).await;
        let pubkey = n.provider.get_status().await.authorized_peers[0]
            .pubkey
            .clone();
        assert!(n.provider.revoke_authorized_peer(&pubkey).await);

        let mut sink = |_d: Delta| {};
        let err = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("授权被撤销");
        assert_eq!(err.status, 502, "必须是 502,绝不能是 401/403");
        assert!(err.message.contains("重新配对"), "{}", err.message);
        assert!(err.message.contains("出借方拒绝"), "{}", err.message);
    }

    #[tokio::test]
    async fn an_offline_lender_is_a_503_with_a_readable_reason() {
        let hook: MeshInvokeHook = Arc::new(|_c, _m, _p, _tx, _s| Box::pin(async { Ok(()) }));
        let n = net(hook).await;
        n.provider.set_sharing_enabled(false).await;
        for _ in 0..100 {
            if n._broker.broker.online_providers().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let mut sink = |_d: Delta| {};
        let err = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("出借方离线");
        assert_eq!(err.status, 503);
        assert!(err.message.contains("离线"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_model_without_a_paired_peer_says_how_to_fix_it() {
        let up = MeshUpstream::new(Arc::new(MeshService::new(MeshConfig::default())));
        let mut sink = |_d: Delta| {};
        let err = up
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("没有配对任何节点");
        assert_eq!(err.status, 400);
        assert!(err.message.contains("配对"), "{}", err.message);
    }

    #[test]
    fn mesh_usage_estimates_and_prefers_what_the_lender_reported() {
        let req = remote_request();
        let estimated = mesh_usage(&req, "一些回复文本", None);
        assert!(estimated.input_tokens > 0);
        assert!(estimated.output_tokens > 0);
        let reported = mesh_usage(&req, "一些回复文本", Some(321));
        assert_eq!(
            reported.output_tokens, 321,
            "出借方上报的真实输出 token 优先"
        );
    }

    #[test]
    fn remote_errors_map_auth_to_502_and_busy_to_429() {
        for code in [
            "UNAUTHORIZED",
            "CHANNEL_DENIED",
            "FORBIDDEN",
            "CLOCK_SKEW",
            "TRUNCATED",
            "E2E_FAILED",
            "WHATEVER",
        ] {
            let e = remote_error(code, "原因");
            assert_eq!(e.status, 502, "{code}");
            assert!(e.message.contains("原因"), "{code}: {}", e.message);
        }
        for code in ["CONCURRENCY_LIMIT", "BUSY", "CHANNEL_BUSY"] {
            let e = remote_error(code, "原因");
            assert_eq!(e.status, 429, "{code}");
            assert_eq!(e.kind, crate::error::UpstreamKind::RateLimit, "{code}");
            assert!(e.retry_after_secs().is_some(), "{code} 应附带短退避秒数");
            assert!(e.message.contains("原因"), "{code}: {}", e.message);
        }
        assert_eq!(invoke_error("出借节点当前离线，无法中继推理").status, 503);
        assert_eq!(invoke_error("请重新配对").status, 502);
    }

    /// 发给出借方的请求体要能被出借方原样解析回来：图是用户给模型的输入，丢了模型就对着空气作答，
    /// 而且没有任何报错。用出借方自己的解析器往回读，两头对得上才算数。
    #[test]
    fn images_survive_the_trip_to_the_lender() {
        use crate::inbound::{parse::parse_request, Dialect};
        use crate::normalized::{ImageInput, Message, Role, ToolResult};

        let shot = |data: &str| ImageInput {
            data: data.to_string(),
            mime_type: "image/png".to_string(),
        };
        let mut user = Message::text(Role::User, "这张图是什么颜色？");
        user.images = vec![shot("AAAA"), shot("BBBB")];
        let mut asked = Message::text(Role::Assistant, "");
        asked.tool_calls = vec![crate::normalized::ToolCall {
            id: "call_1".into(),
            name: "screenshot".into(),
            arguments: "{}".into(),
        }];
        let mut tool = Message::text(Role::Tool, "");
        tool.tool_results = vec![ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "screenshot".into(),
            text: "已截图".into(),
            is_error: false,
            images: vec![shot("CCCC")],
        }];
        tool.images = vec![shot("CCCC")];
        let req = ChatRequest {
            model: "x".into(),
            messages: vec![user, asked, tool],
            ..Default::default()
        };

        let payload = serialize_chat_request_to_mesh_payload(&req, "kiro-claude-sonnet-5");
        let back = parse_request(Dialect::OpenAiChat, &payload, None)
            .expect("出借方必须能解析这份请求体")
            .request;

        assert_eq!(back.messages[0].text, "这张图是什么颜色？");
        assert_eq!(back.messages[0].images, vec![shot("AAAA"), shot("BBBB")]);
        let result = &back.messages[2].tool_results[0];
        assert_eq!(result.text, "已截图");
        assert_eq!(result.images, vec![shot("CCCC")]);
    }

    #[test]
    fn plain_text_messages_stay_plain_strings() {
        // 没有图的消息继续发字符串：老版本的出借方、以及按字符串读 content 的地方都不用改。
        let req = ChatRequest {
            messages: vec![crate::normalized::Message::text(
                crate::normalized::Role::User,
                "hi",
            )],
            ..Default::default()
        };
        let payload = serialize_chat_request_to_mesh_payload(&req, "m");
        assert_eq!(payload["messages"][0]["content"], "hi");
    }

    #[tokio::test]
    async fn the_mesh_channel_has_no_fake_count_tokens() {
        // 以前恒回 42：Claude Code 靠它估上下文，会以为上下文永远很小而从不压缩。
        let up = MeshUpstream::new(Arc::new(MeshService::new(MeshConfig::default())));
        let err = up
            .count_tokens(&cred(), &remote_request())
            .await
            .expect_err("没有真实计数能力就该报不支持，让网关回退到本地估算");
        assert_eq!(err.status, 400);
    }
}
