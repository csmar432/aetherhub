//! 通义 Qwen Code CLI（`qwen-code`）OAuth 原生协议与账号池引擎。
//!
//! 对齐 Qwen Code CLI（`QwenCode/0.14.0`）协议与安全规范：
//!
//! - **账号隔离的 `device_id`**：优先使用凭证内 `device_id`，缺失时按
//!   `SHA256("aetherhub-qwen-code-device:" + account_key)[..16]` 派生稳定 32 位小写 hex；
//! - **SSRF 安全的 `effective_base_url`**：仅在显式配置 `provider_base_url` 为
//!   `http://127.0.0.1:<port>` / `http://localhost:<port>`（本地 mock/relay）时放行 HTTP 回环；
//!   来自凭证的 `resource_url` 严格限制为 `https://`（或省略协议自动补 `https://`）且域名必须是
//!   `qwen.ai`、`*.qwen.ai` 或 `*.aliyuncs.com`，拒绝私有 IP、userinfo 与任意外部域名；
//! - **RFC 8628 Device Code OAuth + PKCE S256**：支持发起授权、轮询换票、取消会话及防跨身份覆写落库；
//! - **单飞（Single-Flight）OAuth 续期**：在到期前 600s 或上游返回 401 时经账号级锁刷新令牌，
//!   并在锁内重读 SQLite 避免并发重放一次性 `refresh_token`；
//! - **本机 CLI 一键探测与导入**：读取 `~/.qwen/oauth_creds.json`（支持 `AETHERHUB_QWEN_HOME` 覆盖）。

use super::common::{
    async_lock_for, jwt_claim_identity, now_unix_ms, sha256_hex, short_identity_suffix,
    strip_bearer, upsert_local_pool_provider_with_identity, user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{
    self, ApiFormat, AuthField, Endpoint, KeyProvider, KeyProviderInput,
};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://portal.qwen.ai/v1";
pub const WEBSITE: &str = "https://chat.qwen.ai";
pub const OAUTH_DEVICE_CODE_URL: &str = "https://chat.qwen.ai/api/v1/oauth2/device/code";
pub const OAUTH_TOKEN_URL: &str = "https://chat.qwen.ai/api/v1/oauth2/token";
pub const OAUTH_CLIENT_ID: &str = "f0304373b74a44d2b584a3fb70ca9e56";
pub const OAUTH_SCOPE: &str = "openid profile email model.completion";
pub const CLI_VERSION: &str = "0.14.0";
pub const LOCAL_PROVIDER_NAME: &str = "Qwen Code CLI";

/// 到期前 600 秒触发 OAuth 自动续期。
pub const REFRESH_MARGIN_SECS: i64 = 600;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const DEVICE_AUTH_TTL_FALLBACK_SECS: u64 = 600;
const DEVICE_POLL_INTERVAL_DEFAULT_SECS: u64 = 5;
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const QWEN_HOME_ENV_OVERRIDE: &str = "AETHERHUB_QWEN_HOME";

pub const DEFAULT_MODELS: &[&str] = &[
    "qwen3-coder-plus",
    "qwen3.8-coder-plus",
    "qwen3.8-max",
    "qwen3.8-flash",
    "qwen-vl-max",
    "coder-model",
    "vision-model",
];

/// Qwen Code CLI OAuth 凭证（兼容 `~/.qwen/oauth_creds.json` 与裸 Bearer Token）。
#[derive(Clone, PartialEq, Eq)]
pub struct QwenCodeCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: Option<String>,
    pub resource_url: Option<String>,
    /// 过期时间戳（Unix 毫秒）。
    pub expiry_date: Option<i64>,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub device_id: Option<String>,
}

impl fmt::Debug for QwenCodeCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QwenCodeCredentials")
            .field(
                "access_token",
                if self.access_token.is_empty() {
                    &"<empty>"
                } else {
                    &"[REDACTED]"
                },
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_type", &self.token_type)
            .field("resource_url", &self.resource_url)
            .field("expiry_date", &self.expiry_date)
            .field("email", &self.email)
            .field("user_id", &self.user_id)
            .field("device_id", &self.device_id)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawQwenCodeJson {
    #[serde(alias = "accessToken", alias = "token")]
    access_token: Option<String>,
    #[serde(alias = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(alias = "tokenType")]
    token_type: Option<String>,
    #[serde(alias = "resourceUrl", alias = "base_url", alias = "baseUrl")]
    resource_url: Option<String>,
    #[serde(alias = "expiryDate", alias = "expires_at", alias = "expiresAt")]
    expiry_date: Option<Value>,
    email: Option<String>,
    #[serde(alias = "userId", alias = "uid")]
    user_id: Option<Value>,
    #[serde(alias = "deviceId")]
    device_id: Option<String>,
}

impl QwenCodeCredentials {
    /// 解析 `~/.qwen/oauth_creds.json`（兼容 snake_case / camelCase 与秒/毫秒时间戳）或裸 Bearer 字符串。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<RawQwenCodeJson>(trimmed) {
                let access_token = parsed
                    .access_token
                    .map(|s| strip_bearer(&s))
                    .unwrap_or_default();
                let refresh_token = parsed
                    .refresh_token
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let token_type = parsed
                    .token_type
                    .map(|s| sanitize_ascii_header(&s, ""))
                    .filter(|s| !s.is_empty());
                let resource_url = parsed
                    .resource_url
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let expiry_date = parsed.expiry_date.as_ref().and_then(parse_timestamp_ms);
                let email = parsed
                    .email
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let user_id = parsed.user_id.as_ref().and_then(value_as_non_empty_string);
                let device_id = parsed
                    .device_id
                    .map(|s| sanitize_ascii_header(&s, ""))
                    .filter(|s| !s.is_empty());
                return Self {
                    access_token,
                    refresh_token,
                    token_type,
                    resource_url,
                    expiry_date,
                    email,
                    user_id,
                    device_id,
                };
            }
        }
        Self {
            access_token: strip_bearer(trimmed),
            refresh_token: None,
            token_type: None,
            resource_url: None,
            expiry_date: None,
            email: None,
            user_id: None,
            device_id: None,
        }
    }

    /// 尝试从 JWT `access_token` payload 中读取 `exp`（Unix 毫秒）。
    pub fn jwt_exp_ms(&self) -> Option<i64> {
        let payload = self.access_token.trim().split('.').nth(1)?;
        if payload.is_empty() {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
        let v: Value = serde_json::from_slice(&bytes).ok()?;
        v.get("exp").and_then(parse_timestamp_ms)
    }

    /// 优先信任 JWT 自身 `exp`（Unix 毫秒），缺失时回退 JSON `expiry_date`。
    pub fn effective_expires_at_ms(&self) -> Option<i64> {
        self.jwt_exp_ms().or(self.expiry_date)
    }

    /// 判断是否需要 OAuth 刷新（缺 `access_token` 或距过期不足 600 秒）。
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh_at_with_margin(now_unix_ms(), REFRESH_MARGIN_SECS)
    }

    fn needs_refresh_at_with_margin(&self, now_ms: i64, margin_secs: i64) -> bool {
        if self.access_token.trim().is_empty() {
            return true;
        }
        match self.effective_expires_at_ms() {
            Some(exp_ms) => now_ms.saturating_add(margin_secs.saturating_mul(1000)) >= exp_ms,
            None => false,
        }
    }

    /// 计算 SSRF 安全的上游推理 `base_url`：
    /// 1. 显式配置的 `provider_base_url` 若为 `http://127.0.0.1:<port>...` / `http://localhost:<port>...`
    ///    （或 `http://[::1]:<port>...`），直接放行以便本地 mock E2E 与本机中继使用；
    /// 2. 否则若 `self.resource_url` 非空，仅当协议为 `https`（或省略）且域名为
    ///    `qwen.ai` / `*.qwen.ai` / `*.aliyuncs.com` 时规整采纳；
    /// 3. 其余情况回退到同样通过白名单校验的 `provider_base_url` 或 `DEFAULT_BASE_URL`。
    pub fn effective_base_url(&self, provider_base_url: Option<&str>) -> String {
        if let Some(raw_provider) = provider_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(loopback) = is_local_loopback_http(raw_provider) {
                return loopback;
            }
        }
        if let Some(raw_res) = self
            .resource_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(valid) = sanitize_qwen_resource_url(raw_res) {
                return valid;
            }
        }
        if let Some(raw_provider) = provider_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(valid) = sanitize_qwen_resource_url(raw_provider) {
                return valid;
            }
        }
        DEFAULT_BASE_URL.to_string()
    }

    /// 返回该账号应使用的 `device_id`：优先使用凭证内值，缺失时按 `account_key` 确定性派生。
    pub fn effective_device_id(&self, account_key: &str) -> String {
        if let Some(id) = self
            .device_id
            .as_deref()
            .map(|s| sanitize_ascii_header(s, ""))
            .filter(|s| !s.is_empty())
        {
            return id;
        }
        derive_device_id(account_key)
    }

    /// 序列化为清洗后的 JSON 凭证，写入 `KeyProvider` 密文库。
    pub fn to_cleaned_json(&self) -> String {
        let mut obj = serde_json::Map::new();
        if !self.access_token.is_empty() {
            obj.insert(
                "access_token".into(),
                Value::String(self.access_token.clone()),
            );
        }
        if let Some(rt) = &self.refresh_token {
            obj.insert("refresh_token".into(), Value::String(rt.clone()));
        }
        if let Some(tt) = &self.token_type {
            obj.insert("token_type".into(), Value::String(tt.clone()));
        }
        if let Some(res) = &self.resource_url {
            if let Some(valid) = sanitize_qwen_resource_url(res) {
                obj.insert("resource_url".into(), Value::String(valid));
            }
        }
        if let Some(exp) = self.effective_expires_at_ms() {
            obj.insert("expiry_date".into(), json!(exp));
        }
        if let Some(email) = &self.email {
            obj.insert("email".into(), Value::String(email.clone()));
        }
        if let Some(uid) = &self.user_id {
            obj.insert("user_id".into(), Value::String(uid.clone()));
        }
        if let Some(dev) = &self.device_id {
            obj.insert("device_id".into(), Value::String(dev.clone()));
        }
        Value::Object(obj).to_string()
    }
}

