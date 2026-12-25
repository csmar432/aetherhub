//! 供应商的出站：按它的方言发请求，把回来的东西收成增量。
//!
//! 两条路：
//!
//! - **原样转发**：客户端和供应商讲同一种方言（Claude Code → Anthropic 格式的供应商、
//!   OpenCode → OpenAI Chat 的供应商）。请求体原封不动只换模型名，回来的 SSE 一帧不改地写回去。
//!   中间表示装不下的东西——`cache_control`、带签名的 thinking 块、`anthropic-beta` 头——
//!   只有这样才不丢；丢了就是缓存不命中、多轮思考 400。
//! - **翻译**：方言不一样（Claude Code → 只讲 Chat 的国产中转）。入站层已经收成
//!   [`ChatRequest`]，这里按供应商的方言写回去，流式增量收成 [`Delta`]。

use crate::error::{UpstreamError, UpstreamKind};
use crate::inbound::Dialect;
use crate::normalized::{
    is_valid_anthropic_signature, ChatRequest, Completion, Delta, FinishReason, ImageInput,
    InputBasis, Message, RawInbound, Role, Sampling, ToolCall, ToolChoice, ToolDef, ToolResult,
    Usage,
};
use crate::sse::SseDecoder;
use aetherhub_claude::fingerprint::{self, ToolMap};
use aetherhub_claude::transport;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, Endpoint};
use aetherhub_store::SecretStore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Claude 订阅号（OAuth / setup-token）出站时要按官方 CLI 补指纹。
#[derive(Debug, Clone)]
pub struct ClaudeOauthTune {
    pub account_ref: String,
    pub native: bool,
    pub requested_betas: Vec<String>,
    pub wants_1m: bool,
    pub pinned_device_id: Option<String>,
}

/// 这一次打哪家、用哪个模型。`api_key` 是秘密，不进 Debug。
pub struct Target {
    pub name: String,
    /// 可选供应商数据库 ID（用于轮换令牌与 `Set-Cookie` 原子写回 SQLite）。
    pub provider_id: Option<String>,
    /// 可选持久化密文库引用（测试/临时探针无 DB 行时为 `None`）。
    pub secrets: Option<Arc<dyn SecretStore>>,
    /// 可选账号级代理作用域键（如 `workbuddy:{id}` / `doubao:{id}` / `provider:{id}` / `claude:{label}`）。
    pub scope_key: Option<String>,
    pub base_url: String,
    pub api_key: String,
    pub format: ApiFormat,
    pub auth: AuthField,
    /// 发给上游的模型名（已去掉 `provider/` 前缀和 `[1m]`）。
    pub upstream_model: String,
    /// 协议头。OAuth 号要带 `anthropic-beta: oauth-2025-04-20`，和客户端自己的 beta 合并。
    pub extra_headers: Vec<(String, String)>,
    /// 只有 Claude 订阅通道填。供应商通道保持 `None`，请求体不动。
    pub claude_oauth: Option<ClaudeOauthTune>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("format", &self.format)
            .field("upstream_model", &self.upstream_model)
            .field("claude_oauth", &self.claude_oauth)
            .finish()
    }
}

/// 供应商方言对应的入站方言。两边一致才原样转发。
pub fn dialect_of(format: ApiFormat) -> Dialect {
    match format {
        ApiFormat::Anthropic => Dialect::AnthropicMessages,
        ApiFormat::OpenaiChat
        | ApiFormat::Workbuddy
        | ApiFormat::Codearts
        | ApiFormat::Doubao
        | ApiFormat::Copilot
        | ApiFormat::Loomy
        | ApiFormat::Quwork
        | ApiFormat::Raccoon
        | ApiFormat::Kimicode
        | ApiFormat::Trae
        | ApiFormat::Catpaw
        | ApiFormat::AmazonQuick
        | ApiFormat::QwenCode
        | ApiFormat::Iflow
        | ApiFormat::BailianCoding
        | ApiFormat::OpencodeZen => Dialect::OpenAiChat,
        ApiFormat::OpenaiResponses => Dialect::OpenAiResponses,
    }
}

fn uses_native_executor(format: ApiFormat) -> bool {
    matches!(
        format,
        ApiFormat::Trae | ApiFormat::Catpaw | ApiFormat::AmazonQuick
    )
}

fn forbids_passthrough(target: &Target) -> bool {
    matches!(
        target.format,
        ApiFormat::Doubao | ApiFormat::Trae | ApiFormat::Catpaw | ApiFormat::AmazonQuick
    ) || (target.format == ApiFormat::Codearts
        && super::codearts::force_stream_required(&target.upstream_model))
}

fn sanitize_provider_body(target: &Target, body: &mut Value) {
    match target.format {
        ApiFormat::Workbuddy => {
            let is_global = super::workbuddy::is_intl_realm_hint(Some(&target.base_url));
            super::workbuddy::sanitize_chat_body(body, is_global);
        }
        ApiFormat::Loomy => super::loomy::sanitize_chat_body(body),
        ApiFormat::Quwork => super::quwork::sanitize_chat_body(&target.upstream_model, body),
        ApiFormat::Raccoon => super::raccoon::sanitize_chat_body(&target.upstream_model, body),
        ApiFormat::Kimicode => super::kimicode::sanitize_chat_body(body),
        ApiFormat::Codearts => super::codearts::sanitize_chat_body(body),
        _ => {}
    }
}

fn doubao_conv_scope(target: &Target) -> &str {
    target
        .scope_key
        .as_deref()
        .or(target.provider_id.as_deref())
        .unwrap_or(target.name.as_str())
}

fn clear_doubao_conv_if_stale_error(target: &Target, text: &str, error_code: Option<i64>) {
    if target.format != ApiFormat::Doubao {
        return;
    }
    let is_stale = matches!(error_code, Some(710020202 | 712017001))
        || text.contains("710020202")
        || text.contains("712017001");
    if is_stale {
        let scope = doubao_conv_scope(target);
        let model_key = super::doubao::resolve_model_key(&target.upstream_model);
        super::doubao::clear_conversation_id(scope, &model_key);
    }
}

fn classify_provider_error(target: &Target, status: u16, text: &str) -> Option<UpstreamError> {
    if target.format == ApiFormat::Doubao {
        clear_doubao_conv_if_stale_error(target, text, None);
    }
    match target.format {
        ApiFormat::Workbuddy => {
            super::workbuddy::classify_workbuddy_error(&target.name, status, text)
        }
        ApiFormat::Doubao => super::doubao::classify_doubao_error(&target.name, status, text),
        ApiFormat::Copilot => super::copilot::classify_copilot_error_with_token(
            &target.name,
            &target.api_key,
            status,
            text,
        ),
        ApiFormat::Loomy => super::loomy::classify_loomy_error(&target.name, status, text),
        ApiFormat::Quwork => super::quwork::classify_quwork_error(&target.name, status, text),
        ApiFormat::Raccoon => super::raccoon::classify_raccoon_error(&target.name, status, text),
        ApiFormat::Kimicode => super::kimicode::classify_kimicode_error(&target.name, status, text),
        ApiFormat::QwenCode => {
            super::qwen_code::classify_qwen_code_error(&target.name, status, text)
        }
        ApiFormat::Codearts => super::codearts::classify_codearts_error(&target.name, status, text),
        ApiFormat::Trae => super::trae::classify_trae_error(&target.name, status, text),
        ApiFormat::Catpaw => super::catpaw::classify_catpaw_error(&target.name, status, text),
        _ => None,
    }
}

/// 这次会不会原样转发（给账本和界面说清楚走的是哪条路）。
/// 豆包 / Trae / CatPaw / Amazon Quick 使用私有协议，绝不走 OpenAI 原样透传。
pub fn is_passthrough(target: &Target, request: &ChatRequest) -> bool {
    !forbids_passthrough(target)
        && request.raw_inbound.as_ref().is_some_and(|raw| {
            raw.dialect == dialect_of(target.format)
                && (raw.body.get("messages").is_some() || raw.body.get("input").is_some())
        })
}

pub async fn execute(
    target: &Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    if uses_native_executor(target.format) {
        return match target.format {
            ApiFormat::Trae => super::trae::execute(target, request, on_delta).await,
            ApiFormat::Catpaw => super::catpaw::execute(target, request, on_delta).await,
            ApiFormat::AmazonQuick => super::amazon_quick::execute(target, request, on_delta).await,
            _ => unreachable!(),
        };
    }
    match &request.raw_inbound {
        Some(raw)
            if !forbids_passthrough(target)
                && raw.dialect == dialect_of(target.format)
                && (raw.body.get("messages").is_some() || raw.body.get("input").is_some()) =>
        {
            passthrough(target, raw, request.conversation_id.as_deref(), on_delta).await
        }
        _ => translate(target, request, on_delta).await,
    }
}

/// 清洗发往 Anthropic / Claude 上游请求体里的历史 `thinking` 块签名。
///
/// 会话中途从 ChatGPT / Grok / ZCode / Qoder / Antigravity 切到 Claude 或 Anthropic 供应商时，
/// 历史 assistant 消息里的 `thinking` 块带的是 SHA-256 占位符或谷歌包装签名，原样发给 Anthropic
/// 必报 `400 Invalid signature in thinking block`。
///
/// 规则：
/// - 签名有效（`is_valid_anthropic_signature`）的 `thinking` 块原样保留；
/// - 签名缺失、为空、占位符或非 Anthropic 签名的 `thinking` 块：
///   - 若该条 assistant 消息还有其他非空块（`text`、`tool_use`、有效 `thinking`、`redacted_thinking`），直接省去无效 `thinking` 块；
///   - 若无效 `thinking` 是该轮唯一内容，则降级成普通文本 `{"type": "text", "text": "<thinking>\n...\n</thinking>"}`。
pub fn sanitize_anthropic_thinking_blocks(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let is_bad_thinking = |b: &Value| -> bool {
            if b.get("type").and_then(Value::as_str) != Some("thinking") {
                return false;
            }
            let text = b.get("thinking").and_then(Value::as_str).unwrap_or("");
            let sig = b.get("signature").and_then(Value::as_str).unwrap_or("");
            !is_valid_anthropic_signature(text, sig)
        };
        if !blocks.iter().any(&is_bad_thinking) {
            continue;
        }
        let has_other_substantive = blocks.iter().any(|b| {
            if is_bad_thinking(b) {
                return false;
            }
            match b.get("type").and_then(Value::as_str) {
                Some("text") => b
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty()),
                Some("thinking") => true,
                Some("redacted_thinking") => b
                    .get("data")
                    .and_then(Value::as_str)
                    .is_some_and(|d| !d.trim().is_empty()),
                Some(_) => true,
                None => false,
            }
        });
        if has_other_substantive {
            blocks.retain(|b| !is_bad_thinking(b));
        } else {
            let joined = blocks
                .iter()
                .filter(|b| is_bad_thinking(b))
                .filter_map(|b| b.get("thinking").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let fallback_text = if joined.is_empty() {
                " ".to_string()
            } else {
                format!("<thinking>\n{joined}\n</thinking>")
            };
            *blocks = vec![json!({ "type": "text", "text": fallback_text })];
        }
    }
}

async fn passthrough(
    target: &Target,
    raw: &RawInbound,
    conversation_id: Option<&str>,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    let started = Instant::now();
    let mut body = (*raw.body).clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(target.upstream_model));
        // 流式的 Chat 默认不报用量；补上这一项账本才有数。客户端自己写了就尊重它。
        if raw.dialect == Dialect::OpenAiChat && raw.stream && !obj.contains_key("stream_options") {
            obj.insert("stream_options".into(), json!({ "include_usage": true }));
        }
    }
    if target.format == ApiFormat::Anthropic {
        sanitize_anthropic_thinking_blocks(&mut body);
    }
    sanitize_provider_body(target, &mut body);
    let tuned = apply_claude_oauth(&mut body, target);
    let tools = tuned.tools;
    let url = key_providers::endpoint(&target.base_url, target.format, Endpoint::Chat);
    let resp = send(
        target,
        &url,
        &body,
        &raw.headers,
        &tuned.extra_headers,
        conversation_id,
    )
    .await?;
    let mut acc = Acc::new(started);
    let mut noop = |_d: Delta| {};

    if !raw.stream {
        let text = read_body(target, resp).await?;
        if let Some(err) = classify_provider_error(target, 200, &text) {
            return Err(err);
        }
        // 没要流、有的中转照样回 SSE：那就按流收，最后由序列化层拼成客户端要的整段。
        if !text.trim_start().starts_with('{') {
            let mut dec = SseDecoder::default();
            let mut events = dec.push(text.as_bytes());
            events.extend(dec.finish());
            for ev in events {
                if !acc.emitted() && ev.data.trim() != "[DONE]" {
                    if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                        return Err(err);
                    }
                }
                apply_event(target.format, &ev.event, &ev.data, &mut acc, &mut noop);
            }
            if let Some((kind, status, message)) = acc.error.take() {
                return Err(UpstreamError::new(kind, status, message));
            }
            if !acc.emitted() {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!(
                        "供应商「{}」回的东西认不出来：{}",
                        target.name,
                        snippet(&text)
                    ),
                ));
            }
            return Ok(finish_with_tools(acc, target, &tools));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("供应商「{}」回的不是 JSON：{}", target.name, snippet(&text)),
            )
        })?;
        apply_piece(target.format, "", &v, &mut acc, &mut noop);
        if let Some((kind, status, message)) = acc.error.take() {
            return Err(UpstreamError::new(kind, status, message));
        }
        let mut done = finish_with_tools(acc, target, &tools);
        let mut v = v;
        fingerprint::restore_tools_in_value(&mut v, &tools);
        done.raw_response = Some(v);
        return Ok(done);
    }

    let mut dec = SseDecoder::default();
    let mut resp = resp;
    let mut forwarded = false;
    // 转发开始之后供应商才报的错：原帧可能已发给客户端，但收尾仍必须返回 Err(UpstreamError)，
    // 让上层正确结算冷却/扣分并拒绝将失败流误记为成功或绑定会话粘性。
    let mut failed_midway: Option<(UpstreamKind, u16, String)> = None;
    // 读到的开头几百字节：一个事件都没有时拿它说清楚对方回了什么。
    let mut head = Vec::new();
    loop {
        let chunk = resp.chunk(target).await?;
        if let Some(bytes) = &chunk {
            if head.len() < 512 {
                head.extend_from_slice(&bytes[..bytes.len().min(512 - head.len())]);
            }
        }
        let events = match &chunk {
            Some(bytes) => dec.push(bytes),
            None => dec.finish(),
        };
        for ev in events {
            if ev.data.trim() != "[DONE]" {
                if !forwarded {
                    if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                        return Err(err);
                    }
                } else if matches!(
                    target.format,
                    ApiFormat::Workbuddy
                        | ApiFormat::Codearts
                        | ApiFormat::Loomy
                        | ApiFormat::Raccoon
                ) {
                    if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                        acc.error = Some((err.kind, err.status, err.message));
                    }
                }
                if let Ok(v) = serde_json::from_str::<Value>(&ev.data) {
                    apply_piece(target.format, &ev.event, &v, &mut acc, &mut noop);
                }
            }
            if let Some((kind, status, message)) = acc.error.take() {
                // 一个字都还没转给客户端：交给上层，它还能换一家重来。
                if !forwarded {
                    return Err(UpstreamError::new(kind, status, message));
                }
                failed_midway.get_or_insert((kind, status, message));
            }
            forwarded = true;
            on_delta(Delta::Raw {
                event: ev.event,
                data: fingerprint::restore_tools_in_sse(&ev.data, &tools),
            });
        }
        if chunk.is_none() {
            break;
        }
    }
    // 200 却一个事件都没有（空正文、一段不是流的东西、或各平台 HTTP 200 JSON 业务错误体）：
    // 还没往客户端写过字，优先判业务错再交给上层换一家，而不是当成一段空回答收下。
    if !forwarded {
        let head_text = String::from_utf8_lossy(&head);
        if let Some(err) = classify_provider_error(target, 200, &head_text) {
            return Err(err);
        }
        return Err(not_a_reply(target, &head));
    }
    if let Some((kind, status, message)) = failed_midway {
        return Err(UpstreamError::new(kind, status, message));
    }
    Ok(finish_with_tools(acc, target, &tools))
}

