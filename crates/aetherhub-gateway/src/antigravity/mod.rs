//! Google 反重力 (Antigravity) 推理后端实现。
//!
//! 对接 Cloud Code `v1internal`（Daily → Sandbox → Prod）：
//! 1. `streamGenerateContent?alt=sse` 流式输出；
//! 2. 原生 Thinking 与 XML `<thinking>` 标签双重解析，并回放 `thoughtSignature`；
//! 3. 稳定 `sessionId`，请求号按官方 `agent/{会话}/{毫秒}/{轨迹}/{步}`；
//! 4. Function Calling 带上调用 id，签名落在工具调用锚点上；
//! 5. `countTokens` 预检，失败时退回本地估算。

use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{GeneratedImage, ImageRequest};
use crate::inference::{DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_TURN};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, is_placeholder_signature, ChatRequest, Completion, Delta, FinishReason,
    InputBasis, Message, Role, ToolCall, ToolChoice, ToolResult, Usage,
};
use crate::sse::SseDecoder;
use crate::upstream::{DeltaSink, Upstream};
use aetherhub_antigravity::protocol::{
    cap_max_output, clean_tool_schema, derive_session_id, image_config_for, is_image_model,
    is_sandbox_geo_block, official_image_request_id, official_request_id, output_ceiling,
    sanitize_foreign_system_prompt, scope_account_session_id, should_try_next_endpoint,
    thinking_config_for, upstream_model, upstream_model_with_effort, upstream_user_agent,
    uses_segmented_thinking_level, v1_url, wrap_system_reminder, ContentMessage, ContentPart,
    FunctionCall, FunctionCallingConfig, FunctionDeclaration, FunctionResponse,
    GenerateContentRequest, GenerateContentResponse, GenerationConfig, InlineData, ThinkingConfig,
    ThinkingTagParser, ToolConfig, ToolDeclaration, ANTIGRAVITY_IMAGE_MODELS, CONTENT_ORIGINS,
    ENVELOPE_USER_AGENT, RPC_COUNT_TOKENS, RPC_STREAM_GENERATE_CONTENT,
};
use aetherhub_antigravity::signatures::{seal_model_turns, signature_for_client};
use aetherhub_antigravity::usage::{
    classify_403, family_exhausted_reset_ms, is_auth_expired, is_model_capacity_exhausted,
    is_prompt_rejection, is_waf_bare_429, model_cooldown_ms, ForbiddenKind,
};
use aetherhub_antigravity::{AntigravityAccount, AntigravityService, SignatureLedger};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// 进程级共享签名账本：编辑通道 / 重建路由时不会把进行中多轮会话的 `thoughtSignature` 清空。
static SHARED_SIGNATURE_LEDGER: LazyLock<SignatureLedger> = LazyLock::new(SignatureLedger::default);

/// 全池 `403 TOS_VIOLATION` 熔断器截止时间戳（Unix 毫秒）：一旦某条异常请求触发封号，暂停全池重试 60 秒防止连坐。
static TOS_CIRCUIT_BREAKER_UNTIL_MS: AtomicI64 = AtomicI64::new(0);
const TOS_CIRCUIT_BREAKER_WINDOW_MS: i64 = 60_000;
const MAX_CONTINUATION_LEGS: usize = 4;

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 一张图最多等多久。出图普遍十几到几十秒，2K / 4K 更慢；三分钟还没回来多半是上游卡住了。
const IMAGE_TIMEOUT: Duration = Duration::from_secs(180);

/// 一张图最多打几发。
///
/// 实测（2026-11-06，`examples/google_image_probe.rs`，十个 PRO 号各打一发）：
/// 五发里有一发读正文时挂在 `error decoding response body` 上，而同一个号下一发就好了——
/// 是上游传大正文（base64 的图，每张约 500 KB）时自己抖，不是这个号或这段提示词的问题。
/// 这种错误退回去换号没有意义（换的号打的是同一个上游），立刻原地再来一发就行。
const IMAGE_ATTEMPTS: usize = 2;

pub struct AntigravityUpstream {
    client: reqwest::Client,
    accounts: Arc<AntigravityService>,
    /// 按顺序尝试。默认 Daily → Sandbox → Prod。测试可以只留一个。
    endpoints: Vec<String>,
    idle_timeout: Duration,
    max_turn: Duration,
}

impl AntigravityUpstream {
    pub fn new(accounts: Arc<AntigravityService>) -> Self {
        Self {
            client: crate::inference::http_client(),
            accounts,
            endpoints: CONTENT_ORIGINS.iter().map(|s| (*s).to_string()).collect(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_turn: DEFAULT_MAX_TURN,
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(accounts: Arc<AntigravityService>, endpoint: String) -> Self {
        Self {
            client: crate::inference::http_client(),
            accounts,
            endpoints: vec![endpoint],
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_turn: DEFAULT_MAX_TURN,
        }
    }

    async fn post_v1(
        &self,
        rpc: &str,
        access_token: &str,
        model: &str,
        payload: &Value,
        accept_sse: bool,
        label: &str,
    ) -> Result<reqwest::Response, UpstreamError> {
        let now_check = unix_now_ms();
        let paused_until = TOS_CIRCUIT_BREAKER_UNTIL_MS.load(Ordering::Relaxed);
        if paused_until > now_check {
            return Err(UpstreamError::new(
                UpstreamKind::Provider,
                403,
                "Antigravity 号池熔断保护中：刚检测到上游 403 TOS_VIOLATION 风控，暂停重试 60 秒以保护其余账号",
            ));
        }
        let mut last_detail = String::from("没有可用的 Cloud Code 端点");
        let scoped_client = self
            .endpoints
            .iter()
            .any(|o| o.starts_with("https://"))
            .then(|| {
                crate::outbound::http1_client_for_account(
                    &format!("antigravity:{}", label.trim().to_ascii_lowercase()),
                    Duration::from_secs(60),
                )
            });
        let http = scoped_client.as_ref().unwrap_or(&self.client);
        for (idx, origin) in self.endpoints.iter().enumerate() {
            let url = v1_url(origin, rpc);
            let has_next = idx + 1 < self.endpoints.len();
            let mut capacity_retried = false;
            loop {
                // 严格对齐官方 `language_server` 出站请求头白名单：绝不向 Google 发送 `anthropic-beta` 等第三方头。
                let mut builder = http
                    .post(&url)
                    .bearer_auth(access_token)
                    .header("User-Agent", upstream_user_agent())
                    .header("Content-Type", "application/json")
                    .timeout(self.max_turn)
                    .json(payload);
                if accept_sse {
                    builder = builder.header("Accept", "text/event-stream");
                }
                match builder.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        if status.is_success() {
                            if idx > 0 {
                                tracing::info!(%url, "Antigravity 换端点后请求成功");
                            }
                            return Ok(resp);
                        }
                        let code = status.as_u16();
                        let body = resp.text().await.unwrap_or_default();
                        if is_auth_expired(code, &body) {
                            return Err(UpstreamError::new(
                                UpstreamKind::Auth,
                                401,
                                format!("Google Antigravity 账号 [{label}] 凭证失效，准备重新授权"),
                            ));
                        }
                        if is_prompt_rejection(&body) {
                            let head: String = body.chars().take(400).collect();
                            return Err(UpstreamError::new(
                                UpstreamKind::BadRequest,
                                400,
                                format!("Google Antigravity 拒绝了该提示词（内容策略拦截，不换号重放）：{head}"),
                            ));
                        }
                        if is_waf_bare_429(code, &body) {
                            tracing::warn!(%label, %model, %body, "Antigravity 命中上游提示词 WAF 假性裸 429，终止轮询防连坐");
                            return Err(UpstreamError::new(
                                UpstreamKind::BadRequest,
                                429,
                                format!(
                                    "Google Antigravity 触发提示词特征风控（裸 429），已终止切号重放以保护号池：{body}"
                                ),
                            ));
                        }
                        if is_model_capacity_exhausted(code, &body) {
                            if !capacity_retried {
                                capacity_retried = true;
                                tokio::time::sleep(Duration::from_millis(800)).await;
                                continue;
                            }
                            let head: String = body.chars().take(300).collect();
                            return Err(UpstreamError::new(
                                UpstreamKind::Provider,
                                503,
                                format!("Google Antigravity 模型 {model} 全局算力挤兑（不扣账号健康度）：{head}"),
                            ));
                        }
                        if let Some(wait_ms) = model_cooldown_ms(code, &body) {
                            tracing::warn!(%code, %body, %label, %model, wait_ms, "Antigravity 上游模型限频/受限");
                            let now_ms = unix_now_ms();
                            return Err(UpstreamError::new(
                                UpstreamKind::RateLimit,
                                429,
                                format!(
                                    "Google Antigravity 账号 [{label}] 的模型 {model} 暂时受限：{body}"
                                ),
                            )
                            .with_reset_at_ms(now_ms.saturating_add(wait_ms as i64)));
                        }
                        let head: String = body.chars().take(400).collect();
                        last_detail = format!("Google Antigravity 上游返回错误 ({status})：{head}");
                        if has_next
                            && (should_try_next_endpoint(code) || is_sandbox_geo_block(code, &body))
                        {
                            tracing::warn!(%url, %status, "Antigravity 端点不可用或锁区，尝试下一个");
                            break;
                        }
                        if code == 403 {
                            return Err(self.classify_forbidden_error(label, model, &body));
                        }
                        if code == 404 {
                            return Err(UpstreamError::new(
                                UpstreamKind::ModelUnsupported,
                                404,
                                format!("Google Antigravity 账号 [{label}] 当前档位无模型 {model}：{head}"),
                            ));
                        }
                        let kind = match code {
                            400 | 422 => UpstreamKind::BadRequest,
                            _ => UpstreamKind::Upstream,
                        };
                        return Err(UpstreamError::new(kind, code, last_detail));
                    }
                    Err(err) => {
                        last_detail = format!("连接 Google Antigravity 服务失败：{err}");
                        if has_next {
                            tracing::warn!(%url, %err, "Antigravity 端点连接失败，尝试下一个");
                            break;
                        }
                        return Err(UpstreamError::new(UpstreamKind::Upstream, 502, last_detail));
                    }
                }
            }
        }
        Err(UpstreamError::new(UpstreamKind::Upstream, 502, last_detail))
    }
}

impl Upstream for AntigravityUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let model =
                upstream_model_with_effort(&request.model, request.requested_reasoning_effort());
            self.preflight_account(&credential.label, &model)?;
            let project_name = self.project_for(&credential.label);
            let resolved = request.resolve_remote_media().await;
            let mut inner_req = build_request(&model, &resolved);
            // 按出站账号隔离加盐并转换为官方原生的 63 位负整数 `sessionId`，同时隔离签名账本防跨号 400。
            let scoped_session = inner_req
                .session_id
                .as_deref()
                .map(|base| scope_account_session_id(&credential.label, base));
            inner_req.session_id = scoped_session.clone();
            if let Some(ref session) = scoped_session {
                SHARED_SIGNATURE_LEDGER.restore(session, &model, &mut inner_req.contents);
            } else {
                seal_model_turns(&model, &mut inner_req.contents);
            }
            let session_for_sig = scoped_session;
            let prior_turns = resolved
                .messages
                .iter()
                .filter(|message| message.role == Role::Assistant)
                .count();

