//! GitHub Copilot 原生协议适配与防风控内核。
//!
//! 参考 `CLIProxyAPI` 与 `copilot-api`（2025–2026）实战要点：
//!
//! - **短期令牌交换与缓存**：使用 GitHub OAuth Token（`ghu_` / `gho_` / `github_pat_`）
//!   经由**账号级固定代理客户端**（`client: &reqwest::Client`）请求
//!   `GET https://api.github.com/copilot_internal/v2/token` 换取短期 Copilot JWT，
//!   按 `github_token` 的 SHA-256 哈希做进程内缓存（提前 120s 自动刷新），并保留上游返回的
//!   `endpoints.api`（默认 `https://api.individual.githubcopilot.com`）与 `expires_at`；
//! - **推理请求头与 `X-Initiator` 防风控**：补全 VS Code Copilot Chat 身份头，并精确区分
//!   首轮用户请求（`X-Initiator: user`）与多轮对话/工具调用续写（`X-Initiator: agent`），
//!   避免多轮 Agent 工具调用被重复按 premium user request 计费或触发异常风控；
//! - **单号保守节流（Pacing）**：按账号维度强制最小发包间隔（默认 350ms），避免 Agent
//!   毫秒级并发连发触发 GitHub 429 / 风控封号；
//! - **精准错误分类与 401 驱逐**：401 立即驱逐该账号的本地短期令牌缓存；402/403/429
//!   严格区分无订阅、内容拦截、模型门控、硬配额耗尽与软限流，杜绝误杀可用账号。

use crate::error::{UpstreamError, UpstreamKind};
use crate::normalized::{ChatRequest, Role};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

/// GitHub Copilot 短期推理令牌换票端点。
pub const COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";

/// Copilot 推理默认 API 根地址（响应中缺失 `endpoints.api` 时的回退值）。
pub const COPILOT_DEFAULT_API_BASE: &str = "https://api.individual.githubcopilot.com";

/// Copilot 独立号池路由前缀。
pub const COPILOT_PREFIXES: &[&str] = &["copilot/", "gh-copilot/", "github-copilot/"];

pub const EDITOR_VERSION: &str = "vscode/1.99.3";
pub const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.26.7";
pub const USER_AGENT: &str = "GitHubCopilotChat/0.26.7";
pub const COPILOT_INTEGRATION_ID: &str = "vscode-chat";
pub const OPENAI_INTENT: &str = "conversation-panel";

/// 令牌提前刷新窗口：到期前 120 秒即视为需换新票。
pub const TOKEN_REFRESH_MARGIN_SECS: i64 = 120;

/// 换票接口未返回 `expires_at` / `refresh_in` 时的兜底有效期（25 分钟）。
const DEFAULT_TOKEN_TTL_SECS: i64 = 1500;

/// 换票 HTTP 超时时间。
const TOKEN_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);

/// 单号保守防风控最小发包间隔（350ms）。
pub const DEFAULT_MIN_PACING_INTERVAL: Duration = Duration::from_millis(350);

/// 默认暴露的 Copilot 模型清单（对外保持跨平台统一命名，发往上游前由
/// [`normalize_copilot_model`] 对齐 Copilot 实际模型 ID）。
pub const COPILOT_DEFAULT_MODELS: &[&str] = &[
    "claude-sonnet-4-5",
    "claude-opus-4-5",
    "gpt-5",
    "gpt-4.1",
    "gpt-4o",
    "gemini-2.5-pro",
    "o3-mini",
];

/// 换取到的 Copilot 短期会话凭据与动态推理端点。
#[derive(Clone, PartialEq, Eq)]
pub struct CopilotToken {
    /// Copilot 短期推理 Token（发往 `endpoints.api` 时用于 `Authorization: Bearer`）。
    pub token: String,
    /// 该账号专属推理根地址（如 `https://api.individual.githubcopilot.com`）。
    pub api_base: String,
    /// 过期时间戳（Unix 秒）。
    pub expires_at: i64,
    /// 上游建议刷新间隔（秒，可选）。
    pub refresh_in: Option<i64>,
}

impl fmt::Debug for CopilotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopilotToken")
            .field("token", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("expires_at", &self.expires_at)
            .field("refresh_in", &self.refresh_in)
            .finish()
    }
}

impl CopilotToken {
    /// 判断该短期令牌在 `now_unix` 时刻是否仍处于安全可用期（提前 120s 刷新）。
    pub fn is_usable(&self, now_unix: i64) -> bool {
        !self.token.is_empty()
            && now_unix.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < self.expires_at
    }

    /// 拼出该令牌对应的 `/chat/completions` 完整地址。
    pub fn chat_completions_url(&self) -> String {
        chat_completions_url(&self.api_base)
    }
}

#[derive(Default)]
struct TokenCacheStore {
    /// `sha256(clean_github_token)` -> `CopilotToken`
    by_hash: HashMap<String, CopilotToken>,
    /// `account_name.to_ascii_lowercase()` -> `token_hash`
    account_to_hash: HashMap<String, String>,
}

static TOKEN_CACHE: OnceLock<Mutex<TokenCacheStore>> = OnceLock::new();
static EXCHANGE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
static ACCOUNT_PACER: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<TokenCacheStore> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(TokenCacheStore::default()))
}

fn exchange_lock_for(token_hash: &str) -> Arc<AsyncMutex<()>> {
    let locks = EXCHANGE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 256 {
        map.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    map.entry(token_hash.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 清洗用户输入的 GitHub OAuth Token：去除首尾空白并自动剥离前导 `Bearer ` / `token ` 前缀
/// （大小写不敏感，支持连续空白与误粘贴双重前缀）。
pub fn clean_github_token(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) =
            strip_auth_scheme(s, &lower, "bearer").or_else(|| strip_auth_scheme(s, &lower, "token"))
        {
            s = rest;
        } else {
            break;
        }
    }
    s.to_string()
}

fn strip_auth_scheme<'a>(raw: &'a str, lower: &str, scheme: &str) -> Option<&'a str> {
    if lower.starts_with(scheme) {
        let after = &raw[scheme.len()..];
        if after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_whitespace())
        {
            return Some(after.trim_start());
        }
    }
    None
}