/// 2xx 的正文里认不出一个事件、也不是 JSON：按 502 交给上层，它会换一家重来。
fn not_a_reply(target: &Target, head: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(head);
    let message = if text.trim().is_empty() {
        format!("供应商「{}」回了 200，但正文是空的", target.name)
    } else {
        format!(
            "供应商「{}」回的不是接口应答：{}",
            target.name,
            snippet(&text)
        )
    };
    UpstreamError::new(UpstreamKind::Upstream, 502, message)
}

/// 网页的标题：登录页、Cloudflare 质询页、中转站自己的错误页，标题最能说明是哪一种。
fn page_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = start + lower[start..].find('>')? + 1;
    let close = open_end + lower[open_end..].find("</title")?;
    let title = html
        .get(open_end..close)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then(|| title.chars().take(120).collect())
}

async fn translate(
    target: &Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    let started = Instant::now();
    let url = key_providers::endpoint(&target.base_url, target.format, Endpoint::Chat);
    let mut body = encode(target, request);
    sanitize_provider_body(target, &mut body);
    let tuned = apply_claude_oauth(&mut body, target);
    let tools = tuned.tools;
    let resp = send(
        target,
        &url,
        &body,
        &[],
        &tuned.extra_headers,
        request.conversation_id.as_deref(),
    )
    .await?;
    let mut acc = Acc::new(started);
    let mut dec = SseDecoder::default();
    let mut resp = resp;
    // 要的是流，有的中转却一口气回整段 JSON。看第一个非空白字节认形状。
    let mut shape: Option<bool> = None;
    let mut whole = Vec::new();
    let mut events = 0usize;
    let mut head = Vec::new();
    let mut doubao_stop = false;
    let doubao_scope = doubao_conv_scope(target).to_string();
    let doubao_model_key = if target.format == ApiFormat::Doubao {
        super::doubao::resolve_model_key(&target.upstream_model)
    } else {
        String::new()
    };
    'stream_read: loop {
        let chunk = resp.chunk(target).await?;
        let Some(bytes) = chunk else { break };
        if head.len() < 512 {
            head.extend_from_slice(&bytes[..bytes.len().min(512 - head.len())]);
        }
        if shape.is_none() {
            if let Some(b) = bytes.iter().find(|b| !b.is_ascii_whitespace()) {
                shape = Some(*b != b'{');
            }
        }
        match shape {
            Some(true) => {
                for ev in dec.push(&bytes) {
                    if ev.data.trim() != "[DONE]" {
                        if !acc.emitted() {
                            if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                                return Err(err);
                            }
                        } else if matches!(
                            target.format,
                            ApiFormat::Workbuddy
                                | ApiFormat::Codearts
                                | ApiFormat::Loomy
                                | ApiFormat::Raccoon
                        ) {
                            if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                                acc.error = Some((err.kind, err.status, err.message));
                            }
                        }
                    }
                    events += 1;
                    apply_event(target.format, &ev.event, &ev.data, &mut acc, on_delta);
                    if target.format == ApiFormat::Doubao {
                        if let Some(cid) = acc.doubao_conversation_id.take() {
                            super::doubao::record_conversation_id(
                                &doubao_scope,
                                &doubao_model_key,
                                &cid,
                            );
                        }
                        if let Some((err_code, err_msg)) = acc.doubao_error.take() {
                            clear_doubao_conv_if_stale_error(target, &ev.data, err_code);
                            if let Some(err) =
                                super::doubao::classify_doubao_error(&target.name, 200, &ev.data)
                            {
                                return Err(err);
                            }
                            let detail = err_msg.unwrap_or_else(|| "Doubao stream error".into());
                            let code_txt =
                                err_code.map(|c| format!("code={c}：")).unwrap_or_default();
                            return Err(UpstreamError::new(
                                UpstreamKind::Upstream,
                                502,
                                format!("豆包「{}」流内异常（{code_txt}{detail}）", target.name),
                            ));
                        }
                        if acc.doubao_finished {
                            doubao_stop = true;
                            break 'stream_read;
                        }
                    }
                }
            }
            _ => whole.extend_from_slice(&bytes),
        }
    }
    if shape == Some(true) && !doubao_stop {
        for ev in dec.finish() {
            if ev.data.trim() != "[DONE]" {
                if !acc.emitted() {
                    if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                        return Err(err);
                    }
                } else if matches!(
                    target.format,
                    ApiFormat::Workbuddy
                        | ApiFormat::Codearts
                        | ApiFormat::Loomy
                        | ApiFormat::Raccoon
                ) {
                    if let Some(err) = classify_provider_error(target, 200, &ev.data) {
                        acc.error = Some((err.kind, err.status, err.message));
                    }
                }
            }
            events += 1;
            apply_event(target.format, &ev.event, &ev.data, &mut acc, on_delta);
            if target.format == ApiFormat::Doubao {
                if let Some(cid) = acc.doubao_conversation_id.take() {
                    super::doubao::record_conversation_id(&doubao_scope, &doubao_model_key, &cid);
                }
                if let Some((err_code, err_msg)) = acc.doubao_error.take() {
                    clear_doubao_conv_if_stale_error(target, &ev.data, err_code);
                    if let Some(err) =
                        super::doubao::classify_doubao_error(&target.name, 200, &ev.data)
                    {
                        return Err(err);
                    }
                    let detail = err_msg.unwrap_or_else(|| "Doubao stream error".into());
                    let code_txt = err_code.map(|c| format!("code={c}：")).unwrap_or_default();
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("豆包「{}」流内异常（{code_txt}{detail}）", target.name),
                    ));
                }
                if acc.doubao_finished {
                    break;
                }
            }
        }
    } else if shape != Some(true) {
        let whole_text = String::from_utf8_lossy(&whole);
        if let Some(err) = classify_provider_error(target, 200, &whole_text) {
            return Err(err);
        }
        if let Ok(v) = serde_json::from_slice::<Value>(&whole) {
            events += 1;
            apply_piece(target.format, "", &v, &mut acc, on_delta);
        }
    }
    // 豆包流若在未收到完成信号（SSE_REPLY_END / 10082）且零文本零思考时提前结束（哪怕收到过 SSE_ACK），
    // 必须按上游异常报错而非返回空 Ok(Completion)。
    if target.format == ApiFormat::Doubao && !acc.doubao_finished && !acc.emitted() {
        let head_text = String::from_utf8_lossy(&head);
        if let Some(err) = classify_provider_error(target, 200, &head_text) {
            return Err(err);
        }
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "豆包「{}」流提前结束且未返回任何正文或思考内容",
                target.name
            ),
        ));
    }
    // 一个事件都没认出来（空正文、半截网页、乱码）：先试业务错分类，否则按 502 换一家。
    if events == 0 {
        let head_text = String::from_utf8_lossy(&head);
        if let Some(err) = classify_provider_error(target, 200, &head_text) {
            return Err(err);
        }
        return Err(not_a_reply(target, &head));
    }
    if let Some((kind, status, message)) = acc.error.take() {
        return Err(UpstreamError::new(kind, status, message));
    }
    Ok(finish_with_tools(acc, target, &tools))
}

struct OauthOut {
    tools: ToolMap,
    extra_headers: Vec<(String, String)>,
}

fn apply_claude_oauth(body: &mut Value, target: &Target) -> OauthOut {
    let Some(tune) = &target.claude_oauth else {
        return OauthOut {
            tools: ToolMap::default(),
            extra_headers: target.extra_headers.clone(),
        };
    };
    let prep = fingerprint::prepare(
        body,
        &tune.account_ref,
        tune.native,
        &tune.requested_betas,
        tune.wants_1m,
    );
    let pinned_device = tune
        .pinned_device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            target
                .scope_key
                .as_deref()
                .and_then(crate::outbound::pinned_machine_id_for_scope)
        });
    if let Some(pin) = pinned_device {
        if let Some(raw_uid) = body
            .pointer("/metadata/user_id")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&raw_uid) {
                obj.insert("device_id".into(), Value::String(pin));
                if let Some(meta) = body.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.insert(
                        "user_id".into(),
                        Value::String(Value::Object(obj).to_string()),
                    );
                }
            }
        }
    }
    let mut extra_headers = target.extra_headers.clone();
    if !prep.betas.is_empty() {
        extra_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("anthropic-beta"));
        extra_headers.push(("anthropic-beta".into(), prep.betas));
    }
    if let Some(session) = body
        .pointer("/metadata/user_id")
        .and_then(Value::as_str)
        .and_then(fingerprint::session_from_user_id)
    {
        // 和写进 metadata.user_id 的是同一个 session，真实 CLI 这两处一致。
        upsert_header(
            &mut extra_headers,
            "x-claude-code-session-id",
            &session,
            true,
        );
    }
    if !tune.native {
        upsert_header(
            &mut extra_headers,
            "x-claude-code-request-class",
            "main",
            false,
        );
        upsert_header(
            &mut extra_headers,
            "x-claude-code-prompt-id",
            &uuid::Uuid::new_v4().to_string(),
            false,
        );
        if let Some(plover) = fingerprint::sandy_plover_header(body) {
            upsert_header(
                &mut extra_headers,
                "x-claude-code-sandy-plover",
                &plover,
                false,
            );
        }
    }
    if !header_present(&extra_headers, "x-client-request-id") {
        extra_headers.push((
            "x-client-request-id".into(),
            uuid::Uuid::new_v4().to_string(),
        ));
    }
    OauthOut {
        tools: prep.tools,
        extra_headers,
    }
}

fn header_present(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str, replace: bool) {
    if let Some(slot) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        if replace {
            slot.1 = value.to_string();
        }
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// `count_tokens` 只认提示本身。`max_tokens`、`metadata`、`temperature` 带上去会 400
/// （`Extra inputs are not permitted`），而且它们也不占输入 token。
const COUNT_FIELDS: &[&str] = &[
    "model",
    "messages",
    "system",
    "tools",
    "tool_choice",
    "thinking",
    "output_config",
];

struct CountPrep {
    url: String,
    body: Value,
    forwarded: Vec<(String, String)>,
    extra_headers: Vec<(String, String)>,
}

fn prepare_count(target: &Target, request: &ChatRequest) -> CountPrep {
    let passthrough = request
        .raw_inbound
        .as_ref()
        .is_some_and(|raw| raw.dialect == dialect_of(target.format));
    let mut body = if passthrough {
        let raw = request.raw_inbound.as_ref().expect("passthrough");
        let mut body = (*raw.body).clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!(target.upstream_model));
        }
        if target.format == ApiFormat::Anthropic {
            sanitize_anthropic_thinking_blocks(&mut body);
        }
        body
    } else {
        encode(target, request)
    };
    let tuned = apply_claude_oauth(&mut body, target);
    retain_count_fields(&mut body);
    let mut extra_headers = tuned.extra_headers;
    let mut forwarded = if passthrough {
        request
            .raw_inbound
            .as_ref()
            .map(|raw| raw.headers.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // Claude Code 的 count_tokens 不带 X-Stainless-Timeout / prompt-id / sandy-plover，
    // 请求类别标为 auxiliary。真实 CLI 自己带了就留着。
    if target
        .claude_oauth
        .as_ref()
        .is_some_and(|tune| !tune.native)
    {
        let drop_aux = |k: &str| {
            k.eq_ignore_ascii_case("x-stainless-timeout")
                || k.eq_ignore_ascii_case("x-claude-code-prompt-id")
                || k.eq_ignore_ascii_case("x-claude-code-sandy-plover")
        };
        extra_headers.retain(|(k, _)| !drop_aux(k));
        forwarded.retain(|(k, _)| !drop_aux(k));
        upsert_header(
            &mut extra_headers,
            "x-claude-code-request-class",
            "auxiliary",
            true,
        );
    }
    let base = target.base_url.trim_end_matches('/');
    CountPrep {
        url: format!("{base}/v1/messages/count_tokens"),
        body,
        forwarded,
        extra_headers,
    }
}

fn retain_count_fields(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.retain(|k, _| COUNT_FIELDS.iter().any(|name| k == *name));
    if let Some(thinking) = obj.get_mut("thinking").and_then(Value::as_object_mut) {
        if thinking.get("display").and_then(Value::as_str) == Some("updates") {
            thinking.remove("display");
        }
    }
}

pub async fn count_input_tokens(
    target: &Target,
    request: &ChatRequest,
) -> Result<u64, UpstreamError> {
    let prep = prepare_count(target, request);
    let resp = send(
        target,
        &prep.url,
        &prep.body,
        &prep.forwarded,
        &prep.extra_headers,
        None,
    )
    .await?;
    let text = read_body(target, resp).await?;
    let value: Value = serde_json::from_str(&text).map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "供应商「{}」的 count_tokens 不是 JSON：{}",
                target.name,
                snippet(&text)
            ),
        )
    })?;
    value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!(
                    "供应商「{}」的 count_tokens 没有 input_tokens：{}",
                    target.name,
                    snippet(&text)
                ),
            )
        })
}

fn finish_with_tools(mut acc: Acc, target: &Target, tools: &ToolMap) -> Completion {
    let mut done = acc.finish(target);
    for t in &mut done.tool_calls {
        t.name = tools.restore(&t.name);
    }
    if let Some(v) = done.raw_response.as_mut() {
        fingerprint::restore_tools_in_value(v, tools);
    }
    done
}

fn apply_event(
    format: ApiFormat,
    event: &str,
    data: &str,
    acc: &mut Acc,
    on_delta: &mut dyn FnMut(Delta),
) {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return;
    }
    if let Ok(v) = serde_json::from_str::<Value>(data) {
        apply_piece(format, event, &v, acc, on_delta);
    }
}