            let started = std::time::Instant::now();
            let mut ttft_ms: Option<u64> = None;
            let mut thinking_parser = ThinkingTagParser::new();

            let mut final_text = String::new();
            let mut final_thinking = String::new();
            let mut thinking_signature: Option<String> = None;
            let mut tool_calls = Vec::new();
            let mut finish_reason = FinishReason::Stop;
            let mut usage = Usage {
                input_basis: InputBasis::IncludesCache,
                ..Default::default()
            };
            let mut candidates_tokens: u32 = 0;
            let mut saw_candidate = false;
            // MALFORMED_FUNCTION_CALL 这类：模型想调工具但没写对，这一轮什么也没交出来。
            let mut broken_call: Option<String> = None;

            for leg in 0..MAX_CONTINUATION_LEGS {
                let payload = envelope_with_leg(&project_name, &model, &inner_req, leg as u64);
                let mut resp = self
                    .post_v1(
                        RPC_STREAM_GENERATE_CONTENT,
                        &credential.access_token,
                        &model,
                        &payload,
                        true,
                        &credential.label,
                    )
                    .await?;

                let mut decoder = SseDecoder::default();
                let mut leg_continuation: Option<String> = None;
                let mut leg_candidates_tokens: u32 = 0;
                let mut leg_reasoning_tokens: u32 = 0;

                loop {
                    let next = tokio::time::timeout(self.idle_timeout, resp.chunk())
                        .await
                        .map_err(|_| {
                            UpstreamError::new(
                                UpstreamKind::Timeout,
                                504,
                                "等待 Google Antigravity 流式响应超时",
                            )
                        })?
                        .map_err(|err| {
                            UpstreamError::new(
                                UpstreamKind::Upstream,
                                502,
                                format!("读取 Google Antigravity 数据帧失败：{err}"),
                            )
                        })?;
                    // 流结束时缓冲里可能还剩最后一帧（没有收尾空行），那一帧常常带着
                    // finishReason 和用量，不能丢。
                    let (events, done) = match next {
                        Some(chunk) => (decoder.push(&chunk), false),
                        None => (decoder.finish(), true),
                    };
                    for ev in events {
                        let data = ev.data.trim();
                        if data.is_empty() || data == "[DONE]" {
                            continue;
                        }

                        let parsed = match serde_json::from_str::<GenerateContentResponse>(data) {
                            Ok(p) => p,
                            Err(e) => {
                                tracing::warn!(%e, len = data.len(), "解析 Antigravity SSE 数据帧失败");
                                continue;
                            }
                        };
                        // 上游在 200 的流里报错：照实说出来。吞掉的话这一轮是个空的「成功」，
                        // lane 还会把这个号记成好号。
                        let outer_error = parsed.error.clone();
                        let parsed = parsed.unwrap_envelope();
                        if let Some(err) = outer_error.or_else(|| parsed.error.clone()) {
                            return Err(self.handle_stream_error(&err, &model, &credential.label));
                        }
                        if let Some(tok) = parsed.next_continuation_token() {
                            leg_continuation = Some(tok.to_string());
                        }

                        if let Some(meta) = parsed.usage_metadata {
                            if let Some(p) = meta.prompt_token_count {
                                usage.input_tokens = p as u32;
                            }
                            if let Some(c) = meta.candidates_token_count {
                                leg_candidates_tokens = c.max(0) as u32;
                            }
                            if let Some(cached) = meta.cached_content_token_count {
                                usage.cache_read_tokens = cached.max(0) as u32;
                            }
                            if let Some(thoughts) = meta.thoughts_token_count {
                                leg_reasoning_tokens = thoughts.max(0) as u32;
                            }
                        }

                        if let Some(candidates) = parsed.candidates {
                            for cand in candidates {
                                saw_candidate = true;
                                if let Some(fr) = cand.finish_reason.as_deref() {
                                    finish_reason = match fr {
                                        "MAX_TOKENS" => FinishReason::Length,
                                        "SAFETY"
                                        | "BLOCKLIST"
                                        | "PROHIBITED_CONTENT"
                                        | "SPII"
                                        | "RECITATION"
                                        | "IMAGE_SAFETY"
                                        | "IMAGE_PROHIBITED_CONTENT" => FinishReason::ContentFilter,
                                        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                                            broken_call = Some(fr.to_string());
                                            FinishReason::Stop
                                        }
                                        _ => FinishReason::Stop,
                                    };
                                }

                                if let Some(content) = cand.content {
                                    if let Some(parts) = content.parts {
                                        for part in parts {
                                            if let Some(sig) = part
                                                .thought_signature
                                                .filter(|s| !s.trim().is_empty())
                                            {
                                                let client_sig = signature_for_client(&model, &sig);
                                                thinking_signature = Some(client_sig.clone());
                                                on_delta(Delta::ThinkingSignature(client_sig));
                                            }
                                            // 1. 如果是原生思考块 (thought: true)
                                            if part.thought.unwrap_or(false) {
                                                if let Some(th) = part.text {
                                                    if ttft_ms.is_none() && !th.is_empty() {
                                                        ttft_ms =
                                                            Some(started.elapsed().as_millis()
                                                                as u64);
                                                    }
                                                    final_thinking.push_str(&th);
                                                    on_delta(Delta::Thinking(th));
                                                }
                                                continue;
                                            }

                                            // 2. 如果包含文本，经过思考标签解析器拆解
                                            if let Some(txt) = part.text {
                                                let (th_delta, tx_delta) =
                                                    thinking_parser.push(&txt);
                                                if let Some(th) = th_delta {
                                                    if ttft_ms.is_none() && !th.is_empty() {
                                                        ttft_ms =
                                                            Some(started.elapsed().as_millis()
                                                                as u64);
                                                    }
                                                    final_thinking.push_str(&th);
                                                    on_delta(Delta::Thinking(th));
                                                }
                                                if let Some(tx) = tx_delta {
                                                    if ttft_ms.is_none() && !tx.is_empty() {
                                                        ttft_ms =
                                                            Some(started.elapsed().as_millis()
                                                                as u64);
                                                    }
                                                    final_text.push_str(&tx);
                                                    on_delta(Delta::Text(tx));
                                                }
                                            }

                                            // 3. 如果包含函数调用
                                            if let Some(fc) = part.function_call {
                                                if ttft_ms.is_none() {
                                                    ttft_ms =
                                                        Some(started.elapsed().as_millis() as u64);
                                                }
                                                let tc = ToolCall {
                                                    id: fc.id.unwrap_or_else(|| {
                                                        format!(
                                                            "call_{}",
                                                            uuid::Uuid::new_v4().simple()
                                                        )
                                                    }),
                                                    name: fc.name,
                                                    arguments: fc.args.to_string(),
                                                };
                                                tool_calls.push(tc);
                                                finish_reason = FinishReason::ToolCalls;
                                            }

                                            if let Some(inline) = part.inline_data {
                                                let piece =
                                                    inline_as_text(&inline.mime_type, &inline.data);
                                                if ttft_ms.is_none() && !piece.is_empty() {
                                                    ttft_ms =
                                                        Some(started.elapsed().as_millis() as u64);
                                                }
                                                final_text.push_str(&piece);
                                                on_delta(Delta::Text(piece));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if done {
                        break;
                    }
                }

                candidates_tokens = candidates_tokens.saturating_add(leg_candidates_tokens);
                usage.reasoning_tokens =
                    usage.reasoning_tokens.saturating_add(leg_reasoning_tokens);

                if let Some(tok) = leg_continuation
                    .filter(|_| leg + 1 < MAX_CONTINUATION_LEGS && tool_calls.is_empty())
                {
                    tracing::debug!(%model, leg = leg + 1, "Antigravity 收到 continuationToken，同凭证自动续流");
                    inner_req.continuation_token = Some(tok);
                    continue;
                }
                break;
            }

            // 冲刷末尾缓存
            let (last_th, last_tx) = thinking_parser.flush();
            if let Some(th) = last_th {
                if ttft_ms.is_none() && !th.is_empty() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                final_thinking.push_str(&th);
                on_delta(Delta::Thinking(th));
            }
            if let Some(tx) = last_tx {
                if ttft_ms.is_none() && !tx.is_empty() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                final_text.push_str(&tx);
                on_delta(Delta::Text(tx));
            }

            let nothing = final_text.is_empty() && tool_calls.is_empty();
            if let Some(reason) = broken_call.filter(|_| nothing) {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("模型这一轮的工具调用没写对（{reason}），重试一次通常就好"),
                ));
            }
            if !saw_candidate && nothing && final_thinking.is_empty() {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "Google Antigravity 返回了空响应",
                ));
            }
            // 后面一帧的 STOP 不能盖掉工具调用：客户端要按 tool_use 收尾。
            if !tool_calls.is_empty() {
                finish_reason = FinishReason::ToolCalls;
            }

            // Gemini 的 candidatesTokenCount 不含思考；Anthropic 和 OpenAI 的输出口径都含。
            usage.output_tokens = candidates_tokens.saturating_add(usage.reasoning_tokens);
            // 兜底 token 估算
            let measured = usage.input_tokens > 0 || usage.output_tokens > 0;
            if !measured {
                let estimated_in = request
                    .messages
                    .iter()
                    .map(|m| estimate_tokens(&m.text))
                    .sum::<u32>();
                usage.input_tokens = estimated_in;
                usage.output_tokens = estimate_tokens(&final_text);
            }

            if let (Some(session), Some(sig)) = (session_for_sig, thinking_signature.as_deref()) {
                SHARED_SIGNATURE_LEDGER.remember(&session, prior_turns, sig);
            }

            Ok(Completion {
                text: final_text,
                thinking: final_thinking,
                tool_calls,
                finish_reason,
                usage,
                usage_measured: measured,
                routed_model: Some(model),
                ttft_ms,
                turn_ms: started.elapsed().as_millis() as u64,
                raw_response: None,
                thinking_signature: thinking_signature.clone(),
                redacted_thinking: None,
            })
        })
    }

    fn count_tokens<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
    ) -> BoxFuture<'a, Result<u64, UpstreamError>> {
        Box::pin(async move {
            let model =
                upstream_model_with_effort(&request.model, request.requested_reasoning_effort());
            let resolved = request.resolve_remote_media().await;
            let inner_req = build_request(&model, &resolved);
            let payload = count_tokens_envelope(&model, &inner_req);

            let resp = match self
                .post_v1(
                    RPC_COUNT_TOKENS,
                    &credential.access_token,
                    &model,
                    &payload,
                    false,
                    &credential.label,
                )
                .await
            {
                Ok(resp) => resp,
                Err(_) => {
                    let sum = request
                        .messages
                        .iter()
                        .map(|m| estimate_tokens(&m.text) as u64)
                        .sum();
                    return Ok(sum);
                }
            };

            if !resp.status().is_success() {
                let sum = request
                    .messages
                    .iter()
                    .map(|m| estimate_tokens(&m.text) as u64)
                    .sum();
                return Ok(sum);
            }

            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let count = val
                .get("totalTokens")
                .or_else(|| val.get("response").and_then(|r| r.get("totalTokens")))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Ok(count)
        })
    }

    /// 出**一张**图：`v1internal:streamGenerateContent?alt=sse`，信封标成 `image_gen`（无 `sessionId`，
    /// 请求号 `image_gen/{毫秒}/{uuid}/12`），画幅和清晰度写在 `generationConfig.imageConfig`，
    /// 图以 `inlineData` 回来；同时兼容非 SSE JSON 响应以便本地单测。
    fn image<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ImageRequest,
    ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
        Box::pin(async move {
            if request.mask.is_some() {
                return Err(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    "Antigravity 出图不认遮罩（mask）：把要改的地方写进提示词，参考图照常带上",
                ));
            }
            let model = image_model(&request.model)?;
            self.preflight_account(&credential.label, &model)?;
            let project = self.project_for(&credential.label);
            let payload = image_envelope(&project, &model, request)?;
            let mut last: Option<UpstreamError> = None;
            for attempt in 1..=IMAGE_ATTEMPTS {
                let run = async {
                    let resp = self
                        .post_v1(
                            RPC_STREAM_GENERATE_CONTENT,
                            &credential.access_token,
                            &model,
                            &payload,
                            true,
                            &credential.label,
                        )
                        .await?;
                    resp.text().await.map_err(|err| {
                        UpstreamError::new(
                            UpstreamKind::Upstream,
                            502,
                            format!("读取 Google Antigravity 的出图结果失败：{err}"),
                        )
                    })
                };
                let outcome = match tokio::time::timeout(IMAGE_TIMEOUT, run).await {
                    Err(_) => {
                        return Err(UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            format!(
                                "Google Antigravity {} 秒还没把图画出来",
                                IMAGE_TIMEOUT.as_secs()
                            ),
                        ))
                    }
                    Ok(Ok(body)) => self.read_image(&body, &model, &credential.label),
                    Ok(Err(err)) => Err(err),
                };
                match outcome {
                    Ok(img) => return Ok(img),
                    // 这一发是上游自己抖了（见 `IMAGE_ATTEMPTS`）：同一个号立刻再试一次就好，
                    // 不必退回去换号——换号也是打同一个上游，而且会把一个好号记成坏号。
                    Err(err) if err.kind == UpstreamKind::Upstream && attempt < IMAGE_ATTEMPTS => {
                        tracing::warn!(%model, attempt, error = %err.message, "Antigravity 出图这一发没成，再试一次");
                        last = Some(err);
                    }
                    Err(err) => return Err(clarify_image_error(err, &model)),
                }
            }
            Err(clarify_image_error(last.expect("循环至少跑过一轮"), &model))
        })
    }
}

