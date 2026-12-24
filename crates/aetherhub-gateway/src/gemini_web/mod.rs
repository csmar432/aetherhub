//! Gemini 网页协议后端。和反重力通道互不共用账号、端点、凭证。

use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{GeneratedImage, ImageRequest};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Message, Role,
    ToolCall, ToolChoice, Usage,
};
use crate::upstream::{DeltaSink, Upstream};
use aetherhub_gemini_web::protocol::{
    normalize_cookie, parse_tool_calls, strip_artifacts, FollowUp,
};
use aetherhub_gemini_web::session;
use aetherhub_gemini_web::{GeminiWebAccount, GeminiWebService, IMAGE_MODEL};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 单个账号在内存里缓存轮转后 Cookie 的有效时长（`__Secure-1PSIDTS` 约 30 分钟过期，取一半余量）。
const SESSION_COOKIE_TTL: Duration = Duration::from_secs(15 * 60);
const TOOL_FENCE: &str = "```tool_call";

#[derive(Clone)]
struct CachedCookie {
    /// 生成这份缓存时的原始归一化凭证（用户在后台换绑新 Cookie 时据此自动失效）。
    source_cookie: String,
    /// 最近一次轮转 / 请求后的有效 Cookie。
    cookie: String,
    refreshed_at: Instant,
}