async fn send(
    target: &Target,
    url: &str,
    body: &Value,
    forwarded: &[(String, String)],
    extra_headers: &[(String, String)],
    conversation_id: Option<&str>,
) -> Result<UpResp, UpstreamError> {
    let mut headers = merge_headers(forwarded, extra_headers);
    if target.format == ApiFormat::Anthropic
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
    {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    // 打到 Anthropic 自己才换 Node/OpenSSL 握手。中转域名留在共享客户端上。
    if transport::is_anthropic_api(&target.base_url) {
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
        {
            headers.push(("accept".into(), "application/json".into()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
        {
            headers.push(("accept-encoding".into(), "gzip, deflate, br, zstd".into()));
        }
        return send_claude(target, url, body, &headers).await;
    }
    send_shared(target, url, body, &headers, conversation_id).await
}

async fn send_shared(
    target: &Target,
    url: &str,
    body: &Value,
    headers: &[(String, String)],
    conversation_id: Option<&str>,
) -> Result<UpResp, UpstreamError> {
    let http = client_for(target);
    let mut retried_auth = false;
    let mut retried_codearts_benefit = false;
    let mut last_sent_key: Option<String> = None;
    loop {
        let mut req = match target.format {
            ApiFormat::Workbuddy => {
                let effective_key = if let (Some(pid), Some(sec)) =
                    (target.provider_id.as_deref(), target.secrets.as_deref())
                {
                    let seed_key = last_sent_key.as_deref().unwrap_or(&target.api_key);
                    if retried_auth {
                        match super::workbuddy::force_refresh_after_401(
                            pid,
                            seed_key,
                            &target.base_url,
                            sec,
                        )
                        .await
                        {
                            Ok(fresh) => fresh,
                            Err(err) => {
                                return Err(UpstreamError::new(
                                    UpstreamKind::Auth,
                                    401,
                                    format!(
                                        "WorkBuddy 账号「{}」401 后单次强刷失败：{err}",
                                        target.name
                                    ),
                                ));
                            }
                        }
                    } else if super::workbuddy::is_token_expired(seed_key, 120)
                        && super::workbuddy::WorkBuddyCredentials::parse(seed_key)
                            .has_refresh_token()
                    {
                        match super::workbuddy::refresh_if_due(
                            pid,
                            seed_key,
                            &target.base_url,
                            sec,
                            120,
                        )
                        .await
                        {
                            Ok(Some(fresh)) => fresh,
                            Ok(None) => seed_key.to_string(),
                            Err(err) => {
                                tracing::warn!(
                                    provider = %target.name,
                                    %err,
                                    "WorkBuddy 临期刷新失败，继续使用当前凭证"
                                );
                                seed_key.to_string()
                            }
                        }
                    } else {
                        seed_key.to_string()
                    }
                } else {
                    target.api_key.clone()
                };
                last_sent_key = Some(effective_key.clone());
                let mut r = http.post(url).json(body);
                let wb_headers = super::workbuddy::build_headers_for_scope_with_conv(
                    &target.base_url,
                    &effective_key,
                    target.scope_key.as_deref(),
                    conversation_id,
                );
                for (k, v) in headers {
                    if !k.eq_ignore_ascii_case("user-agent")
                        && !wb_headers.iter().any(|(wk, _)| wk.eq_ignore_ascii_case(k))
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in wb_headers {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Codearts => {
                let seed_key = last_sent_key.as_deref().unwrap_or(&target.api_key);
                let effective_key = if let (Some(pid), Some(sec)) =
                    (target.provider_id.as_deref(), target.secrets.as_deref())
                {
                    match super::codearts::refresh_if_due(
                        pid,
                        seed_key,
                        &target.base_url,
                        sec,
                        300,
                        retried_auth,
                    )
                    .await
                    {
                        Ok(Some(fresh)) => fresh,
                        Ok(None) => {
                            if retried_auth {
                                return Err(UpstreamError::new(
                                    UpstreamKind::Auth,
                                    401,
                                    format!(
                                        "CodeArts 账号「{}」鉴权失败后无法刷新凭证",
                                        target.name
                                    ),
                                ));
                            }
                            seed_key.to_string()
                        }
                        Err(err) => {
                            if retried_auth {
                                return Err(UpstreamError::new(
                                    UpstreamKind::Auth,
                                    401,
                                    format!(
                                        "CodeArts 账号「{}」鉴权失败后强刷凭证失败：{err}",
                                        target.name
                                    ),
                                ));
                            }
                            tracing::warn!(
                                provider = %target.name,
                                forced = retried_auth,
                                %err,
                                "CodeArts 凭证刷新失败，继续使用当前凭证"
                            );
                            seed_key.to_string()
                        }
                    }
                } else {
                    seed_key.to_string()
                };
                last_sent_key = Some(effective_key.clone());
                let bytes = serde_json::to_vec(body).map_err(|e| {
                    UpstreamError::new(UpstreamKind::Upstream, 502, format!("请求体编码失败：{e}"))
                })?;
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let signed = super::codearts::build_signed_chat_headers_with_benefit(
                    url,
                    &effective_key,
                    model,
                    headers,
                    &bytes,
                    retried_codearts_benefit,
                );
                let mut r = http.post(url).body(bytes);
                for (k, v) in signed {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Doubao => {
                let scope = target
                    .scope_key
                    .as_deref()
                    .or(target.provider_id.as_deref());
                let eff_url =
                    super::doubao::completion_url_for_account(url, scope, &target.api_key);
                let db_headers = super::doubao::build_headers(&target.api_key);
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !db_headers.iter().any(|(dk, _)| dk.eq_ignore_ascii_case(k)) {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in db_headers {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Copilot => {
                let pace_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                super::copilot::pace_account(pace_key).await;
                let tok =
                    super::copilot::resolve_copilot_token(&http, &target.name, &target.api_key)
                        .await?;
                let eff_url = if target
                    .base_url
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(super::copilot::COPILOT_DEFAULT_API_BASE)
                {
                    tok.chat_completions_url()
                } else {
                    url.to_string()
                };
                let is_agent = super::copilot::is_agent_call_body(body);
                let has_vision = super::copilot::body_has_vision(body);
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !k.eq_ignore_ascii_case("authorization")
                        && !k.eq_ignore_ascii_case("user-agent")
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in
                    super::copilot::build_chat_headers_with_vision(&tok.token, is_agent, has_vision)
                {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Loomy => {
                let mut r = http.post(url).json(body);
                for (k, v) in headers {
                    if !k.eq_ignore_ascii_case("authorization")
                        && !k.eq_ignore_ascii_case("token")
                        && !k.eq_ignore_ascii_case("traceparent")
                        && !k.eq_ignore_ascii_case("loomy-version")
                        && !k.eq_ignore_ascii_case("x-user-id")
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in super::loomy::build_headers(&target.api_key) {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Quwork => {
                let mut r = http.post(url).json(body);
                for (k, v) in headers {
                    if !k.eq_ignore_ascii_case("authorization")
                        && !k.eq_ignore_ascii_case("x-qurwork-env")
                        && !k.eq_ignore_ascii_case("x-qurwork-version")
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in super::quwork::build_headers(&target.api_key) {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Raccoon => {
                let cache_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let seed_key = last_sent_key.as_deref().unwrap_or(&target.api_key);
                let creds = if retried_auth {
                    super::raccoon::resolve_credentials_forced(
                        &http,
                        cache_key,
                        seed_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                    )
                    .await?
                } else {
                    super::raccoon::resolve_credentials(
                        &http,
                        cache_key,
                        seed_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                    )
                    .await?
                };
                last_sent_key = Some(creds.to_stored_json());
                let mut r = http.post(url).json(body);
                for (k, v) in super::raccoon::build_headers(&creds) {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Kimicode => {
                let cache_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let (access, device_id) = if retried_auth {
                    let failed_access = last_sent_key.as_deref().unwrap_or("");
                    super::kimicode::resolve_access_token_after_401(
                        &http,
                        &target.base_url,
                        cache_key,
                        &target.api_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                        failed_access,
                    )
                    .await?
                } else {
                    super::kimicode::resolve_access_token(
                        &http,
                        &target.base_url,
                        cache_key,
                        &target.api_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                    )
                    .await?
                };
                last_sent_key = Some(access.clone());
                let mut r = http.post(url).json(body);
                for (k, v) in headers {
                    if !k.eq_ignore_ascii_case("authorization")
                        && !k.eq_ignore_ascii_case("user-agent")
                        && !k.to_ascii_lowercase().starts_with("x-msh-")
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in super::kimicode::oauth_and_chat_headers(Some(&access), &device_id) {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::QwenCode => {
                let cache_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let (access, eff_base) = if retried_auth {
                    let failed_access = last_sent_key.as_deref().unwrap_or("");
                    super::qwen_code::force_refresh_on_401(
                        &http,
                        &target.base_url,
                        cache_key,
                        &target.api_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                        failed_access,
                    )
                    .await?
                } else {
                    super::qwen_code::ensure_valid_access_token(
                        &http,
                        &target.base_url,
                        cache_key,
                        &target.api_key,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                    )
                    .await?
                };
                last_sent_key = Some(access.clone());
                let eff_url = key_providers::endpoint(&eff_base, target.format, Endpoint::Chat);
                let latest_raw = target
                    .provider_id
                    .as_deref()
                    .zip(target.secrets.as_deref())
                    .and_then(|(pid, sec)| key_providers::load_key(sec, pid).ok())
                    .map(|s| s.expose().to_string());
                let mut creds = super::qwen_code::QwenCodeCredentials::parse(
                    latest_raw.as_deref().unwrap_or(&target.api_key),
                );
                creds.access_token = access;
                let qwen_headers = super::qwen_code::request_headers(&creds, cache_key);
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !qwen_headers
                        .iter()
                        .any(|(qk, _)| qk.eq_ignore_ascii_case(k))
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in qwen_headers {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::Iflow => {
                let scope_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let pid = target.provider_id.as_deref().unwrap_or(scope_key);
                let active_key = if retried_auth {
                    let failed = last_sent_key.as_deref().unwrap_or("");
                    super::iflow::force_refresh_on_401(
                        &http,
                        pid,
                        &target.api_key,
                        Some(&target.base_url),
                        target.secrets.as_deref(),
                        failed,
                    )
                    .await?
                } else {
                    super::iflow::ensure_valid_api_key(
                        &http,
                        pid,
                        &target.api_key,
                        Some(&target.base_url),
                        target.secrets.as_deref(),
                    )
                    .await?
                };
                last_sent_key = Some(active_key.clone());
                let mut creds = super::iflow::IflowCredentials::parse(&target.api_key);
                creds.api_key = Some(active_key);
                let eff_base = super::iflow::effective_base_url(&creds, Some(&target.base_url));
                let eff_url = key_providers::endpoint(&eff_base, target.format, Endpoint::Chat);
                let iflow_headers = super::iflow::request_headers(&creds, scope_key);
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !iflow_headers
                        .iter()
                        .any(|(ik, _)| ik.eq_ignore_ascii_case(k))
                    {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in iflow_headers {
                    r = r.header(k, v);
                }
                r
            }
            ApiFormat::BailianCoding => {
                let scope_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let creds = super::bailian_coding::BailianCodingCredentials::parse(&target.api_key);
                let eff_base =
                    super::bailian_coding::effective_base_url(&creds, Some(&target.base_url));
                let eff_url = key_providers::endpoint(&eff_base, target.format, Endpoint::Chat);
                let bc_headers = super::bailian_coding::request_headers(&creds, scope_key);
                let has_auth = bc_headers
                    .iter()
                    .any(|(bk, _)| bk.eq_ignore_ascii_case("authorization"));
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !bc_headers.iter().any(|(bk, _)| bk.eq_ignore_ascii_case(k)) {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in bc_headers {
                    r = r.header(k, v);
                }
                if !has_auth {
                    r = r.bearer_auth(&target.api_key);
                }
                r
            }
            ApiFormat::OpencodeZen => {
                let scope_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
                let creds = super::opencode_zen::OpencodeZenCredentials::parse(&target.api_key);
                let eff_base =
                    super::opencode_zen::effective_base_url(&creds, Some(&target.base_url));
                let eff_url = key_providers::endpoint(&eff_base, target.format, Endpoint::Chat);
                let oz_headers = super::opencode_zen::request_headers(&creds, scope_key);
                let has_auth = oz_headers
                    .iter()
                    .any(|(ok, _)| ok.eq_ignore_ascii_case("authorization"));
                let mut r = http.post(&eff_url).json(body);
                for (k, v) in headers {
                    if !oz_headers.iter().any(|(ok, _)| ok.eq_ignore_ascii_case(k)) {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                for (k, v) in oz_headers {
                    r = r.header(k, v);
                }
                if !has_auth {
                    r = r.bearer_auth(&target.api_key);
                }
                r
            }
            _ => {
                let mut r = http.post(url).json(body);
                for (k, v) in headers {
                    r = r.header(k.as_str(), v.as_str());
                }
                apply_auth_reqwest(r, target)
            }
        };
        let _ = &mut req;
        let resp = req
            .send()
            .await
            .map_err(|e| net_err(target, e.is_timeout(), &e))?;

        let status = resp.status().as_u16();
        let can_retry_codearts = if target.format == ApiFormat::Codearts {
            if let (Some(pid), Some(sec)) =
                (target.provider_id.as_deref(), target.secrets.as_deref())
            {
                let latest_raw = key_providers::load_key(sec, pid)
                    .ok()
                    .map(|s| s.expose().to_string());
                super::codearts::CodeArtsCredentials::parse(
                    latest_raw.as_deref().unwrap_or(&target.api_key),
                )
                .can_refresh()
            } else {
                false
            }
        } else {
            false
        };
        let can_retry_workbuddy = if target.format == ApiFormat::Workbuddy {
            if let (Some(pid), Some(sec)) =
                (target.provider_id.as_deref(), target.secrets.as_deref())
            {
                let latest_raw = key_providers::load_key(sec, pid)
                    .ok()
                    .map(|s| s.expose().to_string());
                let check_raw = latest_raw
                    .as_deref()
                    .or(last_sent_key.as_deref())
                    .unwrap_or(&target.api_key);
                super::workbuddy::WorkBuddyCredentials::parse(check_raw).has_refresh_token()
                    || latest_raw.as_deref().is_some_and(|lr| {
                        let latest_at =
                            super::workbuddy::WorkBuddyCredentials::parse(lr).access_token;
                        let sent_at = super::workbuddy::WorkBuddyCredentials::parse(
                            last_sent_key.as_deref().unwrap_or(&target.api_key),
                        )
                        .access_token;
                        !latest_at.trim().is_empty() && latest_at != sent_at
                    })
            } else {
                false
            }
        } else {
            false
        };
        let can_retry_raccoon = if target.format == ApiFormat::Raccoon {
            let latest_raw = target
                .provider_id
                .as_deref()
                .zip(target.secrets.as_deref())
                .and_then(|(pid, sec)| key_providers::load_key(sec, pid).ok())
                .map(|s| s.expose().to_string());
            super::raccoon::RaccoonCredentials::parse(
                latest_raw.as_deref().unwrap_or(&target.api_key),
            )
            .refresh_token
            .is_some()
        } else {
            false
        };

        let can_retry_qwen_code = if target.format == ApiFormat::QwenCode {
            let latest_raw = target
                .provider_id
                .as_deref()
                .zip(target.secrets.as_deref())
                .and_then(|(pid, sec)| key_providers::load_key(sec, pid).ok())
                .map(|s| s.expose().to_string());
            let parsed_latest = super::qwen_code::QwenCodeCredentials::parse(
                latest_raw.as_deref().unwrap_or(&target.api_key),
            );
            parsed_latest
                .refresh_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || last_sent_key.as_deref().is_some_and(|sent| {
                    !parsed_latest.access_token.trim().is_empty()
                        && parsed_latest.access_token != sent
                })
        } else {
            false
        };

        // CodeArts 非 2xx 先读正文并分类：
        // - `002002009` / `"not registered"`：单次携带已签名 `maas_type: benefit` 重试；
        // - 仅当 `classify_codearts_error` 判定为 `UpstreamKind::Auth`（或未识别的 401/403）时才触发 STS 强刷，
        //   绝不对 `81003.401`（ModelUnsupported）或 `81011.403`（BadRequest）做无谓强刷。
        if target.format == ApiFormat::Codearts
            && !(200..300).contains(&status)
            && ((!retried_auth && can_retry_codearts) || !retried_codearts_benefit)
        {
            let text = resp.text().await.unwrap_or_default();
            if !retried_codearts_benefit && super::codearts::is_benefit_registration_error(&text) {
                retried_codearts_benefit = true;
                tracing::info!(
                    provider = %target.name,
                    status,
                    "CodeArts 返回福利通道未注册错误（002002009 / not registered），携带签名 maas_type: benefit 重试 1 次"
                );
                continue;
            }
            let classified = super::codearts::classify_codearts_error(&target.name, status, &text);
            let is_auth = classified
                .as_ref()
                .map_or(matches!(status, 401 | 403), |e| {
                    e.kind == UpstreamKind::Auth
                });
            if is_auth && !retried_auth && can_retry_codearts {
                retried_auth = true;
                tracing::info!(
                    provider = %target.name,
                    status,
                    "CodeArts 返回鉴权错误，触发 1 次 DPoP/STS 单飞刷新重试"
                );
                continue;
            }
            if let Some(err) = classified {
                return Err(err);
            }
            return Err(http_err(&target.name, status, &text));
        }

        // 商汤小浣熊 HTTP 403 先读正文分类：排除 200108 等非鉴权风控拒绝后再触发强刷重试。
        if target.format == ApiFormat::Raccoon
            && !retried_auth
            && status == 403
            && can_retry_raccoon
        {
            let text = resp.text().await.unwrap_or_default();
            let classified = super::raccoon::classify_raccoon_error(&target.name, status, &text);
            let is_auth = classified
                .as_ref()
                .is_none_or(|e| e.kind == UpstreamKind::Auth);
            if is_auth {
                retried_auth = true;
                tracing::info!(
                    provider = %target.name,
                    status,
                    "商汤小浣熊返回 HTTP 403 鉴权错误，触发 1 次单飞强刷自愈重试"
                );
                continue;
            }
            if let Some(err) = classified {
                return Err(err);
            }
            return Err(http_err(&target.name, status, &text));
        }

        // Qwen Code HTTP 400 可能携带 `invalid_token` / `invalid_grant`（映射为 `UpstreamKind::Auth`），
        // 触发 1 次单飞强刷重试；其余 400 直接按分类结果或原始状态码返回。
        if target.format == ApiFormat::QwenCode && !retried_auth && status == 400 {
            let text = resp.text().await.unwrap_or_default();
            let classified =
                super::qwen_code::classify_qwen_code_error(&target.name, status, &text);
            let is_auth = classified
                .as_ref()
                .is_some_and(|e| e.kind == UpstreamKind::Auth);
            if is_auth && can_retry_qwen_code {
                retried_auth = true;
                tracing::info!(
                    provider = %target.name,
                    status,
                    "Qwen Code 返回 HTTP 400 鉴权错误（invalid_token/invalid_grant），触发 1 次单飞强刷自愈重试"
                );
                continue;
            }
            if let Some(err) = classified {
                return Err(err);
            }
            return Err(http_err(&target.name, status, &text));
        }

        if !retried_auth && status == 401 {
            let can_retry_auth = match target.format {
                ApiFormat::Workbuddy => can_retry_workbuddy,
                ApiFormat::Raccoon => can_retry_raccoon,
                ApiFormat::Kimicode => {
                    super::kimicode::KimiCodeCredentials::parse(&target.api_key)
                        .refresh_token
                        .is_some()
                        || (target
                            .provider_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                            && target.secrets.is_some())
                }
                ApiFormat::QwenCode => can_retry_qwen_code,
                ApiFormat::Iflow => {
                    let latest_raw = target
                        .provider_id
                        .as_deref()
                        .zip(target.secrets.as_deref())
                        .and_then(|(pid, sec)| key_providers::load_key(sec, pid).ok())
                        .map(|s| s.expose().to_string());
                    let parsed_latest = super::iflow::IflowCredentials::parse(
                        latest_raw.as_deref().unwrap_or(&target.api_key),
                    );
                    parsed_latest.effective_bx_auth().is_some()
                        || last_sent_key.as_deref().is_some_and(|sent| {
                            parsed_latest
                                .api_key
                                .as_deref()
                                .is_some_and(|k| !k.trim().is_empty() && k != sent)
                        })
                }
                _ => false,
            };
            if can_retry_auth {
                retried_auth = true;
                tracing::info!(
                    provider = %target.name,
                    format = ?target.format,
                    status,
                    "上游返回鉴权错误状态码，触发 1 次单飞强刷自愈重试"
                );
                continue;
            }
        }

        let mut resp = resp;
        let mut prefix = Vec::new();
        let should_sniff_200 = status == 200
            && ((target.format == ApiFormat::Codearts
                && ((!retried_auth && can_retry_codearts) || !retried_codearts_benefit))
                || (target.format == ApiFormat::Raccoon && !retried_auth && can_retry_raccoon)
                || (target.format == ApiFormat::Workbuddy && !retried_auth && can_retry_workbuddy));
        if should_sniff_200 {
            while prefix.len() < 2048 {
                match resp
                    .chunk()
                    .await
                    .map_err(|e| net_err(target, e.is_timeout(), &e))?
                {
                    Some(bytes) => {
                        prefix.extend_from_slice(&bytes);
                        let start = prefix
                            .iter()
                            .position(|b| !b.is_ascii_whitespace())
                            .unwrap_or(prefix.len());
                        let trimmed = &prefix[start..];
                        if trimmed.is_empty() {
                            continue;
                        }
                        if trimmed.windows(9).any(|w| w == b"\"choices\"") {
                            break;
                        }
                        if trimmed.starts_with(b"{") {
                            if serde_json::from_slice::<Value>(trimmed).is_ok() {
                                break;
                            }
                        } else if trimmed.starts_with(b"data:") {
                            if trimmed.contains(&b'\n') {
                                break;
                            }
                        } else if trimmed.starts_with(b"event:") || trimmed.starts_with(b":") {
                            if trimmed.windows(2).any(|w| w == b"\n\n")
                                || trimmed
                                    .windows(6)
                                    .position(|w| w == b"\ndata:")
                                    .is_some_and(|idx| trimmed[idx + 1..].contains(&b'\n'))
                            {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    None => break,
                }
            }
            if !prefix.is_empty() {
                let head_text = String::from_utf8_lossy(&prefix);
                if target.format == ApiFormat::Codearts {
                    if !retried_codearts_benefit
                        && !head_text.contains("\"choices\"")
                        && super::codearts::is_benefit_registration_error(&head_text)
                    {
                        retried_codearts_benefit = true;
                        tracing::info!(
                            provider = %target.name,
                            "CodeArts 返回 HTTP 200 福利通道未注册错误（002002009），携带签名 maas_type: benefit 重试 1 次"
                        );
                        continue;
                    }
                    if !retried_auth && can_retry_codearts {
                        let mut is_auth_err =
                            super::codearts::classify_codearts_error(&target.name, 200, &head_text)
                                .is_some_and(|e| e.kind == UpstreamKind::Auth);
                        if !is_auth_err {
                            for line in head_text.lines() {
                                let t = line.trim();
                                if let Some(rest) = t.strip_prefix("data:") {
                                    let payload = rest.trim();
                                    if payload.starts_with('{')
                                        && payload.contains("\"error_code\"")
                                        && super::codearts::classify_codearts_error(
                                            &target.name,
                                            200,
                                            payload,
                                        )
                                        .is_some_and(|e| e.kind == UpstreamKind::Auth)
                                    {
                                        is_auth_err = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if is_auth_err {
                            retried_auth = true;
                            tracing::info!(
                                provider = %target.name,
                                "CodeArts 返回 HTTP 200 鉴权业务码（STS5.1804 / APIG.0301 等），触发 1 次 OAuth/STS 单飞刷新重试"
                            );
                            continue;
                        }
                    }
                } else if target.format == ApiFormat::Raccoon && !retried_auth && can_retry_raccoon
                {
                    let mut is_auth_err =
                        super::raccoon::classify_raccoon_error(&target.name, 200, &head_text)
                            .is_some_and(|e| e.kind == UpstreamKind::Auth);
                    if !is_auth_err {
                        for line in head_text.lines() {
                            let t = line.trim();
                            if let Some(rest) = t.strip_prefix("data:") {
                                let payload = rest.trim();
                                if payload.starts_with('{')
                                    && super::raccoon::classify_raccoon_error(
                                        &target.name,
                                        200,
                                        payload,
                                    )
                                    .is_some_and(|e| e.kind == UpstreamKind::Auth)
                                {
                                    is_auth_err = true;
                                    break;
                                }
                            }
                        }
                    }
                    if is_auth_err {
                        retried_auth = true;
                        tracing::info!(
                            provider = %target.name,
                            "商汤小浣熊返回 HTTP 200 鉴权业务码（200003 等），触发 1 次单飞强刷自愈重试"
                        );
                        continue;
                    }
                } else if target.format == ApiFormat::Workbuddy
                    && !retried_auth
                    && can_retry_workbuddy
                    && super::workbuddy::classify_workbuddy_error(&target.name, 200, &head_text)
                        .is_some_and(|e| e.kind == UpstreamKind::Auth)
                {
                    retried_auth = true;
                    tracing::info!(
                        provider = %target.name,
                        "WorkBuddy 返回 HTTP 200 鉴权业务码（12153 等），触发 1 次单飞强刷自愈重试"
                    );
                    continue;
                }
            }
        }

        return finish_send(
            target,
            UpResp::Shared {
                resp: Box::new(resp),
                prefix,
            },
        )
        .await;
    }
}

async fn send_claude(
    target: &Target,
    url: &str,
    body: &Value,
    headers: &[(String, String)],
) -> Result<UpResp, UpstreamError> {
    let mut headers = headers.to_vec();
    match (target.format, target.auth) {
        (ApiFormat::Anthropic, AuthField::ApiKey) => {
            headers.push(("x-api-key".into(), target.api_key.clone()));
        }
        (ApiFormat::Anthropic, AuthField::AuthToken)
        | (
            ApiFormat::OpenaiChat
            | ApiFormat::OpenaiResponses
            | ApiFormat::Workbuddy
            | ApiFormat::Codearts
            | ApiFormat::Doubao
            | ApiFormat::Copilot
            | ApiFormat::Loomy
            | ApiFormat::Quwork
            | ApiFormat::Raccoon
            | ApiFormat::Kimicode
            | ApiFormat::Trae
            | ApiFormat::Catpaw
            | ApiFormat::AmazonQuick
            | ApiFormat::QwenCode
            | ApiFormat::Iflow
            | ApiFormat::BailianCoding
            | ApiFormat::OpencodeZen,
            _,
        ) => {
            headers.push(("authorization".into(), format!("Bearer {}", target.api_key)));
        }
    }
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("content-type".into(), "application/json".into()));
    }
    let mut bytes = serde_json::to_vec(body).map_err(|e| {
        UpstreamError::new(UpstreamKind::Upstream, 502, format!("请求体编码失败：{e}"))
    })?;
    if target.claude_oauth.is_some() && !url.contains("/count_tokens") {
        if let Ok(signed) = aetherhub_claude::cch::sign_anthropic_messages_body(&bytes) {
            bytes = signed;
        }
    }
    let proxy_override = target
        .scope_key
        .as_deref()
        .and_then(crate::outbound::resolve_proxy_for_scope);
    let resp = transport::request_with_proxy(
        transport::Profile::Inference,
        "POST",
        url,
        &headers,
        Some(&bytes),
        proxy_override.as_deref(),
    )
    .await
    .map_err(|e| net_err(target, e.timeout, &e))?;
    finish_send(target, UpResp::Claude(Box::new(resp))).await
}

fn apply_auth_reqwest(req: reqwest::RequestBuilder, target: &Target) -> reqwest::RequestBuilder {
    match (target.format, target.auth) {
        (ApiFormat::Anthropic, AuthField::ApiKey) => req.header("x-api-key", &target.api_key),
        (ApiFormat::Anthropic, AuthField::AuthToken) => req.bearer_auth(&target.api_key),
        (
            ApiFormat::OpenaiChat
            | ApiFormat::OpenaiResponses
            | ApiFormat::Workbuddy
            | ApiFormat::Codearts
            | ApiFormat::Doubao
            | ApiFormat::Copilot
            | ApiFormat::Loomy
            | ApiFormat::Quwork
            | ApiFormat::Raccoon
            | ApiFormat::Kimicode
            | ApiFormat::Trae
            | ApiFormat::Catpaw
            | ApiFormat::AmazonQuick
            | ApiFormat::QwenCode
            | ApiFormat::Iflow
            | ApiFormat::BailianCoding
            | ApiFormat::OpencodeZen,
            _,
        ) => req.bearer_auth(&target.api_key),
    }
}

async fn finish_send(target: &Target, resp: UpResp) -> Result<UpResp, UpstreamError> {
    let status = resp.status();
    if !(200..300).contains(&status) {
        // 头得在读正文之前取：读正文会把响应吃掉。
        let reset = reset_at_ms(|name| resp.header(name));
        let text = resp.error_text().await;
        if let Some(err) = classify_provider_error(target, status, &text) {
            return Err(err);
        }
        let mut err = http_err(&target.name, status, &text);
        if let Some(at) = reset {
            err = err.with_reset_at_ms(at);
        }
        return Err(err);
    }
    // 2xx 却是一张网页（中转站的登录页、Cloudflare 质询、它自己的错误页）：不是接口的应答。
    // 按 502 交给上层，它会换一家；错误里带上网页标题，账本里看得出是哪一种。
    let html = resp
        .header("content-type")
        .is_some_and(|ct| ct.trim().to_ascii_lowercase().starts_with("text/html"));
    if html {
        let text = resp.error_text().await;
        let what = page_title(&text)
            .map(|t| format!("「{t}」"))
            .unwrap_or_default();
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "供应商「{}」回的是一张网页{what}，不是接口应答：多半是中转站要求登录，或被 Cloudflare 拦下了",
                target.name
            ),
        ));
    }
    if let (UpResp::Shared { resp: ref r, .. }, Some(pid), Some(sec)) = (
        &resp,
        target.provider_id.as_deref(),
        target.secrets.as_deref(),
    ) {
        match target.format {
            ApiFormat::Doubao => {
                super::absorb_and_persist_set_cookies(sec, pid, &target.api_key, r.headers());
            }
            ApiFormat::Loomy => {
                super::loomy::absorb_loomy_set_cookies(sec, pid, &target.api_key, r.headers());
            }
            _ => {}
        }
    }
    Ok(resp)
}

/// 上游说的恢复时刻（Unix 毫秒）。`retry-after(-ms)` 是相对秒数；Claude 订阅窗口用满时给的
/// `anthropic-ratelimit-unified-reset` 是 Unix 秒，API Key 的 `*-reset` 是 RFC 3339。
/// 拿到了 lane 就按它冷却、客户端按它退避，而不是一律猜 60 秒。
fn reset_at_ms(header: impl Fn(&str) -> Option<String>) -> Option<i64> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let relative = |name: &str, unit_ms: f64| {
        header(name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| now_ms + (n * unit_ms) as i64)
    };
    if let Some(at) = relative("retry-after-ms", 1.0).or_else(|| relative("retry-after", 1000.0)) {
        return Some(at);
    }
    let claim = header("anthropic-ratelimit-unified-representative-claim")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let candidates: &[&str] = if claim.contains("seven_day") {
        &[
            "anthropic-ratelimit-unified-7d-reset",
            "anthropic-ratelimit-unified-reset",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-tokens-reset",
        ]
    } else {
        // 默认优先读取 5h 滚动窗口重置时刻，防止 5h 限流误读 7d 重置头把好号错锁 7 天（sub2api #8896）。
        &[
            "anthropic-ratelimit-unified-5h-reset",
            "anthropic-ratelimit-unified-reset",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-tokens-reset",
        ]
    };
    for &name in candidates {
        let Some(v) = header(name) else { continue };
        let v = v.trim();
        if let Ok(secs) = v.parse::<i64>() {
            if secs > 1_000_000_000 {
                return Some(secs * 1000);
            }
        }
        if let Ok(t) =
            time::OffsetDateTime::parse(v, &time::format_description::well_known::Rfc3339)
        {
            return Some(t.unix_timestamp() * 1000);
        }
    }
    None
}

/// 流里两帧之间最多空这么久。官方的流在长思考、长工具参数时也一直有增量或 ping；
/// 再长就是连接僵死了——不掐的话这个请求永远挂着，客户端等不到结局。
/// 流式空闲超时放宽至 1200 秒（20 分钟），适配长思考模型与公网隧道保活。
const STREAM_IDLE: Duration = Duration::from_secs(1200);

/// 共享客户端和 Claude 专用客户端的响应，读的方式一样。
enum UpResp {
    Shared {
        resp: Box<reqwest::Response>,
        prefix: Vec<u8>,
    },
    Claude(Box<transport::Response>),
}

impl UpResp {
    fn status(&self) -> u16 {
        match self {
            Self::Shared { resp, .. } => resp.status().as_u16(),
            Self::Claude(resp) => resp.status(),
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            Self::Shared { resp, .. } => resp
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            Self::Claude(resp) => resp.header(name).map(str::to_string),
        }
    }

    async fn chunk(&mut self, target: &Target) -> Result<Option<Vec<u8>>, UpstreamError> {
        if let Self::Shared { prefix, .. } = self {
            if !prefix.is_empty() {
                return Ok(Some(std::mem::take(prefix)));
            }
        }
        let read = async {
            match self {
                Self::Shared { resp, .. } => resp
                    .chunk()
                    .await
                    .map(|c| c.map(|b| b.to_vec()))
                    .map_err(|e| net_err(target, e.is_timeout(), &e)),
                Self::Claude(resp) => resp
                    .chunk()
                    .await
                    .map_err(|e| net_err(target, e.timeout, &e)),
            }
        };
        match tokio::time::timeout(STREAM_IDLE, read).await {
            Ok(r) => r,
            Err(_) => Err(UpstreamError::new(
                UpstreamKind::Timeout,
                504,
                format!(
                    "供应商「{}」{} 秒没有新的数据",
                    target.name,
                    STREAM_IDLE.as_secs()
                ),
            )),
        }
    }

    async fn error_text(self) -> String {
        match self {
            Self::Shared { resp, mut prefix } => {
                if prefix.is_empty() {
                    (*resp).text().await.unwrap_or_default()
                } else {
                    if let Ok(rest) = (*resp).bytes().await {
                        prefix.extend_from_slice(&rest);
                    }
                    String::from_utf8_lossy(&prefix).into_owned()
                }
            }
            Self::Claude(resp) => (*resp).text().await.unwrap_or_default(),
        }
    }

    async fn bytes(self, target: &Target) -> Result<Vec<u8>, UpstreamError> {
        match self {
            Self::Shared { resp, mut prefix } => {
                let rest = (*resp)
                    .bytes()
                    .await
                    .map_err(|e| net_err(target, e.is_timeout(), &e))?;
                if prefix.is_empty() {
                    Ok(rest.to_vec())
                } else {
                    prefix.extend_from_slice(&rest);
                    Ok(prefix)
                }
            }
            Self::Claude(resp) => (*resp)
                .bytes()
                .await
                .map_err(|e| net_err(target, e.timeout, &e)),
        }
    }
}

fn merge_headers(
    forwarded: &[(String, String)],
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out = forwarded.to_vec();
    for (key, value) in extra {
        if let Some(slot) = out.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            if key.eq_ignore_ascii_case("anthropic-beta") && !beta_has(&slot.1, value) {
                let current = slot.1.trim().trim_end_matches(',');
                slot.1 = if current.is_empty() {
                    value.clone()
                } else {
                    format!("{current},{value}")
                };
            }
        } else {
            out.push((key.clone(), value.clone()));
        }
    }
    out
}

fn beta_has(list: &str, token: &str) -> bool {
    list.split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token.trim()))
}

async fn read_body(target: &Target, resp: UpResp) -> Result<String, UpstreamError> {
    let bytes = resp.bytes(target).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn client_for(target: &Target) -> reqwest::Client {
    match target
        .scope_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(scope) => crate::outbound::http_client_for_account(scope),
        None => crate::outbound::http_client(),
    }
}

fn encode(target: &Target, request: &ChatRequest) -> Value {
    match target.format {
        ApiFormat::OpenaiChat
        | ApiFormat::Workbuddy
        | ApiFormat::Codearts
        | ApiFormat::Copilot
        | ApiFormat::Loomy
        | ApiFormat::Quwork
        | ApiFormat::Raccoon
        | ApiFormat::Kimicode
        | ApiFormat::Trae
        | ApiFormat::Catpaw
        | ApiFormat::AmazonQuick
        | ApiFormat::QwenCode
        | ApiFormat::Iflow
        | ApiFormat::BailianCoding
        | ApiFormat::OpencodeZen => encode_chat(target, request),
        ApiFormat::Anthropic => encode_anthropic(target, request),
        ApiFormat::OpenaiResponses => encode_responses(target, request),
        ApiFormat::Doubao => encode_doubao(target, request),
    }
}

fn encode_doubao(target: &Target, request: &ChatRequest) -> Value {
    let mut system_parts: Vec<String> = Vec::new();
    let mut turns: Vec<(String, String)> = Vec::new();
    let msgs = openai_messages(request);
    for msg in msgs {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut text = match msg.get("content") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string(),
            _ => String::new(),
        };
        if role == "assistant" {
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                let mut formatted_calls = Vec::new();
                for call in calls {
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let args = match call.pointer("/function/arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) if !v.is_null() => serde_json::to_string(v).unwrap_or_default(),
                        _ => String::new(),
                    };
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(cid) = id {
                        formatted_calls.push(format!("[tool_call id={cid} {name}({args})]"));
                    } else {
                        formatted_calls.push(format!("[tool_call {name}({args})]"));
                    }
                }
                if !formatted_calls.is_empty() {
                    let calls_block = formatted_calls.join("\n");
                    if text.is_empty() {
                        text = calls_block;
                    } else {
                        text = format!("{text}\n{calls_block}");
                    }
                }
            }
        } else if role == "tool" {
            if let Some(tid) = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !text.is_empty() {
                    text = format!("[tool_call_id={tid}] {text}");
                }
            }
        }
        if text.is_empty() {
            continue;
        }
        if role == "system" || role == "developer" {
            system_parts.push(text);
        } else {
            turns.push((role.to_string(), text));
        }
    }
    let system_joined = (!system_parts.is_empty()).then(|| system_parts.join("\n"));
    let prompt = super::doubao::format_prompt_for_doubao(
        system_joined.as_deref(),
        &turns,
        super::doubao::DEFAULT_DOUBAO_MAX_PROMPT_BYTES,
    );
    // 每轮请求已通过 format_prompt_for_doubao 携带完整上下文，显式传 None 开启无状态独立会话，
    // 防止不同客户端/会话复用同一账号的共享 conversation_id 导致跨会话上下文串扰。
    super::doubao::encode_chat_body_with_options(
        &target.upstream_model,
        &prompt,
        None,
        request.requested_reasoning_effort(),
        request.is_thinking_disabled(),
    )
}

fn encode_chat(target: &Target, request: &ChatRequest) -> Value {
    let mut body = json!({
        "model": target.upstream_model,
        "messages": openai_messages(request),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    sampling_chat(&mut body, &request.sampling);
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(openai_tool).collect::<Vec<_>>());
        body["tool_choice"] = openai_tool_choice(&request.tool_choice);
    }
    if let Some(rf) = request.requested_response_format() {
        body["response_format"] = rf;
    }
    if request.is_thinking_disabled() {
        body["reasoning_effort"] = json!("none");
    } else if let Some(eff) = request.requested_reasoning_effort() {
        body["reasoning_effort"] = json!(eff);
    }
    body
}

fn encode_anthropic(target: &Target, request: &ChatRequest) -> Value {
    let (system, messages) = anthropic_messages(request);
    let mut max = request.sampling.max_output_tokens.unwrap_or(8192);
    let mut body = json!({
        "model": target.upstream_model,
        "max_tokens": max,
        "messages": messages,
        "stream": true,
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if let Some(t) = request.sampling.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(p) = request.sampling.top_p {
        body["top_p"] = json!(p);
    }
    if !request.sampling.stop_sequences.is_empty() {
        body["stop_sequences"] = json!(request.sampling.stop_sequences);
    }
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(anthropic_tool).collect::<Vec<_>>());
        body["tool_choice"] = anthropic_tool_choice(&request.tool_choice);
    }
    if request.is_thinking_disabled() {
        body["thinking"] = json!({ "type": "disabled" });
    } else if let Some(budget) = request.requested_thinking_budget() {
        let budget = budget.max(1024);
        if max <= budget {
            max = budget.saturating_add(4096);
            body["max_tokens"] = json!(max);
        }
        if let Some(obj) = body.as_object_mut() {
            obj.remove("top_p");
            if obj
                .get("temperature")
                .and_then(Value::as_f64)
                .is_some_and(|t| (t - 1.0).abs() > f64::EPSILON)
            {
                obj.remove("temperature");
            }
        }
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
    }
    if let Some(fmt) = request.requested_anthropic_output_format() {
        body["output_config"] = json!({ "format": fmt });
    }
    sanitize_anthropic_thinking_blocks(&mut body);
    body
}

fn encode_responses(target: &Target, request: &ChatRequest) -> Value {
    let (instructions, input) = responses_input(request);
    let mut body = json!({
        "model": target.upstream_model,
        "input": input,
        "stream": true,
        "store": false,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions);
    }
    if let Some(max) = request.sampling.max_output_tokens {
        body["max_output_tokens"] = json!(max);
    }
    if let Some(t) = request.sampling.temperature {
        body["temperature"] = json!(t);
    }
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(responses_tool).collect::<Vec<_>>());
        body["tool_choice"] = responses_tool_choice(&request.tool_choice);
    }
    if let Some(fmt) = request.requested_responses_text_format() {
        body["text"] = json!({ "format": fmt });
    }
    if let Some(eff) = request.requested_reasoning_effort() {
        body["reasoning"] = json!({ "effort": eff, "summary": "auto" });
    }
    body
}

fn sampling_chat(body: &mut Value, s: &Sampling) {
    if let Some(max) = s.max_output_tokens {
        body["max_tokens"] = json!(max);
    }
    if let Some(t) = s.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(p) = s.top_p {
        body["top_p"] = json!(p);
    }
    if !s.stop_sequences.is_empty() {
        body["stop"] = json!(s.stop_sequences);
    }
}

fn data_url(mime: &str, data: &str) -> String {
    let mime = if mime.is_empty() { "image/png" } else { mime };
    format!("data:{mime};base64,{data}")
}

fn openai_media_part(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "file",
                "file": { "filename": "document.pdf", "file_url": url },
            })
        } else {
            json!({
                "type": "file",
                "file": {
                    "filename": "document.pdf",
                    "file_data": format!("data:application/pdf;base64,{}", img.data),
                },
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "image_url",
            "image_url": { "url": url },
        })
    } else {
        json!({
            "type": "image_url",
            "image_url": { "url": data_url(&img.mime_type, &img.data) },
        })
    }
}

fn anthropic_media_block(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "document",
                "source": { "type": "url", "url": url },
            })
        } else {
            json!({
                "type": "document",
                "source": {
                    "type": "base64",
                    "media_type": "application/pdf",
                    "data": img.data,
                },
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "image",
            "source": { "type": "url", "url": url },
        })
    } else {
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.effective_image_mime(),
                "data": img.data,
            },
        })
    }
}

fn responses_media_part(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "input_file",
                "file_url": url,
            })
        } else {
            json!({
                "type": "input_file",
                "filename": "document.pdf",
                "file_data": format!("data:application/pdf;base64,{}", img.data),
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "input_image",
            "image_url": url,
        })
    } else {
        json!({
            "type": "input_image",
            "image_url": data_url(&img.mime_type, &img.data),
        })
    }
}

fn openai_messages(request: &ChatRequest) -> Vec<Value> {
    let mut out = Vec::new();
    for m in &request.messages {
        match m.role {
            Role::System => out.push(json!({ "role": "system", "content": m.text })),
            Role::User => out.push(openai_user(m)),
            Role::Assistant => out.push(openai_assistant(m)),
            Role::Tool => {
                for r in &m.tool_results {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": r.tool_call_id,
                        "content": r.text,
                    }));
                }
                // OpenAI Chat 的 tool 消息只收文本。截图、读图这类工具的图/PDF 跟在后面一条 user 消息里，
                // 不然模型根本看不到它刚截的图。
                let images: Vec<&ImageInput> = m
                    .tool_results
                    .iter()
                    .flat_map(|r| r.images.iter())
                    .collect();
                if !images.is_empty() {
                    let mut parts = vec![json!({
                        "type": "text",
                        "text": "Images returned by the tool calls above:",
                    })];
                    for img in images {
                        parts.push(openai_media_part(img));
                    }
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
        }
    }
    out
}

/// 工具结果的内容：只有文本就是字符串；带图/文档就是块数组（空文本块会被拒，不放）。
fn anthropic_tool_result_content(r: &ToolResult) -> Value {
    if r.images.is_empty() {
        return json!(r.text);
    }
    let mut blocks = Vec::new();
    if !r.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": r.text }));
    }
    blocks.extend(r.images.iter().map(anthropic_media_block));
    Value::Array(blocks)
}

/// Responses 的 `function_call_output.output`：带图/文档时是 input 内容数组。
fn responses_tool_output(r: &ToolResult) -> Value {
    if r.images.is_empty() {
        return json!(r.text);
    }
    let mut parts = Vec::new();
    if !r.text.is_empty() {
        parts.push(json!({ "type": "input_text", "text": r.text }));
    }
    for img in &r.images {
        parts.push(responses_media_part(img));
    }
    Value::Array(parts)
}

fn openai_user(m: &Message) -> Value {
    if m.images.is_empty() {
        return json!({ "role": "user", "content": m.text });
    }
    let mut parts = Vec::new();
    if !m.text.is_empty() {
        parts.push(json!({ "type": "text", "text": m.text }));
    }
    for img in &m.images {
        parts.push(openai_media_part(img));
    }
    json!({ "role": "user", "content": parts })
}

fn openai_assistant(m: &Message) -> Value {
    let mut msg = json!({ "role": "assistant", "content": m.text });
    if !m.reasoning.is_empty() {
        let joined = m
            .reasoning
            .iter()
            .map(|r| r.text.as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            msg["reasoning_content"] = json!(joined);
        }
    }
    if !m.tool_calls.is_empty() {
        msg["tool_calls"] = json!(m
            .tool_calls
            .iter()
            .map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.name, "arguments": c.arguments },
            }))
            .collect::<Vec<_>>());
    }
    msg
}

fn openai_tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool_schema(tool),
        },
    })
}

/// Codex 的语法工具（`exec` / `apply_patch`）没有 JSON 参数。发给只懂 function 的上游时
/// 给一个 `{ input: string }` 的壳，回程再由序列化层拆回 custom_tool_call。
fn tool_schema(tool: &ToolDef) -> Value {
    if tool.grammar || tool.parameters.is_null() {
        return json!({
            "type": "object",
            "properties": { "input": { "type": "string" } },
            "required": ["input"],
        });
    }
    tool.parameters.clone()
}

fn openai_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(name) => json!({ "type": "function", "function": { "name": name } }),
    }
}