/// 判断清洗后的凭证是否形似常见 GitHub OAuth / PAT 令牌（`ghu_` / `gho_` / `github_pat_` 等）。
pub fn is_github_oauth_token(raw: &str) -> bool {
    let clean = clean_github_token(raw);
    clean.starts_with("ghu_")
        || clean.starts_with("gho_")
        || clean.starts_with("github_pat_")
        || clean.starts_with("ghp_")
        || clean.starts_with("ghs_")
}

/// 计算清洗后 GitHub Token 的小写 SHA-256 十六进制摘要，用作内存缓存键。
pub fn token_cache_key(raw_github_token: &str) -> String {
    let clean = clean_github_token(raw_github_token);
    let digest = Sha256::digest(clean.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// 组装发往 `GET https://api.github.com/copilot_internal/v2/token` 的换票请求头。
pub fn build_token_exchange_headers(raw_github_token: &str) -> Vec<(String, String)> {
    let clean = clean_github_token(raw_github_token);
    vec![
        ("Authorization".into(), format!("token {clean}")),
        ("Accept".into(), "application/json".into()),
        ("Editor-Version".into(), EDITOR_VERSION.into()),
        ("Editor-Plugin-Version".into(), EDITOR_PLUGIN_VERSION.into()),
        ("User-Agent".into(), USER_AGENT.into()),
    ]
}

/// 根据 Copilot 账号专属 `api_base` 生成 `/chat/completions` 地址。
pub fn chat_completions_url(api_base: &str) -> String {
    let base = normalize_api_base(api_base);
    if base.ends_with("/chat/completions") {
        base
    } else {
        format!("{base}/chat/completions")
    }
}

fn normalize_api_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        COPILOT_DEFAULT_API_BASE.to_string()
    }
}

#[derive(Deserialize)]
struct CopilotEndpointsWire {
    api: Option<String>,
}

#[derive(Deserialize)]
struct CopilotTokenWire {
    token: Option<String>,
    expires_at: Option<i64>,
    refresh_in: Option<i64>,
    endpoints: Option<CopilotEndpointsWire>,
}

/// 解析 `/copilot_internal/v2/token` 返回的 JSON 响应体。
pub fn parse_token_response(body: &str, now_unix: i64) -> Result<CopilotToken, UpstreamError> {
    let wire: CopilotTokenWire = serde_json::from_str(body).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("GitHub Copilot 换票响应 JSON 解析失败：{e}"),
        )
    })?;
    let token = wire
        .token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "GitHub Copilot 换票响应缺少有效 token 字段",
            )
        })?;
    let api_base = wire
        .endpoints
        .and_then(|ep| ep.api)
        .map(|s| normalize_api_base(&s))
        .unwrap_or_else(|| COPILOT_DEFAULT_API_BASE.to_string());
    let refresh_in = wire.refresh_in.filter(|&v| v > 0);
    let expires_at = match wire.expires_at {
        Some(ts) if ts > 0 => ts,
        _ => now_unix.saturating_add(refresh_in.unwrap_or(DEFAULT_TOKEN_TTL_SECS)),
    };
    Ok(CopilotToken {
        token,
        api_base,
        expires_at,
        refresh_in,
    })
}

/// 查询当前内存缓存中是否已有未临期（余量 > 120s）的 Copilot 短期令牌。
pub fn get_cached_token(raw_github_token: &str) -> Option<CopilotToken> {
    let clean = clean_github_token(raw_github_token);
    if clean.is_empty() {
        return None;
    }
    let key = token_cache_key(&clean);
    let now = now_unix_secs();
    let store = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    store
        .by_hash
        .get(&key)
        .filter(|t| t.is_usable(now))
        .cloned()
}

/// 写入（或覆盖）指定账号与 GitHub Token 的短期令牌缓存，并建立 `account_name -> token_hash` 索引。
pub fn cache_token_for_account(account_name: &str, raw_github_token: &str, token: CopilotToken) {
    let clean = clean_github_token(raw_github_token);
    if clean.is_empty() {
        return;
    }
    let hash = token_cache_key(&clean);
    let acct = account_name.trim().to_ascii_lowercase();
    let now = now_unix_secs();
    let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    let store = &mut *guard;
    if store.by_hash.len() > 256 {
        store.by_hash.retain(|_, v| v.expires_at > now);
        let by_hash = &store.by_hash;
        store.account_to_hash.retain(|_, h| by_hash.contains_key(h));
    }
    store.by_hash.insert(hash.clone(), token);
    if !acct.is_empty() {
        store.account_to_hash.insert(acct, hash);
    }
}

/// 按 GitHub OAuth Token 驱逐其对应的 Copilot 短期令牌缓存。
pub fn evict_cached_token(raw_github_token: &str) -> bool {
    let clean = clean_github_token(raw_github_token);
    if clean.is_empty() {
        return false;
    }
    let hash = token_cache_key(&clean);
    let mut store = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    let removed = store.by_hash.remove(&hash).is_some();
    store.account_to_hash.retain(|_, h| h != &hash);
    removed
}

/// 按账号名驱逐该账号绑定的 Copilot 短期令牌缓存（401 时调用）。
pub fn evict_account_token(account_name: &str) -> bool {
    let acct = account_name.trim().to_ascii_lowercase();
    if acct.is_empty() {
        return false;
    }
    let mut store = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    let Some(hash) = store.account_to_hash.remove(&acct) else {
        return false;
    };
    store.by_hash.remove(&hash).is_some()
}