impl AntigravityUpstream {
    fn account_for(&self, label: &str) -> Option<AntigravityAccount> {
        self.accounts.list().ok()?.into_iter().find(|a| {
            a.label.eq_ignore_ascii_case(label)
                || a.email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(label))
        })
    }

    /// 这个号绑的 GCP 项目；没绑就用官方客户端的缺省项目。忽略大小写匹配 RelayLane 小写后的 label。
    fn project_for(&self, label: &str) -> String {
        self.account_for(label)
            .and_then(|a| a.project_id)
            .unwrap_or_else(|| "aicode-consumers".to_string())
    }

    /// 发请求前的零网络开销预检：
    /// 1. 若该账号已有 `fetchAvailableModels` 实测目录（非空）且不包含目标模型，直接回 `ModelUnsupported` 秒切高档位号；
    /// 2. 若该账号在目标模型所属配额家族（`Argon` / `3P` / `Gemini`）的 `5h` 或 `weekly` 桶已耗尽且未到重置时刻，直接带恢复时间回 `RateLimit`。
    fn preflight_account(&self, label: &str, model: &str) -> Result<(), UpstreamError> {
        let Some(acc) = self.account_for(label) else {
            return Ok(());
        };
        let Some(ref usage) = acc.usage else {
            return Ok(());
        };
        if !usage.model_buckets.is_empty() && !is_image_model(model) {
            let supported = usage
                .model_buckets
                .iter()
                .any(|b| b.model_id.eq_ignore_ascii_case(model));
            if !supported {
                return Err(UpstreamError::new(
                    UpstreamKind::ModelUnsupported,
                    404,
                    format!(
                        "Google Antigravity 账号 [{label}] 当前订阅档位不支持模型 {model}，自动接力下一账号"
                    ),
                ));
            }
        }
        let now_ms = unix_now_ms();
        if let Some(reset_ms) = family_exhausted_reset_ms(Some(usage), model, now_ms) {
            return Err(UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!("Google Antigravity 账号 [{label}] 的 {model} 所属配额池已到线，自动接力下一账号"),
            )
            .with_reset_at_ms(reset_ms));
        }
        Ok(())
    }

    fn classify_forbidden_error(&self, label: &str, model: &str, body: &str) -> UpstreamError {
        let head: String = body.chars().take(400).collect();
        match classify_403(body) {
            ForbiddenKind::TosViolation { appeal_url } => {
                let appeal_hint = appeal_url
                    .as_deref()
                    .map(|u| format!("（申诉链接：{u}）"))
                    .unwrap_or_default();
                let msg = format!(
                    "Google Antigravity 账号 [{label}] 触发 TOS_VIOLATION 封禁已自动停用{appeal_hint}：{head}"
                );
                tracing::error!(%label, %model, "Antigravity 检测到 403 TOS_VIOLATION，停用该账号并启动 60s 全池熔断");
                self.accounts.record_runtime_block(label, true, msg.clone());
                TOS_CIRCUIT_BREAKER_UNTIL_MS
                    .store(unix_now_ms() + TOS_CIRCUIT_BREAKER_WINDOW_MS, Ordering::Relaxed);
                UpstreamError::new(UpstreamKind::Provider, 403, msg)
            }
            ForbiddenKind::ValidationRequired { validation_url } => {
                let url_hint = validation_url
                    .as_deref()
                    .map(|u| format!("（请在浏览器打开完成安全验证：{u}）"))
                    .unwrap_or_default();
                let msg = format!(
                    "Google Antigravity 账号 [{label}] 需要完成安全验证{url_hint}：{head}"
                );
                tracing::warn!(%label, %model, "Antigravity 账号需要 VALIDATION_REQUIRED 人机验证，隔离该号并切换下一号");
                self.accounts.record_runtime_block(label, false, msg.clone());
                UpstreamError::new(UpstreamKind::Forbidden, 403, msg)
            }
            ForbiddenKind::ModelEntitlement => UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                403,
                format!("Google Antigravity 账号 [{label}] 无权使用模型 {model}，自动尝试其他账号：{head}"),
            ),
            ForbiddenKind::ProjectForbidden => UpstreamError::new(
                UpstreamKind::Forbidden,
                403,
                format!("Google Antigravity 账号 [{label}] 项目权限受限：{head}"),
            ),
        }
    }

    fn handle_stream_error(&self, err: &Value, model: &str, label: &str) -> UpstreamError {
        let code = err.get("code").and_then(Value::as_u64).unwrap_or(0) as u16;
        let status = err.get("status").and_then(Value::as_str).unwrap_or("");
        let body = err.to_string();
        if code == 403 || status == "PERMISSION_DENIED" {
            return self.classify_forbidden_error(label, model, &body);
        }
        stream_error(err, model, label)
    }
}

