//! ChatGPT (Codex Responses) 端到端加密全双工 Mesh 隧道与借用方身份清洗。
//!
//! - **零泄露身份与环境脱敏（[`sanitize_borrower_codex_request`]）**：在出借方本机剥离借用方的
//!   `Authorization`、`User-Agent`、`originator`、`x-codex-installation-id`、`x-codex-turn-state`、
//!   代理转发头以及 `x-codex-turn-metadata` / `client_metadata` 中的本地工作区路径、Git 远端、主机名与
//!   OS 指纹，仅保留安全的会话亲和与能力协商字段，再交由出借方自己的 [`crate::codex::CodexUpstream`]
//!   按所选账号的 `IdentityMode::Scope` 命名空间重哈希会话标识并盖上出借方本机的客户端指纹。
//! - **无损原生 Responses 中继（[`serve_lender_codex_bidi`] / [`stream_codex_via_bidi`]）**：
//!   `/v1/responses` 与 `/v1/responses/compact` 全程经 Noise_X `SealedStream` 端到端加密传输，
//!   完整保留 `reasoning.encrypted_content`、`apply_patch`（`custom_tool_call`）、`compaction_summary`
//!   与真实用量。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{Lane, Outcome};
use crate::ledger::{Ledger, LentOutcome};
use crate::normalized::{
    ChatRequest, Completion, Delta, FinishReason, InputBasis, ToolCall, Usage,
};
use crate::sse::{SseDecoder, SseEvent};
use crate::upstream::{CompactResponse, DeltaSink, Upstream};
use aetherhub_mesh::tunnel::{BidiUpstreamResponse, ConsumerBidiEvent};
use aetherhub_mesh::MeshService;
use bytes::Bytes;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

const MAX_LENDER_CODEX_ATTEMPTS: usize = 3;

/// 判断一条远端 Mesh 通道是否应尝试走原生 Codex 双向流隧道。
pub fn is_chatgpt_mesh_channel(channel_id: &str, sub_model: &str) -> bool {
    let cid = channel_id.trim().to_ascii_lowercase();
    if cid == "chatgpt"
        || cid.starts_with("chatgpt-")
        || cid == "codex"
        || cid.starts_with("codex-")
    {
        return true;
    }
    if matches!(
        cid.as_str(),
        "claude"
            | "kiro"
            | "zcode"
            | "qoder"
            | "antigravity"
            | "gemini-web"
            | "provider"
            | "cursor"
    ) || cid.starts_with("claude-")
        || cid.starts_with("kiro-")
        || cid.starts_with("zcode-")
        || cid.starts_with("qoder-")
        || cid.starts_with("antigravity-")
        || cid.starts_with("provider-")
    {
        return false;
    }
    crate::codex::protocol::is_codex_model(sub_model)
}

/// 远端节点报错信息是否代表该节点为旧版本或该通道未接入原生全双工钩子（此时平滑回退 `invoke_remote`）。
pub fn is_bidi_unsupported(message: &str) -> bool {
    message.contains("不支持原生二进制全双工 RPC")
        || message.contains("原生 RPC 中继尚未就绪")
        || message.contains("本机原生 RPC 钩子尚未就绪")
}

fn sanitize_turn_metadata_map(map: &Map<String, Value>) -> Option<String> {
    const KEEP_TURN_FIELDS: &[&str] =
        &["turn_id", "turn-id", "window_id", "sandbox", "request_kind"];
    let mut clean = Map::new();
    for &key in KEEP_TURN_FIELDS {
        if let Some(val) = map.get(key) {
            if !val.is_null() {
                clean.insert(key.to_string(), val.clone());
            }
        }
    }
    if clean.is_empty() {
        return None;
    }
    let raw = Value::Object(clean).to_string();
    Some(crate::codex::protocol::ascii_escape_json_header(&raw))
}

/// 清洗 `x-codex-turn-metadata` JSON 字符串：彻底剥除借用方本地路径（`workspaces` / `cwd` / `roots`）、
/// Git 仓库信息（`git`）、机器名与系统架构（`hostname` / `os` / `arch` / `installation_id`），
/// 仅保留中立的轮次描述字段（`turn_id` / `sandbox` / `request_kind`）。
pub fn sanitize_turn_metadata_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return None;
    };
    sanitize_turn_metadata_map(&map)
}

fn sanitize_turn_metadata_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => sanitize_turn_metadata_json(s),
        Value::Object(map) => sanitize_turn_metadata_map(map),
        _ => None,
    }
}

fn is_dropped_borrower_header(key_lower: &str) -> bool {
    key_lower.starts_with("x-forwarded-")
        || key_lower.starts_with("cf-")
        || key_lower.starts_with("x-stainless-")
        || matches!(
            key_lower,
            "authorization"
                | "x-api-key"
                | "cookie"
                | "set-cookie"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "upgrade"
                | "user-agent"
                | "originator"
                | "version"
                | "chatgpt-account-id"
                | "x-codex-installation-id"
                | "x-codex-turn-state"
                | "x-real-ip"
                | "forwarded"
                | "via"
                | "x-request-id"
                | "x-amzn-trace-id"
        )
}

fn is_safe_borrower_codex_header(key_lower: &str) -> bool {
    matches!(
        key_lower,
        "session-id"
            | "session_id"
            | "conversation_id"
            | "thread-id"
            | "x-codex-beta-features"
            | "x-openai-subagent"
            | "x-codex-parent-thread-id"
            | "x-codex-window-id"
            | "x-client-request-id"
            | "x-openai-internal-codex-responses-lite"
            | "x-codex-exclude"
            | "x-codex-exclude-stream-fields"
    )
}

/// 清洗借用方发来的 Codex 请求头与请求体元数据，防止借用方机器指纹、工作区路径或假状态印混入出借方账号。
pub fn sanitize_borrower_codex_request(
    headers: &[(String, String)],
    raw_body: &Value,
) -> (HashMap<String, String>, Value) {
    let mut clean_headers = HashMap::new();
    for (name, val) in headers {
        let key = name.trim().to_ascii_lowercase();
        let v = val.trim();
        if key.is_empty() || v.is_empty() || is_dropped_borrower_header(&key) {
            continue;
        }
        if key == "x-codex-turn-metadata" {
            if let Some(sanitized) = sanitize_turn_metadata_json(v) {
                clean_headers.insert(key, sanitized);
            }
            continue;
        }
        if is_safe_borrower_codex_header(&key) {
            clean_headers.insert(key, v.to_string());
        }
    }

    let mut clean_body = raw_body.clone();
    if let Value::Object(ref mut root) = clean_body {
        root.remove("user");
        root.remove("safety_identifier");
        if let Some(Value::Object(meta)) = root.get_mut("client_metadata") {
            for forbidden in [
                "installation_id",
                "x-codex-installation-id",
                "x-codex-turn-state",
                "workspaces",
                "cwd",
                "roots",
                "git",
                "hostname",
                "os",
                "arch",
                "user-agent",
                "user_agent",
                "originator",
                "version",
                "chatgpt-account-id",
            ] {
                meta.remove(forbidden);
            }
            if let Some(tm_val) = meta.remove("x-codex-turn-metadata") {
                if let Some(sanitized) = sanitize_turn_metadata_value(&tm_val) {
                    meta.insert(
                        "x-codex-turn-metadata".to_string(),
                        Value::String(sanitized),
                    );
                }
            }
        }
    }

    (clean_headers, clean_body)
}