fn content_to_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(arr) => arr,
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": s })]
            }
        }
        _ => Vec::new(),
    }
}

fn push_anthropic_message(messages: &mut Vec<Value>, msg: Value) {
    let is_user = msg.get("role").and_then(Value::as_str) == Some("user");
    let prev_is_user = messages
        .last()
        .and_then(|p| p.get("role"))
        .and_then(Value::as_str)
        == Some("user");
    if is_user && prev_is_user {
        let prev = messages.pop().expect("prev user");
        let mut combined = content_to_blocks(prev.get("content").cloned().unwrap_or(Value::Null));
        combined.extend(content_to_blocks(
            msg.get("content").cloned().unwrap_or(Value::Null),
        ));
        let mut tool_results = Vec::new();
        let mut rest = Vec::new();
        for b in combined {
            if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                tool_results.push(b);
            } else {
                rest.push(b);
            }
        }
        tool_results.extend(rest);
        if tool_results.is_empty() {
            tool_results.push(json!({ "type": "text", "text": " " }));
        }
        messages.push(json!({ "role": "user", "content": tool_results }));
    } else {
        messages.push(msg);
    }
}

fn anthropic_messages(request: &ChatRequest) -> (String, Vec<Value>) {
    let mut system = String::new();
    let mut messages = Vec::new();
    for m in &request.messages {
        match m.role {
            Role::System => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(&m.text);
            }
            Role::User => push_anthropic_message(&mut messages, anthropic_user(m)),
            Role::Assistant => push_anthropic_message(&mut messages, anthropic_assistant(m)),
            Role::Tool => {
                let blocks: Vec<Value> = m
                    .tool_results
                    .iter()
                    .map(|r| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": r.tool_call_id,
                            "content": anthropic_tool_result_content(r),
                            "is_error": r.is_error,
                        })
                    })
                    .collect();
                if !blocks.is_empty() {
                    push_anthropic_message(
                        &mut messages,
                        json!({ "role": "user", "content": blocks }),
                    );
                }
            }
        }
    }
    (system, messages)
}

