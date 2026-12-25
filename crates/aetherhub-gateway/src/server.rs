//! 本机 `127.0.0.1` 上的 HTTP 服务。
//!
//! 只做三件事：认方言、把请求交给 [`Lane`] + [`Upstream`]、把结果按方言写回去（流式走 SSE）。
//! 业务逻辑一行都不在这里——解析在 `inbound::parse`，事件序列在 `inbound::serialize`，
//! 号在 `Lane`，推理在 `Upstream`，所以这一层能用假后端从头到尾测。
//!
//! 路由同时挂在 `/v1`、`/openai/v1`、`/anthropic/v1` 下，并容忍客户端把 `/v1` 写进 Base URL 后
//! 拼出来的 `/v1/v1/…`——那不是客户的错，直接 404 只会让人以为服务挂了。
//!
//! 另有按客户端的一组口：`/client/{claude|codex|opencode|grok|pi|dsh}/v1/…`。一键接入写进客户端的就是
//! 这种地址，从这里进来的请求按那个客户端自己的路由选模型（见 [`crate::routes`]）。

use crate::channel::{qualify, Capability, Channel, ChannelRegistry, Channels};
use crate::channel_store::ChannelStore;
use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{self, GeneratedImage, ImageRequest};
use crate::inbound::{
    parse_request, protocol_error, responses_failed_event, Dialect, Serializer, SseFrame,
};
use crate::inference::STATIC_MODELS;
use crate::lane::{Credential, Lane, Outcome};
use crate::ledger::{BillingMeta, Ledger, RequestRecord};
use crate::media::{self, MediaJobs};
use crate::normalized::{estimate_tokens, ChatRequest, Completion, Delta, RawInbound, Usage};
use crate::pricing;
use crate::reqlog::{LogEntry, RequestLog};
use crate::routes::{self, ClientRoutes};
use crate::sub_keys::{AuthError, AuthPrincipal, KeyRing, SubKeyStore};
use crate::upstream::Upstream;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::mpsc;

const MAX_CACHED_RESPONSE_TURNS: usize = 256;
const RESPONSE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const MAX_SESSION_AFFINITY_ENTRIES: usize = 512;
const SESSION_AFFINITY_TTL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

#[derive(Clone, Debug)]
struct SessionBinding {
    channel_id: String,
    account_label: String,
    saved_at: std::time::Instant,
}

/// 进程内防风控会话粘性缓存：`session_key -> (channel_id, account_label)`，滑动 60 分钟 TTL。
/// 仅在绑定的账号/通道进入冷却或耗尽时破粘切号，保持 Prompt Cache 命中并避免每请求乱跳号。
#[derive(Default)]
pub struct SessionAffinityCache {
    entries: Mutex<std::collections::HashMap<String, SessionBinding>>,
}

impl SessionAffinityCache {
    pub fn get(&self, key: &str) -> Option<(String, String)> {
        let k = key.trim();
        if k.is_empty() {
            return None;
        }
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().expect("session affinity cache");
        guard.retain(|_, v| now.saturating_duration_since(v.saved_at) <= SESSION_AFFINITY_TTL);
        let entry = guard.get_mut(k)?;
        entry.saved_at = now;
        Some((entry.channel_id.clone(), entry.account_label.clone()))
    }

    pub fn put(&self, key: String, channel_id: &str, account_label: &str) {
        let k = key.trim().to_string();
        if k.is_empty() || channel_id.trim().is_empty() || account_label.trim().is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().expect("session affinity cache");
        guard.retain(|_, v| now.saturating_duration_since(v.saved_at) <= SESSION_AFFINITY_TTL);
        if guard.len() >= MAX_SESSION_AFFINITY_ENTRIES && !guard.contains_key(&k) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.saved_at)
                .map(|(key, _)| key.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            k,
            SessionBinding {
                channel_id: channel_id.to_string(),
                account_label: account_label.to_string(),
                saved_at: now,
            },
        );
    }
}

/// RAII 并发槽位守卫：确保客户端断流（`tokio::select!` 取消）、重复号 `break` 或意外提前返回时
/// 100% 归还 `inflight` 槽位，杜绝锁号泄漏。
struct InflightGuard<'a> {
    lane: &'a dyn Lane,
    credential: &'a Credential,
    settled: bool,
}

impl<'a> InflightGuard<'a> {
    fn new(lane: &'a dyn Lane, credential: &'a Credential) -> Self {
        Self {
            lane,
            credential,
            settled: false,
        }
    }

    fn disarm(&mut self) {
        self.settled = true;
    }
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.lane.release_aborted(self.credential);
        }
    }
}

/// 提取稳定会话键：显式会话头 → 显式请求体字段 → `sha256(model + system前缀 + 首条user前缀)`。
fn derive_session_key(
    principal_id: &str,
    headers: &HeaderMap,
    body: &Value,
    request: &ChatRequest,
) -> Option<String> {
    for hdr in [
        "x-session-id",
        "session-id",
        "session_id",
        "x-conversation-id",
        "conversation_id",
        "thread-id",
    ] {
        if let Some(v) = headers
            .get(hdr)
            .and_then(|h| h.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("{principal_id}:hdr:{v}"));
        }
    }
    for field in [
        "prompt_cache_key",
        "session_id",
        "sessionId",
        "conversation_id",
        "user",
    ] {
        if let Some(v) = body
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("{principal_id}:body:{v}"));
        }
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(principal_id.as_bytes());
    hasher.update(b"\n");
    hasher.update(request.model.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\n");
    if let Some(sys) = request
        .messages
        .iter()
        .find(|m| m.role == crate::normalized::Role::System)
    {
        let prefix: String = sys.text.chars().take(256).collect();
        hasher.update(prefix.as_bytes());
    }
    hasher.update(b"\n");
    if let Some(usr) = request
        .messages
        .iter()
        .find(|m| m.role == crate::normalized::Role::User)
    {
        let prefix: String = usr.text.chars().take(256).collect();
        hasher.update(prefix.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    Some(format!("{principal_id}:fp:{hex}"))
}

#[derive(Clone)]
struct CachedResponseTurn {
    principal_id: String,
    response_id: String,
    items: Vec<Value>,
    saved_at: std::time::Instant,
}

/// `/v1/responses` 的进程内有状态 `previous_response_id` 缓存（按鉴权身份隔离、最多 256 条、30 分钟 TTL）。
#[derive(Default)]
pub struct ResponseTurnCache {
    entries: Mutex<VecDeque<CachedResponseTurn>>,
}

impl ResponseTurnCache {
    pub fn get(&self, principal_id: &str, response_id: &str) -> Option<Vec<Value>> {
        let rid = response_id.trim();
        if rid.is_empty() {
            return None;
        }
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().expect("response turn cache");
        guard.retain(|e| now.duration_since(e.saved_at) <= RESPONSE_CACHE_TTL);
        let pos = guard
            .iter()
            .position(|e| e.principal_id == principal_id && e.response_id == rid)?;
        let mut entry = guard.remove(pos)?;
        let items = entry.items.clone();
        entry.saved_at = now;
        guard.push_back(entry);
        Some(items)
    }

    pub fn put(&self, principal_id: String, response_id: String, items: Vec<Value>) {
        let rid = response_id.trim().to_string();
        if rid.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().expect("response turn cache");
        guard.retain(|e| {
            now.duration_since(e.saved_at) <= RESPONSE_CACHE_TTL
                && !(e.principal_id == principal_id && e.response_id == rid)
        });
        while guard.len() >= MAX_CACHED_RESPONSE_TURNS {
            guard.pop_front();
        }
        guard.push_back(CachedResponseTurn {
            principal_id,
            response_id: rid,
            items,
            saved_at: now,
        });
    }
}

pub struct Gateway {
    /// 全部通道。选路见 [`ChannelRegistry::resolve`]：前缀强制，裸名走用户默认通道。
    /// 用户建 / 删通道时整张换掉（见 [`Channels`]）：每个请求开头拿一份快照，跑完为止都用它。
    pub channels: Channels,
    /// 可选的本地口令（兼容单测直接构造；`GatewayService` 走 `keyring` 实时热更新主口令与子密钥）。
    pub api_key: Option<String>,
    /// 内存鉴权环：主口令 + 子密钥（`nxk-…`）+ 三段式 Nexus Cursor JWT。与 `GatewayService` 共享同一把锁。
    pub keyring: Arc<RwLock<KeyRing>>,
    /// 子密钥存储：用于在请求收尾时把扣减的 `used_micros` 同步持久化。
    pub sub_keys: Option<Arc<SubKeyStore>>,
    /// 用户通道存储：用于读取每条通道的 `multiplier_bps` 倍率。
    pub channel_store: Option<Arc<ChannelStore>>,
    /// 请求账本。`None` = 不记（测试、examples）。
    pub ledger: Option<Arc<Ledger>>,
    /// 异步媒体任务（生视频）的登记簿：`request_id → 通道 / 账号`，状态轮询要回到创建它的号。
    /// `None` = 不落库（测试、examples），视频任务只活在这一次进程里也查不到。
    pub media_jobs: Option<Arc<MediaJobs>>,
    /// 按客户端的路由。和服务层共用一把锁：接入页改了路由，正在听的网关下一发就照新的走。
    pub routes: Arc<RwLock<ClientRoutes>>,
    /// 最近请求的明细。`None` = 不记（测试、examples）。
    pub log: Option<Arc<RequestLog>>,
    /// Mesh 共享网络服务（用于全双工 Cursor 原生协议 Mesh 出借/借用）。
    pub mesh: Option<Arc<aetherhub_mesh::MeshService>>,
    /// 本机监听端口（供 `GetServerConfig` 回包把 `agentUrlConfig` 改写为 `http://localhost:<port>`）。
    pub bound_port: Option<u16>,
    /// 可选的公网反代地址（如 `https://gw.example.com`），与 `GatewayService` 共享锁。
    pub public_url: Arc<RwLock<Option<String>>>,
    /// `/v1/responses` 的 `previous_response_id` 会话轮次缓存。
    pub response_cache: Arc<ResponseTurnCache>,
    /// 进程内会话粘性缓存（60 min 滑动 TTL）。
    pub session_affinity: Arc<SessionAffinityCache>,
}

impl Gateway {
    /// 只有一条 Cursor 通道的网关。给测试与 examples。
    pub fn single(lane: Arc<dyn Lane>, upstream: Arc<dyn Upstream>) -> Self {
        Self {
            channels: ChannelRegistry::new(crate::channel::cursor_channel(lane, upstream)).into(),
            api_key: None,
            keyring: Arc::default(),
            sub_keys: None,
            channel_store: None,
            ledger: None,
            media_jobs: None,
            routes: Arc::default(),
            log: None,
            mesh: None,
            bound_port: None,
            public_url: Arc::default(),
            response_cache: Arc::default(),
            session_affinity: Arc::default(),
        }
    }

    pub fn local_cursor_url(&self) -> Option<String> {
        self.bound_port.map(|p| format!("http://localhost:{p}"))
    }

    /// 对外可达地址：优先取配置好的 `public_url`（剥除末尾 `/`），未设则回退本机 `http://localhost:<port>`。
    pub fn effective_public_url(&self) -> Option<String> {
        if let Some(url) = self
            .public_url
            .read()
            .expect("public url")
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(url.trim_end_matches('/').to_string());
        }
        self.local_cursor_url()
    }

    pub fn channel_multiplier_bps(&self, channel_id: &str) -> u32 {
        self.channel_store
            .as_ref()
            .map(|s| s.multiplier_bps(channel_id))
            .unwrap_or(pricing::DEFAULT_MULTIPLIER_BPS)
    }

    /// 此刻的通道表。一个请求从头到尾用同一份：中途用户删了通道，在途的这一发照旧跑完。
    pub fn registry(&self) -> Arc<ChannelRegistry> {
        self.channels.load()
    }

    /// 这个客户端的这次请求实际要的模型。不在客户端作用域里、或这个客户端没配路由，原样返回。
    pub fn scoped_model(&self, client: Option<&str>, model: &str) -> String {
        let Some(client) = client else {
            return model.to_string();
        };
        let routes = self.routes.read().expect("client routes");
        match routes.get(client) {
            Some(route) => routes::resolve(route, client, model, &self.registry()),
            None => model.to_string(),
        }
    }

    /// 带子密钥 `client_routes` 覆盖优先级的模型选路。
    pub fn scoped_model_for(
        &self,
        principal: &AuthPrincipal,
        client: Option<&str>,
        model: &str,
    ) -> String {
        if let Some(c) = client {
            if let Some(route) = principal
                .sub_key()
                .and_then(|sk| sk.client_routes.as_ref())
                .and_then(|r| r.get(c))
            {
                return routes::resolve(route, c, model, &self.registry());
            }
        }
        self.scoped_model(client, model)
    }

    /// 连通道都没进就结束了的请求：口令不对、请求体坏了。记一行，排障时最想看到的就是它。
    fn reject(
        &self,
        client: Option<&str>,
        dialect: Dialect,
        model: &str,
        status: u16,
        message: &str,
    ) {
        if let Some(log) = &self.log {
            log.push(LogEntry {
                client: client.map(str::to_string),
                dialect: dialect_name(dialect).to_string(),
                requested: model.to_string(),
                ok: false,
                status,
                kind: Some(
                    if matches!(status, 401 | 403) {
                        "auth"
                    } else {
                        "bad_request"
                    }
                    .to_string(),
                ),
                error: Some(message.to_string()),
                attempt: 1,
                ..LogEntry::default()
            });
        }
    }
}

type Shared = Arc<Gateway>;

/// 请求从哪个客户端作用域进来。`/v1/…` 是 `None`。
#[derive(Debug, Clone, Copy)]
struct Scope(Option<&'static str>);

/// 一次方言口请求的来龙去脉：记账、记明细、回报 lane 都要用。
#[derive(Clone)]
struct Ctx {
    client: Option<&'static str>,
    dialect: Dialect,
    stream: bool,
    /// 客户端报的模型名（响应里原样回显它）。
    requested: String,
    /// 选路后要的模型：lane 按它冷却、账本按它记。
    model_label: String,
    /// 用于防风控会话粘性的稳定键。
    session_key: Option<String>,
}

/// 客户端请求头里与上游协议有关的那几个，转给后端前先挑出来（小写键）。
///
/// 白名单而不是全转：`authorization` 是我们自己的口令、`host` / `content-length` 是这一跳的，
/// `x-forwarded-*` 之类会暴露拓扑。Codex CLI 每个请求都带一组 `x-codex-*` 与 `session_id`，
/// 上游据此判定设备与会话——透传时要带着走（按账号收敛后）。
pub fn pick_client_headers(headers: &HeaderMap) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for (name, value) in headers {
        let key = name.as_str().to_ascii_lowercase();
        let allowed = (key.starts_with("x-codex-")
            || key.starts_with("x-openai-")
            || key.starts_with("x-client-"))
            || matches!(
                key.as_str(),
                "originator"
                    | "user-agent"
                    | "session-id"
                    | "session_id"
                    | "conversation_id"
                    | "thread-id"
                    | "accept-language"
                    | "openai-beta"
            );
        let denied = key.starts_with("x-forwarded-") || key == "x-real-ip" || key == "x-request-id";
        if !allowed || denied {
            continue;
        }
        if let Ok(v) = value.to_str() {
            if !v.trim().is_empty() {
                out.insert(key, v.trim().to_string());
            }
        }
    }
    out
}

/// 原样转发给 API Key 供应商时一并带上的头（小写键）。客户端直连供应商时本来就会发它们：
/// `anthropic-beta` 管着交错思考、1M 上下文这些开关，`user-agent` 有的编码套餐拿来认客户端。
pub fn pick_passthrough_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    const KEEP: &[&str] = &["anthropic-beta", "anthropic-version", "user-agent", "x-app"];
    headers
        .iter()
        .filter_map(|(name, value)| {
            let key = name.as_str().to_ascii_lowercase();
            if !KEEP.contains(&key.as_str()) {
                return None;
            }
            let v = value.to_str().ok()?.trim();
            (!v.is_empty()).then(|| (key, v.to_string()))
        })
        .collect()
}

/// 流式请求在回响应头之前最多等这么久，看是开始出字还是一个字没出就失败了：前者开流，
/// 后者能用真实 HTTP 状态回（限流 / 请求问题）。ChatGPT 通道顺带要把会话状态印 / 额度头挂到
/// 客户端响应上，也只能在首字节之前。带深度思考的模型首字更慢，放宽到 25 秒。
const FIRST_BYTE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(25);

fn dialect_name(d: Dialect) -> &'static str {
    match d {
        Dialect::OpenAiChat => "openai",
        Dialect::AnthropicMessages => "anthropic",
        Dialect::OpenAiResponses => "responses",
        Dialect::GeminiGenerateContent => "gemini",
    }
}

/// 在途流式增量跟踪：若客户端在中途断开 SSE（`disconnect.closed()`），凭这里攒下的已吐出字数
/// 与实际命中的通道 / 账号补记消费 token 与费用，堵住「流到 99% 按取消白嫖配额」的漏洞。
#[derive(Default)]
struct StreamProgress {
    inner: Mutex<StreamProgressState>,
}

#[derive(Default)]
struct StreamProgressState {
    started: Option<std::time::Instant>,
    ttft_ms: Option<u64>,
    attempt: u8,
    channel_id: Option<&'static str>,
    passthrough: bool,
    account: Option<String>,
    routed_model: Option<String>,
    emitted: bool,
    emitted_text: String,
    settled: bool,
}

impl StreamProgress {
    fn begin_attempt(
        &self,
        channel_id: &'static str,
        passthrough: bool,
        account: &str,
        started: std::time::Instant,
        attempt: u8,
    ) {
        let mut s = self.inner.lock().expect("stream progress");
        s.started = Some(started);
        s.ttft_ms = None;
        s.attempt = attempt;
        s.channel_id = Some(channel_id);
        s.passthrough = passthrough;
        s.account = Some(account.to_string());
        s.routed_model = None;
        s.emitted = false;
        s.emitted_text.clear();
        s.settled = false;
    }

    fn is_passthrough(&self) -> bool {
        self.inner.lock().expect("stream progress").passthrough
    }

    fn observe_delta(&self, d: &Delta) {
        let reaches = reaches_the_client(d);
        let mut s = self.inner.lock().expect("stream progress");
        if reaches && !s.emitted {
            s.emitted = true;
            if let Some(st) = s.started {
                s.ttft_ms = Some(st.elapsed().as_millis() as u64);
            }
        }
        const MAX_TRACKED_BYTES: usize = 512 * 1024;
        match d {
            Delta::Text(t) | Delta::Thinking(t) | Delta::RedactedThinking(t) => {
                if s.emitted_text.len() < MAX_TRACKED_BYTES {
                    s.emitted_text.push_str(t);
                }
            }
            Delta::Raw { data, .. } => {
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if s.routed_model.is_none() {
                        if let Some(m) = v
                            .get("model")
                            .and_then(Value::as_str)
                            .or_else(|| v.pointer("/response/model").and_then(Value::as_str))
                            .filter(|m| !m.is_empty())
                        {
                            s.routed_model = Some(m.to_string());
                        }
                    }
                    if s.emitted_text.len() < MAX_TRACKED_BYTES {
                        for ptr in [
                            "/delta/text",
                            "/delta/thinking",
                            "/choices/0/delta/content",
                            "/choices/0/delta/reasoning_content",
                        ] {
                            if let Some(txt) = v.pointer(ptr).and_then(Value::as_str) {
                                s.emitted_text.push_str(txt);
                            }
                        }
                        if let Some(txt) = v.get("delta").and_then(Value::as_str) {
                            s.emitted_text.push_str(txt);
                        }
                    }
                }
            }
            Delta::Headers(_) | Delta::ThinkingSignature(_) => {}
        }
    }

    fn mark_settled(&self) {
        self.inner.lock().expect("stream progress").settled = true;
    }
}

fn estimate_request_input_tokens(req: &ChatRequest) -> u32 {
    let mut text = String::new();
    for m in &req.messages {
        text.push_str(&m.text);
        text.push('\n');
        for tc in &m.tool_calls {
            text.push_str(&tc.name);
            text.push_str(&tc.arguments);
        }
        for tr in &m.tool_results {
            text.push_str(&tr.text);
        }
    }
    for t in &req.tools {
        text.push_str(&t.name);
        text.push_str(&t.description);
        text.push_str(&t.parameters.to_string());
    }
    estimate_tokens(&text).max(1)
}

pub(crate) fn compute_and_charge_billing(
    gw: &Gateway,
    channel_id: &str,
    principal: &AuthPrincipal,
    base_cost_micros: i64,
) -> (i64, i64) {
    let channel_bps = gw.channel_multiplier_bps(channel_id);
    let (key_bps, per_req) = match principal.sub_key() {
        Some(sk) => (sk.multiplier_bps, sk.per_request_micros),
        None => (pricing::DEFAULT_MULTIPLIER_BPS, None),
    };
    let billed_micros = pricing::apply_multipliers(base_cost_micros, channel_bps, key_bps, per_req);
    if let Some(sk) = principal.sub_key() {
        if billed_micros > 0 {
            let now_ms = crate::ledger::now_ms();
            if let Some(store) = &gw.sub_keys {
                store.charge_at(sk, billed_micros, now_ms);
            } else {
                sk.add_used_micros_at(billed_micros, now_ms);
            }
        }
    }
    (base_cost_micros, billed_micros)
}

/// 一次请求收尾：先告诉 lane（它据此接力 / 冷却），再算价、扣子密钥额度、记账、记明细。
#[allow(clippy::too_many_arguments)]
fn settle(
    gw: &Gateway,
    channel: &Channel,
    credential: &Credential,
    ctx: &Ctx,
    principal: &AuthPrincipal,
    result: &Result<Completion, UpstreamError>,
    started: std::time::Instant,
    attempt: u8,
) {
    let model = ctx.model_label.as_str();
    match result {
        Ok(c) => channel
            .lane
            .report(credential, model, Outcome::Ok(&c.usage)),
        Err(e) => channel.lane.report(credential, model, Outcome::Err(e)),
    }
    let elapsed = started.elapsed().as_millis() as u64;
    if let Some(log) = &gw.log {
        let mut entry = log_entry(ctx, Some(channel.id), Some(&credential.label), attempt);
        match result {
            Ok(c) => {
                entry.ok = true;
                entry.status = 200;
                entry.routed = c.routed_model.clone();
                entry.input_tokens = c.usage.input_tokens;
                entry.output_tokens = c.usage.output_tokens;
                entry.cache_read_tokens = c.usage.cache_read_tokens;
                entry.ttft_ms = c.ttft_ms;
                entry.duration_ms = if c.turn_ms > 0 { c.turn_ms } else { elapsed };
            }
            Err(e) => {
                entry.status = e.status;
                entry.kind = Some(e.kind.as_str().to_string());
                entry.error = Some(e.message.clone());
                entry.duration_ms = elapsed;
            }
        }
        log.push(entry);
    }

    let (base_cost_micros, billed_micros) = match result {
        Ok(c) => {
            let uncached = u64::from(c.usage.uncached_input());
            let priced_model = c.routed_model.as_deref().unwrap_or(model);
            let base = pricing::chat_cost_micros(
                priced_model,
                uncached,
                u64::from(c.usage.output_tokens),
                u64::from(c.usage.cache_read_tokens),
                u64::from(c.usage.cache_write_tokens),
            );
            compute_and_charge_billing(gw, channel.id, principal, base)
        }
        Err(_) => (0, 0),
    };

    let Some(ledger) = &gw.ledger else { return };
    let sk_meta = principal.sub_key();
    let billing = BillingMeta {
        sub_key_id: sk_meta.map(|s| s.id.as_str()),
        sub_key_label: sk_meta.map(|s| s.label.as_str()),
        client: ctx.client,
        base_cost_micros,
        billed_micros,
    };
    match result {
        Ok(c) => ledger.record_billed(
            RequestRecord {
                channel: channel.id,
                account: &credential.label,
                model,
                routed: c.routed_model.as_deref(),
                dialect: dialect_name(ctx.dialect),
                ok: true,
                status: 200,
                kind: None,
                usage: c.usage,
                usage_measured: c.usage_measured,
                ttft_ms: c.ttft_ms,
                duration_ms: if c.turn_ms > 0 { c.turn_ms } else { elapsed },
            },
            billing,
        ),
        Err(e) => ledger.record_billed(
            RequestRecord {
                channel: channel.id,
                account: &credential.label,
                model,
                routed: None,
                dialect: dialect_name(ctx.dialect),
                ok: false,
                status: e.status,
                kind: Some(e.kind.as_str()),
                usage: Default::default(),
                usage_measured: false,
                ttft_ms: None,
                duration_ms: elapsed,
            },
            billing,
        ),
    }
}

/// 客户端中途掐断了已经出字的 SSE 流：按已发出的字数估算消耗并正常扣账、入账本。
fn settle_aborted_stream(
    gw: &Gateway,
    ctx: &Ctx,
    principal: &AuthPrincipal,
    request: &ChatRequest,
    progress: &StreamProgress,
) {
    let snap = {
        let mut s = progress.inner.lock().expect("stream progress");
        if s.settled || !s.emitted {
            return;
        }
        s.settled = true;
        (
            s.channel_id.unwrap_or(crate::channel::CURSOR),
            s.account.clone().unwrap_or_else(|| "unknown".into()),
            s.routed_model.clone(),
            s.started
                .map(|st| st.elapsed().as_millis() as u64)
                .unwrap_or(0),
            s.ttft_ms,
            s.attempt.max(1),
            std::mem::take(&mut s.emitted_text),
        )
    };
    let (channel_id, account, routed_model, elapsed, ttft_ms, attempt, emitted_text) = snap;
    let est_in = estimate_request_input_tokens(request);
    let est_out = estimate_tokens(&emitted_text).max(1);
    let usage = Usage {
        input_tokens: est_in,
        output_tokens: est_out,
        ..Default::default()
    };
    let priced_model = routed_model.as_deref().unwrap_or(ctx.model_label.as_str());
    let base = pricing::chat_cost_micros(priced_model, u64::from(est_in), u64::from(est_out), 0, 0);
    let (base_cost_micros, billed_micros) =
        compute_and_charge_billing(gw, channel_id, principal, base);

    if let Some(log) = &gw.log {
        let mut entry = log_entry(ctx, Some(channel_id), Some(&account), attempt);
        entry.ok = false;
        entry.status = 499;
        entry.kind = Some("cancelled".to_string());
        entry.error = Some("client disconnected mid-stream".to_string());
        entry.routed = routed_model.clone();
        entry.input_tokens = est_in;
        entry.output_tokens = est_out;
        entry.ttft_ms = ttft_ms;
        entry.duration_ms = elapsed;
        log.push(entry);
    }
    if let Some(ledger) = &gw.ledger {
        let sk_meta = principal.sub_key();
        ledger.record_billed(
            RequestRecord {
                channel: channel_id,
                account: &account,
                model: ctx.model_label.as_str(),
                routed: routed_model.as_deref(),
                dialect: dialect_name(ctx.dialect),
                ok: false,
                status: 499,
                kind: Some("cancelled"),
                usage,
                usage_measured: false,
                ttft_ms,
                duration_ms: elapsed,
            },
            BillingMeta {
                sub_key_id: sk_meta.map(|s| s.id.as_str()),
                sub_key_label: sk_meta.map(|s| s.label.as_str()),
                client: ctx.client,
                base_cost_micros,
                billed_micros,
            },
        );
    }
}

fn log_entry(ctx: &Ctx, channel: Option<&str>, account: Option<&str>, attempt: u8) -> LogEntry {
    LogEntry {
        client: ctx.client.map(str::to_string),
        dialect: dialect_name(ctx.dialect).to_string(),
        stream: ctx.stream,
        requested: ctx.requested.clone(),
        target: (ctx.model_label != ctx.requested).then(|| ctx.model_label.clone()),
        channel: channel.map(str::to_string),
        account: account.map(str::to_string),
        attempt,
        ..LogEntry::default()
    }
}

/// 一个号都拿不到就结束了（号池空、全在冷却）：没有账号可记，明细里照样留一行。
fn log_unserved(gw: &Gateway, ctx: &Ctx, channel: &str, e: &UpstreamError) {
    if let Some(log) = &gw.log {
        let mut entry = log_entry(ctx, Some(channel), None, 1);
        entry.status = e.status;
        entry.kind = Some(e.kind.as_str().to_string());
        entry.error = Some(e.message.clone());
        log.push(entry);
    }
}

/// 入站请求体上限。Axum 默认 2 MB，`Bytes` 抽取时直接 413，handler / 上游都进不去，
/// 客户端看到的是一句英文 `Failed to buffer the request body: length limit exceeded`。
/// 64 MB 和出图参考图、Connect 信封同一量级；云端 TS 网关是 32 MB，本机回环多给一点，
/// 两张 20 MB 的 data URL 也过得去。
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// 语音转写（`/v1/audio/transcriptions`）multipart 请求体上限（32 MB）。
pub const MAX_AUDIO_BODY_BYTES: usize = 32 * 1024 * 1024;

