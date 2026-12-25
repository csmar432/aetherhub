//! Kimi Code CLI / Kimi For Coding OAuth 原生协议适配。
//!
//! 对齐 Kimi Code CLI (`KimiCLI/1.20.0`) 协议与防风控规范：
//!
//! - **账号隔离的 `device_id`**：优先使用凭证包内 `device_id`，缺失时按
//!   `SHA256("aetherhub-kimicode-device:" + account_key)[..16]` 派生稳定 32 位小写 hex，
//!   杜绝多号共享同一硬编码设备指纹；
//! - **全 ASCII `X-Msh-*` 身份头**：`User-Agent: KimiCLI/1.20.0`、`X-Msh-Platform: kimi_cli`、
//!   `X-Msh-Version`、`X-Msh-Device-Name`、`X-Msh-Device-Model`、`X-Msh-Os-Version`、
//!   `X-Msh-Device-Id`，全部强制 ASCII 净化；
//! - **单飞（Single-Flight）OAuth 续期**：在到期前 300s 或仅有 `refresh_token` 时，自动向
//!   `auth.kimi.com` / `auth.kimi.ai` 的 `/api/oauth/token` 换取新令牌并轮换缓存；
//! - **上游怪癖清洗**：严格校验 `temperature`（关闭思考仅允许 `0.6`，其余仅允许 `1.0`）、
//!   丢弃空 `assistant` 消息、为携带 `tool_calls` 的 `assistant` 消息补齐 `reasoning_content`、
//!   为 `tools[].function.parameters` 补齐 `"type": "object"` 并剔除无引用的 `$defs`/`definitions`；
//! - **本机 CLI 一键探测与导入**：读取 `$KIMI_SHARE_DIR`（默认 `~/.kimi`）下的
//!   `credentials/kimi-code.json` 与 `device_id`（含 macOS / Windows 回退路径）。

use super::common::{
    async_lock_for, jwt_claim_identity, now_unix_ms, provider_matches_local_identity, sha256_hex,
    short_identity_suffix, strip_bearer, upsert_local_pool_provider_with_identity, user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://api.kimi.com/coding/v1";
pub const INTL_BASE_URL: &str = "https://api.kimi.ai/coding/v1";
pub const OAUTH_HOST_COM: &str = "https://auth.kimi.com";
pub const OAUTH_HOST_AI: &str = "https://auth.kimi.ai";
pub const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
pub const CLI_VERSION: &str = "1.20.0";
pub const LOCAL_PROVIDER_NAME: &str = "Kimi Code CLI";

/// 到期前 300 秒触发 OAuth 自动续期。
pub const REFRESH_MARGIN_SECS: i64 = 300;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(20);

pub const SEED_MODELS: &[&str] = &[
    "kimi-for-coding",
    "kimi-for-coding-highspeed",
    "kimi-k3.1-pro",
    "kimi-k3.1-pro-highspeed",
    "kimi-k3",
    "kimi-k2.8-code",
    "kimi-k2.7-code",
    "kimi-k2.6",
    "kimi-k2.5",
    "kimi-k2-thinking",
];

/// Kimi Code CLI OAuth 凭证（兼容裸 Token 与 `~/.kimi/credentials/kimi-code.json`）。
#[derive(Clone, PartialEq, Eq)]
pub struct KimiCodeCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// 过期时间戳（Unix 毫秒）。
    pub expires_at: Option<i64>,
    pub device_id: Option<String>,
    pub base_url: Option<String>,
}

impl fmt::Debug for KimiCodeCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KimiCodeCredentials")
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
            .field("expires_at", &self.expires_at)
            .field("device_id", &self.device_id)
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawKimiCodeJson {
    #[serde(alias = "accessToken", alias = "token")]
    access_token: Option<String>,
    #[serde(alias = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(alias = "expiresAt")]
    expires_at: Option<Value>,
    #[serde(alias = "deviceId")]
    device_id: Option<String>,
    #[serde(alias = "baseUrl")]
    base_url: Option<String>,
    domain: Option<String>,
}

impl KimiCodeCredentials {
    /// 解析裸 Token 或 `kimi-code.json` 凭证包（支持 `expires_at` 浮点秒或毫秒）。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<RawKimiCodeJson>(trimmed) {
                let access_token = parsed
                    .access_token
                    .map(|s| strip_bearer(&s))
                    .unwrap_or_default();
                let refresh_token = parsed
                    .refresh_token
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let expires_at = parsed.expires_at.as_ref().and_then(parse_timestamp_ms);
                let device_id = parsed
                    .device_id
                    .map(|s| sanitize_ascii_header(&s, ""))
                    .filter(|s| !s.is_empty());
                let base_url = parsed
                    .base_url
                    .or(parsed.domain)
                    .map(|s| normalize_domain_or_base_url(&s))
                    .filter(|s| !s.is_empty());
                return Self {
                    access_token,
                    refresh_token,
                    expires_at,
                    device_id,
                    base_url,
                };
            }
        }
        Self {
            access_token: strip_bearer(trimmed),
            refresh_token: None,
            expires_at: None,
            device_id: None,
            base_url: None,
        }
    }

    /// 尝试从 JWT `access_token` 中读取 `exp`（Unix 毫秒）。
    pub fn jwt_exp_ms(&self) -> Option<i64> {
        let payload = self.access_token.trim().split('.').nth(1)?;
        if payload.is_empty() {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
        let v: Value = serde_json::from_slice(&bytes).ok()?;
        v.get("exp").and_then(parse_timestamp_ms)
    }

    /// 优先信任 JWT 自身 `exp`（Unix 毫秒），仅在无 JWT `exp` 时回退 JSON `expires_at`。
    pub fn effective_expires_at_ms(&self) -> Option<i64> {
        self.jwt_exp_ms().or(self.expires_at)
    }

    /// 判断是否需要 OAuth 刷新（缺 `access_token` 或距过期不足 300 秒）。
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh_at(now_unix_ms())
    }

    fn needs_refresh_at(&self, now_ms: i64) -> bool {
        self.needs_refresh_at_with_margin(now_ms, REFRESH_MARGIN_SECS)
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

    /// 返回该账号应使用的 `device_id`：有存储值则直接用，否则按 `account_key` 确定性派生。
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
        if let Some(exp) = self.effective_expires_at_ms() {
            obj.insert("expires_at".into(), json!(exp));
        }
        if let Some(dev) = &self.device_id {
            obj.insert("device_id".into(), Value::String(dev.clone()));
        }
        if let Some(url) = &self.base_url {
            obj.insert("base_url".into(), Value::String(url.clone()));
        }
        Value::Object(obj).to_string()
    }
}

/// 按账号稳定派生 32 位小写 hex `device_id`：
/// `SHA256("aetherhub-kimicode-device:" + account_key)[..16]`。
pub fn derive_device_id(account_key: &str) -> String {
    let hex = sha256_hex(format!("aetherhub-kimicode-device:{}", account_key.trim()).as_bytes());
    hex[..32].to_string()
}

/// 根据推理 `base_url` 选择对应的 OAuth 域名（含 `kimi.ai` 走国际站，否则走 `auth.kimi.com`）。
pub fn oauth_host_for_base_url(base_url: &str) -> &'static str {
    if base_url.to_ascii_lowercase().contains("kimi.ai") {
        OAUTH_HOST_AI
    } else {
        OAUTH_HOST_COM
    }
}

/// 构造 Kimi Code OAuth 刷新与推理共用的全 ASCII `X-Msh-*` 请求头。
///
/// 当 `device_id` 非空时，按 `device_id` 确定性派生每账号独立的 `X-Msh-Device-Name`，
/// 避免多账号号池向同一上游广播完全相同的宿主机 `HOSTNAME`。
pub fn oauth_and_chat_headers(
    access_token: Option<&str>,
    device_id: &str,
) -> Vec<(String, String)> {
    let raw_clean_device_id = sanitize_ascii_header(device_id, "");
    let clean_device_id = if raw_clean_device_id.is_empty() {
        "00000000000000000000000000000000".to_string()
    } else {
        raw_clean_device_id.clone()
    };
    let device_name = if !raw_clean_device_id.is_empty() {
        let digest =
            sha256_hex(format!("aetherhub-kimicode-host:{raw_clean_device_id}").as_bytes());
        format!("dev-{}", &digest[..8])
    } else {
        let raw_host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "aetherhub-host".to_string());
        sanitize_ascii_header(&raw_host, "aetherhub-host")
    };
    let device_model = sanitize_ascii_header(
        &format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        "unknown",
    );
    let os_version = sanitize_ascii_header(
        &format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "unknown",
    );

    let mut headers = vec![
        ("User-Agent".to_string(), format!("KimiCLI/{CLI_VERSION}")),
        ("X-Msh-Platform".to_string(), "kimi_cli".to_string()),
        ("X-Msh-Version".to_string(), CLI_VERSION.to_string()),
        ("X-Msh-Device-Name".to_string(), device_name),
        ("X-Msh-Device-Model".to_string(), device_model),
        ("X-Msh-Os-Version".to_string(), os_version),
        ("X-Msh-Device-Id".to_string(), clean_device_id),
    ];

    if let Some(tok) = access_token {
        let clean_tok = sanitize_ascii_header(&strip_bearer(tok), "");
        if !clean_tok.is_empty() {
            headers.push(("Authorization".to_string(), format!("Bearer {clean_tok}")));
        }
    }

    headers
}

#[derive(Clone)]
struct CachedKimiToken {
    source_hash: String,
    persisted_hash: Option<String>,
    device_id: String,
    creds: KimiCodeCredentials,
}

impl CachedKimiToken {
    fn matches_hash(&self, hash: &str) -> bool {
        self.source_hash == hash || self.persisted_hash.as_deref() == Some(hash)
    }
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedKimiToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedKimiToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 驱逐指定账号在内存中的 Kimi Code 令牌缓存（例如收到 401 时强制重新刷新）。
pub fn invalidate_cached_token(provider_key: &str) {
    let key = provider_key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&key);
}