/// 过滤可回传给借用方的响应头：保留额度百分比/窗口头，剥离绑定出借方账号标签的 `x-codex-turn-state` 及逐跳头。
fn filter_relayed_codex_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(k, v)| {
            let kl = k.trim().to_ascii_lowercase();
            !v.trim().is_empty()
                && kl != crate::codex::protocol::TURN_STATE_HEADER
                && kl != "content-type"
                && kl != "content-length"
                && kl != "transfer-encoding"
                && kl != "set-cookie"
                && (kl.starts_with("x-codex-") || kl == "retry-after")
        })
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

fn format_sse_frame(event: &str, data: &str) -> String {
    let mut out = String::with_capacity(event.len() + data.len() + 24);
    if !event.is_empty() {
        out.push_str("event: ");
        out.push_str(event);
        out.push('\n');
    }
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

fn error_bidi_response(e: &UpstreamError) -> BidiUpstreamResponse {
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if let Some(secs) = e.retry_after_secs() {
        headers.push(("retry-after".to_string(), secs.to_string()));
    }
    let mut err_obj = serde_json::json!({
        "message": e.message,
        "type": e.kind.as_str(),
        "code": e.kind.as_str(),
    });
    if let Some(reset_ms) = e.reset_at_ms {
        err_obj["reset_at_ms"] = serde_json::json!(reset_ms);
    }
    let payload = serde_json::json!({ "error": err_obj });
    let (tx, rx) = mpsc::channel(1);
    let _ = tx.try_send(Ok(Bytes::from(payload.to_string())));
    BidiUpstreamResponse {
        status: e.status,
        headers,
        body_rx: rx,
    }
}

/// 出借方处理远端经 Mesh E2EE 双向流发来的原生 Codex 请求（`/v1/responses` 与 `/v1/responses/compact`）。
#[allow(clippy::too_many_arguments)]
pub async fn serve_lender_codex_bidi(
    channel_id: String,
    model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    path: String,
    headers: Vec<(String, String)>,
    mut req_rx: mpsc::Receiver<Bytes>,
) -> Result<BidiUpstreamResponse, String> {
    let mut raw_bytes = Vec::new();
    while let Some(chunk) = req_rx.recv().await {
        if raw_bytes.len().saturating_add(chunk.len()) > crate::server::MAX_BODY_BYTES {
            let err = UpstreamError::new(
                UpstreamKind::BadRequest,
                413,
                format!(
                    "请求体超过最大安全上限（{} MiB）",
                    crate::server::MAX_BODY_BYTES / 1024 / 1024
                ),
            );
            return Ok(error_bidi_response(&err));
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    let raw_json: Value = match serde_json::from_slice(&raw_bytes) {
        Ok(v) => v,
        Err(e) => {
            let err = UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("无效的 JSON 请求体：{e}"),
            );
            return Ok(error_bidi_response(&err));
        }
    };

    let (clean_headers, mut clean_body) = sanitize_borrower_codex_request(&headers, &raw_json);

    let trimmed_model = model.trim();
    let stripped_model = match trimmed_model.split_once('/') {
        Some((head, rest)) if head.eq_ignore_ascii_case(&channel_id) => rest.trim(),
        _ => trimmed_model,
    };
    let effective_model = if stripped_model.is_empty() || stripped_model == "*" {
        clean_body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(crate::codex::protocol::DEFAULT_CHAT_MODEL)
            .to_string()
    } else {
        stripped_model.to_string()
    };
    if let Some(obj) = clean_body.as_object_mut() {
        obj.insert("model".to_string(), Value::String(effective_model.clone()));
    }

    let clean_path = path
        .split('?')
        .next()
        .unwrap_or(&path)
        .trim_end_matches('/');

    if clean_path == "/v1/responses/compact"
        || clean_path == "/responses/compact"
        || clean_path.ends_with("/responses/compact")
    {
        return serve_lender_compact(
            channel_id,
            effective_model,
            lane,
            upstream,
            ledger,
            clean_headers,
            clean_body,
        )
        .await;
    }

    if clean_path == "/v1/responses"
        || clean_path == "/responses"
        || clean_path.ends_with("/responses")
    {
        return serve_lender_responses_stream(
            channel_id,
            effective_model,
            lane,
            upstream,
            ledger,
            clean_headers,
            clean_body,
        )
        .await;
    }

    let err = UpstreamError::new(
        UpstreamKind::BadRequest,
        404,
        format!("未知的 Codex Mesh 端点：{path}"),
    );
    Ok(error_bidi_response(&err))
}

async fn serve_lender_compact(
    channel_id: String,
    effective_model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    clean_headers: HashMap<String, String>,
    clean_body: Value,
) -> Result<BidiUpstreamResponse, String> {
    let mut last_err: Option<UpstreamError> = None;
    let mut tried: Vec<String> = Vec::new();
    let switch_on_upstream = lane.switch_helps_on_upstream_error();

    for attempt in 1..=MAX_LENDER_CODEX_ATTEMPTS {
        let cred = match lane.acquire(&effective_model).await {
            Ok(c) => c,
            Err(e) => return Ok(error_bidi_response(&last_err.unwrap_or(e))),
        };
        if let (Some(prev), true) = (&last_err, tried.contains(&cred.label)) {
            return Ok(error_bidi_response(prev));
        }
        tried.push(cred.label.clone());

        let attempt_body = if attempt > 1 {
            let mut b = clean_body.clone();
            if let Value::Object(ref mut map) = b {
                crate::codex::protocol::strip_encrypted_reasoning(map);
            }
            b
        } else {
            clean_body.clone()
        };

        let started = Instant::now();
        match upstream
            .compact_responses(&cred, &attempt_body, &clean_headers)
            .await
        {
            Ok((json_out, relayed)) => {
                let turn_ms = started.elapsed().as_millis() as u64;
                lane.report(&cred, &effective_model, Outcome::Ok(&Usage::default()));
                if let Some(ref l) = ledger {
                    let done = Completion {
                        text: String::new(),
                        thinking: String::new(),
                        tool_calls: Vec::new(),
                        finish_reason: FinishReason::Stop,
                        usage: Usage::default(),
                        usage_measured: false,
                        routed_model: Some(effective_model.clone()),
                        ttft_ms: None,
                        turn_ms,
                        raw_response: None,
                        thinking_signature: None,
                        redacted_thinking: None,
                    };
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Served(&done),
                        turn_ms,
                    );
                }
                let mut resp_headers =
                    vec![("content-type".to_string(), "application/json".to_string())];
                resp_headers.extend(filter_relayed_codex_headers(relayed));
                let payload = serde_json::to_vec(&json_out)
                    .map_err(|e| format!("序列化 compact 响应失败：{e}"))?;
                let (tx, rx) = mpsc::channel(1);
                let _ = tx.try_send(Ok(Bytes::from(payload)));
                return Ok(BidiUpstreamResponse {
                    status: 200,
                    headers: resp_headers,
                    body_rx: rx,
                });
            }
            Err(e) => {
                let turn_ms = started.elapsed().as_millis() as u64;
                lane.report(&cred, &effective_model, Outcome::Err(&e));
                if let Some(ref l) = ledger {
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Failed(&e),
                        turn_ms,
                    );
                }
                if attempt < MAX_LENDER_CODEX_ATTEMPTS
                    && (e.kind.blames_account()
                        || (switch_on_upstream
                            && matches!(e.kind, UpstreamKind::Upstream | UpstreamKind::Timeout)))
                {
                    last_err = Some(e);
                    continue;
                }
                return Ok(error_bidi_response(&e));
            }
        }
    }

    let err = last_err.unwrap_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "compact 请求在出借方账号上重试失败",
        )
    });
    Ok(error_bidi_response(&err))
}