const CORS_ALLOW_METHODS: &str = "GET, POST, PUT, DELETE, OPTIONS";
const CORS_ALLOW_HEADERS: &str = "authorization, x-api-key, x-goog-api-key, content-type, accept, \
anthropic-version, anthropic-beta, anthropic-dangerous-direct-browser-access, \
openai-beta, openai-organization, openai-project, x-stainless-arch, x-stainless-lang, \
x-stainless-os, x-stainless-package-version, x-stainless-runtime, \
x-stainless-runtime-version, x-client-request-id, user-agent";

fn is_cursor_native_path(path: &str) -> bool {
    path == "/cursor"
        || path.starts_with("/cursor/")
        || path.starts_with("/aiserver.v1.")
        || path.starts_with("/agent.v1.")
        || path.starts_with("/auth/")
        || path.starts_with("/oauth/")
}

/// 经过 Nginx / Caddy / Cloudflare 等反向代理转发的流量绝不能享受本机免密回环豁免。
pub fn is_reverse_proxied(headers: &HeaderMap) -> bool {
    headers.contains_key("x-forwarded-for")
        || headers.contains_key("x-forwarded-host")
        || headers.contains_key("x-real-ip")
        || headers.contains_key("cf-connecting-ip")
}

fn attach_cors_headers(
    res: &mut Response,
    req_origin: Option<&HeaderValue>,
    extra_req_headers: Option<&str>,
) {
    let origin_val = req_origin
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("*"));
    let headers_val = match extra_req_headers.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) => HeaderValue::from_str(&format!("{CORS_ALLOW_HEADERS}, {extra}"))
            .unwrap_or_else(|_| HeaderValue::from_static(CORS_ALLOW_HEADERS)),
        None => HeaderValue::from_static(CORS_ALLOW_HEADERS),
    };
    let h = res.headers_mut();
    h.insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
    h.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(CORS_ALLOW_METHODS),
    );
    h.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_HEADERS,
        headers_val,
    );
    h.insert(
        axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("*"),
    );
    h.insert(
        axum::http::header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
    h.insert(axum::http::header::VARY, HeaderValue::from_static("Origin"));
}

/// 标准方言路由与 `/healthz` 的浏览器 CORS 预检（204）与响应头注入。
/// `/cursor/*` 保留它自己的严格 `vscode-file://vscode-app` 源站校验，不走这里。
async fn gateway_cors(req: Request, next: Next) -> Response {
    if is_cursor_native_path(req.uri().path()) {
        return next.run(req).await;
    }
    let origin = req.headers().get(axum::http::header::ORIGIN).cloned();
    let req_headers = req
        .headers()
        .get(axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(&mut res, origin.as_ref(), req_headers.as_deref());
        return res;
    }
    let mut res = next.run(req).await;
    attach_cors_headers(&mut res, origin.as_ref(), req_headers.as_deref());
    res
}

fn v1_routes(gw: Shared, scope: Scope) -> Router {
    let audio_stt_routes = Router::new()
        .route("/audio/transcriptions", post(audio_transcriptions))
        .route("/v1/audio/transcriptions", post(audio_transcriptions))
        .layer(DefaultBodyLimit::max(MAX_AUDIO_BODY_BYTES));
    Router::new()
        .route("/chat/completions", post(chat_completions))
        .route("/messages", post(messages))
        .route("/messages/count_tokens", post(count_tokens))
        .route("/responses", post(responses))
        .route("/responses/compact", post(responses_compact))
        .route("/embeddings", post(embeddings))
        .route("/rerank", post(rerank))
        .route("/audio/speech", post(audio_speech))
        .route("/images/generations", post(image_generations))
        .route("/images/edits", post(image_edits))
        .route("/videos/generations", post(video_generations))
        .route("/videos/edits", post(video_edits))
        .route("/videos/extensions", post(video_extensions))
        .route("/videos/{request_id}", get(video_status))
        .route("/videos/{request_id}/content", get(video_content))
        .route("/models", get(models))
        .route("/models/{*model_id}", get(model_retrieve))
        // 客户端把 /v1 写进 Base URL 后再拼一次的形态。
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/responses", post(responses))
        .route("/v1/responses/compact", post(responses_compact))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/rerank", post(rerank))
        .route("/v1/audio/speech", post(audio_speech))
        .route("/v1/images/generations", post(image_generations))
        .route("/v1/images/edits", post(image_edits))
        .route("/v1/videos/generations", post(video_generations))
        .route("/v1/videos/edits", post(video_edits))
        .route("/v1/videos/extensions", post(video_extensions))
        .route("/v1/videos/{request_id}", get(video_status))
        .route("/v1/videos/{request_id}/content", get(video_content))
        .route("/v1/models", get(models))
        .route("/v1/models/{*model_id}", get(model_retrieve))
        .merge(audio_stt_routes)
        .layer(Extension(scope))
        .with_state(gw)
}

fn v1beta_routes(gw: Shared, scope: Scope) -> Router {
    Router::new()
        .route("/models", get(gemini_models))
        .route("/models/{*model_action}", post(gemini_model_action))
        .layer(Extension(scope))
        .with_state(gw)
}

pub fn router(gw: Shared) -> Router {
    router_for_bind(gw, true)
}

#[allow(clippy::result_large_err)]
fn verify_cursor_route_auth(
    gw: &Gateway,
    req: &mut Request,
    loopback_only: bool,
) -> Result<(), Response> {
    if req.method() == Method::OPTIONS {
        return Ok(());
    }
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers();
    let force_auth = !loopback_only || is_reverse_proxied(headers);
    let carries_nexus = KeyRing::carries_nexus_credential_with_query(headers, query.as_deref());
    if !force_auth && !carries_nexus {
        return Ok(());
    }
    match authenticate_principal(gw, headers, query.as_deref(), force_auth) {
        Ok(principal) => {
            if let Some(sk) = principal.sub_key() {
                let is_billable = crate::cursor::control_plane::is_billable_inference_path(&path);
                let is_bidi_append = path.to_ascii_lowercase().contains("bidiservice/bidiappend");
                if is_billable || is_bidi_append {
                    if let Err(err) = sk.check_quota() {
                        let status = StatusCode::from_u16(err.status())
                            .unwrap_or(StatusCode::PAYMENT_REQUIRED);
                        return Err((status, err.message()).into_response());
                    }
                }
                // RunSSE 仅注册下行空管道，真实推理轮次在 BidiAppend(RunRequest) 或双向 Run 中触发，避免同轮双计 RPM。
                if is_billable && !path.to_ascii_lowercase().ends_with("/runsse") {
                    if let Err(err) = sk.check_and_record_rpm(crate::ledger::now_ms()) {
                        let status = StatusCode::from_u16(err.status())
                            .unwrap_or(StatusCode::TOO_MANY_REQUESTS);
                        return Err((status, err.message()).into_response());
                    }
                }
                if path.starts_with("/cursor/native/")
                    && !sk.allows_channel(crate::channel::CURSOR)
                    && !sk.allows_channel(crate::channel::MESH)
                {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "sub-key is not allowed to access cursor channel",
                    )
                        .into_response());
                }
            }
            req.extensions_mut().insert(principal);
            Ok(())
        }
        Err(err) => {
            let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::UNAUTHORIZED);
            Err((status, err.message()).into_response())
        }
    }
}

/// 按监听范围装配路由。
///
/// - 纯本机直连回环（`loopback_only = true` 且无 `X-Forwarded-*` / `X-Real-IP` / `CF-Connecting-IP` 头）时，
///   保留零补丁 `--test-backend-url` 免网关口令模式（若带了 `nx-` / `nxk-` 或 Nexus Cursor JWT 仍走 `KeyRing` 鉴权与配额）；
/// - 一旦监听非回环地址，**或请求带反向代理转发头**，强制执行 `KeyRing` 鉴权（同时接受 `nx-…`、`nxk-…` 与三段式 Nexus Cursor JWT）。
pub fn router_for_bind(gw: Shared, loopback_only: bool) -> Router {
    let v1 = v1_routes(gw.clone(), Scope(None));
    let gw_cursor = gw.clone();
    let cursor = crate::cursor::cursor_routes(gw.clone()).layer(middleware::from_fn(
        move |mut req: Request, next: Next| {
            let gw = gw_cursor.clone();
            async move {
                if let Err(res) = verify_cursor_route_auth(&gw, &mut req, loopback_only) {
                    return res;
                }
                next.run(req).await
            }
        },
    ));
    let gw_fallback = gw.clone();
    let cursor_direct = crate::cursor::cursor_direct_fallback(gw.clone()).layer(
        middleware::from_fn(move |mut req: Request, next: Next| {
            let gw = gw_fallback.clone();
            async move {
                let p = req.uri().path();
                let headers = req.headers();
                let looks_cursor = p.starts_with("/aiserver.v1.")
                    || p.starts_with("/agent.v1.")
                    || p.starts_with("/auth/")
                    || p.starts_with("/oauth/")
                    || headers.contains_key("connect-protocol-version")
                    || headers.keys().any(|k| k.as_str().starts_with("x-cursor-"));
                if looks_cursor {
                    if let Err(res) = verify_cursor_route_auth(&gw, &mut req, loopback_only) {
                        return res;
                    }
                }
                next.run(req).await
            }
        }),
    );
    let v1beta = v1beta_routes(gw.clone(), Scope(None));
    let root_passthrough = Router::new()
        .route("/embeddings", post(embeddings))
        .route("/rerank", post(rerank))
        .layer(Extension(Scope(None)))
        .with_state(gw.clone());
    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(root_passthrough)
        .nest("/cursor", cursor)
        .nest("/v1", v1.clone())
        .nest("/openai/v1", v1.clone())
        .nest("/anthropic/v1", v1)
        .nest("/v1beta", v1beta);
    // 每个客户端一组口。客户端名是固定的几个，逐个挂比在路径里取参数简单：作用域在进 handler
    // 之前就定了，handler 不用再解析路径。
    for client in routes::CLIENTS {
        app = app
            .nest(
                &format!("/client/{client}/v1"),
                v1_routes(gw.clone(), Scope(Some(client))),
            )
            .nest(
                &format!("/client/{client}/v1beta"),
                v1beta_routes(gw.clone(), Scope(Some(client))),
            );
    }
    // 零补丁 `--test-backend-url=http://localhost:<port>` 模式下，Cursor 会直接请求根路径下的
    // `/aiserver.v1.*`、`/agent.v1.*`、`/auth/*`：在 fallback 里识别并交给双轨路由器（非 Connect 请求仍原样回 404）。
    app.fallback_service(cursor_direct)
        // 后挂的 layer 在最外：CORS 在最外层先拦截 OPTIONS 并给所有响应补头，内层做体积上限与错误 JSON 化。
        .layer(middleware::from_fn(rewrite_payload_too_large))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn(gateway_cors))
}

fn dialect_for_path(path: &str) -> Dialect {
    if path.contains("/v1beta") {
        Dialect::GeminiGenerateContent
    } else if path.contains("/messages") {
        Dialect::AnthropicMessages
    } else if path.contains("/responses") {
        Dialect::OpenAiResponses
    } else {
        Dialect::OpenAiChat
    }
}

/// Axum 自己回的那几种错（413 请求体过大、404 没这个接口、405 方法不对）都是空 body 或一句英文，
/// SDK 解析不出错误体，只会报一句「Unknown error」。按请求路径的方言换成标准错误 JSON。
/// handler 自己回的 404（视频任务不存在之类）带着 JSON 的 content-type，不动。
async fn rewrite_payload_too_large(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let dialect = dialect_for_path(&path);
    let res = next.run(req).await;
    // Cursor 那组口讲的是 Connect-RPC，错误形状由它自己的 handler 管。
    let is_cursor_path = path.starts_with("/cursor")
        || path.starts_with("/aiserver.v1.")
        || path.starts_with("/agent.v1.")
        || path.starts_with("/auth/");
    let from_axum = !is_cursor_path
        && (!res.headers().contains_key(axum::http::header::CONTENT_TYPE)
            || res
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                == Some("text/plain; charset=utf-8"));
    match res.status() {
        StatusCode::PAYLOAD_TOO_LARGE => err_json(
            dialect,
            413,
            &format!("请求体过大（上限 {} MB）", MAX_BODY_BYTES / 1024 / 1024),
        ),
        StatusCode::NOT_FOUND if from_axum => err_json(
            dialect,
            404,
            &format!(
                "本机网关没有这个接口：{method} {path}。提供的是 /v1/chat/completions、\
                 /v1/messages、/v1/messages/count_tokens、/v1/responses、/v1/embeddings、\
                 /v1/rerank、/v1/audio/transcriptions、/v1/audio/speech、/v1/models、\
                 /v1beta/models 和生图生视频接口"
            ),
        ),
        StatusCode::METHOD_NOT_ALLOWED if from_axum => {
            let allow = res.headers().get(axum::http::header::ALLOW).cloned();
            let mut out = err_json(dialect, 405, &format!("{path} 不收 {method} 请求"));
            if let Some(allow) = allow {
                out.headers_mut().insert(axum::http::header::ALLOW, allow);
            }
            out
        }
        _ => res,
    }
}

/// 绑到地址。传 `127.0.0.1:0` 让系统挑端口，实际端口从返回值的 `local_addr()` 拿。
pub async fn bind(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr).await
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

fn authenticate_principal(
    gw: &Gateway,
    headers: &HeaderMap,
    query: Option<&str>,
    force_auth: bool,
) -> Result<AuthPrincipal, AuthError> {
    let ring = gw.keyring.read().expect("keyring");
    ring.authenticate_with_query(headers, query, gw.api_key.as_deref(), force_auth)
}

fn authenticate_billable(
    gw: &Gateway,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<AuthPrincipal, AuthError> {
    let principal = authenticate_principal(gw, headers, query, is_reverse_proxied(headers))?;
    if let Some(sk) = principal.sub_key() {
        sk.enforce_budget(crate::ledger::now_ms())?;
    }
    Ok(principal)
}

/// 统一多厂商候选链解析：
/// - 显式前缀 → 单一指定通道；
/// - 裸模型名 → 按 `RoutingPolicy` 返回优先级排序的候选通道列表（并过滤掉当前子密钥无权访问的通道）。
///
/// 返回 `(candidates, did_fallback)`。
fn resolve_candidates_for_capability<'a>(
    reg: &'a ChannelRegistry,
    principal: &AuthPrincipal,
    target: &str,
    requested: &str,
    cap: Capability,
) -> (Vec<(&'a Channel, String)>, bool) {
    let resolved_list = reg.resolve_candidates(target, cap);
    let explicit_cursor = requested
        .trim()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("cursor/"))
        || target
            .trim()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("cursor/"));
    if resolved_list.len() == 1
        && resolved_list[0].channel.id == crate::channel::CURSOR
        && resolved_list[0].channel.gate.unavailable_reason().is_some()
        && !explicit_cursor
        && !resolved_list[0].base_model.trim().is_empty()
    {
        let (ch, base, did_fb) = resolve_for_capability(reg, target, requested, cap);
        return (vec![(ch, base)], did_fb);
    }
    let forced = resolved_list.first().is_some_and(|r| r.forced);
    let filtered: Vec<(&'a Channel, String)> = resolved_list
        .into_iter()
        .filter(|r| {
            forced
                || principal.sub_key().is_none_or(|sk| {
                    sk.allows_channel(r.channel.id)
                        && sk.allows_model(&qualify(r.channel.id, &r.base_model))
                })
        })
        .map(|r| (r.channel, r.base_model))
        .collect();
    if !filtered.is_empty() {
        let did_fb = !forced && filtered[0].0.id != reg.default_id();
        return (filtered, did_fb);
    }
    let (ch, base, did_fb) = resolve_for_capability(reg, target, requested, cap);
    (vec![(ch, base)], did_fb)
}

/// 智能裸模型回退：若默认通道仍是已停用对话的 `"cursor"`，且调用方传的是**裸模型名**（未显式写 `cursor/`），
/// 先看 `reg.extras()` 里有没有就绪通道认领（`claims_bare` / `owns`）这个裸名，有就走它而不是撞 503 墓碑。
fn resolve_for_capability<'a>(
    reg: &'a ChannelRegistry,
    target: &str,
    requested: &str,
    cap: Capability,
) -> (&'a Channel, String, bool) {
    let resolved = reg.resolve(target, cap);
    let explicit_cursor = requested
        .trim()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("cursor/"))
        || target
            .trim()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("cursor/"));
    if resolved.channel.id == crate::channel::CURSOR
        && resolved.channel.gate.unavailable_reason().is_some()
        && !explicit_cursor
        && !resolved.base_model.trim().is_empty()
    {
        for ch in reg.extras() {
            if ch.id != crate::channel::MESH
                && ch.gate.unavailable_reason().is_none()
                && ch.gate.ready()
                && (ch.gate.claims_bare(&resolved.base_model)
                    || ch.gate.owns(cap, &resolved.base_model))
            {
                return (ch, resolved.base_model, true);
            }
        }
    }
    (resolved.channel, resolved.base_model, false)
}

fn normalize_responses_input_items(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::String(s)) => vec![json!({
            "type": "message",
            "role": "user",
            "content": s,
        })],
        Some(Value::Array(arr)) => arr.clone(),
        Some(obj @ Value::Object(_)) => vec![obj.clone()],
        _ => Vec::new(),
    }
}

fn extract_completed_response(v: &Value) -> Option<(String, Vec<Value>)> {
    let resp = if v.get("type").and_then(Value::as_str) == Some("response.completed") {
        v.get("response")?
    } else if v.get("object").and_then(Value::as_str) == Some("response")
        || v.get("output").is_some()
    {
        v
    } else {
        return None;
    };
    let id = resp.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let output = resp.get("output")?.as_array()?.clone();
    Some((id.to_string(), output))
}

fn log_dialect_rejection(
    gw: &Gateway,
    client: Option<&'static str>,
    dialect: &'static str,
    requested: &str,
    status: u16,
    kind: &'static str,
    message: &str,
) {
    if let Some(log) = &gw.log {
        log.push(LogEntry {
            client: client.map(str::to_string),
            dialect: dialect.to_string(),
            requested: requested.to_string(),
            ok: false,
            status,
            kind: Some(kind.to_string()),
            error: Some(message.to_string()),
            attempt: 1,
            ..LogEntry::default()
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn check_sub_key_model(
    gw: &Gateway,
    principal: &AuthPrincipal,
    client: Option<&'static str>,
    dialect: Dialect,
    requested: &str,
    resolved_qualified: &str,
    model_label: &str,
) -> Option<Response> {
    let sk = principal.sub_key()?;
    if sk.allows_model(resolved_qualified)
        || (!model_label.trim().is_empty()
            && !model_label.eq_ignore_ascii_case(resolved_qualified)
            && sk.allows_model(model_label))
    {
        return None;
    }
    let display = if model_label.trim().is_empty() {
        if resolved_qualified.trim().is_empty() {
            requested
        } else {
            resolved_qualified
        }
    } else {
        model_label
    };
    let msg = format!("sub-key is not allowed to access model '{display}'");
    gw.reject(client, dialect, requested, 403, &msg);
    Some(err_json(dialect, 403, &msg))
}

fn err_json(dialect: Dialect, status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (code, Json(protocol_error(dialect, status, message))).into_response()
}

/// 上游一阵子没给东西（长思考、排队、换号重来）时，隔这么久往流里补一行 SSE 注释，
/// 让客户端和中间的代理（Nginx 默认 60 秒、Cloudflare 100 秒掐空闲连接）知道连接还活着。
const SSE_KEEPALIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// 发往客户端的流：`every` 这么久没东西就补一行保活注释。每一份都是完整的事件，
/// 注释只会落在两个事件之间；拉一次等一轮，客户端读得慢时 hyper 不来拉，也就不会攒出一串注释。
fn with_keepalive(
    rx: mpsc::UnboundedReceiver<Result<Bytes, std::convert::Infallible>>,
    every: std::time::Duration,
) -> impl futures_util::Stream<Item = Result<Bytes, std::convert::Infallible>> + Send + 'static {
    futures_util::stream::unfold(rx, move |mut rx| async move {
        match tokio::time::timeout(every, rx.recv()).await {
            Ok(Some(item)) => Some((item, rx)),
            Ok(None) => None,
            Err(_) => Some((Ok(Bytes::from(SseFrame::comment("keepalive"))), rx)),
        }
    })
}

fn sse_response(rx: mpsc::UnboundedReceiver<Result<Bytes, std::convert::Infallible>>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(with_keepalive(rx, SSE_KEEPALIVE_EVERY)))
        .expect("静态响应头")
}

fn json_array_response(
    rx: mpsc::UnboundedReceiver<Result<Bytes, std::convert::Infallible>>,
) -> Response {
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .expect("静态响应头")
}

async fn chat_completions(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gw, scope, Dialect::OpenAiChat, uri.query(), headers, body).await
}

async fn messages(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(
        gw,
        scope,
        Dialect::AnthropicMessages,
        uri.query(),
        headers,
        body,
    )
    .await
}

/// Codex 主用的方言。
async fn responses(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(
        gw,
        scope,
        Dialect::OpenAiResponses,
        uri.query(),
        headers,
        body,
    )
    .await
}

/// Codex 远程上下文压缩（`POST /v1/responses/compact`）：非流式 JSON 转发给支持压缩的上游。
async fn responses_compact(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let client = scope.0;
    let dialect = Dialect::OpenAiResponses;
    let principal = match authenticate_billable(&gw, &headers, uri.query()) {
        Ok(p) => p,
        Err(err) => {
            gw.reject(client, dialect, "", err.status(), err.message());
            return err_json(dialect, err.status(), err.message());
        }
    };
    let raw_body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let message = format!("invalid JSON body: {e}");
            gw.reject(client, dialect, "", 400, &message);
            return err_json(dialect, 400, &message);
        }
    };
    let requested = raw_body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reg = gw.registry();
    let policy = reg.routing_policy();
    let aliased_requested = policy.apply_alias(&requested).to_string();
    let target = gw.scoped_model_for(&principal, client, &aliased_requested);
    let (route, resolved_base_model, did_fallback) =
        resolve_for_capability(&reg, &target, &aliased_requested, Capability::Chat);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(route.id) {
            let msg = format!("sub-key is not allowed to access channel '{}'", route.id);
            gw.reject(client, dialect, &requested, 403, &msg);
            return err_json(dialect, 403, &msg);
        }
    }
    let resolved_qualified = qualify(route.id, &resolved_base_model);
    let model_label = if target.trim().is_empty() || did_fallback {
        resolved_qualified.clone()
    } else {
        target
    };
    if let Some(res) = check_sub_key_model(
        &gw,
        &principal,
        client,
        dialect,
        &requested,
        &resolved_qualified,
        &model_label,
    ) {
        return res;
    }
    if let Some(reason) = route.gate.unavailable_reason() {
        let error = UpstreamError::new(UpstreamKind::Upstream, 503, reason);
        return error_response(dialect, 503, &error);
    }
    // 当客户端走专属口（如 `/client/codex/v1/responses/compact`）把裸模型名映射到 `mesh/<peer>/<model>` 时，
    // 需要把解析后的 `resolved_base_model` 写进 `compact_body["model"]`，否则 `MeshUpstream` 拿不到对端节点前缀。
    let mut compact_body = raw_body;
    if !resolved_base_model.trim().is_empty() {
        if let Some(obj) = compact_body.as_object_mut() {
            obj.insert(
                "model".to_string(),
                Value::String(resolved_base_model.clone()),
            );
        }
    }
    let client_headers = pick_client_headers(&headers);
    let mut last_err: Option<UpstreamError> = None;
    let mut tried: Vec<String> = Vec::new();
    for _ in 1..=MAX_ACCOUNT_ATTEMPTS {
        let cred = match route
            .lane
            .acquire_preferred(&model_label, None, &tried)
            .await
        {
            Ok(c) => c,
            Err(e) => return error_response(dialect, e.status, &last_err.unwrap_or(e)),
        };
        let mut inflight_guard = InflightGuard::new(route.lane.as_ref(), &cred);
        if let (Some(e), true) = (&last_err, tried.contains(&cred.label)) {
            return error_response(dialect, e.status, e);
        }
        tried.push(cred.label.clone());
        match route
            .upstream
            .compact_responses(&cred, &compact_body, &client_headers)
            .await
        {
            Ok((json_out, relayed_headers)) => {
                inflight_guard.disarm();
                route
                    .lane
                    .report(&cred, &model_label, Outcome::Ok(&Usage::default()));
                let mut res = (StatusCode::OK, Json(json_out)).into_response();
                attach_headers(&mut res, &relayed_headers);
                return res;
            }
            Err(e) => {
                inflight_guard.disarm();
                route.lane.report(&cred, &model_label, Outcome::Err(&e));
                if e.kind.blames_account() {
                    last_err = Some(e);
                    continue;
                }
                return error_response(dialect, e.status, &e);
            }
        }
    }
    let err = last_err.unwrap_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "compact 请求未能在任何账号上完成",
        )
    });
    error_response(dialect, err.status, &err)
}

/// 原样转发的流半路出错时回给客户端的那一帧，照客户端方言的错误形状写。
fn raw_error_frames(dialect: Dialect, e: &UpstreamError) -> Vec<SseFrame> {
    match dialect {
        Dialect::AnthropicMessages => vec![SseFrame::json(
            Some("error"),
            &protocol_error(dialect, e.status, &e.message),
        )],
        Dialect::OpenAiChat => vec![
            SseFrame::json(None, &protocol_error(dialect, e.status, &e.message)),
            SseFrame::data("[DONE]"),
        ],
        // Codex 只认 `response.failed` 这个终结事件，裸 `error` 它会跳过、再当成断流去盲目重试。
        Dialect::OpenAiResponses => vec![SseFrame::json(
            Some("response.failed"),
            &responses_failed_event(e.status, &e.message),
        )],
        // Gemini SSE 没有 event 行，也不发 `[DONE]`。
        Dialect::GeminiGenerateContent => vec![SseFrame::json(
            None,
            &protocol_error(dialect, e.status, &e.message),
        )],
    }
}

