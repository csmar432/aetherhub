//! ChatGPT 订阅号直连：`chatgpt.com/backend-api/codex/responses`，Codex CLI 自己走的那条路。
//!
//! 这是网关的第二个后端（第一个是 Cursor 的 `inference`）。两条路进来，处理不同：
//!
//! - **透传**：客户端讲的就是 Responses（Codex CLI）。原始请求体只改上游会拒收的地方、把身份
//!   标识换成这个账号的面孔，然后**逐帧原样**把上游的 SSE 事件交给客户端（[`Delta::Raw`]）——
//!   reasoning 的回放凭据、`compaction_summary`、`web_search_call` 这些中间表示放不下的东西
//!   全都不丢。到达上游的东西和真实 Codex 客户端几乎无法区分。
//! - **桥接**：客户端讲 Chat / Anthropic。从中间表示构造 Responses 请求体，读流时只交
//!   文本 / 思考增量与工具调用，走通用序列化。采样参数上游不收，会丢——这是订阅号通道的能力
//!   边界，不是 bug。
//!
//! 号的凭证由 [`crate::lane`] 给（`ChatGptSource` 负责续期），这里只认 access token；
//! `chatgpt_account_id` 从 token 里解出来。额度随每次响应头回来，写回账号。
//!
//! 协议事实（请求头、拒收表、身份收敛、错误分类）全在 [`protocol`]，都是纯函数。

pub mod protocol;
#[cfg(test)]
mod tests;
pub mod ws;

use crate::error::{UpstreamError, UpstreamKind};
use crate::inference::{DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_TURN};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    ChatRequest, Completion, Delta, FinishReason, InputBasis, ToolCall, Usage,
};
use crate::outbound;
use crate::sse::{SseDecoder, SseEvent};
use crate::upstream::{CompactResponse, DeltaSink, Upstream};
use aetherhub_chatgpt::{ChatGptService, CodexUsage, DEFAULT_BACKEND_URL};
use protocol::{IdentityMode, Prepared, Verdict};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 同一个号上最多修几次再发（上游 400 指着字段不认 / 别的号签的 reasoning 凭据）。
const MAX_REPAIRS: usize = 3;

/// HTTP 回退路径触发 Zstd Level 3 请求体压缩的最小字节数（对齐 `codex-rs`）。
const ZSTD_MIN_BYTES: usize = 256;

#[derive(Debug, Clone)]
pub struct CodexConfig {
    /// `…/backend-api`。测试指向假上游。
    pub backend_url: String,
    pub identity_mode: IdentityMode,
    pub idle_timeout: Duration,
    pub max_turn: Duration,
    /// 是否强制开启 WebSocket v2（默认对官方 `https://chatgpt.com` 或 `ws(s)://` 启用，
    /// 对本地明文 `http://` 假服务关闭以兼容纯 HTTP 模拟桩）。
    pub force_websockets: bool,
    /// 是否强制在 HTTP `/responses` 上启用 Zstd Level 3 压缩（默认对官方域名启用）。
    pub compress_http_requests: bool,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            backend_url: DEFAULT_BACKEND_URL.to_string(),
            identity_mode: IdentityMode::Scope,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_turn: DEFAULT_MAX_TURN,
            force_websockets: false,
            compress_http_requests: false,
        }
    }
}

pub struct CodexUpstream {
    cfg: CodexConfig,
    /// 额度与凭证状态写回账号。`None` = 不回写（测试、examples）。
    accounts: Option<Arc<ChatGptService>>,
    /// 当上游 WS 握手明确返回 426 / 405 时自动熔断置 `true`，免去后续每轮白走一次握手。
    ws_disabled: AtomicBool,
    /// 按 `(namespace, session_id)` 隔离的跨轮 WebSocket 会话池与 `previous_response_id` 增量状态。
    ws_pool: ws::WsSessionPool,
}

impl CodexUpstream {
    pub fn new(cfg: CodexConfig, accounts: Option<Arc<ChatGptService>>) -> Self {
        Self {
            cfg,
            accounts,
            ws_disabled: AtomicBool::new(false),
            ws_pool: ws::WsSessionPool::default(),
        }
    }

    fn is_official_chatgpt_https(&self) -> bool {
        let lower = self.cfg.backend_url.trim().to_ascii_lowercase();
        lower.starts_with("https://chatgpt.com") || lower.starts_with("https://gov.chatgpt.com")
    }

    fn should_try_websocket(&self) -> bool {
        if self.ws_disabled.load(Ordering::Relaxed) {
            return false;
        }
        if self.cfg.force_websockets {
            return true;
        }
        let lower = self.cfg.backend_url.trim().to_ascii_lowercase();
        lower.starts_with("ws://")
            || lower.starts_with("wss://")
            || self.is_official_chatgpt_https()
    }

    fn should_compress_http(&self) -> bool {
        self.cfg.compress_http_requests || self.is_official_chatgpt_https()
    }

    fn client_for(&self, namespace: &str) -> reqwest::Client {
        outbound::http_client_for_account(namespace)
    }

    fn responses_url(&self) -> String {
        let base = self
            .cfg
            .backend_url
            .trim()
            .trim_end_matches('/')
            .replacen("wss://", "https://", 1)
            .replacen("ws://", "http://", 1);
        format!("{base}/codex/responses")
    }

    fn compact_url(&self) -> String {
        let base = self
            .cfg
            .backend_url
            .trim()
            .trim_end_matches('/')
            .replacen("wss://", "https://", 1)
            .replacen("ws://", "http://", 1);
        format!("{base}/codex/responses/compact")
    }

    fn absorb_http_cookies(&self, namespace: &str, headers: &reqwest::header::HeaderMap) {
        let cookies: Vec<&str> = headers
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !cookies.is_empty() {
            outbound::absorb_infra_set_cookies(namespace, cookies);
        }
    }

    fn account_id_of(&self, account_ref: &str) -> Option<aetherhub_core::ChatGptAccountId> {
        let svc = self.accounts.as_ref()?;
        svc.repo.by_ref(account_ref).ok().flatten().map(|a| a.id)
    }

    fn note_usage(&self, account_ref: &str, headers: &reqwest::header::HeaderMap) {
        let Some(svc) = &self.accounts else { return };
        let Some(usage) = CodexUsage::from_headers(headers, time::OffsetDateTime::now_utc()) else {
            return;
        };
        if let Some(id) = self.account_id_of(account_ref) {
            if let Err(err) = svc.record_usage(&id, &usage) {
                tracing::warn!(%err, "写回 Codex 额度失败");
            }
        }
    }

    fn note_verdict(&self, account_ref: &str, rejected_access: &str, verdict: &Verdict) {
        let Some(svc) = &self.accounts else { return };
        if verdict.kind != UpstreamKind::Auth {
            return;
        }
        let Some(id) = self.account_id_of(account_ref) else {
            return;
        };
        if verdict.message.contains("停用") {
            if let Err(err) = svc.mark_dead(&id, &verdict.message) {
                tracing::warn!(%err, "写回账号状态失败");
            }
            return;
        }
        // 首次 401 绝不直接把号标成 NeedsLogin（避免短期 access 提前失效就把好号砖化）：
        // 先立刻驱逐缓存的 access 过期时间，再触发单飞自愈刷新；只有 refresh_token 被上游永久拒绝时
        // 才由 refresh_now() 写回 NeedsLogin。
        if let Err(err) = svc.expire_access_token(&id) {
            tracing::warn!(%err, "驱逐 ChatGPT 缓存 access token 失败");
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let svc = Arc::clone(svc);
            let rejected = rejected_access.to_string();
            handle.spawn(async move {
                if let Err(err) = svc.refresh_rejected_token(&id, &rejected).await {
                    tracing::warn!(account = %id, %err, "ChatGPT 401 自愈刷新失败");
                }
            });
        }
    }