/// 客户端要的模型 → 发上去的生图模型。没写 / `auto` 用缺省那一个；写了个对话模型就直说，
/// 不悄悄换成生图模型——那样客户以为自己用的是 Flash，账单和结果都对不上。
fn image_model(requested: &str) -> Result<String, UpstreamError> {
    let trimmed = requested.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return Ok(ANTIGRAVITY_IMAGE_MODELS[0].to_string());
    }
    if !is_image_model(trimmed) {
        return Err(UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!(
                "{trimmed} 不是 Antigravity 的出图模型；出图用 {}",
                ANTIGRAVITY_IMAGE_MODELS[0]
            ),
        ));
    }
    Ok(upstream_model(trimmed))
}

/// 出图的信封：按官方客户端 `image_gen` 协议不带 `sessionId`，请求号用 `image_gen/{毫秒}/{uuid}/12`。
fn image_envelope(
    project: &str,
    model: &str,
    request: &ImageRequest,
) -> Result<Value, UpstreamError> {
    let mut parts = vec![ContentPart::text(&request.prompt)];
    for reference in &request.references {
        parts.push(reference_part(reference)?);
    }
    let inner = GenerateContentRequest {
        contents: vec![ContentMessage::user(parts)],
        system_instruction: None,
        tools: None,
        tool_config: None,
        generation_config: Some(GenerationConfig {
            candidate_count: Some(1),
            image_config: image_config_for(request.size.as_deref()),
            ..GenerationConfig::default()
        }),
        session_id: None,
        continuation_token: None,
    };
    let mut body = serde_json::Map::new();
    body.insert("project".into(), json!(project));
    body.insert("requestId".into(), json!(official_image_request_id()));
    body.insert(
        "request".into(),
        serde_json::to_value(inner).unwrap_or(Value::Null),
    );
    body.insert("model".into(), json!(model));
    body.insert("userAgent".into(), json!(ENVELOPE_USER_AGENT));
    body.insert("requestType".into(), json!("image_gen"));
    Ok(Value::Object(body))
}

/// `v1internal:countTokens` 专用请求体：严禁套外层 `project`/`requestId`/`userAgent` 或内层 `sessionId`/`generationConfig`。
fn count_tokens_envelope(model: &str, inner: &GenerateContentRequest) -> Value {
    let mut req = serde_json::Map::new();
    req.insert("model".into(), json!(format!("models/{model}")));
    req.insert(
        "contents".into(),
        serde_json::to_value(&inner.contents).unwrap_or_else(|_| json!([])),
    );
    if let Some(ref sys) = inner.system_instruction {
        req.insert(
            "systemInstruction".into(),
            serde_json::to_value(sys).unwrap_or(Value::Null),
        );
    }
    if let Some(ref tools) = inner.tools {
        req.insert(
            "tools".into(),
            serde_json::to_value(tools).unwrap_or(Value::Null),
        );
    }
    json!({ "request": Value::Object(req) })
}

/// `data:image/png;base64,…` → `inlineData`。网关入口已经校验过形状，这里只拆。
fn reference_part(data_url: &str) -> Result<ContentPart, UpstreamError> {
    let bad = || {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            "参考图要是 data URL（data:image/png;base64,…）",
        )
    };
    let rest = data_url.trim().strip_prefix("data:").ok_or_else(bad)?;
    let (meta, data) = rest.split_once(',').ok_or_else(bad)?;
    let mime = meta.strip_suffix(";base64").ok_or_else(bad)?;
    if !mime.starts_with("image/") || data.is_empty() {
        return Err(bad());
    }
    Ok(ContentPart {
        text: None,
        thought: None,
        thought_signature: None,
        function_call: None,
        function_response: None,
        inline_data: Some(InlineData {
            mime_type: mime.to_string(),
            data: data.to_string(),
        }),
    })
}

impl AntigravityUpstream {
    /// 读 `:streamGenerateContent?alt=sse`（兼容单包 JSON / 数组）的出图结果，拿第一张图。
    fn read_image(
        &self,
        body: &str,
        model: &str,
        label: &str,
    ) -> Result<GeneratedImage, UpstreamError> {
        let trimmed = body.trim();
        let frames: Vec<GenerateContentResponse> =
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                let parsed = serde_json::from_str::<Value>(trimmed).map_err(|err| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("Google Antigravity 的出图结果不是 JSON：{err}"),
                    )
                })?;
                match parsed {
                    Value::Array(items) => items
                        .into_iter()
                        .filter_map(|item| serde_json::from_value(item).ok())
                        .collect(),
                    other => serde_json::from_value(other).into_iter().collect(),
                }
            } else {
                let mut decoder = SseDecoder::default();
                let mut events = decoder.push(trimmed.as_bytes());
                events.extend(decoder.finish());
                let mut out = Vec::new();
                for ev in events {
                    let d = ev.data.trim();
                    if d.is_empty() || d == "[DONE]" {
                        continue;
                    }
                    if let Ok(frame) = serde_json::from_str::<GenerateContentResponse>(d) {
                        out.push(frame);
                    }
                }
                if out.is_empty() {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "Google Antigravity 的出图结果不是有效 SSE 或 JSON",
                    ));
                }
                out
            };

        let mut said = String::new();
        let mut refusal: Option<String> = None;
        for frame in frames {
            let outer_error = frame.error.clone();
            let frame = frame.unwrap_envelope();
            if let Some(err) = outer_error.or_else(|| frame.error.clone()) {
                return Err(self.handle_stream_error(&err, model, label));
            }
            for cand in frame.candidates.unwrap_or_default() {
                if let Some(reason) = cand.finish_reason.as_deref().filter(|r| is_refusal(r)) {
                    refusal = Some(reason.to_string());
                }
                let parts = cand.content.and_then(|c| c.parts).unwrap_or_default();
                for part in parts {
                    if let Some(inline) = part
                        .inline_data
                        .filter(|d| d.mime_type.starts_with("image/") && !d.data.is_empty())
                    {
                        let size = crate::images::probe_dimensions_b64(&inline.data);
                        tracing::info!(
                            %model,
                            size = %size.map(|(w, h)| format!("{w}x{h}")).unwrap_or_else(|| "未知".into()),
                            "Antigravity 出图"
                        );
                        return Ok(GeneratedImage {
                            b64: inline.data,
                            mime: inline.mime_type,
                            size,
                            revised_prompt: None,
                        });
                    }
                    if part.thought != Some(true) {
                        if let Some(text) = part.text {
                            said.push_str(&text);
                        }
                    }
                }
            }
        }
        if let Some(reason) = refusal {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("上游拒绝了这个提示词（{reason}，多半是内容策略）"),
            ));
        }
        let said: String = said.trim().chars().take(300).collect();
        if !said.is_empty() {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("模型没有出图，只回了一段话：{said}"),
            ));
        }
        Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "Google Antigravity 既没给图也没说原因",
        ))
    }
}

/// 内容策略一类的收尾原因：换号必然重现。
fn is_refusal(reason: &str) -> bool {
    let r = reason.to_ascii_uppercase();
    r.contains("SAFETY")
        || r.contains("PROHIBITED")
        || r.contains("BLOCKLIST")
        || r.contains("SPII")
        || r.contains("RECITATION")
}

/// 「这个号出不了图」改归 [`UpstreamKind::ModelUnsupported`]。
///
/// 403 原本归 Forbidden，lane 会把整个号标掉——可这个号照样能聊天，没有生图额度只是
/// 「这个号 × 生图模型」的事；404 是这个号的目录里没有这个生图模型。两种都只冷却这一对，
/// 下一张图自动换别的号。原话接在「上游原话：」后面，界面把它退到置灰的副行。
fn clarify_image_error(err: UpstreamError, model: &str) -> UpstreamError {
    let (status, head) = if err.kind == UpstreamKind::Forbidden {
        (403, "这个 Antigravity 号没有生图权限，换一个号再试。")
    } else if err.status == 404 {
        (404, "这个 Antigravity 号用不了这个生图模型，换一个号再试。")
    } else {
        return err;
    };
    tracing::warn!(%model, status, "Antigravity 这个号出不了图");
    UpstreamError::new(
        UpstreamKind::ModelUnsupported,
        status,
        format!("{head}上游原话：{}", err.message),
    )
}

fn envelope_with_leg(
    project: &str,
    model: &str,
    request: &GenerateContentRequest,
    leg: u64,
) -> Value {
    let step = (request.contents.len() as u64).saturating_add(leg);
    let session = request.session_id.as_deref().unwrap_or("default");
    let mut body = serde_json::Map::new();
    body.insert("project".into(), json!(project));
    body.insert(
        "requestId".into(),
        json!(official_request_id(session, step)),
    );
    body.insert(
        "request".into(),
        serde_json::to_value(request).unwrap_or(Value::Null),
    );
    body.insert("model".into(), json!(model));
    body.insert("userAgent".into(), json!(ENVELOPE_USER_AGENT));
    let kind = if model.to_ascii_lowercase().contains("image")
        || model.to_ascii_lowercase().contains("imagen")
    {
        Some("image_gen")
    } else {
        request.request_type()
    };
    if let Some(kind) = kind {
        body.insert("requestType".into(), json!(kind));
    }
    Value::Object(body)
}