async fn handle(
    gw: Shared,
    scope: Scope,
    dialect: Dialect,
    query: Option<&str>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let client = scope.0;
    let principal = match authenticate_billable(&gw, &headers, query) {
        Ok(p) => p,
        Err(err) => {
            gw.reject(
                client,
                dialect,
                "",
                err.status(),
                if err.status() == 401 {
                    "口令不对：客户端配置里的 key 和网关现在的口令不一致（换过口令的话要重新接入）"
                } else {
                    err.message()
                },
            );
            return err_json(dialect, err.status(), err.message());
        }
    };
    let mut body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let message = format!("invalid JSON body: {e}");
            gw.reject(client, dialect, "", 400, &message);
            return err_json(dialect, 400, &message);
        }
    };

    let principal_id = principal.partition_id();
    let mut responses_turn_input: Vec<Value> = Vec::new();
    if dialect == Dialect::OpenAiResponses {
        if let Some(prev_id) = body
            .get("previous_response_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            if let Some(cached_items) = gw.response_cache.get(&principal_id, &prev_id) {
                let delta_items = normalize_responses_input_items(body.get("input"));
                let already_full = !cached_items.is_empty()
                    && delta_items.len() > cached_items.len()
                    && delta_items[..cached_items.len()] == cached_items[..];
                let spliced = if already_full {
                    delta_items
                } else {
                    let mut combined = Vec::with_capacity(cached_items.len() + delta_items.len());
                    combined.extend(cached_items);
                    combined.extend(delta_items);
                    combined
                };
                if let Some(map) = body.as_object_mut() {
                    map.insert("input".to_string(), Value::Array(spliced));
                    map.remove("previous_response_id");
                }
            }
        }
        responses_turn_input = normalize_responses_input_items(body.get("input"));
    }

    let conversation = headers
        .get("x-conversation-id")
        .and_then(|v| v.to_str().ok());
    let parsed = match parse_request(dialect, &body, conversation) {
        Ok(p) => p,
        Err(e) => {
            let asked = body.get("model").and_then(Value::as_str).unwrap_or("");
            gw.reject(client, dialect, asked, e.status(), &e.to_string());
            return err_json(dialect, e.status(), &e.to_string());
        }
    };
    execute_chat(
        gw,
        scope,
        dialect,
        principal,
        body,
        parsed,
        responses_turn_input,
        headers,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_chat(
    gw: Shared,
    scope: Scope,
    dialect: Dialect,
    principal: AuthPrincipal,
    body: Value,
    mut parsed: crate::inbound::ParsedRequest,
    responses_turn_input: Vec<Value>,
    headers: HeaderMap,
    wants_sse: bool,
) -> Response {
    let client = scope.0;
    let principal_id = principal.partition_id();
    let requested = parsed.request.model.clone();
    let reg = gw.registry();
    let policy = reg.routing_policy();
    let aliased_requested = policy.apply_alias(&requested).to_string();
    let target = gw.scoped_model_for(&principal, client, &aliased_requested);
    let (candidates, did_fallback) = resolve_candidates_for_capability(
        &reg,
        &principal,
        &target,
        &aliased_requested,
        Capability::Chat,
    );
    let (resolved_channel, resolved_base_model) = candidates[0].clone();
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(resolved_channel.id) {
            let msg = format!(
                "sub-key is not allowed to access channel '{}'",
                resolved_channel.id
            );
            gw.reject(client, dialect, &requested, 403, &msg);
            return err_json(dialect, 403, &msg);
        }
    }
    let resolved_qualified = qualify(resolved_channel.id, &resolved_base_model);
    let model_label = if target.trim().is_empty() || did_fallback {
        resolved_qualified.clone()
    } else {
        target
    };
    if let Some(res) = check_sub_key_model(
        &gw,
        &principal,
        client,
        dialect,
        &requested,
        &resolved_qualified,
        &model_label,
    ) {
        return res;
    }
    parsed.request.model = resolved_base_model.clone();
    parsed.request.client_headers = pick_client_headers(&headers);
    let session_key = derive_session_key(&principal_id, &headers, &body, &parsed.request);
    // 只要候选通道链里任一通道支持 Responses 透传（ChatGPT / Grok），就预先保留原始体，
    // 防止 candidates[0] 非透传、跨通道容灾到 candidates[1] 透传通道时丢失原始请求体。
    let any_passthrough = candidates.iter().any(|(ch, _)| ch.passthrough);
    let body = Arc::new(body);
    if dialect == Dialect::OpenAiResponses && any_passthrough {
        parsed.request.raw_responses = Some(body.clone());
    }
    parsed.request.raw_inbound = Some(RawInbound {
        dialect,
        body,
        stream: parsed.stream,
        headers: pick_passthrough_headers(&headers),
    });
    // 响应里回显客户端报的名字：按路由换成了哪个模型是网关自己的事，客户端拿自己的名字对账。
    let echo = if requested.trim().is_empty() {
        model_label.clone()
    } else {
        requested.clone()
    };
    let ctx = Ctx {
        client,
        dialect,
        stream: parsed.stream,
        requested,
        model_label,
        session_key,
    };
    let mut ser = Serializer::new(dialect, &echo, &parsed.request.tools);
    let request = parsed.request;

    if !parsed.stream {
        let mut relayed: Vec<(String, String)> = Vec::new();
        let mut sink = |d: Delta| {
            if let Delta::Headers(h) = d {
                relayed = h;
            }
        };
        let result = relay(&gw, &ctx, &principal, &request, None, &mut sink).await;
        return match result {
            Ok(c) => {
                let body = match &c.raw_response {
                    // 透传：上游最终的响应原样回，不照着中间表示再拼一遍。只有方言和客户端
                    // 一致的后端才会给它。
                    Some(raw) => raw.clone(),
                    None => ser.final_json(&c),
                };
                if dialect == Dialect::OpenAiResponses {
                    if let Some((resp_id, out_items)) = extract_completed_response(&body) {
                        let mut acc = responses_turn_input;
                        acc.extend(out_items);
                        gw.response_cache.put(principal_id, resp_id, acc);
                    }
                }
                let mut res = (StatusCode::OK, Json(body)).into_response();
                attach_headers(&mut res, &relayed);
                res
            }
            Err(e) => error_response(dialect, e.status, &e),
        };
    }

    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::convert::Infallible>>();
    // 流出第一个字之前的结局。响应头只能在首字节之前定，所以 handler 先等这一声：
    // 开始出字了就照常回 200 + SSE / JSON 数组（透传通道顺带挂上上游的响应头）；一个字没出就失败了，
    // 该用真实 HTTP 状态说的（见 `early_http_status`）就不开流。
    let (early_tx, early_rx) = tokio::sync::oneshot::channel::<Early>();
    tokio::spawn(async move {
        // SSE 模式下首字节之前先发一条注释保活：上游 TTFT 动辄两三秒、带思考的模型更久，
        // 有客户端等不了那么久的空白。JSON 数组模式下不能写 SSE 注释，否则会破坏 JSON 语法。
        if wants_sse {
            let _ = tx.send(Ok(Bytes::from(SseFrame::comment("keepalive"))));
        }
        // 客户端断开（Claude Code / Codex 里按 Esc、或连接被掐）时，axum 丢弃 `rx`，这个克隆的
        // `closed()` 随之完成。拿它和 relay 赛跑：一断开就丢掉 relay future，在途的上游连接随之
        // 关闭，并由 `StreamProgress` 补结已发出的增量 token 与费用。
        let disconnect = tx.clone();
        let mut array_started = false;
        let push_frames =
            |tx: &mpsc::UnboundedSender<_>, array_started: &mut bool, frames: Vec<SseFrame>| {
                for f in frames {
                    if wants_sse {
                        let _ = tx.send(Ok(Bytes::from(f.to_wire())));
                    } else {
                        let payload = f.data.trim();
                        if payload.is_empty() || payload == "[DONE]" {
                            continue;
                        }
                        let chunk = if *array_started {
                            format!(",{payload}")
                        } else {
                            *array_started = true;
                            format!("[{payload}")
                        };
                        let _ = tx.send(Ok(Bytes::from(chunk)));
                    }
                }
            };
        let progress = Arc::new(StreamProgress::default());
        let mut early_tx = Some(early_tx);
        // 上游最近一次给的响应头（会话状态印、额度）。换号重来时以真正出字的那个号为准。
        let mut upstream_headers: Vec<(String, String)> = Vec::new();
        // 透传帧到过一次，收尾就不再用序列化器：上游已经把 response.completed 原样发出去了。
        let mut raw_mode = false;
        // 上游自己的终结事件（completed / failed / message_stop / [DONE]）已经原样发出去了：
        // 之后再出错也不能再补一个终结事件，客户端只认第一个。
        let mut raw_terminal = false;
        let mut raw_completed: Option<(String, Vec<Value>)> = None;
        let mut on_delta = |d: Delta| {
            let frames = match d {
                Delta::Headers(h) => {
                    upstream_headers = h;
                    return;
                }
                Delta::Text(t) => ser.text(&t),
                Delta::Thinking(t) => ser.thinking(&t),
                Delta::ThinkingSignature(sig) => ser.note_thinking_signature(&sig),
                Delta::RedactedThinking(data) => ser.redacted_thinking(&data),
                Delta::Raw { event, data } => {
                    raw_mode = true;
                    if is_terminal_raw_event(&event, &data) {
                        raw_terminal = true;
                    }
                    if dialect == Dialect::OpenAiResponses && event == "response.completed" {
                        if let Ok(v) = serde_json::from_str::<Value>(&data) {
                            raw_completed = extract_completed_response(&v);
                        }
                    }
                    // OpenAI Chat / Gemini 的帧没有 event 行，原样就是只有 data。
                    vec![if event.is_empty() {
                        SseFrame::data(data)
                    } else {
                        SseFrame::event(event, data)
                    }]
                }
            };
            let has_emittable = if wants_sse {
                !frames.is_empty()
            } else {
                frames.iter().any(|f| {
                    let payload = f.data.trim();
                    !payload.is_empty() && payload != "[DONE]"
                })
            };
            if has_emittable {
                if let Some(signal) = early_tx.take() {
                    let _ = signal.send(Early::Started(
                        std::mem::take(&mut upstream_headers),
                        progress.is_passthrough(),
                    ));
                }
            }
            push_frames(&tx, &mut array_started, frames);
        };
        let result = tokio::select! {
            r = relay(&gw, &ctx, &principal, &request, Some(&progress), &mut on_delta) => r,
            // 客户端已经走了：丢弃 relay（连同上游连接），按已吐出增量补结账本与子密钥额度后退出。
            _ = disconnect.closed() => {
                settle_aborted_stream(&gw, &ctx, &principal, &request, &progress);
                return;
            }
        };
        if let Some(signal) = early_tx.take() {
            // 一个字都还没出。
            match &result {
                Err(e) if early_http_status(dialect, e) => {
                    // 交给 handler 回真实状态。它要是已经等不及先开了流，就落回下面在流里报。
                    if signal.send(Early::Failed(e.clone())).is_ok() {
                        return;
                    }
                }
                _ => {
                    let _ = signal.send(Early::Started(
                        std::mem::take(&mut upstream_headers),
                        progress.is_passthrough(),
                    ));
                }
            }
        }
        let frames = match &result {
            Ok(_) if raw_mode => Vec::new(),
            Ok(c) => ser.finish(c),
            Err(_) if raw_terminal => Vec::new(),
            Err(e) if raw_mode => raw_error_frames(dialect, e),
            Err(e) => ser.error(&e.message, e.status),
        };
        if dialect == Dialect::OpenAiResponses && result.is_ok() {
            let completed = raw_completed.or_else(|| {
                frames.iter().rev().find_map(|f| {
                    let wire = f.to_wire();
                    wire.lines()
                        .filter_map(|l| l.strip_prefix("data: "))
                        .find_map(|d| serde_json::from_str::<Value>(d).ok())
                        .and_then(|v| extract_completed_response(&v))
                })
            });
            if let Some((resp_id, out_items)) = completed {
                let mut acc = responses_turn_input;
                acc.extend(out_items);
                gw.response_cache.put(principal_id, resp_id, acc);
            }
        }
        push_frames(&tx, &mut array_started, frames);
        if !wants_sse {
            let tail = if array_started { "]" } else { "[]" };
            let _ = tx.send(Ok(Bytes::from(tail)));
        }
        // tx 在这里 drop，流随之结束。
    });
    let make_stream_res = |rx| {
        if wants_sse {
            sse_response(rx)
        } else {
            json_array_response(rx)
        }
    };
    match tokio::time::timeout(FIRST_BYTE_PATIENCE, early_rx).await {
        Ok(Ok(Early::Failed(e))) => error_response(dialect, early_status(&e), &e),
        Ok(Ok(Early::Started(headers, is_passthrough))) => {
            let mut res = make_stream_res(rx);
            // ChatGPT / Grok 透传：按最终出字的通道决定是否挂载上游响应头，Codex 靠它续会话、读额度。
            if is_passthrough {
                attach_headers(&mut res, &headers);
            }
            res
        }
        // 首字太慢等不及，或任务没留话就走了：照常开流，结局在流里说。
        _ => make_stream_res(rx),
    }
}

/// 流式请求出第一个字之前的结局。
enum Early {
    /// 开始出字了，带着上游的响应头与最终胜出通道是否透传。
    Started(Vec<(String, String)>, bool),
    /// 一个字没出就失败了，而且这种失败该用真实 HTTP 状态回。
    Failed(UpstreamError),
}

/// 限流的恢复时刻在这之内，就回 429 + `Retry-After` 让客户端自己退避重试；再远就在流里直接说，
/// 别让客户端对着一个几小时后才恢复的号池傻等。
const SHORT_RETRY_SECS: u64 = 120;

/// 一个字都还没出就失败了：要不要用真实 HTTP 状态回，而不是先开 200 再在流里报错。
///
/// 照官方 API 的习惯：限流和「这轮请求本身有问题」，官方都在流开始之前回 HTTP 状态。客户端的
/// 退避重试（Claude Code、Codex 读 429 + `Retry-After`）和上下文压缩（Claude Code 认 400
/// `prompt is too long`）都挂在这上面。其余的留在流里让客户端立刻看到原因：号池空、通道停用、
/// 鉴权失效是配置问题，回 5xx 只会让客户端当成服务端抖动，自动重试十来次白等几分钟。
/// Responses 的上下文超长也留在流里：ChatGPT 官方就是在流里用 `response.failed` 报它，
/// Codex 只在那里认 `context_length_exceeded`。
fn early_http_status(dialect: Dialect, e: &UpstreamError) -> bool {
    let soon = || e.retry_after_secs().is_none_or(|s| s <= SHORT_RETRY_SECS);
    match e.kind {
        UpstreamKind::RateLimit => soon(),
        // 529 是 Anthropic 的「整体过载」：官方也在流开始前回它，Claude Code 认它退避重试。
        UpstreamKind::Provider | UpstreamKind::Upstream => matches!(e.status, 429 | 529) && soon(),
        UpstreamKind::BadRequest => {
            !(dialect == Dialect::OpenAiResponses && crate::error::is_context_overflow(&e.message))
        }
        _ => false,
    }
}

/// 提前失败时回给客户端的状态码。限流统一成 429（有的上游拿 400 报降载），请求问题保持 4xx。
fn early_status(e: &UpstreamError) -> u16 {
    match e.kind {
        UpstreamKind::RateLimit => 429,
        UpstreamKind::BadRequest if !(400..500).contains(&e.status) => 400,
        _ => e.status,
    }
}

/// 方言形状的错误响应。上游说了几点恢复就带上 `Retry-After`，客户端按它退避。
fn error_response(dialect: Dialect, status: u16, e: &UpstreamError) -> Response {
    let (status, message) = told_to_client(status, e);
    let mut res = err_json(dialect, status, &message);
    if let Some(secs) = e.retry_after_secs() {
        if let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string()) {
            res.headers_mut().insert(axum::http::header::RETRY_AFTER, v);
        }
    }
    res
}

/// 上游不认网关这边的号（401，或说 OAuth token 被吊销的 403）时，不能照原样回 401 / 403。
///
/// 401 在客户端那里只有一个意思：「你拿来的钥匙不对」。Claude Code 会让人 /login（用 claude.ai
/// 登录的还会在每次重试前续一遍自己的登录），游乐场以为本地网关换了口令，「测一下」看着像口令
/// 错了。可客户端的钥匙网关已经认过了，坏的是网关背后的号，所以照实回 502，并说清是哪边的登录。
/// 网关自己的口令检查不走这里，口令不对仍然是 401。流里报的也不走这里（`early_http_status`
/// 不提前回鉴权错误），不会招来客户端的 5xx 重试。
fn told_to_client(status: u16, e: &UpstreamError) -> (u16, String) {
    let revoked = status == 403 && e.message.contains("OAuth token has been revoked");
    if !(status == 401 || e.kind == UpstreamKind::Auth || revoked) {
        return (status, e.message.clone());
    }
    // 各通道自己的话大多已经说了「登录失效」「凭证失效」，那就不再叠一层。
    let message = if e.message.contains("失效") {
        e.message.clone()
    } else {
        format!("网关这边的号登录失效（上游 {status}）：{}", e.message)
    };
    (502, message)
}

/// 透传帧是不是上游自己的终结事件。
fn is_terminal_raw_event(event: &str, data: &str) -> bool {
    matches!(
        event,
        "response.completed" | "response.failed" | "response.incomplete" | "message_stop" | "error"
    ) || data.trim() == "[DONE]"
}

fn attach_headers(res: &mut Response, extra: &[(String, String)]) {
    for (k, v) in extra {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(k.as_bytes()),
            axum::http::HeaderValue::from_str(v),
        ) {
            res.headers_mut().insert(name, value);
        }
    }
}

/// 一次请求最多在几个号上试。号池的意义是把几个号串成一个大额度，所以一个号出不了不该
/// 让客户端看见——只要还没往外吐过一个字，就换号重来。上限防的是一池死号把一次请求拖成
/// 几十秒：lane 会把试过的号记成耗尽 / 冷却，下一次请求自然跳过它们，收敛得很快。
const MAX_ACCOUNT_ATTEMPTS: usize = 4;

/// 取号 → 打上游 → 收尾（回报 lane、记账），怪号的错误在**首字节之前**换号重来。
///
/// 只有 `blames_account` 的错误换号：额度 / 鉴权 / 权限 / 限流 / 这个号出不了这个模型。
/// 上游抖动一般换号无用（队里每个号打的是同一个上游）、请求本身的问题换号必然重现、
/// 取消不重试——这些直接回。例外是 lane 自己说换了有用（供应商通道：换一家就是换一个上游）。
/// 已经吐过增量就不能换：客户端已经收到半段回答，换号重来会拼出两段。
/// 换号途中 lane 也没号可给了、或又把刚失败的号递回来（只有一个号 / lane 不认回报），
/// 回上游最后那条错误——它比「没号了」更说明发生了什么，状态码也是客户端认得的 402 / 429 / 401。
async fn relay(
    gw: &Gateway,
    ctx: &Ctx,
    principal: &AuthPrincipal,
    request: &crate::normalized::ChatRequest,
    progress: Option<&Arc<StreamProgress>>,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    let reg = gw.registry();
    let policy = reg.routing_policy();
    // 若客户端传的是裸名且开启跨通道容灾，按优先级拿到完整候选通道链；显式前缀则只有单一通道。
    let aliased_req = policy.apply_alias(&ctx.requested);
    let target = gw.scoped_model_for(principal, ctx.client, aliased_req);
    let (mut candidates, did_fallback) =
        resolve_candidates_for_capability(&reg, principal, &target, aliased_req, Capability::Chat);
    if !policy.cross_channel_failover && candidates.len() > 1 {
        candidates.truncate(1);
    }

    // 防风控会话粘性：开启时优先命中上次成功的 (channel, account)，仅在绑定号冷却/耗尽时破粘回退。
    let sticky = if policy.session_affinity {
        ctx.session_key
            .as_deref()
            .and_then(|k| gw.session_affinity.get(k))
    } else {
        None
    };
    let mut reordered_by_affinity = false;
    if let Some((ref sticky_ch, _)) = sticky {
        if candidates.len() > 1 {
            if let Some(pos) = candidates
                .iter()
                .position(|(ch, _)| ch.id.eq_ignore_ascii_case(sticky_ch))
            {
                if pos > 0 {
                    let item = candidates.remove(pos);
                    candidates.insert(0, item);
                    reordered_by_affinity = true;
                }
            }
        }
    }

    let mut global_last: Option<UpstreamError> = None;
    let mut emitted_any = false;

    for (ch_idx, (route, base_model)) in candidates.iter().enumerate() {
        let model_label = if ch_idx == 0 && !did_fallback && !reordered_by_affinity {
            ctx.model_label.clone()
        } else {
            qualify(route.id, base_model)
        };
        if let Some(reason) = route.gate.unavailable_reason() {
            let error = UpstreamError::new(UpstreamKind::Upstream, 503, reason);
            if ch_idx + 1 < candidates.len() {
                tracing::info!(
                    from_channel = route.id,
                    to_channel = candidates[ch_idx + 1].0.id,
                    model = %base_model,
                    "当前通道不可用，按优先级自动故障转移至下一通道"
                );
                global_last = Some(error);
                continue;
            }
            log_unserved(gw, ctx, route.id, &error);
            return Err(global_last.unwrap_or(error));
        }

        let mut last: Option<UpstreamError> = None;
        let mut tried: Vec<String> = Vec::new();
        let switch_on_upstream = route.lane.switch_helps_on_upstream_error();
        let mut channel_ctx = ctx.clone();
        channel_ctx.model_label = model_label.clone();

        for attempt in 1..=MAX_ACCOUNT_ATTEMPTS {
            let preferred_acct = sticky.as_ref().and_then(|(ch, acct)| {
                if ch.eq_ignore_ascii_case(route.id)
                    && !tried.iter().any(|t| t.eq_ignore_ascii_case(acct))
                {
                    Some(acct.as_str())
                } else {
                    None
                }
            });
            let mut credential = match route
                .lane
                .acquire_preferred(&model_label, preferred_acct, &tried)
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    if last.is_none() && ch_idx + 1 >= candidates.len() {
                        log_unserved(gw, &channel_ctx, route.id, &e);
                    }
                    last = Some(last.unwrap_or(e));
                    break;
                }
            };
            // 若用户为该账号锁定了固定机器码，则恒定使用锁定指纹，防止跨环境漂移触发风控。
            let pinned_mid = policy
                .pinned_machine_id(&format!("{}:{}", route.platform, credential.label))
                .or_else(|| {
                    (route.platform == crate::channel::GROKBOT)
                        .then(|| format!("cursor:{}", credential.label))
                        .and_then(|k| policy.pinned_machine_id(&k))
                })
                .or_else(|| policy.pinned_machine_id(&credential.label));
            if let Some(pinned_mid) = pinned_mid {
                credential.identity =
                    crate::identity::DeviceIdentity::pinned(&credential.access_token, pinned_mid);
            }
            let mut inflight_guard = InflightGuard::new(route.lane.as_ref(), &credential);
            if let (Some(_), true) = (&last, tried.contains(&credential.label)) {
                break;
            }
            tried.push(credential.label.clone());
            // 强隔离守卫：若已开启，未绑定独立代理节点的账号拒绝出站（绝不静默回退到全局代理或本机直连 IP）。
            if policy.strict_proxy_isolation && route.platform != crate::channel::MESH {
                let primary_scope = format!("{}:{}", route.platform, credential.label);
                let bound = crate::outbound::has_bound_proxy_for_scope(&primary_scope)
                    || (route.platform == crate::channel::GROKBOT
                        && crate::outbound::has_bound_proxy_for_scope(&format!(
                            "cursor:{}",
                            credential.label
                        )));
                if !bound {
                    let err = UpstreamError::new(
                        UpstreamKind::Forbidden,
                        403,
                        format!(
                            "强隔离守卫已拦截：账号 [{}] 未绑定独立代理节点，请先在「账号 → 线路与体检」中为其绑定专属线路",
                            credential.label
                        ),
                    );
                    last = Some(err);
                    // 换池内下一个已绑定节点的账号重试
                    continue;
                }
            }
            let started = std::time::Instant::now();
            if let Some(p) = progress {
                p.begin_attempt(
                    route.id,
                    route.passthrough,
                    &credential.label,
                    started,
                    attempt as u8,
                );
            }
            let mut emitted = false;
            let mut sink = |d: Delta| {
                if reaches_the_client(&d) {
                    emitted = true;
                    emitted_any = true;
                }
                if let Some(p) = progress {
                    p.observe_delta(&d);
                }
                on_delta(d);
            };
            let mut failover_req = if attempt > 1 || ch_idx > 0 {
                sanitize_request_for_account_failover(request)
            } else {
                request.clone()
            };
            failover_req.model = base_model.clone();
            if !route.passthrough {
                failover_req.raw_responses = None;
            }
            let result = route
                .upstream
                .stream(&credential, &failover_req, &mut sink)
                .await;
            if let Some(p) = progress {
                p.mark_settled();
            }
            inflight_guard.disarm();
            settle(
                gw,
                route,
                &credential,
                &channel_ctx,
                principal,
                &result,
                started,
                attempt as u8,
            );
            match result {
                Ok(c) => {
                    if policy.session_affinity {
                        if let Some(ref sk) = ctx.session_key {
                            gw.session_affinity
                                .put(sk.clone(), route.id, &credential.label);
                        }
                    }
                    return Ok(c);
                }
                Err(e)
                    if !emitted
                        && attempt < MAX_ACCOUNT_ATTEMPTS
                        && (e.kind.blames_account()
                            || (switch_on_upstream
                                && matches!(
                                    e.kind,
                                    UpstreamKind::Upstream | UpstreamKind::Timeout
                                ))) =>
                {
                    tracing::info!(
                        channel = route.id,
                        account = %credential.label,
                        model = %model_label,
                        kind = e.kind.as_str(),
                        status = e.status,
                        attempt,
                        "这个号出不了，换号重来"
                    );
                    last = Some(e);
                }
                Err(e) => {
                    last = Some(e);
                    break;
                }
            }
        }

        if let Some(err) = last {
            let can_cross_failover = !emitted_any
                && ch_idx + 1 < candidates.len()
                && !matches!(err.kind, UpstreamKind::BadRequest);
            if can_cross_failover {
                tracing::info!(
                    from_channel = route.id,
                    to_channel = candidates[ch_idx + 1].0.id,
                    model = %base_model,
                    kind = err.kind.as_str(),
                    status = err.status,
                    "通道尝试均失败且未出字，按优先级自动故障转移至下一通道"
                );
                global_last = Some(err);
                continue;
            }
            return Err(err);
        }
    }
    Err(global_last
        .unwrap_or_else(|| UpstreamError::new(UpstreamKind::Upstream, 503, "没有可用的上游通道")))
}

/// 跨账号接力（`attempt > 1`）前，主动剥离与上一个账号强绑定的加密推理密文（如 OpenAI Codex
/// 按账号/组织密钥加密的 Fernet `gAAAAA...` `encrypted_content` 与 `compaction` 块），避免备用号
/// 先白撞一次 `400 invalid_encrypted_content` 才降级重试（CPA #8137 / sub2api #9112）。
/// Anthropic 的 `thinking.signature` 跨同模型账号通用，予以保留。
fn sanitize_request_for_account_failover(
    request: &crate::normalized::ChatRequest,
) -> crate::normalized::ChatRequest {
    let mut cloned = request.clone();
    if let Some(serde_json::Value::Object(mut map)) = cloned.raw_responses.as_deref().cloned() {
        crate::codex::protocol::strip_encrypted_reasoning(&mut map);
        cloned.raw_responses = Some(std::sync::Arc::new(serde_json::Value::Object(map)));
    }
    for msg in &mut cloned.messages {
        for r in &mut msg.reasoning {
            if r.signature
                .as_deref()
                .is_some_and(|sig| sig.starts_with("gAAAAA"))
            {
                r.signature = None;
            }
        }
    }
    cloned
}

/// 这一份增量会不会真往客户端写字节。不会的（响应头、思考签名、空串：序列化层对空串一帧都不发）
/// 不算「出过字」，这之后失败仍然能换号。把它们也算上的话，上游先吐一个空 delta 再报额度用完，
/// 这一轮就锁死在这个号上了。
pub(crate) fn reaches_the_client(d: &Delta) -> bool {
    match d {
        Delta::Headers(_) | Delta::ThinkingSignature(_) => false,
        Delta::Text(t) | Delta::Thinking(t) | Delta::RedactedThinking(t) => !t.is_empty(),
        Delta::Raw { .. } => true,
    }
}

/// 出图收尾：告诉 lane、记账。没有 token 用量（上游不报），账本上按「一次请求」记，
/// `usage_measured = false` 说明那一列的零是「没有」而不是「量到零」。
#[allow(clippy::too_many_arguments)]
fn settle_media<T>(
    gw: &Gateway,
    channel: &Channel,
    credential: &Credential,
    principal: &AuthPrincipal,
    client: Option<&'static str>,
    model: &str,
    dialect: &'static str,
    base_on_ok: i64,
    result: &Result<T, UpstreamError>,
    started: std::time::Instant,
) {
    let none = Usage::default();
    match result {
        Ok(_) => channel.lane.report(credential, model, Outcome::Ok(&none)),
        Err(e) => channel.lane.report(credential, model, Outcome::Err(e)),
    }
    let (base_cost_micros, billed_micros) = match result {
        Ok(_) => compute_and_charge_billing(gw, channel.id, principal, base_on_ok),
        Err(_) => (0, 0),
    };
    let Some(ledger) = &gw.ledger else { return };
    let elapsed = started.elapsed().as_millis() as u64;
    let (ok, status, kind) = match result {
        Ok(_) => (true, 200, None),
        Err(e) => (false, e.status, Some(e.kind.as_str())),
    };
    let sk_meta = principal.sub_key();
    ledger.record_billed(
        RequestRecord {
            channel: channel.id,
            account: &credential.label,
            model,
            routed: None,
            dialect,
            ok,
            status,
            kind,
            usage: none,
            usage_measured: false,
            ttft_ms: None,
            duration_ms: elapsed,
        },
        BillingMeta {
            sub_key_id: sk_meta.map(|s| s.id.as_str()),
            sub_key_label: sk_meta.map(|s| s.label.as_str()),
            client,
            base_cost_micros,
            billed_micros,
        },
    );
}

async fn image_generations(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    let principal = match authenticate_billable(&gw, &headers, uri.query()) {
        Ok(p) => p,
        Err(err) => return err_json(dialect, err.status(), err.message()),
    };
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_json(dialect, 400, &format!("invalid JSON body: {e}")),
    };
    let req = match images::parse_generation(&body) {
        Ok(r) => r,
        Err(m) => return err_json(dialect, 400, &m),
    };
    run_images(&gw, &principal, scope.0, req, Vec::new(), None).await
}

async fn image_edits(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    req: axum::extract::Request,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    let principal = match authenticate_billable(&gw, req.headers(), req.uri().query()) {
        Ok(p) => p,
        Err(err) => return err_json(dialect, err.status(), err.message()),
    };
    let content_type = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let parsed = if content_type.starts_with("multipart/form-data") {
        use axum::extract::FromRequest;
        match axum::extract::Multipart::from_request(req, &()).await {
            Ok(form) => images::parse_edit_multipart(form).await,
            Err(e) => Err(format!("multipart 解析失败：{e}")),
        }
    } else {
        match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => images::parse_edit_json(&v),
                Err(e) => Err(format!("invalid JSON body: {e}")),
            },
            Err(e) => Err(format!("读取请求体失败：{e}")),
        }
    };
    let edit = match parsed {
        Ok(e) => e,
        Err(m) => return err_json(dialect, 400, &m),
    };
    run_images(
        &gw,
        &principal,
        scope.0,
        edit.base,
        edit.references,
        edit.mask,
    )
    .await
}