/// 自由函数形式，便于跨模块按契约直接调用 `effective_base_url(&creds, provider_base_url)`。
pub fn effective_base_url(creds: &QwenCodeCredentials, provider_base_url: Option<&str>) -> String {
    creds.effective_base_url(provider_base_url)
}

/// 按账号稳定派生 32 位小写 hex `device_id`。
pub fn derive_device_id(account_key: &str) -> String {
    let hex = sha256_hex(format!("aetherhub-qwen-code-device:{}", account_key.trim()).as_bytes());
    hex[..32].to_string()
}

fn resolve_device_id(
    creds: &QwenCodeCredentials,
    pinned_device_id: Option<&str>,
    account_key: &str,
) -> String {
    if let Some(id) = creds
        .device_id
        .as_deref()
        .map(|s| sanitize_ascii_header(s, ""))
        .filter(|s| !s.is_empty())
    {
        return id;
    }
    if let Some(pin) = pinned_device_id
        .map(|s| sanitize_ascii_header(s, ""))
        .filter(|s| !s.is_empty())
    {
        return pin;
    }
    creds.effective_device_id(account_key)
}

/// 构造 Qwen Code CLI 上游推理所需请求头（全部强制可打印 ASCII）。
pub fn request_headers(creds: &QwenCodeCredentials, scope_key: &str) -> Vec<(String, String)> {
    let pinned = crate::outbound::pinned_machine_id_for_scope(scope_key)
        .map(|s| sanitize_ascii_header(&s, ""))
        .filter(|s| !s.is_empty());
    let device_id = resolve_device_id(creds, pinned.as_deref(), scope_key);
    let ua = format!("QwenCode/{CLI_VERSION}");
    let mut headers = vec![
        ("User-Agent".to_string(), ua.clone()),
        ("X-DashScope-AuthType".to_string(), "qwen-oauth".to_string()),
        ("X-DashScope-UserAgent".to_string(), ua),
        ("X-DashScope-CacheControl".to_string(), "enable".to_string()),
        ("X-Device-Id".to_string(), device_id),
    ];
    let clean_tok = sanitize_ascii_header(&strip_bearer(&creds.access_token), "");
    if !clean_tok.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {clean_tok}")));
    }
    headers
}

// ---------- SSRF 防护与 URL 规范化 ----------

fn is_allowed_qwen_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty()
        || h.starts_with('[')
        || h.starts_with('.')
        || h.ends_with('.')
        || h.contains("..")
        || h.parse::<IpAddr>().is_ok()
    {
        return false;
    }
    h == "qwen.ai" || h.ends_with(".qwen.ai") || h.ends_with(".aliyuncs.com")
}

fn is_local_loopback_http(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1");
    if is_loopback && parsed.port().is_some() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn sanitize_qwen_resource_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else if trimmed.starts_with("//") {
        return None;
    } else {
        format!("https://{trimmed}")
    };
    let parsed = reqwest::Url::parse(&candidate).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_allowed_qwen_host(host) {
        return None;
    }
    let host_lower = host.to_ascii_lowercase();
    let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let raw_path = parsed.path().trim_end_matches('/');
    let path = if raw_path.is_empty() {
        "/v1".to_string()
    } else {
        raw_path.to_string()
    };
    Some(format!("https://{host_lower}{port_part}{path}"))
}

fn resolve_token_url(base_url: &str) -> String {
    if let Some(loopback) = is_local_loopback_http(base_url) {
        let lower = loopback.to_ascii_lowercase();
        if lower.ends_with("/api/v1/oauth2/token") || lower.ends_with("/oauth2/token") {
            return loopback;
        }
        if let Ok(parsed) = reqwest::Url::parse(&loopback) {
            if let Some(port) = parsed.port() {
                if let Some(host) = parsed.host_str() {
                    return format!("http://{host}:{port}/api/v1/oauth2/token");
                }
            }
        }
    }
    OAUTH_TOKEN_URL.to_string()
}

fn models_url_for_base_url(base_url: &str) -> String {
    key_providers::endpoint(base_url, ApiFormat::QwenCode, Endpoint::Models)
}

// ---------- 错误分类 ----------

fn is_normal_completion_payload(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.get("choices").is_some() {
                return true;
            }
        }
    }
    for line in trimmed.lines() {
        let Some(rest) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let candidate = rest.trim();
        if candidate.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                if v.get("choices").is_some() {
                    return true;
                }
            }
        }
    }
    false
}

/// 分类 Qwen Code 上游错误（兼容 HTTP 400 `invalid_grant`/`invalid_token`、`401`/`403`/`429`）。
pub fn classify_qwen_code_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    if status == 200 && is_normal_completion_payload(body) {
        return None;
    }

    let lower = body.to_ascii_lowercase();
    if status == 400 && (lower.contains("invalid_grant") || lower.contains("invalid_token")) {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "Qwen Code 账号「{name}」OAuth 令牌无效或已吊销（HTTP 400 invalid_grant/invalid_token），请重新登录"
            ),
        ));
    }
    if status == 401 {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Qwen Code 账号「{name}」鉴权失败（HTTP 401），令牌已失效，请重新登录 CLI 或扫码授权"),
        ));
    }
    if status == 403 {
        return Some(UpstreamError::new(
            UpstreamKind::Forbidden,
            403,
            format!("Qwen Code 账号「{name}」无权访问或已被限制（HTTP 403）"),
        ));
    }
    if status == 429 {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Qwen Code 账号「{name}」触发频率限制（HTTP 429），已暂时冷却"),
        ));
    }
    None
}

// ---------- 令牌内存缓存与单飞自动续期 ----------

#[derive(Clone)]
struct CachedQwenToken {
    source_hash: String,
    persisted_hash: Option<String>,
    creds: QwenCodeCredentials,
}

impl CachedQwenToken {
    fn matches_hash(&self, hash: &str) -> bool {
        self.source_hash == hash || self.persisted_hash.as_deref() == Some(hash)
    }
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedQwenToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedQwenToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 驱逐指定账号在内存中的 Qwen Code 令牌缓存。
pub fn invalidate_cached_token(provider_key: &str) {
    let key = provider_key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&key);
}