/// 单飞（Single-Flight）解析并自动续期 Kimi Code OAuth 令牌，返回 `(access_token, device_id)`，
/// 刷新成功后在单飞锁内原子写回 SQLite。
pub async fn resolve_access_token(
    http: &reqwest::Client,
    base_url: &str,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<(String, String), UpstreamError> {
    let (access, dev, _) = resolve_access_token_inner(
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
    Ok((access, dev))
}

/// 强制在单飞锁下执行一次 Kimi Code OAuth 刷新（若 SQLite 已由其他并发请求轮换出更新的未过期令牌则直接复用；
/// 无 `refresh_token` 且无更新令牌时返回 401 Auth 错误，避免重放同一个失效令牌）。
pub async fn resolve_access_token_forced(
    http: &reqwest::Client,
    base_url: &str,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<(String, String), UpstreamError> {
    let (access, dev, _) = resolve_access_token_inner(
        http,
        base_url,
        provider_key,
        raw_credential,
        provider_id,
        secrets,
        REFRESH_MARGIN_SECS,
        true,
        None,
    )
    .await?;
    Ok((access, dev))
}

/// 收到上游 HTTP 401 后携带已知失效的 `failed_access_token` 进入单飞锁：
/// - 若内存缓存或 SQLite 已由并发协程/本机同步轮换出新的未过期令牌（`latest != failed_access_token`），直接复用且不调用 OAuth；
/// - 否则若存在 `refresh_token`，执行一次单飞 OAuth 刷新；
/// - 若缺少 `refresh_token` 且 SQLite 仍只有相同的 `failed_access_token`，返回 401 Auth 错误而非死循环重放。
#[allow(clippy::too_many_arguments)]
pub async fn resolve_access_token_after_401(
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
    let (access, dev, _) = resolve_access_token_inner(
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
    Ok((access, dev))
}

/// 决定账号实际使用的 `device_id`：
/// 优先使用凭证自身绑定（OAuth Device 登录或本机 CLI 持久化）的 `device_id`，
/// 仅当凭证未记录 `device_id` 时才回退至外层注入的 `pinned_device_id` 或账号派生 ID。
fn resolve_device_id(
    creds: &KimiCodeCredentials,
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
    let parsed = KimiCodeCredentials::parse(raw_credential);
    let source_hash = sha256_hex(raw_credential.trim().as_bytes());
    let account_key = if !provider_key.trim().is_empty() {
        provider_key.trim().to_ascii_lowercase()
    } else {
        format!("hash:{source_hash}")
    };
    let pinned_device_id = crate::outbound::pinned_machine_id_for_scope(provider_key)
        .or_else(|| {
            provider_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|pid| {
                    crate::outbound::pinned_machine_id_for_scope(&format!("kimicode:{pid}"))
                })
        })
        .map(|pin| sanitize_ascii_header(&pin, ""))
        .filter(|s| !s.is_empty());
    let device_id = resolve_device_id(&parsed, pinned_device_id.as_deref(), &account_key);
    let now_ms = now_unix_ms();

    // 1. 快路径：命中缓存且未进入 margin_secs 刷新窗口
    if !force_refresh {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&account_key) {
            if entry.matches_hash(&source_hash)
                && !entry
                    .creds
                    .needs_refresh_at_with_margin(now_ms, margin_secs)
            {
                let effective_dev = if entry
                    .creds
                    .device_id
                    .as_deref()
                    .map(|s| sanitize_ascii_header(s, ""))
                    .is_some_and(|s| !s.is_empty())
                {
                    resolve_device_id(&entry.creds, pinned_device_id.as_deref(), &account_key)
                } else {
                    pinned_device_id
                        .clone()
                        .unwrap_or_else(|| entry.device_id.clone())
                };
                return Ok((entry.creds.access_token.clone(), effective_dev, false));
            }
        }
    }

    // 2. 原始凭证本身仍有 > margin_secs 有效期
    if !force_refresh
        && !parsed.access_token.is_empty()
        && !parsed.needs_refresh_at_with_margin(now_ms, margin_secs)
    {
        let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            account_key,
            CachedKimiToken {
                source_hash,
                persisted_hash: None,
                device_id: device_id.clone(),
                creds: parsed.clone(),
            },
        );
        return Ok((parsed.access_token, device_id, false));
    }

    // 3. 无 refresh_token 且无法回查 SQLite 时无法刷新；若已绑定 provider_id + secrets 则进锁重读 SQLite。
    let has_store_lookup = provider_id.is_some_and(|s| !s.trim().is_empty()) && secrets.is_some();
    if parsed.refresh_token.is_none() && !has_store_lookup {
        if force_refresh {
            invalidate_cached_token(&account_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Kimi Code 账号「{provider_key}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        if !parsed.access_token.is_empty() {
            return Ok((parsed.access_token, device_id, false));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Kimi Code 账号「{provider_key}」凭证为空，请重新导入或登录 CLI"),
        ));
    }

    // 4. 慢路径：按账号加单飞锁执行 OAuth refresh_token 换票
    let lock = async_lock_for("kimicode", &account_key);
    let _guard = lock.lock().await;

    let now_after_lock = now_unix_ms();
    let cached_rt = {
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
                    let effective_dev = if entry
                        .creds
                        .device_id
                        .as_deref()
                        .map(|s| sanitize_ascii_header(s, ""))
                        .is_some_and(|s| !s.is_empty())
                    {
                        resolve_device_id(&entry.creds, pinned_device_id.as_deref(), &account_key)
                    } else {
                        pinned_device_id
                            .clone()
                            .unwrap_or_else(|| entry.device_id.clone())
                    };
                    return Ok((entry.creds.access_token.clone(), effective_dev, false));
                }
                entry.creds.refresh_token.clone()
            } else {
                None
            }
        } else {
            None
        }
    };

    // 拿锁后重读 SQLite 最新密文，若其他并发请求或本机热同步已轮换凭证则直接复用，绝不重放旧 RT！
    let mut latest_rt: Option<String> = None;
    let mut latest_access: Option<String> = None;
    let mut sqlite_same_as_failed = false;
    let mut effective_device_id = device_id;
    let mut effective_parsed_base_url = parsed.base_url.clone();
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(Some(latest_sec)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            let latest_raw = latest_sec.expose();
            let latest_hash = sha256_hex(latest_raw.trim().as_bytes());
            let latest = KimiCodeCredentials::parse(latest_raw);
            let latest_dev = resolve_device_id(&latest, pinned_device_id.as_deref(), &account_key);
            let latest_not_expired = !latest.access_token.is_empty()
                && !latest.needs_refresh_at_with_margin(now_after_lock, margin_secs);
            let latest_replaces_failed = force_refresh
                && latest_not_expired
                && failed_access_token.is_some_and(|failed| latest.access_token.as_str() != failed);
            if (!force_refresh && latest_not_expired) || latest_replaces_failed {
                let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    account_key.clone(),
                    CachedKimiToken {
                        source_hash,
                        persisted_hash: Some(latest_hash),
                        device_id: latest_dev.clone(),
                        creds: latest.clone(),
                    },
                );
                return Ok((latest.access_token, latest_dev, false));
            }
            if failed_access_token.is_some_and(|failed| latest.access_token.as_str() == failed) {
                sqlite_same_as_failed = true;
            }
            if latest_hash != source_hash {
                latest_rt = latest.refresh_token;
                if !latest.access_token.is_empty() {
                    latest_access = Some(latest.access_token);
                }
                if latest.device_id.is_some()
                    || (parsed.device_id.is_none() && pinned_device_id.is_none())
                {
                    effective_device_id = latest_dev;
                }
                if latest.base_url.is_some() {
                    effective_parsed_base_url = latest.base_url;
                }
            }
        }
    }

    let device_id = effective_device_id;
    let current_rt = latest_rt
        .or(cached_rt)
        .or_else(|| parsed.refresh_token.clone());

    let Some(rt) = current_rt.filter(|s| !s.trim().is_empty()) else {
        if force_refresh {
            if let Some(acc) = latest_access.filter(|a| {
                !sqlite_same_as_failed
                    && failed_access_token.is_some_and(|failed| a.as_str() != failed)
                    && a != &parsed.access_token
            }) {
                return Ok((acc, device_id, false));
            }
            invalidate_cached_token(&account_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Kimi Code 账号「{provider_key}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        if let Some(acc) = latest_access {
            return Ok((acc, device_id, false));
        }
        if !parsed.access_token.is_empty() {
            return Ok((parsed.access_token, device_id, false));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Kimi Code 账号「{provider_key}」缺少 refresh_token，无法自动续期"),
        ));
    };

    let trimmed_base = base_url.trim().trim_end_matches('/');
    let effective_base =
        if !trimmed_base.is_empty() && !trimmed_base.eq_ignore_ascii_case(DEFAULT_BASE_URL) {
            trimmed_base
        } else {
            effective_parsed_base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if trimmed_base.is_empty() {
                    DEFAULT_BASE_URL
                } else {
                    trimmed_base
                })
        };
    let oauth_host = oauth_host_for_base_url(effective_base);
    let token_url = format!("{oauth_host}/api/oauth/token");

    let form_body = format!(
        "client_id={}&grant_type=refresh_token&refresh_token={}",
        url_encode_component(CLIENT_ID),
        url_encode_component(&rt)
    );

    let mut req = http
        .post(&token_url)
        .timeout(REFRESH_TIMEOUT)
        .header("Content-Type", "application/x-www-form-urlencoded");
    for (k, v) in oauth_and_chat_headers(None, &device_id) {
        req = req.header(k, v);
    }

    let resp = req.body(form_body).send().await.map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Kimi Code 账号「{provider_key}」刷新 OAuth 令牌网络失败：{e}"),
        )
    })?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    if let Some(err) = classify_kimicode_error(provider_key, status, &body_text) {
        if err.kind == UpstreamKind::Auth {
            invalidate_cached_token(&account_key);
        }
        return Err(err);
    }
    if !(200..300).contains(&status) {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            status,
            format!("Kimi Code 账号「{provider_key}」刷新 OAuth 令牌失败（HTTP {status}）"),
        ));
    }

    let body_json: Value = serde_json::from_str(&body_text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Kimi Code 账号「{provider_key}」OAuth 响应非合法 JSON：{e}"),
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
                format!("Kimi Code 账号「{provider_key}」OAuth 响应缺少 access_token"),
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

    let new_expires_at = body_json
        .get("expires_at")
        .or_else(|| body_json.get("expiresAt"))
        .and_then(parse_timestamp_ms)
        .or_else(|| {
            body_json
                .get("expires_in")
                .or_else(|| body_json.get("expiresIn"))
                .and_then(value_as_f64)
                .filter(|&secs| secs.is_finite() && secs > 0.0)
                .map(|secs| now_unix_ms().saturating_add((secs * 1000.0).round() as i64))
        });

    let updated = KimiCodeCredentials {
        access_token: new_access.clone(),
        refresh_token: new_refresh,
        expires_at: new_expires_at,
        device_id: Some(device_id.clone()),
        base_url: effective_parsed_base_url,
    };

    // 在单飞互斥锁内将轮换后的 access_token + refresh_token + expires_at 写回 SQLite！
    let persisted_json = updated.to_cleaned_json();
    let persisted_hash = if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Err(err) = super::persist_provider_secret(sec, pid, &persisted_json) {
            tracing::warn!(
                provider_id = pid,
                %err,
                "Kimi Code 轮换 OAuth 令牌写回 SQLite 失败"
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
            CachedKimiToken {
                source_hash,
                persisted_hash,
                device_id: device_id.clone(),
                creds: updated,
            },
        );
    }

    Ok((new_access, device_id, true))
}