async fn run_images(
    gw: &Gateway,
    principal: &AuthPrincipal,
    client: Option<&'static str>,
    req: images::GenerationRequest,
    references: Vec<String>,
    mask: Option<String>,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    let reg = gw.registry();
    let resolved = reg.resolve(&req.model, Capability::Image);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(resolved.channel.id) {
            return err_json(
                dialect,
                403,
                &format!(
                    "sub-key is not allowed to access channel '{}'",
                    resolved.channel.id
                ),
            );
        }
    }
    let resolved_qualified = crate::channel::qualify(resolved.channel.id, &resolved.base_model);
    let model_label = if req.model.trim().is_empty() {
        resolved_qualified.clone()
    } else {
        req.model.clone()
    };
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_model(&resolved_qualified)
            && !(model_label.contains('/') && sk.allows_scoped_model(&model_label))
        {
            let msg = format!("sub-key is not allowed to access model '{model_label}'");
            log_dialect_rejection(gw, client, "images", &req.model, 403, "auth", &msg);
            return err_json(dialect, 403, &msg);
        }
    }
    let one = ImageRequest {
        model: resolved.base_model.clone(),
        prompt: req.prompt.clone(),
        size: req.size.clone(),
        quality: req.quality.clone(),
        background: req.background.clone(),
        output_format: req.output_format.clone(),
        references,
        mask,
    };
    let route = reg.resolve(&model_label, Capability::Image).channel;
    let per_image_base = pricing::image_cost_micros(&model_label, 1, one.size.as_deref());

    let mut out: Vec<GeneratedImage> = Vec::with_capacity(req.n as usize);
    let mut last_err: Option<UpstreamError> = None;
    'pictures: for _ in 0..req.n {
        let mut tried: Vec<String> = Vec::new();
        for _ in 0..MAX_ACCOUNT_ATTEMPTS {
            let started = std::time::Instant::now();
            let credential = match route.lane.acquire(&model_label).await {
                Ok(c) => c,
                Err(e) => {
                    last_err = Some(e);
                    break 'pictures;
                }
            };
            let mut inflight_guard = InflightGuard::new(route.lane.as_ref(), &credential);
            if tried.contains(&credential.label) {
                break;
            }
            tried.push(credential.label.clone());
            let result = route.upstream.image(&credential, &one).await;
            inflight_guard.disarm();
            settle_media(
                gw,
                route,
                &credential,
                principal,
                client,
                &model_label,
                "images",
                per_image_base,
                &result,
                started,
            );
            match result {
                Ok(img) => {
                    out.push(img);
                    continue 'pictures;
                }
                Err(e) if e.kind.blames_account() => last_err = Some(e),
                Err(e) => {
                    last_err = Some(e);
                    break 'pictures;
                }
            }
        }
        break 'pictures;
    }

    if out.is_empty() {
        let e = last_err.expect("没有图就一定有错");
        return err_json(dialect, e.status, &e.message);
    }
    let mut res = Json(images::generations_body(&out)).into_response();
    let honors_size = route.passthrough || route.platform == crate::channel::ANTIGRAVITY;
    if let (Some(size), false) = (&req.size, honors_size) {
        if let Ok(v) = size.parse::<axum::http::HeaderValue>() {
            res.headers_mut().insert("x-nexus-size-ignored", v);
        }
    }
    if last_err.is_some() {
        if let Ok(v) = format!("{}/{}", out.len(), req.n).parse::<axum::http::HeaderValue>() {
            res.headers_mut().insert("x-nexus-partial", v);
        }
    }
    res
}

/// Anthropic 的 `count_tokens`。
///
/// 落到 Claude 订阅通道或 Google Antigravity 通道时，拿剥除自定义通道前缀后的 `base_model`
/// 问真实上游分词器；其余通道在本地按文本 + 图片 / PDF 字节数估算。
async fn count_tokens(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let dialect = Dialect::AnthropicMessages;
    let principal =
        match authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers)) {
            Ok(p) => p,
            Err(err) => return err_json(dialect, err.status(), err.message()),
        };
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_json(dialect, 400, &format!("invalid JSON body: {e}")),
    };
    let parsed = match parse_request(dialect, &body, None) {
        Ok(p) => p,
        Err(e) => return err_json(dialect, e.status(), &e.to_string()),
    };
    let asked = body.get("model").and_then(Value::as_str).unwrap_or("");
    let target = gw.scoped_model_for(&principal, scope.0, asked);
    let reg = gw.registry();
    let (channel, base_model, _) = resolve_for_capability(&reg, &target, asked, Capability::Chat);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(channel.id) {
            return err_json(
                dialect,
                403,
                &format!("sub-key is not allowed to access channel '{}'", channel.id),
            );
        }
    }
    let model_label = qualify(channel.id, &base_model);
    if let Some(res) = check_sub_key_model(
        &gw,
        &principal,
        scope.0,
        dialect,
        asked,
        &model_label,
        &model_label,
    ) {
        return res;
    }
    if matches!(
        channel.platform,
        crate::channel::CLAUDE | crate::channel::ANTIGRAVITY
    ) {
        return count_on_claude(
            channel,
            &model_label,
            &base_model,
            parsed.request,
            body,
            &headers,
        )
        .await;
    }
    Json(json!({ "input_tokens": estimate_tokens(&count_source(&body)) })).into_response()
}

/// `count_tokens` 问上游（`ClaudeUpstream` / `AntigravityUpstream`），问不到就回本地估算。
async fn count_on_claude(
    channel: &Channel,
    model_label: &str,
    base_model: &str,
    mut request: ChatRequest,
    mut body: Value,
    headers: &HeaderMap,
) -> Response {
    let estimate = estimate_tokens(&count_source(&body));
    let fallback = move || Json(json!({ "input_tokens": estimate })).into_response();
    let credential = match channel.lane.acquire(model_label).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(kind = e.kind.as_str(), "count_tokens 拿不到号，回本地估算");
            return fallback();
        }
    };
    let _inflight_guard = InflightGuard::new(channel.lane.as_ref(), &credential);
    if let Some(map) = body.as_object_mut() {
        map.insert("model".to_string(), Value::String(base_model.to_string()));
    }
    request.model = base_model.to_string();
    request.client_headers = pick_client_headers(headers);
    request.raw_inbound = Some(RawInbound {
        dialect: Dialect::AnthropicMessages,
        body: Arc::new(body),
        stream: false,
        headers: pick_passthrough_headers(headers),
    });
    match channel.upstream.count_tokens(&credential, &request).await {
        Ok(n) => Json(json!({ "input_tokens": n })).into_response(),
        Err(e) => {
            tracing::info!(
                account = %credential.label, kind = e.kind.as_str(), status = e.status,
                "count_tokens 上游失败，回本地估算"
            );
            fallback()
        }
    }
}

/// 本地估算要扫到 system、工具说明、消息正文，并把内联 base64 图片与 PDF 文档字节数折成近似 token。
fn count_source(body: &Value) -> String {
    let mut out = String::new();
    let mut extra_tokens: usize = 0;

    fn walk(out: &mut String, extra_tokens: &mut usize, v: &Value) {
        match v {
            Value::String(s) => {
                out.push_str(s);
                out.push('\n');
            }
            Value::Array(items) => {
                for item in items {
                    walk(out, extra_tokens, item);
                }
            }
            Value::Object(map) => {
                let block_type = map.get("type").and_then(Value::as_str).unwrap_or("");
                if block_type == "image" || block_type == "document" {
                    if let Some(data) = v.pointer("/source/data").and_then(Value::as_str) {
                        let decoded_bytes = data.len() * 3 / 4;
                        let is_pdf = block_type == "document"
                            || v.pointer("/source/media_type")
                                .and_then(Value::as_str)
                                .is_some_and(|m| m.eq_ignore_ascii_case("application/pdf"));
                        let est = if is_pdf {
                            (decoded_bytes / 32).clamp(128, 100_000)
                        } else {
                            (decoded_bytes / 750).clamp(85, 3_200)
                        };
                        *extra_tokens = extra_tokens.saturating_add(est);
                    }
                } else if block_type == "image_url" {
                    if let Some(url) = v.pointer("/image_url/url").and_then(Value::as_str) {
                        if let Some((_, b64)) = url.split_once(";base64,") {
                            let decoded_bytes = b64.len() * 3 / 4;
                            *extra_tokens =
                                extra_tokens.saturating_add((decoded_bytes / 750).clamp(85, 3_200));
                        }
                    }
                }
                for key in [
                    "text",
                    "thinking",
                    "name",
                    "description",
                    "content",
                    "system",
                    "messages",
                    "tools",
                    "input_schema",
                    "parameters",
                ] {
                    if let Some(child) = map.get(key) {
                        walk(out, extra_tokens, child);
                    }
                }
            }
            _ => {}
        }
    }
    walk(&mut out, &mut extra_tokens, body);
    // `estimate_tokens` 对 ASCII 约 4 字节折 1 token：用等量占位补足图片/PDF 字节的 token 预算，避免拷进原 base64。
    if extra_tokens > 0 {
        out.reserve(extra_tokens.saturating_mul(4));
        for _ in 0..extra_tokens {
            out.push_str("tok ");
        }
    }
    out
}

fn collect_models_data(gw: &Gateway, scope: Scope, principal: &AuthPrincipal) -> (Vec<Value>, u64) {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut data: Vec<Value> = Vec::new();
    let reg = gw.registry();
    let allows = |ch_id: &str| {
        principal
            .sub_key()
            .is_none_or(|sk| sk.allows_channel(ch_id))
    };
    let cursor_chat_ready = allows(crate::channel::CURSOR)
        && reg
            .get(crate::channel::CURSOR)
            .is_some_and(|channel| channel.gate.ready());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_id = |id: String, qualify_channel: Option<&'static str>, vendor: &str| {
        if let Some(sk) = principal.sub_key() {
            let allowed = match qualify_channel {
                Some(ch_id) => sk.allows_model(&qualify(ch_id, &id)),
                None => sk.allows_model(&id),
            };
            if !allowed {
                return;
            }
        }
        if !seen.insert(id.to_ascii_lowercase()) {
            return;
        }
        data.push(json!({
            "id": id,
            "object": "model",
            "type": "model",
            "created": created,
            "owned_by": vendor,
            "display_name": id,
        }));
    };
    if let Some(client) = scope.0 {
        let home = principal
            .sub_key()
            .and_then(|sk| sk.client_routes.as_ref())
            .and_then(|r| r.get(client))
            .map(|r| r.model.clone())
            .or_else(|| {
                gw.routes
                    .read()
                    .expect("client routes")
                    .get(client)
                    .map(|r| r.model.clone())
            });
        if let Some(home) = home.filter(|m| !m.trim().is_empty()) {
            let ch = reg.resolve(&home, Capability::Chat).channel;
            if allows(ch.id) {
                let ids: Vec<String> = if ch.id == crate::channel::CURSOR {
                    if cursor_chat_ready {
                        STATIC_MODELS.iter().map(|s| s.to_string()).collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    ch.gate.models(Capability::Chat)
                };
                for id in ids {
                    push_id(id, Some(ch.id), ch.vendor);
                }
            }
        }
    }
    if cursor_chat_ready {
        for id in STATIC_MODELS {
            push_id(qualify(crate::channel::CURSOR, id), None, "cursor");
        }
    }
    if allows(crate::channel::CURSOR) {
        for (id, _) in crate::models::IMAGE_MODELS {
            push_id(qualify(crate::channel::CURSOR, id), None, "cursor");
        }
    }
    for ch in reg.extras() {
        if !allows(ch.id) {
            continue;
        }
        if ch.gate.ready() {
            for id in ch.gate.models(Capability::Chat) {
                push_id(qualify(ch.id, &id), None, ch.vendor);
            }
        }
        if ch.gate.media_ready() {
            for id in ch.gate.models(Capability::Image) {
                push_id(qualify(ch.id, &id), None, ch.vendor);
            }
            for id in ch.gate.models(Capability::Video) {
                push_id(qualify(ch.id, &id), None, ch.vendor);
            }
        }
    }
    // 开启统一裸名多厂商聚合路由时：额外暴露去重后的裸模型名（按优先级排好来源通道），
    // 让客户端只需配 1 条 Key 即可直接选裸名调用任意已联通厂商的模型并享受自动容灾。
    let policy = reg.routing_policy();
    if policy.unified_bare_routing {
        for row in crate::priority::build_routing_matrix(&reg, &policy) {
            let ready_channels: Vec<&crate::priority::ModelChannelOption> = row
                .channels
                .iter()
                .filter(|c| {
                    c.ready
                        && allows(&c.channel_id)
                        && principal
                            .sub_key()
                            .is_none_or(|sk| sk.allows_model(&qualify(&c.channel_id, &row.model)))
                })
                .collect();
            if ready_channels.is_empty() {
                continue;
            }
            if !seen.insert(row.model.to_ascii_lowercase()) {
                continue;
            }
            let primary = ready_channels[0];
            let channel_ids: Vec<&str> = ready_channels
                .iter()
                .map(|c| c.channel_id.as_str())
                .collect();
            data.push(json!({
                "id": row.model,
                "object": "model",
                "type": "model",
                "created": created,
                "owned_by": primary.vendor,
                "display_name": row.model,
                "channels": channel_ids,
            }));
        }
    }
    (data, created)
}

async fn models(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let principal =
        match authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers)) {
            Ok(p) => p,
            Err(err) => return err_json(Dialect::OpenAiChat, err.status(), err.message()),
        };
    let (data, _) = collect_models_data(&gw, scope, &principal);
    let first_id = data.first().and_then(|m| m.get("id")).cloned();
    let last_id = data.last().and_then(|m| m.get("id")).cloned();
    let count = data.len() as i64;
    let models: Vec<Value> = data
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let slug = item.get("id")?.as_str()?;
            let display_name = item
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(slug);
            Some(codex_catalog_model(slug, display_name, count - i as i64))
        })
        .collect();
    Json(json!({
        "object": "list", "data": data, "models": models,
        "has_more": false, "first_id": first_id, "last_id": last_id,
    }))
    .into_response()
}

/// `GET /v1/models/{*model_id}`：供官方 OpenAI Python / JS SDK `client.models.retrieve(id)` 查询单个模型。
async fn model_retrieve(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    axum::extract::Path(model_id): axum::extract::Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let principal =
        match authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers)) {
            Ok(p) => p,
            Err(err) => return err_json(Dialect::OpenAiChat, err.status(), err.message()),
        };
    let wanted = model_id.trim_start_matches('/').trim();
    if wanted.is_empty() {
        return err_json(Dialect::OpenAiChat, 404, "model not found");
    }
    let reg = gw.registry();
    let policy = reg.routing_policy();
    let aliased_wanted = if let Some((prefix, rest)) = wanted.split_once('/') {
        let mapped = policy.apply_alias(rest);
        format!("{prefix}/{mapped}")
    } else {
        policy.apply_alias(wanted).to_string()
    };
    let (data, created) = collect_models_data(&gw, scope, &principal);
    if let Some(found) = data.into_iter().find(|m| {
        m["id"].as_str().is_some_and(|id| {
            id.eq_ignore_ascii_case(wanted) || id.eq_ignore_ascii_case(&aliased_wanted)
        })
    }) {
        return Json(found).into_response();
    }
    if !wanted.contains('/') {
        let target = gw.scoped_model_for(&principal, scope.0, &aliased_wanted);
        let (ch, base_model, _) =
            resolve_for_capability(&reg, &target, &aliased_wanted, Capability::Chat);
        if principal
            .sub_key()
            .is_none_or(|sk| sk.allows_channel(ch.id))
        {
            let qualified = qualify(ch.id, &base_model);
            let (fresh_data, _) = collect_models_data(&gw, scope, &principal);
            if fresh_data.iter().any(|m| {
                m["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&qualified))
            }) {
                return Json(json!({
                    "id": wanted,
                    "object": "model",
                    "type": "model",
                    "created": created,
                    "owned_by": ch.vendor,
                    "display_name": wanted,
                }))
                .into_response();
            }
        }
    }
    err_json(
        Dialect::OpenAiChat,
        404,
        &format!("The model '{wanted}' does not exist"),
    )
}

/// Codex `/models` 目录里一条模型。字段按 ChatGPT.app 里那份 `ModelInfo` 的必填项给齐，
/// 声明完整的 `low / medium / high / xhigh` 四档推理深度与 `freeform` 补丁工具能力。
fn codex_catalog_model(slug: &str, display_name: &str, priority: i64) -> Value {
    json!({
        "slug": slug,
        "display_name": display_name,
        "description": null,
        "default_reasoning_level": "medium",
        "supported_reasoning_levels": [
            { "effort": "low", "description": "Low" },
            { "effort": "medium", "description": "Medium" },
            { "effort": "high", "description": "High" },
            { "effort": "xhigh", "description": "Extra high" },
        ],
        "shell_type": "unified_exec",
        "visibility": "list",
        "supported_in_api": true,
        "priority": priority,
        "availability_nux": null,
        "upgrade": null,
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": "freeform",
        "truncation_policy": { "mode": "tokens", "limit": 200_000 },
        "experimental_supported_tools": [],
    })
}

// ---------- 原生 Gemini `/v1beta` 接口 ----------

/// 从右侧按 `:` 切分 `{model}:{action}`，确保带 `/` 的通道前缀模型（如
/// `qwen-code/qwen3-coder-plus:streamGenerateContent`）及带 `:` 的本地模型名（如 `qwen3:8b:generateContent`）
/// 都能无损解析，并剥离可选前导 `models/`。
fn parse_gemini_model_action(model_action: &str) -> Option<(&str, &str)> {
    let trimmed = model_action.trim_start_matches('/').trim();
    let (raw_model, action) = trimmed.rsplit_once(':')?;
    let raw_model = raw_model.trim_start_matches('/').trim();
    let model = match raw_model.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("models/") => raw_model[7..].trim(),
        _ => raw_model,
    };
    let action = action.trim();
    if model.is_empty() || action.is_empty() {
        return None;
    }
    Some((model, action))
}

fn gemini_wants_sse(query: Option<&str>, headers: &HeaderMap) -> bool {
    if crate::sub_keys::extract_query_param(query, "alt")
        .is_some_and(|v| v.eq_ignore_ascii_case("sse"))
    {
        return true;
    }
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.to_ascii_lowercase().contains("text/event-stream"))
}

async fn gemini_models(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let dialect = Dialect::GeminiGenerateContent;
    let principal =
        match authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers)) {
            Ok(p) => p,
            Err(err) => return err_json(dialect, err.status(), err.message()),
        };
    let (data, _) = collect_models_data(&gw, scope, &principal);
    let models: Vec<Value> = data
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            Some(json!({
                "name": format!("models/{id}"),
                "version": "v1beta",
                "displayName": id,
                "supportedGenerationMethods": [
                    "generateContent",
                    "streamGenerateContent",
                    "countTokens",
                ],
            }))
        })
        .collect();
    Json(json!({ "models": models })).into_response()
}

async fn gemini_model_action(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    axum::extract::Path(model_action): axum::extract::Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let client = scope.0;
    let dialect = Dialect::GeminiGenerateContent;
    let query = uri.query();
    let principal = match authenticate_principal(&gw, &headers, query, is_reverse_proxied(&headers))
    {
        Ok(p) => p,
        Err(err) => {
            gw.reject(
                client,
                dialect,
                "",
                err.status(),
                if err.status() == 401 {
                    "口令不对：客户端配置里的 key 和网关现在的口令不一致（换过口令的话要重新接入）"
                } else {
                    err.message()
                },
            );
            return err_json(dialect, err.status(), err.message());
        }
    };
    let Some((raw_model, action)) = parse_gemini_model_action(&model_action) else {
        let msg = "invalid Gemini model action path: expected /v1beta/models/{model}:{action}";
        gw.reject(client, dialect, "", 400, msg);
        return err_json(dialect, 400, msg);
    };
    match action {
        "countTokens" => gemini_count_tokens(gw, scope, raw_model, principal, body).await,
        "generateContent" => {
            if let Some(sk) = principal.sub_key() {
                if let Err(err) = sk.enforce_budget(crate::ledger::now_ms()) {
                    gw.reject(client, dialect, raw_model, err.status(), err.message());
                    return err_json(dialect, err.status(), err.message());
                }
            }
            handle_parsed_gemini(gw, scope, raw_model, false, false, principal, headers, body).await
        }
        "streamGenerateContent" => {
            if let Some(sk) = principal.sub_key() {
                if let Err(err) = sk.enforce_budget(crate::ledger::now_ms()) {
                    gw.reject(client, dialect, raw_model, err.status(), err.message());
                    return err_json(dialect, err.status(), err.message());
                }
            }
            let wants_sse = gemini_wants_sse(query, &headers);
            handle_parsed_gemini(
                gw, scope, raw_model, true, wants_sse, principal, headers, body,
            )
            .await
        }
        other => {
            let msg = format!(
                "unsupported Gemini action ':{other}' (supported: generateContent, streamGenerateContent, countTokens)"
            );
            gw.reject(client, dialect, raw_model, 404, &msg);
            err_json(dialect, 404, &msg)
        }
    }
}

async fn gemini_count_tokens(
    gw: Shared,
    scope: Scope,
    raw_model: &str,
    principal: AuthPrincipal,
    body: Bytes,
) -> Response {
    let dialect = Dialect::GeminiGenerateContent;
    let client = scope.0;
    let parsed = match crate::inbound::parse_gemini_request(raw_model, false, &body) {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            gw.reject(client, dialect, raw_model, e.status(), &msg);
            return err_json(dialect, e.status(), &msg);
        }
    };
    let requested = if parsed.request.model.trim().is_empty() {
        raw_model
    } else {
        parsed.request.model.as_str()
    };
    let reg = gw.registry();
    let policy = reg.routing_policy();
    let aliased_requested = policy.apply_alias(requested);
    let target = gw.scoped_model_for(&principal, client, aliased_requested);
    let (channel, base_model, _) =
        resolve_for_capability(&reg, &target, aliased_requested, Capability::Chat);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(channel.id) {
            let msg = format!("sub-key is not allowed to access channel '{}'", channel.id);
            gw.reject(client, dialect, requested, 403, &msg);
            return err_json(dialect, 403, &msg);
        }
        let model_label = qualify(channel.id, &base_model);
        if !sk.allows_model(&model_label) {
            let msg = format!("sub-key is not allowed to access model '{model_label}'");
            gw.reject(client, dialect, requested, 403, &msg);
            return err_json(dialect, 403, &msg);
        }
    }
    Json(json!({ "totalTokens": estimate_request_input_tokens(&parsed.request) })).into_response()
}

#[allow(clippy::too_many_arguments)]
async fn handle_parsed_gemini(
    gw: Shared,
    scope: Scope,
    raw_model: &str,
    stream: bool,
    wants_sse: bool,
    principal: AuthPrincipal,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let client = scope.0;
    let dialect = Dialect::GeminiGenerateContent;
    let mut parsed = match crate::inbound::parse_gemini_request(raw_model, stream, &body) {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            gw.reject(client, dialect, raw_model, e.status(), &msg);
            return err_json(dialect, e.status(), &msg);
        }
    };
    if parsed.request.model.trim().is_empty() {
        parsed.request.model = raw_model.to_string();
    }
    let raw_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    execute_chat(
        gw,
        scope,
        dialect,
        principal,
        raw_body,
        parsed,
        Vec::new(),
        headers,
        wants_sse,
    )
    .await
}

// ---------- OpenAI 兼容供应商透传（`/v1/embeddings`、`/v1/rerank`、`/v1/audio/*`） ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Embeddings,
    Rerank,
    AudioStt,
    AudioTts,
}

impl ProviderKind {
    fn dialect(self) -> &'static str {
        match self {
            Self::Embeddings => "embeddings",
            Self::Rerank => "rerank",
            Self::AudioStt => "audio_stt",
            Self::AudioTts => "audio_tts",
        }
    }

    fn path_suffix(self) -> &'static str {
        match self {
            Self::Embeddings => "embeddings",
            Self::Rerank => "rerank",
            Self::AudioStt => "audio/transcriptions",
            Self::AudioTts => "audio/speech",
        }
    }

    fn display_path(self) -> &'static str {
        match self {
            Self::Embeddings => "/v1/embeddings",
            Self::Rerank => "/v1/rerank",
            Self::AudioStt => "/v1/audio/transcriptions",
            Self::AudioTts => "/v1/audio/speech",
        }
    }

    fn required_fields(self) -> &'static [&'static str] {
        match self {
            Self::Embeddings | Self::AudioTts => &["input"],
            Self::Rerank => &["query", "documents"],
            Self::AudioStt => &[],
        }
    }

    fn binary_on_ok(self) -> bool {
        matches!(self, Self::AudioTts)
    }

    fn timeout(self) -> std::time::Duration {
        match self {
            Self::Embeddings | Self::Rerank => EMBEDDINGS_TIMEOUT,
            Self::AudioStt | Self::AudioTts => AUDIO_TIMEOUT,
        }
    }

    fn looks_like_model(self, model: &str) -> bool {
        let lower = model.to_ascii_lowercase();
        match self {
            Self::Embeddings => {
                lower.contains("embed") || lower.contains("bge") || lower.contains("e5-")
            }
            Self::Rerank => {
                lower.contains("rerank")
                    || lower.contains("bge-rerank")
                    || lower.contains("jina-rerank")
            }
            Self::AudioStt => {
                lower.contains("whisper")
                    || lower.contains("transcri")
                    || lower.contains("sensevoice")
                    || lower.contains("paraformer")
            }
            Self::AudioTts => {
                lower.contains("tts")
                    || lower.contains("speech")
                    || lower.contains("cosyvoice")
                    || lower.contains("kokoro")
            }
        }
    }
}

fn is_openai_compatible_format(fmt: aetherhub_store::key_providers::ApiFormat) -> bool {
    matches!(
        fmt,
        aetherhub_store::key_providers::ApiFormat::OpenaiChat
            | aetherhub_store::key_providers::ApiFormat::OpenaiResponses
    )
}

/// 选择承载 OpenAI 兼容透传接口的已启用供应商，返回 `(provider, upstream_model)`。
fn pick_openai_provider<'a>(
    kind: ProviderKind,
    providers: &'a [aetherhub_store::key_providers::KeyProvider],
    requested: &str,
) -> Option<(&'a aetherhub_store::key_providers::KeyProvider, String)> {
    let compat: Vec<&aetherhub_store::key_providers::KeyProvider> = providers
        .iter()
        .filter(|p| p.enabled && is_openai_compatible_format(p.api_format))
        .collect();
    if compat.is_empty() {
        return None;
    }
    let req = requested.trim();
    let stripped = req
        .split_once('/')
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case(crate::channel::PROVIDER))
        .map(|(_, rest)| rest.trim())
        .unwrap_or(req);

    // 1. `{provider_name}/{bare_model}` 精确前缀匹配。
    if let Some((prefix, rest)) = stripped.split_once('/') {
        let prefix = prefix.trim();
        let rest = rest.trim();
        if !prefix.is_empty() && !rest.is_empty() {
            if let Some(p) = compat
                .iter()
                .copied()
                .find(|p| p.name.eq_ignore_ascii_case(prefix))
            {
                return Some((p, rest.to_string()));
            }
        }
    }

    // 2. 模型清单精确匹配（大小写不敏感）。
    if !stripped.is_empty() {
        if let Some(p) = compat.iter().copied().find(|p| p.serves(stripped)) {
            return Some((p, stripped.to_string()));
        }
    }

    // 3. 仅有一家兼容供应商时直接回退给它。
    let fallback_model = |p: &aetherhub_store::key_providers::KeyProvider| -> String {
        if stripped.is_empty() {
            p.models
                .iter()
                .find(|m| kind.looks_like_model(m))
                .cloned()
                .or_else(|| p.models.first().cloned())
                .unwrap_or_default()
        } else {
            stripped.to_string()
        }
    };
    if compat.len() == 1 {
        let p = compat[0];
        return Some((p, fallback_model(p)));
    }

    // 4. 多家兼容供应商时优先选声明了对应能力模型的供应商，否则回退第一家。
    let chosen = compat
        .iter()
        .copied()
        .find(|p| p.models.iter().any(|m| kind.looks_like_model(m)))
        .unwrap_or(compat[0]);
    Some((chosen, fallback_model(chosen)))
}

#[cfg(test)]
fn pick_embedding_provider<'a>(
    providers: &'a [aetherhub_store::key_providers::KeyProvider],
    requested: &str,
) -> Option<(&'a aetherhub_store::key_providers::KeyProvider, String)> {
    pick_openai_provider(ProviderKind::Embeddings, providers, requested)
}

fn openai_endpoint_url(base_url: &str, suffix: &str) -> String {
    let models_url = aetherhub_store::key_providers::endpoint(
        base_url,
        aetherhub_store::key_providers::ApiFormat::OpenaiChat,
        aetherhub_store::key_providers::Endpoint::Models,
    );
    let base = models_url
        .strip_suffix("/models")
        .unwrap_or(models_url.as_str())
        .trim_end_matches('/');
    let suffix = suffix.trim_start_matches('/');
    format!("{base}/{suffix}")
}

#[cfg(test)]
fn embeddings_url(base_url: &str) -> String {
    openai_endpoint_url(base_url, ProviderKind::Embeddings.path_suffix())
}

const EMBEDDINGS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const AUDIO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn strip_channel_id_prefix<'a>(model: &'a str, channel_id: &str) -> Option<&'a str> {
    let m = model.trim();
    let need = channel_id.len() + 1;
    let head = m.get(..need)?;
    if head.as_bytes()[channel_id.len()] == b'/'
        && head[..channel_id.len()].eq_ignore_ascii_case(channel_id)
    {
        Some(m[need..].trim())
    } else {
        None
    }
}