pub struct GeminiWebUpstream {
    accounts: Arc<GeminiWebService>,
    /// 上一轮网页会话。键是「不含最后一条新消息」的历史指纹。
    conversations: Mutex<HashMap<String, StoredConv>>,
    /// 按账号（小写 label）缓存有效会话 Cookie，省去每轮重复 `RotateCookies` + `GET /app`。
    sessions: Mutex<HashMap<String, CachedCookie>>,
    /// 按账号串行化 Cookie 刷新，避免并发请求同时轮转同一个号的 `__Secure-1PSIDTS`。
    account_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

struct StoredConv {
    follow: FollowUp,
    at: Instant,
}

impl GeminiWebUpstream {
    pub fn new(accounts: Arc<GeminiWebService>) -> Self {
        Self {
            accounts,
            conversations: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            account_locks: Mutex::new(HashMap::new()),
        }
    }
}

impl Upstream for GeminiWebUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let started = Instant::now();
            let (original_cookie, mut cookie, from_cache) =
                self.acquire_cookie(credential, false).await;
            let parent = history_key(&request.messages, true);
            let follow = self.recall(&parent);
            let prompt = match &follow {
                Some(_) => latest_turn(request),
                None => render_prompt(request, true),
            };
            let emitted = std::sync::atomic::AtomicBool::new(false);
            let ttft_ms: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
            let mut sink = |d: Delta| {
                emitted.store(true, std::sync::atomic::Ordering::Relaxed);
                let mut slot = ttft_ms.lock().expect("ttft");
                if slot.is_none() {
                    *slot = Some(started.elapsed().as_millis() as u64);
                }
                drop(slot);
                on_delta(d);
            };
            let http = crate::outbound::http_client_for_account(&format!(
                "gemini-web:{}",
                credential.label.trim().to_ascii_lowercase()
            ));
            let mut run = self
                .drive(&http, request, &cookie, &prompt, follow.as_ref(), &mut sink)
                .await;
            if let Err(err) = &run {
                if err.kind == UpstreamKind::Auth
                    && from_cache
                    && !emitted.load(std::sync::atomic::Ordering::Relaxed)
                {
                    self.evict_cookie(&credential.label);
                    let (_, fresh_cookie, _) = self.acquire_cookie(credential, true).await;
                    cookie = fresh_cookie;
                    run = self
                        .drive(&http, request, &cookie, &prompt, follow.as_ref(), &mut sink)
                        .await;
                }
            }
            let output = match run {
                Ok(output) => output,
                Err(err)
                    if follow.is_some()
                        && err.kind != UpstreamKind::Auth
                        && !emitted.load(std::sync::atomic::Ordering::Relaxed) =>
                {
                    self.forget(&parent);
                    match self
                        .drive(
                            &http,
                            request,
                            &cookie,
                            &render_prompt(request, true),
                            None,
                            &mut sink,
                        )
                        .await
                    {
                        Ok(output) => output,
                        Err(err2) => {
                            if err2.kind == UpstreamKind::Auth {
                                self.evict_cookie(&credential.label);
                                self.note_auth_failed(&credential.label, &err2.message);
                            }
                            return Err(err2);
                        }
                    }
                }
                Err(err) => {
                    if err.kind == UpstreamKind::Auth {
                        self.evict_cookie(&credential.label);
                        self.note_auth_failed(&credential.label, &err.message);
                    }
                    return Err(err);
                }
            };
            self.record_cookie(&credential.label, &original_cookie, &output.cookie);
            let text = output.text.clone();
            let (clean, parsed) = parse_tool_calls(&text);
            let tool_calls = parsed
                .into_iter()
                .map(|call| ToolCall {
                    id: format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
                    name: call.name,
                    arguments: call.arguments,
                })
                .collect::<Vec<_>>();
            let assistant_text = if tool_calls.is_empty() && clean.is_empty() {
                text.clone()
            } else {
                clean
            };
            if let Some(next) = output.follow.clone() {
                let child = child_key(&request.messages, &assistant_text, &tool_calls);
                self.remember(child, next);
            }
            let finish = if tool_calls.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            };
            let input = request
                .messages
                .iter()
                .map(|m| estimate_tokens(&m.text))
                .sum();
            let recorded_ttft = *ttft_ms.lock().expect("ttft");
            Ok(Completion {
                text: assistant_text,
                thinking: output.thinking,
                tool_calls,
                finish_reason: finish,
                usage: Usage {
                    input_tokens: input,
                    output_tokens: estimate_tokens(&text),
                    input_basis: InputBasis::Unspecified,
                    ..Usage::default()
                },
                usage_measured: false,
                routed_model: Some(output.upstream_model.unwrap_or(request.model.clone())),
                ttft_ms: recorded_ttft,
                turn_ms: started.elapsed().as_millis() as u64,
                raw_response: None,
                thinking_signature: None,
                redacted_thinking: None,
            })
        })
    }

    /// 出**一张**图：开着网页的「生成图片」工具发一轮，从回复里取第一张图，再带登录态把原图拉回来。
    ///
    /// 网页版只做文生图：上传参考图要走另一套上传协议，这里没接，带了参考图就明说。
    /// 尺寸也由 Gemini 自己定，`size` 管不到（网关会在响应头里说「已忽略」）。
    fn image<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ImageRequest,
    ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
        Box::pin(async move {
            if !request.references.is_empty() || request.mask.is_some() {
                return Err(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    "Gemini 网页这条路只做文生图，不支持改图；要改图用 Antigravity 或 gpt-image-2",
                ));
            }
            let asked = request.model.trim();
            if !(asked.is_empty()
                || asked.eq_ignore_ascii_case("auto")
                || aetherhub_gemini_web::is_image_model(asked))
            {
                return Err(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("{asked} 不是 Gemini 网页的出图模型；出图用 {IMAGE_MODEL}"),
                ));
            }
            let http = crate::outbound::http_client_for_account(&format!(
                "gemini-web:{}",
                credential.label.trim().to_ascii_lowercase()
            ));
            let (original_cookie, cookie, from_cache) =
                self.acquire_cookie(credential, false).await;
            let mut gen = session::generate(
                &http,
                &cookie,
                IMAGE_MODEL,
                &request.prompt,
                None,
                &mut |_, _| {},
            )
            .await
            .map_err(web_error);
            if let Err(err) = &gen {
                if err.kind == UpstreamKind::Auth && from_cache {
                    self.evict_cookie(&credential.label);
                    let (_, fresh_cookie, _) = self.acquire_cookie(credential, true).await;
                    gen = session::generate(
                        &http,
                        &fresh_cookie,
                        IMAGE_MODEL,
                        &request.prompt,
                        None,
                        &mut |_, _| {},
                    )
                    .await
                    .map_err(web_error);
                }
            }
            let output = match gen {
                Ok(output) => output,
                Err(err) => {
                    if err.kind == UpstreamKind::Auth {
                        self.evict_cookie(&credential.label);
                        self.note_auth_failed(&credential.label, &err.message);
                    }
                    return Err(err);
                }
            };
            self.record_cookie(&credential.label, &original_cookie, &output.cookie);
            let Some(first) = output.images.first() else {
                let said: String = strip_artifacts(&output.text).chars().take(300).collect();
                return Err(if said.trim().is_empty() {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "Gemini 网页这一轮没给图，也没说原因",
                    )
                } else {
                    // 多半是内容策略拒了，或者今天的出图次数用完了：模型的原话最说得清。
                    UpstreamError::new(
                        UpstreamKind::BadRequest,
                        400,
                        format!("Gemini 没有出图，只回了一段话：{said}"),
                    )
                });
            };
            // 图已经画出来了、只是没拉回来：这一步失败不算号的问题，不把号标成登录失效。
            let (bytes, mime) = session::download_image(&output.cookie, &first.url)
                .await
                .map_err(|err| UpstreamError::new(UpstreamKind::Upstream, 502, err))?;
            let size = crate::images::measure(&bytes);
            tracing::info!(
                %mime,
                size = %size.map(|(w, h)| format!("{w}x{h}")).unwrap_or_else(|| "未知".into()),
                "Gemini 网页出图"
            );
            Ok(GeneratedImage {
                b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                mime,
                size,
                revised_prompt: None,
            })
        })
    }
}