/// 统一保活入口：当 Kimi Code 令牌距过期不足 `margin_secs` 且具备 `refresh_token` 时执行单飞刷新并写回 SQLite。
pub async fn keepalive_refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<bool> {
    let parsed = KimiCodeCredentials::parse(raw_key);
    if parsed
        .refresh_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Ok(false);
    }
    let scope = format!("kimicode:{provider_id}");
    let http = crate::outbound::http_client_for_account(&scope);
    let (_, _, refreshed) = resolve_access_token_inner(
        &http,
        base_url,
        &scope,
        raw_key,
        Some(provider_id),
        Some(secrets),
        margin_secs,
        false,
        None,
    )
    .await
    .map_err(|e| AppError::upstream(e.message))?;
    Ok(refreshed)
}

/// 提取 Kimi Code CLI 稳定账号身份（`user_id` / `uid` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in ["user_id", "userId", "uid", "email"] {
                if let Some(val) = v.get(key) {
                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(s.to_string());
                    }
                    if let Some(n) = val.as_i64() {
                        return Some(n.to_string());
                    }
                }
            }
        }
    }
    let creds = KimiCodeCredentials::parse(trimmed);
    jwt_claim_identity(&creds.access_token)
}

fn can_resync_local_kimicode(
    provider: &KeyProvider,
    current: &KimiCodeCredentials,
    local: &KimiCodeCredentials,
) -> bool {
    let cur_id = jwt_claim_identity(&current.access_token);
    let loc_id = jwt_claim_identity(&local.access_token);
    if let (Some(c), Some(l)) = (cur_id, loc_id) {
        return c.eq_ignore_ascii_case(&l);
    }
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

fn load_local_kimicode_creds() -> Option<KimiCodeCredentials> {
    let cred_path = local_credentials_path()?;
    let mut creds = read_local_credentials_file(&cred_path).ok()?;
    if creds.device_id.is_none() {
        if let Some((_, dev_id)) = find_local_device_id() {
            creds.device_id = Some(dev_id);
        }
    }
    Some(creds)
}

fn try_resync_local_kimicode_with(
    local: &KimiCodeCredentials,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &KimiCodeCredentials,
) -> bool {
    if !can_resync_local_kimicode(provider, current, local) {
        return false;
    }
    if local.access_token.is_empty() && local.refresh_token.is_none() {
        return false;
    }
    if local.access_token == current.access_token && local.refresh_token == current.refresh_token {
        return false;
    }
    let cleaned = local.to_cleaned_json();
    if secrets
        .get(&aetherhub_store::keys::key_provider_secret(&provider.id))
        .ok()
        .flatten()
        .is_some()
        && !provider_matches_local_identity(secrets, provider, &cleaned, extract_account_identity)
    {
        return false;
    }
    if super::persist_provider_secret(secrets, &provider.id, &cleaned).is_err() {
        return false;
    }
    invalidate_cached_token(&format!("kimicode:{}", provider.id));
    true
}

/// 统一保活入口（含本机 `~/.kimi/credentials/kimi-code.json` 安全热同步回退：仅匹配默认 CLI 号或同 `device_id`）。
pub async fn keepalive_kimicode(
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
                "Kimi Code「{}」凭证为空",
                provider.name
            ))
        }
    };
    let creds = KimiCodeCredentials::parse(&raw_key);
    let scope = format!("kimicode:{}", provider.id);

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
                    if let Some(local) = load_local_kimicode_creds() {
                        if try_resync_local_kimicode_with(&local, secrets, provider, &creds) {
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
        if let Some(local) = load_local_kimicode_creds() {
            if try_resync_local_kimicode_with(&local, secrets, provider, &creds) {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "Kimi Code「{}」令牌已临期/过期且缺少 refresh_token",
        provider.name
    ))
}

/// 将对外模型名规整为 Kimi For Coding 上游接受的模型 ID：
/// - `kimi-for-coding`、`kimi-for-coding-highspeed` 原样保留；
/// - `kimi-k2.8` / `kimi-k2.8-code` / `kimi-k2.7-code` → `kimi-for-coding`；
/// - `kimi-k2.7-code-highspeed` → `kimi-for-coding-highspeed`；
/// - `kimi-k3*` / `kimi-k2.6` / `kimi-k2.5` / `kimi-k2*` 剥离 `kimi-` 前缀。
pub fn normalize_upstream_model(model: &str) -> String {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "kimi-for-coding" => "kimi-for-coding".to_string(),
        "kimi-for-coding-highspeed" => "kimi-for-coding-highspeed".to_string(),
        "kimi-k2.8" | "kimi-k2.8-code" | "kimi-k2.7-code" => "kimi-for-coding".to_string(),
        "kimi-k2.8-code-highspeed" | "kimi-k2.7-code-highspeed" => {
            "kimi-for-coding-highspeed".to_string()
        }
        _ if lower.starts_with("kimi-k3") || lower.starts_with("kimi-k2") => {
            trimmed[5..].to_string()
        }
        _ => trimmed.to_string(),
    }
}

/// 按 Kimi Code 上游严格约束清洗 Chat Completions 请求体：
/// 1. `temperature` 规则：`thinking.type == "disabled"` 时仅保留 `0.6`，其余情况仅保留 `1.0`，
///    不符合则移除，避免上游直接报 HTTP 400；
/// 2. `messages[]`：丢弃全空 `assistant` 消息（无 `content`、无 `tool_calls`、无 `reasoning_content`）；
///    对带 `tool_calls` 但缺少/留空 `reasoning_content` 的 `assistant` 消息，以正文文本或
///    `"[reasoning unavailable]"` 补齐；
/// 3. `tools[].function.parameters`：确保存在 `"type": "object"`，并在 schema 中不含 `$ref` 时
///    剔除多余的 `$defs` / `definitions`。
pub fn sanitize_chat_body(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    // 1. 思考开关归一化 + 严格 temperature 校验
    let thinking_obj_disabled = obj
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| {
            t.eq_ignore_ascii_case("disabled")
                || t.eq_ignore_ascii_case("none")
                || t.eq_ignore_ascii_case("off")
        })
        || obj.get("thinking") == Some(&Value::Bool(false));
    let enable_thinking_false = obj
        .get("enable_thinking")
        .and_then(Value::as_bool)
        .is_some_and(|b| !b);
    let effort_off = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| {
            s.eq_ignore_ascii_case("none")
                || s.eq_ignore_ascii_case("off")
                || s.eq_ignore_ascii_case("disabled")
        });

    let thinking_disabled = thinking_obj_disabled || enable_thinking_false || effort_off;
    obj.remove("enable_thinking");
    obj.remove("reasoning_effort");
    if thinking_disabled {
        obj.insert("thinking".to_string(), json!({ "type": "disabled" }));
    }

    let allowed_temp = if thinking_disabled { 0.6_f64 } else { 1.0_f64 };
    if let Some(temp_val) = obj.get("temperature") {
        let keep = temp_val
            .as_f64()
            .is_some_and(|t| (t - allowed_temp).abs() < 1e-6);
        if !keep {
            obj.remove("temperature");
        }
    }

    // 2. messages[] 清理（developer -> system + 丢弃空 assistant + tool_calls 补齐 reasoning_content）
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        messages.retain_mut(|msg| {
            let Some(m) = msg.as_object_mut() else {
                return true;
            };
            if m.get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.eq_ignore_ascii_case("developer"))
            {
                m.insert("role".to_string(), Value::String("system".to_string()));
            }
            let is_assistant = m
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.eq_ignore_ascii_case("assistant"));
            if !is_assistant {
                return true;
            }

            let has_content = m.get("content").is_some_and(content_is_non_empty);
            let has_tool_calls = m
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            let has_reasoning = m
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());

            if !has_content && !has_tool_calls && !has_reasoning {
                return false;
            }

            if has_tool_calls && !has_reasoning {
                let fallback = m
                    .get("content")
                    .and_then(extract_content_text)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "[reasoning unavailable]".to_string());
                m.insert("reasoning_content".to_string(), Value::String(fallback));
            }
            true
        });
    }

    // 3. tools[].function.parameters 规范化
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let Some(params) = tool
                .get_mut("function")
                .and_then(Value::as_object_mut)
                .and_then(|f| f.get_mut("parameters"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            if !params.contains_key("type") {
                params.insert("type".to_string(), Value::String("object".to_string()));
            }
            if !schema_has_active_ref(params) {
                params.remove("$defs");
                params.remove("definitions");
            }
        }
    }
}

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