/// 通过调用方传入的 `client: &reqwest::Client`（账号级固定代理客户端）获取可用的
/// Copilot 短期令牌：优先命中内存缓存（提前 120s 刷新），未命中时单飞换票并写入缓存。
pub async fn resolve_copilot_token(
    client: &reqwest::Client,
    account_name: &str,
    raw_github_token: &str,
) -> Result<CopilotToken, UpstreamError> {
    let clean = clean_github_token(raw_github_token);
    if clean.is_empty() {
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "GitHub Copilot 账号「{}」未配置有效的 GitHub OAuth Token",
                display_name(account_name)
            ),
        ));
    }

    let hash = token_cache_key(&clean);
    let acct = account_name.trim().to_ascii_lowercase();
    let now = now_unix_secs();

    // 快路径：命中未临期缓存，顺手补齐 account -> hash 索引。
    {
        let mut store = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = store
            .by_hash
            .get(&hash)
            .filter(|t| t.is_usable(now))
            .cloned()
        {
            if !acct.is_empty() {
                store.account_to_hash.insert(acct, hash);
            }
            return Ok(cached);
        }
    }

    // 慢路径：同 token 单飞互斥，避免并发请求同时打爆 GitHub 换票接口。
    let gate = exchange_lock_for(&hash);
    let _guard = gate.lock().await;

    let now_after_lock = now_unix_secs();
    {
        let mut store = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = store
            .by_hash
            .get(&hash)
            .filter(|t| t.is_usable(now_after_lock))
            .cloned()
        {
            if !acct.is_empty() {
                store.account_to_hash.insert(acct, hash);
            }
            return Ok(cached);
        }
    }

    let mut req = client
        .get(COPILOT_TOKEN_URL)
        .timeout(TOKEN_EXCHANGE_TIMEOUT);
    for (k, v) in build_token_exchange_headers(&clean) {
        req = req.header(k, v);
    }

    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            UpstreamError::new(
                UpstreamKind::Timeout,
                504,
                format!(
                    "GitHub Copilot 账号「{}」换票超时：{e}",
                    display_name(account_name)
                ),
            )
        } else {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!(
                    "GitHub Copilot 账号「{}」换票网络失败：{e}",
                    display_name(account_name)
                ),
            )
        }
    })?;

    let status = resp.status().as_u16();
    let retry_after_ms = parse_retry_after_header_ms(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
    );
    let body = resp.text().await.unwrap_or_default();

    if !(200..300).contains(&status) {
        return Err(classify_token_exchange_error(
            account_name,
            status,
            &body,
            retry_after_ms,
        ));
    }

    let fresh = parse_token_response(&body, now_unix_secs())?;
    cache_token_for_account(account_name, &clean, fresh.clone());
    tracing::debug!(
        account = display_name(account_name),
        api_base = %fresh.api_base,
        expires_at = fresh.expires_at,
        "GitHub Copilot 短期令牌换票成功"
    );
    Ok(fresh)
}

/// 便捷封装：不带账号名时直接按 `github_token` 换票并缓存。
pub async fn exchange_copilot_token(
    client: &reqwest::Client,
    raw_github_token: &str,
) -> Result<CopilotToken, UpstreamError> {
    resolve_copilot_token(client, "", raw_github_token).await
}

fn classify_token_exchange_error(
    account_name: &str,
    status: u16,
    body: &str,
    retry_after_ms: Option<i64>,
) -> UpstreamError {
    let who = display_name(account_name);
    let brief = extract_error_snippet(body);
    match status {
        401 => UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("GitHub Copilot 账号「{who}」GitHub OAuth Token 无效或已吊销（401）：{brief}"),
        ),
        403 | 404 => {
            let lower = body.to_ascii_lowercase();
            if status == 403 && looks_like_rate_limit(&lower) {
                let mut err = UpstreamError::new(
                    UpstreamKind::RateLimit,
                    429,
                    format!("GitHub Copilot 账号「{who}」换票触发 GitHub 限流：{brief}"),
                );
                if let Some(at) = retry_after_ms {
                    err = err.with_reset_at_ms(at);
                }
                return err;
            }
            UpstreamError::new(
                UpstreamKind::Forbidden,
                403,
                format!("GitHub Copilot 账号「{who}」无有效 Copilot 订阅或组织未授权（{status}）：{brief}"),
            )
        }
        429 => {
            let mut err = UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!("GitHub Copilot 账号「{who}」换票请求过于频繁（429）：{brief}"),
            );
            if let Some(at) = retry_after_ms {
                err = err.with_reset_at_ms(at);
            }
            err
        }
        _ => UpstreamError::new(
            UpstreamKind::Upstream,
            status.max(502),
            format!("GitHub Copilot 账号「{who}」换票失败（HTTP {status}）：{brief}"),
        ),
    }
}

/// 组装发往 Copilot `/chat/completions` 的完整推理请求头。
///
/// - `is_agent_call == false` → `X-Initiator: user`（首轮用户消息）
/// - `is_agent_call == true`  → `X-Initiator: agent`（多轮对话 / 工具调用续写）
pub fn build_chat_headers(copilot_token: &str, is_agent_call: bool) -> Vec<(String, String)> {
    let clean = clean_github_token(copilot_token);
    vec![
        ("Authorization".into(), format!("Bearer {clean}")),
        (
            "Copilot-Integration-Id".into(),
            COPILOT_INTEGRATION_ID.into(),
        ),
        ("Editor-Version".into(), EDITOR_VERSION.into()),
        ("Editor-Plugin-Version".into(), EDITOR_PLUGIN_VERSION.into()),
        ("User-Agent".into(), USER_AGENT.into()),
        ("Openai-Intent".into(), OPENAI_INTENT.into()),
        ("X-Request-Id".into(), Uuid::new_v4().to_string()),
        (
            "X-Initiator".into(),
            if is_agent_call { "agent" } else { "user" }.into(),
        ),
    ]
}

/// 组装推理请求头，并在请求包含图片输入时自动附加 `Copilot-Vision-Request: true`。
pub fn build_chat_headers_with_vision(
    copilot_token: &str,
    is_agent_call: bool,
    has_vision: bool,
) -> Vec<(String, String)> {
    let mut headers = build_chat_headers(copilot_token, is_agent_call);
    if has_vision {
        headers.push(("Copilot-Vision-Request".into(), "true".into()));
    }
    headers
}