fn anthropic_user(m: &Message) -> Value {
    if m.images.is_empty() {
        if m.text.is_empty() {
            return json!({ "role": "user", "content": [{ "type": "text", "text": " " }] });
        }
        return json!({ "role": "user", "content": m.text });
    }
    let mut blocks = Vec::new();
    if !m.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.text }));
    }
    for img in &m.images {
        blocks.push(anthropic_media_block(img));
    }
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": " " }));
    }
    json!({ "role": "user", "content": blocks })
}

fn anthropic_assistant(m: &Message) -> Value {
    if m.tool_calls.is_empty() && m.reasoning.is_empty() {
        return json!({ "role": "assistant", "content": m.text });
    }
    let mut blocks = Vec::new();
    for r in &m.reasoning {
        if let Some(data) = r.redacted.as_deref().filter(|d| !d.is_empty()) {
            blocks.push(json!({ "type": "redacted_thinking", "data": data }));
        } else if !r.text.is_empty() || r.signature.is_some() {
            blocks.push(json!({
                "type": "thinking",
                "thinking": r.text,
                "signature": r.signature.clone().unwrap_or_default(),
            }));
        }
    }
    if !m.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.text }));
    }
    for c in &m.tool_calls {
        let input = serde_json::from_str::<Value>(&c.arguments).unwrap_or(json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": c.id,
            "name": c.name,
            "input": input,
        }));
    }
    json!({ "role": "assistant", "content": blocks })
}

fn anthropic_tool(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool_schema(tool),
    })
}

fn anthropic_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!({ "type": "auto" }),
        ToolChoice::None => json!({ "type": "none" }),
        ToolChoice::Required => json!({ "type": "any" }),
        ToolChoice::Tool(name) => json!({ "type": "tool", "name": name }),
    }
}