/// 流里的 Google 错误对象（`{code, message, status, details}`）→ 我们的错误。
fn stream_error(err: &Value, model: &str, label: &str) -> UpstreamError {
    let code = err.get("code").and_then(Value::as_u64).unwrap_or(0) as u16;
    let status = err.get("status").and_then(Value::as_str).unwrap_or("");
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(status)
        .chars()
        .take(400)
        .collect::<String>();
    let body = err.to_string();
    let detail = format!("Google Antigravity：{message}");
    if is_auth_expired(code, &body) || status == "UNAUTHENTICATED" {
        return UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Google Antigravity 账号 [{label}] 凭证失效：{message}"),
        );
    }
    if is_prompt_rejection(&body) {
        return UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("Google Antigravity 拒绝了该提示词（内容策略拦截）：{message}"),
        );
    }
    let quota = status == "RESOURCE_EXHAUSTED" || code == 429;
    if quota && is_waf_bare_429(429, &body) {
        return UpstreamError::new(
            UpstreamKind::BadRequest,
            429,
            format!("Google Antigravity 触发提示词特征风控（裸 429），已终止切号重放：{message}"),
        );
    }
    if is_model_capacity_exhausted(code, &body) {
        return UpstreamError::new(
            UpstreamKind::Provider,
            503,
            format!("Google Antigravity 模型 {model} 全局算力挤兑：{message}"),
        );
    }
    if let Some(wait_ms) = model_cooldown_ms(if quota { 429 } else { code }, &body) {
        let now_ms = unix_now_ms();
        return UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Google Antigravity 账号 [{label}] 的模型 {model} 暂时受限：{message}"),
        )
        .with_reset_at_ms(now_ms.saturating_add(wait_ms as i64));
    }
    match (code, status) {
        (404, _) | (_, "NOT_FOUND") => {
            UpstreamError::new(UpstreamKind::ModelUnsupported, 404, detail)
        }
        (403, _) | (_, "PERMISSION_DENIED") => {
            UpstreamError::new(UpstreamKind::Forbidden, 403, detail)
        }
        (400, _) | (_, "INVALID_ARGUMENT") | (_, "FAILED_PRECONDITION") => {
            UpstreamError::new(UpstreamKind::BadRequest, 400, detail)
        }
        _ => UpstreamError::new(UpstreamKind::Upstream, 502, detail),
    }
}

fn inline_as_text(mime: &str, data: &str) -> String {
    if mime.starts_with("image/") {
        format!("![image](data:{mime};base64,{data})")
    } else {
        format!("[{mime}](data:{mime};base64,{data})")
    }
}

fn replay_signature(message: &Message) -> Option<String> {
    message.reasoning.iter().rev().find_map(|reasoning| {
        let signature = reasoning.signature.as_deref()?.trim();
        if signature.is_empty() || is_placeholder_signature(&reasoning.text, signature) {
            None
        } else {
            Some(signature.to_string())
        }
    })
}

fn tool_result_part(tr: &ToolResult) -> ContentPart {
    let text = if tr.text.trim().is_empty() {
        "Command executed successfully."
    } else {
        tr.text.as_str()
    };
    let response_obj = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(mut map)) => {
            if let Some(Value::String(output)) = map.get_mut("output") {
                if output.trim().is_empty() {
                    *output = "Command executed successfully.".into();
                }
            }
            Value::Object(map)
        }
        Ok(other) => json!({ "output": other }),
        Err(_) => json!({ "output": text }),
    };
    let id = normalize_tool_id(&tr.tool_call_id);
    ContentPart {
        text: None,
        thought: None,
        thought_signature: None,
        function_call: None,
        function_response: Some(FunctionResponse {
            id,
            name: tr.tool_name.clone(),
            response: response_obj,
        }),
        inline_data: None,
    }
}

/// 将统一中间表示 `ChatRequest` 转换为 Google Antigravity 请求体。
fn build_request(model: &str, request: &ChatRequest) -> GenerateContentRequest {
    let mut contents: Vec<ContentMessage> = Vec::new();
    let mut system_text = String::new();
    let mut first_user_text = String::new();
    let mut dialogue_started = false;

    for msg in &request.messages {
        match msg.role {
            Role::System => {
                // 开场系统提示留在 systemInstruction，前缀字节稳定，提示缓存才能命中。
                // 对话开始后插入的系统消息改写成用户侧 reminder，不再改写那份前缀。
                if !dialogue_started {
                    if !system_text.is_empty() {
                        system_text.push('\n');
                    }
                    system_text.push_str(&msg.text);
                } else if !msg.text.trim().is_empty() {
                    contents.push(ContentMessage::user(vec![ContentPart::text(
                        wrap_system_reminder(&msg.text),
                    )]));
                }
            }
            Role::User => {
                dialogue_started = true;
                let clean_user = strip_billing_header_lines(&msg.text);
                if first_user_text.is_empty() {
                    first_user_text = clean_user.clone();
                }
                let mut text_parts = Vec::new();
                if !clean_user.is_empty() {
                    text_parts.push(ContentPart::text(&clean_user));
                }
                for img in &msg.images {
                    if let Some(part) = inline_image(img) {
                        text_parts.push(part);
                    }
                }
                push_tool_results(model, &mut contents, &mut text_parts, &msg.tool_results);
                if !text_parts.is_empty() {
                    contents.push(ContentMessage::user(text_parts));
                }
            }
            Role::Assistant => {
                dialogue_started = true;
                let signature = replay_signature(msg);
                let mut parts = Vec::new();
                for reasoning in &msg.reasoning {
                    if !reasoning.text.is_empty() {
                        parts.push(ContentPart::thought(&reasoning.text));
                    }
                }
                if !msg.text.is_empty() {
                    parts.push(ContentPart::text(&msg.text));
                }
                for (tc_idx, tc) in msg.tool_calls.iter().enumerate() {
                    let args = match serde_json::from_str::<Value>(&tc.arguments) {
                        Ok(Value::Object(map)) => Value::Object(map),
                        Ok(other) => json!({ "raw": other }),
                        Err(_) => json!({ "raw": tc.arguments }),
                    };
                    let id = normalize_tool_id(&tc.id).or_else(|| {
                        model
                            .to_ascii_lowercase()
                            .contains("claude")
                            .then(|| format!("toolu_vrtx_{}_{}", contents.len(), tc_idx))
                    });
                    parts.push(ContentPart {
                        text: None,
                        thought: None,
                        thought_signature: None,
                        function_call: Some(FunctionCall {
                            id,
                            name: tc.name.clone(),
                            args,
                        }),
                        function_response: None,
                        inline_data: None,
                    });
                }
                // 签名只放在这一轮的锚点上：有工具调用就放在最后一次 functionCall，否则放在思考块。
                if let Some(sig) = signature {
                    let anchor = parts
                        .iter()
                        .rposition(|part| part.function_call.is_some())
                        .or_else(|| parts.iter().rposition(|part| part.thought == Some(true)))
                        .or_else(|| parts.len().checked_sub(1));
                    if let Some(index) = anchor {
                        parts[index].thought_signature = Some(sig);
                    }
                }
                contents.push(ContentMessage::model(parts));
            }
            Role::Tool => {
                dialogue_started = true;
                let mut text_parts = Vec::new();
                push_tool_results(model, &mut contents, &mut text_parts, &msg.tool_results);
                if !text_parts.is_empty() {
                    contents.push(ContentMessage::user(text_parts));
                }
            }
        }
    }

    // 系统指令（剥离跨端泄漏的 Claude Code / OpenCode / Codex 计费头与身份串）
    let system_text = sanitize_foreign_system_prompt(&system_text);
    let system_instruction = if !system_text.is_empty() {
        Some(ContentMessage::system(system_text.clone()))
    } else {
        None
    };

    // 工具声明：对齐官方 HAR（329/329）每个工具独立封装为一个 `{"functionDeclarations": [decl]}` 元素，保持客户端声明顺序。
    let tools = if !request.tools.is_empty() {
        let slices = request
            .tools
            .iter()
            .map(|t| ToolDeclaration {
                function_declarations: vec![FunctionDeclaration {
                    name: t.name.clone(),
                    description: if t.description.is_empty() {
                        None
                    } else {
                        Some(t.description.clone())
                    },
                    parameters: {
                        let mut schema = t.parameters.clone();
                        clean_tool_schema(&mut schema);
                        Some(schema)
                    },
                }],
            })
            .collect();
        Some(slices)
    } else {
        None
    };

    let is_claude = model.to_ascii_lowercase().contains("claude");
    let segmented_level = uses_segmented_thinking_level(model);
    let ceiling = output_ceiling(model);
    let mut max_output_tokens =
        cap_max_output(model, request.sampling.max_output_tokens.map(|v| v as i32));
    let mut thinking_config = thinking_config_for(model);
    if request.is_thinking_disabled() {
        if is_claude {
            thinking_config = None;
        } else if segmented_level {
            thinking_config = Some(ThinkingConfig {
                thinking_budget: None,
                thinking_level: None,
                include_thoughts: Some(false),
            });
        } else {
            thinking_config = Some(ThinkingConfig {
                thinking_budget: Some(0),
                thinking_level: None,
                include_thoughts: Some(false),
            });
        }
    } else if !segmented_level {
        if let Some(req_budget) = request.requested_thinking_budget() {
            let max_budget = (ceiling - 1024).max(1024);
            let budget = (req_budget as i32).clamp(1024, max_budget);
            if let Some(cur_max) = max_output_tokens {
                if cur_max <= budget {
                    max_output_tokens = Some((budget + 4096).min(ceiling).max(budget + 1));
                }
            }
            thinking_config = Some(ThinkingConfig {
                thinking_budget: Some(budget),
                thinking_level: None,
                include_thoughts: Some(true),
            });
        }
    }

    // Vertex / Cloud Code Claude 开启思考时严禁传 `topP` 或非缺省 `temperature`，也严禁强制工具 `mode: "ANY"`（均会直接 400）。
    let claude_thinking_active = is_claude && thinking_config.is_some();
    let (temperature, top_p) = if claude_thinking_active {
        (None, None)
    } else {
        (request.sampling.temperature, request.sampling.top_p)
    };
    let (response_mime_type, response_schema) = extract_response_schema(request);

    let generation_config = Some(GenerationConfig {
        temperature,
        max_output_tokens,
        top_p,
        stop_sequences: if request.sampling.stop_sequences.is_empty() {
            None
        } else {
            Some(request.sampling.stop_sequences.clone())
        },
        thinking_config,
        candidate_count: None,
        image_config: None,
        response_mime_type,
        response_schema,
    });

    let derived = derive_session_id(
        &first_user_text,
        if system_text.is_empty() {
            None
        } else {
            Some(&system_text)
        },
    );
    let session_id = request
        .conversation_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or(derived);

    let mut built = GenerateContentRequest {
        contents,
        system_instruction,
        tools,
        tool_config: tool_config_for(
            &request.tool_choice,
            request.tools.is_empty(),
            claude_thinking_active,
        ),
        generation_config,
        session_id: Some(session_id),
        continuation_token: None,
    };
    built.finalize();
    // 严禁在 SHARED_SIGNATURE_LEDGER.restore() 之前提前调用 seal_model_turns：
    // 否则 Claude 多轮历史中客户端未回传签名的 `thought: true` 块会被提前降级为普通文本，
    // 后续账本恢复出来的真实签名也无法再还原原生思考块。
    built
}