/// 网页那边的错误一律是一句话：认出登录态失效的那几种换号，其余算上游的问题。
fn web_error(err: String) -> UpstreamError {
    let auth = err.contains("Cookie") || err.contains("令牌") || err.contains("失效");
    if auth {
        UpstreamError::new(UpstreamKind::Auth, 401, err)
    } else {
        UpstreamError::new(UpstreamKind::Upstream, 502, err)
    }
}

impl GeminiWebUpstream {
    fn account_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.account_locks.lock().expect("gemini web account locks");
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn cached_cookie_for(&self, key: &str, original: &str, now: Instant) -> Option<String> {
        let map = self.sessions.lock().expect("gemini web sessions");
        let entry = map.get(key)?;
        if now.saturating_duration_since(entry.refreshed_at) >= SESSION_COOKIE_TTL {
            return None;
        }
        if entry.source_cookie != original && entry.cookie != original {
            return None;
        }
        Some(entry.cookie.clone())
    }

    async fn acquire_cookie(
        &self,
        credential: &Credential,
        force_refresh: bool,
    ) -> (String, String, bool) {
        let key = credential.label.trim().to_ascii_lowercase();
        let original = normalize_cookie(&credential.access_token);
        let lock = self.account_lock(&key);
        let _guard = lock.lock().await;
        if !force_refresh {
            if let Some(cached) = self.cached_cookie_for(&key, &original, Instant::now()) {
                return (original, cached, true);
            }
        }
        let http = crate::outbound::http_client_for_account(&format!("gemini-web:{key}"));
        let rotated = session::refresh_session(&http, &original).await;
        self.sessions.lock().expect("gemini web sessions").insert(
            key,
            CachedCookie {
                source_cookie: original.clone(),
                cookie: rotated.clone(),
                refreshed_at: Instant::now(),
            },
        );
        (original, rotated, false)
    }