/// 基于规范化 [`ChatRequest`] 判断本次请求是否为 Agent 多轮 / 工具调用续写。
///
/// 规则对齐 `copilot-api` / `CLIProxyAPI`：
/// - 只要对话历史中出现 `assistant` 或 `tool` 角色消息，或携带工具调用/工具结果，即判为 `agent`；
/// - 仅包含 `system` + `user` 的首轮纯用户请求判为 `user`。
pub fn is_agent_call_request(request: &ChatRequest) -> bool {
    if !request.messages.is_empty() {
        return request.messages.iter().any(|m| {
            matches!(m.role, Role::Assistant | Role::Tool)
                || !m.tool_calls.is_empty()
                || !m.tool_results.is_empty()
        });
    }
    request
        .raw_inbound
        .as_ref()
        .is_some_and(|raw| is_agent_call_body(&raw.body))
}

/// 基于原始 OpenAI Chat / Anthropic / Responses JSON 请求体判断 `X-Initiator` 是否应为 `agent`。
pub fn is_agent_call_body(body: &Value) -> bool {
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(role) = msg.get("role").and_then(Value::as_str) {
                if role.eq_ignore_ascii_case("assistant")
                    || role.eq_ignore_ascii_case("tool")
                    || role.eq_ignore_ascii_case("function")
                {
                    return true;
                }
            }
            if msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
            {
                return true;
            }
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                if blocks.iter().any(|b| {
                    b.get("type").and_then(Value::as_str).is_some_and(|t| {
                        t.eq_ignore_ascii_case("tool_result") || t.eq_ignore_ascii_case("tool_use")
                    })
                }) {
                    return true;
                }
            }
        }
    }
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        for item in input {
            if let Some(role) = item.get("role").and_then(Value::as_str) {
                if role.eq_ignore_ascii_case("assistant") || role.eq_ignore_ascii_case("tool") {
                    return true;
                }
            }
            if let Some(ty) = item.get("type").and_then(Value::as_str) {
                if ty.eq_ignore_ascii_case("function_call")
                    || ty.eq_ignore_ascii_case("function_call_output")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// 判断规范化请求是否携带图片输入（决定是否附带 `Copilot-Vision-Request: true`）。
pub fn request_has_vision(request: &ChatRequest) -> bool {
    if request
        .messages
        .iter()
        .any(|m| !m.images.is_empty() || m.tool_results.iter().any(|tr| !tr.images.is_empty()))
    {
        return true;
    }
    request
        .raw_inbound
        .as_ref()
        .is_some_and(|raw| body_has_vision(&raw.body))
}

/// 判断 JSON 请求体是否包含图片内容块。
pub fn body_has_vision(body: &Value) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|p| {
                    p.get("type").and_then(Value::as_str).is_some_and(|t| {
                        t.eq_ignore_ascii_case("image_url")
                            || t.eq_ignore_ascii_case("image")
                            || t.eq_ignore_ascii_case("input_image")
                    })
                })
            })
    })
}

/// 单号保守防风控节流（默认 350ms 最小发包间隔），在发往 Copilot 推理端点前调用。
///
/// 使用槽位预约机制：仅在纳秒级同步锁内推进 `next_slot`，绝不跨 `.await` 持锁；
/// 并发突发的多个同号请求会被平滑错峰为间隔 350ms 依次发出。
pub async fn pace_account(account_key: &str) {
    let _ = pace_account_with_interval(account_key, DEFAULT_MIN_PACING_INTERVAL).await;
}