async fn serve_lender_responses_stream(
    channel_id: String,
    effective_model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    clean_headers: HashMap<String, String>,
    clean_body: Value,
) -> Result<BidiUpstreamResponse, String> {
    let conversation_id = ["session-id", "session_id", "conversation_id", "thread-id"]
        .iter()
        .find_map(|k| clean_headers.get(*k).cloned())
        .or_else(|| {
            clean_body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let base_req = ChatRequest {
        model: effective_model.clone(),
        conversation_id,
        client_headers: clean_headers,
        raw_responses: Some(Arc::new(clean_body)),
        ..Default::default()
    };

    let (head_tx, head_rx) = tokio::sync::oneshot::channel::<BidiUpstreamResponse>();

    tokio::spawn(async move {
        let mut head_tx = Some(head_tx);
        let mut last_err: Option<UpstreamError> = None;
        let mut tried: Vec<String> = Vec::new();
        let switch_on_upstream = lane.switch_helps_on_upstream_error();

        for attempt in 1..=MAX_LENDER_CODEX_ATTEMPTS {
            let cred = match lane.acquire(&effective_model).await {
                Ok(c) => c,
                Err(e) => {
                    let final_err = last_err.unwrap_or(e);
                    if let Some(tx) = head_tx.take() {
                        let _ = tx.send(error_bidi_response(&final_err));
                    }
                    return;
                }
            };
            if let (Some(prev), true) = (&last_err, tried.contains(&cred.label)) {
                if let Some(tx) = head_tx.take() {
                    let _ = tx.send(error_bidi_response(prev));
                }
                return;
            }
            tried.push(cred.label.clone());

            let attempt_req = if attempt > 1 {
                let mut r = base_req.clone();
                if let Some(Value::Object(mut map)) = r.raw_responses.as_deref().cloned() {
                    crate::codex::protocol::strip_encrypted_reasoning(&mut map);
                    r.raw_responses = Some(Arc::new(Value::Object(map)));
                }
                r
            } else {
                base_req.clone()
            };

            let (unb_tx, mut unb_rx) = mpsc::unbounded_channel::<Result<Bytes, String>>();
            let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, String>>(256);
            let mut body_rx_slot = Some(body_rx);
            let mut pending_headers: Vec<(String, String)> = Vec::new();
            let mut emitted = false;
            let mut saw_terminal = false;

            let body_tx_for_disconnect = body_tx.clone();
            let pump_handle = tokio::spawn(async move {
                while let Some(item) = unb_rx.recv().await {
                    if body_tx.send(item).await.is_err() {
                        break;
                    }
                }
            });

            let started = Instant::now();
            let stream_res = {
                let mut sink = |d: Delta| match d {
                    Delta::Headers(h) => {
                        pending_headers = filter_relayed_codex_headers(h);
                    }
                    Delta::Raw { event, data } => {
                        if matches!(
                            event.as_str(),
                            "response.completed" | "response.failed" | "response.incomplete"
                        ) {
                            saw_terminal = true;
                        }
                        if !emitted {
                            emitted = true;
                            if let (Some(tx), Some(rx)) = (head_tx.take(), body_rx_slot.take()) {
                                let mut hdrs = vec![
                                    ("content-type".to_string(), "text/event-stream".to_string()),
                                    ("cache-control".to_string(), "no-cache".to_string()),
                                ];
                                hdrs.append(&mut pending_headers);
                                let _ = tx.send(BidiUpstreamResponse {
                                    status: 200,
                                    headers: hdrs,
                                    body_rx: rx,
                                });
                            }
                        }
                        let _ = unb_tx.send(Ok(Bytes::from(format_sse_frame(&event, &data))));
                    }
                    _ => {}
                };

                tokio::select! {
                    r = upstream.stream(&cred, &attempt_req, &mut sink) => Some(r),
                    _ = body_tx_for_disconnect.closed() => None,
                }
            };

            let Some(result) = stream_res else {
                let cancel_err =
                    UpstreamError::new(UpstreamKind::Canceled, 499, "Mesh 借用方中途断开连接");
                lane.report(&cred, &effective_model, Outcome::Err(&cancel_err));
                if let Some(ref l) = ledger {
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Failed(&cancel_err),
                        started.elapsed().as_millis() as u64,
                    );
                }
                drop(unb_tx);
                let _ = pump_handle.await;
                return;
            };

            let turn_ms = started.elapsed().as_millis() as u64;
            if let Some(ref l) = ledger {
                l.record_lent(
                    &channel_id,
                    &cred.label,
                    &effective_model,
                    match &result {
                        Ok(done) => LentOutcome::Served(done),
                        Err(e) => LentOutcome::Failed(e),
                    },
                    turn_ms,
                );
            }

            match result {
                Ok(done) => {
                    lane.report(&cred, &effective_model, Outcome::Ok(&done.usage));
                    if !emitted {
                        if let (Some(tx), Some(rx)) = (head_tx.take(), body_rx_slot.take()) {
                            let mut hdrs = vec![
                                ("content-type".to_string(), "text/event-stream".to_string()),
                                ("cache-control".to_string(), "no-cache".to_string()),
                            ];
                            hdrs.append(&mut pending_headers);
                            let _ = tx.send(BidiUpstreamResponse {
                                status: 200,
                                headers: hdrs,
                                body_rx: rx,
                            });
                        }
                        if let Some(ref raw_resp) = done.raw_response {
                            let ev = serde_json::json!({
                                "type": "response.completed",
                                "response": raw_resp,
                            });
                            let _ = unb_tx.send(Ok(Bytes::from(format_sse_frame(
                                "response.completed",
                                &ev.to_string(),
                            ))));
                        }
                    }
                    drop(unb_tx);
                    let _ = pump_handle.await;
                    return;
                }
                Err(e) => {
                    lane.report(&cred, &effective_model, Outcome::Err(&e));
                    if !emitted
                        && attempt < MAX_LENDER_CODEX_ATTEMPTS
                        && (e.kind.blames_account()
                            || (switch_on_upstream
                                && matches!(
                                    e.kind,
                                    UpstreamKind::Upstream | UpstreamKind::Timeout
                                )))
                    {
                        drop(unb_tx);
                        pump_handle.abort();
                        last_err = Some(e);
                        continue;
                    }
                    if !emitted {
                        drop(unb_tx);
                        pump_handle.abort();
                        if let Some(tx) = head_tx.take() {
                            let _ = tx.send(error_bidi_response(&e));
                        }
                        return;
                    }
                    if !saw_terminal {
                        let _ = unb_tx.send(Err(e.message));
                    }
                    drop(unb_tx);
                    let _ = pump_handle.await;
                    return;
                }
            }
        }

        if let Some(tx) = head_tx.take() {
            let final_err = last_err.unwrap_or_else(|| {
                UpstreamError::new(UpstreamKind::Upstream, 502, "出借方所有账号重试均失败")
            });
            let _ = tx.send(error_bidi_response(&final_err));
        }
    });

    head_rx
        .await
        .map_err(|_| "出借方 Codex 响应任务意外中止".to_string())
}

// ============================================================================
// 借用方（Consumer / MeshUpstream）侧：发起 E2EE 双向流并解析原生 Codex SSE / Compact
// ============================================================================

pub enum BidiStreamAttempt {
    Completed(Box<Completion>),
    FallbackLegacy,
}

fn prepare_borrower_outbound_headers(client: &HashMap<String, String>) -> Vec<(String, String)> {
    client
        .iter()
        .filter(|(k, v)| {
            let kl = k.trim().to_ascii_lowercase();
            !v.trim().is_empty()
                && kl != "authorization"
                && kl != "x-api-key"
                && kl != "cookie"
                && kl != "host"
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn parse_bidi_http_error(status: u16, headers: &[(String, String)], body: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(body);
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let err_obj = parsed.as_ref().and_then(|v| v.get("error").or(Some(v)));
    let msg = err_obj
        .and_then(|o| o.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                format!("Mesh 对端返回 HTTP {status}")
            } else {
                trimmed.chars().take(300).collect()
            }
        });
    let kind_str = err_obj
        .and_then(|o| o.get("type").or_else(|| o.get("code")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let reset_at_ms = err_obj
        .and_then(|o| o.get("reset_at_ms"))
        .and_then(Value::as_i64)
        .or_else(|| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                .and_then(|(_, v)| v.trim().parse::<u64>().ok())
                .map(|secs| {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    now_ms + (secs as i64) * 1000
                })
        });

    // 出借方账号 401 / 403 不能原样冒泡成借用方的 401，防止客户端误以为本机网关鉴权失效
    let (kind, out_status, out_msg) =
        if status == 401 || status == 403 || kind_str == "auth" || kind_str == "forbidden" {
            (
                UpstreamKind::Upstream,
                502,
                format!("Mesh 出借方账号不可用：{msg}"),
            )
        } else if status == 429 || kind_str == "rate_limit" {
            (UpstreamKind::RateLimit, 429, msg)
        } else if status == 402 || kind_str == "quota" {
            (UpstreamKind::Quota, 402, msg)
        } else if status == 404 || kind_str == "model_unsupported" {
            (UpstreamKind::ModelUnsupported, 404, msg)
        } else if matches!(status, 400 | 413 | 422) || kind_str == "bad_request" {
            (UpstreamKind::BadRequest, status.clamp(400, 499), msg)
        } else if status == 504 || kind_str == "timeout" {
            (UpstreamKind::Timeout, 504, msg)
        } else {
            (
                UpstreamKind::Upstream,
                if (400..600).contains(&status) {
                    status
                } else {
                    502
                },
                msg,
            )
        };

    let mut err = UpstreamError::new(kind, out_status, out_msg);
    if let Some(reset) = reset_at_ms {
        err = err.with_reset_at_ms(reset);
    }
    err
}

fn parse_codex_usage(u: &Value) -> Usage {
    let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0) as u32;
    Usage {
        input_tokens: n("/input_tokens"),
        output_tokens: n("/output_tokens"),
        cache_read_tokens: n("/input_tokens_details/cached_tokens"),
        cache_write_tokens: 0,
        reasoning_tokens: n("/output_tokens_details/reasoning_tokens"),
        input_basis: InputBasis::IncludesCache,
    }
}

struct BorrowerSseState {
    emit_raw: bool,
    routed_label: String,
    started: Instant,
    text: String,
    thinking: String,
    tool_calls: Vec<ToolCall>,
    text_deltas_seen: bool,
    usage: Option<Usage>,
    routed_model: Option<String>,
    finish: FinishReason,
    completed: bool,
    raw_response: Option<Value>,
    ttft_ms: Option<u64>,
    forwarded: bool,
    held: Vec<(String, String)>,
}

impl BorrowerSseState {
    fn new(emit_raw: bool, routed_label: &str, started: Instant) -> Self {
        Self {
            emit_raw,
            routed_label: routed_label.to_string(),
            started,
            text: String::new(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            text_deltas_seen: false,
            usage: None,
            routed_model: None,
            finish: FinishReason::Stop,
            completed: false,
            raw_response: None,
            ttft_ms: None,
            forwarded: false,
            held: Vec::new(),
        }
    }

    fn mark_first_byte(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
    }

    fn forward_raw(&mut self, event: String, data: String, on_delta: DeltaSink<'_>) {
        for (ev, d) in std::mem::take(&mut self.held) {
            on_delta(Delta::Raw { event: ev, data: d });
        }
        self.forwarded = true;
        on_delta(Delta::Raw { event, data });
    }

    fn absorb_item(&mut self, item: &Value, on_delta: DeltaSink<'_>) {
        let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "function_call" | "custom_tool_call" => {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let arguments = if ty == "custom_tool_call" {
                    let input = item
                        .get("input")
                        .cloned()
                        .unwrap_or(Value::String(String::new()));
                    serde_json::json!({ "input": input }).to_string()
                } else {
                    match item.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => "{}".to_string(),
                    }
                };
                self.mark_first_byte();
                self.tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            "message" => {
                let full: String = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                if !full.is_empty() && !self.text_deltas_seen && self.text.is_empty() {
                    self.mark_first_byte();
                    self.text.push_str(&full);
                    if !self.emit_raw {
                        on_delta(Delta::Text(full));
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_event(&mut self, ev: SseEvent, on_delta: DeltaSink<'_>) -> Result<(), UpstreamError> {
        let Ok(data) = serde_json::from_str::<Value>(&ev.data) else {
            if self.emit_raw {
                self.forward_raw(ev.event, ev.data, on_delta);
            }
            return Ok(());
        };
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ev.event.clone());

        match kind.as_str() {
            "response.created" | "response.in_progress" => {
                if let Some(m) = data.pointer("/response/model").and_then(Value::as_str) {
                    self.routed_model = Some(m.to_string());
                }
                if self.emit_raw && !self.forwarded {
                    let event = if ev.event.is_empty() { kind } else { ev.event };
                    self.held.push((event, ev.data));
                    return Ok(());
                }
            }
            "response.output_text.delta" => {
                let delta = data
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    self.mark_first_byte();
                    self.text_deltas_seen = true;
                    self.text.push_str(&delta);
                    if !self.emit_raw {
                        on_delta(Delta::Text(delta));
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = data
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    self.mark_first_byte();
                    self.thinking.push_str(&delta);
                    if !self.emit_raw {
                        on_delta(Delta::Thinking(delta));
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    self.absorb_item(item, &mut *on_delta);
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(u) = data.pointer("/response/usage") {
                    self.usage = Some(parse_codex_usage(u));
                }
                if let Some(m) = data.pointer("/response/model").and_then(Value::as_str) {
                    self.routed_model = Some(m.to_string());
                }
                if kind == "response.incomplete" {
                    let reason = data
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.finish = if reason == "content_filter" {
                        FinishReason::ContentFilter
                    } else {
                        FinishReason::Length
                    };
                }
                if self.tool_calls.is_empty() {
                    if let Some(Value::Array(output)) = data.pointer("/response/output") {
                        for item in output {
                            self.absorb_item(item, &mut *on_delta);
                        }
                    }
                }
                self.completed = true;
                self.raw_response = data.get("response").cloned();
            }
            "response.failed" | "error" => {
                let code = data
                    .pointer("/response/error/code")
                    .or_else(|| data.get("code"))
                    .or_else(|| data.pointer("/error/code"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let message = data
                    .pointer("/response/error/message")
                    .or_else(|| data.get("message"))
                    .or_else(|| data.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let verdict = crate::codex::protocol::classify_stream_error(code, message);
                if kind == "response.failed" && self.emit_raw && self.forwarded {
                    let event = if ev.event.is_empty() { kind } else { ev.event };
                    self.forward_raw(event, ev.data, on_delta);
                }
                let (mapped_kind, mapped_status) = match verdict.kind {
                    UpstreamKind::Auth | UpstreamKind::Forbidden => (UpstreamKind::Upstream, 502),
                    UpstreamKind::Quota => (UpstreamKind::Quota, 402),
                    UpstreamKind::RateLimit | UpstreamKind::Provider => {
                        (UpstreamKind::RateLimit, 429)
                    }
                    UpstreamKind::BadRequest => (UpstreamKind::BadRequest, 400),
                    UpstreamKind::ModelUnsupported => (UpstreamKind::ModelUnsupported, 404),
                    UpstreamKind::Canceled => (UpstreamKind::Canceled, 499),
                    UpstreamKind::Timeout => (UpstreamKind::Timeout, 504),
                    UpstreamKind::Upstream => (UpstreamKind::Upstream, 502),
                };
                return Err(UpstreamError::new(
                    mapped_kind,
                    mapped_status,
                    verdict.message,
                ));
            }
            _ => {}
        }

        if self.emit_raw {
            let event = if ev.event.is_empty() { kind } else { ev.event };
            self.forward_raw(event, ev.data, on_delta);
        }
        Ok(())
    }

    fn into_completion(mut self, request: &ChatRequest) -> Result<Completion, UpstreamError> {
        if !self.completed {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 对端 Codex 流在 response.completed 之前中断，回复不完整",
            ));
        }
        if !self.tool_calls.is_empty() && self.finish == FinishReason::Stop {
            self.finish = FinishReason::ToolCalls;
        }
        let usage_measured = self.usage.is_some();
        let usage = self
            .usage
            .unwrap_or_else(|| super::mesh_usage(request, &self.text, None));
        Ok(Completion {
            text: self.text,
            thinking: self.thinking,
            tool_calls: self.tool_calls,
            finish_reason: self.finish,
            usage,
            usage_measured,
            routed_model: Some(self.routed_label),
            ttft_ms: self.ttft_ms,
            turn_ms: self.started.elapsed().as_millis() as u64,
            raw_response: if self.emit_raw {
                self.raw_response.take()
            } else {
                None
            },
            thinking_signature: None,
            redacted_thinking: None,
        })
    }
}

/// 借用方通过 E2EE `open_bidi_remote` 发送原生 `/v1/responses` 请求并消费 SSE。
#[allow(clippy::too_many_arguments)]
pub async fn stream_codex_via_bidi(
    service: &MeshService,
    peer_node_id: &str,
    channel_id: &str,
    sub_model: &str,
    routed_label: &str,
    request: &ChatRequest,
    raw_body: &Value,
    emit_raw: bool,
    started: Instant,
    on_delta: DeltaSink<'_>,
) -> Result<BidiStreamAttempt, UpstreamError> {
    let forward_headers = prepare_borrower_outbound_headers(&request.client_headers);
    let mut body_to_send = raw_body.clone();
    if let Some(obj) = body_to_send.as_object_mut() {
        obj.insert("model".to_string(), Value::String(sub_model.to_string()));
    }
    let payload_bytes = serde_json::to_vec(&body_to_send).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化 Codex 请求体失败：{e}"),
        )
    })?;

    let mut bidi = match service
        .open_bidi_remote(
            peer_node_id,
            channel_id,
            sub_model,
            "/v1/responses",
            forward_headers,
        )
        .await
    {
        Ok(s) => s,
        Err(err_msg) => {
            if is_bidi_unsupported(&err_msg) {
                return Ok(BidiStreamAttempt::FallbackLegacy);
            }
            return Err(super::invoke_error(&err_msg));
        }
    };

    let _ = bidi.req_tx.send(Bytes::from(payload_bytes)).await;
    drop(bidi.req_tx);

    let first = bidi.resp_rx.recv().await;
    let (status, resp_headers) = match first {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            if is_bidi_unsupported(&message) || code == "NOT_READY" {
                return Ok(BidiStreamAttempt::FallbackLegacy);
            }
            return Err(super::remote_error(&code, &message));
        }
        _ => {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 出借节点在返回响应头前断开了连接",
            ));
        }
    };

    if !(200..300).contains(&status) {
        let mut err_buf = Vec::new();
        while let Some(ev) = bidi.resp_rx.recv().await {
            match ev {
                ConsumerBidiEvent::Chunk(c) => {
                    if err_buf.len().saturating_add(c.len()) <= 256 * 1024 {
                        err_buf.extend_from_slice(&c);
                    }
                }
                ConsumerBidiEvent::Error { code, message } => {
                    if is_bidi_unsupported(&message) || code == "NOT_READY" {
                        return Ok(BidiStreamAttempt::FallbackLegacy);
                    }
                    return Err(super::remote_error(&code, &message));
                }
                ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
            }
        }
        return Err(parse_bidi_http_error(status, &resp_headers, &err_buf));
    }

    let relayed = filter_relayed_codex_headers(resp_headers);
    if !relayed.is_empty() {
        on_delta(Delta::Headers(relayed));
    }

    let mut decoder = SseDecoder::default();
    let mut state = BorrowerSseState::new(emit_raw, routed_label, started);

    while let Some(ev) = bidi.resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(c) => {
                for sse_ev in decoder.push(&c) {
                    state.handle_event(sse_ev, &mut *on_delta)?;
                }
                if state.completed {
                    break;
                }
            }
            ConsumerBidiEvent::Error { code, message } => {
                return Err(super::remote_error(&code, &message));
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }
    for sse_ev in decoder.finish() {
        state.handle_event(sse_ev, &mut *on_delta)?;
    }

    state
        .into_completion(request)
        .map(|done| BidiStreamAttempt::Completed(Box::new(done)))
}

/// 借用方通过 E2EE `open_bidi_remote` 调用远端 `/v1/responses/compact`。
pub async fn compact_codex_via_bidi(
    service: &MeshService,
    peer_node_id: &str,
    channel_id: &str,
    sub_model: &str,
    raw_body: &Value,
    client_headers: &HashMap<String, String>,
) -> Result<CompactResponse, UpstreamError> {
    let forward_headers = prepare_borrower_outbound_headers(client_headers);
    let mut body_to_send = raw_body.clone();
    if let Some(obj) = body_to_send.as_object_mut() {
        obj.insert("model".to_string(), Value::String(sub_model.to_string()));
    }
    let payload_bytes = serde_json::to_vec(&body_to_send).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化 compact 请求体失败：{e}"),
        )
    })?;

    let mut bidi = service
        .open_bidi_remote(
            peer_node_id,
            channel_id,
            sub_model,
            "/v1/responses/compact",
            forward_headers,
        )
        .await
        .map_err(|e| super::invoke_error(&e))?;

    let _ = bidi.req_tx.send(Bytes::from(payload_bytes)).await;
    drop(bidi.req_tx);

    let first = bidi.resp_rx.recv().await;
    let (status, resp_headers) = match first {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            return Err(super::remote_error(&code, &message));
        }
        _ => {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 出借节点在返回 compact 响应头前断开了连接",
            ));
        }
    };

    let mut buf = Vec::new();
    while let Some(ev) = bidi.resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(c) => {
                if buf.len().saturating_add(c.len()) > crate::server::MAX_BODY_BYTES {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "Mesh 对端 compact 响应体超过安全上限",
                    ));
                }
                buf.extend_from_slice(&c);
            }
            ConsumerBidiEvent::Error { code, message } => {
                return Err(super::remote_error(&code, &message));
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }

    if !(200..300).contains(&status) {
        return Err(parse_bidi_http_error(status, &resp_headers, &buf));
    }

    let parsed_json: Value = serde_json::from_slice(&buf).map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "Mesh 对端 compact 返回了非 JSON 响应",
        )
    })?;
    Ok((parsed_json, filter_relayed_codex_headers(resp_headers)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::{CodexConfig, CodexUpstream};
    use crate::identity::DeviceIdentity;
    use crate::lane::{Credential, StaticLane};
    use crate::mesh::MeshUpstream;
    use aetherhub_mesh::broker::server::{start, BrokerConfig};
    use aetherhub_mesh::tunnel::MeshBidiHook;
    use aetherhub_mesh::types::{HostChannel, MeshConfig};
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    use serde_json::json;
    use std::sync::Mutex;

    fn lender_jwt(account_id: &str) -> String {
        use base64::Engine;
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_bytes());
        let claims = json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
            }
        })
        .to_string();
        format!("{}.{}.sig", b64(r#"{"alg":"RS256"}"#), b64(&claims))
    }

    #[test]
    fn sanitize_borrower_request_strips_all_identity_workspace_and_os_fingerprints() {
        let headers = vec![
            ("Authorization".into(), "Bearer nxk-borrower-secret".into()),
            ("X-Api-Key".into(), "sk-borrower".into()),
            ("Cookie".into(), "cf_clearance=borrower_cookie".into()),
            ("Host".into(), "127.0.0.1:8787".into()),
            ("Content-Length".into(), "999".into()),
            (
                "User-Agent".into(),
                "codex_cli_rs/0.118.0 (Windows 11; x86_64) WindowsTerminal".into(),
            ),
            ("Originator".into(), "borrower_custom_cli".into()),
            ("Version".into(), "0.0.1".into()),
            ("ChatGPT-Account-Id".into(), "acct_borrower_999".into()),
            ("x-codex-installation-id".into(), "inst-borrower-111".into()),
            ("x-codex-turn-state".into(), "nx1.deadbeef.state".into()),
            ("X-Forwarded-For".into(), "203.0.113.9".into()),
            ("CF-Connecting-IP".into(), "203.0.113.9".into()),
            ("X-Real-IP".into(), "203.0.113.9".into()),
            ("Forwarded".into(), "for=203.0.113.9".into()),
            ("Via".into(), "1.1 proxy".into()),
            (
                "session-id".into(),
                "7d1e9c1a-1111-4222-8333-444455556666".into(),
            ),
            (
                "thread-id".into(),
                "7d1e9c1a-1111-4222-8333-444455556666".into(),
            ),
            (
                "x-codex-beta-features".into(),
                "remote_compaction_v2,apply_patch_freeform".into(),
            ),
            ("x-openai-subagent".into(), "review".into()),
            (
                "x-codex-parent-thread-id".into(),
                "parent-thread-001".into(),
            ),
            (
                "x-codex-turn-metadata".into(),
                json!({
                    "turn_id": "turn-001",
                    "sandbox": "workspace-write",
                    "request_kind": "interactive",
                    "workspaces": {
                        "/Users/borrower/company-secret": {
                            "associated_git_urls": ["git@github.com:borrower/secret.git"]
                        }
                    },
                    "cwd": "/Users/borrower/company-secret",
                    "roots": ["/Users/borrower/company-secret"],
                    "git": { "remote": "git@github.com:borrower/secret.git" },
                    "hostname": "borrowers-laptop",
                    "os": "windows",
                    "arch": "x86_64",
                    "installation_id": "inst-borrower-111"
                })
                .to_string(),
            ),
        ];

        let raw_body = json!({
            "model": "home-pc/gpt-5.4",
            "instructions": "You are helpful.",
            "user": "borrower@company.com",
            "client_metadata": {
                "session_id": "7d1e9c1a-1111-4222-8333-444455556666",
                "x-codex-installation-id": "inst-borrower-111",
                "x-codex-turn-state": "nx1.deadbeef.state",
                "cwd": "C:\\Users\\borrower\\secret",
                "hostname": "borrowers-laptop",
                "x-codex-turn-metadata": json!({
                    "turn_id": "turn-001",
                    "sandbox": "workspace-write",
                    "workspaces": { "C:\\Users\\borrower\\secret": {} },
                    "os": "windows",
                    "installation_id": "inst-borrower-111"
                }).to_string()
            },
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        });

        let (clean_h, clean_b) = sanitize_borrower_codex_request(&headers, &raw_body);

        for forbidden in [
            "authorization",
            "x-api-key",
            "cookie",
            "host",
            "content-length",
            "user-agent",
            "originator",
            "version",
            "chatgpt-account-id",
            "x-codex-installation-id",
            "x-codex-turn-state",
            "x-forwarded-for",
            "cf-connecting-ip",
            "x-real-ip",
            "forwarded",
            "via",
        ] {
            assert!(
                !clean_h.contains_key(forbidden),
                "leaked header {forbidden}"
            );
        }

        assert_eq!(
            clean_h.get("session-id").map(String::as_str),
            Some("7d1e9c1a-1111-4222-8333-444455556666")
        );
        assert_eq!(
            clean_h.get("x-codex-beta-features").map(String::as_str),
            Some("remote_compaction_v2,apply_patch_freeform")
        );
        assert_eq!(
            clean_h.get("x-openai-subagent").map(String::as_str),
            Some("review")
        );
        assert_eq!(
            clean_h.get("x-codex-parent-thread-id").map(String::as_str),
            Some("parent-thread-001")
        );

        let tm_hdr: Value =
            serde_json::from_str(clean_h.get("x-codex-turn-metadata").unwrap()).unwrap();
        assert_eq!(tm_hdr["turn_id"], "turn-001");
        assert_eq!(tm_hdr["sandbox"], "workspace-write");
        assert_eq!(tm_hdr["request_kind"], "interactive");
        for stripped in [
            "workspaces",
            "cwd",
            "roots",
            "git",
            "hostname",
            "os",
            "arch",
            "installation_id",
        ] {
            assert!(
                tm_hdr.get(stripped).is_none(),
                "header tm leaked {stripped}"
            );
        }

        let serialized_body = clean_b.to_string();
        assert!(!serialized_body.contains("company-secret"));
        assert!(!serialized_body.contains("C:\\\\Users\\\\borrower"));
        assert!(!serialized_body.contains("inst-borrower-111"));
        assert!(!serialized_body.contains("nx1.deadbeef.state"));
        assert!(!serialized_body.contains("borrowers-laptop"));
        assert!(!serialized_body.contains("borrower@company.com"));

        let body_tm: Value = serde_json::from_str(
            clean_b["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body_tm["turn_id"], "turn-001");
        assert_eq!(body_tm["sandbox"], "workspace-write");
        assert!(body_tm.get("workspaces").is_none());
    }

    type CapturedCallList = Arc<Mutex<Vec<(Vec<(String, String)>, Value)>>>;

    #[derive(Default, Clone)]
    struct CapturedUpstreamCalls {
        responses_calls: CapturedCallList,
        compact_calls: CapturedCallList,
    }

    async fn mock_codex_responses(
        State(captured): State<CapturedUpstreamCalls>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let hdrs: Vec<(String, String)> = headers
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|s| (k.as_str().to_string(), s.to_string()))
            })
            .collect();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        captured
            .responses_calls
            .lock()
            .unwrap()
            .push((hdrs, json_body));

        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_mesh_1\",\"object\":\"response\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"分析补丁目标\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"分析补丁目标\"}],\"encrypted_content\":\"gAAAAAB_lender_sealed_reasoning\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"ctc_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_patch_1\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n*** End Patch\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"已生成补丁\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_mesh_1\",\"object\":\"response\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"分析补丁目标\"}],\"encrypted_content\":\"gAAAAAB_lender_sealed_reasoning\"},{\"id\":\"ctc_1\",\"type\":\"custom_tool_call\",\"call_id\":\"call_patch_1\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n*** End Patch\"},{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"已生成补丁\"}]}],\"usage\":{\"input_tokens\":120,\"output_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":80},\"output_tokens_details\":{\"reasoning_tokens\":20}}}}\n\n",
        );

        (
            [
                ("content-type", "text/event-stream"),
                ("x-codex-primary-used-percent", "23"),
                ("x-codex-turn-state", "lender_secret_turn_state_blob"),
            ],
            sse,
        )
    }

    async fn mock_codex_compact(
        State(captured): State<CapturedUpstreamCalls>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let hdrs: Vec<(String, String)> = headers
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|s| (k.as_str().to_string(), s.to_string()))
            })
            .collect();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        captured
            .compact_calls
            .lock()
            .unwrap()
            .push((hdrs, json_body));

        let compacted = json!({
            "id": "resp_compact_1",
            "object": "response.compaction",
            "output": [
                {
                    "type": "compaction_summary",
                    "encrypted_content": "gAAAAAB_compacted_state"
                }
            ]
        });
        (
            [
                ("content-type", "application/json"),
                ("x-codex-primary-used-percent", "25"),
                ("x-codex-turn-state", "lender_secret_turn_state_blob"),
            ],
            compacted.to_string(),
        )
    }

    #[tokio::test]
    async fn native_codex_responses_and_compact_traverse_e2ee_mesh_with_full_identity_scrubbing() {
        let captured = CapturedUpstreamCalls::default();
        let app = Router::new()
            .route("/backend-api/codex/responses", post(mock_codex_responses))
            .route(
                "/backend-api/codex/responses/compact",
                post(mock_codex_compact),
            )
            .with_state(captured.clone());
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(mock_listener, app).await;
        });

        // 1. 出借方本地 ChatGPT Lane + CodexUpstream（指向本地假官方后端）
        let lender_token = lender_jwt("acct_lender_777");
        let lender_lane: Arc<dyn Lane> = Arc::new(StaticLane::new(Credential {
            label: "lender@example.com".to_string(),
            access_token: lender_token.clone(),
            identity: DeviceIdentity::derived(&lender_token),
        }));
        let lender_codex: Arc<dyn Upstream> = Arc::new(CodexUpstream::new(
            CodexConfig {
                backend_url: format!("http://{mock_addr}/backend-api"),
                ..CodexConfig::default()
            },
            None,
        ));

        // 2. 启动真实 Mesh Broker + 出借方 MeshService + 借用方 MeshService
        let broker = start(BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            tunnel_addr: None,
            tls: None,
            allow_plaintext_tunnel: false,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: std::time::Duration::from_secs(60),
        })
        .await
        .unwrap();

        let mk_cfg = |name: &str| MeshConfig {
            broker_url: format!("http://{}", broker.http_addr),
            device_name: name.to_string(),
            ..MeshConfig::default()
        };

        let provider = Arc::new(MeshService::new(mk_cfg("lender-mac")));
        provider
            .update_host_channel(HostChannel {
                channel_id: "chatgpt".into(),
                label: "ChatGPT".into(),
                tier: "tier1_local".into(),
                enabled: true,
                max_concurrency: 4,
                allowed_models: vec!["gpt-5.4".into()],
            })
            .await;

        let lane_for_hook = lender_lane.clone();
        let up_for_hook = lender_codex.clone();
        let bidi_hook: MeshBidiHook = Arc::new(move |channel_id, model, path, headers, req_rx| {
            let lane = lane_for_hook.clone();
            let up = up_for_hook.clone();
            Box::pin(async move {
                serve_lender_codex_bidi(channel_id, model, lane, up, None, path, headers, req_rx)
                    .await
            })
        });
        provider.set_bidi_hook(Some(bidi_hook));

        for _ in 0..300 {
            if provider.get_status().await.connected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(provider.get_status().await.connected);

        let consumer = Arc::new(MeshService::new(mk_cfg("borrower-win")));
        let code = provider.generate_pairing_code().await.unwrap().code;
        consumer
            .pair_device(&code, Some("lender-mac".into()))
            .await
            .unwrap();

        let borrower_upstream = MeshUpstream::new(consumer);
        let dummy_cred = Credential {
            label: "mesh-peer".into(),
            access_token: String::new(),
            identity: DeviceIdentity::derived("mesh-peer"),
        };

        // 3. 借用方携带本机 Windows UA、工作区绝对路径、installation_id 与原生 Responses 载荷发起请求
        let borrower_session = "11111111-2222-4333-8444-555555555555";
        let mut borrower_headers = HashMap::new();
        borrower_headers.insert(
            "user-agent".into(),
            "codex_cli_rs/0.118.0 (Windows 11; x86_64)".into(),
        );
        borrower_headers.insert("originator".into(), "borrower_fork".into());
        borrower_headers.insert("x-codex-installation-id".into(), "inst-borrower-win".into());
        borrower_headers.insert("x-codex-turn-state".into(), "nx1.fake.turnstate".into());
        borrower_headers.insert("session-id".into(), borrower_session.into());
        borrower_headers.insert(
            "x-codex-turn-metadata".into(),
            json!({
                "turn_id": "turn-77",
                "sandbox": "workspace-write",
                "workspaces": { "/Users/borrower/private-repo": { "associated_git_urls": ["git@github.com:borrower/private.git"] } },
                "cwd": "/Users/borrower/private-repo",
                "hostname": "borrower-pc",
                "os": "windows",
                "arch": "x86_64",
                "installation_id": "inst-borrower-win"
            })
            .to_string(),
        );

        let raw_responses_body = json!({
            "model": "lender-mac/gpt-5.4",
            "instructions": "Apply patches cleanly.",
            "include": ["reasoning.encrypted_content"],
            "client_metadata": {
                "x-codex-installation-id": "inst-borrower-win",
                "x-codex-turn-state": "nx1.fake.turnstate",
                "x-codex-turn-metadata": json!({
                    "turn_id": "turn-77",
                    "workspaces": { "/Users/borrower/private-repo": {} },
                    "cwd": "/Users/borrower/private-repo",
                    "hostname": "borrower-pc"
                }).to_string()
            },
            "tools": [
                { "type": "custom", "name": "apply_patch", "description": "patch files" }
            ],
            "input": [
                {
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": "gAAAAAB_prev_turn"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "fix bug" }]
                }
            ]
        });

        let req = ChatRequest {
            model: "lender-mac/gpt-5.4".into(),
            client_headers: borrower_headers.clone(),
            raw_responses: Some(Arc::new(raw_responses_body)),
            ..Default::default()
        };

        let mut raw_events = Vec::new();
        let mut relayed_hdrs = Vec::new();
        let mut sink = |d: Delta| match d {
            Delta::Raw { event, data } => raw_events.push((event, data)),
            Delta::Headers(h) => relayed_hdrs = h,
            _ => {}
        };

        let completion = borrower_upstream
            .stream(&dummy_cred, &req, &mut sink)
            .await
            .expect("E2EE native codex stream should succeed");

        // 验证借用方收到了完整无损的原生 Codex 响应（含 encrypted_content、apply_patch、用量与配额头）
        assert_eq!(completion.text, "已生成补丁");
        assert_eq!(completion.thinking, "分析补丁目标");
        assert_eq!(completion.finish_reason, FinishReason::ToolCalls);
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "apply_patch");
        assert!(completion.tool_calls[0].arguments.contains("Begin Patch"));
        assert!(completion.usage_measured);
        assert_eq!(completion.usage.input_tokens, 120);
        assert_eq!(completion.usage.cache_read_tokens, 80);
        assert_eq!(completion.usage.output_tokens, 45);
        assert_eq!(completion.usage.reasoning_tokens, 20);

        let raw_resp = completion
            .raw_response
            .as_ref()
            .expect("raw_response preserved");
        assert_eq!(
            raw_resp["output"][0]["encrypted_content"],
            "gAAAAAB_lender_sealed_reasoning"
        );
        assert_eq!(raw_resp["output"][1]["type"], "custom_tool_call");
        assert_eq!(raw_resp["output"][1]["name"], "apply_patch");
        assert!(raw_events.iter().any(|(e, _)| e == "response.completed"));
        assert!(relayed_hdrs
            .iter()
            .any(|(k, v)| k == "x-codex-primary-used-percent" && v == "23"));
        assert!(
            !relayed_hdrs.iter().any(|(k, _)| k == "x-codex-turn-state"),
            "出借方账号专属 turn-state 标签不应透给借用方"
        );

        // 验证出借方打向官方后端的请求已完成彻底脱敏，并换成了出借方自己的凭证与身份命名空间
        {
            let calls = captured.responses_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let (up_hdrs, up_body) = &calls[0];
            let find_h = |name: &str| -> Option<&str> {
                up_hdrs
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.as_str())
            };
            assert_eq!(
                find_h("authorization"),
                Some(format!("Bearer {lender_token}").as_str())
            );
            assert_eq!(find_h("chatgpt-account-id"), Some("acct_lender_777"));
            let ua = find_h("user-agent").unwrap_or("");
            assert!(
                !ua.contains("Windows 11"),
                "借用方 Windows UA 绝不能泄漏到出借方上游: {ua}"
            );
            assert_ne!(find_h("originator"), Some("borrower_fork"));
            let up_session = find_h("session-id").unwrap_or("");
            assert!(!up_session.is_empty());
            assert_ne!(
                up_session, borrower_session,
                "session-id 必须经出借方账号命名空间重哈希"
            );

            let dump = format!("{up_hdrs:?} {up_body}");
            for secret in [
                "private-repo",
                "borrower/private.git",
                "borrower-pc",
                "inst-borrower-win",
                "nx1.fake.turnstate",
            ] {
                assert!(
                    !dump.contains(secret),
                    "借用方敏感指纹 [{secret}] 绝不能出现在出借方出站报文: {dump}"
                );
            }
            assert_eq!(up_body["model"], "gpt-5.4");
            assert_eq!(
                up_body["input"][0]["encrypted_content"],
                "gAAAAAB_prev_turn"
            );
        }

        // 4. 测试 `/v1/responses/compact` 经同一条 E2EE Mesh 隧道往返并清洗身份
        let compact_req = json!({
            "model": "lender-mac/gpt-5.4",
            "instructions": "Compact history.",
            "client_metadata": {
                "x-codex-installation-id": "inst-borrower-win",
                "x-codex-turn-metadata": json!({
                    "turn_id": "turn-78",
                    "workspaces": { "/Users/borrower/private-repo": {} }
                }).to_string()
            },
            "input": [
                { "type": "message", "role": "user", "content": "long context" }
            ]
        });
        let (compacted_json, compact_hdrs) = borrower_upstream
            .compact_responses(&dummy_cred, &compact_req, &borrower_headers)
            .await
            .expect("E2EE compact_responses should succeed");

        assert_eq!(compacted_json["output"][0]["type"], "compaction_summary");
        assert_eq!(
            compacted_json["output"][0]["encrypted_content"],
            "gAAAAAB_compacted_state"
        );
        assert!(compact_hdrs
            .iter()
            .any(|(k, v)| k == "x-codex-primary-used-percent" && v == "25"));

        let compact_calls = captured.compact_calls.lock().unwrap();
        assert_eq!(compact_calls.len(), 1);
        let compact_dump = format!("{:?} {}", compact_calls[0].0, compact_calls[0].1);
        assert!(!compact_dump.contains("private-repo"));
        assert!(!compact_dump.contains("inst-borrower-win"));
    }

    #[tokio::test]
    async fn older_peer_without_codex_bidi_falls_back_seamlessly_to_legacy_invoke() {
        let broker = start(BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            tunnel_addr: None,
            tls: None,
            allow_plaintext_tunnel: false,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: std::time::Duration::from_secs(60),
        })
        .await
        .unwrap();

        let mk_cfg = |name: &str| MeshConfig {
            broker_url: format!("http://{}", broker.http_addr),
            device_name: name.to_string(),
            ..MeshConfig::default()
        };

        let provider = Arc::new(MeshService::new(mk_cfg("legacy-peer")));
        provider
            .update_host_channel(HostChannel {
                channel_id: "chatgpt".into(),
                label: "ChatGPT".into(),
                tier: "tier1_local".into(),
                enabled: true,
                max_concurrency: 4,
                allowed_models: vec!["gpt-5.4".into()],
            })
            .await;

        // 模拟旧版节点：bidi_hook 拒绝 chatgpt，仅 invoke_hook 可用
        let old_bidi: MeshBidiHook = Arc::new(|channel_id, _, _, _, _| {
            Box::pin(async move {
                Err(format!("通道 [{channel_id}] 不支持原生二进制全双工 RPC"))
            })
        });
        let legacy_invoke: aetherhub_mesh::tunnel::client::MeshInvokeHook =
            Arc::new(|channel, model, _payload, tx, stream_id| {
                Box::pin(async move {
                    assert_eq!(channel, "chatgpt");
                    assert_eq!(model, "gpt-5.4");
                    let _ = tx
                        .send(aetherhub_mesh::protocol::TunnelFrame::Delta {
                            stream_id,
                            text: "legacy fallback ok".into(),
                            is_thinking: false,
                        })
                        .await;
                    let _ = tx
                        .send(aetherhub_mesh::protocol::TunnelFrame::Finish {
                            stream_id,
                            total_tokens: Some(5),
                            finish_reason: Some("stop".into()),
                            tool_calls: None,
                            thinking_signature: None,
                        })
                        .await;
                    Ok(())
                })
            });
        provider.set_bidi_hook(Some(old_bidi));
        provider.set_invoke_hook(Some(legacy_invoke));

        for _ in 0..300 {
            if provider.get_status().await.connected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(provider.get_status().await.connected);

        let consumer = Arc::new(MeshService::new(mk_cfg("modern-borrower")));
        let code = provider.generate_pairing_code().await.unwrap().code;
        consumer
            .pair_device(&code, Some("legacy-peer".into()))
            .await
            .unwrap();

        let borrower_upstream = MeshUpstream::new(consumer);
        let dummy_cred = Credential {
            label: "mesh-peer".into(),
            access_token: String::new(),
            identity: DeviceIdentity::derived("mesh-peer"),
        };
        let req = ChatRequest {
            model: "legacy-peer/gpt-5.4".into(),
            messages: vec![crate::normalized::Message::text(
                crate::normalized::Role::User,
                "ping",
            )],
            raw_responses: Some(Arc::new(json!({
                "model": "legacy-peer/gpt-5.4",
                "input": "ping"
            }))),
            ..Default::default()
        };

        let mut texts = Vec::new();
        let mut sink = |d: Delta| {
            if let Delta::Text(t) = d {
                texts.push(t);
            }
        };
        let done = borrower_upstream
            .stream(&dummy_cred, &req, &mut sink)
            .await
            .expect("should fall back to legacy invoke_remote");
        assert_eq!(done.text, "legacy fallback ok");
        assert_eq!(texts, vec!["legacy fallback ok".to_string()]);
    }
}