fn responses_input(request: &ChatRequest) -> (String, Vec<Value>) {
    let mut instructions = String::new();
    let mut input = Vec::new();
    for m in &request.messages {
        match m.role {
            Role::System => {
                if !instructions.is_empty() {
                    instructions.push('\n');
                }
                instructions.push_str(&m.text);
            }
            Role::User => {
                let mut content = Vec::new();
                if !m.text.is_empty() || m.images.is_empty() {
                    content.push(json!({ "type": "input_text", "text": m.text }));
                }
                for img in &m.images {
                    content.push(responses_media_part(img));
                }
                input.push(json!({ "type": "message", "role": "user", "content": content }));
            }
            Role::Assistant => {
                if !m.text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": m.text }],
                    }));
                }
                for c in &m.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": c.id,
                        "name": c.name,
                        "arguments": c.arguments,
                    }));
                }
            }
            Role::Tool => {
                for r in &m.tool_results {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": r.tool_call_id,
                        "output": responses_tool_output(r),
                    }));
                }
            }
        }
    }
    (instructions, input)
}

fn responses_tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool_schema(tool),
    })
}

fn responses_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(name) => json!({ "type": "function", "name": name }),
    }
}

struct ToolAcc {
    id: String,
    name: String,
    arguments: String,
}

struct Acc {
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    redacted_thinking: Option<String>,
    tools: Vec<ToolAcc>,
    usage: Usage,
    usage_measured: bool,
    finish: FinishReason,
    started: Instant,
    ttft: Option<Instant>,
    /// Anthropic / Responses 当前正在写参数的工具下标（兜底）。
    tool_index: Option<usize>,
    /// Responses 并行工具调用：按 `output_index` 与 `item_id` 精确对位，防止参数串台。
    resp_tool_by_output_index: HashMap<u64, usize>,
    resp_tool_by_item_id: HashMap<String, usize>,
    /// 流里报的错（HTTP 200 之后才出的那种）。
    error: Option<(UpstreamKind, u16, String)>,
    /// 豆包有状态 SSE 解析器（处理块类型、思考/正文去重、`10082` 澄清终止与 `STREAM_ERROR`）。
    doubao_state: super::doubao::DoubaoSseState,
    /// 豆包本轮是否已收到明确结束信号（`SSE_REPLY_END` 或 `block_type == 10082`）。
    doubao_finished: bool,
    /// 豆包 `SSE_ACK` 返回的会话 ID，供外层写入会话复用缓存。
    doubao_conversation_id: Option<String>,
    /// 豆包流内错误（`STREAM_ERROR` / `agent_err_real_answer`），需立即中止并返回上游错误。
    doubao_error: Option<(Option<i64>, Option<String>)>,
}

impl Acc {
    fn new(started: Instant) -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            redacted_thinking: None,
            tools: Vec::new(),
            usage: Usage::default(),
            usage_measured: false,
            finish: FinishReason::Stop,
            started,
            ttft: None,
            tool_index: None,
            resp_tool_by_output_index: HashMap::new(),
            resp_tool_by_item_id: HashMap::new(),
            error: None,
            doubao_state: super::doubao::DoubaoSseState::new(),
            doubao_finished: false,
            doubao_conversation_id: None,
            doubao_error: None,
        }
    }

    fn emitted(&self) -> bool {
        !self.text.is_empty()
            || !self.thinking.is_empty()
            || !self.tools.is_empty()
            || self.redacted_thinking.is_some()
    }

    fn mark(&mut self) {
        if self.ttft.is_none() {
            self.ttft = Some(Instant::now());
        }
    }

    fn push_text(&mut self, s: &str, on_delta: &mut dyn FnMut(Delta)) {
        if s.is_empty() {
            return;
        }
        self.mark();
        self.text.push_str(s);
        on_delta(Delta::Text(s.to_string()));
    }

    fn push_thinking(&mut self, s: &str, on_delta: &mut dyn FnMut(Delta)) {
        if s.is_empty() {
            return;
        }
        self.mark();
        self.thinking.push_str(s);
        on_delta(Delta::Thinking(s.to_string()));
    }

    fn tool_slot(&mut self, index: usize) -> &mut ToolAcc {
        self.mark();
        while self.tools.len() <= index {
            self.tools.push(ToolAcc {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
        }
        &mut self.tools[index]
    }

    fn fail(&mut self, v: &Value) {
        let message = error_message(v).unwrap_or_else(|| snippet(&v.to_string()));
        // Anthropic 的流内错误带着明确的类型，先信它。尤其是 overloaded_error：那是上游整体过载，
        // 每个号都会撞上，不能当成这个号限流去冷却、换号（会一发请求罚掉一串好号）。
        let typed = match v.pointer("/error/type").and_then(Value::as_str) {
            Some("overloaded_error") => Some((UpstreamKind::Upstream, 529)),
            Some("rate_limit_error") => Some((UpstreamKind::RateLimit, 429)),
            Some("authentication_error") => Some((UpstreamKind::Auth, 401)),
            Some("permission_error") => Some((UpstreamKind::Forbidden, 403)),
            Some("billing_error") => Some((UpstreamKind::Quota, 402)),
            Some("api_error") => Some((UpstreamKind::Upstream, 500)),
            _ => None,
        };
        let (kind, status) = typed
            .or_else(|| {
                message
                    .to_lowercase()
                    .contains("overloaded")
                    .then_some((UpstreamKind::Upstream, 529))
            })
            .unwrap_or_else(|| {
                let kind = classify(0, &message);
                (kind, status_of(kind))
            });
        self.error = Some((kind, status, message));
    }

    fn finish(&mut self, target: &Target) -> Completion {
        let tool_calls = std::mem::take(&mut self.tools)
            .into_iter()
            .filter(|t| !t.name.is_empty() || !t.arguments.is_empty())
            .map(|t| ToolCall {
                id: t.id,
                name: t.name,
                arguments: if t.arguments.is_empty() {
                    "{}".into()
                } else {
                    t.arguments
                },
            })
            .collect::<Vec<_>>();
        let finish = if !tool_calls.is_empty() {
            FinishReason::ToolCalls
        } else {
            self.finish
        };
        Completion {
            text: std::mem::take(&mut self.text),
            thinking: std::mem::take(&mut self.thinking),
            tool_calls,
            finish_reason: finish,
            usage: self.usage,
            usage_measured: self.usage_measured,
            routed_model: Some(target.upstream_model.clone()),
            ttft_ms: self
                .ttft
                .map(|t| t.duration_since(self.started).as_millis() as u64),
            turn_ms: self.started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: self.thinking_signature.take(),
            redacted_thinking: self.redacted_thinking.take(),
        }
    }
}

fn apply_piece(
    format: ApiFormat,
    event: &str,
    v: &Value,
    acc: &mut Acc,
    on_delta: &mut dyn FnMut(Delta),
) {
    match format {
        ApiFormat::OpenaiChat
        | ApiFormat::Workbuddy
        | ApiFormat::Codearts
        | ApiFormat::Copilot
        | ApiFormat::Loomy
        | ApiFormat::Quwork
        | ApiFormat::Raccoon
        | ApiFormat::Kimicode
        | ApiFormat::Trae
        | ApiFormat::Catpaw
        | ApiFormat::AmazonQuick
        | ApiFormat::QwenCode
        | ApiFormat::Iflow
        | ApiFormat::BailianCoding
        | ApiFormat::OpencodeZen => apply_chat(v, acc, on_delta),
        ApiFormat::Anthropic => apply_anthropic(event, v, acc, on_delta),
        ApiFormat::OpenaiResponses => apply_responses(event, v, acc, on_delta),
        ApiFormat::Doubao => apply_doubao(event, v, acc, on_delta),
    }
}

fn apply_doubao(event: &str, v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    let ev = event.trim();
    let piece = super::doubao::parse_sse_event_with_state(&mut acc.doubao_state, ev, v);
    if let Some(cid) = piece.conversation_id {
        acc.doubao_conversation_id = Some(cid);
    }
    if piece.error_code.is_some() || piece.error_msg.is_some() {
        acc.doubao_error = Some((piece.error_code, piece.error_msg));
        return;
    }
    if let Some(thinking) = piece.thinking {
        acc.push_thinking(&thinking, on_delta);
    }
    if let Some(text) = piece.text {
        acc.push_text(&text, on_delta);
    }
    if piece.finished {
        acc.doubao_finished = true;
        if acc.text.is_empty() {
            if let Some(brief) = piece.brief {
                acc.push_text(&brief, on_delta);
            }
        }
        acc.finish = map_finish("stop");
    }
}

fn apply_chat(v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    if v.get("error").is_some_and(|e| !e.is_null()) {
        acc.fail(v);
        return;
    }
    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
        take_openai_usage(u, acc);
    }
    let Some(choice) = v.pointer("/choices/0") else {
        return;
    };
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        acc.finish = map_finish(reason);
    }
    let delta = choice.get("delta").or_else(|| choice.get("message"));
    let Some(delta) = delta else { return };
    // DeepSeek 叫 reasoning_content，OpenRouter 叫 reasoning。
    for key in ["reasoning_content", "reasoning"] {
        if let Some(s) = delta.get(key).and_then(Value::as_str) {
            acc.push_thinking(s, on_delta);
        }
    }
    if let Some(s) = delta.get("content").and_then(Value::as_str) {
        acc.push_text(s, on_delta);
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for (pos, call) in calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map(|i| i as usize)
                .unwrap_or(pos);
            let slot = acc.tool_slot(index);
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    slot.id = id.to_string();
                }
            }
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                if !name.is_empty() {
                    slot.name = name.to_string();
                }
            }
            match call.pointer("/function/arguments") {
                Some(Value::String(args)) => slot.arguments.push_str(args),
                Some(obj @ Value::Object(_)) => {
                    if let Ok(serialized) = serde_json::to_string(obj) {
                        slot.arguments.push_str(&serialized);
                    }
                }
                _ => {}
            }
        }
    }
}

fn apply_anthropic(event: &str, v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    let kind = if event.is_empty() {
        v.get("type").and_then(Value::as_str).unwrap_or("")
    } else {
        event
    };
    match kind {
        "error" => acc.fail(v),
        "content_block_start" => {
            let block = v.get("content_block");
            match block.and_then(|b| b.get("type")).and_then(Value::as_str) {
                Some("tool_use") => {
                    let index = v
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or(acc.tools.len() as u64) as usize;
                    let slot = acc.tool_slot(index);
                    if let Some(id) = block.and_then(|b| b.get("id")).and_then(Value::as_str) {
                        slot.id = id.to_string();
                    }
                    if let Some(name) = block.and_then(|b| b.get("name")).and_then(Value::as_str) {
                        slot.name = name.to_string();
                    }
                    acc.tool_index = Some(index);
                }
                Some("redacted_thinking") => {
                    if let Some(data) = block
                        .and_then(|b| b.get("data"))
                        .and_then(Value::as_str)
                        .filter(|d| !d.is_empty())
                    {
                        acc.mark();
                        acc.redacted_thinking = Some(data.to_string());
                        on_delta(Delta::RedactedThinking(data.to_string()));
                    }
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let delta = v.get("delta");
            let ty = delta
                .and_then(|d| d.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match ty {
                "text_delta" => {
                    if let Some(s) = delta.and_then(|d| d.get("text")).and_then(Value::as_str) {
                        acc.push_text(s, on_delta);
                    }
                }
                "thinking_delta" => {
                    if let Some(s) = delta
                        .and_then(|d| d.get("thinking"))
                        .and_then(Value::as_str)
                    {
                        acc.push_thinking(s, on_delta);
                    }
                }
                "signature_delta" => {
                    if let Some(sig) = delta
                        .and_then(|d| d.get("signature"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        acc.thinking_signature = Some(sig.to_string());
                        on_delta(Delta::ThinkingSignature(sig.to_string()));
                    }
                }
                "input_json_delta" => {
                    if let Some(s) = delta
                        .and_then(|d| d.get("partial_json"))
                        .and_then(Value::as_str)
                    {
                        let index = v
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|i| i as usize)
                            .or(acc.tool_index)
                            .unwrap_or(0);
                        acc.tool_slot(index).arguments.push_str(s);
                    }
                }
                _ => {}
            }
        }
        "message_delta" => {
            if let Some(reason) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                acc.finish = match reason {
                    "max_tokens" => FinishReason::Length,
                    "tool_use" => FinishReason::ToolCalls,
                    _ => FinishReason::Stop,
                };
            }
            if let Some(u) = v.get("usage") {
                take_anthropic_usage(u, acc);
            }
        }
        "message_start" => {
            if let Some(u) = v.pointer("/message/usage") {
                take_anthropic_usage(u, acc);
            }
        }
        _ => {
            // 非流式的整段 message。
            if let Some(blocks) = v.pointer("/content").and_then(Value::as_array) {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(s) = block.get("text").and_then(Value::as_str) {
                                acc.push_text(s, on_delta);
                            }
                        }
                        Some("thinking") => {
                            if let Some(s) = block.get("thinking").and_then(Value::as_str) {
                                acc.push_thinking(s, on_delta);
                            }
                            if let Some(sig) = block
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                acc.thinking_signature = Some(sig.to_string());
                                on_delta(Delta::ThinkingSignature(sig.to_string()));
                            }
                        }
                        Some("redacted_thinking") => {
                            if let Some(data) = block
                                .get("data")
                                .and_then(Value::as_str)
                                .filter(|d| !d.is_empty())
                            {
                                acc.mark();
                                acc.redacted_thinking = Some(data.to_string());
                                on_delta(Delta::RedactedThinking(data.to_string()));
                            }
                        }
                        Some("tool_use") => {
                            let index = acc.tools.len();
                            let slot = acc.tool_slot(index);
                            slot.id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            slot.name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(input) = block.get("input") {
                                slot.arguments = input.to_string();
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(reason) = v.get("stop_reason").and_then(Value::as_str) {
                    acc.finish = match reason {
                        "max_tokens" => FinishReason::Length,
                        "tool_use" => FinishReason::ToolCalls,
                        _ => FinishReason::Stop,
                    };
                }
            }
            if let Some(u) = v.get("usage") {
                take_anthropic_usage(u, acc);
            }
        }
    }
}

fn resolve_responses_tool_slot(v: &Value, acc: &mut Acc) -> usize {
    if let Some(item_id) = v
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Some(&idx) = acc.resp_tool_by_item_id.get(item_id) {
            return idx;
        }
    }
    if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
        if let Some(&idx) = acc.resp_tool_by_output_index.get(&out_idx) {
            return idx;
        }
    }
    if v.get("item_id").is_none() && v.get("output_index").is_none() {
        if let Some(idx) = acc.tool_index {
            return idx;
        }
    }
    let idx = acc.tools.len();
    if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
        acc.resp_tool_by_output_index.insert(out_idx, idx);
    }
    if let Some(item_id) = v
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        acc.resp_tool_by_item_id.insert(item_id.to_string(), idx);
    }
    acc.tool_slot(idx);
    idx
}

fn apply_responses(event: &str, v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    let kind = if event.is_empty() {
        v.get("type").and_then(Value::as_str).unwrap_or("")
    } else {
        event
    };
    match kind {
        "error" | "response.failed" => {
            let inner = v.pointer("/response/error").unwrap_or(v);
            acc.fail(inner);
        }
        "response.output_text.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                acc.push_text(s, on_delta);
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                acc.push_thinking(s, on_delta);
            }
        }
        "response.output_item.added" => {
            let item = v.get("item");
            if item.and_then(|i| i.get("type")).and_then(Value::as_str) == Some("function_call") {
                let index = acc.tools.len();
                if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
                    acc.resp_tool_by_output_index.insert(out_idx, index);
                }
                if let Some(item_id) = item
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    acc.resp_tool_by_item_id.insert(item_id.to_string(), index);
                }
                let slot = acc.tool_slot(index);
                slot.id = item
                    .and_then(|i| i.get("call_id").or_else(|| i.get("id")))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.name = item
                    .and_then(|i| i.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                acc.tool_index = Some(index);
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                let index = resolve_responses_tool_slot(v, acc);
                acc.tool_slot(index).arguments.push_str(s);
            }
        }
        "response.function_call_arguments.done" => {
            if let Some(s) = v.get("arguments").and_then(Value::as_str) {
                let index = resolve_responses_tool_slot(v, acc);
                let slot = acc.tool_slot(index);
                if slot.arguments.is_empty() {
                    slot.arguments = s.to_string();
                }
            }
        }
        "response.completed" | "response.incomplete" => {
            let response = v.get("response").unwrap_or(v);
            finish_responses(kind, response, acc, on_delta);
        }
        _ => {
            // 非流式：整个 response 对象。
            if v.get("object").and_then(Value::as_str) == Some("response") {
                let status = v.get("status").and_then(Value::as_str).unwrap_or("");
                let kind = if status == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                finish_responses(kind, v, acc, on_delta);
            }
        }
    }
}