fn normalize_tool_id(id: &str) -> Option<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("call") {
        let digits = !rest.is_empty()
            && !rest.starts_with('_')
            && (rest.chars().next().is_some_and(|ch| ch.is_ascii_digit())
                || (rest.len() >= 6 && rest.chars().all(|ch| ch.is_ascii_hexdigit())));
        if digits {
            return Some(format!("call_{rest}"));
        }
    }
    Some(trimmed.to_string())
}

fn strip_billing_header_lines(text: &str) -> String {
    if !text.contains("billing-header:") && !text.contains("cc_version=") {
        return text.to_string();
    }
    text.lines()
        .filter(|line| {
            let lower = line.trim_start().to_ascii_lowercase();
            !(lower.starts_with("x-anthropic-billing-header:")
                || lower.contains("-billing-header:")
                || (lower.starts_with("x-") && lower.contains("cc_version=")))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// 提取客户端结构化输出约束，并将易被上游静默忽略的 `responseJsonSchema` 统一规整为 `responseSchema`。
fn extract_response_schema(request: &ChatRequest) -> (Option<String>, Option<Value>) {
    let Some(raw) = request
        .raw_inbound
        .as_ref()
        .map(|r| r.body.as_ref())
        .or(request.raw_responses.as_deref())
    else {
        return (None, None);
    };
    if let Some(rf) = raw.get("response_format").and_then(Value::as_object) {
        let rtype = rf.get("type").and_then(Value::as_str).unwrap_or("");
        if rtype.eq_ignore_ascii_case("json_schema") {
            if let Some(schema) = rf
                .get("json_schema")
                .and_then(|js| js.get("schema"))
                .or_else(|| rf.get("schema"))
                .cloned()
            {
                let mut cleaned = schema;
                clean_tool_schema(&mut cleaned);
                return (Some("application/json".to_string()), Some(cleaned));
            }
        } else if rtype.eq_ignore_ascii_case("json_object") {
            return (Some("application/json".to_string()), None);
        }
    }
    if let Some(gc) = raw.get("generationConfig").and_then(Value::as_object) {
        if let Some(schema) = gc
            .get("responseSchema")
            .or_else(|| gc.get("responseJsonSchema"))
            .cloned()
        {
            let mut cleaned = schema;
            clean_tool_schema(&mut cleaned);
            let mime = gc
                .get("responseMimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/json")
                .to_string();
            return (Some(mime), Some(cleaned));
        }
    }
    (None, None)
}

fn tool_config_for(
    choice: &ToolChoice,
    no_tools: bool,
    claude_thinking_active: bool,
) -> Option<ToolConfig> {
    if no_tools {
        return None;
    }
    let config = match choice {
        ToolChoice::Auto => return None,
        ToolChoice::None => FunctionCallingConfig {
            mode: "NONE".to_string(),
            allowed_function_names: None,
        },
        ToolChoice::Required | ToolChoice::Tool(_) if claude_thinking_active => {
            // Vertex / Cloud Code Claude 开启思考时传入强制工具模式 `ANY` 会直接返回 HTTP 400。
            return None;
        }
        ToolChoice::Required => FunctionCallingConfig {
            mode: "ANY".to_string(),
            allowed_function_names: None,
        },
        ToolChoice::Tool(name) => FunctionCallingConfig {
            mode: "ANY".to_string(),
            allowed_function_names: Some(vec![name.clone()]),
        },
    };
    Some(ToolConfig {
        function_calling_config: config,
    })
}

fn inline_image(img: &crate::normalized::ImageInput) -> Option<ContentPart> {
    if img.as_remote_url().is_some() || img.data.is_empty() {
        return None;
    }
    let mime_type = if img.is_pdf() {
        "application/pdf".to_string()
    } else {
        img.effective_image_mime().to_string()
    };
    Some(ContentPart {
        text: None,
        thought: None,
        thought_signature: None,
        function_call: None,
        function_response: None,
        inline_data: Some(InlineData {
            mime_type,
            data: img.data.clone(),
        }),
    })
}

fn push_tool_results(
    model: &str,
    contents: &mut Vec<ContentMessage>,
    text_parts: &mut Vec<ContentPart>,
    results: &[ToolResult],
) {
    if results.is_empty() {
        return;
    }
    let mut responses = Vec::new();
    let mut images = Vec::new();
    for result in results {
        responses.push(tool_result_part(result));
        for image in &result.images {
            if let Some(part) = inline_image(image) {
                images.push(part);
            }
        }
    }
    if model.to_ascii_lowercase().contains("claude") {
        let mut parts = responses;
        parts.append(text_parts);
        parts.extend(images);
        contents.push(ContentMessage::user(parts));
        return;
    }
    contents.push(ContentMessage::model(responses));
    if !images.is_empty() {
        contents.push(ContentMessage::user(images));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::{Sampling, ToolDef};

    fn request(messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: "gemini-3.1-pro-high".into(),
            messages,
            ..ChatRequest::default()
        }
    }

    /// 起一个只会回这段 SSE 的假 Cloud Code（不管路径），返回指向它的上游。
    async fn serve_sse(body: &'static str) -> AntigravityUpstream {
        let app = axum::Router::new()
            .fallback(move || async move { ([("content-type", "text/event-stream")], body) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = Arc::new(aetherhub_store::MemorySecrets::new());
        let accounts = Arc::new(AntigravityService::new(db, secrets));
        AntigravityUpstream::with_endpoint(accounts, format!("http://{addr}"))
    }

    fn credential() -> Credential {
        Credential {
            label: "ada@example.com".into(),
            access_token: "ya29.test".into(),
            identity: crate::identity::DeviceIdentity::derived("ya29.test"),
        }
    }

    #[tokio::test]
    async fn an_error_inside_the_stream_is_an_error_not_an_empty_success() {
        let upstream = serve_sse(
            "data: {\"error\":{\"code\":403,\"message\":\"Cloud AI Companion API has not been used\",\"status\":\"PERMISSION_DENIED\"}}\n\n",
        )
        .await;
        let req = request(vec![Message::text(Role::User, "hi")]);
        let err = upstream
            .stream(&credential(), &req, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Forbidden, "{}", err.message);
        assert!(err.kind.blames_account(), "这个号的项目问题：换号");

        let upstream = serve_sse(
            "data: {\"error\":{\"code\":429,\"message\":\"quota\",\"status\":\"RESOURCE_EXHAUSTED\",\"details\":[{\"retryDelay\":\"30s\"}]}}\n\n",
        )
        .await;
        let err = upstream
            .stream(&credential(), &req, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::RateLimit);
        assert!(err
            .retry_after_secs()
            .is_some_and(|s| (25..=31).contains(&s)));
    }

    #[tokio::test]
    async fn the_last_frame_without_a_blank_line_still_counts_and_thinking_is_output() {
        // 最后一帧没有收尾空行：finishReason 和用量都在它身上。
        let upstream = serve_sse(concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"PONG\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":7}}}",
        ))
        .await;
        let req = request(vec![Message::text(Role::User, "hi")]);
        let done = upstream
            .stream(&credential(), &req, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(done.text, "PONG");
        assert_eq!(done.usage.input_tokens, 10);
        assert_eq!(done.usage.output_tokens, 10, "输出口径含思考");
        assert_eq!(done.usage.reasoning_tokens, 7);
        assert!(done.usage_measured);
    }

    #[tokio::test]
    async fn a_malformed_function_call_is_reported_instead_of_ending_silently() {
        let upstream = serve_sse(
            "data: {\"response\":{\"candidates\":[{\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}}\n\n",
        )
        .await;
        let req = request(vec![Message::text(Role::User, "hi")]);
        let err = upstream
            .stream(&credential(), &req, &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.message.contains("MALFORMED_FUNCTION_CALL"));
        assert!(!err.kind.blames_account());
    }

    #[test]
    fn system_prefix_stays_frozen_when_a_later_reminder_arrives() {
        let first = build_request(
            "gemini-pro-agent",
            &request(vec![
                Message::text(Role::System, "be brief"),
                Message::text(Role::User, "hi"),
            ]),
        );
        let second = build_request(
            "gemini-pro-agent",
            &request(vec![
                Message::text(Role::System, "be brief"),
                Message::text(Role::User, "hi"),
                Message::text(Role::Assistant, "hello"),
                Message::text(Role::System, "the file changed"),
                Message::text(Role::User, "continue"),
            ]),
        );
        let frozen = first.system_instruction.unwrap().parts[0].text.clone();
        assert_eq!(second.system_instruction.unwrap().parts[0].text, frozen);
        assert_eq!(first.session_id, second.session_id);
        let reminder = second
            .contents
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| part.text.as_deref())
            .any(|text| text.contains("<system-reminder>") && text.contains("the file changed"));
        assert!(reminder);
        assert_eq!(
            second.contents.last().unwrap().role.as_deref(),
            Some("user")
        );
    }

    #[test]
    fn required_tool_choice_becomes_any() {
        let mut req = request(vec![Message::text(Role::User, "run it")]);
        req.tools = vec![ToolDef {
            name: "exec".into(),
            description: "run".into(),
            parameters: serde_json::json!({"type": "object"}),
            ..ToolDef::default()
        }];
        req.tool_choice = ToolChoice::Tool("exec".into());
        req.sampling = Sampling {
            stop_sequences: vec!["END".into()],
            ..Sampling::default()
        };
        let built = build_request("gemini-pro-agent", &req);
        let config = built.tool_config.unwrap();
        assert_eq!(config.function_calling_config.mode, "ANY");
        assert_eq!(
            config
                .function_calling_config
                .allowed_function_names
                .unwrap(),
            vec!["exec".to_string()]
        );
        assert_eq!(
            built.generation_config.unwrap().stop_sequences.unwrap(),
            vec!["END".to_string()]
        );
    }

    #[test]
    fn gemini_tool_results_stay_on_their_own_model_turn() {
        let mut assistant = Message::text(Role::Assistant, "checking");
        assistant.tool_calls = vec![
            ToolCall {
                id: "call573077".into(),
                name: "exec".into(),
                arguments: "not-json".into(),
            },
            ToolCall {
                id: "call_2".into(),
                name: "read".into(),
                arguments: "{\"path\":\"a\"}".into(),
            },
        ];
        assistant.reasoning = vec![crate::normalized::Reasoning {
            text: "hmm".into(),
            signature: Some("EqUreal".into()),
            redacted: None,
        }];
        let mut tool = Message::text(Role::Tool, "");
        tool.tool_results = vec![ToolResult {
            tool_call_id: "call573077".into(),
            tool_name: "exec".into(),
            text: "   ".into(),
            is_error: false,
            images: Vec::new(),
        }];
        let built = build_request(
            "gemini-pro-agent",
            &request(vec![
                Message::text(Role::User, "go"),
                assistant,
                tool,
                Message::text(Role::User, "next"),
            ]),
        );
        let model_turns: Vec<_> = built
            .contents
            .iter()
            .filter(|message| message.role.as_deref() == Some("model"))
            .collect();
        assert_eq!(model_turns.len(), 2);
        assert!(model_turns[0]
            .parts
            .iter()
            .any(|part| part.function_call.is_some()));
        assert!(model_turns[0]
            .parts
            .iter()
            .all(|part| part.function_response.is_none()));
        assert_eq!(
            model_turns[0]
                .parts
                .iter()
                .find(|part| part.function_call.is_some())
                .unwrap()
                .function_call
                .as_ref()
                .unwrap()
                .id
                .as_deref(),
            Some("call_573077")
        );
        assert_eq!(
            model_turns[0].parts[1]
                .thought_signature
                .as_deref()
                .or(model_turns[0]
                    .parts
                    .iter()
                    .find_map(|part| part.thought_signature.as_deref())),
            Some("EqUreal")
        );
        let response = model_turns[1].parts[0].function_response.as_ref().unwrap();
        assert_eq!(response.id.as_deref(), Some("call_573077"));
        assert_eq!(
            response.response["output"],
            "Command executed successfully."
        );
        assert!(model_turns[1]
            .parts
            .iter()
            .all(|part| part.thought_signature.is_none()));
        assert!(built.system_instruction.is_none());
    }

    #[test]
    fn claude_tool_results_stay_on_the_user_turn() {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls = vec![ToolCall {
            id: "call_1".into(),
            name: "exec".into(),
            arguments: "{}".into(),
        }];
        let mut tool = Message::text(Role::Tool, "");
        tool.tool_results = vec![ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "exec".into(),
            text: "ok".into(),
            is_error: false,
            images: Vec::new(),
        }];
        let built = build_request(
            "claude-opus-4-6-thinking",
            &request(vec![Message::text(Role::User, "go"), assistant, tool]),
        );
        let response_turn = built
            .contents
            .iter()
            .find(|message| {
                message
                    .parts
                    .iter()
                    .any(|part| part.function_response.is_some())
            })
            .unwrap();
        assert_eq!(response_turn.role.as_deref(), Some("user"));
        assert!(built
            .contents
            .iter()
            .filter(|message| message.role.as_deref() == Some("model"))
            .all(|message| {
                message.parts.iter().all(|part| {
                    part.thought_signature.as_deref() != Some("skip_thought_signature_validator")
                })
            }));
    }

    // ── 出图 ───────────────────────────────────────────────────────────────

    /// 一张 1×1 的 PNG，好让「量尺寸」那条路也走到。
    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    type Seen = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

    /// 假 Cloud Code：记下每一发的路径和请求体，回给定的状态码和 JSON。
    async fn serve_json(status: u16, body: String) -> (AntigravityUpstream, Seen) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, payload: axum::body::Bytes| {
                let log = log.clone();
                let body = body.clone();
                async move {
                    let sent = serde_json::from_slice(&payload).unwrap_or(Value::Null);
                    log.lock().unwrap().push((uri.to_string(), sent));
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        [("content-type", "application/json")],
                        body,
                    )
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = Arc::new(aetherhub_store::MemorySecrets::new());
        let accounts = Arc::new(AntigravityService::new(db, secrets));
        (
            AntigravityUpstream::with_endpoint(accounts, format!("http://{addr}")),
            seen,
        )
    }

    fn image_request(model: &str) -> ImageRequest {
        ImageRequest {
            model: model.into(),
            prompt: "a red panda".into(),
            size: Some("1536x1024".into()),
            ..ImageRequest::default()
        }
    }

    #[tokio::test]
    async fn an_image_goes_out_as_image_gen_and_comes_back_from_inline_data() {
        let body = json!({ "response": { "candidates": [{
            "content": { "parts": [
                { "text": "Here you go" },
                { "inlineData": { "mimeType": "image/png", "data": PNG_1X1 } },
            ] },
            "finishReason": "STOP",
        }] } });
        let (upstream, seen) = serve_json(200, body.to_string()).await;
        let mut req = image_request("gemini-3.1-flash-image");
        req.references = vec![format!("data:image/jpeg;base64,{PNG_1X1}")];
        let img = upstream.image(&credential(), &req).await.unwrap();
        assert_eq!(img.mime, "image/png");
        assert_eq!(img.b64, PNG_1X1, "上游的 base64 原样带出");
        assert_eq!(img.size, Some((1, 1)), "宽高从字节里量");

        let seen = seen.lock().unwrap();
        let (path, sent) = &seen[0];
        assert_eq!(path, "/v1internal:streamGenerateContent?alt=sse");
        assert_eq!(sent["requestType"], "image_gen");
        assert!(
            sent["requestId"]
                .as_str()
                .is_some_and(|id| id.starts_with("image_gen/")),
            "{}",
            sent["requestId"]
        );
        assert_eq!(sent["model"], "gemini-3.1-flash-image");
        assert_eq!(sent["userAgent"], ENVELOPE_USER_AGENT);
        assert_eq!(
            sent["request"]["generationConfig"],
            json!({ "candidateCount": 1, "imageConfig": { "aspectRatio": "3:2" } }),
            "1536x1024 只说画幅；1K 是缺省，不写清晰度"
        );
        let parts = sent["request"]["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "a red panda");
        assert_eq!(
            parts[1]["inlineData"]["mimeType"], "image/jpeg",
            "参考图跟在提示词后面"
        );
        assert!(
            sent["request"].get("sessionId").is_none(),
            "官方 image_gen 请求不带 sessionId"
        );
    }

    #[tokio::test]
    async fn an_account_without_image_access_cools_one_model_not_the_whole_account() {
        let (upstream, _) = serve_json(
            403,
            r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#.into(),
        )
        .await;
        let err = upstream
            .image(&credential(), &image_request("gemini-3.1-flash-image"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::ModelUnsupported, "{}", err.message);
        assert_eq!(err.status, 403, "客户端看到的仍是权限问题");
        assert!(err.message.contains("上游原话："), "{}", err.message);

        let (upstream, _) = serve_json(
            404,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#.into(),
        )
        .await;
        let err = upstream
            .image(&credential(), &image_request("gemini-3.1-flash-image"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::ModelUnsupported, "{}", err.message);
        assert_eq!(err.status, 404);
    }

    #[tokio::test]
    async fn refusals_and_text_only_replies_do_not_blame_the_account() {
        let (upstream, _) = serve_json(
            200,
            r#"{"response":{"candidates":[{"finishReason":"IMAGE_SAFETY"}]}}"#.into(),
        )
        .await;
        let err = upstream
            .image(&credential(), &image_request("gemini-3.1-flash-image"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::BadRequest);
        assert!(err.message.contains("IMAGE_SAFETY"), "{}", err.message);

        let (upstream, _) = serve_json(
            200,
            r#"{"response":{"candidates":[{"content":{"parts":[{"text":"I can't draw that."}]},"finishReason":"STOP"}]}}"#.into(),
        )
        .await;
        let err = upstream
            .image(&credential(), &image_request("gemini-3.1-flash-image"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::BadRequest);
        assert!(
            err.message.contains("I can't draw that."),
            "{}",
            err.message
        );

        let (upstream, _) = serve_json(200, r#"{"response":{"candidates":[]}}"#.into()).await;
        let err = upstream
            .image(&credential(), &image_request("gemini-3.1-flash-image"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Upstream);
    }

    #[tokio::test]
    async fn masks_and_chat_models_are_refused_and_auto_means_the_image_model() {
        let (upstream, seen) = serve_json(200, "{}".into()).await;
        let mut masked = image_request("gemini-3.1-flash-image");
        masked.mask = Some(format!("data:image/png;base64,{PNG_1X1}"));
        let err = upstream.image(&credential(), &masked).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::BadRequest);

        let err = upstream
            .image(&credential(), &image_request("gemini-3.8-flash-high"))
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamKind::BadRequest);
        assert!(
            err.message.contains("gemini-3.1-flash-image"),
            "{}",
            err.message
        );
        assert!(seen.lock().unwrap().is_empty(), "这两种都不该打到上游");

        let _ = upstream.image(&credential(), &image_request("auto")).await;
        assert_eq!(seen.lock().unwrap()[0].1["model"], "gemini-3.1-flash-image");
    }

    #[test]
    fn build_request_honors_requested_thinking_budget_and_disabled_thinking() {
        use crate::inbound::Dialect;
        use crate::normalized::RawInbound;

        let req_high = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![Message::text(Role::User, "solve")],
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({
                    "thinking": { "type": "enabled", "budget_tokens": 16384 }
                })),
                stream: true,
                headers: Vec::new(),
            }),
            ..ChatRequest::default()
        };
        let built = build_request("claude-sonnet-4-6", &req_high);
        let tc = built
            .generation_config
            .as_ref()
            .and_then(|g| g.thinking_config.as_ref())
            .unwrap();
        assert_eq!(tc.thinking_budget, Some(16384));

        let req_off = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![Message::text(Role::User, "hi")],
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({
                    "thinking": { "type": "disabled" }
                })),
                stream: true,
                headers: Vec::new(),
            }),
            ..ChatRequest::default()
        };
        let built_off = build_request("claude-sonnet-4-6", &req_off);
        assert!(built_off
            .generation_config
            .as_ref()
            .and_then(|g| g.thinking_config.as_ref())
            .is_none());
    }

    #[test]
    fn claude_thinking_strips_temperature_top_p_and_forced_tool_choice_and_slices_tools() {
        let mut req = ChatRequest {
            model: "claude-opus-5-5-high".into(),
            messages: vec![Message::text(Role::User, "analyze")],
            tools: vec![
                ToolDef {
                    name: "read_file".into(),
                    description: "read".into(),
                    parameters: json!({"type": "object"}),
                    ..ToolDef::default()
                },
                ToolDef {
                    name: "edit_file".into(),
                    description: "edit".into(),
                    parameters: json!({"type": "object"}),
                    ..ToolDef::default()
                },
            ],
            tool_choice: ToolChoice::Required,
            sampling: Sampling {
                temperature: Some(0.2),
                top_p: Some(0.9),
                max_output_tokens: Some(32_000),
                stop_sequences: Vec::new(),
            },
            ..ChatRequest::default()
        };
        let built = build_request("claude-opus-5-5-high", &req);
        let gc = built.generation_config.as_ref().unwrap();
        assert_eq!(
            gc.temperature, None,
            "Claude 开启思考时必须剥离 temperature 防 400"
        );
        assert_eq!(gc.top_p, None, "Claude 开启思考时必须剥离 topP 防 400");
        assert_eq!(
            gc.thinking_config
                .as_ref()
                .unwrap()
                .thinking_level
                .as_deref(),
            Some("HIGH")
        );
        assert_eq!(gc.thinking_config.as_ref().unwrap().thinking_budget, None);
        assert!(
            built.tool_config.is_none(),
            "Claude 开启思考时强制 ANY 工具模式必须降级为缺省 Auto 防 400"
        );
        assert_eq!(
            built.tools.as_ref().unwrap().len(),
            2,
            "每个工具独立封装为一个 functionDeclarations 切片"
        );

        // 关闭思考时保留客户端指定的 temperature / top_p 与强制工具策略
        req.raw_inbound = Some(crate::normalized::RawInbound {
            dialect: crate::inbound::Dialect::AnthropicMessages,
            body: Arc::new(json!({ "thinking": { "type": "disabled" } })),
            stream: true,
            headers: Vec::new(),
        });
        let built_no_think = build_request("claude-sonnet-4-6", &req);
        let gc2 = built_no_think.generation_config.as_ref().unwrap();
        assert_eq!(gc2.temperature, Some(0.2));
        assert_eq!(gc2.top_p, Some(0.9));
        assert_eq!(
            built_no_think
                .tool_config
                .as_ref()
                .unwrap()
                .function_calling_config
                .mode,
            "ANY"
        );
    }

    #[tokio::test]
    async fn count_tokens_sends_clean_models_payload_and_never_leaks_anthropic_beta_header() {
        let seen_headers = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let seen_body = Arc::new(std::sync::Mutex::new(Value::Null));
        let hdr_log = seen_headers.clone();
        let body_log = seen_body.clone();
        let app = axum::Router::new().fallback(
            move |headers: axum::http::HeaderMap, payload: axum::body::Bytes| {
                let hdr_log = hdr_log.clone();
                let body_log = body_log.clone();
                async move {
                    let mut collected = Vec::new();
                    for (k, v) in &headers {
                        collected.push((
                            k.as_str().to_ascii_lowercase(),
                            v.to_str().unwrap_or("").to_string(),
                        ));
                    }
                    *hdr_log.lock().unwrap() = collected;
                    *body_log.lock().unwrap() =
                        serde_json::from_slice(&payload).unwrap_or(Value::Null);
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/json")],
                        r#"{"totalTokens": 421}"#,
                    )
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = Arc::new(aetherhub_store::MemorySecrets::new());
        let accounts = Arc::new(AntigravityService::new(db, secrets));
        let upstream = AntigravityUpstream::with_endpoint(accounts, format!("http://{addr}"));

        let mut req = request(vec![Message::text(Role::User, "hello world")]);
        req.model = "claude-opus-5-5".into();
        let tokens = upstream.count_tokens(&credential(), &req).await.unwrap();
        assert_eq!(tokens, 421);

        let hdrs = seen_headers.lock().unwrap();
        assert!(
            !hdrs.iter().any(|(k, _)| k.starts_with("anthropic-")),
            "绝不能向 Google Cloud Code 泄漏 anthropic-* 头: {hdrs:?}"
        );
        let sent = seen_body.lock().unwrap();
        assert!(sent.get("project").is_none());
        assert!(sent.get("requestId").is_none());
        assert_eq!(sent["request"]["model"], "models/claude-opus-5-5-high");
        assert!(sent["request"].get("sessionId").is_none());
        assert!(sent["request"].get("generationConfig").is_none());
    }

    #[tokio::test]
    async fn continuation_token_transparently_streams_multiple_legs_on_same_credential() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let calls_ref = calls.clone();
        let bodies_ref = seen_bodies.clone();
        let app = axum::Router::new().fallback(move |payload: axum::body::Bytes| {
            let idx = calls_ref.fetch_add(1, Ordering::SeqCst);
            let sent = serde_json::from_slice::<Value>(&payload).unwrap_or(Value::Null);
            bodies_ref.lock().unwrap().push(sent);
            async move {
                let sse = if idx == 0 {
                    "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Part 1 \"}]},\"continuationToken\":\"cont-tok-1\"}]}}\n\n"
                } else {
                    "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Part 2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":6}}}\n\n"
                };
                ([("content-type", "text/event-stream")], sse)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = Arc::new(aetherhub_store::MemorySecrets::new());
        let accounts = Arc::new(AntigravityService::new(db, secrets));
        let upstream = AntigravityUpstream::with_endpoint(accounts, format!("http://{addr}"));

        let done = upstream
            .stream(
                &credential(),
                &request(vec![Message::text(Role::User, "long task")]),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(done.text, "Part 1 Part 2");
        let bodies = seen_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0]["request"].get("continuationToken").is_none());
        assert_eq!(bodies[1]["request"]["continuationToken"], "cont-tok-1");
        assert!(
            bodies[0]["request"]["sessionId"]
                .as_str()
                .is_some_and(|s| s.starts_with('-')),
            "出站电文必须使用按账号隔离的 63 位负整数 sessionId"
        );
        assert!(done.ttft_ms.is_some(), "应记录真实首字耗时 ttft_ms");
    }

    #[test]
    fn claude_multiturn_thought_restores_ledger_signature_before_sealing() {
        use base64::Engine;
        let model = "claude-opus-4-6-thinking";
        let ledger = SignatureLedger::default();
        let raw_sig = base64::engine::general_purpose::STANDARD
            .encode(b"claude-sig-payload-0123456789abcdef");
        ledger.remember("sess-claude-mt", 0, &raw_sig);

        let mut assistant = Message::text(Role::Assistant, "answer 1");
        assistant.reasoning = vec![crate::normalized::Reasoning {
            text: "deep plan".into(),
            signature: None,
            redacted: None,
        }];
        let req = ChatRequest {
            model: model.into(),
            messages: vec![
                Message::text(Role::User, "q1"),
                assistant,
                Message::text(Role::User, "q2"),
            ],
            ..ChatRequest::default()
        };
        let mut built = build_request(model, &req);
        ledger.restore("sess-claude-mt", model, &mut built.contents);
        let model_turn = built
            .contents
            .iter()
            .find(|m| m.role.as_deref() == Some("model"))
            .unwrap();
        assert_eq!(
            model_turn.parts[0].thought,
            Some(true),
            "账本恢复真实签名后，原生 thought: true 块必须完整保留而非被提前降级"
        );
        assert!(
            model_turn.parts[1].thought_signature.is_some(),
            "真实签名应落在非思考锚点上"
        );
    }
}