/// 可指定最小间隔的单号节流函数，返回实际等待时长（便于单测确定性验证）。
pub async fn pace_account_with_interval(account_key: &str, min_interval: Duration) -> Duration {
    if min_interval.is_zero() {
        return Duration::ZERO;
    }
    let key = {
        let k = account_key.trim().to_ascii_lowercase();
        if k.is_empty() {
            "_default".to_string()
        } else {
            k
        }
    };
    let wait = {
        let pacer = ACCOUNT_PACER.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = pacer.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if map.len() > 512 {
            let stale_cutoff = now.checked_sub(Duration::from_secs(600));
            if let Some(cutoff) = stale_cutoff {
                map.retain(|_, slot| *slot > cutoff);
            }
        }
        let slot = map.get(&key).copied().unwrap_or(now);
        if slot <= now {
            map.insert(key, now + min_interval);
            Duration::ZERO
        } else {
            let delay = slot.saturating_duration_since(now);
            map.insert(key, slot + min_interval);
            delay
        }
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    wait
}

/// 将跨平台常见模型名 / 别名 / 日期快照规整为 GitHub Copilot 上游认可的模型 ID。
///
/// 例如：
/// - `claude-sonnet-4-5` / `claude-sonnet-4-6` / `claude-sonnet-4-5-20250929` → `claude-sonnet-4.5`
/// - `claude-opus-4-5` / `claude-opus-4-6` / `claude-opus-4-5-20251101` → `claude-opus-4.5`
/// - `gpt-4-1` / `gpt-4.1-2025-04-14` → `gpt-4.1`
/// - `gemini-2-5-pro` / `gemini-2.5-pro-preview` → `gemini-2.5-pro`
/// - 未知模型保持去掉前缀后的原样透传，兼容 Copilot 后续新上模型。
pub fn normalize_copilot_model(model: &str) -> String {
    let mut s = model.trim();
    for prefix in COPILOT_PREFIXES
        .iter()
        .copied()
        .chain(std::iter::once("provider/"))
    {
        if s.len() >= prefix.len()
            && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            s = s[prefix.len()..].trim();
            break;
        }
    }
    // 去掉 Anthropic `[1m]` 扩展标记
    if let Some(stripped) = s.strip_suffix("[1m]").or_else(|| s.strip_suffix("[1M]")) {
        s = stripped.trim();
    }
    let lower = s.to_ascii_lowercase();

    // Claude 4.5 / 4.6 系列（Copilot 上游使用点号版本号）
    if lower == "claude-sonnet-4-5"
        || lower == "claude-sonnet-4.5"
        || lower.starts_with("claude-sonnet-4-5-")
        || lower.starts_with("claude-sonnet-4.5-")
        || lower == "claude-4.5-sonnet"
        || lower == "claude-4-5-sonnet"
        || lower == "claude-sonnet-4-6"
        || lower == "claude-sonnet-4.6"
        || lower.starts_with("claude-sonnet-4-6-")
        || lower.starts_with("claude-sonnet-4.6-")
        || lower == "claude-4.6-sonnet"
        || lower == "claude-4-6-sonnet"
    {
        return "claude-sonnet-4.5".to_string();
    }
    if lower == "claude-opus-4-5"
        || lower == "claude-opus-4.5"
        || lower.starts_with("claude-opus-4-5-")
        || lower.starts_with("claude-opus-4.5-")
        || lower == "claude-4.5-opus"
        || lower == "claude-4-5-opus"
        || lower == "claude-opus-4-6"
        || lower == "claude-opus-4.6"
        || lower.starts_with("claude-opus-4-6-")
        || lower.starts_with("claude-opus-4.6-")
        || lower == "claude-4.6-opus"
        || lower == "claude-4-6-opus"
    {
        return "claude-opus-4.5".to_string();
    }
    if lower == "claude-haiku-4-5"
        || lower == "claude-haiku-4.5"
        || lower.starts_with("claude-haiku-4-5-")
        || lower.starts_with("claude-haiku-4.5-")
        || lower == "claude-4.5-haiku"
        || lower == "claude-4-5-haiku"
    {
        return "claude-haiku-4.5".to_string();
    }
    if lower == "claude-sonnet-4"
        || lower == "claude-sonnet-4-0"
        || lower == "claude-sonnet-4.0"
        || lower == "claude-4-sonnet"
        || lower.starts_with("claude-sonnet-4-20")
    {
        return "claude-sonnet-4".to_string();
    }
    if lower == "claude-3-7-sonnet-thought" || lower == "claude-3.7-sonnet-thought" {
        return "claude-3.7-sonnet-thought".to_string();
    }
    if lower == "claude-3-7-sonnet"
        || lower == "claude-3.7-sonnet"
        || lower.starts_with("claude-3-7-sonnet-")
        || lower.starts_with("claude-3.7-sonnet-")
    {
        return "claude-3.7-sonnet".to_string();
    }
    if lower == "claude-3-5-sonnet"
        || lower == "claude-3.5-sonnet"
        || lower.starts_with("claude-3-5-sonnet-")
        || lower.starts_with("claude-3.5-sonnet-")
    {
        return "claude-3.5-sonnet".to_string();
    }

    // OpenAI GPT / o-series
    if lower == "gpt-5"
        || lower == "gpt-5-chat"
        || lower == "gpt-5-chat-latest"
        || lower.starts_with("gpt-5-20")
    {
        return "gpt-5".to_string();
    }
    if lower == "gpt-4.1" || lower == "gpt-4-1" || lower.starts_with("gpt-4.1-20") {
        return "gpt-4.1".to_string();
    }
    if lower == "gpt-4o" || lower == "gpt-4o-latest" || lower.starts_with("gpt-4o-20") {
        return "gpt-4o".to_string();
    }
    if lower == "gpt-4o-mini" || lower.starts_with("gpt-4o-mini-20") {
        return "gpt-4o-mini".to_string();
    }
    if lower == "o3-mini" || lower.starts_with("o3-mini-20") {
        return "o3-mini".to_string();
    }
    if lower == "o4-mini" || lower.starts_with("o4-mini-20") {
        return "o4-mini".to_string();
    }

    // Google Gemini
    if lower == "gemini-2.5-pro"
        || lower == "gemini-2-5-pro"
        || lower.starts_with("gemini-2.5-pro-")
        || lower.starts_with("gemini-2-5-pro-")
    {
        return "gemini-2.5-pro".to_string();
    }

    s.to_string()
}