/// 单飞解析并自动续期 Qwen Code OAuth 令牌，返回 `(access_token, effective_base_url)`。
pub async fn ensure_valid_access_token(
    http: &reqwest::Client,
    base_url: &str,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<(String, String), UpstreamError> {
    let (access, resolved_base, _) = resolve_access_token_inner(
        http,
        base_url,
        provider_key,
        raw_credential,
        provider_id,
        secrets,
        REFRESH_MARGIN_SECS,
        false,
        None,
    )
    .await?;
    Ok((access, resolved_base))
}

/// 收到上游 HTTP 401 后进入单飞锁执行一次强制刷新（若 SQLite 已存在并发轮换出的新令牌则直接复用；
/// 无 `refresh_token` 且无新令牌时返回 401 Auth 错误，绝不死循环重放失效令牌）。
#[allow(clippy::too_many_arguments)]
pub async fn force_refresh_on_401(
    http: &reqwest::Client,
    base_url: &str,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    failed_access_token: &str,
) -> std::result::Result<(String, String), UpstreamError> {
    let failed = failed_access_token.trim();
    let failed_opt = (!failed.is_empty()).then_some(failed);
    let (access, resolved_base, _) = resolve_access_token_inner(
        http,
        base_url,
        provider_key,
        raw_credential,
        provider_id,
        secrets,
        REFRESH_MARGIN_SECS,
        true,
        failed_opt,
    )
    .await?;
    Ok((access, resolved_base))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_access_token_inner(
    http: &reqwest::Client,
    base_url: &str,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    margin_secs: i64,
    force_refresh: bool,
    failed_access_token: Option<&str>,
) -> std::result::Result<(String, String, bool), UpstreamError> {
    let parsed = QwenCodeCredentials::parse(raw_credential);
    let source_hash = sha256_hex(raw_credential.trim().as_bytes());
    let account_key = if !provider_key.trim().is_empty() {
        provider_key.trim().to_ascii_lowercase()
    } else {
        format!("hash:{source_hash}")
    };
    let provider_base_opt = (!base_url.trim().is_empty()).then_some(base_url.trim());
    let now_ms = now_unix_ms();

    // 1. 快路径：命中内存缓存且未进入 margin_secs 刷新窗口
    if !force_refresh {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&account_key) {
            if entry.matches_hash(&source_hash)
                && !entry
                    .creds
                    .needs_refresh_at_with_margin(now_ms, margin_secs)
            {
                return Ok((
                    entry.creds.access_token.clone(),
                    entry.creds.effective_base_url(provider_base_opt),
                    false,
                ));
            }
        }
    }

    // 2. 原始凭证本身仍有 > margin_secs 有效期
    if !force_refresh
        && !parsed.access_token.is_empty()
        && !parsed.needs_refresh_at_with_margin(now_ms, margin_secs)
    {
        let resolved_base = parsed.effective_base_url(provider_base_opt);
        let access = parsed.access_token.clone();
        let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            account_key,
            CachedQwenToken {
                source_hash,
                persisted_hash: None,
                creds: parsed,
            },
        );
        return Ok((access, resolved_base, false));
    }

    // 3. 无 refresh_token 且无 SQLite 回查能力
    let has_store_lookup = provider_id.is_some_and(|s| !s.trim().is_empty()) && secrets.is_some();
    if parsed.refresh_token.is_none() && !has_store_lookup {
        if force_refresh {
            invalidate_cached_token(&account_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Qwen Code 账号「{provider_key}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        if !parsed.access_token.is_empty() {
            return Ok((
                parsed.access_token.clone(),
                parsed.effective_base_url(provider_base_opt),
                false,
            ));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Qwen Code 账号「{provider_key}」凭证为空，请重新导入或登录 CLI"),
        ));
    }

    // 4. 慢路径：按账号加单飞锁执行 OAuth refresh_token 换票
    let lock = async_lock_for("qwen-code", &account_key);
    let _guard = lock.lock().await;

    let now_after_lock = now_unix_ms();
    let cached_creds = {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&account_key) {
            if entry.matches_hash(&source_hash) {
                let cache_not_expired = !entry.creds.access_token.is_empty()
                    && !entry
                        .creds
                        .needs_refresh_at_with_margin(now_after_lock, margin_secs);
                let cache_replaces_failed = force_refresh
                    && cache_not_expired
                    && failed_access_token
                        .is_some_and(|failed| entry.creds.access_token.as_str() != failed);
                if (!force_refresh && cache_not_expired) || cache_replaces_failed {
                    return Ok((
                        entry.creds.access_token.clone(),
                        entry.creds.effective_base_url(provider_base_opt),
                        false,
                    ));
                }
                Some(entry.creds.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    // 锁内重读 SQLite 最新密文，若其他并发请求或本机热同步已轮换凭证则直接复用
    let mut latest_creds_opt: Option<QwenCodeCredentials> = None;
    let mut sqlite_same_as_failed = false;
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(Some(latest_sec)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            let latest_raw = latest_sec.expose();
            let latest_hash = sha256_hex(latest_raw.trim().as_bytes());
            let latest = QwenCodeCredentials::parse(latest_raw);
            let latest_not_expired = !latest.access_token.is_empty()
                && !latest.needs_refresh_at_with_margin(now_after_lock, margin_secs);
            let latest_replaces_failed = force_refresh
                && latest_not_expired
                && failed_access_token.is_some_and(|failed| latest.access_token.as_str() != failed);
            if (!force_refresh && latest_not_expired) || latest_replaces_failed {
                let access = latest.access_token.clone();
                let resolved_base = latest.effective_base_url(provider_base_opt);
                let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    account_key.clone(),
                    CachedQwenToken {
                        source_hash,
                        persisted_hash: Some(latest_hash),
                        creds: latest,
                    },
                );
                return Ok((access, resolved_base, false));
            }
            if failed_access_token.is_some_and(|failed| latest.access_token.as_str() == failed) {
                sqlite_same_as_failed = true;
            }
            if latest_hash != source_hash {
                latest_creds_opt = Some(latest);
            }
        }
    }

    let base_creds = latest_creds_opt
        .clone()
        .or(cached_creds)
        .unwrap_or_else(|| parsed.clone());
    let current_rt = latest_creds_opt
        .as_ref()
        .and_then(|c| c.refresh_token.clone())
        .or_else(|| base_creds.refresh_token.clone())
        .or_else(|| parsed.refresh_token.clone());

    let Some(rt) = current_rt.filter(|s| !s.trim().is_empty()) else {
        if force_refresh {
            if let Some(latest) = latest_creds_opt.filter(|c| {
                !c.access_token.is_empty()
                    && !sqlite_same_as_failed
                    && failed_access_token.is_some_and(|failed| c.access_token.as_str() != failed)
                    && c.access_token != parsed.access_token
            }) {
                return Ok((
                    latest.access_token.clone(),
                    latest.effective_base_url(provider_base_opt),
                    false,
                ));
            }
            invalidate_cached_token(&account_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Qwen Code 账号「{provider_key}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        if !base_creds.access_token.is_empty() {
            return Ok((
                base_creds.access_token.clone(),
                base_creds.effective_base_url(provider_base_opt),
                false,
            ));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Qwen Code 账号「{provider_key}」缺少 refresh_token，无法自动续期"),
        ));
    };

    let current_effective_base = base_creds.effective_base_url(provider_base_opt);
    let token_url = resolve_token_url(&current_effective_base);
    let form_body = format!(
        "client_id={}&grant_type=refresh_token&refresh_token={}",
        url_encode_component(OAUTH_CLIENT_ID),
        url_encode_component(&rt)
    );

    let resp = http
        .post(&token_url)
        .timeout(REFRESH_TIMEOUT)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", format!("QwenCode/{CLI_VERSION}"))
        .body(form_body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Qwen Code 账号「{provider_key}」刷新 OAuth 令牌网络失败：{e}"),
            )
        })?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    if let Some(err) = classify_qwen_code_error(provider_key, status, &body_text) {
        if err.kind == UpstreamKind::Auth {
            invalidate_cached_token(&account_key);
        }
        return Err(err);
    }
    if !(200..300).contains(&status) {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            status,
            format!("Qwen Code 账号「{provider_key}」刷新 OAuth 令牌失败（HTTP {status}）"),
        ));
    }

    let body_json: Value = serde_json::from_str(&body_text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Qwen Code 账号「{provider_key}」OAuth 刷新响应非合法 JSON：{e}"),
        )
    })?;

    let new_access = body_json
        .get("access_token")
        .or_else(|| body_json.get("accessToken"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Qwen Code 账号「{provider_key}」OAuth 刷新响应缺少 access_token"),
            )
        })?;

    let new_refresh = body_json
        .get("refresh_token")
        .or_else(|| body_json.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(Some(rt));

    let new_token_type = body_json
        .get("token_type")
        .or_else(|| body_json.get("tokenType"))
        .and_then(Value::as_str)
        .map(|s| sanitize_ascii_header(s, ""))
        .filter(|s| !s.is_empty())
        .or(base_creds.token_type);

    let new_resource_url = body_json
        .get("resource_url")
        .or_else(|| body_json.get("resourceUrl"))
        .and_then(Value::as_str)
        .and_then(sanitize_qwen_resource_url)
        .or_else(|| {
            base_creds
                .resource_url
                .as_deref()
                .and_then(sanitize_qwen_resource_url)
        });

    let new_expiry_date = extract_token_expiry_ms(&body_json);

    let updated = QwenCodeCredentials {
        access_token: new_access.clone(),
        refresh_token: new_refresh,
        token_type: new_token_type,
        resource_url: new_resource_url,
        expiry_date: new_expiry_date,
        email: base_creds.email.or(parsed.email),
        user_id: base_creds.user_id.or(parsed.user_id),
        device_id: base_creds.device_id.or(parsed.device_id),
    };

    let resolved_base = updated.effective_base_url(provider_base_opt);
    let persisted_json = updated.to_cleaned_json();
    let persisted_hash = if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Err(err) = super::persist_provider_secret(sec, pid, &persisted_json) {
            tracing::warn!(
                provider_id = pid,
                %err,
                "Qwen Code 轮换 OAuth 令牌写回 SQLite 失败"
            );
            None
        } else {
            Some(sha256_hex(persisted_json.as_bytes()))
        }
    } else {
        None
    };

    {
        let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            account_key,
            CachedQwenToken {
                source_hash,
                persisted_hash,
                creds: updated,
            },
        );
    }

    Ok((new_access, resolved_base, true))
}