struct ProviderCallMeta<'a> {
    kind: ProviderKind,
    client: Option<&'static str>,
    channel_id: &'a str,
    provider_name: Option<&'a str>,
    requested: &'a str,
    upstream_model: &'a str,
    started: std::time::Instant,
}

fn log_provider_error(
    gw: &Gateway,
    meta: &ProviderCallMeta<'_>,
    status: u16,
    err_kind: &str,
    error: &str,
) {
    if let Some(log) = &gw.log {
        log.push(LogEntry {
            client: meta.client.map(str::to_string),
            dialect: meta.kind.dialect().to_string(),
            stream: false,
            requested: meta.requested.to_string(),
            target: (!meta.upstream_model.is_empty() && meta.upstream_model != meta.requested)
                .then(|| qualify(meta.channel_id, meta.upstream_model)),
            channel: Some(meta.channel_id.to_string()),
            account: meta.provider_name.map(str::to_string),
            ok: false,
            status,
            kind: Some(err_kind.to_string()),
            error: Some(error.to_string()),
            duration_ms: meta.started.elapsed().as_millis() as u64,
            attempt: 1,
            ..LogEntry::default()
        });
    }
}

fn sub_key_allows_provider_model(
    principal: &AuthPrincipal,
    channel_id: &str,
    provider_name: &str,
    upstream_model: &str,
    requested: &str,
) -> bool {
    let Some(sk) = principal.sub_key() else {
        return true;
    };
    let model = if upstream_model.trim().is_empty() {
        requested.trim()
    } else {
        upstream_model.trim()
    };
    let qualified_channel = qualify(channel_id, model);
    let qualified_provider = if provider_name.trim().is_empty() {
        String::new()
    } else {
        qualify(provider_name, model)
    };
    sk.allows_model(model)
        || sk.allows_scoped_model(&qualified_channel)
        || (!qualified_provider.is_empty() && sk.allows_scoped_model(&qualified_provider))
}

struct ResolvedProviderTarget {
    provider_id: String,
    provider_name: String,
    channel_id: String,
    base_url: String,
    upstream_model: String,
    api_key: aetherhub_core::Secret,
}

#[allow(clippy::result_large_err)]
fn allowed_provider_channel_ids(
    gw: &Gateway,
    kind: ProviderKind,
    client: Option<&'static str>,
    principal: &AuthPrincipal,
    started: std::time::Instant,
) -> Result<
    (
        Vec<crate::channel::ChannelId>,
        Vec<crate::channel::ChannelId>,
    ),
    Response,
> {
    let dialect = Dialect::OpenAiChat;
    let reg = gw.registry();
    let provider_channels: Vec<crate::channel::ChannelId> = reg
        .iter()
        .filter(|c| c.platform == crate::channel::PROVIDER)
        .map(|c| c.id)
        .collect();
    let meta = ProviderCallMeta {
        kind,
        client,
        channel_id: crate::channel::PROVIDER,
        provider_name: None,
        requested: "",
        upstream_model: "",
        started,
    };
    let allowed_channel_ids = if provider_channels.is_empty() {
        if principal
            .sub_key()
            .is_some_and(|sk| !sk.allows_channel(crate::channel::PROVIDER))
        {
            let msg = "sub-key is not allowed to access channel 'provider'";
            log_provider_error(gw, &meta, 403, "auth", msg);
            return Err(err_json(dialect, 403, msg));
        }
        Vec::new()
    } else {
        let allowed: Vec<crate::channel::ChannelId> = provider_channels
            .iter()
            .copied()
            .filter(|id| principal.sub_key().is_none_or(|sk| sk.allows_channel(id)))
            .collect();
        if allowed.is_empty() {
            let msg = "sub-key is not allowed to access any provider channel";
            log_provider_error(gw, &meta, 403, "auth", msg);
            return Err(err_json(dialect, 403, msg));
        }
        allowed
    };
    Ok((provider_channels, allowed_channel_ids))
}

#[allow(clippy::result_large_err, clippy::too_many_arguments)]
fn resolve_provider_target(
    gw: &Gateway,
    kind: ProviderKind,
    client: Option<&'static str>,
    principal: &AuthPrincipal,
    provider_channels: &[crate::channel::ChannelId],
    mut allowed_channel_ids: Vec<crate::channel::ChannelId>,
    requested: &str,
    started: std::time::Instant,
) -> Result<ResolvedProviderTarget, Response> {
    let dialect = Dialect::OpenAiChat;
    let mut lookup_model = requested.to_string();
    if let Some((ch_id, rest)) = provider_channels
        .iter()
        .copied()
        .find_map(|id| strip_channel_id_prefix(requested, id).map(|r| (id, r)))
    {
        if principal
            .sub_key()
            .is_some_and(|sk| !sk.allows_channel(ch_id))
        {
            let msg = format!("sub-key is not allowed to access channel '{ch_id}'");
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: ch_id,
                provider_name: None,
                requested,
                upstream_model: "",
                started,
            };
            log_provider_error(gw, &meta, 403, "auth", &msg);
            return Err(err_json(dialect, 403, &msg));
        }
        allowed_channel_ids = vec![ch_id];
        lookup_model = rest.to_string();
    }

    let Some(sub_keys_store) = gw.sub_keys.as_ref() else {
        let msg = format!(
            "未找到可用于 {} 的已启用 OpenAI 兼容供应商（网关未挂载存储）。请在「账号 → API 供应商」中添加 OpenAI Chat / Responses 兼容供应商。",
            kind.display_path()
        );
        let meta = ProviderCallMeta {
            kind,
            client,
            channel_id: crate::channel::PROVIDER,
            provider_name: None,
            requested,
            upstream_model: "",
            started,
        };
        log_provider_error(gw, &meta, 404, "not_found", &msg);
        return Err(err_json(dialect, 404, &msg));
    };
    let all_providers = match aetherhub_store::key_providers::list(sub_keys_store.db()) {
        Ok(list) => list,
        Err(e) => {
            let msg = format!("failed to list API key providers: {e}");
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested,
                upstream_model: "",
                started,
            };
            log_provider_error(gw, &meta, 500, "upstream", &msg);
            return Err(err_json(dialect, 500, &msg));
        }
    };
    let allowed_stored: Option<Vec<crate::channel_store::StoredChannel>> =
        if allowed_channel_ids.is_empty() {
            None
        } else {
            gw.channel_store.as_ref().map(|store| {
                store
                    .list()
                    .into_iter()
                    .filter(|ch| {
                        ch.platform == crate::channel::PROVIDER
                            && allowed_channel_ids.iter().any(|id| *id == ch.id)
                    })
                    .collect()
            })
        };
    let providers: Vec<aetherhub_store::key_providers::KeyProvider> = match allowed_stored.as_ref()
    {
        Some(channels) => all_providers
            .into_iter()
            .filter(|p| channels.iter().any(|ch| ch.members.contains_id(&p.id)))
            .collect(),
        None => all_providers,
    };
    let Some((prov, upstream_model)) = pick_openai_provider(kind, &providers, &lookup_model) else {
        let msg = format!(
            "未找到可用于 {} 的已启用 OpenAI 兼容供应商。请在「账号 → API 供应商」中添加 OpenAI Chat / Responses 兼容供应商（如 OpenAI、DeepSeek、Ollama、硅基流动等）并确保已启用。",
            kind.display_path()
        );
        let ch_id = allowed_channel_ids
            .first()
            .copied()
            .unwrap_or(crate::channel::PROVIDER);
        let meta = ProviderCallMeta {
            kind,
            client,
            channel_id: ch_id,
            provider_name: None,
            requested,
            upstream_model: "",
            started,
        };
        log_provider_error(gw, &meta, 404, "not_found", &msg);
        return Err(err_json(dialect, 404, &msg));
    };
    let provider_id = prov.id.clone();
    let provider_name = prov.name.clone();
    let base_url = prov.base_url.clone();
    let channel_id = allowed_stored
        .as_ref()
        .and_then(|channels| {
            channels
                .iter()
                .find(|ch| ch.members.contains_id(&provider_id))
                .map(|ch| ch.id.clone())
        })
        .unwrap_or_else(|| {
            allowed_channel_ids
                .first()
                .copied()
                .unwrap_or(crate::channel::PROVIDER)
                .to_string()
        });

    if !sub_key_allows_provider_model(
        principal,
        &channel_id,
        &provider_name,
        &upstream_model,
        requested,
    ) {
        let display = if upstream_model.trim().is_empty() {
            qualify(&channel_id, requested)
        } else {
            qualify(&channel_id, &upstream_model)
        };
        let msg = format!("sub-key is not allowed to access model '{display}'");
        let meta = ProviderCallMeta {
            kind,
            client,
            channel_id: &channel_id,
            provider_name: Some(&provider_name),
            requested,
            upstream_model: &upstream_model,
            started,
        };
        log_provider_error(gw, &meta, 403, "auth", &msg);
        return Err(err_json(dialect, 403, &msg));
    }

    let api_key = match aetherhub_store::key_providers::load_key(
        sub_keys_store.secrets().as_ref(),
        &provider_id,
    ) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("failed to load API key for provider '{provider_name}': {e}");
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: &channel_id,
                provider_name: Some(&provider_name),
                requested,
                upstream_model: &upstream_model,
                started,
            };
            log_provider_error(gw, &meta, 502, "auth", &msg);
            return Err(err_json(dialect, 502, &msg));
        }
    };

    Ok(ResolvedProviderTarget {
        provider_id,
        provider_name,
        channel_id,
        base_url,
        upstream_model,
        api_key,
    })
}

fn parse_provider_usage(parsed_json: Option<&Value>, ok: bool) -> (Usage, bool, Option<String>) {
    let Some(v) = parsed_json.filter(|_| ok) else {
        return (Usage::default(), false, None);
    };
    let as_u32 = |ptr: &str| {
        v.pointer(ptr)
            .and_then(Value::as_u64)
            .map(|n| n.min(u32::MAX as u64) as u32)
    };
    let prompt_tokens = as_u32("/usage/prompt_tokens")
        .or_else(|| as_u32("/usage/input_tokens"))
        .or_else(|| as_u32("/meta/tokens/input_tokens"));
    let total_tokens = as_u32("/usage/total_tokens");
    let explicit_out =
        as_u32("/usage/output_tokens").or_else(|| as_u32("/meta/tokens/output_tokens"));
    let in_tok = prompt_tokens.or(total_tokens).unwrap_or(0);
    let out_tok =
        explicit_out.unwrap_or_else(|| total_tokens.unwrap_or(in_tok).saturating_sub(in_tok));
    let routed = v
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let measured = prompt_tokens.is_some() || total_tokens.is_some() || explicit_out.is_some();
    (
        Usage {
            input_tokens: in_tok,
            output_tokens: out_tok,
            ..Default::default()
        },
        measured,
        routed,
    )
}

async fn finish_provider_response(
    gw: &Gateway,
    principal: &AuthPrincipal,
    meta: &ProviderCallMeta<'_>,
    deadline: tokio::time::Instant,
    mut resp: reqwest::Response,
    binary_on_ok: bool,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .cloned();
    let mut buf = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if buf.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                    let msg = format!(
                        "{} upstream response exceeded {MAX_BODY_BYTES} bytes limit",
                        meta.kind.dialect()
                    );
                    log_provider_error(gw, meta, 502, "upstream", &msg);
                    return err_json(dialect, 502, &msg);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                let msg = format!(
                    "failed to read {} upstream response: {e}",
                    meta.kind.dialect()
                );
                log_provider_error(gw, meta, 502, "upstream", &msg);
                return err_json(dialect, 502, &msg);
            }
            Err(_) => {
                let msg = format!(
                    "{} upstream response timed out ({}) after {}s",
                    meta.kind.dialect(),
                    meta.provider_name.unwrap_or("provider"),
                    meta.kind.timeout().as_secs()
                );
                log_provider_error(gw, meta, 502, "upstream", &msg);
                return err_json(dialect, 502, &msg);
            }
        }
    }
    let resp_bytes = Bytes::from(buf);
    let elapsed = meta.started.elapsed().as_millis() as u64;
    let ok = (200..300).contains(&status);
    let parsed_json = if ok && binary_on_ok {
        None
    } else {
        serde_json::from_slice::<Value>(&resp_bytes).ok()
    };
    let (usage, usage_measured, routed_model) = parse_provider_usage(parsed_json.as_ref(), ok);
    let (base_cost_micros, billed_micros) = if ok {
        let base = if usage_measured {
            let priced_model = routed_model.as_deref().unwrap_or(meta.upstream_model);
            pricing::chat_cost_micros(
                priced_model,
                u64::from(usage.input_tokens),
                u64::from(usage.output_tokens),
                0,
                0,
            )
        } else {
            0
        };
        compute_and_charge_billing(gw, meta.channel_id, principal, base)
    } else {
        (0, 0)
    };
    let acct = meta.provider_name.unwrap_or("provider");
    if let Some(log) = &gw.log {
        log.push(LogEntry {
            client: meta.client.map(str::to_string),
            dialect: meta.kind.dialect().to_string(),
            stream: false,
            requested: meta.requested.to_string(),
            target: (!meta.upstream_model.is_empty() && meta.upstream_model != meta.requested)
                .then(|| qualify(meta.channel_id, meta.upstream_model)),
            channel: Some(meta.channel_id.to_string()),
            account: Some(acct.to_string()),
            routed: routed_model.clone(),
            ok,
            status,
            kind: (!ok).then(|| "upstream".to_string()),
            error: (!ok).then(|| {
                parsed_json
                    .as_ref()
                    .and_then(|v| v.pointer("/error/message").and_then(Value::as_str))
                    .map(str::to_string)
                    .unwrap_or_else(|| String::from_utf8_lossy(&resp_bytes).into_owned())
            }),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            duration_ms: elapsed,
            attempt: 1,
            ..LogEntry::default()
        });
    }
    if let Some(ledger) = &gw.ledger {
        let sk_meta = principal.sub_key();
        let model_for_ledger = if meta.upstream_model.is_empty() {
            meta.requested
        } else {
            meta.upstream_model
        };
        ledger.record_billed(
            RequestRecord {
                channel: meta.channel_id,
                account: acct,
                model: model_for_ledger,
                routed: routed_model.as_deref(),
                dialect: meta.kind.dialect(),
                ok,
                status,
                kind: (!ok).then_some("upstream"),
                usage,
                usage_measured,
                ttft_ms: None,
                duration_ms: elapsed,
            },
            BillingMeta {
                sub_key_id: sk_meta.map(|s| s.id.as_str()),
                sub_key_label: sk_meta.map(|s| s.label.as_str()),
                client: meta.client,
                base_cost_micros,
                billed_micros,
            },
        );
    }
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut res = Response::builder()
        .status(code)
        .body(Body::from(resp_bytes))
        .expect("静态响应");
    let default_ct = if ok && binary_on_ok {
        "audio/mpeg"
    } else {
        "application/json"
    };
    let ct = content_type.unwrap_or_else(|| HeaderValue::from_static(default_ct));
    res.headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, ct);
    res
}

async fn run_provider_json_passthrough(
    gw: Shared,
    scope: Scope,
    kind: ProviderKind,
    query: Option<&str>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let required_fields = kind.required_fields();
    let binary_on_ok = kind.binary_on_ok();
    let started = std::time::Instant::now();
    let client = scope.0;
    let dialect = Dialect::OpenAiChat;
    let principal = match authenticate_billable(&gw, &headers, query) {
        Ok(p) => p,
        Err(err) => {
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested: "",
                upstream_model: "",
                started,
            };
            let err_kind = match err.status() {
                401 | 403 => "auth",
                429 => "rate_limit",
                _ => "quota",
            };
            log_provider_error(&gw, &meta, err.status(), err_kind, err.message());
            return err_json(dialect, err.status(), err.message());
        }
    };
    let (provider_channels, allowed_channel_ids) =
        match allowed_provider_channel_ids(&gw, kind, client, &principal, started) {
            Ok(v) => v,
            Err(res) => return res,
        };
    let mut req_body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("invalid JSON body: {e}");
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested: "",
                upstream_model: "",
                started,
            };
            log_provider_error(&gw, &meta, 400, "bad_request", &msg);
            return err_json(dialect, 400, &msg);
        }
    };
    let Some(obj) = req_body.as_object_mut() else {
        let msg = "invalid JSON body: expected object";
        let meta = ProviderCallMeta {
            kind,
            client,
            channel_id: crate::channel::PROVIDER,
            provider_name: None,
            requested: "",
            upstream_model: "",
            started,
        };
        log_provider_error(&gw, &meta, 400, "bad_request", msg);
        return err_json(dialect, 400, msg);
    };
    let requested = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    for field in required_fields {
        if obj.get(*field).is_none_or(Value::is_null) {
            let msg = format!("{field} is required");
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested: &requested,
                upstream_model: "",
                started,
            };
            log_provider_error(&gw, &meta, 400, "bad_request", &msg);
            return err_json(dialect, 400, &msg);
        }
    }
    let target = match resolve_provider_target(
        &gw,
        kind,
        client,
        &principal,
        &provider_channels,
        allowed_channel_ids,
        &requested,
        started,
    ) {
        Ok(t) => t,
        Err(res) => return res,
    };
    if !target.upstream_model.is_empty() {
        obj.insert(
            "model".to_string(),
            Value::String(target.upstream_model.clone()),
        );
    }
    let url = openai_endpoint_url(&target.base_url, kind.path_suffix());
    let http_client =
        crate::outbound::http_client_for_account(&format!("provider:{}", target.provider_id));
    let timeout = kind.timeout();
    let deadline = tokio::time::Instant::now() + timeout;
    let meta = ProviderCallMeta {
        kind,
        client,
        channel_id: &target.channel_id,
        provider_name: Some(&target.provider_name),
        requested: &requested,
        upstream_model: &target.upstream_model,
        started,
    };
    let resp = match tokio::time::timeout_at(
        deadline,
        http_client
            .post(&url)
            .bearer_auth(target.api_key.expose().trim())
            .json(&req_body)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let msg = format!(
                "{} upstream request failed ({}): {e}",
                kind.dialect(),
                target.provider_name
            );
            log_provider_error(&gw, &meta, 502, "upstream", &msg);
            return err_json(dialect, 502, &msg);
        }
        Err(_) => {
            let msg = format!(
                "{} upstream request timed out ({}) after {}s",
                kind.dialect(),
                target.provider_name,
                timeout.as_secs()
            );
            log_provider_error(&gw, &meta, 502, "upstream", &msg);
            return err_json(dialect, 502, &msg);
        }
    };
    finish_provider_response(&gw, &principal, &meta, deadline, resp, binary_on_ok).await
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || haystack.len() - start < needle.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|offset| start + offset)
}

fn find_next_boundary(raw: &[u8], delim: &[u8], mut from: usize) -> Option<usize> {
    while let Some(pos) = find_bytes(raw, delim, from) {
        let before_ok = pos == 0 || raw[pos - 1] == b'\n';
        let after = pos + delim.len();
        let after_ok = raw.get(after..).is_some_and(|rest| {
            rest.starts_with(b"\r\n") || rest.starts_with(b"\n") || rest.starts_with(b"--")
        });
        if before_ok && after_ok {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        if let Some((k, v)) = param.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let val = v.trim();
                let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    &val[1..val.len() - 1]
                } else {
                    val
                };
                if !unquoted.is_empty() {
                    return Some(unquoted.to_string());
                }
            }
        }
    }
    None
}

fn header_matches_form_field(hdr_bytes: &[u8], field_name: &str) -> bool {
    let hdr_text = String::from_utf8_lossy(hdr_bytes);
    for line in hdr_text.lines() {
        let trimmed = line.trim();
        let Some((hdr_key, hdr_val)) = trimmed.split_once(':') else {
            continue;
        };
        if !hdr_key.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        let mut name_matched = false;
        let mut has_filename = false;
        for param in hdr_val.split(';').skip(1) {
            if let Some((pk, pv)) = param.split_once('=') {
                let key = pk.trim();
                let val = pv.trim();
                let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    &val[1..val.len() - 1]
                } else {
                    val
                };
                if key.eq_ignore_ascii_case("name") && unquoted.eq_ignore_ascii_case(field_name) {
                    name_matched = true;
                } else if key.eq_ignore_ascii_case("filename")
                    || key.eq_ignore_ascii_case("filename*")
                {
                    has_filename = true;
                }
            }
        }
        if name_matched && !has_filename {
            return true;
        }
    }
    false
}

/// 非破坏性扫描 `multipart/form-data` 原始字节中的文本字段值字节区间 `[start, end)`（不改写、不解码二进制文件分片）。
fn find_multipart_text_field_span(
    raw: &[u8],
    content_type: &str,
    field_name: &str,
) -> Option<(usize, usize)> {
    let boundary = extract_multipart_boundary(content_type)?;
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut pos = find_next_boundary(raw, delim_bytes, 0)?;
    loop {
        let after_delim = pos + delim_bytes.len();
        if raw.get(after_delim..after_delim + 2) == Some(b"--") {
            break;
        }
        let part_start = if raw.get(after_delim..after_delim + 2) == Some(b"\r\n") {
            after_delim + 2
        } else if raw.get(after_delim..after_delim + 1) == Some(b"\n") {
            after_delim + 1
        } else {
            break;
        };
        let next_pos = find_next_boundary(raw, delim_bytes, part_start)?;
        let part = &raw[part_start..next_pos];
        let crlf = find_bytes(part, b"\r\n\r\n", 0).map(|i| (i, 4usize));
        let lf = find_bytes(part, b"\n\n", 0).map(|i| (i, 2usize));
        let sep = match (crlf, lf) {
            (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some((hdr_end, sep_len)) = sep {
            if header_matches_form_field(&part[..hdr_end], field_name) {
                let val_offset = hdr_end + sep_len;
                let raw_val = &part[val_offset..];
                let without_eol = raw_val
                    .strip_suffix(b"\r\n")
                    .or_else(|| raw_val.strip_suffix(b"\n"))
                    .unwrap_or(raw_val);
                let text_slice = std::str::from_utf8(without_eol).ok()?;
                let lead = text_slice.len() - text_slice.trim_start().len();
                let trimmed = text_slice.trim();
                if !trimmed.is_empty() {
                    let start = part_start + val_offset + lead;
                    let end = start + trimmed.len();
                    return Some((start, end));
                }
            }
        }
        pos = next_pos;
    }
    None
}

/// 非破坏性扫描 `multipart/form-data` 原始字节中的文本字段（不改写、不解码二进制文件分片）。
#[cfg(test)]
fn extract_multipart_text_field(
    raw: &[u8],
    content_type: &str,
    field_name: &str,
) -> Option<String> {
    let (start, end) = find_multipart_text_field_span(raw, content_type, field_name)?;
    std::str::from_utf8(&raw[start..end])
        .ok()
        .map(str::to_string)
}

/// 若 `model` 文本字段需要剥除网关路由前缀，则仅替换其值字节区间，保持边界与二进制分片逐字节不变。
fn rewrite_multipart_model_body(
    raw: Bytes,
    span: Option<(usize, usize)>,
    requested: &str,
    upstream_model: &str,
) -> Bytes {
    let Some((start, end)) = span else {
        return raw;
    };
    if upstream_model.is_empty()
        || upstream_model == requested
        || upstream_model.contains(['\r', '\n'])
    {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() - (end - start) + upstream_model.len());
    out.extend_from_slice(&raw[..start]);
    out.extend_from_slice(upstream_model.as_bytes());
    out.extend_from_slice(&raw[end..]);
    Bytes::from(out)
}

async fn embeddings(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    run_provider_json_passthrough(
        gw,
        scope,
        ProviderKind::Embeddings,
        uri.query(),
        headers,
        body,
    )
    .await
}

async fn rerank(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    run_provider_json_passthrough(gw, scope, ProviderKind::Rerank, uri.query(), headers, body).await
}

async fn audio_speech(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    run_provider_json_passthrough(
        gw,
        scope,
        ProviderKind::AudioTts,
        uri.query(),
        headers,
        body,
    )
    .await
}

async fn audio_transcriptions(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    req: Request,
) -> Response {
    let started = std::time::Instant::now();
    let kind = ProviderKind::AudioStt;
    let client = scope.0;
    let dialect = Dialect::OpenAiChat;
    let principal = match authenticate_billable(&gw, req.headers(), req.uri().query()) {
        Ok(p) => p,
        Err(err) => {
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested: "",
                upstream_model: "",
                started,
            };
            let err_kind = match err.status() {
                401 | 403 => "auth",
                429 => "rate_limit",
                _ => "quota",
            };
            log_provider_error(&gw, &meta, err.status(), err_kind, err.message());
            return err_json(dialect, err.status(), err.message());
        }
    };
    let (provider_channels, allowed_channel_ids) =
        match allowed_provider_channel_ids(&gw, kind, client, &principal, started) {
            Ok(v) => v,
            Err(res) => return res,
        };
    let content_type = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_default();
    if !content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        let msg = "audio/transcriptions requires multipart/form-data Content-Type";
        let meta = ProviderCallMeta {
            kind,
            client,
            channel_id: crate::channel::PROVIDER,
            provider_name: None,
            requested: "",
            upstream_model: "",
            started,
        };
        log_provider_error(&gw, &meta, 400, "bad_request", msg);
        return err_json(dialect, 400, msg);
    }
    let body = match axum::body::to_bytes(req.into_body(), MAX_AUDIO_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            let too_large = e.to_string().to_ascii_lowercase().contains("length");
            let status = if too_large { 413 } else { 400 };
            let msg = if too_large {
                format!(
                    "请求体过大（上限 {} MB）",
                    MAX_AUDIO_BODY_BYTES / 1024 / 1024
                )
            } else {
                format!("读取请求体失败：{e}")
            };
            let meta = ProviderCallMeta {
                kind,
                client,
                channel_id: crate::channel::PROVIDER,
                provider_name: None,
                requested: "",
                upstream_model: "",
                started,
            };
            log_provider_error(&gw, &meta, status, "bad_request", &msg);
            return err_json(dialect, status, &msg);
        }
    };
    let model_span = find_multipart_text_field_span(&body, &content_type, "model");
    let requested = model_span
        .and_then(|(s, e)| std::str::from_utf8(&body[s..e]).ok())
        .map(str::to_string)
        .unwrap_or_else(|| "whisper-1".to_string());
    let target = match resolve_provider_target(
        &gw,
        kind,
        client,
        &principal,
        &provider_channels,
        allowed_channel_ids,
        &requested,
        started,
    ) {
        Ok(t) => t,
        Err(res) => return res,
    };
    let body = rewrite_multipart_model_body(body, model_span, &requested, &target.upstream_model);
    let url = openai_endpoint_url(&target.base_url, kind.path_suffix());
    let http_client =
        crate::outbound::http_client_for_account(&format!("provider:{}", target.provider_id));
    let timeout = kind.timeout();
    let deadline = tokio::time::Instant::now() + timeout;
    let meta = ProviderCallMeta {
        kind,
        client,
        channel_id: &target.channel_id,
        provider_name: Some(&target.provider_name),
        requested: &requested,
        upstream_model: &target.upstream_model,
        started,
    };
    let resp = match tokio::time::timeout_at(
        deadline,
        http_client
            .post(&url)
            .bearer_auth(target.api_key.expose().trim())
            .header(axum::http::header::CONTENT_TYPE, content_type)
            .body(body)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let msg = format!(
                "{} upstream request failed ({}): {e}",
                kind.dialect(),
                target.provider_name
            );
            log_provider_error(&gw, &meta, 502, "upstream", &msg);
            return err_json(dialect, 502, &msg);
        }
        Err(_) => {
            let msg = format!(
                "{} upstream request timed out ({}) after {}s",
                kind.dialect(),
                target.provider_name,
                timeout.as_secs()
            );
            log_provider_error(&gw, &meta, 502, "upstream", &msg);
            return err_json(dialect, 502, &msg);
        }
    };
    finish_provider_response(&gw, &principal, &meta, deadline, resp, false).await
}

// ---------- 生视频（异步任务）----------

async fn video_generations(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    start_video(
        gw,
        scope.0,
        uri.query(),
        headers,
        body,
        media::VideoOp::Generate,
    )
    .await
}

async fn video_edits(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    start_video(
        gw,
        scope.0,
        uri.query(),
        headers,
        body,
        media::VideoOp::Edit,
    )
    .await
}

async fn video_extensions(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    start_video(
        gw,
        scope.0,
        uri.query(),
        headers,
        body,
        media::VideoOp::Extend,
    )
    .await
}