fn finish_responses(kind: &str, response: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    if let Some(u) = response.get("usage") {
        take_responses_usage(u, acc);
    }
    if kind == "response.incomplete" {
        acc.finish = FinishReason::Length;
    }
    // 流里已经收过增量就不再从终态里重拼一遍。
    if acc.emitted() {
        return;
    }
    let Some(items) = response.get("output").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(s) = part.get("text").and_then(Value::as_str) {
                            acc.push_text(s, on_delta);
                        }
                    }
                }
            }
            Some("function_call") => {
                let index = acc.tools.len();
                let slot = acc.tool_slot(index);
                slot.id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            _ => {}
        }
    }
}

fn take_openai_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::IncludesCache;
    acc.usage.input_tokens = num(u.get("prompt_tokens"));
    acc.usage.output_tokens = num(u.get("completion_tokens"));
    acc.usage.cache_read_tokens = num(u.pointer("/prompt_tokens_details/cached_tokens"));
    acc.usage.reasoning_tokens = num(u.pointer("/completion_tokens_details/reasoning_tokens"));
}

fn take_anthropic_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::ExcludesCache;
    if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
        acc.usage.input_tokens = n as u32;
    }
    if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
        acc.usage.output_tokens = n as u32;
    }
    if let Some(n) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
        acc.usage.cache_read_tokens = n as u32;
    }
    if let Some(n) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
        acc.usage.cache_write_tokens = n as u32;
    }
}

fn take_responses_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::IncludesCache;
    acc.usage.input_tokens = num(u.get("input_tokens"));
    acc.usage.output_tokens = num(u.get("output_tokens"));
    acc.usage.cache_read_tokens = num(u.pointer("/input_tokens_details/cached_tokens"));
    acc.usage.reasoning_tokens = num(u.pointer("/output_tokens_details/reasoning_tokens"));
}

fn num(v: Option<&Value>) -> u32 {
    v.and_then(Value::as_u64).unwrap_or(0) as u32
}