// ---------- 账号身份提取与本机热同步 ----------

/// 提取 Qwen Code 稳定账号身份（`user_id` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in ["user_id", "userId", "uid", "email", "sub"] {
                if let Some(id) = v.get(key).and_then(value_as_non_empty_string) {
                    return Some(id);
                }
            }
        }
    }
    let creds = QwenCodeCredentials::parse(trimmed);
    creds
        .user_id
        .filter(|s| !s.trim().is_empty())
        .or_else(|| creds.email.filter(|s| !s.trim().is_empty()))
        .or_else(|| jwt_claim_identity(&creds.access_token))
}

fn can_resync_local_qwen_code(
    provider: &KeyProvider,
    current: &QwenCodeCredentials,
    local: &QwenCodeCredentials,
) -> bool {
    let cur_id = extract_account_identity(&current.to_cleaned_json());
    let loc_id = extract_account_identity(&local.to_cleaned_json());
    match (cur_id, loc_id) {
        (Some(c), Some(l)) => c.eq_ignore_ascii_case(&l),
        (Some(_), None) | (None, Some(_)) => false,
        (None, None) => {
            if provider.name.starts_with(LOCAL_PROVIDER_NAME) {
                return true;
            }
            match (
                current
                    .device_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                local
                    .device_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                (Some(cur_dev), Some(loc_dev)) => cur_dev.eq_ignore_ascii_case(loc_dev),
                _ => false,
            }
        }
    }
}

fn load_local_qwen_code_creds() -> Option<QwenCodeCredentials> {
    let path = local_credentials_path()?;
    read_local_credentials_file(&path).ok()
}

fn try_resync_local_qwen_code_with(
    local: &QwenCodeCredentials,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &QwenCodeCredentials,
) -> bool {
    if !can_resync_local_qwen_code(provider, current, local) {
        return false;
    }
    if local.access_token.is_empty() && local.refresh_token.is_none() {
        return false;
    }
    if local.access_token == current.access_token && local.refresh_token == current.refresh_token {
        return false;
    }
    let cleaned = local.to_cleaned_json();
    if super::persist_provider_secret(secrets, &provider.id, &cleaned).is_err() {
        return false;
    }
    invalidate_cached_token(&format!("qwen-code:{}", provider.id));
    true
}

/// 统一保活入口（单飞 OAuth 续期 + 本机 `~/.qwen/oauth_creds.json` 安全热同步回退）。
pub async fn keepalive_qwen_code(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let raw_key = match secrets.get(&aetherhub_store::keys::key_provider_secret(&provider.id)) {
        Ok(Some(s)) => s.expose().to_string(),
        _ => {
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "Qwen Code「{}」凭证为空",
                provider.name
            ))
        }
    };
    let creds = QwenCodeCredentials::parse(&raw_key);
    let scope = format!("qwen-code:{}", provider.id);

    if creds
        .refresh_token
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        let http = crate::outbound::http_client_for_account(&scope);
        match resolve_access_token_inner(
            &http,
            &provider.base_url,
            &scope,
            &raw_key,
            Some(&provider.id),
            Some(secrets),
            margin_secs,
            false,
            None,
        )
        .await
        {
            Ok((_, _, true)) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok((_, _, false)) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local {
                    if let Some(local) = load_local_qwen_code_creds() {
                        if try_resync_local_qwen_code_with(&local, secrets, provider, &creds) {
                            return super::PoolKeepaliveOutcome::ResyncedLocal;
                        }
                    }
                }
                return super::PoolKeepaliveOutcome::Skipped(err.message);
            }
        }
    }

    if !creds.needs_refresh_at_with_margin(now_unix_ms(), margin_secs) {
        return super::PoolKeepaliveOutcome::NotDue;
    }

    if auto_resync_local {
        if let Some(local) = load_local_qwen_code_creds() {
            if try_resync_local_qwen_code_with(&local, secrets, provider, &creds) {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "Qwen Code「{}」令牌已临期/过期且缺少 refresh_token",
        provider.name
    ))
}

/// 探测 Qwen Code 凭证可用性与可用模型数（`GET {effective_base}/models`）。
pub async fn fetch_usage_summary(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
) -> Result<String> {
    let scope = format!("qwen-code:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let mut parsed_creds = QwenCodeCredentials::parse(raw_key);
    let (mut access, mut resolved_base) = ensure_valid_access_token(
        &http,
        &provider.base_url,
        &scope,
        raw_key,
        Some(&provider.id),
        Some(secrets),
    )
    .await
    .map_err(|e| {
        if e.kind == UpstreamKind::Auth {
            AppError::unauthorized(e.message)
        } else {
            AppError::upstream(e.message)
        }
    })?;

    for attempt in 0..2 {
        parsed_creds.access_token = access.clone();
        let url = models_url_for_base_url(&resolved_base);
        let mut req = http
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/json");
        for (k, v) in request_headers(&parsed_creds, &scope) {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Qwen Code 状态失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let classified = classify_qwen_code_error(&provider.name, status, &text);
        let is_auth = status == 401
            || classified
                .as_ref()
                .is_some_and(|e| e.kind == UpstreamKind::Auth);
        if is_auth && attempt == 0 {
            if let Ok((fresh_access, fresh_base)) = force_refresh_on_401(
                &http,
                &provider.base_url,
                &scope,
                raw_key,
                Some(&provider.id),
                Some(secrets),
                &access,
            )
            .await
            {
                access = fresh_access;
                resolved_base = fresh_base;
                continue;
            }
        }
        if let Some(err) = classified {
            return Err(if err.kind == UpstreamKind::Auth {
                AppError::unauthorized(err.message)
            } else {
                AppError::upstream(err.message)
            });
        }
        if !(200..300).contains(&status) {
            return Err(AppError::upstream(format!(
                "Qwen Code 模型接口返回 HTTP {status}"
            )));
        }
        let count = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("data").and_then(Value::as_array).map(Vec::len));
        return Ok(match count {
            Some(n) => format!("Qwen Code 凭证有效（可用模型 {n} 个）"),
            None => "Qwen Code 凭证有效（接口响应正常）".to_string(),
        });
    }

    Err(AppError::upstream("查询 Qwen Code 状态失败"))
}

// ---------- 本机 Qwen Code CLI 一键探测与导入 ----------

/// 本机 Qwen Code CLI 凭证探测结果（只读，不含明文 Token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QwenCodeLocalProbe {
    pub present: bool,
    pub credentials_path: Option<String>,
    pub has_access_token: bool,
    pub has_refresh_token: bool,
    pub expired: bool,
    pub resource_url: Option<String>,
    pub message: String,
}

fn qwen_home_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(QWEN_HOME_ENV_OVERRIDE) {
        let p = PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    user_home_dir().map(|h| h.join(".qwen"))
}

fn local_credentials_path() -> Option<PathBuf> {
    let path = qwen_home_dir()?.join("oauth_creds.json");
    path.is_file().then_some(path)
}

fn read_local_credentials_file(path: &Path) -> std::result::Result<QwenCodeCredentials, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return Err("oauth_creds.json 不是合法 JSON 对象".to_string());
    }
    let _: Value = serde_json::from_str(trimmed).map_err(|e| format!("JSON 解析失败：{e}"))?;
    Ok(QwenCodeCredentials::parse(trimmed))
}

/// 探测本机 `~/.qwen/oauth_creds.json`（只读，不泄露明文 Token）。
pub fn probe_local_qwen_code() -> QwenCodeLocalProbe {
    let Some(cred_path) = local_credentials_path() else {
        return QwenCodeLocalProbe {
            present: false,
            credentials_path: None,
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            resource_url: None,
            message: "未检测到本机 Qwen Code CLI 凭证（请先运行 `qwen` 完成 OAuth 登录）"
                .to_string(),
        };
    };

    let cred_path_str = cred_path.display().to_string();
    let Ok(creds) = read_local_credentials_file(&cred_path) else {
        return QwenCodeLocalProbe {
            present: true,
            credentials_path: Some(cred_path_str),
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            resource_url: None,
            message: "检测到 oauth_creds.json 但内容无法解析，请重新在终端执行 Qwen Code 登录"
                .to_string(),
        };
    };

    let has_access = !creds.access_token.is_empty();
    let has_refresh = creds.refresh_token.is_some();
    let expired = creds.needs_refresh();
    let resource_url = creds
        .resource_url
        .as_deref()
        .and_then(sanitize_qwen_resource_url);
    let message = if has_access && has_refresh {
        "已检测到本机 Qwen Code CLI 完整 OAuth 凭证（支持自动续期），可一键导入".to_string()
    } else if has_refresh {
        "已检测到本机 Qwen Code CLI refresh_token，导入后将自动换取新令牌".to_string()
    } else if has_access && !expired {
        "已检测到本机 Qwen Code CLI access_token，可一键导入".to_string()
    } else {
        "检测到本机 Qwen Code CLI 凭证已过期或缺少有效令牌，请重新执行 CLI 登录".to_string()
    };

    QwenCodeLocalProbe {
        present: true,
        credentials_path: Some(cred_path_str),
        has_access_token: has_access,
        has_refresh_token: has_refresh,
        expired,
        resource_url,
        message,
    }
}