    /// 发一次请求，2xx 就把响应交出来；上游 400 指着字段不认 / 别的号签的 reasoning 凭据时
    /// 修一下再发（同一个号上最多 `MAX_REPAIRS` 次，同一个修法不重复试）。其余错误分类后返回，
    /// 并把额度头 / 凭证状态写回账号。返回值里带修过什么，给调用方记日志。
    async fn send(
        &self,
        credential: &Credential,
        account_ref: &str,
        namespace: &str,
        headers: &[(String, String)],
        mut body: serde_json::Map<String, Value>,
    ) -> Result<(reqwest::Response, Vec<String>), UpstreamError> {
        let mut repairs: Vec<String> = Vec::new();
        let mut seen_bodies: Vec<String> = Vec::new();
        let mut allow_zstd = self.should_compress_http();
        let client = self.client_for(namespace);
        loop {
            let payload = serde_json::to_vec(&Value::Object(body.clone())).map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("请求体无法序列化：{e}"),
                )
            })?;
            let (wire_bytes, compressed) = if allow_zstd && payload.len() >= ZSTD_MIN_BYTES {
                match zstd::stream::encode_all(std::io::Cursor::new(&payload), 3) {
                    Ok(z) => (z, true),
                    Err(_) => (payload, false),
                }
            } else {
                (payload, false)
            };
            let mut req = client
                .post(self.responses_url())
                .timeout(self.cfg.max_turn)
                .body(wire_bytes);
            for (k, v) in headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if compressed {
                req = req.header("content-encoding", "zstd");
            }
            if let Some(cookie) = outbound::infra_cookie_header(namespace) {
                req = req.header("cookie", cookie);
            }
            let res = match req.send().await {
                Ok(r) => r,
                Err(e) if e.is_timeout() => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!("上游连接超时：{e}"),
                    ));
                }
                Err(e) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("上游连接失败：{e}"),
                    ));
                }
            };
            self.absorb_http_cookies(namespace, res.headers());
            let status = res.status().as_u16();
            if (200..300).contains(&status) {
                return Ok((res, repairs));
            }
            let res_headers = res.headers().clone();
            let text = res.text().await.unwrap_or_default();
            if compressed && matches!(status, 400 | 415) {
                allow_zstd = false;
                tracing::debug!("上游不接受 Content-Encoding: zstd，回退明文 JSON 重发");
                continue;
            }
            if repairs.len() < MAX_REPAIRS {
                if protocol::is_invalid_reasoning_signature(status, &text) {
                    let mut next = body.clone();
                    if protocol::strip_encrypted_reasoning(&mut next) {
                        tracing::info!(account = %credential.label, "回带了别的号签的 reasoning 凭据，剔掉重发");
                        repairs.push("剔除 reasoning 凭据".into());
                        body = next;
                        continue;
                    }
                }
                if let Some(repair) = protocol::repair_rejected_request(&body, status, &text) {
                    let fingerprint = Value::Object(repair.body.clone()).to_string();
                    if !seen_bodies.contains(&fingerprint) {
                        tracing::info!(account = %credential.label, reason = %repair.reason, "上游 400 后修正请求重发");
                        seen_bodies.push(fingerprint);
                        repairs.push(repair.reason);
                        body = repair.body;
                        continue;
                    }
                }
            }
            let verdict = protocol::classify_http_error(status, &text, &res_headers, now_ms());
            self.note_usage(account_ref, &res_headers);
            self.note_verdict(account_ref, &credential.access_token, &verdict);
            let mut err = UpstreamError::new(verdict.kind, status, verdict.message);
            if let Some(reset) = verdict.reset_at_ms {
                err = err.with_reset_at_ms(reset);
            }
            return Err(err);
        }
    }

    /// `/v1/images/generations` 的一张：Responses 请求 + `image_generation` 工具，图片在
    /// `image_generation_call` 项的 `result` 里（base64）。
    async fn run_image(
        &self,
        credential: &Credential,
        request: &crate::images::ImageRequest,
    ) -> Result<crate::images::GeneratedImage, UpstreamError> {
        let account_ref = account_ref_from_token(&credential.access_token).ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!(
                    "{}：access token 里没有 chatgpt_account_id，不是 ChatGPT 订阅账号",
                    credential.label
                ),
            )
        })?;
        let namespace = protocol::identity_namespace(&account_ref);
        // 出图没有会话可粘：每张一个新会话键，别让几张图共用一个缓存键。
        let session_key = format!("image:{}", uuid::Uuid::new_v4().simple());
        let body = protocol::build_image_body(
            &request.prompt,
            &request.model,
            &protocol::ImageOptions {
                size: request.size.as_deref(),
                quality: request.quality.as_deref(),
                background: request.background.as_deref(),
                output_format: request.output_format.as_deref(),
                references: &request.references,
                mask: request.mask.as_deref(),
            },
            &namespace,
            &session_key,
        );
        let session_id = body
            .get("prompt_cache_key")
            .and_then(|v| v.as_str())
            .unwrap_or(&session_key)
            .to_string();
        let mut body = body;
        let mut client_headers = protocol::forward_client_headers(
            &HashMap::new(),
            &namespace,
            HashMap::new(),
            self.cfg.identity_mode,
        );
        if let Some(pin_uuid) = pinned_installation_id(credential, &account_ref) {
            apply_pinned_installation_id(&mut body, &mut client_headers, &pin_uuid);
        }
        let headers = protocol::request_headers_with_model(
            &credential.access_token,
            &account_ref,
            &session_id,
            Some(protocol::IMAGE_MAIN_MODEL),
            None,
            &client_headers,
        );

        let (res, _repairs) = self
            .send(credential, &account_ref, &namespace, &headers, body)
            .await?;
        self.note_usage(&account_ref, res.headers());
        let outcome = ImageCollector::default()
            .read(res, self.cfg.idle_timeout)
            .await;
        if let Err(e) = &outcome {
            if e.kind == UpstreamKind::Auth {
                self.note_verdict(
                    &account_ref,
                    &credential.access_token,
                    &Verdict {
                        kind: e.kind,
                        message: e.message.clone(),
                        reset_at_ms: None,
                    },
                );
            }
        }
        outcome
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let account_ref = account_ref_from_token(&credential.access_token).ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!(
                    "{}：access token 里没有 chatgpt_account_id，不是 ChatGPT 订阅账号",
                    credential.label
                ),
            )
        })?;
        let namespace = protocol::identity_namespace(&account_ref);
        let session_key = request
            .conversation_id
            .clone()
            .unwrap_or_else(|| credential.label.clone());
        let opts = protocol::PrepareOptions {
            model: &request.model,
            session_key: &session_key,
            namespace: &namespace,
            client_headers: &request.client_headers,
            identity_mode: self.cfg.identity_mode,
        };
        let passthrough = request.raw_responses.is_some();
        let Prepared {
            mut body,
            headers: mut client_headers,
            tool_aliases,
            model: upstream_model,
        } = match &request.raw_responses {
            Some(raw) => match raw.as_object() {
                Some(o) => protocol::build_passthrough_body(o, &opts),
                None => protocol::build_bridge_body(request, &opts),
            },
            None => protocol::build_bridge_body(request, &opts),
        };
        if let Some(pin_uuid) = pinned_installation_id(credential, &account_ref) {
            apply_pinned_installation_id(&mut body, &mut client_headers, &pin_uuid);
        }
        let session_id = body
            .get("prompt_cache_key")
            .and_then(|v| v.as_str())
            .unwrap_or(&session_key)
            .to_string();
        let service_tier = body
            .get("service_tier")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let headers = protocol::request_headers_with_model(
            &credential.access_token,
            &account_ref,
            &session_id,
            Some(&upstream_model),
            service_tier.as_deref(),
            &client_headers,
        );
        let started = Instant::now();

        // 优先尝试官方主通道 WebSocket v2（先尝试温热连接池与增量续传，失步或断连自动回退新建全量 WS / HTTP SSE）。
        if self.should_try_websocket() {
            if let Some(ws_url) = ws::responses_ws_url(&self.cfg.backend_url) {
                let params_fp = ws::ws_turn_params_fingerprint(&body);

                // 1. 尝试复用池内温热 WebSocket 会话（满足前缀一致时仅发送增量 input + previous_response_id）
                if let Some(mut pooled) = self.ws_pool.checkout(&namespace, &session_id).await {
                    let (turn_body, used_incremental) =
                        match ws::build_incremental_turn_body(&body, &pooled) {
                            Some(inc) => (inc, true),
                            None => (body.clone(), false),
                        };
                    if let Ok(warm_frame) = ws::build_response_create_frame(&turn_body) {
                        if warm_frame.len() < ws::MAX_WS_PAYLOAD_BYTES
                            && pooled.session.send_text(&warm_frame).await.is_ok()
                        {
                            let mut pending_headers = Some(if passthrough {
                                protocol::relay_response_headers(
                                    &pooled.session.upgrade_headers,
                                    &namespace,
                                )
                            } else {
                                Vec::new()
                            });
                            let mut emitted_to_client = false;
                            let mut reader = StreamReader::new(
                                passthrough,
                                tool_aliases.clone(),
                                upstream_model.clone(),
                                started,
                            );
                            let outcome = {
                                let mut sink = |d: Delta| {
                                    if !matches!(d, Delta::Headers(_)) {
                                        if let Some(h) = pending_headers.take() {
                                            on_delta(Delta::Headers(h));
                                        }
                                        emitted_to_client = true;
                                    }
                                    on_delta(d);
                                };
                                reader
                                    .read_ws(
                                        &mut pooled.session,
                                        &account_ref,
                                        &namespace,
                                        self.accounts.as_deref(),
                                        self.cfg.idle_timeout,
                                        Instant::now() + self.cfg.max_turn,
                                        &mut sink,
                                    )
                                    .await
                            };
                            match outcome {
                                Ok(done) => {
                                    if let Some(h) = pending_headers.take() {
                                        on_delta(Delta::Headers(h));
                                    }
                                    if let Some((resp_id, committed)) = ws::compute_committed_items(
                                        body.get("input"),
                                        reader.last_raw_response(),
                                    ) {
                                        pooled.last_response_id = resp_id;
                                        pooled.committed_items = committed;
                                        pooled.params_fingerprint = params_fp;
                                    } else {
                                        pooled.last_response_id.clear();
                                        pooled.committed_items.clear();
                                    }
                                    self.ws_pool.checkin(&namespace, &session_id, pooled);
                                    return Ok(done);
                                }
                                Err(err) => {
                                    if err.kind == UpstreamKind::Auth {
                                        self.note_verdict(
                                            &account_ref,
                                            &credential.access_token,
                                            &Verdict {
                                                kind: err.kind,
                                                message: err.message.clone(),
                                                reset_at_ms: None,
                                            },
                                        );
                                    }
                                    let can_retry_fresh = !emitted_to_client
                                        && (err.kind == UpstreamKind::Upstream
                                            || (used_incremental
                                                && err.kind == UpstreamKind::BadRequest));
                                    if !can_retry_fresh {
                                        return Err(err);
                                    }
                                    tracing::debug!(
                                        %err,
                                        used_incremental,
                                        "温热 Codex WS 连接中断或增量基线失效，透明新建连接重发全量请求"
                                    );
                                }
                            }
                        }
                    }
                }

                // 2. 新建 WebSocket v2 连接发送全量请求，完成后写入温热池供后续轮次增量续传
                if let Ok(ws_frame) = ws::build_response_create_frame(&body) {
                    if ws_frame.len() < ws::MAX_WS_PAYLOAD_BYTES {
                        match ws::connect_responses_ws(&ws_url, &namespace, &headers).await {
                            ws::WsConnectOutcome::Connected(mut ws_sess) => {
                                let conn_created = Instant::now();
                                self.note_usage(&account_ref, &ws_sess.upgrade_headers);
                                if let Err(send_err) = ws_sess.send_text(&ws_frame).await {
                                    tracing::warn!(%send_err, "Codex WS 发送首帧失败，回退 HTTP SSE");
                                } else {
                                    let relay = if passthrough {
                                        protocol::relay_response_headers(
                                            &ws_sess.upgrade_headers,
                                            &namespace,
                                        )
                                    } else {
                                        Vec::new()
                                    };
                                    on_delta(Delta::Headers(relay));
                                    let mut reader = StreamReader::new(
                                        passthrough,
                                        tool_aliases.clone(),
                                        upstream_model.clone(),
                                        started,
                                    );
                                    if let Some(hdr_model) = ws_sess
                                        .upgrade_headers
                                        .get("openai-model")
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        reader.note_server_model(&credential.label, hdr_model);
                                    }
                                    let outcome = reader
                                        .read_ws(
                                            &mut ws_sess,
                                            &account_ref,
                                            &namespace,
                                            self.accounts.as_deref(),
                                            self.cfg.idle_timeout,
                                            Instant::now() + self.cfg.max_turn,
                                            on_delta,
                                        )
                                        .await;
                                    match &outcome {
                                        Ok(_) => {
                                            let (last_response_id, committed_items) =
                                                ws::compute_committed_items(
                                                    body.get("input"),
                                                    reader.last_raw_response(),
                                                )
                                                .unwrap_or_default();
                                            self.ws_pool.checkin(
                                                &namespace,
                                                &session_id,
                                                ws::PooledWsSession {
                                                    session: ws_sess,
                                                    created_at: conn_created,
                                                    last_used: Instant::now(),
                                                    last_response_id,
                                                    committed_items,
                                                    params_fingerprint: params_fp,
                                                },
                                            );
                                        }
                                        Err(e) if e.kind == UpstreamKind::Auth => {
                                            self.note_verdict(
                                                &account_ref,
                                                &credential.access_token,
                                                &Verdict {
                                                    kind: e.kind,
                                                    message: e.message.clone(),
                                                    reset_at_ms: None,
                                                },
                                            );
                                        }
                                        Err(_) => {}
                                    }
                                    return outcome;
                                }
                            }
                            ws::WsConnectOutcome::FallbackToHttp { reason } => {
                                if reason.contains("426") || reason.contains("405") {
                                    self.ws_disabled.store(true, Ordering::Relaxed);
                                }
                                tracing::debug!(%reason, "Codex WS 不可用，无缝回退 HTTP SSE");
                            }
                            ws::WsConnectOutcome::HttpRejected {
                                status,
                                headers: rej_headers,
                                body: rej_body,
                            } => {
                                let verdict = protocol::classify_http_error(
                                    status,
                                    &rej_body,
                                    &rej_headers,
                                    now_ms(),
                                );
                                // 若前置网关对 WS 返回了网页质询页，再给 HTTP 一次机会；凭证/额度错误直接裁决。
                                if verdict.kind != UpstreamKind::Upstream {
                                    self.note_usage(&account_ref, &rej_headers);
                                    self.note_verdict(
                                        &account_ref,
                                        &credential.access_token,
                                        &verdict,
                                    );
                                    let mut err =
                                        UpstreamError::new(verdict.kind, status, verdict.message);
                                    if let Some(reset) = verdict.reset_at_ms {
                                        err = err.with_reset_at_ms(reset);
                                    }
                                    return Err(err);
                                }
                            }
                        }
                    }
                }
            }
        }

        let (res, repairs) = self
            .send(credential, &account_ref, &namespace, &headers, body)
            .await?;
        self.note_usage(&account_ref, res.headers());
        let server_model_hdr = res
            .headers()
            .get("openai-model")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // 上游的头到了就立刻告诉 server（哪怕没什么可转的）：客户端那一侧的响应头等的就是这一刻，
        // 不能等到流结束。只有透传客户端认得这些头，桥接的给空。
        let relay = if passthrough {
            protocol::relay_response_headers(res.headers(), &namespace)
        } else {
            Vec::new()
        };
        on_delta(Delta::Headers(relay));
        let mut reader = StreamReader::new(passthrough, tool_aliases, upstream_model, started);
        if let Some(hdr_model) = server_model_hdr {
            reader.note_server_model(&credential.label, &hdr_model);
        }
        let outcome = reader.read(res, self.cfg.idle_timeout, on_delta).await;
        if let Err(e) = &outcome {
            if e.kind == UpstreamKind::Auth {
                self.note_verdict(
                    &account_ref,
                    &credential.access_token,
                    &Verdict {
                        kind: e.kind,
                        message: e.message.clone(),
                        reset_at_ms: None,
                    },
                );
            }
        }
        if !repairs.is_empty() {
            tracing::debug!(repairs = %repairs.join("; "), "本次请求经过修正");
        }
        outcome
    }

    /// `/v1/responses/compact`：
    /// - 对官方 `chatgpt.com`（已下线旧 `/codex/responses/compact` 端点），直接走 `remote_compaction_v2`
    ///   （在 `/codex/responses` 注入 `{"type":"compaction_trigger"}` 与 `x-codex-beta-features: remote_compaction_v2`），
    ///   返回官方签发的加密 `compaction` 胶囊；
    /// - 对自定义后端或测试桩，优先走 `POST {base}/codex/responses/compact`，若返回 404 再自动回退 `remote_compaction_v2`。
    async fn run_compact(
        &self,
        credential: &Credential,
        raw_body: &Value,
        client_headers: &HashMap<String, String>,
    ) -> Result<(Value, Vec<(String, String)>), UpstreamError> {
        if self.is_official_chatgpt_https() {
            return self
                .run_compact_via_v2_trigger(credential, raw_body, client_headers)
                .await;
        }
        let account_ref = account_ref_from_token(&credential.access_token).ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!(
                    "{}：access token 里没有 chatgpt_account_id，不是 ChatGPT 订阅账号",
                    credential.label
                ),
            )
        })?;
        let namespace = protocol::identity_namespace(&account_ref);
        let raw_obj = raw_body.as_object().ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "compact 请求体必须是 JSON 对象",
            )
        })?;
        let model = raw_obj
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(protocol::DEFAULT_CHAT_MODEL);
        let session_key = client_headers
            .get("session-id")
            .or_else(|| client_headers.get("session_id"))
            .cloned()
            .unwrap_or_else(|| credential.label.clone());
        let opts = protocol::PrepareOptions {
            model,
            session_key: &session_key,
            namespace: &namespace,
            client_headers,
            identity_mode: self.cfg.identity_mode,
        };
        let Prepared {
            mut body,
            headers: mut scoped_client,
            model: upstream_model,
            ..
        } = protocol::build_compact_body(raw_obj, &opts);
        if let Some(pin_uuid) = pinned_installation_id(credential, &account_ref) {
            apply_pinned_installation_id(&mut body, &mut scoped_client, &pin_uuid);
        }
        let session_id = body
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .unwrap_or(&session_key)
            .to_string();
        let mut headers = protocol::request_headers_with_model(
            &credential.access_token,
            &account_ref,
            &session_id,
            Some(&upstream_model),
            None,
            &scoped_client,
        );
        for (k, v) in &mut headers {
            if k == "accept" {
                *v = "application/json".to_string();
            }
        }
        let payload = serde_json::to_vec(&Value::Object(body)).map_err(|e| {
            UpstreamError::new(UpstreamKind::BadRequest, 400, format!("序列化失败：{e}"))
        })?;
        let client = self.client_for(&namespace);
        let mut req = client
            .post(self.compact_url())
            .timeout(self.cfg.max_turn)
            .body(payload);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(cookie) = outbound::infra_cookie_header(&namespace) {
            req = req.header("cookie", cookie);
        }
        let res = req.send().await.map_err(|e| {
            UpstreamError::new(
                if e.is_timeout() {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                },
                if e.is_timeout() { 504 } else { 502 },
                format!("远程压缩请求失败：{e}"),
            )
        })?;
        self.absorb_http_cookies(&namespace, res.headers());
        let status = res.status().as_u16();
        let res_headers = res.headers().clone();
        let text = res.text().await.unwrap_or_default();
        self.note_usage(&account_ref, &res_headers);
        if status == 404 {
            return self
                .run_compact_via_v2_trigger(credential, raw_body, client_headers)
                .await;
        }
        if !(200..300).contains(&status) {
            let verdict = protocol::classify_http_error(status, &text, &res_headers, now_ms());
            self.note_verdict(&account_ref, &credential.access_token, &verdict);
            let mut err = UpstreamError::new(verdict.kind, status, verdict.message);
            if let Some(reset) = verdict.reset_at_ms {
                err = err.with_reset_at_ms(reset);
            }
            return Err(err);
        }
        let parsed: Value = serde_json::from_str(&text).map_err(|_| {
            UpstreamError::new(UpstreamKind::Upstream, 502, "compact 返回了非 JSON 响应")
        })?;
        let relayed = protocol::relay_response_headers(&res_headers, &namespace);
        Ok((parsed, relayed))
    }

    async fn run_compact_via_v2_trigger(
        &self,
        credential: &Credential,
        raw_body: &Value,
        client_headers: &HashMap<String, String>,
    ) -> Result<(Value, Vec<(String, String)>), UpstreamError> {
        let raw_obj = raw_body.as_object().ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "compact 请求体必须是 JSON 对象",
            )
        })?;
        let mut body_map = raw_obj.clone();
        let model = body_map
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(protocol::DEFAULT_CHAT_MODEL)
            .to_string();
        body_map.remove("tools");
        body_map.remove("tool_choice");
        body_map.remove("previous_response_id");

        let mut items = protocol::sanitize_input_items(body_map.get("input"));
        let has_trigger = items.iter().any(|it| {
            it.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "compaction_trigger")
        });
        if !has_trigger {
            items.push(serde_json::json!({ "type": "compaction_trigger" }));
        }
        body_map.insert("input".to_string(), Value::Array(items));

        let mut merged_headers = client_headers.clone();
        let existing_betas = merged_headers
            .get("x-codex-beta-features")
            .cloned()
            .unwrap_or_default();
        if !existing_betas
            .split(',')
            .any(|b| b.trim() == "remote_compaction_v2")
        {
            let next = if existing_betas.trim().is_empty() {
                "remote_compaction_v2".to_string()
            } else {
                format!("{},remote_compaction_v2", existing_betas.trim())
            };
            merged_headers.insert("x-codex-beta-features".to_string(), next);
        }

        let conversation_id = merged_headers
            .get("session-id")
            .or_else(|| merged_headers.get("session_id"))
            .cloned();
        let chat_req = ChatRequest {
            model,
            conversation_id,
            client_headers: merged_headers,
            raw_responses: Some(Arc::new(Value::Object(body_map))),
            ..Default::default()
        };

        let mut relayed_headers: Vec<(String, String)> = Vec::new();
        let mut output_items: Vec<Value> = Vec::new();
        let mut completed_resp: Option<Value> = None;

        let mut sink = |d: Delta| match d {
            Delta::Headers(h) => {
                relayed_headers = h;
            }
            Delta::Raw { event, data } => {
                if let Ok(ev) = serde_json::from_str::<Value>(&data) {
                    let ev_type = ev
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or(event.as_str());
                    if ev_type == "response.output_item.done" {
                        if let Some(it) = ev.get("item").cloned() {
                            output_items.push(it);
                        }
                    } else if ev_type == "response.completed" {
                        completed_resp = ev.get("response").cloned();
                    }
                }
            }
            _ => {}
        };

        let completion = self.run(credential, &chat_req, &mut sink).await?;
        let mut resp_json = completed_resp.or(completion.raw_response).unwrap_or_else(
            || serde_json::json!({ "object": "response.compaction", "output": output_items }),
        );
        if let Some(obj) = resp_json.as_object_mut() {
            let empty_out = obj
                .get("output")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if empty_out && !output_items.is_empty() {
                obj.insert("output".to_string(), Value::Array(output_items));
            }
        }
        Ok((resp_json, relayed_headers))
    }
}