fn map_finish(reason: &str) -> FinishReason {
    match reason {
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

fn snippet(body: &str) -> String {
    body.chars().filter(|c| !c.is_control()).take(240).collect()
}

/// 各家报错的写法：`{error:{message}}`、`{error:"..."}`、`{message}`、`{msg}`、Anthropic 的
/// `{type:"error",error:{type,message}}`。
fn error_message(v: &Value) -> Option<String> {
    let pick = |v: &Value| -> Option<String> {
        v.get("message")
            .or_else(|| v.get("msg"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    match v.get("error") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(e @ Value::Object(_)) => pick(e),
        _ => pick(v),
    }
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// 同一个状态码各家意思不一样：国产中转常拿 403 说「余额不足」、拿 400 说「模型不存在」。
/// 分错类的代价是具体的——余额不足按「没权限」处理就不会换一家，模型不存在按「请求有错」
/// 处理也不会换一家。
fn classify(status: u16, message: &str) -> UpstreamKind {
    let lower = message.to_lowercase();
    let quota = [
        "insufficient",
        "quota",
        "balance",
        "credit",
        "billing",
        "extra usage",
        "exceeded your current",
        "余额",
        "额度",
        "欠费",
        "充值",
        "积分",
    ]
    .iter()
    .any(|w| lower.contains(w));
    let model = ["model", "模型"].iter().any(|w| lower.contains(w))
        && [
            "not found",
            "not exist",
            "does not exist",
            "unsupported",
            "not supported",
            "invalid model",
            "no such",
            "不存在",
            "不支持",
            "无权",
            "未开通",
        ]
        .iter()
        .any(|w| lower.contains(w));
    match status {
        401 => UpstreamKind::Auth,
        402 => UpstreamKind::Quota,
        403 if quota => UpstreamKind::Quota,
        403 => UpstreamKind::Forbidden,
        404 => UpstreamKind::ModelUnsupported,
        408 | 504 => UpstreamKind::Timeout,
        413 => UpstreamKind::BadRequest,
        429 if quota => UpstreamKind::Quota,
        429 => UpstreamKind::RateLimit,
        400 | 422 if model => UpstreamKind::ModelUnsupported,
        400 | 422 => UpstreamKind::BadRequest,
        500..=599 => UpstreamKind::Upstream,
        // 流里报的错没有状态码：按文字认。
        0 if quota => UpstreamKind::Quota,
        // 过载不在这里：它是上游整体的状态，不怪号（见 `Acc::fail`）。
        0 if lower.contains("rate") => UpstreamKind::RateLimit,
        0 if model => UpstreamKind::ModelUnsupported,
        _ => UpstreamKind::Upstream,
    }
}

fn status_of(kind: UpstreamKind) -> u16 {
    match kind {
        UpstreamKind::Auth => 401,
        UpstreamKind::Forbidden => 403,
        UpstreamKind::Quota => 402,
        UpstreamKind::RateLimit | UpstreamKind::Provider => 429,
        UpstreamKind::BadRequest => 400,
        UpstreamKind::ModelUnsupported => 404,
        UpstreamKind::Canceled => 499,
        UpstreamKind::Timeout => 504,
        UpstreamKind::Upstream => 502,
    }
}

fn net_err(target: &Target, timeout: bool, e: &dyn std::fmt::Display) -> UpstreamError {
    if timeout {
        return UpstreamError::new(
            UpstreamKind::Timeout,
            504,
            format!("供应商「{}」超时没响应", target.name),
        );
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        502,
        format!("连不上供应商「{}」：{e}", target.name),
    )
}

fn http_err(name: &str, status: u16, body: &str) -> UpstreamError {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| error_message(&v))
        .unwrap_or_else(|| snippet(body));
    let kind = classify(status, &detail);
    let message = if detail.is_empty() {
        format!("供应商「{name}」回了 {status}")
    } else {
        format!("供应商「{name}」回了 {status}：{detail}")
    };
    UpstreamError::new(kind, status, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::Message;

    fn req() -> ChatRequest {
        ChatRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![
                Message::text(Role::System, "be brief"),
                Message::text(Role::User, "ping"),
            ],
            tools: vec![ToolDef {
                name: "echo".into(),
                description: "echo".into(),
                parameters: json!({ "type": "object", "properties": {} }),
                ..ToolDef::default()
            }],
            tool_choice: ToolChoice::Auto,
            sampling: Sampling {
                max_output_tokens: Some(32),
                ..Sampling::default()
            },
            ..ChatRequest::default()
        }
    }

    fn target(format: ApiFormat, base: &str) -> Target {
        Target {
            name: "Wasu".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: base.into(),
            api_key: "sk".into(),
            format,
            auth: AuthField::AuthToken,
            upstream_model: "deepseek-v4-pro".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        }
    }

    #[test]
    fn a_web_page_or_an_empty_200_is_a_502_the_relay_can_fail_over_from() {
        assert_eq!(
            page_title("<!DOCTYPE html><html><head><TITLE>\n Just a moment...\n</TITLE></head>")
                .as_deref(),
            Some("Just a moment...")
        );
        assert_eq!(page_title("<html><body>no title</body></html>"), None);
        assert_eq!(page_title("<title></title>"), None);

        let t = target(ApiFormat::OpenaiChat, "https://relay.example");
        let empty = not_a_reply(&t, b"  \n");
        assert_eq!((empty.kind, empty.status), (UpstreamKind::Upstream, 502));
        assert!(empty.message.contains("正文是空的"));
        let junk = not_a_reply(&t, b"<html><body>login</body></html>");
        assert_eq!(junk.status, 502);
        assert!(junk.message.contains("不是接口应答"));
        assert!(junk.message.contains("login"));
    }

    #[test]
    fn chat_body_keeps_system_and_uses_the_upstream_name() {
        let t = target(ApiFormat::OpenaiChat, "https://token.wasu.cn");
        let body = encode(&t, &req());
        assert_eq!(body["model"], "deepseek-v4-pro");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "ping");
        assert_eq!(body["tools"][0]["function"]["name"], "echo");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    /// 截图 / 读图工具的结果里带图：三种格式都得把图交给模型，不能只剩一句文字。
    #[test]
    fn images_in_tool_results_reach_the_model_in_every_format() {
        let img = ImageInput {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        };
        let r = ChatRequest {
            model: "m".into(),
            messages: vec![
                Message::text(Role::User, "look"),
                Message {
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "screenshot".into(),
                        arguments: "{}".into(),
                    }],
                    ..Message::text(Role::Assistant, "")
                },
                Message {
                    tool_results: vec![ToolResult {
                        tool_call_id: "c1".into(),
                        tool_name: "screenshot".into(),
                        text: "captured".into(),
                        is_error: false,
                        images: vec![img],
                    }],
                    ..Message::text(Role::Tool, "")
                },
            ],
            ..ChatRequest::default()
        };

        let a = encode(&target(ApiFormat::Anthropic, "https://a.example"), &r);
        let content = &a["messages"][2]["content"][0]["content"];
        assert_eq!(content[0]["text"], "captured");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["data"], "AAAA");

        let o = encode(&target(ApiFormat::OpenaiChat, "https://o.example"), &r);
        let msgs = o["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["content"], "captured");
        assert_eq!(msgs[3]["role"], "user", "图跟在 tool 消息后面");
        assert_eq!(
            msgs[3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );

        let s = encode(&target(ApiFormat::OpenaiResponses, "https://s.example"), &r);
        let out = s["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .unwrap();
        assert_eq!(out["output"][0]["type"], "input_text");
        assert_eq!(out["output"][1]["type"], "input_image");
    }

    #[test]
    fn anthropic_body_lifts_system_out_of_messages() {
        let t = target(ApiFormat::Anthropic, "https://api.deepseek.com/anthropic");
        let body = encode(&t, &req());
        assert_eq!(body["system"], "be brief");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["max_tokens"], 32);
    }

    #[test]
    fn grammar_tools_get_a_string_input_shell() {
        let mut r = req();
        r.tools = vec![ToolDef {
            name: "apply_patch".into(),
            grammar: true,
            ..ToolDef::default()
        }];
        let t = target(ApiFormat::OpenaiChat, "https://x.example");
        let body = encode(&t, &r);
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["input"]["type"],
            "string"
        );
    }

    #[test]
    fn chat_sse_accumulates_text_reasoning_tools_and_usage() {
        let mut acc = Acc::new(Instant::now());
        let mut texts = Vec::new();
        let mut on = |d: Delta| {
            if let Delta::Text(t) = d {
                texts.push(t);
            }
        };
        let mut dec = SseDecoder::default();
        let events = dec.push(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"content\":\"po\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            )
            .as_bytes(),
        );
        for ev in events {
            apply_event(
                ApiFormat::OpenaiChat,
                &ev.event,
                &ev.data,
                &mut acc,
                &mut on,
            );
        }
        assert_eq!(texts, vec!["po".to_string()]);
        let t = target(ApiFormat::OpenaiChat, "https://x.example");
        let done = acc.finish(&t);
        assert_eq!(done.thinking, "think");
        assert_eq!(done.tool_calls[0].name, "echo");
        assert_eq!(done.tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.usage.input_tokens, 3);
        assert!(done.usage_measured);
    }

    #[test]
    fn an_error_inside_a_200_stream_is_noticed() {
        let mut acc = Acc::new(Instant::now());
        apply_event(
            ApiFormat::Anthropic,
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            &mut acc,
            &mut |_| {},
        );
        let (kind, status, message) = acc.error.clone().unwrap();
        // 过载是上游整体的状态：不怪号（不冷却、不换号），状态码保持 529 让客户端退避。
        assert_eq!(kind, UpstreamKind::Upstream);
        assert!(!kind.blames_account());
        assert_eq!(status, 529);
        assert_eq!(message, "Overloaded");

        let mut acc = Acc::new(Instant::now());
        apply_event(
            ApiFormat::Anthropic,
            "error",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"}}"#,
            &mut acc,
            &mut |_| {},
        );
        assert_eq!(acc.error.clone().unwrap().0, UpstreamKind::RateLimit);
    }

    #[test]
    fn rate_limit_reset_is_read_from_every_header_shape() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let one = |name: &'static str, value: &'static str| {
            move |h: &str| (h == name).then(|| value.to_string())
        };
        let at = reset_at_ms(one("retry-after", "30")).unwrap();
        assert!((at - now_ms - 30_000).abs() < 2_000, "{at}");
        let at = reset_at_ms(one("anthropic-ratelimit-unified-reset", "1900000000")).unwrap();
        assert_eq!(at, 1_900_000_000_000);
        let at = reset_at_ms(one(
            "anthropic-ratelimit-requests-reset",
            "2030-01-01T00:00:00Z",
        ))
        .unwrap();
        assert_eq!(at, 1_893_456_000_000);
        assert!(reset_at_ms(|_| None).is_none());
        assert!(reset_at_ms(one("retry-after", "soon")).is_none());
        // 5h 窗口限流同时带 5h-reset 与 7d unified-reset 时，必须按 5h 恢复时刻冷却（sub2api #8896）。
        let at_5h = reset_at_ms(|h| match h {
            "anthropic-ratelimit-unified-representative-claim" => Some("five_hour".into()),
            "anthropic-ratelimit-unified-5h-reset" => Some("1900003600".into()),
            "anthropic-ratelimit-unified-reset" => Some("1900604800".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(at_5h, 1_900_003_600_000);
    }

    #[test]
    fn domestic_relays_saying_no_balance_with_403_count_as_quota() {
        let e = http_err(
            "Wasu",
            403,
            r#"{"error":{"message":"积分余额不足，请充值或联系管理员处理","type":"new_api_error"}}"#,
        );
        assert_eq!(e.kind, UpstreamKind::Quota);
        assert!(e.message.contains("Wasu"));
        assert!(e.message.contains("积分余额不足"));
        assert_eq!(http_err("x", 403, "nope").kind, UpstreamKind::Forbidden);
        assert_eq!(
            http_err(
                "x",
                400,
                r#"{"error":{"message":"model gpt-9 does not exist"}}"#
            )
            .kind,
            UpstreamKind::ModelUnsupported
        );
        assert_eq!(
            http_err("x", 400, r#"{"error":{"message":"max_tokens too large"}}"#).kind,
            UpstreamKind::BadRequest
        );
        assert_eq!(http_err("x", 503, "busy").kind, UpstreamKind::Upstream);
    }

    #[test]
    fn claude_oauth_tune_rewrites_tools_and_injects_identity() {
        let mut body = json!({
            "model": "claude-sonnet-4-6",
            "system": "be brief",
            "messages": [{ "role": "user", "content": "hello world" }],
            "tools": [{ "name": "bash" }]
        });
        let t = Target {
            name: "Claude".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk".into(),
            format: ApiFormat::Anthropic,
            auth: AuthField::AuthToken,
            upstream_model: "claude-sonnet-4-6".into(),
            extra_headers: Vec::new(),
            claude_oauth: Some(ClaudeOauthTune {
                account_ref: "acct".into(),
                native: false,
                requested_betas: Vec::new(),
                wants_1m: false,
                pinned_device_id: None,
            }),
        };
        let map = apply_claude_oauth(&mut body, &t);
        assert_eq!(body["tools"][0]["name"], "Bash");
        assert_eq!(map.tools.restore("Bash"), "bash");
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v.contains("oauth-2025-04-20")));
        assert!(body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_entrypoint=cli; cch=00000;"));
        let uid = body["metadata"]["user_id"].as_str().unwrap();
        let parsed_uid: Value = serde_json::from_str(uid).unwrap();
        let session = map
            .extra_headers
            .iter()
            .find(|(k, _)| k == "x-claude-code-session-id")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(parsed_uid["session_id"].as_str(), Some(session));
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "x-claude-code-request-class" && v == "main"));
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "x-claude-code-prompt-id" && v.len() == 36));
        let signed = aetherhub_claude::cch::sign_anthropic_messages_body(
            &serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let signed_str = String::from_utf8(signed).unwrap();
        assert!(!signed_str.contains("cch=00000;"), "{signed_str}");
        assert!(signed_str.contains("cch="), "{signed_str}");
        let request_id = map
            .extra_headers
            .iter()
            .find(|(k, _)| k == "x-client-request-id")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(request_id.len(), 36);
    }

    #[test]
    fn count_tokens_body_keeps_the_prompt_and_drops_sampling() {
        use std::sync::Arc;

        use crate::inbound::Dialect;
        use crate::normalized::RawInbound;

        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 128000,
                    "temperature": 1,
                    "stream": false,
                    "metadata": { "user_id": "client" },
                    "system": "be brief",
                    "messages": [{ "role": "user", "content": "hello" }],
                    "thinking": { "type": "adaptive", "display": "updates" }
                })),
                stream: false,
                headers: vec![("user-agent".into(), "opencode/1.0".into())],
            }),
            ..ChatRequest::default()
        };
        let mut t = target(ApiFormat::Anthropic, "https://api.anthropic.com");
        t.upstream_model = "claude-sonnet-4-6".into();
        t.extra_headers = vec![
            ("x-stainless-timeout".into(), "600".into()),
            ("anthropic-version".into(), "2023-06-01".into()),
        ];
        t.claude_oauth = Some(ClaudeOauthTune {
            account_ref: "acct".into(),
            native: false,
            requested_betas: Vec::new(),
            wants_1m: false,
            pinned_device_id: None,
        });
        let prep = prepare_count(&t, &request);
        assert_eq!(
            prep.url,
            "https://api.anthropic.com/v1/messages/count_tokens"
        );
        assert!(prep.body.get("max_tokens").is_none());
        assert!(prep.body.get("temperature").is_none());
        assert!(prep.body.get("stream").is_none());
        assert!(prep.body.get("metadata").is_none());
        assert!(prep.body["system"].is_array());
        assert!(prep.body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_entrypoint=cli"));
        assert_eq!(prep.body["messages"][2]["content"], "hello");
        assert!(prep.body["thinking"].get("display").is_none());
        assert_eq!(prep.body["thinking"]["type"], "adaptive");
        assert!(prep
            .extra_headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v.contains("oauth-2025-04-20")));
        assert!(prep
            .extra_headers
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-stainless-timeout")));
        assert!(prep
            .forwarded
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-stainless-timeout")));
        assert!(prep
            .extra_headers
            .iter()
            .any(|(k, _)| k == "x-claude-code-session-id"));
    }

    #[test]
    fn a_non_stream_responses_object_is_read_whole() {
        let mut acc = Acc::new(Instant::now());
        apply_piece(
            ApiFormat::OpenaiResponses,
            "",
            &json!({
                "object": "response",
                "status": "completed",
                "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "hi" }] }],
                "usage": { "input_tokens": 5, "output_tokens": 1 }
            }),
            &mut acc,
            &mut |_| {},
        );
        let t = target(ApiFormat::OpenaiResponses, "https://x.example/v1");
        let done = acc.finish(&t);
        assert_eq!(done.text, "hi");
        assert_eq!(done.usage.input_tokens, 5);
        assert_eq!(done.usage.input_basis, InputBasis::IncludesCache);
    }

    #[test]
    fn sanitize_anthropic_thinking_omits_or_converts_poisoned_signatures_and_keeps_valid_ones() {
        use base64::Engine;
        let valid_sig = base64::engine::general_purpose::STANDARD
            .encode([&[0x12, 0x28][..], &[0xab; 40][..]].concat());
        let google_sig = base64::engine::general_purpose::STANDARD
            .encode([&[0x08, 0x04, 0x12, 0x28][..], &[0xcd; 40][..]].concat());
        let hex_sig = "e".repeat(64);

        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "step 1", "signature": hex_sig },
                        { "type": "tool_use", "id": "t1", "name": "read", "input": {} }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "only thought", "signature": google_sig }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "real claude", "signature": valid_sig }
                    ]
                }
            ]
        });
        sanitize_anthropic_thinking_blocks(&mut body);
        let m0 = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(m0.len(), 1);
        assert_eq!(m0[0]["type"], "tool_use");

        let m1 = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0]["type"], "text");
        assert_eq!(m1[0]["text"], "<thinking>\nonly thought\n</thinking>");

        let m2 = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(m2[0]["type"], "thinking");
        assert_eq!(m2[0]["signature"], valid_sig);
    }

    #[test]
    fn anthropic_merges_parallel_tool_turns_and_omits_empty_text_with_media() {
        let mut user_img = Message::text(Role::User, "");
        user_img.images.push(ImageInput {
            data: "UERGPQ==".into(),
            mime_type: "application/pdf".into(),
        });
        user_img.images.push(ImageInput {
            data: "https://cdn.example/pic.png".into(),
            mime_type: String::new(),
        });

        let mut asst = Message::text(Role::Assistant, "");
        asst.reasoning.push(crate::normalized::Reasoning {
            text: "parallel calls".into(),
            signature: None,
            redacted: None,
        });
        asst.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "a".into(),
            arguments: "{}".into(),
        });
        asst.tool_calls.push(ToolCall {
            id: "c2".into(),
            name: "b".into(),
            arguments: "{}".into(),
        });

        let tool1 = Message {
            tool_results: vec![ToolResult {
                tool_call_id: "c1".into(),
                tool_name: "a".into(),
                text: "r1".into(),
                is_error: false,
                images: Vec::new(),
            }],
            ..Message::text(Role::Tool, "")
        };
        let tool2 = Message {
            tool_results: vec![ToolResult {
                tool_call_id: "c2".into(),
                tool_name: "b".into(),
                text: "r2".into(),
                is_error: false,
                images: Vec::new(),
            }],
            ..Message::text(Role::Tool, "")
        };
        let follow = Message::text(Role::User, "continue");

        let r = ChatRequest {
            model: "m".into(),
            messages: vec![user_img, asst, tool1, tool2, follow],
            ..ChatRequest::default()
        };

        let anth = encode(&target(ApiFormat::Anthropic, "https://a.example"), &r);
        let msgs = anth["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "两条 Role::Tool + 紧跟的 Role::User 并成一条 user"
        );
        let u0 = msgs[0]["content"].as_array().unwrap();
        assert_eq!(u0.len(), 2, "不塞空 text 块");
        assert_eq!(u0[0]["type"], "document");
        assert_eq!(u0[0]["source"]["media_type"], "application/pdf");
        assert_eq!(u0[1]["type"], "image");
        assert_eq!(u0[1]["source"]["type"], "url");
        assert_eq!(u0[1]["source"]["url"], "https://cdn.example/pic.png");

        let merged = msgs[2]["content"].as_array().unwrap();
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0]["type"], "tool_result");
        assert_eq!(merged[1]["type"], "tool_result");
        assert_eq!(merged[2]["type"], "text");
        assert_eq!(merged[2]["text"], "continue");

        let chat = encode(&target(ApiFormat::OpenaiChat, "https://o.example"), &r);
        assert_eq!(
            chat["messages"][1]["reasoning_content"], "parallel calls",
            "DeepSeek / Kimi 工具续轮必须带回 reasoning_content"
        );
        assert_eq!(chat["messages"][0]["content"][0]["type"], "file");
        assert_eq!(chat["messages"][0]["content"][1]["type"], "image_url");

        let resp = encode(&target(ApiFormat::OpenaiResponses, "https://r.example"), &r);
        assert_eq!(resp["input"][0]["content"][0]["type"], "input_file");
        assert_eq!(resp["input"][0]["content"][1]["type"], "input_image");
    }

    #[test]
    fn parallel_responses_tool_deltas_do_not_scramble_arguments() {
        let mut acc = Acc::new(Instant::now());
        for ev in [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": "fc_a", "call_id": "call_a", "type": "function_call", "name": "read" }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "id": "fc_b", "call_id": "call_b", "type": "function_call", "name": "write" }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_a",
                "output_index": 0,
                "delta": "{\"p\":\"a\"}"
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_b",
                "output_index": 1,
                "delta": "{\"p\":\"b\"}"
            }),
        ] {
            apply_piece(ApiFormat::OpenaiResponses, "", &ev, &mut acc, &mut |_| {});
        }
        let done = acc.finish(&target(ApiFormat::OpenaiResponses, "https://r.example"));
        assert_eq!(done.tool_calls.len(), 2);
        assert_eq!(done.tool_calls[0].id, "call_a");
        assert_eq!(done.tool_calls[0].arguments, "{\"p\":\"a\"}");
        assert_eq!(done.tool_calls[1].id, "call_b");
        assert_eq!(done.tool_calls[1].arguments, "{\"p\":\"b\"}");
    }

    #[test]
    fn encode_chat_emits_reasoning_effort_none_and_sanitizes_for_builtin_pools() {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::text(Role::User, "hello")],
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({ "thinking": { "type": "disabled" } })),
                stream: true,
                headers: Vec::new(),
            }),
            ..ChatRequest::default()
        };

        // 1. Loomy -> 保留标准 snake_case reasoning_effort: "none"（清理非标准 thinking 字段）
        let loomy_t = target(ApiFormat::Loomy, "https://loomy.example");
        let mut loomy_body = encode(&loomy_t, &req);
        assert_eq!(loomy_body["reasoning_effort"], "none");
        sanitize_provider_body(&loomy_t, &mut loomy_body);
        assert_eq!(loomy_body["reasoning_effort"], "none");
        assert!(loomy_body.get("thinking").is_none());
        assert_eq!(loomy_body["messages"][0]["content"], "hello");

        // 1b. WorkBuddy -> 经 workbuddy::sanitize_chat_body 清洗
        let wb_t = target(ApiFormat::Workbuddy, "https://www.codebuddy.ai/v2");
        let mut wb_body = encode(&wb_t, &req);
        sanitize_provider_body(&wb_t, &mut wb_body);
        assert!(wb_body.get("model").is_some());

        // 2. QuWork -> thinking: {type: disabled}
        let qw_t = target(ApiFormat::Quwork, "https://qw.example");
        let mut qw_body = encode(&qw_t, &req);
        sanitize_provider_body(&qw_t, &mut qw_body);
        assert!(qw_body.get("reasoning_effort").is_none());
        assert_eq!(qw_body["thinking"], json!({ "type": "disabled" }));

        // 3. Raccoon (sn-deepseek-*) -> raccoon_thinking_level: "off"
        let mut rac_t = target(ApiFormat::Raccoon, "https://rac.example");
        rac_t.upstream_model = "sn-deepseek-v4-1-flash-1214".into();
        let mut rac_body = encode(&rac_t, &req);
        sanitize_provider_body(&rac_t, &mut rac_body);
        assert!(rac_body.get("reasoning_effort").is_none());
        assert_eq!(rac_body["raccoon_thinking_level"], "off");

        // 4. KimiCode -> thinking: {type: disabled}
        let kimi_t = target(ApiFormat::Kimicode, "https://kimi.example");
        let mut kimi_body = encode(&kimi_t, &req);
        sanitize_provider_body(&kimi_t, &mut kimi_body);
        assert!(kimi_body.get("reasoning_effort").is_none());
        assert_eq!(kimi_body["thinking"], json!({ "type": "disabled" }));

        // 5. CodeArts -> developer -> system, strips store
        let ca_t = target(ApiFormat::Codearts, "https://ca.example");
        let mut ca_body = json!({
            "model": "glm-5.3-flash",
            "store": true,
            "messages": [{ "role": "developer", "content": "sys" }]
        });
        sanitize_provider_body(&ca_t, &mut ca_body);
        assert!(ca_body.get("store").is_none());
        assert_eq!(ca_body["messages"][0]["role"], "system");
    }

    #[test]
    fn apply_chat_accepts_json_object_tool_arguments_and_doubao_preserves_tools_and_state() {
        let mut acc = Acc::new(Instant::now());
        let mut noop = |_d: Delta| {};
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_obj_1",
                        "function": {
                            "name": "search",
                            "arguments": { "query": "rust", "limit": 5 }
                        }
                    }]
                }
            }]
        });
        apply_chat(&chunk, &mut acc, &mut noop);
        let done = acc.finish(&target(ApiFormat::Workbuddy, "https://www.codebuddy.cn"));
        assert_eq!(done.tool_calls.len(), 1);
        let parsed_args: Value = serde_json::from_str(&done.tool_calls[0].arguments).unwrap();
        assert_eq!(parsed_args["query"], "rust");
        assert_eq!(parsed_args["limit"], 5);

        // Doubao encode preserves assistant tool_calls (even with empty content) and tool results
        let mut assistant_msg = Message::text(Role::Assistant, "");
        assistant_msg.tool_calls.push(ToolCall {
            id: "tc_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        });
        let mut tool_msg = Message::text(Role::Tool, "");
        tool_msg.tool_results.push(ToolResult {
            tool_call_id: "tc_1".into(),
            tool_name: "read_file".into(),
            text: "fn main() {}".into(),
            is_error: false,
            images: Vec::new(),
        });
        let req = ChatRequest {
            model: "doubao-seed-2.0-pro".into(),
            messages: vec![
                Message::text(Role::System, "Be concise."),
                Message::text(Role::User, "Inspect a.rs"),
                assistant_msg,
                tool_msg,
                Message::text(Role::User, "Summarize it."),
            ],
            ..ChatRequest::default()
        };
        let mut db_t = target(ApiFormat::Doubao, "https://www.doubao.com");
        db_t.scope_key = Some("doubao:test_wire_conv".into());
        let body = encode_doubao(&db_t, &req);
        let prompt_str = body.to_string();
        assert!(
            prompt_str.contains("read_file"),
            "missing assistant tool_call in doubao prompt: {prompt_str}"
        );
        assert!(
            prompt_str.contains("fn main()"),
            "missing tool result in doubao prompt: {prompt_str}"
        );
        assert!(
            prompt_str.contains("Summarize it."),
            "missing latest user turn: {prompt_str}"
        );

        // Doubao stateful SSE captures conversation_id, STREAM_ERROR, and block_type 10082 finish
        let mut db_acc = Acc::new(Instant::now());
        apply_doubao(
            "SSE_ACK",
            &json!({ "ack_client_meta": { "conversation_id": "conv_live_99" } }),
            &mut db_acc,
            &mut noop,
        );
        assert_eq!(
            db_acc.doubao_conversation_id.as_deref(),
            Some("conv_live_99")
        );

        apply_doubao(
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_value": {
                        "content_block": [{
                            "block_type": 10082,
                            "content": { "interaction_ask_block": { "title": "请确认需求" } }
                        }]
                    }
                }]
            }),
            &mut db_acc,
            &mut noop,
        );
        assert!(db_acc.doubao_finished);
        assert!(db_acc.text.contains("请确认需求"));

        let mut err_acc = Acc::new(Instant::now());
        apply_doubao(
            "STREAM_ERROR",
            &json!({ "error_code": 710020202, "error_msg": "context too long" }),
            &mut err_acc,
            &mut noop,
        );
        assert_eq!(
            err_acc.doubao_error.as_ref().and_then(|(c, _)| *c),
            Some(710020202)
        );
    }

    #[test]
    fn encode_doubao_keeps_conversation_id_stateless_even_when_cached() {
        let scope = "doubao:test_stateless_conv";
        let model_key = super::super::doubao::resolve_model_key("doubao-seed-2.0-pro");
        super::super::doubao::record_conversation_id(scope, &model_key, "conv_stale_shared_1");
        let mut db_t = target(ApiFormat::Doubao, "https://www.doubao.com");
        db_t.scope_key = Some(scope.into());
        db_t.upstream_model = "doubao-seed-2.0-pro".into();
        let req = ChatRequest {
            model: "doubao-seed-2.0-pro".into(),
            messages: vec![Message::text(Role::User, "hello")],
            ..ChatRequest::default()
        };
        let body = encode_doubao(&db_t, &req);
        let conv = body
            .get("conversation_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            conv != "conv_stale_shared_1",
            "encode_doubao must not reuse shared cached conversation_id: {body}"
        );
        super::super::doubao::clear_conversation_id(scope, &model_key);
    }
}