async fn start_video(
    gw: Shared,
    client: Option<&'static str>,
    query: Option<&str>,
    headers: HeaderMap,
    body: Bytes,
    op: media::VideoOp,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    let principal = match authenticate_billable(&gw, &headers, query) {
        Ok(p) => p,
        Err(err) => return err_json(dialect, err.status(), err.message()),
    };
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_json(dialect, 400, &format!("invalid JSON body: {e}")),
    };
    let req = match media::parse_video_request(op, &body) {
        Ok(r) => r,
        Err(m) => return err_json(dialect, 400, &m),
    };
    let reg = gw.registry();
    let resolved = reg.resolve(&req.model, Capability::Video);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(resolved.channel.id) {
            return err_json(
                dialect,
                403,
                &format!(
                    "sub-key is not allowed to access channel '{}'",
                    resolved.channel.id
                ),
            );
        }
    }
    let resolved_base = if req.model.trim().is_empty() && resolved.base_model.is_empty() {
        media::DEFAULT_VIDEO_MODEL.to_string()
    } else {
        resolved.base_model.clone()
    };
    let resolved_qualified = crate::channel::qualify(resolved.channel.id, &resolved_base);
    let model_label = if req.model.trim().is_empty() {
        resolved_qualified.clone()
    } else {
        req.model.clone()
    };
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_model(&resolved_qualified)
            && !(model_label.contains('/') && sk.allows_scoped_model(&model_label))
        {
            let msg = format!("sub-key is not allowed to access model '{model_label}'");
            log_dialect_rejection(&gw, client, "videos", &req.model, 403, "auth", &msg);
            return err_json(dialect, 403, &msg);
        }
    }
    let route = resolved.channel;
    let est_secs = req.duration.unwrap_or(5);
    let video_base = pricing::video_cost_micros(&model_label, est_secs, req.resolution.as_deref());

    let mut last: Option<UpstreamError> = None;
    let mut tried: Vec<String> = Vec::new();
    for _ in 0..MAX_ACCOUNT_ATTEMPTS {
        let started = std::time::Instant::now();
        let credential = match route.lane.acquire(&model_label).await {
            Ok(c) => c,
            Err(e) => return err_json(dialect, e.status, &last.unwrap_or(e).message),
        };
        let mut inflight_guard = InflightGuard::new(route.lane.as_ref(), &credential);
        if tried.contains(&credential.label) {
            break;
        }
        tried.push(credential.label.clone());
        let result = route.upstream.video_start(&credential, &req).await;
        inflight_guard.disarm();
        settle_media(
            &gw,
            route,
            &credential,
            &principal,
            client,
            &model_label,
            "videos",
            video_base,
            &result,
            started,
        );
        match result {
            Ok(job) => {
                if let Some(jobs) = &gw.media_jobs {
                    jobs.record(&media::MediaJob {
                        request_id: job.request_id.clone(),
                        channel: route.id.to_string(),
                        account: credential.label.clone(),
                        model: model_label.clone(),
                        op: op.as_str().to_string(),
                        status: "pending".into(),
                        video_url: None,
                        duration_secs: req.duration,
                        resolution: req.resolution.clone(),
                        created_ms: media::now_ms(),
                        updated_ms: media::now_ms(),
                    });
                }
                return Json(json!({
                    "request_id": job.request_id,
                    "status": "pending",
                    "model": model_label,
                    "channel": route.id,
                }))
                .into_response();
            }
            Err(e) if e.kind.blames_account() => last = Some(e),
            Err(e) => return err_json(dialect, e.status, &e.message),
        }
    }
    let e = last.expect("循环至少跑过一轮");
    err_json(dialect, e.status, &e.message)
}

/// `GET /v1/videos/{request_id}`：查状态。只做只读轮询，**不写账本**，避免高频状态轮询刷爆请求计数。
async fn video_status(
    State(gw): State<Shared>,
    axum::extract::Path(request_id): axum::extract::Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    if let Err(err) =
        authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers))
    {
        return err_json(dialect, err.status(), err.message());
    }
    let reg = gw.registry();
    let Some((route, credential, holds_slot)) = video_owner(&gw, &reg, &request_id).await else {
        return err_json(dialect, 404, "video request not found");
    };
    let _inflight_guard = holds_slot.then(|| InflightGuard::new(route.lane.as_ref(), &credential));
    let result = route.upstream.video_status(&credential, &request_id).await;
    match result {
        Ok(status) => {
            if let Some(jobs) = &gw.media_jobs {
                jobs.update_status(&request_id, &status);
            }
            Json(media::status_body(&request_id, &status)).into_response()
        }
        Err(e) => err_json(dialect, e.status, &e.message),
    }
}

/// `GET /v1/videos/{request_id}/content`：把成片字节代下载回来。
async fn video_content(
    State(gw): State<Shared>,
    axum::extract::Path(request_id): axum::extract::Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let dialect = Dialect::OpenAiChat;
    if let Err(err) =
        authenticate_principal(&gw, &headers, uri.query(), is_reverse_proxied(&headers))
    {
        return err_json(dialect, err.status(), err.message());
    }
    let reg = gw.registry();
    let Some((route, credential, holds_slot)) = video_owner(&gw, &reg, &request_id).await else {
        return err_json(dialect, 404, "video request not found");
    };
    let status = {
        let _inflight_guard =
            holds_slot.then(|| InflightGuard::new(route.lane.as_ref(), &credential));
        match route.upstream.video_status(&credential, &request_id).await {
            Ok(s) => s,
            Err(e) => return err_json(dialect, e.status, &e.message),
        }
    };
    if let Some(jobs) = &gw.media_jobs {
        jobs.update_status(&request_id, &status);
    }
    let Some(url) = status.video_url.as_deref().filter(|u| !u.is_empty()) else {
        return err_json(dialect, 409, &format!("video is {}", status.status));
    };
    match media::download(url).await {
        Ok((mime, bytes)) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", mime)
            .header(
                "content-disposition",
                format!("inline; filename=\"{request_id}.mp4\""),
            )
            .body(Body::from(bytes))
            .expect("静态响应头"),
        Err(e) => err_json(dialect, e.status, &e.message),
    }
}