    fn record_cookie(&self, label: &str, original_normalized: &str, final_cookie: &str) {
        if final_cookie.is_empty() {
            return;
        }
        let key = label.trim().to_ascii_lowercase();
        {
            let mut map = self.sessions.lock().expect("gemini web sessions");
            let refreshed_at = map
                .get(&key)
                .map(|c| c.refreshed_at)
                .unwrap_or_else(Instant::now);
            map.insert(
                key,
                CachedCookie {
                    source_cookie: final_cookie.to_string(),
                    cookie: final_cookie.to_string(),
                    refreshed_at,
                },
            );
        }
        if should_persist_cookie(original_normalized, final_cookie) {
            self.keep_cookie(label, final_cookie);
        }
    }

    fn evict_cookie(&self, label: &str) {
        let key = label.trim().to_ascii_lowercase();
        self.sessions
            .lock()
            .expect("gemini web sessions")
            .remove(&key);
    }

    /// 网页换过票，把新的登录态写回这个号，下一轮接着用。
    fn keep_cookie(&self, label: &str, cookie: &str) {
        let id = account_id(&self.accounts, label);
        if !id.is_empty() {
            let _ = self.accounts.update_cookie(&id, cookie);
        }
    }

    fn note_auth_failed(&self, label: &str, message: &str) {
        let id = account_id(&self.accounts, label);
        if !id.is_empty() {
            let _ = self.accounts.mark_auth_failed(&id, message);
        }
    }

    async fn drive(
        &self,
        http: &reqwest::Client,
        request: &ChatRequest,
        cookie: &str,
        prompt: &str,
        follow: Option<&FollowUp>,
        on_delta: DeltaSink<'_>,
    ) -> Result<session::TurnOutput, UpstreamError> {
        let mut shown = String::new();
        let mut raw = String::new();
        let output = session::generate(
            http,
            cookie,
            &request.model,
            prompt,
            follow,
            &mut |thinking, delta| {
                if thinking {
                    on_delta(Delta::Thinking(delta));
                    return;
                }
                raw.push_str(&delta);
                let safe = visible_text(&raw, false);
                if safe.len() > shown.len() && safe.starts_with(&shown) {
                    let piece = safe[shown.len()..].to_string();
                    shown = safe;
                    if !piece.is_empty() {
                        on_delta(Delta::Text(piece));
                    }
                }
            },
        )
        .await
        .map_err(web_error)?;
        let final_safe = visible_text(&raw, true);
        if final_safe.len() > shown.len() && final_safe.starts_with(&shown) {
            let tail = final_safe[shown.len()..].to_string();
            if !tail.is_empty() {
                on_delta(Delta::Text(tail));
            }
        }
        Ok(output)
    }

    fn recall(&self, key: &str) -> Option<FollowUp> {
        if key.is_empty() {
            return None;
        }
        let mut map = self.conversations.lock().expect("gemini web conversations");
        map.retain(|_, conv| conv.at.elapsed() < std::time::Duration::from_secs(90 * 60));
        map.get(key).map(|conv| conv.follow.clone())
    }

    fn remember(&self, key: String, follow: FollowUp) {
        if key.is_empty() {
            return;
        }
        self.conversations
            .lock()
            .expect("gemini web conversations")
            .insert(
                key,
                StoredConv {
                    follow,
                    at: Instant::now(),
                },
            );
    }

    fn forget(&self, key: &str) {
        self.conversations
            .lock()
            .expect("gemini web conversations")
            .remove(key);
    }
}

fn should_persist_cookie(original_normalized: &str, final_cookie: &str) -> bool {
    !final_cookie.trim().is_empty() && final_cookie != original_normalized
}

fn partial_tool_fence_suffix_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let pat = TOOL_FENCE.as_bytes();
    let max = (pat.len() - 1).min(bytes.len());
    for n in (1..=max).rev() {
        let start = bytes.len() - n;
        if s.is_char_boundary(start) && bytes[start..] == pat[..n] {
            return n;
        }
    }
    0
}