/// 查该 ChatGPT / Codex 账号是否绑定了固定机器码，派生确定性 RFC 4122 UUIDv4 作为 `installation_id`。
fn pinned_installation_id(credential: &Credential, account_ref: &str) -> Option<String> {
    outbound::pinned_uuid_for_scope(&format!("chatgpt:{}", credential.label))
        .or_else(|| outbound::pinned_uuid_for_scope(&format!("codex:{}", credential.label)))
        .or_else(|| outbound::pinned_uuid_for_scope(&format!("chatgpt:{account_ref}")))
        .or_else(|| outbound::pinned_uuid_for_scope(&format!("codex:{account_ref}")))
}

/// 将账号绑定的固定 UUID 写入请求头 `x-codex-installation-id` 与 `client_metadata`（若存在）。
fn apply_pinned_installation_id(
    body: &mut serde_json::Map<String, Value>,
    client_headers: &mut HashMap<String, String>,
    pinned_id: &str,
) {
    client_headers.insert("x-codex-installation-id".to_string(), pinned_id.to_string());
    if let Some(Value::Object(meta)) = body.get_mut("client_metadata") {
        meta.insert(
            "x-codex-installation-id".to_string(),
            Value::String(pinned_id.to_string()),
        );
        if meta.contains_key("installation_id") {
            meta.insert(
                "installation_id".to_string(),
                Value::String(pinned_id.to_string()),
            );
        }
    }
}