/// 找到任务归属的通道与号。
///
/// 任务登记的通道要是已经删了，就在同一个平台的另一条通道上按号取凭证：按号取不看
/// 「这个号在不在这条通道里」，任务是号的，不是通道的。
async fn video_owner<'a>(
    gw: &Gateway,
    reg: &'a ChannelRegistry,
    request_id: &str,
) -> Option<(&'a Channel, Credential, bool)> {
    if let Some(job) = gw.media_jobs.as_ref().and_then(|j| j.get(request_id)) {
        let ch = reg.get(&job.channel)?;
        let credential = ch.lane.acquire_label(&job.account).await.ok()?;
        return Some((ch, credential, false));
    }
    let ch = reg
        .iter()
        .find(|c| !c.gate.models(Capability::Video).is_empty())?;
    let credential = ch.lane.acquire(media::DEFAULT_VIDEO_MODEL).await.ok()?;
    Some((ch, credential, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{UpstreamError, UpstreamKind};
    use crate::identity::DeviceIdentity;
    use crate::lane::{BoxFuture, Credential, StaticLane};
    use crate::normalized::{ChatRequest, Completion, FinishReason, ToolCall, Usage};
    use crate::upstream::DeltaSink;
    use std::sync::Mutex;

    /// 照本宣科的假后端：先吐脚本里的增量，再给定结局。顺带记下收到的请求。
    /// 出图按 `images` 里的脚本一张一个结局（用完了就一直是最后一个）。
    struct FakeUpstream {
        deltas: Vec<Delta>,
        result: Result<Completion, UpstreamError>,
        seen: Mutex<Vec<ChatRequest>>,
        images: Mutex<Vec<Result<GeneratedImage, UpstreamError>>>,
        seen_images: Mutex<Vec<ImageRequest>>,
    }

    impl FakeUpstream {
        fn chat(deltas: Vec<Delta>, result: Result<Completion, UpstreamError>) -> Self {
            Self {
                deltas,
                result,
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            }
        }

        fn drawing(script: Vec<Result<GeneratedImage, UpstreamError>>) -> Self {
            Self {
                images: Mutex::new(script),
                ..Self::chat(vec![], Ok(completion("", vec![])))
            }
        }
    }

    impl Upstream for FakeUpstream {
        fn stream<'a>(
            &'a self,
            _credential: &'a Credential,
            request: &'a ChatRequest,
            on_delta: DeltaSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(request.clone());
                for d in &self.deltas {
                    on_delta(d.clone());
                }
                self.result.clone()
            })
        }

        fn image<'a>(
            &'a self,
            _credential: &'a Credential,
            request: &'a ImageRequest,
        ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
            Box::pin(async move {
                self.seen_images.lock().unwrap().push(request.clone());
                let mut script = self.images.lock().unwrap();
                if script.len() > 1 {
                    script.remove(0)
                } else {
                    script.first().cloned().unwrap_or_else(|| {
                        Err(UpstreamError::new(UpstreamKind::Upstream, 502, "no script"))
                    })
                }
            })
        }
    }

    fn picture(b64: &str) -> GeneratedImage {
        GeneratedImage {
            b64: b64.into(),
            mime: "image/png".into(),
            size: Some((1536, 1024)),
            revised_prompt: None,
        }
    }

    /// 只会出图 / 出视频的假媒体后端，挂成一条「media」通道，考的是选路 + 视频任务的登记与回查。
    struct FakeMedia {
        polls: Mutex<u32>,
        seen_video: Mutex<Vec<crate::media::VideoRequest>>,
    }

    impl Upstream for FakeMedia {
        fn stream<'a>(
            &'a self,
            _c: &'a Credential,
            _r: &'a ChatRequest,
            _d: DeltaSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
            Box::pin(async {
                Err(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    "媒体后端不聊天",
                ))
            })
        }

        fn image<'a>(
            &'a self,
            _c: &'a Credential,
            request: &'a ImageRequest,
        ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
            Box::pin(async move {
                Ok(GeneratedImage {
                    b64: format!("img-for-{}", request.model),
                    mime: "image/png".into(),
                    size: None,
                    revised_prompt: None,
                })
            })
        }

        fn video_start<'a>(
            &'a self,
            _c: &'a Credential,
            request: &'a crate::media::VideoRequest,
        ) -> BoxFuture<'a, Result<crate::media::VideoJob, UpstreamError>> {
            Box::pin(async move {
                self.seen_video.lock().unwrap().push(request.clone());
                Ok(crate::media::VideoJob {
                    request_id: "vid_1".into(),
                })
            })
        }

        fn video_status<'a>(
            &'a self,
            _c: &'a Credential,
            request_id: &'a str,
        ) -> BoxFuture<'a, Result<crate::media::VideoStatus, UpstreamError>> {
            Box::pin(async move {
                if request_id != "vid_1" {
                    return Err(UpstreamError::new(UpstreamKind::Upstream, 404, "不认识"));
                }
                let mut n = self.polls.lock().unwrap();
                *n += 1;
                Ok(if *n < 2 {
                    crate::media::VideoStatus {
                        status: "pending".into(),
                        ..Default::default()
                    }
                } else {
                    crate::media::VideoStatus {
                        status: "done".into(),
                        video_url: Some("https://cdn.example/v.mp4".into()),
                        duration_secs: Some(6),
                        resolution: Some("480p".into()),
                        error: None,
                        raw: Some(
                            json!({ "status": "done", "video": { "url": "https://cdn.example/v.mp4" } }),
                        ),
                    }
                })
            })
        }
    }

    struct MediaGate {
        media: bool,
    }

    impl crate::channel::ChannelGate for MediaGate {
        fn ready(&self) -> bool {
            true
        }
        fn owns(&self, cap: Capability, m: &str) -> bool {
            match cap {
                Capability::Chat => m == "media-chat",
                Capability::Image => m == "media-image",
                Capability::Video => m.starts_with("media-video"),
            }
        }
        fn models(&self, cap: Capability) -> Vec<String> {
            match cap {
                Capability::Chat => vec!["media-chat".into()],
                Capability::Image => vec!["media-image".into()],
                Capability::Video => vec!["media-video-1.5".into()],
            }
        }
        fn media_ready(&self) -> bool {
            self.media
        }
    }

    async fn spawn_with_media(media_ready: bool) -> (String, Arc<FakeMedia>, Arc<MediaJobs>) {
        let cursor = Arc::new(FakeUpstream::drawing(vec![Ok(picture("cursor-img"))]));
        let lane: Arc<dyn Lane> = Arc::new(StaticLane::new(Credential {
            label: "cursor@x".into(),
            access_token: "tok".into(),
            identity: DeviceIdentity::derived("tok"),
        }));
        let media_lane: Arc<dyn Lane> = Arc::new(StaticLane::new(Credential {
            label: "media@x".into(),
            access_token: "mtok".into(),
            identity: DeviceIdentity::derived("mtok"),
        }));
        let media = Arc::new(FakeMedia {
            polls: Mutex::new(0),
            seen_video: Mutex::new(vec![]),
        });
        let jobs = Arc::new(MediaJobs::new(Arc::new(
            aetherhub_store::Db::open_in_memory().unwrap(),
        )));
        let gw = Arc::new(Gateway {
            channels: ChannelRegistry::new(crate::channel::cursor_channel(lane, cursor))
                .with(Channel {
                    id: "media",
                    platform: "media",
                    label: "Media",
                    vendor: "media",
                    prefixes: &["media/"],
                    lane: media_lane,
                    upstream: media.clone(),
                    gate: Arc::new(MediaGate { media: media_ready }),
                    passthrough: true,
                })
                .into(),
            api_key: None,
            keyring: Arc::default(),
            sub_keys: None,
            channel_store: None,
            ledger: None,
            media_jobs: Some(jobs.clone()),
            routes: Arc::default(),
            log: None,
            mesh: None,
            bound_port: None,
            public_url: Arc::default(),
            response_cache: Arc::default(),
            session_affinity: Arc::default(),
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        (format!("http://{addr}"), media, jobs)
    }

    #[tokio::test]
    async fn media_models_route_by_capability_and_media_gate() {
        // 裸名走用户默认通道（出厂 Cursor），不按模型名猜该不该去 media。
        let (base, _, _) = spawn_with_media(false).await;
        let body: Value = http()
            .post(format!("{base}/v1/images/generations"))
            .json(&json!({ "model": "media-image", "prompt": "cat" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["data"][0]["b64_json"], "cursor-img");

        // 要走 media 就写通道前缀。
        let (base, _, _) = spawn_with_media(true).await;
        let body: Value = http()
            .post(format!("{base}/v1/images/generations"))
            .json(&json!({ "model": "media/media-image", "prompt": "cat" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["data"][0]["b64_json"], "img-for-media-image");

        // /v1/models 把媒体模型也列出来。
        let models: Value = http()
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"media/media-video-1.5"));
        assert!(ids.contains(&"media/media-chat"));
        assert!(ids.contains(&"cursor/claude-opus-5"));
    }

    #[tokio::test]
    async fn video_jobs_are_registered_and_polled_on_the_creating_account() {
        let (base, media, jobs) = spawn_with_media(true).await;
        let res = http()
            .post(format!("{base}/v1/videos/generations"))
            .json(&json!({ "model": "media/media-video-1.5", "prompt": "waves", "seconds": 6, "size": "1792x1024" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["request_id"], "vid_1");
        assert_eq!(body["status"], "pending");
        assert_eq!(body["channel"], "media");
        {
            let seen = media.seen_video.lock().unwrap();
            assert_eq!(seen[0].duration, Some(6));
            assert_eq!(seen[0].aspect_ratio.as_deref(), Some("16:9"));
        }
        let job = jobs.get("vid_1").expect("登记了");
        assert_eq!(job.account, "media@x");
        assert_eq!(job.channel, "media");

        let first: Value = http()
            .get(format!("{base}/v1/videos/vid_1"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(first["status"], "pending");
        let second: Value = http()
            .get(format!("{base}/v1/videos/vid_1"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(second["status"], "done");
        assert_eq!(second["video"]["url"], "https://cdn.example/v.mp4");
        assert_eq!(second["request_id"], "vid_1");
        assert_eq!(jobs.get("vid_1").unwrap().status, "done");

        let missing = http()
            .get(format!("{base}/v1/videos/nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404, "登记簿里没有、上游也不认");

        let bad = http()
            .post(format!("{base}/v1/videos/edits"))
            .json(&json!({ "prompt": "x" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400, "编辑要有 video");
    }

    fn completion(text: &str, tools: Vec<ToolCall>) -> Completion {
        Completion {
            text: text.into(),
            thinking: String::new(),
            finish_reason: if tools.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            },
            tool_calls: tools,
            usage: Usage {
                input_tokens: 7,
                output_tokens: 3,
                ..Default::default()
            },
            usage_measured: true,
            routed_model: Some("routed".into()),
            ttft_ms: Some(1),
            turn_ms: 2,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        }
    }

    async fn spawn(upstream: FakeUpstream, api_key: Option<&str>) -> (String, Arc<FakeUpstream>) {
        spawn_with_ledger(upstream, api_key, None).await
    }

    async fn spawn_with_ledger(
        upstream: FakeUpstream,
        api_key: Option<&str>,
        ledger: Option<Arc<Ledger>>,
    ) -> (String, Arc<FakeUpstream>) {
        let upstream = Arc::new(upstream);
        let gw = Arc::new(Gateway {
            api_key: api_key.map(str::to_string),
            ledger,
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "test@x".into(),
                    access_token: "tok".into(),
                    identity: DeviceIdentity::derived("tok"),
                })),
                upstream.clone(),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        (format!("http://{addr}"), upstream)
    }

    #[tokio::test]
    async fn every_dialect_request_lands_in_the_ledger() {
        let ledger = Arc::new(Ledger::new(Arc::new(
            aetherhub_store::Db::open_in_memory().unwrap(),
        )));
        let (base, _) = spawn_with_ledger(
            FakeUpstream {
                deltas: vec![Delta::Text("hi".into())],
                result: Ok(completion("hi", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
            Some(ledger.clone()),
        )
        .await;
        // 非流式 + 流式各一次，账本里该有两行、模型名与方言都对。
        http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "claude-sonnet-5", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        let streamed = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        // 流式的账在流结束后才记：把 body 读完再看。
        let _ = streamed.text().await.unwrap();

        let s = ledger.summary(1, 0).unwrap();
        assert_eq!(s.today.calls, 2);
        assert_eq!(s.today.errors, 0);
        assert_eq!(s.today.input_tokens, 14, "两次各 7 个输入 token");
        assert_eq!(s.by_account[0].name, "test@x");
        assert_eq!(s.recent[0].model, "m");
        assert_eq!(s.recent[0].routed.as_deref(), Some("routed"));
        assert_eq!(s.recent[1].model, "claude-sonnet-5");

        // 失败也记，而且记的是失败。
        let (base, _) = spawn_with_ledger(
            FakeUpstream {
                deltas: vec![],
                result: Err(UpstreamError::new(UpstreamKind::Quota, 402, "dry")),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
            Some(ledger.clone()),
        )
        .await;
        http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({ "model": "m", "input": "x" }))
            .send()
            .await
            .unwrap();
        let s = ledger.summary(1, 0).unwrap();
        assert_eq!(s.today.calls, 3);
        assert_eq!(s.today.errors, 1);
        assert_eq!(s.recent[0].kind.as_deref(), Some("quota"));
        assert_eq!(s.recent[0].status, 402);
    }

    /// 测试客户端一律绕开代理。被测服务器就在 `127.0.0.1` 上，而 `--workspace` 下
    /// reqwest 的功能会被 tauri 那边的依赖并进来（含系统代理探测）——开着 Clash 这类
    /// 全局代理的机器上，请求会被绕去 `127.0.0.1:7897` 再回 502，整片 server 测试连着挂。
    fn http() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn responses_accepts_a_body_larger_than_axum_default_2mb() {
        let (base, up) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("ok", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        // Axum 默认 2 MB；超过就会在抽取阶段 413，假后端根本收不到。
        let pad = "x".repeat(2 * 1024 * 1024 + 8 * 1024);
        let res = http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({ "model": "m", "input": pad }))
            .send()
            .await
            .unwrap();
        let status = res.status();
        assert_ne!(status, 413, "超过 2 MB 不该再被 DefaultBodyLimit 挡下");
        assert_eq!(status, 200, "{}", res.text().await.unwrap_or_default());
        assert_eq!(up.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn images_generations_draws_n_pictures_one_call_each_and_reports_the_ignored_size() {
        let ledger = Arc::new(Ledger::new(Arc::new(
            aetherhub_store::Db::open_in_memory().unwrap(),
        )));
        let (base, up) = spawn_with_ledger(
            FakeUpstream::drawing(vec![Ok(picture("AAAA")), Ok(picture("BBBB"))]),
            Some("k"),
            Some(ledger.clone()),
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth("k")
            .json(&json!({ "model": "nano-banana-2", "prompt": "a red panda", "n": 2, "size": "1024x1024" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.headers().get("x-nexus-size-ignored").unwrap(),
            "1024x1024",
            "客户要的规格给不了，要说出来而不是回显"
        );
        assert!(res.headers().get("x-nexus-partial").is_none());
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["data"][0]["b64_json"], "AAAA");
        assert_eq!(body["data"][1]["b64_json"], "BBBB");
        assert!(body["created"].as_u64().is_some());

        let seen = up.seen_images.lock().unwrap();
        assert_eq!(seen.len(), 2, "协议一次一张，两张就是两次调用");
        assert_eq!(seen[0].prompt, "a red panda");
        assert_eq!(seen[0].model, "nano-banana-2");
        drop(seen);

        let s = ledger.summary(1, 0).unwrap();
        assert_eq!(s.today.calls, 2, "每张各记一笔");
        assert_eq!(s.recent[0].model, "nano-banana-2");
    }

    #[tokio::test]
    async fn images_generations_keeps_what_it_got_when_a_later_picture_fails() {
        let (base, _) = spawn(
            FakeUpstream::drawing(vec![
                Ok(picture("AAAA")),
                Err(UpstreamError::new(
                    UpstreamKind::RateLimit,
                    429,
                    "slow down",
                )),
            ]),
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/images/generations"))
            .json(&json!({ "prompt": "x", "n": 3 }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "已经出来的图不作废");
        assert_eq!(res.headers().get("x-nexus-partial").unwrap(), "1/3");
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn images_generations_maps_refusals_auth_and_bad_bodies_to_openai_errors() {
        // 一张都没出：上游的错误原样成为响应，状态码跟着走。
        let (base, _) = spawn(
            FakeUpstream::drawing(vec![Err(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                403,
                "这个 Cursor 账号没有生图权限",
            ))]),
            Some("k"),
        )
        .await;
        let res = http()
            .post(format!("{base}/openai/v1/images/generations"))
            .bearer_auth("k")
            .json(&json!({ "prompt": "x" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("生图权限"));

        // 口令不对 401；没有 prompt 400；url 回法 400 —— 都是 OpenAI 形状的错误体。
        let res = http()
            .post(format!("{base}/v1/images/generations"))
            .json(&json!({ "prompt": "x" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        let res = http()
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth("k")
            .json(&json!({ "model": "m" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let res = http()
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth("k")
            .json(&json!({ "prompt": "x", "response_format": "url" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("b64_json"));
    }

    #[tokio::test]
    async fn openai_non_stream_round_trip() {
        let (base, up) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("hi there", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "claude-sonnet-5", "messages": [{ "role": "user", "content": "hello" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["choices"][0]["message"]["content"], "hi there");
        assert_eq!(body["usage"]["prompt_tokens"], 7);
        let seen = up.seen.lock().unwrap();
        assert_eq!(seen[0].model, "claude-sonnet-5");
        assert_eq!(seen[0].messages[0].text, "hello");
    }

    #[tokio::test]
    async fn anthropic_stream_emits_the_full_event_sequence_over_sse() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![
                    Delta::Thinking("mm".into()),
                    Delta::Text("Hel".into()),
                    Delta::Text("lo".into()),
                ],
                result: Ok(completion("Hello", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 10,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "text/event-stream");
        let text = res.text().await.unwrap();
        assert!(text.starts_with(": keepalive\n"), "首字节前先保活");
        let order: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("event: "))
            .collect();
        assert_eq!(order.first(), Some(&"message_start"));
        assert_eq!(order.last(), Some(&"message_stop"));
        assert!(order.contains(&"content_block_delta"));
        assert!(text.contains(r#""thinking_delta""#));
        assert!(text.contains(r#""text":"Hel""#));
        assert!(text.contains(r#""stop_reason":"end_turn""#));
    }

    #[tokio::test]
    async fn openai_stream_ends_with_done_and_carries_tool_calls() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: r#"{"p":"a"}"#.into(),
        };
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("", vec![call])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/openai/v1/chat/completions"))
            .json(&json!({ "model": "m", "stream": true,
                           "messages": [{ "role": "user", "content": "x" }],
                           "tools": [{ "type": "function", "function": { "name": "read", "parameters": {} } }] }))
            .send()
            .await
            .unwrap();
        let text = res.text().await.unwrap();
        assert!(text.trim_end().ends_with("data: [DONE]"));
        let chunks: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|d| *d != "[DONE]")
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        let with_calls = chunks
            .iter()
            .find(|c| !c["choices"][0]["delta"]["tool_calls"].is_null())
            .expect("有一帧带 tool_calls");
        let tc = &with_calls["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["index"], 0);
        assert_eq!(tc["id"], "c1");
        assert_eq!(tc["function"]["name"], "read");
        assert_eq!(tc["function"]["arguments"], r#"{"p":"a"}"#);
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "tool_calls"
        );
    }

    #[tokio::test]
    async fn responses_non_stream_round_trip_handles_heterogeneous_input() {
        let (base, up) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("done reading", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({
                "model": "gpt-5-codex",
                "instructions": "be terse",
                "input": [
                    { "role": "user", "content": "read a.txt" },
                    { "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a.txt\"}" },
                    { "type": "function_call_output", "call_id": "call_1", "output": "file body" },
                ],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["object"], "response");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["output"][0]["type"], "message");
        assert_eq!(body["output"][0]["content"][0]["text"], "done reading");
        assert_eq!(
            body["usage"]["output_tokens_details"]["reasoning_tokens"],
            0
        );
        let seen = up.seen.lock().unwrap();
        assert_eq!(seen[0].messages[0].role, crate::normalized::Role::System);
        assert_eq!(seen[0].messages[1].text, "read a.txt");
        assert_eq!(seen[0].messages[2].tool_calls[0].name, "read");
        assert_eq!(seen[0].messages[3].tool_results[0].text, "file body");
    }

    #[tokio::test]
    async fn responses_stream_emits_output_item_lifecycle_and_completes() {
        let call = ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: r#"{"p":"a"}"#.into(),
        };
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![Delta::Thinking("mm".into()), Delta::Text("Hi".into())],
                result: Ok(completion("Hi", vec![call])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/openai/v1/responses"))
            .json(&json!({ "model": "m", "stream": true, "input": "x",
                           "tools": [{ "type": "function", "name": "read", "parameters": {} }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "text/event-stream");
        let text = res.text().await.unwrap();
        assert!(text.starts_with(": keepalive\n"), "首字节前先保活");
        let order: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("event: "))
            .collect();
        assert_eq!(order.first(), Some(&"response.created"));
        assert_eq!(order.last(), Some(&"response.completed"));
        assert!(order.contains(&"response.output_text.delta"));
        assert!(order.contains(&"response.function_call_arguments.done"));
        // response.completed 的 output 必须原样复用流式已经发出的 item，条数要对得上：
        // 一段思考 + 一段正文 + 一个工具调用。
        let data_lines: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect();
        let completed: Value = data_lines
            .iter()
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .find(|v| v["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["output"].as_array().unwrap().len(), 3);
        assert_eq!(completed["response"]["output"][2]["type"], "function_call");
        assert_eq!(completed["response"]["output"][2]["call_id"], "call_1");
    }

    /// Codex Desktop 的 code-mode 全程：`exec` 按 `type:"custom"` 声明在 additional_tools 的
    /// namespace 壳里，上游按 `{ input }` 壳回参数，客户端必须拿到 `custom_tool_call`。
    /// 回成 `function_call` 的话 Codex 对不上载荷类型，整次调用不记结果，模型只看到
    /// 「aborted」——2026-09-04 本地网关上 exec 无限重试就是这个。
    #[tokio::test]
    async fn responses_codex_exec_grammar_tool_comes_back_as_a_custom_tool_call() {
        let js = "await tools.exec_command({ cmd: \"ls\" });";
        let exec = ToolCall {
            id: "call_exec".into(),
            name: "exec".into(),
            arguments: json!({ "input": js }).to_string(),
        };
        let spawn_agent = ToolCall {
            id: "call_spawn".into(),
            name: "spawn_agent".into(),
            arguments: r#"{"task":"t"}"#.into(),
        };
        let (base, upstream) = spawn(
            FakeUpstream::chat(vec![], Ok(completion("", vec![exec, spawn_agent]))),
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({
                "model": "m", "stream": true, "tools": [],
                "input": [
                    { "role": "user", "content": [{ "type": "input_text", "text": "list files" }] },
                    { "type": "additional_tools", "tools": [
                        { "type": "namespace", "name": "functions", "tools": [
                            { "type": "custom", "name": "exec", "description": "Run JS.",
                              "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.*/" } },
                        ]},
                        { "type": "namespace", "name": "collaboration", "tools": [
                            { "type": "function", "name": "spawn_agent", "parameters": { "type": "object" } },
                        ]},
                    ]},
                ],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        // 上游只认 JSON Schema：exec 到它那里是 { input: string } 的函数，名字不变。
        {
            let seen = upstream.seen.lock().unwrap();
            let exec_def = seen[0].tools.iter().find(|t| t.name == "exec").unwrap();
            assert!(exec_def.grammar);
            assert_eq!(exec_def.parameters["properties"]["input"]["type"], "string");
        }

        let text = res.text().await.unwrap();
        let order: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("event: "))
            .collect();
        assert!(order.contains(&"response.custom_tool_call_input.delta"));
        assert!(order.contains(&"response.custom_tool_call_input.done"));
        assert!(order.contains(&"response.function_call_arguments.done"));
        let items: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .filter(|v| v["type"] == "response.output_item.done")
            .map(|v| v["item"].clone())
            .collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "custom_tool_call");
        assert_eq!(items[0]["name"], "exec");
        assert_eq!(items[0]["call_id"], "call_exec");
        assert_eq!(
            items[0]["input"], js,
            "拆掉 {{input}} 壳，客户端拿到的是裸 JS"
        );
        assert!(items[0].get("namespace").is_none(), "默认命名空间不带字段");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["name"], "spawn_agent");
        assert_eq!(
            items[1]["namespace"], "collaboration",
            "非默认命名空间原样带回，Codex 靠它找 handler"
        );
        let completed: Value = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .find(|v| v["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["output"], json!(items));
    }

    #[tokio::test]
    async fn responses_rejects_previous_response_id_without_history() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("ok", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({ "model": "m", "previous_response_id": "resp_1", "input": "hi again" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("store: false"));
    }

    #[tokio::test]
    async fn upstream_error_before_stream_is_a_proper_http_status() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Err(UpstreamError::new(
                    UpstreamKind::Quota,
                    402,
                    "credits used up",
                )),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "max_tokens": 5, "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 402);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"]["type"], "billing_error");
        assert_eq!(body["error"]["message"], "credits used up");
    }

    /// 没有的接口、方法不对，回的也是方言形状的错误 JSON：空 body 的 404 / 405 在 SDK 里
    /// 只剩一句「Unknown error」。
    #[tokio::test]
    async fn unknown_routes_and_wrong_methods_answer_in_the_dialects_error_shape() {
        let (base, _) = spawn(
            failing(UpstreamError::new(UpstreamKind::Upstream, 502, "unused")),
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/responses/compact"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("/v1/responses/compact"));

        let res = http()
            .post(format!("{base}/v1/messages/batches"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["type"], "error", "Anthropic 的错误形状");
        assert_eq!(body["error"]["type"], "not_found_error");

        let res = http()
            .get(format!("{base}/v1/chat/completions"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 405);
        assert!(res.headers().contains_key("allow"));
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"].as_str().unwrap().contains("GET"));

        let list: Value = http()
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list["has_more"], false);
        assert_eq!(list["first_id"], list["data"][0]["id"]);
    }

    /// 401 只留给网关自己的口令检查。上游不认网关的号是 502：Claude Code 看见 401 会让人 /login，
    /// 游乐场会以为本地网关换了口令。
    #[tokio::test]
    async fn an_upstream_sign_in_failure_is_a_502_not_the_clients_401() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Err(UpstreamError::new(UpstreamKind::Auth, 401, "token dead")),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "max_tokens": 5, "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 502);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"]["type"], "api_error");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("网关这边的号登录失效（上游 401）："),
            "{message}"
        );
        assert!(message.ends_with("token dead"), "{message}");

        // 通道自己已经说了「失效」就不再叠一层；OpenAI 方言同样不回 invalid_api_key。
        let (base, _) = spawn(
            failing(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                "Kiro 登录失效：expired",
            )),
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 502);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"]["message"], "Kiro 登录失效：expired");
        assert_ne!(body["error"]["code"], "invalid_api_key");
    }

    #[tokio::test]
    async fn a_quiet_upstream_keeps_the_stream_alive_with_bare_comment_lines() {
        use futures_util::StreamExt;
        let (tx, rx) = mpsc::unbounded_channel();
        let stream = with_keepalive(rx, std::time::Duration::from_millis(40));
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let _ = tx.send(Ok(Bytes::from(SseFrame::data("{\"x\":1}").to_wire())));
            // tx 在这里 drop：流跟着结束，不再补注释。
        });
        let parts: Vec<Bytes> = stream.map(|r| r.unwrap()).collect().await;
        let text = String::from_utf8(parts.concat()).unwrap();
        assert!(
            text.starts_with(": keepalive\n"),
            "安静的时候补了注释：{text:?}"
        );
        assert!(
            text.ends_with("data: {\"x\":1}\n\n"),
            "事件原样跟在后面：{text:?}"
        );
        assert!(
            !text.contains(": keepalive\n\n"),
            "注释后面不跟空行，openai-go 那类解析器不会派发出一个空事件"
        );
    }

    #[tokio::test]
    async fn web_pages_cannot_reach_the_cursor_routes_but_cursor_can() {
        let (base, _) = spawn(
            failing(UpstreamError::new(UpstreamKind::Auth, 401, "x")),
            None,
        )
        .await;
        // 这些请求都在门口就被处理掉，不会摸到 api2.cursor.sh。
        let url = format!("{base}/cursor/route/aiserver.v1.AiService/GetDefaultModel");
        let preflight = |origin: &'static str| {
            http()
                .request(reqwest::Method::OPTIONS, &url)
                .header("origin", origin)
                .header("access-control-request-method", "POST")
                .header(
                    "access-control-request-headers",
                    "authorization, x-ghost-mode, traceparent",
                )
        };

        let res = preflight("https://evil.example").send().await.unwrap();
        assert_eq!(res.status(), 403, "陌生网页的预检");
        let res = http()
            .post(&url)
            .header("origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "陌生网页的正式请求");
        let res = http()
            .post(&url)
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "没带 Origin 但浏览器标了跨站");

        let res = preflight("vscode-file://vscode-app").send().await.unwrap();
        assert_eq!(res.status(), 204);
        assert_eq!(
            res.headers()["access-control-allow-origin"],
            "vscode-file://vscode-app"
        );
        assert_eq!(
            res.headers()["access-control-allow-headers"],
            "authorization, x-ghost-mode, traceparent",
            "Cursor 的自定义头随版本变，预检按浏览器报的清单放行"
        );
    }

    fn failing(result: UpstreamError) -> FakeUpstream {
        FakeUpstream {
            deltas: vec![],
            result: Err(result),
            seen: Mutex::new(vec![]),
            images: Mutex::new(vec![]),
            seen_images: Mutex::new(vec![]),
        }
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[tokio::test]
    async fn a_stream_that_is_rate_limited_before_any_output_gets_a_real_429_with_retry_after() {
        let soon = UpstreamError::new(UpstreamKind::RateLimit, 429, "slow down")
            .with_reset_at_ms(now_ms() + 20_000);
        let (base, _) = spawn(failing(soon), None).await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            429,
            "官方 API 也是在流开始前回 429，客户端据此退避"
        );
        let after: u64 = res.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((15..=21).contains(&after), "{after}");
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"]["type"], "rate_limit_error");
    }

    #[tokio::test]
    async fn a_context_overflow_before_any_output_is_a_400_claude_code_recognises() {
        let overflow = UpstreamError::new(UpstreamKind::BadRequest, 400, "Input is too long.");
        let (base, _) = spawn(failing(overflow), None).await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("prompt is too long"));
    }

    #[tokio::test]
    async fn long_waits_and_configuration_problems_stay_in_the_stream() {
        // 几小时后才恢复的限流：直接在流里说，别让客户端对着 Retry-After 干等。
        let later = UpstreamError::new(UpstreamKind::RateLimit, 429, "window used up")
            .with_reset_at_ms(now_ms() + 3 * 3_600_000);
        let (base, _) = spawn(failing(later), None).await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "stream": true,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let text = res.text().await.unwrap();
        assert!(text.contains("window used up"), "{text}");
        assert!(text.contains(r#""code":"rate_limit_exceeded""#), "{text}");
        assert!(text.trim_end().ends_with("data: [DONE]"));

        // 号池空 / 通道停用这类配置问题：回 5xx 只会招来客户端的自动重试。
        let empty = UpstreamError::new(UpstreamKind::Upstream, 503, "号池是空的");
        let (base, _) = spawn(failing(empty), None).await;
        let res = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let text = res.text().await.unwrap();
        assert!(text.contains("号池是空的"));
        assert!(text.contains("message_stop"));
    }

    #[tokio::test]
    async fn codex_gets_context_overflow_in_the_stream_where_it_looks_for_it() {
        let overflow = UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            "Your input exceeds the context window of this model.",
        );
        let (base, _) = spawn(failing(overflow), None).await;
        let res = http()
            .post(format!("{base}/v1/responses"))
            .json(&json!({ "model": "m", "stream": true, "input": "x" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            200,
            "Codex 只在 response.failed 里认 context_length_exceeded"
        );
        let text = res.text().await.unwrap();
        assert!(text.contains("response.failed"), "{text}");
        assert!(
            text.contains(r#""code":"context_length_exceeded""#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn upstream_error_mid_stream_is_reported_in_band_and_terminated() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![Delta::Text("part".into())],
                result: Err(UpstreamError::new(
                    UpstreamKind::RateLimit,
                    429,
                    "slow down",
                )),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "stream": true, "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "头已经出去了，只能在流里说");
        let text = res.text().await.unwrap();
        assert!(text.contains("slow down"));
        assert!(
            !text.contains("[网关错误]"),
            "错误不混进 assistant 正文污染多轮历史"
        );
        assert!(text.contains(r#""type":"error""#));
        assert!(text.trim_end().ends_with("data: [DONE]"));
    }

    #[tokio::test]
    async fn api_key_is_enforced_when_configured() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("ok", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            Some("local-secret"),
        )
        .await;
        let body = json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] });
        let unauth = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), 401);
        let bearer = http()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("local-secret")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(bearer.status(), 200);
        let xkey = http()
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "local-secret")
            .json(&json!({ "model": "m", "max_tokens": 5, "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(xkey.status(), 200);
    }

    #[tokio::test]
    async fn bad_requests_get_400_in_the_dialects_shape() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("ok", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        let not_json = http()
            .post(format!("{base}/v1/chat/completions"))
            .header("content-type", "application/json")
            .body("{nope")
            .send()
            .await
            .unwrap();
        assert_eq!(not_json.status(), 400);
        let empty = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status(), 400);
        let body: Value = empty.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["message"], "messages required");
    }

    #[tokio::test]
    async fn aliases_models_and_count_tokens_work() {
        let (base, _) = spawn(
            FakeUpstream {
                deltas: vec![],
                result: Ok(completion("ok", vec![])),
                seen: Mutex::new(vec![]),
                images: Mutex::new(vec![]),
                seen_images: Mutex::new(vec![]),
            },
            None,
        )
        .await;
        for path in [
            "/v1/models",
            "/openai/v1/models",
            "/anthropic/v1/models",
            "/v1/v1/models",
        ] {
            let res = http().get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 200, "{path}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["object"], "list");
            assert!(body["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "cursor/auto"));
            assert!(
                body["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|m| m["id"].as_str().is_some_and(|id| id.contains('/'))),
                "目录只报 通道/模型，不列裸名"
            );
            let codex = body["models"].as_array().expect("Codex 要顶层 models");
            assert_eq!(codex.len(), body["data"].as_array().unwrap().len());
            assert!(codex.iter().any(|m| m["slug"] == "cursor/auto"));
            assert!(codex.iter().all(|m| {
                let levels = m["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|x| x["effort"].as_str())
                    .collect::<Vec<_>>();
                m["visibility"] == "list"
                    && m["shell_type"] == "unified_exec"
                    && m["truncation_policy"]["mode"] == "tokens"
                    && m["apply_patch_tool_type"] == "freeform"
                    && levels == ["low", "medium", "high", "xhigh"]
            }));
        }
        let res = http()
            .post(format!("{base}/v1/messages/count_tokens"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "hello world again" }] }))
            .send()
            .await
            .unwrap();
        let body: Value = res.json().await.unwrap();
        assert!(body["input_tokens"].as_u64().unwrap() >= 1);
        assert_eq!(
            http()
                .get(format!("{base}/healthz"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
    }

    // ---------- 请求内换号 ----------

    /// 按顺序发号的假 lane，记下每次回报。发完了就说没号。
    struct BareModelGate;

    impl crate::channel::ChannelGate for BareModelGate {
        fn ready(&self) -> bool {
            true
        }
        fn owns(&self, cap: Capability, model: &str) -> bool {
            cap == Capability::Chat && model.eq_ignore_ascii_case("m")
        }
        fn models(&self, cap: Capability) -> Vec<String> {
            if cap == Capability::Chat {
                vec!["m".to_string()]
            } else {
                Vec::new()
            }
        }
        fn claims_bare(&self, model: &str) -> bool {
            self.owns(Capability::Chat, model)
        }
    }

    struct ScriptedLane {
        queue: Mutex<Vec<&'static str>>,
        reports: Mutex<Vec<(String, &'static str)>>,
    }

    impl ScriptedLane {
        fn new(labels: &[&'static str]) -> Self {
            Self {
                queue: Mutex::new(labels.to_vec()),
                reports: Mutex::new(vec![]),
            }
        }
    }

    impl Lane for ScriptedLane {
        fn acquire<'a>(
            &'a self,
            _model: &'a str,
        ) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
            Box::pin(async move {
                let mut q = self.queue.lock().unwrap();
                if q.is_empty() {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        503,
                        "没有可用的账号",
                    ));
                }
                let label = q.remove(0);
                Ok(Credential {
                    label: label.into(),
                    access_token: "tok".into(),
                    identity: DeviceIdentity::derived(label),
                })
            })
        }

        fn report(&self, credential: &Credential, _model: &str, outcome: Outcome<'_>) {
            let tag = match outcome {
                Outcome::Ok(_) => "ok",
                Outcome::Err(e) => e.kind.as_str(),
            };
            self.reports
                .lock()
                .unwrap()
                .push((credential.label.clone(), tag));
        }
    }

    /// 一个号的脚本：先吐的增量 + 结局。
    type Script = (Vec<Delta>, Result<Completion, UpstreamError>);

    /// 看号回话的假后端：每个号一段脚本，并记下被哪些号调过。
    struct PerAccountUpstream {
        scripts: std::collections::HashMap<&'static str, Script>,
        seen: Mutex<Vec<String>>,
    }

    impl Upstream for PerAccountUpstream {
        fn stream<'a>(
            &'a self,
            credential: &'a Credential,
            _request: &'a ChatRequest,
            on_delta: DeltaSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(credential.label.clone());
                let (deltas, result) = self
                    .scripts
                    .get(credential.label.as_str())
                    .expect("脚本里没有这个号");
                for d in deltas {
                    on_delta(d.clone());
                }
                result.clone()
            })
        }
    }

    fn dead(kind: UpstreamKind, status: u16, msg: &str) -> Script {
        (vec![], Err(UpstreamError::new(kind, status, msg)))
    }

    /// 上游一个模型整个不出内容（Kiro 连续空回答）时，客户端要拿到官方的「过载」：HTTP 529 + `Retry-After`
    /// + `overloaded_error`。Claude Code 和各家 SDK 现成就按它退避，而不是当成网关坏了。
    /// 流式和非流式都一样：流式也在第一个字之前就用真实状态回，不先开一个 200 的流。
    #[tokio::test]
    async fn a_model_that_only_returns_empty_replies_surfaces_as_a_real_529_with_retry_after() {
        let overloaded = || {
            UpstreamError::new(UpstreamKind::Provider, 529, "Kiro 连续 5 次对 m 返回空回答")
                .with_reset_at_ms(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64
                        + 10_000,
                )
        };
        // 测试用的号队每个号只供一次请求，所以每种请求各给一个号。
        let (base, _, up) = spawn_relay(
            &["plain@x", "streamed@x", "spare@x"],
            vec![
                ("plain@x", (vec![], Err(overloaded()))),
                ("streamed@x", (vec![], Err(overloaded()))),
                ("spare@x", (vec![], Ok(completion("never", vec![])))),
            ],
        )
        .await;
        for stream in [false, true] {
            let res = http()
                .post(format!("{base}/v1/messages"))
                .json(&json!({ "model": "m", "max_tokens": 16, "stream": stream,
                               "messages": [{ "role": "user", "content": "x" }] }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 529, "stream={stream}");
            let wait: u64 = res.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!((1..=10).contains(&wait), "stream={stream} {wait}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["error"]["type"], "overloaded_error", "{body}");
        }
        // 过载不是号的错：不换号（换了也一样），备用的那个号一次都没被碰。
        assert_eq!(*up.seen.lock().unwrap(), ["plain@x", "streamed@x"]);
    }

    async fn spawn_relay(
        labels: &[&'static str],
        scripts: Vec<(&'static str, Script)>,
    ) -> (String, Arc<ScriptedLane>, Arc<PerAccountUpstream>) {
        let lane = Arc::new(ScriptedLane::new(labels));
        let upstream = Arc::new(PerAccountUpstream {
            scripts: scripts.into_iter().collect(),
            seen: Mutex::new(vec![]),
        });
        let gw = Arc::new(Gateway::single(lane.clone(), upstream.clone()));
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        (format!("http://{addr}"), lane, upstream)
    }

    #[tokio::test]
    async fn bare_models_fall_back_over_tombstoned_cursor_while_explicit_cursor_and_unclaimed_models_503(
    ) {
        let cursor_lane = Arc::new(ScriptedLane::new(&["cursor@x"]));
        let cursor_upstream = Arc::new(PerAccountUpstream {
            scripts: [(
                "cursor@x",
                (
                    vec![Delta::Text("cursor".into())],
                    Ok(completion("cursor", vec![])),
                ),
            )]
            .into_iter()
            .collect(),
            seen: Mutex::new(vec![]),
        });
        let provider_lane = Arc::new(ScriptedLane::new(&["provider@x", "provider@x"]));
        let provider_upstream = Arc::new(PerAccountUpstream {
            scripts: [(
                "provider@x",
                (
                    vec![Delta::Text("PONG".into())],
                    Ok(completion("PONG", vec![])),
                ),
            )]
            .into_iter()
            .collect(),
            seen: Mutex::new(vec![]),
        });
        let provider = Channel {
            id: crate::channel::PROVIDER,
            platform: crate::channel::PROVIDER,
            label: "供应商",
            vendor: "provider",
            prefixes: &["provider/"],
            lane: provider_lane.clone(),
            upstream: provider_upstream.clone(),
            gate: Arc::new(BareModelGate),
            passthrough: false,
        };
        let gw = Arc::new(Gateway {
            channels: ChannelRegistry::new(crate::channel::unavailable_cursor_channel(
                cursor_lane.clone(),
                cursor_upstream.clone(),
                None,
            ))
            .with(provider)
            .into(),
            api_key: None,
            keyring: Arc::default(),
            sub_keys: None,
            channel_store: None,
            ledger: None,
            media_jobs: None,
            routes: Arc::default(),
            log: None,
            mesh: None,
            bound_port: None,
            public_url: Arc::default(),
            response_cache: Arc::default(),
            session_affinity: Arc::default(),
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 显式写 `cursor/m` 或没人认领的裸名 `unclaimed`：仍撞 503 墓碑，不产生任何取号副作用。
        let response = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "cursor/m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);

        let response = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(
                &json!({ "model": "unclaimed", "messages": [{ "role": "user", "content": "x" }] }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);

        let response = http()
            .post(format!("{base}/v1/messages"))
            .json(
                &json!({ "model": "cursor/m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "x" }] }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "SSE 先建流，再在协议内回 503");
        let stream = response.text().await.unwrap();
        assert!(stream.contains(r#""code":503"#), "{stream}");
        assert!(stream.contains("message_stop"), "{stream}");

        assert_eq!(*cursor_lane.queue.lock().unwrap(), ["cursor@x"]);
        assert!(cursor_lane.reports.lock().unwrap().is_empty());
        assert!(cursor_upstream.seen.lock().unwrap().is_empty());
        assert!(provider_upstream.seen.lock().unwrap().is_empty());

        // 裸名 `m` 被就绪的 provider 认领：智能跨过已停用的默认 cursor 通道，直接由 provider 服务！
        let bare_ok = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(bare_ok.status(), 200);
        let bare_body: Value = bare_ok.json().await.unwrap();
        assert_eq!(bare_body["choices"][0]["message"]["content"], "PONG");

        // 显式 provider 前缀同样放行。
        let response = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(
                &json!({ "model": "provider/m", "messages": [{ "role": "user", "content": "x" }] }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(provider_lane.reports.lock().unwrap().len(), 2);
        assert_eq!(*cursor_lane.queue.lock().unwrap(), ["cursor@x"]);
        assert!(cursor_upstream.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dead_account_is_relayed_past_before_the_first_byte_in_both_modes() {
        // 真机 2026-09-04：号池 33 个号，当前号欠费，客户端连吃四个 429 才轮到一个能用的。
        // 号池的意义就是把这种事吞掉：怪号的错误在首字节之前换号重来，客户端只看到成功。
        let (base, lane, up) = spawn_relay(
            &["unpaid@x", "closed@x", "live@x"],
            vec![
                (
                    "unpaid@x",
                    dead(
                        UpstreamKind::Quota,
                        402,
                        "ERROR_RATE_LIMITED: You have an unpaid invoice",
                    ),
                ),
                (
                    "closed@x",
                    dead(UpstreamKind::Auth, 401, "ERROR_ACCOUNT_CLOSED"),
                ),
                (
                    "live@x",
                    (
                        vec![Delta::Text("PONG".into())],
                        Ok(completion("PONG", vec![])),
                    ),
                ),
            ],
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "claude-sonnet-5", "messages": [{ "role": "user", "content": "ping" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "PONG");
        assert_eq!(*up.seen.lock().unwrap(), ["unpaid@x", "closed@x", "live@x"]);
        // 每个号的结局都回报给了 lane（它据此标耗尽），也就是每一次尝试都收了尾。
        assert_eq!(
            *lane.reports.lock().unwrap(),
            [
                ("unpaid@x".to_string(), "quota"),
                ("closed@x".to_string(), "auth"),
                ("live@x".to_string(), "ok"),
            ]
        );

        // 流式同理：换号发生在保活注释之后、首个内容帧之前，客户端看到的是一段干净的流。
        let (base, _, up) = spawn_relay(
            &["unpaid@x", "live@x"],
            vec![
                (
                    "unpaid@x",
                    dead(
                        UpstreamKind::RateLimit,
                        429,
                        "ERROR_RATE_LIMITED_CHANGEABLE",
                    ),
                ),
                (
                    "live@x",
                    (
                        vec![Delta::Text("PONG".into())],
                        Ok(completion("PONG", vec![])),
                    ),
                ),
            ],
        )
        .await;
        let text = http()
            .post(format!("{base}/v1/messages"))
            .json(&json!({ "model": "m", "stream": true, "max_tokens": 5,
                           "messages": [{ "role": "user", "content": "ping" }] }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(*up.seen.lock().unwrap(), ["unpaid@x", "live@x"]);
        assert!(text.contains("PONG"), "{text}");
        assert!(
            !text.contains("event: error"),
            "换号成功后不该有错误帧：{text}"
        );
        assert!(text.contains("message_stop"), "{text}");
    }

    #[tokio::test]
    async fn relay_stops_where_switching_accounts_cannot_help() {
        // 供应商在抖：每个号都会撞上同一条，换号只是白烧号。原样回 429，只打了一个号。
        let (base, _, up) = spawn_relay(
            &["a@x", "b@x"],
            vec![
                (
                    "a@x",
                    dead(
                        UpstreamKind::Provider,
                        429,
                        "ERROR_PROVIDER_ERROR: provider down",
                    ),
                ),
                ("b@x", (vec![], Ok(completion("never", vec![])))),
            ],
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 429);
        assert_eq!(*up.seen.lock().unwrap(), ["a@x"]);

        // 已经吐过增量再失败：客户端手里有半段回答，换号重来会拼出两段。不换，如实报错。
        let (base, _, up) = spawn_relay(
            &["a@x", "b@x"],
            vec![
                (
                    "a@x",
                    (
                        vec![Delta::Text("half".into())],
                        Err(UpstreamError::new(
                            UpstreamKind::Quota,
                            402,
                            "dry mid-stream",
                        )),
                    ),
                ),
                ("b@x", (vec![], Ok(completion("never", vec![])))),
            ],
        )
        .await;
        let text = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "stream": true, "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(*up.seen.lock().unwrap(), ["a@x"]);
        assert!(text.contains("half"), "{text}");
        assert!(text.contains("dry mid-stream"), "{text}");

        // 试满上限还是不行：回最后一个号的错误，而不是继续把号池烧完。
        let (base, _, up) = spawn_relay(
            &["a@x", "b@x", "c@x", "d@x", "e@x"],
            vec![
                ("a@x", dead(UpstreamKind::Quota, 402, "a dry")),
                ("b@x", dead(UpstreamKind::Quota, 402, "b dry")),
                ("c@x", dead(UpstreamKind::Auth, 401, "c closed")),
                ("d@x", dead(UpstreamKind::RateLimit, 429, "d limited")),
                ("e@x", (vec![], Ok(completion("never", vec![])))),
            ],
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 429);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"]["message"], "d limited");
        assert_eq!(up.seen.lock().unwrap().len(), MAX_ACCOUNT_ATTEMPTS);

        // 换号途中 lane 也没号了：回上游最后那条错误——它才说明发生了什么，状态码客户端也认得。
        let (base, _, _) = spawn_relay(
            &["a@x"],
            vec![(
                "a@x",
                dead(
                    UpstreamKind::Quota,
                    402,
                    "ERROR_RATE_LIMITED: You have an unpaid invoice",
                ),
            )],
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 402);
        let body: Value = res.json().await.unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unpaid invoice"));

        // lane 不认回报、把刚失败的号原样递回来（StaticLane 就是这样）：别在同一个号上撞四次。
        let (base, _, up) = spawn_relay(
            &["a@x", "a@x", "a@x", "a@x"],
            vec![("a@x", dead(UpstreamKind::Quota, 402, "a dry"))],
        )
        .await;
        let res = http()
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 402);
        assert_eq!(*up.seen.lock().unwrap(), ["a@x"], "同一个号只试一次");
    }

    #[tokio::test]
    async fn cors_preflight_and_headers_work_across_gateway_routes() {
        let (base, _) = spawn(
            FakeUpstream::chat(vec![], Ok(completion("ok", vec![]))),
            Some("nx-secret"),
        )
        .await;
        for path in [
            "/v1/chat/completions",
            "/openai/v1/models",
            "/anthropic/v1/messages",
            "/client/claude/v1/messages",
            "/v1beta/models",
            "/v1/embeddings",
            "/embeddings",
            "/healthz",
        ] {
            let res = http()
                .request(reqwest::Method::OPTIONS, format!("{base}{path}"))
                .header("origin", "https://webui.example.com")
                .header("access-control-request-method", "POST")
                .header(
                    "access-control-request-headers",
                    "authorization, anthropic-dangerous-direct-browser-access, x-stainless-os, x-goog-api-key",
                )
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 204, "{path}");
            assert_eq!(
                res.headers()["access-control-allow-origin"],
                "https://webui.example.com"
            );
            let allowed = res.headers()["access-control-allow-headers"]
                .to_str()
                .unwrap();
            assert!(allowed.contains("anthropic-dangerous-direct-browser-access"));
            assert!(allowed.contains("x-stainless-os"));
            assert!(allowed.contains("x-api-key"));
            assert!(allowed.contains("x-goog-api-key"));
        }
    }

    #[tokio::test]
    async fn models_retrieve_supports_qualified_urlencoded_bare_and_404() {
        let (base, _) = spawn(
            FakeUpstream::chat(vec![], Ok(completion("ok", vec![]))),
            None,
        )
        .await;
        for path in [
            "/v1/models/cursor/auto",
            "/v1/models/cursor%2Fauto",
            "/v1/models/auto",
            "/openai/v1/models/cursor/auto",
        ] {
            let res = http().get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 200, "{path}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["object"], "model");
            assert_eq!(body["owned_by"], "cursor");
        }
        let missing = http()
            .get(format!("{base}/v1/models/nonexistent-model-999"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);
    }

    #[tokio::test]
    async fn reverse_proxy_headers_block_loopback_bypass_and_accept_sub_keys_and_cursor_jwts() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::MemorySecrets;

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let sk_store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets,
            Some("nx-master-live".into()),
        ));
        let created = sk_store
            .create(SubKeyInput {
                label: "Proxy Friend".into(),
                ..Default::default()
            })
            .unwrap();
        let sub_jwt = sk_store
            .mint_cursor_jwt(Some(&created.sub_key.id), "nx-master-live")
            .unwrap();

        let upstream = Arc::new(FakeUpstream::chat(vec![], Ok(completion("ok", vec![]))));
        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store.clone()),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok".into(),
                    identity: DeviceIdentity::derived("tok"),
                })),
                upstream,
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 虽监听 127.0.0.1，一旦带 X-Forwarded-For / CF-Connecting-IP，未鉴权访问 /cursor/* 必须 401！
        for hdr in [
            "x-forwarded-for",
            "x-forwarded-host",
            "x-real-ip",
            "cf-connecting-ip",
        ] {
            let unauth = http()
                .post(format!(
                    "{base}/cursor/mock/aiserver.v1.InferenceService/Stream"
                ))
                .header(hdr, "203.0.113.9")
                .header("connect-protocol-version", "1")
                .body(Vec::new())
                .send()
                .await
                .unwrap();
            assert_eq!(unauth.status(), 401, "header={hdr}");
        }

        // 带三段式 Nexus Cursor JWT（或 nxk- 子密钥）即可通过鉴权进入路由。
        let authed_v1 = http()
            .post(format!("{base}/v1/chat/completions"))
            .header("x-forwarded-for", "203.0.113.9")
            .bearer_auth(&sub_jwt)
            .json(&json!({ "model": "auto", "messages": [{ "role": "user", "content": "hi" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(authed_v1.status(), 200);
    }

    #[tokio::test]
    async fn previous_response_id_splices_cached_turns_and_isolates_principals() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::MemorySecrets;

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let sk_store = Arc::new(SubKeyStore::load(db, secrets, Some("nx-master".into())));
        let key_a = sk_store
            .create(SubKeyInput {
                label: "Alice".into(),
                ..Default::default()
            })
            .unwrap()
            .key;
        let key_b = sk_store
            .create(SubKeyInput {
                label: "Bob".into(),
                ..Default::default()
            })
            .unwrap()
            .key;

        let upstream = Arc::new(FakeUpstream::chat(
            vec![Delta::Text("first answer".into())],
            Ok(completion("first answer", vec![])),
        ));
        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok".into(),
                    identity: DeviceIdentity::derived("tok"),
                })),
                upstream.clone(),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 第 1 轮：Alice 发 "remember apple"，拿到 response.id
        let r1: Value = http()
            .post(format!("{base}/v1/responses"))
            .bearer_auth(&key_a)
            .json(&json!({ "model": "m", "input": "remember apple" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let resp_id = r1["id"].as_str().unwrap().to_string();
        assert!(!resp_id.is_empty());

        // Bob 试图偷用 Alice 的 previous_response_id：按 principal_id 隔离，命中不到历史，直接 400！
        let bob_try = http()
            .post(format!("{base}/v1/responses"))
            .bearer_auth(&key_b)
            .json(
                &json!({ "model": "m", "previous_response_id": &resp_id, "input": "what fruit?" }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(bob_try.status(), 400);

        // 第 2 轮：Alice 只发增量 turn + previous_response_id，上游收到的 messages 自动拼齐了前序 user + assistant + 新 user！
        let r2 = http()
            .post(format!("{base}/v1/responses"))
            .bearer_auth(&key_a)
            .json(
                &json!({ "model": "m", "previous_response_id": &resp_id, "input": "what fruit?" }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 200);
        let seen = upstream.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].messages.len(), 3);
        assert_eq!(seen[1].messages[0].text, "remember apple");
        assert_eq!(seen[1].messages[1].text, "first answer");
        assert_eq!(seen[1].messages[2].text, "what fruit?");
    }

    #[tokio::test]
    async fn aborted_mid_flight_sse_stream_still_settles_ledger_and_sub_key_usage() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::MemorySecrets;

        /// 先吐一段正文，然后挂起等待，模拟客户端半途按 Esc 断开连接。
        struct SlowTailUpstream;

        impl Upstream for SlowTailUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a Credential,
                _request: &'a ChatRequest,
                on_delta: DeltaSink<'a>,
            ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
                Box::pin(async move {
                    on_delta(Delta::Text(
                        "Here is a substantial streamed chunk before the client disconnects."
                            .into(),
                    ));
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    Ok(completion("unreachable", vec![]))
                })
            }
        }

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let ledger = Arc::new(Ledger::new(db.clone()));
        let sk_store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets,
            Some("nx-master".into()),
        ));
        let created = sk_store
            .create(SubKeyInput {
                label: "Escaper".into(),
                multiplier_bps: Some(20_000), // 2.0x
                ..Default::default()
            })
            .unwrap();

        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store.clone()),
            ledger: Some(ledger.clone()),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok".into(),
                    identity: DeviceIdentity::derived("tok"),
                })),
                Arc::new(SlowTailUpstream),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        let mut res = http()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&created.key)
            .json(&json!({
                "model": "claude-opus-5",
                "stream": true,
                "messages": [{ "role": "user", "content": "write a long essay please" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        // 读到带正文的第一段数据帧后立刻 drop 响应连接，模拟中途断开。
        let mut saw_content = false;
        while let Some(chunk) = res.chunk().await.unwrap() {
            let s = String::from_utf8_lossy(&chunk);
            if s.contains("substantial") {
                saw_content = true;
                break;
            }
        }
        assert!(saw_content);
        drop(res);

        // 等待服务端感知 TCP 断开并完成 `settle_aborted_stream`。
        for _ in 0..40 {
            if sk_store.get(&created.sub_key.id).unwrap().used_micros > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let updated_key = sk_store.get(&created.sub_key.id).unwrap();
        assert!(
            updated_key.used_micros > 0,
            "中途断流也必须扣减子密钥已用额度"
        );
        let stmt = sk_store
            .statement(&created.sub_key.id, None, Some(&ledger))
            .unwrap();
        assert_eq!(stmt.calls, 1);
        assert!(stmt.output_tokens >= 1);
        assert_eq!(stmt.billed_micros, updated_key.used_micros);
    }

    #[test]
    fn count_source_accounts_for_inline_images_and_pdfs() {
        let text_only = json!({
            "model": "claude-sonnet-5",
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]
        });
        let with_pdf = json!({
            "model": "claude-sonnet-5",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "A".repeat(64_000) } }
                ]
            }]
        });
        let t_plain = estimate_tokens(&count_source(&text_only));
        let t_pdf = estimate_tokens(&count_source(&with_pdf));
        assert!(t_pdf > t_plain + 1_000, "plain={t_plain}, pdf={t_pdf}");
    }

    #[test]
    fn terminal_raw_event_recognizes_anthropic_error() {
        assert!(is_terminal_raw_event("error", r#"{"type":"error"}"#));
        assert!(is_terminal_raw_event("message_stop", "{}"));
        assert!(is_terminal_raw_event("response.failed", "{}"));
        assert!(is_terminal_raw_event("", "[DONE]"));
        assert!(!is_terminal_raw_event("content_block_delta", "{}"));
    }

    #[test]
    fn gemini_v1beta_model_action_parser_splits_from_right() {
        assert_eq!(
            parse_gemini_model_action("gemini-2.5-pro:generateContent"),
            Some(("gemini-2.5-pro", "generateContent"))
        );
        assert_eq!(
            parse_gemini_model_action("models/gemini-2.5-pro:countTokens"),
            Some(("gemini-2.5-pro", "countTokens"))
        );
        assert_eq!(
            parse_gemini_model_action("qwen-code/qwen3-coder-plus:streamGenerateContent"),
            Some(("qwen-code/qwen3-coder-plus", "streamGenerateContent"))
        );
        assert_eq!(
            parse_gemini_model_action("models/qwen-code/qwen3-coder-plus:0501:generateContent"),
            Some(("qwen-code/qwen3-coder-plus:0501", "generateContent"))
        );
        assert_eq!(parse_gemini_model_action("no-colon"), None);
        assert_eq!(parse_gemini_model_action(":generateContent"), None);
        assert_eq!(parse_gemini_model_action("model:"), None);
    }

    #[tokio::test]
    async fn gemini_v1beta_routes_auth_models_count_generate_and_stream_modes() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::MemorySecrets;

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let log = Arc::new(RequestLog::new());
        let sk_store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets,
            Some("nx-master-test".into()),
        ));
        let allowed_key = sk_store
            .create(SubKeyInput {
                label: "Gemini Allowed".into(),
                allowed_channels: Some(vec!["cursor".into()]),
                ..Default::default()
            })
            .unwrap()
            .key;
        let blocked_key = sk_store
            .create(SubKeyInput {
                label: "Gemini Blocked".into(),
                allowed_channels: Some(vec!["provider".into()]),
                ..Default::default()
            })
            .unwrap()
            .key;

        let upstream = Arc::new(FakeUpstream::chat(
            vec![Delta::Text("Hello ".into()), Delta::Text("Gemini".into())],
            Ok(completion("Hello Gemini", vec![])),
        ));
        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store),
            log: Some(log.clone()),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok_test_1".into(),
                    identity: DeviceIdentity::derived("tok_test_1"),
                })),
                upstream,
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 错误 ?key= 返回 401，且错误响应与日志均不回显凭证。
        let bad = http()
            .get(format!("{base}/v1beta/models?key=tok_bad_1"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 401);
        let bad_text = bad.text().await.unwrap();
        assert!(!bad_text.contains("tok_bad_1"));

        // GET /v1beta/models 支持 x-goog-api-key 与 Sub-Key ACL 过滤。
        let models_ok: Value = http()
            .get(format!("{base}/v1beta/models"))
            .header("x-goog-api-key", &allowed_key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = models_ok["models"].as_array().unwrap();
        assert!(!list.is_empty());
        assert!(list[0]["name"].as_str().unwrap().starts_with("models/"));
        assert_eq!(list[0]["version"], "v1beta");
        assert!(list[0]["supportedGenerationMethods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "countTokens"));

        let models_blocked: Value = http()
            .get(format!("{base}/v1beta/models?key={blocked_key}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(models_blocked["models"].as_array().unwrap().is_empty());

        let req_body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": "say hi" }] }]
        });

        // :countTokens
        let counted: Value = http()
            .post(format!("{base}/v1beta/models/cursor/auto:countTokens"))
            .header("x-goog-api-key", &allowed_key)
            .json(&req_body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(counted["totalTokens"].as_u64().unwrap() >= 1);

        // :generateContent
        let gen_res = http()
            .post(format!("{base}/v1beta/models/cursor/auto:generateContent"))
            .header("x-goog-api-key", &allowed_key)
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(gen_res.status(), 200);
        let gen_body: Value = gen_res.json().await.unwrap();
        assert!(gen_body["candidates"].is_array());

        // :streamGenerateContent?alt=sse&key=...
        let sse_res = http()
            .post(format!(
                "{base}/v1beta/models/cursor/auto:streamGenerateContent?alt=sse&key={allowed_key}"
            ))
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(sse_res.status(), 200);
        assert!(sse_res.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        let sse_text = sse_res.text().await.unwrap();
        assert!(sse_text.contains("Hello"), "{sse_text}");
        assert!(!sse_text.contains("[DONE]"), "{sse_text}");

        // :streamGenerateContent（默认无 alt=sse）：返回合法 JSON 数组。
        let arr_res = http()
            .post(format!(
                "{base}/v1beta/models/cursor/auto:streamGenerateContent"
            ))
            .header("x-goog-api-key", &allowed_key)
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(arr_res.status(), 200);
        assert!(arr_res.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("application/json"));
        let arr_body: Value = arr_res.json().await.unwrap();
        assert!(arr_body.as_array().is_some_and(|a| !a.is_empty()));

        // /client/gemini/v1beta/...
        let scoped_res = http()
            .post(format!(
                "{base}/client/gemini/v1beta/models/auto:generateContent"
            ))
            .header("x-goog-api-key", &allowed_key)
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(scoped_res.status(), 200);

        // RequestLog 记录 dialect == "gemini"，且绝不包含查询密钥明文。
        let entries = log.recent(20);
        assert!(entries.iter().any(|e| e.dialect == "gemini" && e.ok));
        let dump = serde_json::to_string(&entries).unwrap();
        assert!(!dump.contains(&allowed_key));
        assert!(!dump.contains("tok_bad_1"));
    }

    #[tokio::test]
    async fn embeddings_routes_match_provider_forward_bill_and_404_when_unconfigured() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
        use aetherhub_store::MemorySecrets;

        // 单元测试供应商选择优先级。
        let sample = |id: &str, name: &str, fmt: ApiFormat, enabled: bool, models: Vec<&str>| {
            key_providers::KeyProvider {
                id: id.into(),
                name: name.into(),
                website: None,
                base_url: "https://example.invalid/v1".into(),
                api_format: fmt,
                auth_field: AuthField::AuthToken,
                models: models.into_iter().map(str::to_string).collect(),
                enabled,
                key_tail: "test".into(),
                created_at: String::new(),
                updated_at: String::new(),
            }
        };
        let list = vec![
            sample(
                "p_ant",
                "anth",
                ApiFormat::Anthropic,
                true,
                vec!["claude-sonnet-5"],
            ),
            sample(
                "p_dis",
                "off",
                ApiFormat::OpenaiChat,
                false,
                vec!["text-embedding-3-small"],
            ),
            sample(
                "p_chat",
                "chat-only",
                ApiFormat::OpenaiChat,
                true,
                vec!["gpt-4o"],
            ),
            sample(
                "p_emb",
                "emb-hub",
                ApiFormat::OpenaiResponses,
                true,
                vec!["text-embedding-3-small"],
            ),
        ];
        assert_eq!(
            pick_embedding_provider(&list, "text-embedding-3-small")
                .map(|(p, m)| (p.id.as_str(), m)),
            Some(("p_emb", "text-embedding-3-small".into()))
        );
        assert_eq!(
            pick_embedding_provider(&list, "chat-only/custom-embed")
                .map(|(p, m)| (p.id.as_str(), m)),
            Some(("p_chat", "custom-embed".into()))
        );
        assert_eq!(
            pick_embedding_provider(&list, "provider/emb-hub/bge-m3")
                .map(|(p, m)| (p.id.as_str(), m)),
            Some(("p_emb", "bge-m3".into()))
        );
        assert_eq!(
            pick_embedding_provider(&list, "unlisted-model").map(|(p, m)| (p.id.as_str(), m)),
            Some(("p_emb", "unlisted-model".into()))
        );
        assert_eq!(
            embeddings_url("http://127.0.0.1:11434"),
            "http://127.0.0.1:11434/v1/embeddings"
        );
        assert_eq!(
            embeddings_url("http://127.0.0.1:11434/v1/"),
            "http://127.0.0.1:11434/v1/embeddings"
        );

        // 端到端 mock 上游验证透传、鉴权、ACL、RequestLog 与子密钥扣费。
        let mock_app = Router::new().route(
            "/v1/embeddings",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer sk_test_123")
                );
                Json(json!({
                    "object": "list",
                    "model": body["model"],
                    "data": [{ "object": "embedding", "index": 0, "embedding": [0.1, 0.2] }],
                    "usage": { "prompt_tokens": 1000, "total_tokens": 1000 }
                }))
            }),
        );
        let mock_listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(serve(mock_listener, mock_app, std::future::pending()));

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let log = Arc::new(RequestLog::new());
        let ledger = Arc::new(Ledger::new(db.clone()));
        let sk_store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets.clone(),
            Some("nx-master-emb".into()),
        ));
        let ok_sub = sk_store
            .create(SubKeyInput {
                label: "Emb User".into(),
                allowed_channels: Some(vec!["provider".into()]),
                ..Default::default()
            })
            .unwrap();
        let denied_sub = sk_store
            .create(SubKeyInput {
                label: "No Provider".into(),
                allowed_channels: Some(vec!["cursor".into()]),
                ..Default::default()
            })
            .unwrap();

        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store.clone()),
            log: Some(log.clone()),
            ledger: Some(ledger),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok_test_1".into(),
                    identity: DeviceIdentity::derived("tok_test_1"),
                })),
                Arc::new(FakeUpstream::chat(vec![], Ok(completion("ok", vec![])))),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 未配置供应商时返回干净的 404 OpenAI 错误 JSON。
        let missing = http()
            .post(format!("{base}/v1/embeddings"))
            .bearer_auth(&ok_sub.key)
            .json(&json!({ "model": "text-embedding-3-small", "input": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);
        let missing_body: Value = missing.json().await.unwrap();
        assert!(missing_body["error"]["message"].is_string());

        // 注册 OpenAI 兼容供应商后，四个挂载路径均可透传并计费。
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "local-emb".into(),
                website: None,
                base_url: format!("http://{mock_addr}/v1"),
                api_format: ApiFormat::OpenaiChat,
                auth_field: AuthField::AuthToken,
                models: vec!["text-embedding-3-small".into()],
                enabled: Some(true),
                api_key: Some("sk_test_123".into()),
            },
        )
        .unwrap();

        for path in [
            "/embeddings",
            "/v1/embeddings",
            "/openai/v1/embeddings",
            "/client/claude/v1/embeddings",
        ] {
            let res = http()
                .post(format!("{base}{path}"))
                .bearer_auth(&ok_sub.key)
                .json(&json!({ "model": "local-emb/text-embedding-3-small", "input": "hello" }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200, "{path}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["model"], "text-embedding-3-small");
            assert_eq!(body["data"][0]["embedding"], json!([0.1, 0.2]));
        }

        // 无 provider 权限的子密钥被 403 拦截。
        let denied = http()
            .post(format!("{base}/v1/embeddings"))
            .bearer_auth(&denied_sub.key)
            .json(&json!({ "model": "text-embedding-3-small", "input": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 403);

        assert!(sk_store.get(&ok_sub.sub_key.id).unwrap().used_micros > 0);
        let entries = log.recent(10);
        assert!(entries.iter().any(|e| e.dialect == "embeddings" && e.ok));
    }

    #[tokio::test]
    async fn sub_key_allowed_models_enforces_403_and_filters_model_lists() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::MemorySecrets;

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let log = Arc::new(RequestLog::new());
        let sk_store = Arc::new(SubKeyStore::load(db, secrets, Some("nx-master-acl".into())));
        let limited = sk_store
            .create(SubKeyInput {
                label: "Claude Only".into(),
                allowed_models: Some(vec!["claude-sonnet-*".into()]),
                ..Default::default()
            })
            .unwrap();

        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store),
            log: Some(log.clone()),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok_test_1".into(),
                    identity: DeviceIdentity::derived("tok_test_1"),
                })),
                Arc::new(FakeUpstream::chat(vec![], Ok(completion("ok", vec![])))),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // /v1/models 与 /v1beta/models 仅返回匹配 allowed_models 的条目。
        let models_v1: Value = http()
            .get(format!("{base}/v1/models"))
            .bearer_auth(&limited.key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = models_v1["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(!ids.is_empty());
        assert!(ids
            .iter()
            .all(|id| id.to_ascii_lowercase().contains("claude-sonnet-")));

        let models_gem: Value = http()
            .get(format!("{base}/v1beta/models"))
            .header("x-goog-api-key", &limited.key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let gem_names: Vec<&str> = models_gem["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["name"].as_str())
            .collect();
        assert!(!gem_names.is_empty());
        assert!(gem_names
            .iter()
            .all(|n| n.to_ascii_lowercase().contains("claude-sonnet-")));

        // Chat / Messages / Responses / Gemini / Images / Videos 全部拦截非白名单模型并记录 RequestLog。
        let chat_403 = http()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "gpt-4o", "messages": [{ "role": "user", "content": "hi" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(chat_403.status(), 403);
        assert!(chat_403
            .text()
            .await
            .unwrap()
            .contains("sub-key is not allowed to access model"));

        let msg_403 = http()
            .post(format!("{base}/v1/messages"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "gpt-4o", "max_tokens": 5, "messages": [{ "role": "user", "content": "hi" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(msg_403.status(), 403);

        let resp_403 = http()
            .post(format!("{base}/v1/responses"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "gpt-4o", "input": "hi" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_403.status(), 403);

        let gem_403 = http()
            .post(format!(
                "{base}/v1beta/models/gemini-2.5-pro:generateContent"
            ))
            .header("x-goog-api-key", &limited.key)
            .json(&json!({ "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(gem_403.status(), 403);

        let img_403 = http()
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "nano-banana-2", "prompt": "cat" }))
            .send()
            .await
            .unwrap();
        assert_eq!(img_403.status(), 403);

        let vid_403 = http()
            .post(format!("{base}/v1/videos/generations"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "sora-2", "prompt": "waves" }))
            .send()
            .await
            .unwrap();
        assert_eq!(vid_403.status(), 403);

        let ok_chat = http()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&limited.key)
            .json(&json!({ "model": "claude-sonnet-5", "messages": [{ "role": "user", "content": "hi" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_chat.status(), 200);

        let entries = log.recent(20);
        assert!(entries
            .iter()
            .any(|e| e.status == 403 && e.dialect == "images"));
        assert!(entries
            .iter()
            .any(|e| e.status == 403 && e.dialect == "videos"));
        assert!(entries
            .iter()
            .any(|e| e.status == 403 && e.dialect == "gemini"));
    }

    #[tokio::test]
    async fn rerank_and_audio_routes_forward_bill_enforce_models_and_preserve_media() {
        use crate::sub_keys::{SubKeyInput, SubKeyStore};
        use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
        use aetherhub_store::MemorySecrets;

        // 单元测试 multipart 扫描（含 CRLF / LF、二进制分片与缺少 model 默认 whisper-1）。
        let sample_mp = b"--bnd1\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n\x00\xff\xfeBIN\r\n--bnd1\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-large-v3\r\n--bnd1--\r\n";
        assert_eq!(
            extract_multipart_text_field(
                sample_mp,
                "multipart/form-data; boundary=\"bnd1\"",
                "model"
            )
            .as_deref(),
            Some("whisper-large-v3")
        );
        let no_model_mp = b"--bnd2\r\nContent-Disposition: form-data; name=\"file\"; filename=\"model\"\r\nContent-Type: audio/wav\r\n\r\nDATA\r\n--bnd2--\r\n";
        assert_eq!(
            extract_multipart_text_field(
                no_model_mp,
                "multipart/form-data; boundary=bnd2",
                "model"
            ),
            None
        );
        // RFC 5987 filename* 必须视为文件分片而非文本 model 字段，且重写时保留非 UTF-8 音频字节。
        let rfc5987_mp = b"--bnd3\r\nContent-Disposition: form-data; name=\"model\"; filename*=UTF-8''a.wav\r\nContent-Type: audio/mpeg\r\n\r\n\xff\xfb\x90\x64\r\n--bnd3\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n  local-mm/whisper-1 \r\n--bnd3--\r\n";
        let span3 = find_multipart_text_field_span(
            rfc5987_mp,
            "multipart/form-data; boundary=bnd3",
            "model",
        );
        assert_eq!(
            span3.and_then(|(s, e)| std::str::from_utf8(&rfc5987_mp[s..e]).ok()),
            Some("local-mm/whisper-1")
        );
        let rewritten = rewrite_multipart_model_body(
            Bytes::from_static(rfc5987_mp),
            span3,
            "local-mm/whisper-1",
            "whisper-1",
        );
        assert!(rewritten.windows(4).any(|w| w == b"\xff\xfb\x90\x64"));
        assert!(rewritten.windows(13).any(|w| w == b"  whisper-1 \r"));
        assert!(!rewritten.windows(18).any(|w| w == b"local-mm/whisper-1"));

        let audio_bytes: &'static [u8] = b"\x49\x44\x33\x04\x00\x00\x00\x00\x00\x00MP3TEST";
        let mock_app = Router::new()
            .route(
                "/v1/rerank",
                post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk_test_1")
                    );
                    Json(json!({
                        "model": body["model"],
                        "results": [{ "index": 0, "relevance_score": 0.98 }],
                        "usage": { "total_tokens": 500 }
                    }))
                }),
            )
            .route(
                "/v1/audio/transcriptions",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk_test_1")
                    );
                    let ct = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(ct.starts_with("multipart/form-data; boundary=testbnd"));
                    assert!(body.windows(4).any(|w| w == b"\x00\xff\xfe\x01"));
                    Json(json!({
                        "text": "hello audio",
                        "usage": { "input_tokens": 100, "output_tokens": 20 }
                    }))
                }),
            )
            .route(
                "/v1/audio/speech",
                post(
                    move |headers: HeaderMap, Json(body): Json<Value>| async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer sk_test_1")
                        );
                        assert_eq!(body["model"], "tts-1");
                        assert_eq!(body["input"], "say hi");
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "audio/mpeg")
                            .body(Body::from(audio_bytes))
                            .unwrap()
                    },
                ),
            );
        let mock_listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        tokio::spawn(serve(mock_listener, mock_app, std::future::pending()));

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(MemorySecrets::durable_for_tests());
        let log = Arc::new(RequestLog::new());
        let ledger = Arc::new(Ledger::new(db.clone()));
        let sk_store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets.clone(),
            Some("nx-master-mm".into()),
        ));
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "local-mm".into(),
                website: None,
                base_url: format!("http://{mock_addr}/v1"),
                api_format: ApiFormat::OpenaiChat,
                auth_field: AuthField::AuthToken,
                models: vec![
                    "bge-reranker-v2-m3".into(),
                    "whisper-1".into(),
                    "tts-1".into(),
                ],
                enabled: Some(true),
                api_key: Some("sk_test_1".into()),
            },
        )
        .unwrap();

        let all_ok = sk_store
            .create(SubKeyInput {
                label: "MM User".into(),
                allowed_channels: Some(vec!["provider".into()]),
                per_request_micros: Some(1_000),
                ..Default::default()
            })
            .unwrap();
        let only_rerank = sk_store
            .create(SubKeyInput {
                label: "Rerank Only".into(),
                allowed_channels: Some(vec!["provider".into()]),
                allowed_models: Some(vec!["*rerank*".into()]),
                ..Default::default()
            })
            .unwrap();

        let gw = Arc::new(Gateway {
            keyring: sk_store.keyring(),
            sub_keys: Some(sk_store.clone()),
            log: Some(log.clone()),
            ledger: Some(ledger),
            ..Gateway::single(
                Arc::new(StaticLane::new(Credential {
                    label: "c@x".into(),
                    access_token: "tok_test_1".into(),
                    identity: DeviceIdentity::derived("tok_test_1"),
                })),
                Arc::new(FakeUpstream::chat(vec![], Ok(completion("ok", vec![])))),
            )
        });
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, router(gw), std::future::pending()));
        let base = format!("http://{addr}");

        // 1. /rerank, /v1/rerank, /openai/v1/rerank, /client/claude/v1/rerank
        for path in [
            "/rerank",
            "/v1/rerank",
            "/openai/v1/rerank",
            "/client/claude/v1/rerank",
        ] {
            let res = http()
                .post(format!("{base}{path}"))
                .bearer_auth(&all_ok.key)
                .json(&json!({
                    "model": "local-mm/bge-reranker-v2-m3",
                    "query": "rust",
                    "documents": ["rust lang", "cooking"],
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200, "{path}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["model"], "bge-reranker-v2-m3");
            assert_eq!(body["results"][0]["index"], 0);
        }

        // 2. /v1/audio/transcriptions（保留二进制分片与原始 Content-Type）
        let mp_body = b"--testbnd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.mp3\"\r\nContent-Type: audio/mpeg\r\n\r\n\x00\xff\xfe\x01\r\n--testbnd--\r\n".to_vec();
        let stt_res = http()
            .post(format!("{base}/v1/audio/transcriptions"))
            .bearer_auth(&all_ok.key)
            .header("content-type", "multipart/form-data; boundary=testbnd")
            .body(mp_body)
            .send()
            .await
            .unwrap();
        assert_eq!(stt_res.status(), 200);
        let stt_json: Value = stt_res.json().await.unwrap();
        assert_eq!(stt_json["text"], "hello audio");

        // 3. /v1/audio/speech（保留 audio/mpeg 与原始二进制字节）
        let tts_res = http()
            .post(format!("{base}/v1/audio/speech"))
            .bearer_auth(&all_ok.key)
            .json(&json!({ "model": "tts-1", "input": "say hi", "voice": "alloy" }))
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
        assert_eq!(tts_res.bytes().await.unwrap().as_ref(), audio_bytes);

        // 4. allowed_models 拦截非白名单 rerank / audio 调用并记录 403。
        let denied_stt = http()
            .post(format!("{base}/v1/audio/transcriptions"))
            .bearer_auth(&only_rerank.key)
            .header("content-type", "multipart/form-data; boundary=testbnd")
            .body(b"--testbnd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n--testbnd--\r\n".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(denied_stt.status(), 403);

        let denied_tts = http()
            .post(format!("{base}/v1/audio/speech"))
            .bearer_auth(&only_rerank.key)
            .json(&json!({ "model": "tts-1", "input": "hi" }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied_tts.status(), 403);

        // 计费：4 次 rerank + 1 次 STT + 1 次 TTS = 6 * 1000 micros = 6000 micros。
        let view = sk_store.get(&all_ok.sub_key.id).unwrap();
        assert_eq!(view.used_micros, 6_000);
        assert_eq!(view.daily_used_micros, 6_000);

        let entries = log.recent(20);
        assert!(entries.iter().any(|e| e.dialect == "rerank" && e.ok));
        assert!(entries.iter().any(|e| e.dialect == "audio_stt" && e.ok));
        assert!(entries.iter().any(|e| e.dialect == "audio_tts" && e.ok));
        assert!(entries
            .iter()
            .any(|e| e.dialect == "audio_stt" && e.status == 403));
        assert!(entries
            .iter()
            .any(|e| e.dialect == "audio_tts" && e.status == 403));
    }
}