/// 分类 Kimi Code 上游错误（含 `access_terminated_error` 客户端门控告警、`401`/`403`/`429`）。
/// HTTP 200 且为正常聊天补全/SSE 响应（包含 `"choices"`）时直接放行，防止误杀账号。
pub fn classify_kimicode_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    if status == 200 && is_normal_completion_payload(body) {
        return None;
    }

    let lower = body.to_ascii_lowercase();
    if lower.contains("access_terminated_error") {
        return Some(UpstreamError::new(
            UpstreamKind::Forbidden,
            if status >= 400 { status } else { 403 },
            format!(
                "Kimi Code 账号「{name}」返回 access_terminated_error（触发客户端特征门控/访问被中止），请检查 KimiCLI/X-Msh-* 请求头或切换账号"
            ),
        ));
    }

    if status == 400 && (lower.contains("invalid_grant") || lower.contains("invalid_token")) {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "Kimi Code 账号「{name}」OAuth 令牌无效或已被吊销（HTTP 400 invalid_grant/invalid_token），请重新登录 CLI"
            ),
        ));
    }

    if status == 401 {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "Kimi Code 账号「{name}」鉴权失败（HTTP 401），令牌已失效或被吊销，请重新登录 CLI"
            ),
        ));
    }

    if status == 403 {
        return Some(UpstreamError::new(
            UpstreamKind::Forbidden,
            403,
            format!("Kimi Code 账号「{name}」无权访问或已被限制（HTTP 403）"),
        ));
    }

    if status == 429 {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Kimi Code 账号「{name}」触发频率限制（HTTP 429），已暂时冷却"),
        ));
    }

    None
}

// ---------- 本机 Kimi Code CLI 一键探测与导入 ----------

/// 本机 Kimi Code CLI 凭证探测结果（只读，不含明文 Token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiCodeLocalProbe {
    pub present: bool,
    pub credentials_path: Option<String>,
    pub device_id_path: Option<String>,
    pub has_access_token: bool,
    pub has_refresh_token: bool,
    pub expired: bool,
    pub message: String,
}

fn kimi_share_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KIMI_SHARE_DIR") {
        let p = PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    user_home_dir().map(|h| h.join(".kimi"))
}

fn local_credentials_path() -> Option<PathBuf> {
    let path = kimi_share_dir()?.join("credentials/kimi-code.json");
    path.is_file().then_some(path)
}