fn visible_text(raw: &str, eof: bool) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find(TOOL_FENCE) {
        out.push_str(&rest[..start]);
        let after = &rest[start + TOOL_FENCE.len()..];
        if let Some(end) = after.find("```") {
            rest = &after[end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    if eof {
        out.push_str(rest);
    } else {
        let hold = partial_tool_fence_suffix_len(rest);
        out.push_str(&rest[..rest.len() - hold]);
    }
    out
}

fn latest_turn(request: &ChatRequest) -> String {
    let Some(last) = request.messages.last() else {
        return String::new();
    };
    if last.role == Role::Tool {
        let mut start = request.messages.len();
        while start > 0 && request.messages[start - 1].role == Role::Tool {
            start -= 1;
        }
        return request.messages[start..]
            .iter()
            .flat_map(|m| &m.tool_results)
            .map(|result| format!("[Tool result for {}]: {}", result.tool_name, result.text))
            .collect::<Vec<_>>()
            .join("\n");
    }
    last.text.clone()
}

fn render_prompt(request: &ChatRequest, with_tools: bool) -> String {
    let mut parts = Vec::new();
    if with_tools && !request.tools.is_empty() && !matches!(request.tool_choice, ToolChoice::None) {
        let defs = serde_json::to_string_pretty(
            &request
                .tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        let rule = match &request.tool_choice {
            ToolChoice::Required => {
                "You MUST call one of the tools. Reply with the tool_call block and nothing else."
                    .to_string()
            }
            ToolChoice::Tool(name) => format!(
                "You MUST call the tool {name}. Reply with the tool_call block and nothing else."
            ),
            _ => "Only use tool_call blocks when needed.".to_string(),
        };
        parts.push(format!(
            "[System instruction]: You have access to tools. To call a tool, respond with:\n```tool_call\n{{\"name\": \"func_name\", \"arguments\": {{}}}}\n```\n{rule}\n\nAvailable tools:\n{defs}"
        ));
    }
    for message in &request.messages {
        match message.role {
            Role::System => parts.push(format!("[System instruction]: {}", message.text)),
            Role::Assistant => {
                let mut body = message.text.clone();
                for call in &message.tool_calls {
                    body.push_str(&format!(
                        "\n```tool_call\n{{\"name\": \"{}\", \"arguments\": {}}}\n```",
                        call.name, call.arguments
                    ));
                }
                if !body.trim().is_empty() {
                    parts.push(format!("[Assistant]: {body}"));
                }
            }
            Role::Tool => {
                for result in &message.tool_results {
                    parts.push(format!(
                        "[Tool result for {}]: {}",
                        result.tool_name, result.text
                    ));
                }
            }
            Role::User => {
                if !message.text.is_empty() {
                    parts.push(message.text.clone());
                }
            }
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n\n")
}

fn history_key(messages: &[Message], drop_last: bool) -> String {
    let end = if drop_last && !messages.is_empty() {
        if messages.last().is_some_and(|m| m.role == Role::Tool) {
            let mut idx = messages.len();
            while idx > 0 && messages[idx - 1].role == Role::Tool {
                idx -= 1;
            }
            idx
        } else {
            messages.len() - 1
        }
    } else {
        messages.len()
    };
    if end == 0 {
        return String::new();
    }
    fingerprint(&messages[..end])
}

fn child_key(messages: &[Message], assistant_text: &str, tool_calls: &[ToolCall]) -> String {
    let mut full = messages.to_vec();
    let mut reply = Message::text(Role::Assistant, assistant_text);
    reply.tool_calls = tool_calls.to_vec();
    full.push(reply);
    fingerprint(&full)
}

fn canonical_json(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw.trim())
        .map(|v| v.to_string())
        .unwrap_or_else(|_| raw.trim().to_string())
}

fn fingerprint(messages: &[Message]) -> String {
    let mut raw = String::new();
    for message in messages {
        if message.role == Role::Assistant
            && message.text.trim().is_empty()
            && message.tool_calls.is_empty()
        {
            continue;
        }
        raw.push_str(role_name(message.role));
        raw.push('\u{1f}');
        if message.role == Role::Assistant {
            raw.push_str(message.text.trim());
        } else {
            raw.push_str(&message.text);
        }
        for call in &message.tool_calls {
            raw.push('\u{1f}');
            raw.push_str(call.name.trim());
            raw.push('\u{1f}');
            raw.push_str(&canonical_json(&call.arguments));
        }
        for result in &message.tool_results {
            raw.push('\u{1f}');
            raw.push_str(&result.tool_name);
            raw.push_str(&result.text);
        }
        raw.push('\u{1e}');
    }
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn find_account_id(list: &[GeminiWebAccount], label: &str) -> Option<String> {
    list.iter()
        .find(|account| {
            account.label.eq_ignore_ascii_case(label)
                || account
                    .email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(label))
        })
        .map(|account| account.id.as_str().to_string())
}

fn account_id(accounts: &GeminiWebService, label: &str) -> String {
    accounts
        .list()
        .ok()
        .and_then(|list| find_account_id(&list, label))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::ToolResult;
    use aetherhub_core::GeminiWebAccountId;
    use aetherhub_gemini_web::GeminiWebStatus;

    fn sample_account(id: &str, label: &str, email: Option<&str>) -> GeminiWebAccount {
        GeminiWebAccount {
            id: GeminiWebAccountId::from_raw(id),
            account_ref: id.into(),
            email: email.map(str::to_string),
            status: GeminiWebStatus::Active,
            enabled: true,
            note: None,
            label: label.into(),
            has_refresh: true,
            last_error: None,
            last_checked_at: None,
            access_expires_at: None,
            tier: None,
            created_at: "2026-11-18T00:00:00Z".into(),
            updated_at: "2026-11-18T00:00:00Z".into(),
        }
    }

    #[test]
    fn account_id_lookup_is_case_insensitive_on_label_and_email() {
        let list = vec![sample_account(
            "gw-1",
            "AliceProd",
            Some("Alice.Smith@Example.com"),
        )];
        assert_eq!(find_account_id(&list, "aliceprod").as_deref(), Some("gw-1"));
        assert_eq!(
            find_account_id(&list, "alice.smith@example.com").as_deref(),
            Some("gw-1")
        );
        assert_eq!(find_account_id(&list, "other"), None);
    }

    #[test]
    fn visible_text_streams_markdown_code_fences_without_freezing_and_hides_tool_calls() {
        let mut raw = String::new();
        let mut shown = String::new();
        let mut emitted = Vec::new();
        for chunk in [
            "Here is Rust:\n",
            "``",
            "`",
            "rust\n",
            "fn main() { println!(\"hi\"); }\n",
            "```",
        ] {
            raw.push_str(chunk);
            let safe = visible_text(&raw, false);
            if safe.len() > shown.len() && safe.starts_with(&shown) {
                let delta = safe[shown.len()..].to_string();
                shown = safe;
                emitted.push(delta);
            }
        }
        // 代码块正文在闭合 ``` 到达前就已经实时流出，没有被奇偶围栏锁死。
        assert!(
            shown.contains("fn main()"),
            "normal ```rust block must stream before closing fence: {shown:?}"
        );
        let final_safe = visible_text(&raw, true);
        if final_safe.len() > shown.len() && final_safe.starts_with(&shown) {
            emitted.push(final_safe[shown.len()..].to_string());
        }
        assert_eq!(
            emitted.concat(),
            "Here is Rust:\n```rust\nfn main() { println!(\"hi\"); }\n```"
        );

        // ```tool_call 块及其末尾半截前缀绝不能漏给客户端正文。
        let mut tool_raw = String::new();
        let mut tool_shown = String::new();
        for chunk in [
            "Checking files.\n",
            "```tool",
            "_call\n{\"name\":\"ls\",\"arguments\":{\"path\":\".\"}}\n",
            "```",
        ] {
            tool_raw.push_str(chunk);
            let safe = visible_text(&tool_raw, false);
            assert!(!safe.contains("tool_call") && !safe.contains("arguments"));
            if safe.len() > tool_shown.len() && safe.starts_with(&tool_shown) {
                tool_shown = safe;
            }
        }
        let end_safe = visible_text(&tool_raw, true);
        assert_eq!(end_safe, "Checking files.\n");
    }

    #[test]
    fn child_key_matches_next_turn_history_key_across_tool_calls_and_parallel_results() {
        let turn1_msgs = vec![Message::text(Role::User, "inspect Cargo.toml")];
        let upstream_reply =
            "Let me read it.\n```tool_call\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}\n```";
        let (clean, parsed) = parse_tool_calls(upstream_reply);
        let calls: Vec<ToolCall> = parsed
            .into_iter()
            .map(|c| ToolCall {
                id: "call_1".into(),
                name: c.name,
                arguments: c.arguments,
            })
            .collect();
        let saved_child = child_key(&turn1_msgs, &clean, &calls);

        // 下一轮客户端带回 assistant(text + tool_calls，参数 JSON 空白不同) + 两条并行 Role::Tool 结果。
        let mut replay_asst = Message::text(Role::Assistant, "Let me read it.");
        replay_asst.tool_calls = vec![ToolCall {
            id: "different_id_from_client".into(),
            name: "read_file".into(),
            arguments: "{ \"path\" : \"Cargo.toml\" }".into(),
        }];
        let mut tool_msg_1 = Message::text(Role::Tool, "");
        tool_msg_1.tool_results.push(ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "read_file".into(),
            text: "[package]".into(),
            ..Default::default()
        });
        let mut tool_msg_2 = Message::text(Role::Tool, "");
        tool_msg_2.tool_results.push(ToolResult {
            tool_call_id: "call_2".into(),
            tool_name: "ls".into(),
            text: "src".into(),
            ..Default::default()
        });
        let turn2_msgs = vec![
            Message::text(Role::User, "inspect Cargo.toml"),
            replay_asst,
            tool_msg_1,
            tool_msg_2,
        ];
        assert_eq!(history_key(&turn2_msgs, true), saved_child);
    }

    #[test]
    fn cookie_persistence_compares_against_original_and_session_cache_respects_ttl() {
        let orig = normalize_cookie("__Secure-1PSID=abc; __Secure-1PSIDTS=old");
        let rotated = "__Secure-1PSID=abc; __Secure-1PSIDTS=new";
        assert!(
            should_persist_cookie(&orig, rotated),
            "refresh_session 轮转出的新 1PSIDTS 即使 generate 未二次变更也必须落库"
        );
        assert!(!should_persist_cookie(&orig, &orig));

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = Arc::new(aetherhub_store::MemorySecrets::new());
        let upstream = GeminiWebUpstream::new(Arc::new(GeminiWebService::new(db, secrets)));
        let t0 = Instant::now();
        upstream.sessions.lock().unwrap().insert(
            "alice".into(),
            CachedCookie {
                source_cookie: orig.clone(),
                cookie: rotated.into(),
                refreshed_at: t0,
            },
        );
        assert_eq!(
            upstream
                .cached_cookie_for("alice", &orig, t0 + Duration::from_secs(60))
                .as_deref(),
            Some(rotated)
        );
        assert_eq!(
            upstream.cached_cookie_for("alice", &orig, t0 + SESSION_COOKIE_TTL),
            None,
            "超过 15 分钟 TTL 需重新轮转"
        );
        assert_eq!(
            upstream.cached_cookie_for("alice", "__Secure-1PSID=reimported", t0),
            None,
            "用户重新导入了不同 Cookie 时旧缓存立即失效"
        );
    }
}