impl Upstream for CodexUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }

    fn image<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a crate::images::ImageRequest,
    ) -> BoxFuture<'a, Result<crate::images::GeneratedImage, UpstreamError>> {
        Box::pin(self.run_image(credential, request))
    }

    fn compact_responses<'a>(
        &'a self,
        credential: &'a Credential,
        raw_body: &'a Value,
        client_headers: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<CompactResponse, UpstreamError>> {
        Box::pin(self.run_compact(credential, raw_body, client_headers))
    }
}

// ---------------------------------------------------------------------------
// 出图：收 image_generation_call
// ---------------------------------------------------------------------------

/// 读一次出图请求的流。只关心三样：`image_generation_call` 项（图在 `result`）、模型回的文本
/// （有文本没图 = 工具没被调用，得判断是拒绝还是没干活）、以及 `response.incomplete` 的原因。
#[derive(Default)]
struct ImageCollector {
    image: Option<crate::images::GeneratedImage>,
    text: String,
    incomplete_reason: Option<String>,
    completed: bool,
}

impl ImageCollector {
    async fn read(
        mut self,
        mut res: reqwest::Response,
        idle_timeout: Duration,
    ) -> Result<crate::images::GeneratedImage, UpstreamError> {
        let mut decoder = SseDecoder::default();
        loop {
            let chunk = match tokio::time::timeout(idle_timeout, res.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    if self.completed {
                        break;
                    }
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("上游流中断：{e}"),
                    ));
                }
                Err(_) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!("上游 {} 秒没有动静", idle_timeout.as_secs()),
                    ));
                }
            };
            for ev in decoder.push(&chunk) {
                self.handle(ev)?;
            }
            if self.completed {
                break;
            }
        }
        for ev in decoder.finish() {
            self.handle(ev)?;
        }
        self.finish()
    }

    fn absorb_item(&mut self, item: &Value) {
        match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "image_generation_call" => {
                let Some(b64) = item
                    .get("result")
                    .and_then(|r| r.as_str())
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                else {
                    return;
                };
                if self.image.is_some() {
                    return;
                }
                let output_format = item.get("output_format").and_then(|f| f.as_str());
                let size = protocol::parse_size(item.get("size").and_then(|s| s.as_str()))
                    .or_else(|| crate::images::probe_dimensions_b64(b64));
                self.image = Some(crate::images::GeneratedImage {
                    b64: b64.to_string(),
                    mime: protocol::image_mime(output_format).to_string(),
                    size,
                    revised_prompt: item
                        .get("revised_prompt")
                        .and_then(|p| p.as_str())
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string),
                });
            }
            "message" => {
                if let Some(parts) = item.get("content").and_then(|c| c.as_array()) {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                            if !self.text.is_empty() {
                                self.text.push(' ');
                            }
                            self.text.push_str(t.trim());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle(&mut self, ev: SseEvent) -> Result<(), UpstreamError> {
        let data: Value = match serde_json::from_str(&ev.data) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        let kind = data
            .get("type")
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| ev.event.clone());
        match kind.as_str() {
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    self.absorb_item(item);
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(Value::Array(output)) = data.pointer("/response/output") {
                    for item in output {
                        self.absorb_item(item);
                    }
                }
                if kind == "response.incomplete" {
                    self.incomplete_reason = data
                        .pointer("/response/incomplete_details/reason")
                        .and_then(|r| r.as_str())
                        .map(str::to_string);
                }
                self.completed = true;
            }
            "response.failed" | "error" => {
                let code = data
                    .pointer("/response/error/code")
                    .or_else(|| data.get("code"))
                    .or_else(|| data.pointer("/error/code"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                let message = data
                    .pointer("/response/error/message")
                    .or_else(|| data.get("message"))
                    .or_else(|| data.pointer("/error/message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("");
                let v = protocol::classify_stream_error(code, message);
                return Err(UpstreamError::new(v.kind, status_for(v.kind), v.message));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<crate::images::GeneratedImage, UpstreamError> {
        if let Some(img) = self.image {
            return Ok(img);
        }
        if self.incomplete_reason.as_deref() == Some("content_filter") {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "上游按内容策略拒绝了这次出图",
            ));
        }
        if !self.text.is_empty() {
            let shown: String = self.text.chars().take(300).collect();
            if protocol::looks_like_content_refusal(&self.text) {
                return Err(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("上游按内容策略拒绝了这次出图：{shown}"),
                ));
            }
            // 模型答了话却没调工具：换号多半没用，但也不是请求的错——这个号的套餐可能没开出图。
            return Err(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                404,
                format!("上游没有执行出图，只回了文字：{shown}"),
            ));
        }
        if !self.completed {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "上游流在 response.completed 之前结束",
            ));
        }
        Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "上游没有返回图片",
        ))
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// access token 里的 `chatgpt_account_id`。
pub fn account_ref_from_token(token: &str) -> Option<String> {
    let claims = aetherhub_chatgpt::oauth::decode_jwt_claims(token)?;
    claims
        .get("https://api.openai.com/auth")?
        .get("chatgpt_account_id")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// 读流
// ---------------------------------------------------------------------------

struct StreamReader {
    passthrough: bool,
    tool_aliases: HashMap<String, String>,
    upstream_model: String,
    started: Instant,
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    tool_calls: Vec<ToolCall>,
    /// 透传时每个 output item 是否已经交给客户端过（有些 item 只有 done 没有 delta）。
    text_deltas_seen: bool,
    usage: Option<Usage>,
    routed_model: Option<String>,
    finish: FinishReason,
    completed: bool,
    raw_response: Option<Value>,
    ttft_ms: Option<u64>,
    /// 透传时已经原样交给客户端至少一帧。
    forwarded: bool,
    /// 透传时先扣着的开场帧（`response.created` / `response.in_progress`）。
    ///
    /// 它们一到就转出去的话，客户端那边的流就开了：紧跟着的 `response.failed`（额度用完、限流）
    /// 只能原样转给客户端，这个号这一轮就算失败，换不了号。扣到第一帧真内容再一起放出去；
    /// 先等来的是失败，就整组丢掉，交给上层换下一个号重来，客户端只看见一个干净的开场。
    held: Vec<(String, String)>,
}

impl StreamReader {
    fn new(
        passthrough: bool,
        tool_aliases: HashMap<String, String>,
        upstream_model: String,
        started: Instant,
    ) -> Self {
        Self {
            passthrough,
            tool_aliases,
            upstream_model,
            started,
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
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

    /// 透传一帧：先把扣着的开场帧按原顺序放出去。
    fn forward(&mut self, event: String, data: String, on_delta: DeltaSink<'_>) {
        for (event, data) in std::mem::take(&mut self.held) {
            on_delta(Delta::Raw { event, data });
        }
        self.forwarded = true;
        on_delta(Delta::Raw { event, data });
    }

    async fn read(
        &mut self,
        mut res: reqwest::Response,
        idle_timeout: Duration,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let mut decoder = SseDecoder::default();
        loop {
            let chunk = match tokio::time::timeout(idle_timeout, res.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    if self.completed {
                        break;
                    }
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("上游流中断：{e}"),
                    ));
                }
                Err(_) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!("上游 {} 秒没有动静", idle_timeout.as_secs()),
                    ));
                }
            };
            for ev in decoder.push(&chunk) {
                self.handle(ev, &mut *on_delta)?;
            }
            if self.completed {
                break;
            }
        }
        for ev in decoder.finish() {
            self.handle(ev, &mut *on_delta)?;
        }
        self.finish_completion()
    }

    fn mark_first_byte(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
    }

    fn last_raw_response(&self) -> Option<&Value> {
        self.raw_response.as_ref()
    }

    /// 检测并告警上游静默降智（例如请求 `gpt-6-astra` 却在 `openai-model` 或事件中返回 `gpt-5.5`）。
    fn note_server_model(&mut self, account_label: &str, model: &str) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return;
        }
        let req_base = self.upstream_model.to_ascii_lowercase();
        let got_base = trimmed.to_ascii_lowercase();
        if got_base != req_base && !got_base.starts_with(&format!("{req_base}-")) {
            tracing::warn!(
                account = %account_label,
                requested = %self.upstream_model,
                actual = %trimmed,
                "检测到 Codex 上游模型偏离（可能触发安全缓冲或静默降级）"
            );
        }
        self.routed_model = Some(trimmed.to_string());
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_ws(
        &mut self,
        ws_sess: &mut ws::CodexWsSession,
        account_ref: &str,
        namespace: &str,
        accounts: Option<&ChatGptService>,
        idle_timeout: Duration,
        overall_deadline: Instant,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        while let Some(ev) = ws_sess
            .next_text_event(idle_timeout, overall_deadline)
            .await?
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(&ev.data) {
                let kind = parsed
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(ev.event.as_str());
                match kind {
                    // WS 专有控制帧：实时额度快照与动态响应头，消化后不裸透给只认 SSE 的下游。
                    "codex.rate_limits" => {
                        if let (Some(svc), Some(usage)) = (
                            accounts,
                            ws::usage_from_ws_rate_limits(&parsed, time::OffsetDateTime::now_utc()),
                        ) {
                            if let Some(id) =
                                svc.repo.by_ref(account_ref).ok().flatten().map(|a| a.id)
                            {
                                let _ = svc.record_usage(&id, &usage);
                            }
                        }
                        continue;
                    }
                    "codex.response.metadata" => {
                        if let Some(Value::Object(hdrs)) = parsed.get("headers") {
                            if let Some(m) = hdrs.get("openai-model").and_then(Value::as_str) {
                                self.note_server_model(account_ref, m);
                            }
                            if self.passthrough && !self.forwarded {
                                if let Some(ts) = hdrs
                                    .get(protocol::TURN_STATE_HEADER)
                                    .and_then(Value::as_str)
                                {
                                    if !ts.trim().is_empty() {
                                        on_delta(Delta::Headers(vec![(
                                            protocol::TURN_STATE_HEADER.to_string(),
                                            protocol::tag_turn_state(namespace, ts.trim()),
                                        )]));
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    "responsesapi.websocket_timing" => continue,
                    _ => {}
                }
            }
            self.handle(ev, &mut *on_delta)?;
            if self.completed {
                break;
            }
        }
        self.finish_completion()
    }

    fn restore_item_names(&self, item: &mut Value) {
        let Some(o) = item.as_object_mut() else {
            return;
        };
        let ty = o.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if ty == "function_call" || ty == "custom_tool_call" {
            if let Some(Value::String(name)) = o.get("name").cloned() {
                let restored = protocol::restore_tool_name(&name, &self.tool_aliases);
                if restored != name {
                    o.insert("name".into(), Value::String(restored));
                }
            }
        }
    }

    fn handle(&mut self, ev: SseEvent, on_delta: DeltaSink<'_>) -> Result<(), UpstreamError> {
        let mut data: Value = match serde_json::from_str(&ev.data) {
            Ok(v) => v,
            Err(_) => {
                // 非 JSON 的帧（不该有）：透传原样，桥接忽略。
                if self.passthrough {
                    self.forward(ev.event, ev.data, on_delta);
                }
                return Ok(());
            }
        };
        let kind = data
            .get("type")
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| ev.event.clone());

        match kind.as_str() {
            "response.created" | "response.in_progress" => {
                if let Some(m) = data.pointer("/response/model").and_then(|m| m.as_str()) {
                    self.routed_model = Some(m.to_string());
                }
                // 见 `held`：还没放出过帧就先扣着。
                if self.passthrough && !self.forwarded {
                    let event = if ev.event.is_empty() { kind } else { ev.event };
                    self.held.push((event, data.to_string()));
                    return Ok(());
                }
            }
            "response.output_text.delta" => {
                let delta = data
                    .get("delta")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    self.mark_first_byte();
                    self.text_deltas_seen = true;
                    self.text.push_str(&delta);
                    if !self.passthrough {
                        on_delta(Delta::Text(delta));
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = data
                    .get("delta")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .to_string();
                if !delta.is_empty() {
                    self.mark_first_byte();
                    self.thinking.push_str(&delta);
                    if !self.passthrough {
                        on_delta(Delta::Thinking(delta));
                    }
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = data.get_mut("item") {
                    self.restore_item_names(item);
                }
                if kind == "response.output_item.done" {
                    if let Some(item) = data.get("item").cloned() {
                        self.absorb_item(&item, &mut *on_delta);
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(u) = data.pointer("/response/usage") {
                    self.usage = Some(parse_usage(u));
                }
                if let Some(m) = data.pointer("/response/model").and_then(|m| m.as_str()) {
                    self.routed_model = Some(m.to_string());
                }
                if kind == "response.incomplete" {
                    let reason = data
                        .pointer("/response/incomplete_details/reason")
                        .and_then(|r| r.as_str())
                        .unwrap_or("");
                    self.finish = if reason == "content_filter" {
                        FinishReason::ContentFilter
                    } else {
                        FinishReason::Length
                    };
                }
                if let Some(Value::Array(output)) = data.pointer_mut("/response/output") {
                    for item in output.iter_mut() {
                        self.restore_item_names(item);
                    }
                }
                self.completed = true;
                self.raw_response = data.get("response").cloned();
            }
            "response.failed" => {
                let code = data
                    .pointer("/response/error/code")
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                let message = data
                    .pointer("/response/error/message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("");
                let v = protocol::classify_stream_error(code, message);
                // 透传时已经交出过帧：客户端那边流已经开了，这一帧原样转给它——Codex 认的就是上游
                // 自己的 `response.failed`（`context_length_exceeded` 据此提示压缩、
                // `insufficient_quota` 不再重试）。还没交出过帧就不转，交给上层换号或回真实状态。
                if self.passthrough && self.forwarded {
                    let event = if ev.event.is_empty() {
                        kind.clone()
                    } else {
                        ev.event.clone()
                    };
                    self.forward(event, data.to_string(), on_delta);
                }
                return Err(UpstreamError::new(v.kind, status_for(v.kind), v.message));
            }
            "error" => {
                let code = data
                    .get("code")
                    .and_then(|c| c.as_str())
                    .or_else(|| data.pointer("/error/code").and_then(|c| c.as_str()))
                    .unwrap_or("");
                let message = data
                    .get("message")
                    .and_then(|m| m.as_str())
                    .or_else(|| data.pointer("/error/message").and_then(|m| m.as_str()))
                    .unwrap_or("");
                let v = protocol::classify_stream_error(code, message);
                return Err(UpstreamError::new(v.kind, status_for(v.kind), v.message));
            }
            _ => {}
        }

        if self.passthrough {
            let event = if ev.event.is_empty() { kind } else { ev.event };
            self.forward(event, data.to_string(), on_delta);
        }
        Ok(())
    }

    /// `output_item.done` 的整项：工具调用在这里收；桥接时没有增量的短回答也从这里补。
    fn absorb_item(&mut self, item: &Value, on_delta: DeltaSink<'_>) {
        let ty = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "function_call" | "custom_tool_call" => {
                let name = item
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let id = item
                    .get("call_id")
                    .and_then(|c| c.as_str())
                    .or_else(|| item.get("id").and_then(|c| c.as_str()))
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
                    .and_then(|c| c.as_array())
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                // 短回答可能不发增量只在 done 里给整段。
                if !full.is_empty() && !self.text_deltas_seen && self.text.is_empty() {
                    self.mark_first_byte();
                    self.text.push_str(&full);
                    if !self.passthrough {
                        on_delta(Delta::Text(full));
                    }
                }
            }
            "reasoning" => {
                if let Some(enc) = item
                    .get("encrypted_content")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.thinking_signature = Some(enc.to_string());
                    if !self.passthrough {
                        on_delta(Delta::ThinkingSignature(enc.to_string()));
                    }
                }
            }
            _ => {}
        }
    }

    fn finish_completion(&mut self) -> Result<Completion, UpstreamError> {
        if !self.completed
            && self.text.is_empty()
            && self.thinking.is_empty()
            && self.tool_calls.is_empty()
        {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "上游流在 response.completed 之前结束",
            ));
        }
        // 出过字但上游没发 response.completed 就断了：回答是半截的。当成功收尾的话客户端以为
        // 模型说完了，账本也记一笔成功。官方客户端自己也把这种流当成错误。
        if !self.completed {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "上游流在 response.completed 之前断开，回答不完整",
            ));
        }
        let usage = self.usage.unwrap_or_default();
        let measured = self.usage.is_some();
        if !self.tool_calls.is_empty() && self.finish == FinishReason::Stop {
            self.finish = FinishReason::ToolCalls;
        }
        if self.finish == FinishReason::Stop
            && self.text.is_empty()
            && self.thinking.is_empty()
            && self.tool_calls.is_empty()
        {
            let has_tokens = usage.input_tokens > 0 || usage.output_tokens > 0;
            let has_items = self
                .raw_response
                .as_ref()
                .and_then(|r| r.get("output"))
                .and_then(|o| o.as_array())
                .is_some_and(|a| !a.is_empty());
            if !has_tokens && !has_items {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "上游返回了空流：无内容、无工具调用、无用量",
                ));
            }
        }
        let raw_response = if self.passthrough {
            self.raw_response.clone()
        } else {
            None
        };
        Ok(Completion {
            text: std::mem::take(&mut self.text),
            thinking: std::mem::take(&mut self.thinking),
            tool_calls: std::mem::take(&mut self.tool_calls),
            finish_reason: self.finish,
            usage,
            usage_measured: measured,
            routed_model: self
                .routed_model
                .take()
                .or_else(|| Some(self.upstream_model.clone())),
            ttft_ms: self.ttft_ms,
            turn_ms: self.started.elapsed().as_millis() as u64,
            raw_response,
            thinking_signature: self.thinking_signature.take(),
            redacted_thinking: None,
        })
    }
}