fn local_device_id_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(share) = kimi_share_dir() {
        out.push(share.join("device_id"));
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = user_home_dir() {
            out.push(home.join("Library/Application Support/kimi/device_id"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            out.push(appdata.join(r"kimi\device_id"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = user_home_dir() {
            out.push(home.join(".config/kimi/device_id"));
            out.push(home.join(".local/share/kimi/device_id"));
        }
    }
    out
}

fn find_local_device_id() -> Option<(PathBuf, String)> {
    for path in local_device_id_candidates() {
        if !path.is_file() {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            let clean = sanitize_ascii_header(&text, "");
            if !clean.is_empty() {
                return Some((path, clean));
            }
        }
    }
    None
}

fn read_local_credentials_file(path: &Path) -> std::result::Result<KimiCodeCredentials, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return Err("kimi-code.json 不是合法 JSON 对象".to_string());
    }
    let _: Value = serde_json::from_str(trimmed).map_err(|e| format!("JSON 解析失败：{e}"))?;
    Ok(KimiCodeCredentials::parse(trimmed))
}

/// 探测本机是否已登录 Kimi Code CLI（只读，不泄露明文 Token）。
pub fn probe_local_kimicode() -> KimiCodeLocalProbe {
    let device_info = find_local_device_id();
    let device_id_path = device_info.as_ref().map(|(p, _)| p.display().to_string());

    let Some(cred_path) = local_credentials_path() else {
        return KimiCodeLocalProbe {
            present: false,
            credentials_path: None,
            device_id_path,
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            message: "未检测到本机 Kimi Code CLI 凭证（请先运行 `kimi` 完成 OAuth 登录）"
                .to_string(),
        };
    };

    let cred_path_str = cred_path.display().to_string();
    let Ok(creds) = read_local_credentials_file(&cred_path) else {
        return KimiCodeLocalProbe {
            present: true,
            credentials_path: Some(cred_path_str),
            device_id_path,
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            message: "检测到 kimi-code.json 但内容无法解析，请重新在终端执行 Kimi CLI 登录"
                .to_string(),
        };
    };

    let has_access = !creds.access_token.is_empty();
    let has_refresh = creds.refresh_token.is_some();
    let expired = creds.needs_refresh();
    let message = if has_access && has_refresh {
        "已检测到本机 Kimi Code CLI 完整 OAuth 凭证（支持自动续期），可一键导入".to_string()
    } else if has_refresh {
        "已检测到本机 Kimi Code CLI refresh_token，导入后将自动换取新令牌".to_string()
    } else if has_access && !expired {
        "已检测到本机 Kimi Code CLI access_token，可一键导入".to_string()
    } else {
        "检测到本机 Kimi Code CLI 凭证已过期或缺少有效令牌，请重新执行 CLI 登录".to_string()
    };

    KimiCodeLocalProbe {
        present: true,
        credentials_path: Some(cred_path_str),
        device_id_path,
        has_access_token: has_access,
        has_refresh_token: has_refresh,
        expired,
        message,
    }
}

/// 从本机 Kimi Code CLI 一键导入 OAuth 凭证（合并 `device_id`）并保存为 `ApiFormat::Kimicode`。
pub fn import_local_kimicode(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let cred_path = local_credentials_path().ok_or_else(|| {
        AppError::invalid("未找到本机 Kimi Code CLI 凭证文件（credentials/kimi-code.json）。")
            .with_hint("请先安装并登录 Kimi Code CLI，再重试一键导入。")
    })?;

    let mut creds = read_local_credentials_file(&cred_path).map_err(|e| {
        AppError::invalid(format!(
            "读取 Kimi Code CLI 凭证（{}）失败：{e}",
            cred_path.display()
        ))
    })?;

    if creds.access_token.is_empty() && creds.refresh_token.is_none() {
        return Err(
            AppError::invalid("Kimi Code CLI 凭证缺少 access_token 与 refresh_token。")
                .with_hint("请先在终端重新执行 Kimi CLI 登录。"),
        );
    }

    if creds.device_id.is_none() {
        if let Some((_, dev_id)) = find_local_device_id() {
            creds.device_id = Some(dev_id);
        }
    }

    let base_url = creds
        .base_url
        .clone()
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let website = if base_url.to_ascii_lowercase().contains("kimi.ai") {
        "https://kimi.ai"
    } else {
        "https://kimi.com"
    };

    let cleaned_json = creds.to_cleaned_json();
    let identity = extract_account_identity(&cleaned_json);
    let suffix = identity.as_deref().and_then(short_identity_suffix);
    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        website,
        &base_url,
        ApiFormat::Kimicode,
        cleaned_json,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

// ---------- 原生 RFC 8628 Device Code OAuth 登录 ----------

const DEVICE_AUTH_TTL_FALLBACK_SECS: u64 = 600;
const DEVICE_POLL_INTERVAL_DEFAULT_SECS: u64 = 5;
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiCodeDeviceStart {
    pub session_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiCodeDevicePoll {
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
    device_id: String,
    oauth_host: &'static str,
    base_url: &'static str,
    website: &'static str,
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
        .or_else(|| {
            crate::outbound::current_proxy()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(url) = resolved {
        let proxy = reqwest::Proxy::all(&url)
            .map_err(|e| format!("代理节点地址不合法（{url}）：{e}"))?
            .no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
        builder = builder.no_proxy().proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| format!("初始化 Kimi Code OAuth 客户端失败：{e}"))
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
        .ok_or_else(|| "Kimi Code 设备授权响应缺少 device_code".to_string())?
        .to_string();
    let user_code = body
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Kimi Code 设备授权响应缺少 user_code".to_string())?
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
                return Err("Kimi Code 设备授权响应缺少 verification_uri".to_string());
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
        expires_at: Option<i64>,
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
                    format!("Kimi Code 授权失败（{other}）")
                } else {
                    format!("Kimi Code 授权失败（{other}）：{desc}")
                }),
            };
        }
    }

    if !(200..300).contains(&status) {
        let snippet: String = body_text.trim().chars().take(180).collect();
        return ParsedDeviceToken::Error(format!(
            "Kimi Code 轮询令牌失败（HTTP {status}）{}",
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        ));
    }

    let Some(json) = body_json else {
        return ParsedDeviceToken::Error("Kimi Code 令牌响应不是合法 JSON".to_string());
    };

    let Some(access_token) = json
        .get("access_token")
        .or_else(|| json.get("accessToken"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
    else {
        return ParsedDeviceToken::Error("Kimi Code 令牌响应缺少 access_token".to_string());
    };

    let refresh_token = json
        .get("refresh_token")
        .or_else(|| json.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let expires_at = json
        .get("expires_at")
        .or_else(|| json.get("expiresAt"))
        .and_then(parse_timestamp_ms)
        .or_else(|| {
            json.get("expires_in")
                .or_else(|| json.get("expiresIn"))
                .and_then(value_as_f64)
                .filter(|&secs| secs.is_finite() && secs > 0.0)
                .map(|secs| now_unix_ms().saturating_add((secs * 1000.0).round() as i64))
        });

    ParsedDeviceToken::Success {
        access_token,
        refresh_token,
        expires_at,
    }
}

/// 发起 Kimi Code 原生 RFC 8628 Device Code OAuth 登录。
///
/// `realm`: `"intl"` / `"global"` / 包含 `"kimi.ai"` 走国际站 `auth.kimi.ai`，其余默认走 `auth.kimi.com`。
pub async fn start_device_oauth(
    realm: &str,
    proxy_url: Option<&str>,
) -> std::result::Result<KimiCodeDeviceStart, String> {
    let lower = realm.trim().to_ascii_lowercase();
    let is_intl = lower == "intl" || lower == "global" || lower.contains("kimi.ai");
    let (oauth_host, base_url, website) = if is_intl {
        (OAUTH_HOST_AI, INTL_BASE_URL, "https://kimi.ai")
    } else {
        (OAUTH_HOST_COM, DEFAULT_BASE_URL, "https://kimi.com")
    };

    let device_id = Uuid::new_v4().simple().to_string();
    let client = build_device_oauth_client(proxy_url)?;
    let url = format!("{oauth_host}/api/oauth/device_authorization");
    let form_body = format!("client_id={}", url_encode_component(CLIENT_ID));

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json");
    for (k, v) in oauth_and_chat_headers(None, &device_id) {
        req = req.header(k, v);
    }

    let resp = req
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("请求 Kimi Code 设备授权接口失败：{e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let snippet: String = text.trim().chars().take(180).collect();
        return Err(format!(
            "Kimi Code 设备授权接口返回 HTTP {status}{}",
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        ));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 Kimi Code 设备授权响应失败：{e}"))?;
    let parsed = parse_device_authorization_response(&body)?;

    let session_id = Uuid::new_v4().to_string();
    let expires_at = Instant::now() + Duration::from_secs(parsed.expires_in.max(60));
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
                device_id,
                oauth_host,
                base_url,
                website,
                client,
                interval: parsed.interval,
                expires_at,
            },
        );
    }

    Ok(KimiCodeDeviceStart {
        session_id,
        user_code: parsed.user_code,
        verification_uri: parsed.verification_uri,
        verification_uri_complete: parsed.verification_uri_complete,
        expires_in: parsed.expires_in,
        interval: parsed.interval,
    })
}

/// 取消并移除进行中的 Kimi Code 设备授权会话。
pub fn cancel_device_oauth(session_id: &str) -> bool {
    device_oauth_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id)
        .is_some()
}

/// 轮询 Kimi Code 设备授权状态；授权完成后自动持久化到 `key_providers` + `secrets` 并返回保存结果。
pub async fn poll_device_oauth(
    db: &Db,
    secrets: &dyn SecretStore,
    session_id: &str,
    account_name: Option<&str>,
) -> std::result::Result<KimiCodeDevicePoll, String> {
    let (device_code, device_id, oauth_host, base_url, website, client, current_interval) = {
        let mut map = device_oauth_sessions()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(s) = map.get(session_id) else {
            return Ok(KimiCodeDevicePoll {
                status: "expired".into(),
                message: "Kimi Code 授权会话不存在或已过期，请重新发起登录".into(),
                interval: None,
                provider_id: None,
                name: None,
                provider: None,
            });
        };
        if Instant::now() >= s.expires_at {
            map.remove(session_id);
            return Ok(KimiCodeDevicePoll {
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
            s.device_id.clone(),
            s.oauth_host,
            s.base_url,
            s.website,
            s.client.clone(),
            s.interval,
        )
    };

    let url = format!("{oauth_host}/api/oauth/token");
    let form_body = format!(
        "client_id={}&device_code={}&grant_type={}",
        url_encode_component(CLIENT_ID),
        url_encode_component(&device_code),
        url_encode_component(DEVICE_GRANT_TYPE),
    );

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json");
    for (k, v) in oauth_and_chat_headers(None, &device_id) {
        req = req.header(k, v);
    }

    let resp = req
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("轮询 Kimi Code 授权状态网络失败：{e}"))?;
    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    match parse_device_token_response(status, &body_text) {
        ParsedDeviceToken::Pending => Ok(KimiCodeDevicePoll {
            status: "pending".into(),
            message: "等待在浏览器中确认 Kimi Code 授权…".into(),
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
            Ok(KimiCodeDevicePoll {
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
            Ok(KimiCodeDevicePoll {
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
            Ok(KimiCodeDevicePoll {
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
            expires_at,
        } => {
            cancel_device_oauth(session_id);
            let creds = KimiCodeCredentials {
                access_token,
                refresh_token,
                expires_at,
                device_id: Some(device_id),
                base_url: Some(base_url.to_string()),
            };
            let saved =
                save_device_oauth_provider(db, secrets, &creds, base_url, website, account_name)?;
            Ok(KimiCodeDevicePoll {
                status: "completed".into(),
                message: format!("Kimi Code 授权成功，已保存「{}」", saved.name),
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
    creds: &KimiCodeCredentials,
    base_url: &str,
    website: &str,
    account_name: Option<&str>,
) -> std::result::Result<KeyProvider, String> {
    let cleaned_json = creds.to_cleaned_json();
    let incoming_id = extract_account_identity(&cleaned_json);
    let existing = key_providers::list(db).unwrap_or_default();

    let identity_match = incoming_id.as_deref().and_then(|inc| {
        existing.iter().find(|p| {
            if p.api_format != ApiFormat::Kimicode {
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
                let same_conflicts = if same.api_format != ApiFormat::Kimicode {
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
                        (None, Some(_)) => true,
                        _ => false,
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
                (None, super::next_unused_pool_name(&existing, "Kimi Code"))
            }
        }
    };

    let mut models: Vec<String> = matched_provider
        .as_ref()
        .map(|p| p.models.clone())
        .unwrap_or_default();
    for m in SEED_MODELS {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: matched_provider.as_ref().map(|p| p.id.clone()),
        name,
        website: Some(website.to_string()),
        base_url: base_url.to_string(),
        api_format: ApiFormat::Kimicode,
        auth_field: AuthField::AuthToken,
        api_key: Some(cleaned_json),
        models,
        enabled: Some(matched_provider.as_ref().map(|p| p.enabled).unwrap_or(true)),
    };
    key_providers::save(db, secrets, input).map_err(|e| e.message)
}

fn usages_url_for_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return format!("{DEFAULT_BASE_URL}/usages");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("/coding/v1") || lower.ends_with("/v1") {
        format!("{trimmed}/usages")
    } else if lower.ends_with("/coding") {
        format!("{trimmed}/v1/usages")
    } else {
        format!("{trimmed}/coding/v1/usages")
    }
}

fn json_num_str(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        match v.get(k) {
            Some(Value::String(s)) => {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

fn parse_quota_f64(v: &Value, keys: &[&str]) -> Option<f64> {
    for &k in keys {
        if let Some(n) = v.get(k).and_then(value_as_f64).filter(|f| f.is_finite()) {
            return Some(n);
        }
    }
    None
}

fn format_quota_number(v: f64) -> String {
    let clamped = if v.abs() < 1e-9 { 0.0 } else { v };
    if (clamped - clamped.round()).abs() < 1e-6 {
        format!("{}", clamped.round() as i64)
    } else {
        let s = format!("{clamped:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn format_quota_bucket(label: &str, detail: &Value) -> Option<String> {
    let limit_num = parse_quota_f64(detail, &["limit", "total", "quota"]);
    let used_num = parse_quota_f64(detail, &["used", "consumed"]);
    let remaining_num = parse_quota_f64(detail, &["remaining", "remain", "left"]).or_else(|| {
        let l = limit_num?;
        let u = used_num?;
        Some((l - u).max(0.0))
    });
    let limit = limit_num
        .map(format_quota_number)
        .or_else(|| json_num_str(detail, &["limit", "total", "quota"]));
    let used = used_num
        .map(format_quota_number)
        .or_else(|| json_num_str(detail, &["used", "consumed"]));
    let remaining = remaining_num
        .map(format_quota_number)
        .or_else(|| json_num_str(detail, &["remaining", "remain", "left"]));
    match (remaining, limit, used) {
        (Some(rem), Some(lim), Some(u)) => Some(format!("{label} 剩余 {rem}/{lim}（已用 {u}）")),
        (Some(rem), Some(lim), None) => Some(format!("{label} 剩余 {rem}/{lim}")),
        (None, Some(lim), Some(u)) => Some(format!("{label} 已用 {u}/{lim}")),
        (Some(rem), None, _) => Some(format!("{label} 剩余 {rem}")),
        (None, None, Some(u)) => Some(format!("{label} 已用 {u}")),
        _ => None,
    }
}

fn format_usage_summary_json(v: &Value) -> String {
    let mut five_hour: Option<String> = None;
    let mut weekly: Option<String> = None;

    if let Some(limits) = v.get("limits").and_then(Value::as_array) {
        for item in limits {
            let detail = item.get("detail").unwrap_or(item);
            let window = item.get("window");
            let duration = window
                .and_then(|w| w.get("duration"))
                .and_then(value_as_f64)
                .map(|f| f.round() as i64)
                .unwrap_or(0);
            let unit = window
                .and_then(|w| w.get("timeUnit").or_else(|| w.get("time_unit")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            let label = item
                .get("name")
                .or_else(|| item.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();

            let is_5h = (duration == 300 && unit.contains("MINUTE"))
                || (duration == 5 && unit.contains("HOUR"))
                || label.contains("5h")
                || label.contains("5 hour");
            let is_week = (duration == 7 && unit.contains("DAY"))
                || (duration == 168 && unit.contains("HOUR"))
                || (duration == 10_080 && unit.contains("MINUTE"))
                || label.contains("week")
                || label.contains("7d");

            if is_5h && five_hour.is_none() {
                five_hour = format_quota_bucket("5h", detail);
            } else if is_week && weekly.is_none() {
                weekly = format_quota_bucket("周额度", detail);
            }
        }
    }

    if weekly.is_none() {
        if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
            weekly = format_quota_bucket("周额度", usage);
        }
    }

    let mut parts = Vec::new();
    if let Some(h5) = five_hour {
        parts.push(h5);
    }
    if let Some(wk) = weekly {
        parts.push(wk);
    }
    if parts.is_empty() {
        "Kimi Code 额度接口正常（暂无用量明细）".to_string()
    } else {
        parts.join("｜")
    }
}

/// 查询 Kimi Code 实时 5 小时与周额度使用情况（`GET {origin}/coding/v1/usages`），
/// 供 `daily_tasks.rs` 展示精简额度摘要。
pub async fn fetch_usage_summary(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
) -> Result<String> {
    let scope = format!("kimicode:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let (mut access, mut device_id) = resolve_access_token(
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

    let url = usages_url_for_base_url(&provider.base_url);
    for attempt in 0..2 {
        let mut req = http
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/json");
        for (k, v) in oauth_and_chat_headers(Some(&access), &device_id) {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Kimi Code 额度失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let classified = classify_kimicode_error(&provider.name, status, &text);
        let is_auth = status == 401
            || classified
                .as_ref()
                .is_some_and(|e| e.kind == UpstreamKind::Auth);
        if is_auth && attempt == 0 {
            if let Ok((fresh_access, fresh_dev)) = resolve_access_token_after_401(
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
                device_id = fresh_dev;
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
                "Kimi Code 额度接口返回 HTTP {status}"
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::upstream(format!("解析 Kimi Code 额度响应失败：{e}")))?;
        return Ok(format_usage_summary_json(&v));
    }
    Err(AppError::upstream("查询 Kimi Code 额度失败"))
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

fn normalize_domain_or_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let has_scheme = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    let candidate = if has_scheme {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    if let Ok(url) = reqwest::Url::parse(&candidate) {
        if let Some(host) = url.host_str() {
            let host_lower = host.to_ascii_lowercase();
            if host_lower == "kimi.ai" || host_lower.ends_with(".kimi.ai") {
                return INTL_BASE_URL.to_string();
            }
            if host_lower == "kimi.com" || host_lower.ends_with(".kimi.com") {
                return DEFAULT_BASE_URL.to_string();
            }
        }
    }
    if has_scheme {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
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

fn content_is_non_empty(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(parts) => parts.iter().any(|p| {
            if let Some(s) = p.as_str() {
                !s.trim().is_empty()
            } else if let Some(obj) = p.as_object() {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    !t.trim().is_empty()
                } else {
                    // 图片或其他非空结构块视为有效内容
                    !obj.is_empty()
                }
            } else {
                false
            }
        }),
        _ => false,
    }
}

fn extract_content_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(parts) => {
            let mut joined = String::new();
            for p in parts {
                if let Some(t) = p.as_str().or_else(|| p.get("text").and_then(Value::as_str)) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        if !joined.is_empty() {
                            joined.push('\n');
                        }
                        joined.push_str(trimmed);
                    }
                }
            }
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn schema_has_active_ref(params: &serde_json::Map<String, Value>) -> bool {
    params.iter().any(|(k, v)| {
        if k == "$defs" || k == "definitions" {
            return false;
        }
        value_contains_ref(v)
    })
}

fn value_contains_ref(v: &Value) -> bool {
    match v {
        Value::Object(map) => map.contains_key("$ref") || map.values().any(value_contains_ref),
        Value::Array(arr) => arr.iter().any(value_contains_ref),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_parse_raw_token_and_kimi_code_json() {
        let raw = KimiCodeCredentials::parse("Bearer sk_kimi_raw_1");
        assert_eq!(raw.access_token, "sk_kimi_raw_1");
        assert_eq!(raw.refresh_token, None);
        assert_eq!(raw.device_id, None);
        assert!(!raw.needs_refresh());

        let json_str = r#"{
            "access_token": "tok_abc",
            "refresh_token": "rt_xyz",
            "expires_at": 4102444800.5,
            "device_id": "deadbeef0123456789abcdef01234567",
            "domain": "kimi.ai"
        }"#;
        let parsed = KimiCodeCredentials::parse(json_str);
        assert_eq!(parsed.access_token, "tok_abc");
        assert_eq!(parsed.refresh_token.as_deref(), Some("rt_xyz"));
        assert_eq!(parsed.expires_at, Some(4_102_444_800_500));
        assert_eq!(
            parsed.device_id.as_deref(),
            Some("deadbeef0123456789abcdef01234567")
        );
        assert_eq!(parsed.base_url.as_deref(), Some(INTL_BASE_URL));
        assert!(!parsed.needs_refresh());

        // 不同账号确定性派生不同 32 位小写 hex device_id
        let d1 = derive_device_id("account-a");
        let d2 = derive_device_id("account-b");
        assert_eq!(d1.len(), 32);
        assert_eq!(d2.len(), 32);
        assert_ne!(d1, d2);
        assert_eq!(d1, derive_device_id("account-a"));
        assert!(d1
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn normalize_upstream_model_maps_aliases_and_strips_prefix() {
        assert_eq!(
            normalize_upstream_model("kimi-for-coding"),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_upstream_model("kimi-for-coding-highspeed"),
            "kimi-for-coding-highspeed"
        );
        assert_eq!(normalize_upstream_model("kimi-k2.8"), "kimi-for-coding");
        assert_eq!(
            normalize_upstream_model("kimi-k2.8-code"),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_upstream_model("kimi-k2.7-code"),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_upstream_model("kimi-k2.8-code-highspeed"),
            "kimi-for-coding-highspeed"
        );
        assert_eq!(
            normalize_upstream_model("kimi-k2.7-code-highspeed"),
            "kimi-for-coding-highspeed"
        );
        assert_eq!(normalize_upstream_model("kimi-k3.1-pro"), "k3.1-pro");
        assert_eq!(
            normalize_upstream_model("kimi-k3.1-pro-highspeed"),
            "k3.1-pro-highspeed"
        );
        assert_eq!(normalize_upstream_model("kimi-k3"), "k3");
        assert_eq!(normalize_upstream_model("kimi-k2.6"), "k2.6");
        assert_eq!(normalize_upstream_model("kimi-k2.5"), "k2.5");
        assert_eq!(normalize_upstream_model("kimi-k2-thinking"), "k2-thinking");
    }

    #[test]
    fn sanitize_chat_body_enforces_temperature_messages_and_tools() {
        // 默认思考模式：temperature != 1.0 必须移除
        let mut body = json!({
            "model": "kimi-for-coding",
            "temperature": 0.7,
            "messages": [
                { "role": "user", "content": "run ls" },
                { "role": "assistant", "content": "" },
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "ls", "arguments": "{}" } }]
                },
                {
                    "role": "assistant",
                    "content": "Checking files",
                    "tool_calls": [{ "id": "call_2", "type": "function", "function": { "name": "pwd", "arguments": "{}" } }]
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "ls",
                        "parameters": {
                            "properties": { "path": { "type": "string" } },
                            "$defs": { "Unused": { "type": "string" } },
                            "definitions": { "Old": { "type": "number" } }
                        }
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "with_ref",
                        "parameters": {
                            "type": "object",
                            "properties": { "item": { "$ref": "#/$defs/Item" } },
                            "$defs": { "Item": { "type": "string" } }
                        }
                    }
                }
            ]
        });

        sanitize_chat_body(&mut body);

        assert!(body.get("temperature").is_none(), "非 1.0 温度必须剥离");
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "空 assistant 消息必须丢弃");
        assert_eq!(msgs[1]["reasoning_content"], "[reasoning unavailable]");
        assert_eq!(msgs[2]["reasoning_content"], "Checking files");

        let p0 = &body["tools"][0]["function"]["parameters"];
        assert_eq!(p0["type"], "object");
        assert!(p0.get("$defs").is_none());
        assert!(p0.get("definitions").is_none());

        let p1 = &body["tools"][1]["function"]["parameters"];
        assert!(p1.get("$defs").is_some(), "仍有 $ref 时应保留 $defs");

        // 合法 temperature = 1.0 保留
        let mut ok_temp = json!({ "temperature": 1.0 });
        sanitize_chat_body(&mut ok_temp);
        assert_eq!(ok_temp["temperature"], 1.0);

        // thinking.type == "disabled"：仅保留 0.6，剥离 1.0
        let mut disabled_ok = json!({ "thinking": { "type": "disabled" }, "temperature": 0.6 });
        sanitize_chat_body(&mut disabled_ok);
        assert_eq!(disabled_ok["temperature"], 0.6);

        let mut disabled_bad = json!({ "thinking": { "type": "disabled" }, "temperature": 1.0 });
        sanitize_chat_body(&mut disabled_bad);
        assert!(disabled_bad.get("temperature").is_none());

        // developer -> system、enable_thinking: false 与 reasoning_effort: none/off -> thinking: disabled + 保留 0.6
        let mut via_effort_none = json!({
            "reasoning_effort": "none",
            "temperature": 0.6,
            "messages": [{ "role": "developer", "content": "sys" }]
        });
        sanitize_chat_body(&mut via_effort_none);
        assert_eq!(via_effort_none["messages"][0]["role"], "system");
        assert_eq!(via_effort_none["thinking"], json!({ "type": "disabled" }));
        assert!(via_effort_none.get("reasoning_effort").is_none());
        assert_eq!(via_effort_none["temperature"], 0.6);

        let mut via_enable_false = json!({
            "enable_thinking": false,
            "temperature": 0.6
        });
        sanitize_chat_body(&mut via_enable_false);
        assert_eq!(via_enable_false["thinking"], json!({ "type": "disabled" }));
        assert!(via_enable_false.get("enable_thinking").is_none());
        assert_eq!(via_enable_false["temperature"], 0.6);

        let mut via_effort_off = json!({
            "reasoning_effort": "off",
            "temperature": 1.0
        });
        sanitize_chat_body(&mut via_effort_off);
        assert_eq!(via_effort_off["thinking"], json!({ "type": "disabled" }));
        assert!(via_effort_off.get("reasoning_effort").is_none());
        assert!(via_effort_off.get("temperature").is_none());

        // 未禁用思考时也必须始终剔除 enable_thinking 与 reasoning_effort
        let mut thinking_on = json!({
            "enable_thinking": true,
            "reasoning_effort": "high",
            "temperature": 1.0
        });
        sanitize_chat_body(&mut thinking_on);
        assert!(thinking_on.get("enable_thinking").is_none());
        assert!(thinking_on.get("reasoning_effort").is_none());
        assert!(thinking_on.get("thinking").is_none());
        assert_eq!(thinking_on["temperature"], 1.0);
    }

    #[test]
    fn oauth_and_chat_headers_are_all_ascii() {
        let headers = oauth_and_chat_headers(Some("Bearer tok_测试_123"), "dev_中文_abc123");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("User-Agent"), Some("KimiCLI/1.20.0"));
        assert_eq!(get("X-Msh-Platform"), Some("kimi_cli"));
        assert_eq!(get("X-Msh-Version"), Some("1.20.0"));
        assert_eq!(get("X-Msh-Device-Id"), Some("dev__abc123"));
        assert_eq!(get("Authorization"), Some("Bearer tok__123"));
        for (k, v) in &headers {
            assert!(k.is_ascii(), "header key must be ASCII: {k}");
            assert!(
                v.bytes().all(|b| (0x20..=0x7E).contains(&b)),
                "header value must be printable ASCII: {k}={v}"
            );
        }
    }

    #[test]
    fn classify_kimicode_error_handles_gating_auth_and_rate_limit() {
        let gated = classify_kimicode_error(
            "kimi-1",
            403,
            r#"{"error":{"type":"access_terminated_error","message":"client not allowed"}}"#,
        )
        .expect("access_terminated_error must be classified");
        assert_eq!(gated.kind, UpstreamKind::Forbidden);
        assert_eq!(gated.status, 403);
        assert!(gated.message.contains("access_terminated_error"));

        let e400_grant = classify_kimicode_error(
            "kimi-1",
            400,
            r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#,
        )
        .expect("400 invalid_grant must classify as Auth");
        assert_eq!(e400_grant.kind, UpstreamKind::Auth);
        assert_eq!(e400_grant.status, 401);

        let e400_tok = classify_kimicode_error("kimi-1", 400, r#"{"error":"invalid_token"}"#)
            .expect("400 invalid_token must classify as Auth");
        assert_eq!(e400_tok.kind, UpstreamKind::Auth);
        assert_eq!(e400_tok.status, 401);

        let e401 = classify_kimicode_error("kimi-1", 401, "unauthorized").unwrap();
        assert_eq!(e401.kind, UpstreamKind::Auth);
        assert_eq!(e401.status, 401);

        let e403 = classify_kimicode_error("kimi-1", 403, "forbidden").unwrap();
        assert_eq!(e403.kind, UpstreamKind::Forbidden);
        assert_eq!(e403.status, 403);

        let e429 = classify_kimicode_error("kimi-1", 429, "rate limit").unwrap();
        assert_eq!(e429.kind, UpstreamKind::RateLimit);
        assert_eq!(e429.status, 429);

        assert!(classify_kimicode_error("kimi-1", 200, r#"{"choices":[]}"#).is_none());
        assert!(classify_kimicode_error(
            "kimi-1",
            200,
            r#"{"id":"cmpl-1","choices":[{"delta":{"content":"do not trigger access_terminated_error"}}]}"#,
        )
        .is_none());
        assert!(classify_kimicode_error(
            "kimi-1",
            200,
            "data: {\"choices\":[{\"delta\":{\"content\":\"access_terminated_error\"}}]}\n\n",
        )
        .is_none());
    }

    #[tokio::test]
    async fn jwt_exp_beats_stale_json_per_account_device_name_and_sqlite_reread() {
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let valid_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"k1","exp":4102444800}"#);
        let valid_jwt = format!("{hdr}.{valid_pay}.sig");
        let parsed = KimiCodeCredentials::parse(
            &json!({
                "access_token": valid_jwt,
                "refresh_token": "rt_1",
                "expires_at": 1000,
                "device_id": "dev_kimi_a"
            })
            .to_string(),
        );
        assert_eq!(parsed.effective_expires_at_ms(), Some(4_102_444_800_000));
        assert!(
            !parsed.needs_refresh(),
            "有效 JWT exp 不应被陈旧 JSON expires_at 覆盖"
        );

        // 多账号确定性 X-Msh-Device-Name 隔离
        let get_name = |dev: &str| {
            oauth_and_chat_headers(None, dev)
                .into_iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("X-Msh-Device-Name"))
                .map(|(_, v)| v)
                .unwrap()
        };
        let n1 = get_name("dev_kimi_a");
        let n2 = get_name("dev_kimi_b");
        assert!(n1.starts_with("dev-"));
        assert_eq!(n1, get_name("dev_kimi_a"));
        assert_ne!(n1, n2);

        // 锁内重读 SQLite 最新密文
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "kimi-reread-1";
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &json!({
                "access_token": valid_jwt,
                "refresh_token": "rt_new",
                "device_id": "dev_kimi_a"
            })
            .to_string(),
        )
        .unwrap();
        let expired_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"k1","exp":1000}"#);
        let stale_raw = json!({
            "access_token": format!("{hdr}.{expired_pay}.sig"),
            "refresh_token": "rt_old",
            "device_id": "dev_kimi_a"
        })
        .to_string();
        let http = reqwest::Client::new();
        let (tok, dev, refreshed) = resolve_access_token_inner(
            &http,
            DEFAULT_BASE_URL,
            "kimicode:kimi-reread-1",
            &stale_raw,
            Some(pid),
            Some(&secrets),
            300,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(tok, valid_jwt);
        assert_eq!(dev, "dev_kimi_a");
        assert!(!refreshed);
    }

    #[test]
    fn kimicode_device_oauth_parses_authorization_and_token_states() {
        let auth = parse_device_authorization_response(&json!({
            "device_code": "dev_code_123",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://auth.kimi.com/activate",
            "verification_uri_complete": "https://auth.kimi.com/activate?user_code=ABCD-EFGH",
            "expires_in": 900,
            "interval": 6
        }))
        .expect("valid device auth response");
        assert_eq!(auth.device_code, "dev_code_123");
        assert_eq!(auth.user_code, "ABCD-EFGH");
        assert_eq!(auth.verification_uri, "https://auth.kimi.com/activate");
        assert_eq!(
            auth.verification_uri_complete,
            "https://auth.kimi.com/activate?user_code=ABCD-EFGH"
        );
        assert_eq!(auth.expires_in, 900);
        assert_eq!(auth.interval, 6);

        assert_eq!(
            parse_device_token_response(400, r#"{"error":"authorization_pending"}"#),
            ParsedDeviceToken::Pending
        );
        assert_eq!(
            parse_device_token_response(400, r#"{"error":"slow_down"}"#),
            ParsedDeviceToken::SlowDown
        );
        assert!(matches!(
            parse_device_token_response(400, r#"{"error":"expired_token"}"#),
            ParsedDeviceToken::Expired(_)
        ));
        assert!(matches!(
            parse_device_token_response(400, r#"{"error":"access_denied"}"#),
            ParsedDeviceToken::Denied(_)
        ));

        match parse_device_token_response(
            200,
            r#"{"access_token":"Bearer kimi_at_1","refresh_token":"kimi_rt_1","expires_in":3600}"#,
        ) {
            ParsedDeviceToken::Success {
                access_token,
                refresh_token,
                expires_at,
            } => {
                assert_eq!(access_token, "kimi_at_1");
                assert_eq!(refresh_token.as_deref(), Some("kimi_rt_1"));
                assert!(expires_at.is_some());
            }
            other => panic!("expected Success, got {other:?}"),
        }
    }

    #[test]
    fn kimicode_local_resync_guard_blocks_unrelated_device_id() {
        let local =
            KimiCodeCredentials::parse(r#"{"access_token":"tok_new","device_id":"dev_local_1"}"#);
        let other =
            KimiCodeCredentials::parse(r#"{"access_token":"tok_old","device_id":"dev_other_2"}"#);
        let same =
            KimiCodeCredentials::parse(r#"{"access_token":"tok_old","device_id":"dev_local_1"}"#);
        let prov = KeyProvider {
            id: "kimi-2".into(),
            name: "Kimi-2号".into(),
            website: None,
            base_url: DEFAULT_BASE_URL.into(),
            api_format: ApiFormat::Kimicode,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert!(!can_resync_local_kimicode(&prov, &other, &local));
        assert!(can_resync_local_kimicode(&prov, &same, &local));
        let local_prov = KeyProvider {
            name: LOCAL_PROVIDER_NAME.into(),
            ..prov
        };
        assert!(can_resync_local_kimicode(&local_prov, &other, &local));
    }

    #[tokio::test]
    async fn device_id_prefers_credential_over_pinned_and_rereads_sqlite_without_rt() {
        // 1. parsed.device_id 必须优先于合成 pinned_device_id；仅当缺失时回退 pinned_device_id
        let with_dev = KimiCodeCredentials::parse(
            r#"{"access_token":"tok_1","device_id":"bound_oauth_device_99"}"#,
        );
        assert_eq!(
            resolve_device_id(&with_dev, Some("synthetic_pinned_11"), "kimicode:p1"),
            "bound_oauth_device_99"
        );
        let without_dev = KimiCodeCredentials::parse(r#"{"access_token":"tok_1"}"#);
        assert_eq!(
            resolve_device_id(&without_dev, Some("synthetic_pinned_11"), "kimicode:p1"),
            "synthetic_pinned_11"
        );
        assert_eq!(
            resolve_device_id(&without_dev, None, "kimicode:p1"),
            derive_device_id("kimicode:p1")
        );

        // 2. parsed.refresh_token 为 None 且令牌已过期时，仍必须进锁重读 SQLite 复用最新令牌
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let valid_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"u_no_rt","exp":4102444800}"#);
        let valid_jwt = format!("{hdr}.{valid_pay}.sig");
        let expired_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"u_no_rt","exp":1000}"#);
        let expired_jwt = format!("{hdr}.{expired_pay}.sig");

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let pid = "kimi-no-rt-reread";
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &json!({
                "access_token": valid_jwt,
                "device_id": "bound_oauth_device_99"
            })
            .to_string(),
        )
        .unwrap();

        let http = reqwest::Client::new();
        let (tok, dev, refreshed) = resolve_access_token_inner(
            &http,
            DEFAULT_BASE_URL,
            "kimicode:kimi-no-rt-reread",
            &expired_jwt,
            Some(pid),
            Some(&secrets),
            300,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(tok, valid_jwt);
        assert_eq!(dev, "bound_oauth_device_99");
        assert!(!refreshed);

        // 3. poll_device_oauth 按 JWT sub 去重，重复授权同一 Kimi 账号原位更新而不产生重复行
        let sub_a_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"kimi_sub_42","exp":4102444800}"#);
        let jwt_a1 = format!("{hdr}.{sub_a_pay}.sig1");
        let jwt_a2 = format!("{hdr}.{sub_a_pay}.sig2");
        let c1 = KimiCodeCredentials {
            access_token: jwt_a1,
            refresh_token: Some("rt_1".into()),
            expires_at: None,
            device_id: Some("dev_1".into()),
            base_url: Some(DEFAULT_BASE_URL.into()),
        };
        let p1 = save_device_oauth_provider(
            &db,
            &secrets,
            &c1,
            DEFAULT_BASE_URL,
            "https://kimi.com",
            None,
        )
        .unwrap();
        let c2 = KimiCodeCredentials {
            access_token: jwt_a2.clone(),
            refresh_token: Some("rt_2".into()),
            expires_at: None,
            device_id: Some("dev_2".into()),
            base_url: Some(DEFAULT_BASE_URL.into()),
        };
        let p2 = save_device_oauth_provider(
            &db,
            &secrets,
            &c2,
            DEFAULT_BASE_URL,
            "https://kimi.com",
            None,
        )
        .unwrap();
        assert_eq!(p1.id, p2.id, "同 sub 重复 Device OAuth 必须原位更新");
        assert_eq!(key_providers::list(&db).unwrap().len(), 1);

        // 4. usages URL 与格式化摘要验证
        assert_eq!(
            usages_url_for_base_url("https://api.kimi.com/coding/v1"),
            "https://api.kimi.com/coding/v1/usages"
        );
        assert_eq!(
            usages_url_for_base_url("https://api.kimi.com/v1"),
            "https://api.kimi.com/v1/usages"
        );
        assert_eq!(
            usages_url_for_base_url("https://api.kimi.com/coding"),
            "https://api.kimi.com/coding/v1/usages"
        );
        assert_eq!(
            usages_url_for_base_url("https://api.kimi.com"),
            "https://api.kimi.com/coding/v1/usages"
        );
        let summary = format_usage_summary_json(&json!({
            "usage": { "limit": "100", "used": "12", "remaining": "88" },
            "limits": [
                {
                    "window": { "duration": 300, "timeUnit": "TIME_UNIT_MINUTE" },
                    "detail": { "limit": "50", "used": "5", "remaining": "45" }
                }
            ]
        }));
        assert!(summary.contains("5h 剩余 45/50（已用 5）"));
        assert!(summary.contains("周额度 剩余 88/100（已用 12）"));

        // 5. 浮点额度字符串（如 "50.0" / "5.0"）必须仍能准确算出剩余并格式化为整数
        let float_summary = format_usage_summary_json(&json!({
            "limits": [
                {
                    "window": { "duration": 300, "timeUnit": "TIME_UNIT_MINUTE" },
                    "detail": { "limit": "50.0", "used": "5.0" }
                }
            ]
        }));
        assert_eq!(float_summary, "5h 剩余 45/50（已用 5）");
    }

    #[tokio::test]
    async fn save_device_oauth_never_overwrites_other_format_and_401_handles_sqlite_freshness_and_no_rt(
    ) {
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());

        // 1. 同名但不同 ApiFormat 的供应商绝不被覆盖，自动消歧为 "SharedName-2"
        let openai = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "SharedName".into(),
                website: Some("https://api.openai.com".into()),
                base_url: "https://api.openai.com/v1".into(),
                api_format: ApiFormat::OpenaiChat,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk-openai-keep-me-12345678".into()),
                models: vec!["gpt-5".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let kimi_creds = KimiCodeCredentials {
            access_token: "kimi_tok_new".into(),
            refresh_token: Some("kimi_rt_new".into()),
            expires_at: None,
            device_id: Some("dev_k1".into()),
            base_url: Some(DEFAULT_BASE_URL.into()),
        };
        let saved_kimi = save_device_oauth_provider(
            &db,
            &secrets,
            &kimi_creds,
            DEFAULT_BASE_URL,
            "https://kimi.com",
            Some("SharedName"),
        )
        .unwrap();
        assert_ne!(saved_kimi.id, openai.id);
        assert_eq!(saved_kimi.name, "SharedName-2");
        assert_eq!(saved_kimi.api_format, ApiFormat::Kimicode);
        let kept = key_providers::get(&db, &openai.id).unwrap();
        assert_eq!(kept.api_format, ApiFormat::OpenaiChat);
        assert_eq!(
            key_providers::load_key(&secrets, &openai.id)
                .unwrap()
                .expose(),
            "sk-openai-keep-me-12345678"
        );

        // 2. 401 强制刷新：SQLite 已有并发协程轮换出的新未过期令牌时直接采用，不调用 OAuth
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let fresh_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"k401","exp":4102444800}"#);
        let fresh_jwt = format!("{hdr}.{fresh_pay}.fresh");
        let old_pay = URL_SAFE_NO_PAD.encode(r#"{"sub":"k401","exp":4102444800}"#);
        let old_jwt = format!("{hdr}.{old_pay}.old");
        let pid = "kimi-401-fresh";
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &json!({
                "access_token": fresh_jwt,
                "refresh_token": "rt_new",
                "device_id": "dev_401"
            })
            .to_string(),
        )
        .unwrap();
        let old_raw = json!({
            "access_token": old_jwt,
            "refresh_token": "rt_old",
            "device_id": "dev_401"
        })
        .to_string();
        let http = reqwest::Client::new();
        let (tok, dev) = resolve_access_token_after_401(
            &http,
            DEFAULT_BASE_URL,
            "kimicode:kimi-401-fresh",
            &old_raw,
            Some(pid),
            Some(&secrets),
            &old_jwt,
        )
        .await
        .unwrap();
        assert_eq!(tok, fresh_jwt);
        assert_eq!(dev, "dev_401");

        // 3. 无 refresh_token 且 SQLite 仍是同一个失效令牌时，401 刷新必须返回 Auth 401 而非原样重放
        let bare_pid = "kimi-401-no-rt";
        super::super::persist_provider_secret(&secrets, bare_pid, &old_jwt).unwrap();
        let err = resolve_access_token_after_401(
            &http,
            DEFAULT_BASE_URL,
            "kimicode:kimi-401-no-rt",
            &old_jwt,
            Some(bare_pid),
            Some(&secrets),
            &old_jwt,
        )
        .await
        .expect_err("no-RT 401 must fail with Auth 401 instead of looping same token");
        assert_eq!(err.kind, UpstreamKind::Auth);
        assert_eq!(err.status, 401);

        // 无 store 绑定的裸令牌 forced 刷新同样必须返回 Auth 401
        let err_bare = resolve_access_token_forced(
            &http,
            DEFAULT_BASE_URL,
            "kimicode:bare-no-store",
            "bare_failed_tok",
            None,
            None,
        )
        .await
        .expect_err("bare token forced refresh without RT must return 401");
        assert_eq!(err_bare.kind, UpstreamKind::Auth);
        assert_eq!(err_bare.status, 401);
    }

    #[tokio::test]
    async fn kimicode_normalizes_domains_and_blocks_cross_identity_name_overwrite() {
        assert_eq!(
            normalize_domain_or_base_url("https://kimi.ai"),
            INTL_BASE_URL
        );
        assert_eq!(
            normalize_domain_or_base_url("https://www.kimi.com/"),
            DEFAULT_BASE_URL
        );
        assert_eq!(
            normalize_domain_or_base_url("https://kimi.ai.evil.example/v1"),
            "https://kimi.ai.evil.example/v1"
        );

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#);
        let jwt_a = format!(
            "{hdr}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"sub":"acct_a","exp":4102444800}"#)
        );
        let jwt_b = format!(
            "{hdr}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"sub":"acct_b","exp":4102444800}"#)
        );
        let a = save_device_oauth_provider(
            &db,
            &secrets,
            &KimiCodeCredentials::parse(&jwt_a),
            DEFAULT_BASE_URL,
            "https://www.kimi.com/code",
            Some("TeamKimi"),
        )
        .unwrap();
        let b = save_device_oauth_provider(
            &db,
            &secrets,
            &KimiCodeCredentials::parse(&jwt_b),
            DEFAULT_BASE_URL,
            "https://www.kimi.com/code",
            Some("TeamKimi"),
        )
        .unwrap();
        assert_ne!(
            a.id, b.id,
            "different identity must not overwrite existing provider"
        );
        assert_eq!(b.name, "TeamKimi-2");
    }
}