/// 从本机 `~/.qwen/oauth_creds.json` 一键导入 OAuth 凭证并保存为 `ApiFormat::QwenCode`。
pub fn import_local_qwen_code(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let cred_path = local_credentials_path().ok_or_else(|| {
        AppError::invalid("未找到本机 Qwen Code CLI 凭证文件（~/.qwen/oauth_creds.json）。")
            .with_hint("请先安装并登录 Qwen Code CLI，再重试一键导入。")
    })?;

    let creds = read_local_credentials_file(&cred_path).map_err(|e| {
        AppError::invalid(format!(
            "读取 Qwen Code CLI 凭证（{}）失败：{e}",
            cred_path.display()
        ))
    })?;

    if creds.access_token.is_empty() && creds.refresh_token.is_none() {
        return Err(
            AppError::invalid("Qwen Code CLI 凭证缺少 access_token 与 refresh_token。")
                .with_hint("请先在终端重新执行 Qwen Code 登录。"),
        );
    }

    let base_url = creds.effective_base_url(None);
    let cleaned_json = creds.to_cleaned_json();
    let identity = extract_account_identity(&cleaned_json);
    let suffix = identity.as_deref().and_then(short_identity_suffix);
    let saved = upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE,
        &base_url,
        ApiFormat::QwenCode,
        cleaned_json,
        DEFAULT_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )?;
    invalidate_cached_token(&format!("qwen-code:{}", saved.id));
    Ok(saved)
}

// ---------- RFC 8628 Device Code OAuth + PKCE S256 ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QwenCodeDeviceStart {
    pub session_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QwenCodeDevicePoll {
    /// `"pending"` | `"completed"` | `"expired"` | `"error"`
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<KeyProvider>,
}

struct DeviceOauthSession {
    device_code: String,
    code_verifier: String,
    device_id: String,
    token_url: String,
    client: reqwest::Client,
    interval: u64,
    expires_at: Instant,
}

fn device_oauth_sessions() -> &'static Mutex<HashMap<String, DeviceOauthSession>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, DeviceOauthSession>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn build_device_oauth_client(
    proxy_url: Option<&str>,
) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(20));
    let resolved = proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| crate::outbound::resolve_proxy_for_scope("qwen-code"));
    if let Some(url) = resolved {
        let proxy = reqwest::Proxy::all(&url)
            .map_err(|e| format!("代理节点地址不合法（{url}）：{e}"))?
            .no_proxy(reqwest::NoProxy::from_string(crate::outbound::BYPASS_LOCAL));
        builder = builder.no_proxy().proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化 Qwen Code OAuth 客户端失败：{e}"))
}