fn status_for(kind: UpstreamKind) -> u16 {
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

fn parse_usage(u: &Value) -> Usage {
    let n = |p: &str| u.pointer(p).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    Usage {
        input_tokens: n("/input_tokens"),
        output_tokens: n("/output_tokens"),
        cache_read_tokens: n("/input_tokens_details/cached_tokens"),
        cache_write_tokens: 0,
        reasoning_tokens: n("/output_tokens_details/reasoning_tokens"),
        // Responses 的 input_tokens 已含缓存读。不标基准，Anthropic 序列化层会把缓存再加一遍，
        // Claude Code 的上下文显示翻倍、没到一半就自动压缩（Cursor / Antigravity 通道早已标）。
        input_basis: InputBasis::IncludesCache,
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn sse_decoder_splits_frames_and_joins_multiline_data() {
        let mut d = SseDecoder::default();
        let evs = d.push(b"event: a\ndata: {\"x\":1}\n\nevent: b\ndata: line1\ndata: line2\n\n: keepalive\n\ndata: tail");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].event, "a");
        assert_eq!(evs[0].data, "{\"x\":1}");
        assert_eq!(evs[1].data, "line1\nline2");
        let rest = d.finish();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].data, "tail");
        let mut d2 = SseDecoder::default();
        let evs = d2.push(b"event: x\r\ndata: 1\r\n\r\n");
        assert_eq!(evs[0].data, "1");
    }

    #[test]
    fn account_ref_comes_from_the_auth_claim() {
        use base64::Engine;
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_bytes());
        let tok = format!(
            "{}.{}.sig",
            b64("{}"),
            b64(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":" acct_9 "}}"#)
        );
        assert_eq!(account_ref_from_token(&tok).as_deref(), Some("acct_9"));
        assert_eq!(account_ref_from_token("not-a-jwt"), None);
    }

    #[test]
    fn usage_is_read_from_the_responses_shape() {
        let u = parse_usage(&serde_json::json!({
            "input_tokens": 120, "output_tokens": 30,
            "input_tokens_details": { "cached_tokens": 100 },
            "output_tokens_details": { "reasoning_tokens": 12 }
        }));
        assert_eq!(u.input_tokens, 120);
        assert_eq!(u.cache_read_tokens, 100);
        assert_eq!(u.reasoning_tokens, 12);
        // input_tokens 含缓存读：Anthropic 口径只报未命中那部分（120-100），别把 100 再加一遍；
        // OpenAI 口径仍报含缓存的 120。
        assert_eq!(u.input_basis, crate::normalized::InputBasis::IncludesCache);
        assert_eq!(u.uncached_input(), 20);
        assert_eq!(u.total_input(), 120);
    }

    #[tokio::test]
    async fn codex_401_triggers_self_heal_refresh_instead_of_immediately_marking_needs_login() {
        use aetherhub_chatgpt::{ChatGptService, ChatGptStatus};
        use aetherhub_store::{Db, MemorySecrets};
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};
        use base64::Engine;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mk_jwt = |acct: &str, exp: i64| {
            let b64 =
                |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_bytes());
            format!(
                "{}.{}.sig",
                b64(r#"{"alg":"RS256"}"#),
                b64(&serde_json::json!({
                    "exp": exp,
                    "https://api.openai.com/auth": { "chatgpt_account_id": acct, "chatgpt_plan_type": "plus" }
                })
                .to_string())
            )
        };

        let rotated_at = mk_jwt("acct_codex_401", 4_000_000_000);
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let fail_refresh = Arc::new(AtomicBool::new(false));

        let app = Router::new()
            .route(
                "/oauth/token",
                post({
                    let rotated_at = rotated_at.clone();
                    let refresh_hits = refresh_hits.clone();
                    let fail_refresh = fail_refresh.clone();
                    move |State(()): State<()>| {
                        let rotated_at = rotated_at.clone();
                        let refresh_hits = refresh_hits.clone();
                        let fail_refresh = fail_refresh.clone();
                        async move {
                            refresh_hits.fetch_add(1, Ordering::SeqCst);
                            if fail_refresh.load(Ordering::SeqCst) {
                                (
                                    axum::http::StatusCode::BAD_REQUEST,
                                    Json(serde_json::json!({
                                        "error": "invalid_grant",
                                        "error_description": "refresh token permanently revoked"
                                    })),
                                )
                            } else {
                                (
                                    axum::http::StatusCode::OK,
                                    Json(serde_json::json!({
                                        "access_token": rotated_at,
                                        "refresh_token": "rt-rotated-codex-0123456789",
                                        "expires_in": 864000
                                    })),
                                )
                            }
                        }
                    }
                }),
            )
            .with_state(());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let svc = Arc::new(
            ChatGptService::new(
                Arc::new(Db::open_in_memory().unwrap()),
                Arc::new(MemorySecrets::new()),
            )
            .with_endpoints(
                &format!("http://{addr}/oauth/token"),
                &format!("http://{addr}/backend-api"),
            ),
        );
        let old_at = mk_jwt("acct_codex_401", 3_900_000_000);
        let up = svc
            .import_text(&format!("{old_at}----rt-initial-codex-0123456789"), None)
            .await
            .unwrap();

        let upstream = CodexUpstream::new(CodexConfig::default(), Some(svc.clone()));
        let verdict = Verdict {
            kind: UpstreamKind::Auth,
            message: "401 token rejected".into(),
            reset_at_ms: None,
        };
        upstream.note_verdict("acct_codex_401", &old_at, &verdict);

        // 1) 首次 401 绝不能同步标 NeedsLogin，后台应自动触发强制刷新并把新 access 写回库。
        assert_eq!(
            svc.get(&up.account.id).unwrap().status,
            ChatGptStatus::Active
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            svc.get(&up.account.id).unwrap().status,
            ChatGptStatus::Active
        );
        assert_eq!(
            svc.access_token(&up.account.id).await.unwrap().expose(),
            rotated_at
        );

        // 2) 当刷新端点本身确认 refresh_token 永久作废时，才把账号标为 NeedsLogin。
        fail_refresh.store(true, Ordering::SeqCst);
        upstream.note_verdict("acct_codex_401", &rotated_at, &verdict);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            svc.get(&up.account.id).unwrap().status,
            ChatGptStatus::NeedsLogin
        );
    }

    #[test]
    fn bridge_mode_extracts_reasoning_encrypted_content_into_thinking_signature() {
        let mut reader = StreamReader::new(false, HashMap::new(), "gpt-5.4".into(), Instant::now());
        let mut deltas = Vec::new();
        reader
            .handle(
                SseEvent {
                    event: "response.output_item.done".into(),
                    data: serde_json::json!({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "reasoning",
                            "id": "rs_1",
                            "encrypted_content": "gAAAAABencrypted_reasoning_blob"
                        }
                    })
                    .to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        reader
            .handle(
                SseEvent {
                    event: "response.output_text.delta".into(),
                    data: serde_json::json!({
                        "type": "response.output_text.delta",
                        "delta": "ok"
                    })
                    .to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        reader
            .handle(
                SseEvent {
                    event: "response.completed".into(),
                    data: serde_json::json!({
                        "type": "response.completed",
                        "response": { "model": "gpt-5.4", "usage": { "input_tokens": 5, "output_tokens": 2 } }
                    })
                    .to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        assert!(deltas.iter().any(
            |d| matches!(d, Delta::ThinkingSignature(s) if s == "gAAAAABencrypted_reasoning_blob")
        ));
        let done = reader.finish_completion().unwrap();
        assert_eq!(
            done.thinking_signature.as_deref(),
            Some("gAAAAABencrypted_reasoning_blob")
        );
    }
}