/// 识别 GitHub Copilot 推理接口的专属 HTTP 错误并做精细处置：
///
/// - **401**：立即驱逐该账号的 Copilot 短期令牌缓存（以便下次请求重换），返回 `UpstreamKind::Auth`；
/// - **402**：额度/账单耗尽 → `UpstreamKind::Quota`；
/// - **403**：精准区分内容安全拦截（`BadRequest`，不罚账号）、模型未启用（`ModelUnsupported`，仅冷该模型）、
///   配额/月度高级请求耗尽（`Quota`）、无 Copilot 订阅或组织策略拒绝（`Forbidden`）；
/// - **429**：精准区分硬配额耗尽（`Quota`）与软限流/并发突发（`RateLimit`，仅单模型短冷却，不误杀账号）；
/// - **400/404 模型不支持**：返回 `UpstreamKind::ModelUnsupported`；
/// - 其余状态码返回 `None`，交给 `wire.rs` 通用逻辑兜底。
pub fn classify_copilot_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let who = display_name(name);
    let lower = body.to_ascii_lowercase();
    let snippet = extract_error_snippet(body);

    match status {
        401 => {
            let evicted = evict_account_token(name) | evict_cached_token(name);
            tracing::debug!(
                account = who,
                evicted,
                "GitHub Copilot 返回 401，已驱逐短期令牌缓存"
            );
            Some(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!(
                    "GitHub Copilot 账号「{who}」短期令牌失效（401），已清除缓存待重换：{snippet}"
                ),
            ))
        }
        402 => Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("GitHub Copilot 账号「{who}」配额已耗尽或账单受限（402）：{snippet}"),
        )),
        403 => {
            if looks_like_content_filter(&lower) {
                return Some(UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("GitHub Copilot 触发内容安全策略拦截（未罚账号）：{snippet}"),
                ));
            }
            if looks_like_model_unsupported(&lower) {
                return Some(UpstreamError::new(
                    UpstreamKind::ModelUnsupported,
                    403,
                    format!("GitHub Copilot 账号「{who}」当前套餐或组织未启用该模型：{snippet}"),
                ));
            }
            if looks_like_quota_exhausted(&lower) {
                return Some(UpstreamError::new(
                    UpstreamKind::Quota,
                    403,
                    format!("GitHub Copilot 账号「{who}」高级请求配额已用尽（403）：{snippet}"),
                ));
            }
            if looks_like_no_subscription(&lower) {
                return Some(UpstreamError::new(
                    UpstreamKind::Forbidden,
                    403,
                    format!(
                        "GitHub Copilot 账号「{who}」无有效 Copilot 订阅或已被组织禁用：{snippet}"
                    ),
                ));
            }
            Some(UpstreamError::new(
                UpstreamKind::Forbidden,
                403,
                format!("GitHub Copilot 账号「{who}」访问被拒（403）：{snippet}"),
            ))
        }
        429 => {
            if looks_like_quota_exhausted(&lower) {
                return Some(UpstreamError::new(
                    UpstreamKind::Quota,
                    429,
                    format!("GitHub Copilot 账号「{who}」配额已耗尽（429）：{snippet}"),
                ));
            }
            let mut err = UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!("GitHub Copilot 账号「{who}」触发软限流（429，不罚整号）：{snippet}"),
            );
            if let Some(at) = extract_body_retry_at_ms(body) {
                err = err.with_reset_at_ms(at);
            }
            Some(err)
        }
        404 if looks_like_model_unsupported(&lower) || lower.contains("model") => {
            Some(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                404,
                format!("GitHub Copilot 账号「{who}」不支持该模型（404）：{snippet}"),
            ))
        }
        400 if looks_like_model_unsupported(&lower) => Some(UpstreamError::new(
            UpstreamKind::ModelUnsupported,
            400,
            format!("GitHub Copilot 账号「{who}」不支持该模型（400）：{snippet}"),
        )),
        _ => None,
    }
}

/// 与 [`classify_copilot_error`] 相同，但在 401 时同时按 `raw_github_token` 哈希精准驱逐缓存
/// （适用于账号刚改名或未通过账号名索引的场景）。
pub fn classify_copilot_error_with_token(
    name: &str,
    raw_github_token: &str,
    status: u16,
    body: &str,
) -> Option<UpstreamError> {
    if status == 401 {
        let _ = evict_cached_token(raw_github_token);
    }
    classify_copilot_error(name, status, body)
}

fn display_name(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "copilot"
    } else {
        trimmed
    }
}