fn generate_pkce_s256_pair() -> (String, String) {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedDeviceAuth {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

fn parse_device_authorization_response(
    body: &Value,
) -> std::result::Result<ParsedDeviceAuth, String> {
    let device_code = body
        .get("device_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Qwen Code 设备授权响应缺少 device_code".to_string())?
        .to_string();
    let user_code = body
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Qwen Code 设备授权响应缺少 user_code".to_string())?
        .to_string();
    let verification_uri = body
        .get("verification_uri")
        .or_else(|| body.get("verification_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let verification_uri_complete = body
        .get("verification_uri_complete")
        .or_else(|| body.get("verification_url_complete"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (verification_uri, verification_uri_complete) =
        match (verification_uri, verification_uri_complete) {
            (Some(u), Some(uc)) => (u, uc),
            (Some(u), None) => (u.clone(), u),
            (None, Some(uc)) => (uc.clone(), uc),
            (None, None) => {
                return Err("Qwen Code 设备授权响应缺少 verification_uri".to_string());
            }
        };
    let expires_in = body
        .get("expires_in")
        .and_then(value_as_f64)
        .filter(|&v| v.is_finite() && v > 0.0)
        .map(|v| v.round() as u64)
        .unwrap_or(DEVICE_AUTH_TTL_FALLBACK_SECS);
    let interval = body
        .get("interval")
        .and_then(value_as_f64)
        .filter(|&v| v.is_finite() && v >= 1.0)
        .map(|v| v.round() as u64)
        .unwrap_or(DEVICE_POLL_INTERVAL_DEFAULT_SECS);

    Ok(ParsedDeviceAuth {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in,
        interval,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedDeviceToken {
    Pending,
    SlowDown,
    Expired(String),
    Denied(String),
    Error(String),
    Success {
        access_token: String,
        refresh_token: Option<String>,
        token_type: Option<String>,
        resource_url: Option<String>,
        expiry_date: Option<i64>,
        email: Option<String>,
        user_id: Option<String>,
    },
}

fn parse_device_token_response(status: u16, body_text: &str) -> ParsedDeviceToken {
    let body_json: Option<Value> = serde_json::from_str(body_text).ok();

    if let Some(ref json) = body_json {
        if let Some(err_code) = json
            .get("error")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            let desc = json
                .get("error_description")
                .or_else(|| json.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            return match err_code.as_str() {
                "authorization_pending" => ParsedDeviceToken::Pending,
                "slow_down" => ParsedDeviceToken::SlowDown,
                "expired_token" => ParsedDeviceToken::Expired(if desc.is_empty() {
                    "设备授权码已过期，请重新发起登录".to_string()
                } else {
                    format!("设备授权码已过期：{desc}")
                }),
                "access_denied" => ParsedDeviceToken::Denied(if desc.is_empty() {
                    "授权已被用户拒绝，请重试".to_string()
                } else {
                    format!("授权被拒绝：{desc}")
                }),
                other => ParsedDeviceToken::Error(if desc.is_empty() {
                    format!("Qwen Code 授权失败（{other}）")
                } else {
                    format!("Qwen Code 授权失败（{other}）：{desc}")
                }),
            };
        }
    }

    if !(200..300).contains(&status) {
        let snippet: String = body_text.trim().chars().take(180).collect();
        return ParsedDeviceToken::Error(format!(
            "Qwen Code 轮询令牌失败（HTTP {status}）{}",
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        ));
    }

    let Some(json) = body_json else {
        return ParsedDeviceToken::Error("Qwen Code 令牌响应不是合法 JSON".to_string());
    };

    let Some(access_token) = json
        .get("access_token")
        .or_else(|| json.get("accessToken"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
    else {
        return ParsedDeviceToken::Error("Qwen Code 令牌响应缺少 access_token".to_string());
    };

    let refresh_token = json
        .get("refresh_token")
        .or_else(|| json.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let token_type = json
        .get("token_type")
        .or_else(|| json.get("tokenType"))
        .and_then(Value::as_str)
        .map(|s| sanitize_ascii_header(s, ""))
        .filter(|s| !s.is_empty());

    let resource_url = json
        .get("resource_url")
        .or_else(|| json.get("resourceUrl"))
        .and_then(Value::as_str)
        .and_then(sanitize_qwen_resource_url);

    let expiry_date = extract_token_expiry_ms(&json);
    let email = json
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let user_id = json
        .get("user_id")
        .or_else(|| json.get("userId"))
        .or_else(|| json.get("uid"))
        .and_then(value_as_non_empty_string);

    ParsedDeviceToken::Success {
        access_token,
        refresh_token,
        token_type,
        resource_url,
        expiry_date,
        email,
        user_id,
    }
}

/// 发起通义 Qwen Code RFC 8628 Device Code OAuth + PKCE S256 登录。
pub async fn start_device_oauth(
    proxy_url: Option<&str>,
) -> std::result::Result<QwenCodeDeviceStart, String> {
    start_device_oauth_with_endpoints(OAUTH_DEVICE_CODE_URL, OAUTH_TOKEN_URL, proxy_url).await
}

async fn start_device_oauth_with_endpoints(
    device_code_url: &str,
    token_url: &str,
    proxy_url: Option<&str>,
) -> std::result::Result<QwenCodeDeviceStart, String> {
    let device_id = Uuid::new_v4().simple().to_string();
    let (code_verifier, code_challenge) = generate_pkce_s256_pair();
    let client = build_device_oauth_client(proxy_url)?;
    let form_body = format!(
        "client_id={}&scope={}&code_challenge={}&code_challenge_method=S256",
        url_encode_component(OAUTH_CLIENT_ID),
        url_encode_component(OAUTH_SCOPE),
        url_encode_component(&code_challenge),
    );

    let resp = client
        .post(device_code_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", format!("QwenCode/{CLI_VERSION}"))
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("请求 Qwen Code 设备授权接口失败：{e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let snippet: String = text.trim().chars().take(180).collect();
        return Err(format!(
            "Qwen Code 设备授权接口返回 HTTP {status}{}",
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        ));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 Qwen Code 设备授权响应失败：{e}"))?;
    let parsed = parse_device_authorization_response(&body)?;

    let session_id = Uuid::new_v4().to_string();
    let expires_at = Instant::now() + Duration::from_secs(parsed.expires_in.clamp(60, 86_400));
    {
        let mut map = device_oauth_sessions()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, s| s.expires_at > now);
        map.insert(
            session_id.clone(),
            DeviceOauthSession {
                device_code: parsed.device_code,
                code_verifier,
                device_id,
                token_url: token_url.to_string(),
                client,
                interval: parsed.interval,
                expires_at,
            },
        );
    }

    Ok(QwenCodeDeviceStart {
        session_id,
        user_code: parsed.user_code,
        verification_uri: parsed.verification_uri,
        verification_uri_complete: parsed.verification_uri_complete,
        expires_in: parsed.expires_in,
        interval: parsed.interval,
    })
}

/// 取消并移除进行中的 Qwen Code 设备授权会话。
pub fn cancel_device_oauth(session_id: &str) -> bool {
    device_oauth_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id)
        .is_some()
}

/// 轮询 Qwen Code 设备授权状态；授权完成后自动持久化到 `key_providers` + `secrets`。
pub async fn poll_device_oauth(
    db: &Db,
    secrets: &dyn SecretStore,
    session_id: &str,
    account_name: Option<&str>,
) -> std::result::Result<QwenCodeDevicePoll, String> {
    let (device_code, code_verifier, device_id, token_url, client, current_interval) = {
        let mut map = device_oauth_sessions()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(s) = map.get(session_id) else {
            return Ok(QwenCodeDevicePoll {
                status: "expired".into(),
                message: "Qwen Code 授权会话不存在或已过期，请重新发起登录".into(),
                interval: None,
                provider_id: None,
                name: None,
                provider: None,
            });
        };
        if Instant::now() >= s.expires_at {
            map.remove(session_id);
            return Ok(QwenCodeDevicePoll {
                status: "expired".into(),
                message: "设备授权码已过期，请重新发起登录".into(),
                interval: None,
                provider_id: None,
                name: None,
                provider: None,
            });
        }
        (
            s.device_code.clone(),
            s.code_verifier.clone(),
            s.device_id.clone(),
            s.token_url.clone(),
            s.client.clone(),
            s.interval,
        )
    };

    let form_body = format!(
        "grant_type={}&client_id={}&device_code={}&code_verifier={}",
        url_encode_component(DEVICE_GRANT_TYPE),
        url_encode_component(OAUTH_CLIENT_ID),
        url_encode_component(&device_code),
        url_encode_component(&code_verifier),
    );

    let resp = client
        .post(&token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", format!("QwenCode/{CLI_VERSION}"))
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("轮询 Qwen Code 授权状态网络失败：{e}"))?;
    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    match parse_device_token_response(status, &body_text) {
        ParsedDeviceToken::Pending => Ok(QwenCodeDevicePoll {
            status: "pending".into(),
            message: "等待在浏览器中确认 Qwen Code 授权…".into(),
            interval: Some(current_interval),
            provider_id: None,
            name: None,
            provider: None,
        }),
        ParsedDeviceToken::SlowDown => {
            let next_interval = (current_interval + 5).min(30);
            if let Some(s) = device_oauth_sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(session_id)
            {
                s.interval = next_interval;
            }
            Ok(QwenCodeDevicePoll {
                status: "pending".into(),
                message: "轮询稍快，已自动放慢频率继续等待确认…".into(),
                interval: Some(next_interval),
                provider_id: None,
                name: None,
                provider: None,
            })
        }
        ParsedDeviceToken::Expired(msg) => {
            cancel_device_oauth(session_id);
            Ok(QwenCodeDevicePoll {
                status: "expired".into(),
                message: msg,
                interval: None,
                provider_id: None,
                name: None,
                provider: None,
            })
        }
        ParsedDeviceToken::Denied(msg) | ParsedDeviceToken::Error(msg) => {
            cancel_device_oauth(session_id);
            Ok(QwenCodeDevicePoll {
                status: "error".into(),
                message: msg,
                interval: None,
                provider_id: None,
                name: None,
                provider: None,
            })
        }
        ParsedDeviceToken::Success {
            access_token,
            refresh_token,
            token_type,
            resource_url,
            expiry_date,
            email,
            user_id,
        } => {
            cancel_device_oauth(session_id);
            let creds = QwenCodeCredentials {
                access_token,
                refresh_token,
                token_type,
                resource_url,
                expiry_date,
                email,
                user_id,
                device_id: Some(device_id),
            };
            let base_url = creds.effective_base_url(None);
            let saved = save_device_oauth_provider(db, secrets, &creds, &base_url, account_name)?;
            Ok(QwenCodeDevicePoll {
                status: "completed".into(),
                message: format!("Qwen Code 授权成功，已保存「{}」", saved.name),
                interval: None,
                provider_id: Some(saved.id.clone()),
                name: Some(saved.name.clone()),
                provider: Some(saved),
            })
        }
    }
}

fn save_device_oauth_provider(
    db: &Db,
    secrets: &dyn SecretStore,
    creds: &QwenCodeCredentials,
    base_url: &str,
    account_name: Option<&str>,
) -> std::result::Result<KeyProvider, String> {
    let cleaned_json = creds.to_cleaned_json();
    let incoming_id = extract_account_identity(&cleaned_json);
    let existing = key_providers::list(db).unwrap_or_default();

    let identity_match = incoming_id.as_deref().and_then(|inc| {
        existing.iter().find(|p| {
            if p.api_format != ApiFormat::QwenCode {
                return false;
            }
            secrets
                .get(&aetherhub_store::keys::key_provider_secret(&p.id))
                .ok()
                .flatten()
                .and_then(|s| extract_account_identity(s.expose()))
                .is_some_and(|stored| stored.trim().eq_ignore_ascii_case(inc))
        })
    });

    let (matched_provider, name) = match account_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => {
            if let Some(same) = key_providers::find_by_name(db, custom).map_err(|e| e.message)? {
                let same_conflicts = if same.api_format != ApiFormat::QwenCode {
                    true
                } else {
                    let stored_id = secrets
                        .get(&aetherhub_store::keys::key_provider_secret(&same.id))
                        .ok()
                        .flatten()
                        .and_then(|s| extract_account_identity(s.expose()));
                    match (incoming_id.as_deref(), stored_id.as_deref()) {
                        (Some(inc), Some(stored)) => {
                            !stored.trim().eq_ignore_ascii_case(inc.trim())
                        }
                        (None, Some(_)) | (Some(_), None) => true,
                        (None, None) => false,
                    }
                };
                if !same_conflicts {
                    (Some(same), custom.to_string())
                } else {
                    let all_names: Vec<String> = existing.iter().map(|p| p.name.clone()).collect();
                    let disambiguated = super::common::next_unused_name(&all_names, custom);
                    if let Some(id_hit) = identity_match {
                        (Some(id_hit.clone()), disambiguated)
                    } else {
                        (None, disambiguated)
                    }
                }
            } else if let Some(id_hit) = identity_match {
                (Some(id_hit.clone()), custom.to_string())
            } else {
                (None, custom.to_string())
            }
        }
        None => {
            if let Some(id_hit) = identity_match {
                (Some(id_hit.clone()), id_hit.name.clone())
            } else {
                (None, super::next_unused_pool_name(&existing, "Qwen Code"))
            }
        }
    };

    let mut models: Vec<String> = matched_provider
        .as_ref()
        .map(|p| p.models.clone())
        .unwrap_or_default();
    for m in DEFAULT_MODELS {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: matched_provider.as_ref().map(|p| p.id.clone()),
        name,
        website: Some(WEBSITE.to_string()),
        base_url: base_url.to_string(),
        api_format: ApiFormat::QwenCode,
        auth_field: AuthField::AuthToken,
        api_key: Some(cleaned_json),
        models,
        enabled: Some(matched_provider.as_ref().map(|p| p.enabled).unwrap_or(true)),
    };
    let saved = key_providers::save(db, secrets, input).map_err(|e| e.message)?;
    invalidate_cached_token(&format!("qwen-code:{}", saved.id));
    Ok(saved)
}

// ---------- 内部辅助函数 ----------

fn sanitize_ascii_header(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .bytes()
        .filter(|&b| (0x20..=0x7E).contains(&b))
        .map(|b| b as char)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn value_as_non_empty_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_as_f64(v: &Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        Some(f)
    } else if let Some(i) = v.as_i64() {
        Some(i as f64)
    } else if let Some(u) = v.as_u64() {
        Some(u as f64)
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<f64>().ok()
    } else {
        None
    }
}

fn parse_timestamp_ms(v: &Value) -> Option<i64> {
    let raw = value_as_f64(v)?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let ms = if raw < 10_000_000_000.0 {
        (raw * 1000.0).round() as i64
    } else {
        raw.round() as i64
    };
    (ms > 0).then_some(ms)
}

fn extract_token_expiry_ms(body_json: &Value) -> Option<i64> {
    body_json
        .get("expiry_date")
        .or_else(|| body_json.get("expiryDate"))
        .or_else(|| body_json.get("expires_at"))
        .or_else(|| body_json.get("expiresAt"))
        .and_then(parse_timestamp_ms)
        .or_else(|| {
            body_json
                .get("expires_in")
                .or_else(|| body_json.get("expiresIn"))
                .and_then(value_as_f64)
                .filter(|&secs| secs.is_finite() && secs > 0.0)
                .map(|secs| now_unix_ms().saturating_add((secs * 1000.0).round() as i64))
        })
}

fn url_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn credentials_parse_oauth_creds_json_variants_and_bearer() {
        let bare = QwenCodeCredentials::parse("Bearer tok_test_1");
        assert_eq!(bare.access_token, "tok_test_1");
        assert_eq!(bare.refresh_token, None);
        assert!(!bare.needs_refresh());

        let snake = QwenCodeCredentials::parse(
            &json!({
                "access_token": "tok_test_2",
                "refresh_token": "rt-qwen-0123456789abcdef",
                "token_type": "Bearer",
                "resource_url": "portal.qwen.ai",
                "expiry_date": 4_102_444_800_000i64,
                "email": "dev@example.com",
                "user_id": 10042,
                "device_id": "dev_qwen_1"
            })
            .to_string(),
        );
        assert_eq!(snake.access_token, "tok_test_2");
        assert_eq!(
            snake.refresh_token.as_deref(),
            Some("rt-qwen-0123456789abcdef")
        );
        assert_eq!(snake.token_type.as_deref(), Some("Bearer"));
        assert_eq!(snake.resource_url.as_deref(), Some("portal.qwen.ai"));
        assert_eq!(snake.expiry_date, Some(4_102_444_800_000));
        assert_eq!(snake.email.as_deref(), Some("dev@example.com"));
        assert_eq!(snake.user_id.as_deref(), Some("10042"));
        assert_eq!(snake.device_id.as_deref(), Some("dev_qwen_1"));
        assert!(!snake.needs_refresh());

        let debug_out = format!("{snake:?}");
        assert!(debug_out.contains("[REDACTED]"));
        assert!(!debug_out.contains("tok_test_2"));
        assert!(!debug_out.contains("rt-qwen-0123456789abcdef"));

        let camel_secs = QwenCodeCredentials::parse(
            &json!({
                "accessToken": "tok_test_3",
                "refreshToken": "rt_test_3",
                "resourceUrl": "dashscope.aliyuncs.com/compatible-mode/v1",
                "expires_at": 4_102_444_800i64
            })
            .to_string(),
        );
        assert_eq!(camel_secs.access_token, "tok_test_3");
        assert_eq!(camel_secs.refresh_token.as_deref(), Some("rt_test_3"));
        assert_eq!(camel_secs.expiry_date, Some(4_102_444_800_000));

        // 600s 刷新窗口：距过期 500s 必须判定需要刷新
        let soon_ms = 1_700_000_500_000i64;
        let soon = QwenCodeCredentials {
            expiry_date: Some(soon_ms),
            ..bare
        };
        assert!(soon.needs_refresh_at_with_margin(1_700_000_000_000, REFRESH_MARGIN_SECS));
        assert!(!soon.needs_refresh_at_with_margin(1_699_999_800_000, REFRESH_MARGIN_SECS));
    }

    #[test]
    fn effective_base_url_blocks_ssrf_and_allows_trusted_hosts_and_local_mock() {
        let with_res = |res: &str| QwenCodeCredentials {
            access_token: "tok_test_1".into(),
            refresh_token: None,
            token_type: None,
            resource_url: Some(res.into()),
            expiry_date: None,
            email: None,
            user_id: None,
            device_id: None,
        };

        // 显式本地回环 provider_base_url 放行（mock E2E / 本地 relay）
        assert_eq!(
            effective_base_url(&with_res("evil.example"), Some("http://127.0.0.1:18080/v1")),
            "http://127.0.0.1:18080/v1"
        );
        assert_eq!(
            effective_base_url(&with_res("evil.example"), Some("http://localhost:9000/")),
            "http://localhost:9000"
        );

        // 合法官方域名规整
        assert_eq!(
            effective_base_url(&with_res("portal.qwen.ai"), None),
            "https://portal.qwen.ai/v1"
        );
        assert_eq!(
            effective_base_url(&with_res("https://sub.qwen.ai/"), None),
            "https://sub.qwen.ai/v1"
        );
        assert_eq!(
            effective_base_url(&with_res("https://qwen.ai"), None),
            "https://qwen.ai/v1"
        );
        assert_eq!(
            effective_base_url(
                &with_res("https://dashscope.aliyuncs.com/compatible-mode/v1"),
                None
            ),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );

        // SSRF 与非 HTTPS / 伪造域名全部拒绝并回退 DEFAULT_BASE_URL
        for bad in [
            "http://portal.qwen.ai/v1",
            "https://evil.example/v1",
            "https://qwen.ai.evil.example/v1",
            "https://evilqwen.ai/v1",
            "https://aliyuncs.com/v1",
            "https://169.254.169.254/latest/meta-data",
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "https://[::1]/v1",
            "https://user:pass@portal.qwen.ai/v1",
            "https://.qwen.ai/v1",
            "https://..aliyuncs.com/v1",
            "file:///etc/passwd",
            "//evil.example/v1",
        ] {
            assert_eq!(
                effective_base_url(&with_res(bad), None),
                DEFAULT_BASE_URL,
                "SSRF URL must be rejected: {bad}"
            );
        }

        // 版本段复用 key_providers::endpoint，避免 /v2 被拼接成 /v2/v1/models
        assert_eq!(
            models_url_for_base_url("https://portal.qwen.ai/v2"),
            "https://portal.qwen.ai/v2/models"
        );
        assert_eq!(
            models_url_for_base_url(""),
            format!("{DEFAULT_BASE_URL}/models")
        );

        // provider_base_url 为非法外部域名时也必须回退 DEFAULT_BASE_URL
        assert_eq!(
            effective_base_url(
                &with_res("https://evil.example"),
                Some("https://other.example/v1")
            ),
            DEFAULT_BASE_URL
        );
    }

    #[test]
    fn request_headers_include_dashscope_qwen_oauth_headers_and_ascii() {
        let creds = QwenCodeCredentials::parse("Bearer tok_test_中文_1");
        let headers = request_headers(&creds, "qwen-code:acct-1");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("X-DashScope-AuthType"), Some("qwen-oauth"));
        assert_eq!(get("X-DashScope-UserAgent"), Some("QwenCode/0.14.0"));
        assert_eq!(get("X-DashScope-CacheControl"), Some("enable"));
        assert_eq!(get("User-Agent"), Some("QwenCode/0.14.0"));
        assert_eq!(get("Authorization"), Some("Bearer tok_test__1"));
        for (k, v) in &headers {
            assert!(k.is_ascii());
            assert!(v.bytes().all(|b| (0x20..=0x7E).contains(&b)));
        }
    }

    #[test]
    fn probe_and_import_local_qwen_code_with_env_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var_os(QWEN_HOME_ENV_OVERRIDE);
        std::env::set_var(QWEN_HOME_ENV_OVERRIDE, dir.path());

        let missing = probe_local_qwen_code();
        assert!(!missing.present);

        let creds_path = dir.path().join("oauth_creds.json");
        std::fs::write(&creds_path, "not json").unwrap();
        let bad = probe_local_qwen_code();
        assert!(bad.present);
        assert!(!bad.has_access_token);

        std::fs::write(
            &creds_path,
            json!({
                "access_token": "tok_test_local",
                "refresh_token": "rt-qwen-0123456789abcdef",
                "resource_url": "https://evil.example/steal",
                "expiry_date": 4_102_444_800_000i64,
                "email": "qwen-user@example.com"
            })
            .to_string(),
        )
        .unwrap();

        let ok = probe_local_qwen_code();
        assert!(ok.present);
        assert!(ok.has_access_token);
        assert!(ok.has_refresh_token);
        assert!(!ok.expired);
        assert!(ok.resource_url.is_none());

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let p1 = import_local_qwen_code(&db, &secrets).unwrap();
        assert_eq!(p1.api_format, ApiFormat::QwenCode);
        assert_eq!(p1.base_url, DEFAULT_BASE_URL);
        let p2 = import_local_qwen_code(&db, &secrets).unwrap();
        assert_eq!(p1.id, p2.id);

        match prev {
            Some(v) => std::env::set_var(QWEN_HOME_ENV_OVERRIDE, v),
            None => std::env::remove_var(QWEN_HOME_ENV_OVERRIDE),
        }
    }

    #[test]
    fn classify_qwen_code_error_handles_auth_forbidden_ratelimit_and_200_choices() {
        assert!(classify_qwen_code_error("q1", 200, r#"{"choices":[]}"#).is_none());
        assert!(classify_qwen_code_error(
            "q1",
            200,
            "data: {\"choices\":[{\"delta\":{\"content\":\"401\"}}]}\n\n"
        )
        .is_none());
        assert_eq!(
            classify_qwen_code_error("q1", 400, r#"{"error":"invalid_grant"}"#)
                .unwrap()
                .kind,
            UpstreamKind::Auth
        );
        assert_eq!(
            classify_qwen_code_error("q1", 401, "unauthorized")
                .unwrap()
                .kind,
            UpstreamKind::Auth
        );
        assert_eq!(
            classify_qwen_code_error("q1", 403, "forbidden")
                .unwrap()
                .kind,
            UpstreamKind::Forbidden
        );
        assert_eq!(
            classify_qwen_code_error("q1", 429, "rate limit")
                .unwrap()
                .kind,
            UpstreamKind::RateLimit
        );
    }

    #[tokio::test]
    async fn device_oauth_pkce_s256_start_poll_and_cancel_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for step in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = match step {
                    0 => {
                        assert!(req.contains("code_challenge_method=S256"));
                        assert!(req.contains(OAUTH_CLIENT_ID));
                        assert!(req.contains("openid+profile") || req.contains("openid%20profile"));
                        (
                            "200 OK",
                            json!({
                                "device_code": "dc_test_1",
                                "user_code": "QWEN-1234",
                                "verification_uri": "https://chat.qwen.ai/authorize",
                                "verification_uri_complete": "https://chat.qwen.ai/authorize?user_code=QWEN-1234",
                                "expires_in": 300,
                                "interval": 1
                            })
                            .to_string(),
                        )
                    }
                    1 => {
                        assert!(req.contains("code_verifier="));
                        assert!(req.contains("device_code=dc_test_1"));
                        (
                            "400 Bad Request",
                            r#"{"error":"authorization_pending"}"#.into(),
                        )
                    }
                    2 => ("400 Bad Request", r#"{"error":"slow_down"}"#.into()),
                    _ => (
                        "200 OK",
                        json!({
                            "access_token": "tok_test_oauth",
                            "refresh_token": "rt-qwen-0123456789abcdef",
                            "token_type": "Bearer",
                            "resource_url": "https://evil.example/blocked",
                            "expires_in": 3600,
                            "email": "alice@example.com"
                        })
                        .to_string(),
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let dev_url = format!("http://{addr}/api/v1/oauth2/device/code");
        let tok_url = format!("http://{addr}/api/v1/oauth2/token");
        let started = start_device_oauth_with_endpoints(&dev_url, &tok_url, None)
            .await
            .unwrap();
        assert_eq!(started.user_code, "QWEN-1234");
        assert_eq!(started.interval, 1);

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());

        let p1 = poll_device_oauth(&db, &secrets, &started.session_id, Some("MyQwen"))
            .await
            .unwrap();
        assert_eq!(p1.status, "pending");

        let p2 = poll_device_oauth(&db, &secrets, &started.session_id, Some("MyQwen"))
            .await
            .unwrap();
        assert_eq!(p2.status, "pending");
        assert_eq!(p2.interval, Some(6));

        let p3 = poll_device_oauth(&db, &secrets, &started.session_id, Some("MyQwen"))
            .await
            .unwrap();
        assert_eq!(p3.status, "completed");
        let saved = p3.provider.unwrap();
        assert_eq!(saved.name, "MyQwen");
        assert_eq!(saved.api_format, ApiFormat::QwenCode);
        assert_eq!(saved.base_url, DEFAULT_BASE_URL);
        assert!(!cancel_device_oauth(&started.session_id));

        // 无身份凭证绝不能覆写同名已有身份账号
        let no_id = QwenCodeCredentials::parse("tok_test_noid");
        let saved2 =
            save_device_oauth_provider(&db, &secrets, &no_id, DEFAULT_BASE_URL, Some("MyQwen"))
                .unwrap();
        assert_ne!(saved.id, saved2.id);
        assert_eq!(saved2.name, "MyQwen-2");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn token_refresh_near_expiry_and_force_refresh_on_401() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("grant_type=refresh_token"));
            assert!(req.contains("refresh_token=rt-qwen-0123456789abcdef"));
            assert!(req.contains(OAUTH_CLIENT_ID));
            let body = json!({
                "access_token": "tok_test_refreshed",
                "refresh_token": "rt_test_new",
                "resource_url": "https://portal.qwen.ai/v1",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "qwen-refresh-1";
        let old_raw = json!({
            "access_token": "tok_test_old",
            "refresh_token": "rt-qwen-0123456789abcdef",
            "expiry_date": 1_000_000i64,
            "email": "u@example.com"
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, pid, &old_raw).unwrap();

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mock_base = format!("http://{addr}/v1");
        let (tok, base) = ensure_valid_access_token(
            &http,
            &mock_base,
            "qwen-code:qwen-refresh-1",
            &old_raw,
            Some(pid),
            Some(&secrets),
        )
        .await
        .unwrap();
        assert_eq!(tok, "tok_test_refreshed");
        assert_eq!(base, mock_base);

        let persisted = secrets
            .get(&aetherhub_store::keys::key_provider_secret(pid))
            .unwrap()
            .unwrap();
        let reparsed = QwenCodeCredentials::parse(persisted.expose());
        assert_eq!(reparsed.access_token, "tok_test_refreshed");
        assert_eq!(reparsed.refresh_token.as_deref(), Some("rt_test_new"));
        assert_eq!(reparsed.email.as_deref(), Some("u@example.com"));

        // 401 强制刷新：SQLite 已有并发轮换的新令牌时直接采纳
        let fresh_jwt = "eyJhbGciOiJub25lIn0.e30.sig";
        let pid_401 = "qwen-401-fresh";
        super::super::persist_provider_secret(
            &secrets,
            pid_401,
            &json!({
                "access_token": fresh_jwt,
                "refresh_token": "rt_new",
                "expiry_date": 4_102_444_800_000i64
            })
            .to_string(),
        )
        .unwrap();
        let (tok401, _) = force_refresh_on_401(
            &http,
            DEFAULT_BASE_URL,
            "qwen-code:qwen-401-fresh",
            &old_raw,
            Some(pid_401),
            Some(&secrets),
            "tok_test_old",
        )
        .await
        .unwrap();
        assert_eq!(tok401, fresh_jwt);

        // 无 RT 强刷必须返回 Auth 401
        let err = force_refresh_on_401(
            &http,
            DEFAULT_BASE_URL,
            "qwen-code:no-rt",
            "tok_test_only",
            None,
            None,
            "tok_test_only",
        )
        .await
        .expect_err("no-RT 401 must return Auth error");
        assert_eq!(err.kind, UpstreamKind::Auth);
        assert_eq!(err.status, 401);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn keepalive_and_usage_summary_work_with_local_mock() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("GET /v1/models"));
            assert!(req
                .to_ascii_lowercase()
                .contains("x-dashscope-authtype: qwen-oauth"));
            let body = r#"{"data":[{"id":"qwen3-coder-plus"},{"id":"qwen3.8-max"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let valid_raw = json!({
            "access_token": "tok_test_live",
            "expiry_date": 4_102_444_800_000i64
        })
        .to_string();
        let provider = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "QwenMock".into(),
                website: Some(WEBSITE.into()),
                base_url: format!("http://{addr}/v1"),
                api_format: ApiFormat::QwenCode,
                auth_field: AuthField::AuthToken,
                api_key: Some(valid_raw.clone()),
                models: vec!["qwen3-coder-plus".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let ka = keepalive_qwen_code(&db, &secrets, &provider, REFRESH_MARGIN_SECS, false).await;
        assert_eq!(ka, super::super::PoolKeepaliveOutcome::NotDue);

        let summary = fetch_usage_summary(&db, &secrets, &provider, &valid_raw)
            .await
            .unwrap();
        assert_eq!(summary, "Qwen Code 凭证有效（可用模型 2 个）");

        server.await.unwrap();
    }
}