fn looks_like_no_subscription(lower: &str) -> bool {
    [
        "no copilot",
        "no active subscription",
        "no subscription",
        "not have access to copilot",
        "copilot subscription",
        "copilot is disabled",
        "disabled by your organization",
        "not licensed",
        "no seat",
        "access to copilot",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn looks_like_quota_exhausted(lower: &str) -> bool {
    [
        "quota",
        "monthly limit",
        "premium request",
        "usage limit",
        "spending limit",
        "billing",
        "free_tier_limit",
        "free tier limit",
        "exceeded your copilot",
        "exhausted",
        "out of credits",
        "limit reached for this billing",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn looks_like_rate_limit(lower: &str) -> bool {
    [
        "rate limit",
        "secondary rate limit",
        "too many requests",
        "slow down",
        "throttl",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn looks_like_model_unsupported(lower: &str) -> bool {
    [
        "model_not_supported",
        "model is not supported",
        "unsupported model",
        "model_not_found",
        "unknown model",
        "model not enabled",
        "not enabled for your",
        "model access",
        "does not have access to model",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn looks_like_content_filter(lower: &str) -> bool {
    [
        "content_filter",
        "responsible ai",
        "content management policy",
        "prompt was filtered",
        "response was filtered",
        "off_topic",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn parse_retry_after_header_ms(header: Option<&str>) -> Option<i64> {
    let secs = header?.trim().parse::<f64>().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(now_unix_ms().saturating_add((secs * 1000.0) as i64))
}

fn extract_body_retry_at_ms(body: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(body).ok()?;
    let secs = v
        .get("retry_after")
        .or_else(|| v.pointer("/error/retry_after"))
        .and_then(|x| x.as_f64().or_else(|| x.as_i64().map(|n| n as f64)))?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(now_unix_ms().saturating_add((secs * 1000.0) as i64))
}

fn extract_error_snippet(body: &str) -> String {
    let extracted = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .or_else(|| v.get("error_description"))
                .or_else(|| v.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.trim().to_string());
    let single_line: String = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return "无详细错误信息".to_string();
    }
    let mut out: String = single_line.chars().take(180).collect();
    if single_line.chars().count() > 180 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::{Message, ToolCall, ToolResult};
    use serde_json::json;

    #[test]
    fn clean_github_token_strips_bearer_and_token_prefixes() {
        assert_eq!(clean_github_token("ghu_abc123"), "ghu_abc123");
        assert_eq!(clean_github_token("  Bearer ghu_abc123  "), "ghu_abc123");
        assert_eq!(clean_github_token("bearer   gho_xyz789"), "gho_xyz789");
        assert_eq!(clean_github_token("token gho_xyz789"), "gho_xyz789");
        assert_eq!(
            clean_github_token("TOKEN  github_pat_11AA22BB"),
            "github_pat_11AA22BB"
        );
        assert_eq!(clean_github_token("Bearer token ghu_double"), "ghu_double");
        // 不带空格的 token_ 前缀不能误剥离
        assert_eq!(clean_github_token("token_raw_value"), "token_raw_value");
        assert!(is_github_oauth_token("Bearer ghu_abc123"));
        assert!(is_github_oauth_token("token gho_xyz"));
        assert!(is_github_oauth_token("github_pat_123"));
        assert!(!is_github_oauth_token("sk-openai-123"));
    }

    #[test]
    fn token_exchange_headers_match_vscode_copilot_profile() {
        let headers = build_token_exchange_headers("Bearer ghu_secret_123");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Authorization"), Some("token ghu_secret_123"));
        assert_eq!(get("Accept"), Some("application/json"));
        assert_eq!(get("Editor-Version"), Some("vscode/1.99.3"));
        assert_eq!(get("Editor-Plugin-Version"), Some("copilot-chat/0.26.7"));
        assert_eq!(get("User-Agent"), Some("GitHubCopilotChat/0.26.7"));
    }

    #[test]
    fn parse_token_response_preserves_endpoints_and_refresh_margin() {
        let now = 1_750_000_000i64;
        let parsed = parse_token_response(
            r#"{
                "token": "tid=abc;exp=1750001800",
                "expires_at": 1750001800,
                "refresh_in": 1500,
                "endpoints": { "api": "https://api.business.githubcopilot.com/" }
            }"#,
            now,
        )
        .expect("valid token response");
        assert_eq!(parsed.token, "tid=abc;exp=1750001800");
        assert_eq!(parsed.api_base, "https://api.business.githubcopilot.com");
        assert_eq!(
            parsed.chat_completions_url(),
            "https://api.business.githubcopilot.com/chat/completions"
        );
        assert!(parsed.is_usable(now));
        // 距离过期仅剩 120s 时应触发提前刷新
        assert!(!parsed.is_usable(1_750_001_680));
        assert!(parsed.is_usable(1_750_001_679));

        // 缺少 endpoints.api 时回退默认个体端点
        let fallback = parse_token_response(r#"{"token":"tid=fallback","refresh_in":900}"#, now)
            .expect("fallback response");
        assert_eq!(fallback.api_base, COPILOT_DEFAULT_API_BASE);
        assert_eq!(fallback.expires_at, now + 900);

        // Debug 输出不得泄露 token 明文
        let dbg = format!("{parsed:?}");
        assert!(!dbg.contains("tid=abc"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn build_chat_headers_sets_initiator_and_required_headers() {
        let user_headers = build_chat_headers("tid=short_tok", false);
        fn get<'a>(hdrs: &'a [(String, String)], k: &str) -> Option<&'a str> {
            hdrs.iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        }
        assert_eq!(
            get(&user_headers, "Authorization"),
            Some("Bearer tid=short_tok")
        );
        assert_eq!(
            get(&user_headers, "Copilot-Integration-Id"),
            Some("vscode-chat")
        );
        assert_eq!(get(&user_headers, "Editor-Version"), Some("vscode/1.99.3"));
        assert_eq!(
            get(&user_headers, "Editor-Plugin-Version"),
            Some("copilot-chat/0.26.7")
        );
        assert_eq!(
            get(&user_headers, "User-Agent"),
            Some("GitHubCopilotChat/0.26.7")
        );
        assert_eq!(
            get(&user_headers, "Openai-Intent"),
            Some("conversation-panel")
        );
        assert_eq!(get(&user_headers, "X-Initiator"), Some("user"));
        let req_id = get(&user_headers, "X-Request-Id").expect("X-Request-Id present");
        assert!(Uuid::parse_str(req_id).is_ok());

        let agent_headers = build_chat_headers_with_vision("Bearer tid=short_tok", true, true);
        assert_eq!(
            get(&agent_headers, "Authorization"),
            Some("Bearer tid=short_tok")
        );
        assert_eq!(get(&agent_headers, "X-Initiator"), Some("agent"));
        assert_eq!(get(&agent_headers, "Copilot-Vision-Request"), Some("true"));
    }

    #[test]
    fn detects_agent_vs_user_initiator_from_request_and_body() {
        // 首轮 system + user -> user
        let first_turn = ChatRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![
                Message::text(Role::System, "You are helpful."),
                Message::text(Role::User, "Explain Rust borrowing."),
            ],
            ..ChatRequest::default()
        };
        assert!(!is_agent_call_request(&first_turn));

        // 多轮含 assistant -> agent
        let multi_turn = ChatRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![
                Message::text(Role::User, "Hi"),
                Message::text(Role::Assistant, "Hello!"),
                Message::text(Role::User, "Continue"),
            ],
            ..ChatRequest::default()
        };
        assert!(is_agent_call_request(&multi_turn));

        // 含工具调用或工具结果 -> agent
        let mut tool_msg = Message::text(Role::Tool, "");
        tool_msg.tool_results.push(ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "read_file".into(),
            text: "ok".into(),
            is_error: false,
            images: Vec::new(),
        });
        let tool_req = ChatRequest {
            messages: vec![Message::text(Role::User, "check"), tool_msg],
            ..ChatRequest::default()
        };
        assert!(is_agent_call_request(&tool_req));

        let mut call_msg = Message::text(Role::User, "");
        call_msg.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "ls".into(),
            arguments: "{}".into(),
        });
        assert!(is_agent_call_request(&ChatRequest {
            messages: vec![call_msg],
            ..ChatRequest::default()
        }));

        // JSON body 判定
        assert!(!is_agent_call_body(&json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hello"}
            ]
        })));
        assert!(is_agent_call_body(&json!({
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "user", "content": "next"}
            ]
        })));
        assert!(is_agent_call_body(&json!({
            "messages": [
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "done"}]}
            ]
        })));
    }

    #[test]
    fn normalizes_copilot_model_aliases() {
        assert_eq!(COPILOT_DEFAULT_MODELS.len(), 7);
        assert_eq!(
            normalize_copilot_model("claude-sonnet-4-5"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_copilot_model("claude-sonnet-4-6"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_copilot_model("copilot/claude-sonnet-4-5-20250929[1m]"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_copilot_model("claude-opus-4-5"),
            "claude-opus-4.5"
        );
        assert_eq!(
            normalize_copilot_model("claude-opus-4-6"),
            "claude-opus-4.5"
        );
        assert_eq!(normalize_copilot_model("gpt-5"), "gpt-5");
        assert_eq!(normalize_copilot_model("gpt-5-2025-08-07"), "gpt-5");
        assert_eq!(normalize_copilot_model("gpt-4-1"), "gpt-4.1");
        assert_eq!(normalize_copilot_model("gpt-4.1-2025-04-14"), "gpt-4.1");
        assert_eq!(normalize_copilot_model("gpt-4o-2024-11-20"), "gpt-4o");
        assert_eq!(normalize_copilot_model("gemini-2-5-pro"), "gemini-2.5-pro");
        assert_eq!(
            normalize_copilot_model("gemini-2.5-pro-preview"),
            "gemini-2.5-pro"
        );
        assert_eq!(normalize_copilot_model("o3-mini-2025-01-31"), "o3-mini");
        // 未知新模型保持透传
        assert_eq!(
            normalize_copilot_model("copilot/gpt-5.3-codex"),
            "gpt-5.3-codex"
        );
    }

    #[test]
    fn classifies_401_402_403_429_errors_and_evicts_cache_on_401() {
        let acct_a = "copilot-unit-evict-a";
        let tok_a = "ghu_unit_evict_token_alpha_001";
        let acct_b = "copilot-unit-evict-b";
        let tok_b = "ghu_unit_evict_token_beta_002";
        let future_exp = now_unix_secs() + 3600;

        cache_token_for_account(
            acct_a,
            tok_a,
            CopilotToken {
                token: "tid=alpha".into(),
                api_base: COPILOT_DEFAULT_API_BASE.into(),
                expires_at: future_exp,
                refresh_in: Some(1500),
            },
        );
        cache_token_for_account(
            acct_b,
            tok_b,
            CopilotToken {
                token: "tid=beta".into(),
                api_base: COPILOT_DEFAULT_API_BASE.into(),
                expires_at: future_exp,
                refresh_in: Some(1500),
            },
        );
        assert!(get_cached_token(tok_a).is_some());
        assert!(get_cached_token(tok_b).is_some());

        // 401：返回 Auth 且仅驱逐 acct_a 的缓存，不影响 acct_b
        let e401 = classify_copilot_error(acct_a, 401, r#"{"error":{"message":"token expired"}}"#)
            .expect("401 classified");
        assert_eq!(e401.kind, UpstreamKind::Auth);
        assert_eq!(e401.status, 401);
        assert!(get_cached_token(tok_a).is_none());
        assert!(get_cached_token(tok_b).is_some());

        // 清理 acct_b
        assert!(evict_account_token(acct_b));
        assert!(get_cached_token(tok_b).is_none());

        // 402：配额耗尽
        let e402 = classify_copilot_error(acct_a, 402, r#"{"message":"Payment required"}"#)
            .expect("402 classified");
        assert_eq!(e402.kind, UpstreamKind::Quota);
        assert_eq!(e402.status, 402);

        // 403 无 Copilot 订阅 -> Forbidden
        let e403_nosub = classify_copilot_error(
            acct_a,
            403,
            r#"{"message":"User does not have access to Copilot"}"#,
        )
        .expect("403 no sub");
        assert_eq!(e403_nosub.kind, UpstreamKind::Forbidden);

        // 403 高级请求配额耗尽 -> Quota
        let e403_quota = classify_copilot_error(
            acct_a,
            403,
            r#"{"error":{"message":"You have exceeded your Copilot premium request monthly limit"}}"#,
        )
        .expect("403 quota");
        assert_eq!(e403_quota.kind, UpstreamKind::Quota);

        // 403 模型未启用 -> ModelUnsupported（只冷模型不杀号）
        let e403_model = classify_copilot_error(
            acct_a,
            403,
            r#"{"error":{"message":"The requested model is not supported for your plan"}}"#,
        )
        .expect("403 model");
        assert_eq!(e403_model.kind, UpstreamKind::ModelUnsupported);

        // 403 内容安全拦截 -> BadRequest（不罚账号）
        let e403_filter = classify_copilot_error(
            acct_a,
            403,
            r#"{"error":{"code":"content_filter","message":"The prompt was filtered by Responsible AI"}}"#,
        )
        .expect("403 filter");
        assert_eq!(e403_filter.kind, UpstreamKind::BadRequest);
        assert!(!e403_filter.kind.blames_account());

        // 429 软限流 -> RateLimit（不误杀账号），并解析 retry_after
        let e429_soft = classify_copilot_error(
            acct_a,
            429,
            r#"{"error":{"message":"You have exceeded a secondary rate limit. Please wait."},"retry_after":12}"#,
        )
        .expect("429 soft");
        assert_eq!(e429_soft.kind, UpstreamKind::RateLimit);
        assert!(e429_soft.reset_at_ms.is_some());

        // 429 配额耗尽 -> Quota
        let e429_quota = classify_copilot_error(
            acct_a,
            429,
            r#"{"error":{"message":"Monthly quota exhausted for Copilot free tier"}}"#,
        )
        .expect("429 quota");
        assert_eq!(e429_quota.kind, UpstreamKind::Quota);

        // 502 不拦截，交给 wire.rs 通用处理
        assert!(classify_copilot_error(acct_a, 502, "bad gateway").is_none());
    }

    #[tokio::test]
    async fn pacing_enforces_min_interval_per_account() {
        let interval = Duration::from_millis(45);
        let acct_a = "copilot-pace-unit-a";
        let acct_b = "copilot-pace-unit-b";

        let first = pace_account_with_interval(acct_a, interval).await;
        assert_eq!(first, Duration::ZERO);

        // 不同账号互不阻塞
        let other = pace_account_with_interval(acct_b, interval).await;
        assert_eq!(other, Duration::ZERO);

        // 同账号立即续发会被节流
        let t0 = Instant::now();
        let waited = pace_account_with_interval(acct_a, interval).await;
        assert!(waited > Duration::ZERO);
        assert!(t0.elapsed() >= Duration::from_millis(25));
    }
}
