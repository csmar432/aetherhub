//! 商汤小浣熊（SenseTime Raccoon / `xiaohuanxiong.com`）桌面客户端原生协议适配。
//!
//! 基于小浣熊桌面端 1.3.2 协议要点：
//!
//! - **极简聊天请求头**：仅发送 `authorization: Bearer <access_token>` 与 `connection: close`，
//!   调用方（`wire.rs`）切勿附加 `X-Stainless-*` 或自定义 `User-Agent`，避免触发风控；
//! - **单飞（Single-Flight）令牌刷新**：支持裸 JWT 与 `auth.json` 完整凭证包，到期前 300s
//!   自动在单账号互斥锁下请求 `POST /api/web/auth/v1/refresh`（仅 `Content-Type: application/json`）
//!   轮换 `access_token` / `refresh_token`；
//! - **请求体清洗**：将 `reasoning_effort` 映射为 `raccoon_thinking_level`（仅 `sn-sensenova-*`
//!   与 `sn-deepseek-*` 支持 `off`），剔除上游不接受或忽略的扩展字段；
//! - **精准风控错误分类**：识别 HTTP 200 SSE/JSON 中的业务码 `200109`（3.5 小时风控冷却）与
//!   `200108`（账号模型调用受限）、`401` / `authorization_verify_error` 及 `429`；
//! - **本机桌面端一键导入**：探测并导入 `~/.box-agent/config/auth.json` 及各平台
//!   `office-raccoon/agent/config/auth.json`，保存完整清洗后的 JSON 凭证以支持开箱自动续期。

use super::common::{
    async_lock_for, hex_lower, jwt_claim_identity, now_unix_ms, provider_matches_local_identity,
    sha256_hex, short_identity_suffix, strip_bearer, upsert_local_pool_provider_with_identity,
    user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{ApiFormat, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use uuid::Uuid;

pub const ORIGIN: &str = "https://xiaohuanxiong.com";
pub const DEFAULT_BASE_URL: &str = "https://xiaohuanxiong.com/api/web/llm/v2";
pub const REFRESH_URL: &str = "https://xiaohuanxiong.com/api/web/auth/v1/refresh";
pub const CATALOG_URL: &str = "https://xiaohuanxiong.com/api/web/llm/v2/model_catalog";
pub const LOCAL_PROVIDER_NAME: &str = "商汤小浣熊桌面端";
pub const CLIENT_VERSION: &str = "1.3.2";

/// 业务码 `200109` 触发的风控保护冷却时长：3.5 小时（12,600,000 ms）。
pub const RISK_COOLDOWN_MS: i64 = 12_600_000;

/// HTTP 429 默认冷却时长：600 秒。
const RATE_LIMIT_COOLDOWN_MS: i64 = 600_000;

/// 到期前 300 秒进入刷新窗口。
pub const REFRESH_MARGIN_SECS: i64 = 300;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(20);

pub const SEED_MODELS: &[&str] = &[
    "sn-sensenova-6-9-flash",
    "sn-sensenova-6-8-flash-lite",
    "sn-minimax-m4",
    "sn-glm-5-4",
    "sn-kimi-k3-1-pro",
    "sn-glm-5-3-flash",
    "sn-deepseek-v4-1-flash-1214",
    "sn-deepseek-v4-1-flash-1017",
];

/// 商汤小浣熊账号凭证（支持裸 JWT 与 `auth.json` 完整 JSON 包）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RaccoonCredentials {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// 过期时间戳（Unix 毫秒）。
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub office_identity: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
}

impl fmt::Debug for RaccoonCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaccoonCredentials")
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
            .field("office_identity", &self.office_identity)
            .field("device_id", &self.device_id)
            .field("user_id", &self.user_id)
            .finish()
    }
}

fn value_as_non_empty_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_str_any(obj: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn value_id_any(obj: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(val) = obj.get(k).and_then(value_as_non_empty_id) {
            return Some(val);
        }
    }
    None
}

fn value_ts_any(obj: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        if let Some(ts) = obj.get(k).and_then(parse_timestamp_ms) {
            return Some(ts);
        }
    }
    None
}

fn normalize_office_identity(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
        .map(str::to_string)
}

impl RaccoonCredentials {
    /// 解析商汤小浣熊凭证：支持裸 JWT（自动剥离 `Bearer `）或 JSON 对象
    /// （`access_token`/`accessToken`、`refresh_token`/`refreshToken`、`expires_at`/`expiresAt`、
    /// `office_identity`/`officeIdentity`/`org_code`/`orgCode`、`device_id`/`deviceId`、`user_id`/`userId`/`uid`）。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.is_object() {
                    let inner = v.get("data").filter(|d| d.is_object());
                    let access = value_str_any(&v, &["access_token", "accessToken", "token"])
                        .or_else(|| {
                            inner.and_then(|d| {
                                value_str_any(d, &["access_token", "accessToken", "token"])
                            })
                        })
                        .map(|s| strip_bearer(&s))
                        .unwrap_or_default();
                    let refresh =
                        value_str_any(&v, &["refresh_token", "refreshToken"]).or_else(|| {
                            inner.and_then(|d| value_str_any(d, &["refresh_token", "refreshToken"]))
                        });
                    let expires_at = value_ts_any(&v, &["expires_at", "expiresAt"]).or_else(|| {
                        inner.and_then(|d| value_ts_any(d, &["expires_at", "expiresAt"]))
                    });
                    let office_raw = value_str_any(
                        &v,
                        &["office_identity", "officeIdentity", "org_code", "orgCode"],
                    )
                    .or_else(|| {
                        inner.and_then(|d| {
                            value_str_any(
                                d,
                                &["office_identity", "officeIdentity", "org_code", "orgCode"],
                            )
                        })
                    });
                    let office_identity = normalize_office_identity(office_raw.as_deref());
                    let device_id = value_id_any(
                        &v,
                        &[
                            "device_id",
                            "deviceId",
                            "client_device_id",
                            "trusted_device_id",
                        ],
                    )
                    .or_else(|| {
                        inner.and_then(|d| {
                            value_id_any(
                                d,
                                &[
                                    "device_id",
                                    "deviceId",
                                    "client_device_id",
                                    "trusted_device_id",
                                ],
                            )
                        })
                    });
                    let user_id = value_id_any(&v, &["user_id", "userId", "uid"]).or_else(|| {
                        inner.and_then(|d| value_id_any(d, &["user_id", "userId", "uid"]))
                    });
                    return Self {
                        access_token: access,
                        refresh_token: refresh,
                        expires_at,
                        office_identity,
                        device_id,
                        user_id,
                    };
                }
            }
        }
        Self {
            access_token: strip_bearer(trimmed),
            refresh_token: None,
            expires_at: None,
            office_identity: None,
            device_id: None,
            user_id: None,
        }
    }

    /// 安全解码 JWT payload 并提取 `exp`（统一返回 Unix 毫秒）。
    pub fn jwt_exp_ms(&self) -> Option<i64> {
        let v = decode_jwt_payload(&self.access_token)?;
        v.get("exp").and_then(parse_timestamp_ms)
    }

    /// 安全解码 JWT payload 并提取 `sub`（支持字符串或数字类型）。
    pub fn jwt_sub(&self) -> Option<String> {
        let v = decode_jwt_payload(&self.access_token)?;
        let sub = v.get("sub")?;
        if let Some(s) = sub.as_str() {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        } else if let Some(n) = sub.as_i64() {
            Some(n.to_string())
        } else {
            sub.as_u64().map(|n| n.to_string())
        }
    }

    /// 优先信任 JWT 自身 `exp`（Unix 毫秒），仅在无 JWT `exp` 时回退 JSON `expires_at`，避免陈旧字段误触发刷新。
    pub fn effective_expires_at_ms(&self) -> Option<i64> {
        self.jwt_exp_ms().or(self.expires_at)
    }

    /// 判断当前令牌是否需要刷新（为空，或距 `expires_at` / JWT `exp` 不足 300 秒）。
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

    /// 序列化为清洗后的 JSON 凭证串，用于写入 `KeyProvider` 密文库。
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
        if let Some(org) = normalize_office_identity(self.office_identity.as_deref()) {
            obj.insert("office_identity".into(), Value::String(org));
        }
        if let Some(dev) = self
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("device_id".into(), Value::String(dev.to_string()));
        }
        if let Some(uid) = self
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("user_id".into(), Value::String(uid.to_string()));
        }
        Value::Object(obj).to_string()
    }

    /// 等价别名，供外部调用方持久化完整 JSON 凭证（保留 `office_identity` 与 `device_id`）。
    pub fn to_stored_json(&self) -> String {
        self.to_cleaned_json()
    }
}

#[derive(Clone)]
struct CachedToken {
    source_hash: String,
    persisted_hash: Option<String>,
    creds: RaccoonCredentials,
}

impl CachedToken {
    fn matches_hash(&self, hash: &str) -> bool {
        self.source_hash == hash || self.persisted_hash.as_deref() == Some(hash)
    }
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 驱逐指定账号在内存中的缓存令牌（例如上游返回 401 后强制下次重新刷新）。
pub fn invalidate_cached_token(provider_key: &str) {
    let key = provider_key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&key);
}

fn resolve_cache_key(provider_key: &str, creds: &RaccoonCredentials, source_hash: &str) -> String {
    let trimmed = provider_key.trim();
    if !trimmed.is_empty() {
        trimmed.to_ascii_lowercase()
    } else if let Some(uid) = creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("uid:{uid}")
    } else if let Some(sub) = creds.jwt_sub() {
        format!("sub:{sub}")
    } else {
        format!("hash:{source_hash}")
    }
}

/// 解析并返回完整的商汤小浣熊凭证（含最新轮换后的 `access_token`、`office_identity`、`device_id` 与 `user_id`）。
///
/// - 优先命中进程内单飞缓存（剩余有效期 > 300s 立即返回）；
/// - 即将过期且存在 `refresh_token` 时，在每账号独立异步互斥锁下向 [`REFRESH_URL`]
///   发送 `{"refresh_token": ...}`（仅带 `Content-Type: application/json`），校验 `code == 0`
///   并轮换缓存中的 `access_token` 与 `refresh_token`（响应省略或留空时保留旧 `refresh_token`），
///   且在锁内原子写回 SQLite；
/// - 若无 `refresh_token`，直接返回解析出的最新凭证。
pub async fn resolve_credentials(
    http: &reqwest::Client,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<RaccoonCredentials, UpstreamError> {
    let (creds, _) = resolve_credentials_inner(
        http,
        provider_key,
        raw_credential,
        provider_id,
        secrets,
        REFRESH_MARGIN_SECS,
        false,
    )
    .await?;
    Ok(creds)
}

/// 在单飞锁下执行一次商汤小浣熊强制刷新（若锁内发现缓存或 SQLite 已有轮换后的新令牌则直接复用，
/// 不再锁前驱逐缓存避免击穿单飞保护），返回最新完整凭证。
pub async fn resolve_credentials_forced(
    http: &reqwest::Client,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<RaccoonCredentials, UpstreamError> {
    let (creds, _) = resolve_credentials_inner(
        http,
        provider_key,
        raw_credential,
        provider_id,
        secrets,
        REFRESH_MARGIN_SECS,
        true,
    )
    .await?;
    Ok(creds)
}

/// 解析并返回可用的商汤小浣熊 `access_token`（委托给 [`resolve_credentials`]）。
pub async fn resolve_access_token(
    http: &reqwest::Client,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<String, UpstreamError> {
    resolve_credentials(http, provider_key, raw_credential, provider_id, secrets)
        .await
        .map(|creds| creds.access_token)
}

/// 强制驱逐缓存并在单飞锁下执行一次商汤小浣熊刷新，返回最新 `access_token`（委托给 [`resolve_credentials_forced`]）。
pub async fn resolve_access_token_forced(
    http: &reqwest::Client,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<String, UpstreamError> {
    resolve_credentials_forced(http, provider_key, raw_credential, provider_id, secrets)
        .await
        .map(|creds| creds.access_token)
}

fn parse_refresh_response_credentials(
    body_json: &Value,
    fallback_rt: String,
    preserved_office_identity: Option<String>,
    preserved_device_id: Option<String>,
    preserved_user_id: Option<String>,
    provider_key: &str,
) -> std::result::Result<RaccoonCredentials, UpstreamError> {
    let data = body_json.get("data").unwrap_or(body_json);
    let new_access = data
        .get("access_token")
        .or_else(|| data.get("accessToken"))
        .or_else(|| body_json.get("access_token"))
        .or_else(|| body_json.get("accessToken"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("商汤小浣熊「{provider_key}」刷新响应缺少 access_token"),
            )
        })?;

    let new_refresh = data
        .get("refresh_token")
        .or_else(|| data.get("refreshToken"))
        .or_else(|| body_json.get("refresh_token"))
        .or_else(|| body_json.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(Some(fallback_rt));

    let new_expires_at = data
        .get("expires_at")
        .or_else(|| data.get("expiresAt"))
        .or_else(|| body_json.get("expires_at"))
        .or_else(|| body_json.get("expiresAt"))
        .and_then(parse_timestamp_ms)
        .or_else(|| {
            data.get("expires_in")
                .or_else(|| data.get("expiresIn"))
                .or_else(|| body_json.get("expires_in"))
                .and_then(value_as_i64)
                .filter(|&secs| secs > 0)
                .map(|secs| now_unix_ms().saturating_add(secs.saturating_mul(1000)))
        });

    let raw_refresh_org = data
        .get("office_identity")
        .or_else(|| data.get("officeIdentity"))
        .or_else(|| data.get("org_code"))
        .or_else(|| data.get("orgCode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let new_office_identity = match raw_refresh_org {
        Some(org) => normalize_office_identity(Some(org)),
        None => normalize_office_identity(preserved_office_identity.as_deref()),
    };

    let new_user_id = data
        .get("user_id")
        .or_else(|| data.get("userId"))
        .or_else(|| data.get("uid"))
        .or_else(|| body_json.get("user_id"))
        .and_then(value_as_non_empty_id)
        .or(preserved_user_id);

    Ok(RaccoonCredentials {
        access_token: new_access,
        refresh_token: new_refresh,
        expires_at: new_expires_at,
        office_identity: new_office_identity,
        device_id: preserved_device_id,
        user_id: new_user_id,
    })
}

async fn resolve_credentials_inner(
    http: &reqwest::Client,
    provider_key: &str,
    raw_credential: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    margin_secs: i64,
    force_refresh: bool,
) -> std::result::Result<(RaccoonCredentials, bool), UpstreamError> {
    let parsed = RaccoonCredentials::parse(raw_credential);
    let source_hash = sha256_hex(raw_credential.trim().as_bytes());
    let cache_key = resolve_cache_key(provider_key, &parsed, &source_hash);
    let now_ms = now_unix_ms();

    // 1. 快路径：命中内存缓存且距离过期 > margin_secs
    if !force_refresh {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&cache_key) {
            if entry.matches_hash(&source_hash)
                && !entry
                    .creds
                    .needs_refresh_at_with_margin(now_ms, margin_secs)
            {
                return Ok((entry.creds.clone(), false));
            }
        }
    }

    // 2. 原始凭证本身仍有 > margin_secs 有效期：直接写入缓存并返回
    if !force_refresh
        && !parsed.access_token.is_empty()
        && !parsed.needs_refresh_at_with_margin(now_ms, margin_secs)
    {
        let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            cache_key,
            CachedToken {
                source_hash,
                persisted_hash: None,
                creds: parsed.clone(),
            },
        );
        return Ok((parsed, false));
    }

    // 3. 没有 refresh_token 且无法回查 SQLite 时直接返回原始凭证交由上游判定；
    //    若已绑定 provider_id + secrets，则必须进锁重读 SQLite，避免错过其他并发请求或本机热同步刚写入的新令牌。
    let has_store_lookup = provider_id.is_some_and(|s| !s.trim().is_empty()) && secrets.is_some();
    if parsed.refresh_token.is_none() && !has_store_lookup {
        if !parsed.access_token.is_empty() {
            return Ok((parsed, false));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("商汤小浣熊「{provider_key}」凭证缺少有效 access_token，请重新导入"),
        ));
    }

    // 4. 慢路径：单飞互斥刷新，防止并发请求同时触发 refresh_token 失效
    let lock = async_lock_for("raccoon", &cache_key);
    let _guard = lock.lock().await;

    let now_after_lock = now_unix_ms();
    let cached_rt = {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&cache_key) {
            if entry.matches_hash(&source_hash) {
                let cache_fresh = !entry.creds.access_token.is_empty()
                    && !entry
                        .creds
                        .needs_refresh_at_with_margin(now_after_lock, margin_secs);
                let cache_replaces_failed =
                    force_refresh && cache_fresh && entry.creds.access_token != parsed.access_token;
                if (!force_refresh && cache_fresh) || cache_replaces_failed {
                    return Ok((entry.creds.clone(), false));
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
    let mut latest_creds: Option<RaccoonCredentials> = None;
    let mut preserved_office_identity = parsed.office_identity.clone();
    let mut preserved_device_id = parsed.device_id.clone();
    let mut preserved_user_id = parsed.user_id.clone();
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(Some(latest_sec)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            let latest_raw = latest_sec.expose();
            let latest_hash = sha256_hex(latest_raw.trim().as_bytes());
            let latest = RaccoonCredentials::parse(latest_raw);
            if latest.office_identity.is_some() {
                preserved_office_identity = latest.office_identity.clone();
            }
            if latest.device_id.is_some() {
                preserved_device_id = latest.device_id.clone();
            }
            if latest.user_id.is_some() {
                preserved_user_id = latest.user_id.clone();
            }
            let latest_fresh = !latest.access_token.is_empty()
                && !latest.needs_refresh_at_with_margin(now_after_lock, margin_secs);
            let latest_replaces_failed =
                force_refresh && latest_fresh && latest.access_token != parsed.access_token;
            if (!force_refresh && latest_fresh) || latest_replaces_failed {
                let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    cache_key.clone(),
                    CachedToken {
                        source_hash,
                        persisted_hash: Some(latest_hash),
                        creds: latest.clone(),
                    },
                );
                return Ok((latest, false));
            }
            if latest_hash != source_hash {
                latest_rt = latest.refresh_token.clone();
                if !latest.access_token.is_empty() {
                    latest_creds = Some(latest);
                }
            }
        }
    }

    let current_rt = latest_rt
        .or(cached_rt)
        .or_else(|| parsed.refresh_token.clone());

    let Some(rt) = current_rt.filter(|s| !s.trim().is_empty()) else {
        if force_refresh {
            if let Some(creds) = latest_creds.filter(|c| c.access_token != parsed.access_token) {
                return Ok((creds, false));
            }
            invalidate_cached_token(&cache_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("商汤小浣熊「{provider_key}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        if let Some(creds) = latest_creds {
            return Ok((creds, false));
        }
        if !parsed.access_token.is_empty() {
            return Ok((parsed, false));
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("商汤小浣熊「{provider_key}」缺少 refresh_token，无法自动续期"),
        ));
    };

    let req_body = json!({ "refresh_token": rt }).to_string();
    let resp = http
        .post(REFRESH_URL)
        .timeout(REFRESH_TIMEOUT)
        .header("Content-Type", "application/json")
        .body(req_body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("商汤小浣熊「{provider_key}」刷新令牌网络失败：{e}"),
            )
        })?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();

    if let Some(err) = classify_raccoon_error(provider_key, status, &body_text) {
        if err.kind == UpstreamKind::Auth {
            invalidate_cached_token(&cache_key);
        }
        return Err(err);
    }
    if !(200..300).contains(&status) {
        let kind = if matches!(status, 401 | 403) {
            invalidate_cached_token(&cache_key);
            UpstreamKind::Auth
        } else {
            UpstreamKind::Upstream
        };
        return Err(UpstreamError::new(
            kind,
            status,
            format!("商汤小浣熊「{provider_key}」刷新令牌失败（HTTP {status}）"),
        ));
    }

    let body_json: Value = serde_json::from_str(&body_text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("商汤小浣熊「{provider_key}」刷新响应非合法 JSON：{e}"),
        )
    })?;

    let biz_code = body_json.get("code").and_then(value_as_i64).unwrap_or(-1);
    if biz_code != 0 {
        let msg = extract_error_message(&body_json).unwrap_or_else(|| "未知刷新错误".to_string());
        let kind = if matches!(biz_code, 401 | 10001 | 200003 | 200101)
            || msg.to_ascii_lowercase().contains("authorization")
            || msg.contains("过期")
            || msg.contains("无效")
        {
            UpstreamKind::Auth
        } else {
            UpstreamKind::Upstream
        };
        if kind == UpstreamKind::Auth {
            invalidate_cached_token(&cache_key);
        }
        return Err(UpstreamError::new(
            kind,
            if kind == UpstreamKind::Auth { 401 } else { 502 },
            format!("商汤小浣熊「{provider_key}」刷新令牌失败（code={biz_code}：{msg}）"),
        ));
    }

    let updated = parse_refresh_response_credentials(
        &body_json,
        rt,
        preserved_office_identity,
        preserved_device_id,
        preserved_user_id,
        provider_key,
    )?;

    // 在单飞互斥锁内将轮换后的完整凭证写回 SQLite！
    let persisted_json = updated.to_cleaned_json();
    let persisted_hash = if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Err(err) = super::persist_provider_secret(sec, pid, &persisted_json) {
            tracing::warn!(
                provider_id = pid,
                %err,
                "商汤小浣熊轮换令牌写回 SQLite 失败"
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
            cache_key,
            CachedToken {
                source_hash,
                persisted_hash,
                creds: updated.clone(),
            },
        );
    }

    Ok((updated, true))
}

/// 统一保活入口：当商汤小浣熊令牌距过期不足 `margin_secs` 且具备 `refresh_token` 时执行单飞刷新并写回 SQLite。
pub async fn keepalive_refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    _base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<bool> {
    let parsed = RaccoonCredentials::parse(raw_key);
    if parsed
        .refresh_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Ok(false);
    }
    let scope = format!("raccoon:{provider_id}");
    let http = crate::outbound::http_client_for_account(&scope);
    let (_, refreshed) = resolve_credentials_inner(
        &http,
        &scope,
        raw_key,
        Some(provider_id),
        Some(secrets),
        margin_secs,
        false,
    )
    .await
    .map_err(|e| {
        if e.kind == UpstreamKind::Auth {
            AppError::unauthorized(e.message)
        } else {
            AppError::upstream(e.message)
        }
    })?;
    Ok(refreshed)
}

/// 提取商汤小浣熊稳定账号身份（`user_id` / `uid` / `phone` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let scope = v.get("data").filter(|x| x.is_object()).unwrap_or(&v);
            for key in ["user_id", "userId", "uid", "phone", "email"] {
                if let Some(val) = scope.get(key).or_else(|| v.get(key)) {
                    if let Some(id) = value_as_non_empty_id(val) {
                        return Some(id);
                    }
                }
            }
        }
    }
    let creds = RaccoonCredentials::parse(trimmed);
    creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| creds.jwt_sub())
        .or_else(|| jwt_claim_identity(&creds.access_token))
}

fn can_resync_local_raccoon(
    provider: &KeyProvider,
    current: &RaccoonCredentials,
    local: &RaccoonCredentials,
) -> bool {
    let cur_id = current
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| current.jwt_sub())
        .or_else(|| jwt_claim_identity(&current.access_token));
    let loc_id = local
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| local.jwt_sub())
        .or_else(|| jwt_claim_identity(&local.access_token));
    match (cur_id, loc_id) {
        (Some(cur_sub), Some(loc_sub)) => cur_sub.eq_ignore_ascii_case(&loc_sub),
        (Some(_), None) => false,
        (None, Some(_)) | (None, None) => provider.name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

fn try_resync_local_raccoon_with(
    local: &RaccoonCredentials,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &RaccoonCredentials,
) -> bool {
    if !can_resync_local_raccoon(provider, current, local) {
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
    invalidate_cached_token(&format!("raccoon:{}", provider.id));
    true
}

/// 统一保活入口（含本机 `auth.json` 安全热同步回退：仅匹配默认桌面号或同 JWT `sub`）。
pub async fn keepalive_raccoon(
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
                "商汤小浣熊「{}」凭证为空",
                provider.name
            ))
        }
    };
    let creds = RaccoonCredentials::parse(&raw_key);
    let scope = format!("raccoon:{}", provider.id);

    if creds
        .refresh_token
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        let http = crate::outbound::http_client_for_account(&scope);
        match resolve_credentials_inner(
            &http,
            &scope,
            &raw_key,
            Some(&provider.id),
            Some(secrets),
            margin_secs,
            false,
        )
        .await
        {
            Ok((_, true)) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok((_, false)) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local {
                    if let Some((_, Some(local))) = find_local_auth_file() {
                        if try_resync_local_raccoon_with(&local, secrets, provider, &creds) {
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
        if let Some((_, Some(local))) = find_local_auth_file() {
            if try_resync_local_raccoon_with(&local, secrets, provider, &creds) {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "商汤小浣熊「{}」令牌已临期/过期且缺少 refresh_token",
        provider.name
    ))
}

/// 组装商汤小浣熊桌面端 1.3.2 完整请求头（含 `X-Client-Platform` / `X-Client-Version` /
/// `X-Raccoon-Language` 与企业组织租户 `X-Org-Code`）。
pub fn build_headers(creds: &RaccoonCredentials) -> Vec<(String, String)> {
    let token = strip_bearer(&creds.access_token);
    let mut headers = vec![
        ("authorization".to_string(), format!("Bearer {token}")),
        ("connection".to_string(), "close".to_string()),
        ("X-Client-Platform".to_string(), "desktop-macos".to_string()),
        ("X-Client-Version".to_string(), format!("v{CLIENT_VERSION}")),
        ("X-Raccoon-Language".to_string(), "zh".to_string()),
    ];
    if let Some(org) = creds
        .office_identity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
    {
        headers.push(("X-Org-Code".to_string(), org.to_string()));
    }
    headers
}

/// 兼容旧签名的聊天请求头构造器：支持传入裸 `access_token` 或完整 JSON 凭证；
/// 传入裸 `access_token` 时若命中进程内令牌缓存且携带 `office_identity`，也会自动补齐 `X-Org-Code`。
pub fn build_chat_headers(access_token: &str) -> Vec<(String, String)> {
    let mut creds = RaccoonCredentials::parse(access_token);
    if creds.office_identity.is_none() && !creds.access_token.is_empty() {
        let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = map
            .values()
            .find(|entry| entry.creds.access_token == creds.access_token)
        {
            creds.office_identity = cached.creds.office_identity.clone();
        }
    }
    build_headers(&creds)
}

fn model_can_disable_thinking(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    bare.starts_with("sn-sensenova-") || bare.starts_with("sn-deepseek-")
}

/// 按小浣熊桌面端协议清洗 Chat Completions 请求体：
/// - 映射 `reasoning_effort` → `raccoon_thinking_level`（5 档：`minimal`→`level_1`、`low`→`level_2`、
///   `medium`→`level_3`、`high`→`level_4`、`xhigh`/`max`→`level_5`；`off`/`none`/`disabled` 以及
///   `enable_thinking: false` / `thinking.type == "disabled"` 仅对 `sn-sensenova-*` /
///   `sn-deepseek-*` 写入 `"off"`，其余模型忽略）；
/// - 剔除 `reasoning_effort`、`thinking`、`enable_thinking`、`store`（保留 `stream_options` 以支持流式 token 统计）；
/// - 若无 `max_tokens` 则将 `max_completion_tokens` 转为 `max_tokens`；
/// - 将 `messages[].role == "developer"` 改写为 `"system"`。
pub fn sanitize_chat_body(model: &str, body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    let explicit_disable = obj
        .get("enable_thinking")
        .and_then(Value::as_bool)
        .is_some_and(|b| !b)
        || obj.get("thinking") == Some(&Value::Bool(false))
        || obj
            .get("thinking")
            .and_then(Value::as_object)
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|t| {
                t.eq_ignore_ascii_case("disabled")
                    || t.eq_ignore_ascii_case("none")
                    || t.eq_ignore_ascii_case("off")
            });

    if let Some(effort) = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
    {
        let is_off = matches!(effort.as_str(), "off" | "none" | "disabled");
        let mapped = match effort.as_str() {
            "off" | "none" | "disabled" => model_can_disable_thinking(model).then_some("off"),
            "minimal" => Some("level_1"),
            "low" => Some("level_2"),
            "medium" => Some("level_3"),
            "high" => Some("level_4"),
            "xhigh" | "max" => Some("level_5"),
            _ => None,
        };
        if let Some(level) = mapped {
            obj.insert(
                "raccoon_thinking_level".to_string(),
                Value::String(level.to_string()),
            );
        } else if is_off {
            obj.remove("raccoon_thinking_level");
        }
    } else if explicit_disable {
        if model_can_disable_thinking(model) {
            obj.insert(
                "raccoon_thinking_level".to_string(),
                Value::String("off".to_string()),
            );
        } else {
            obj.remove("raccoon_thinking_level");
        }
    }

    for forbidden in ["reasoning_effort", "thinking", "enable_thinking", "store"] {
        obj.remove(forbidden);
    }

    if let Some(max_comp) = obj.remove("max_completion_tokens") {
        let missing_max = obj.get("max_tokens").is_none_or(Value::is_null);
        if missing_max && !max_comp.is_null() {
            obj.insert("max_tokens".to_string(), max_comp);
        }
    }

    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if let Some(m) = msg.as_object_mut() {
                if m.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.eq_ignore_ascii_case("developer"))
                {
                    m.insert("role".to_string(), Value::String("system".to_string()));
                }
            }
        }
    }
}

/// 解析 `/api/web/llm/v2/model_catalog` 响应，提取去重后的可见对话模型列表：
/// 当存在含 `type` 字段的分类时严格仅保留 `type == "chat"` 的分类；若全部分类均无 `type` 则回退保留全部。
pub fn parse_model_catalog(body: &Value) -> Vec<String> {
    let categories = body
        .pointer("/data/categories")
        .and_then(Value::as_array)
        .or_else(|| body.get("categories").and_then(Value::as_array));

    let Some(categories) = categories else {
        return Vec::new();
    };

    let has_typed_category = categories.iter().any(|cat| {
        cat.get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    });

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cat in categories {
        if has_typed_category {
            let is_chat = cat
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|t| t.eq_ignore_ascii_case("chat"));
            if !is_chat {
                continue;
            }
        }
        let Some(models) = cat.get("models").and_then(Value::as_array) else {
            continue;
        };
        for item in models {
            if item.get("visible").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("model_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            if let Some(name) = name {
                if seen.insert(name.to_ascii_lowercase()) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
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

fn error_envelope_mentions_auth_verify_error(body: &str) -> bool {
    let check_val = |v: &Value| -> bool {
        if v.get("choices").is_some() {
            return false;
        }
        let has_err_shape =
            v.get("error").is_some() || v.get("status").is_some() || v.get("code").is_some();
        if !has_err_shape {
            return false;
        }
        v.to_string()
            .to_ascii_lowercase()
            .contains("authorization_verify_error")
    };
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if check_val(&v) {
                return true;
            }
        }
    }
    for line in trimmed.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or_else(|| line.trim());
        if candidate.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                if check_val(&v) {
                    return true;
                }
            }
        }
    }
    false
}

fn mentions_raccoon_quota(text: &str) -> bool {
    if text.contains("积分不足") || text.contains("余额不足") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("insufficient")
        && (lower.contains("quota")
            || lower.contains("balance")
            || lower.contains("credit")
            || lower.contains("point"))
}

fn error_envelope_mentions_quota(body: &str) -> bool {
    let check_val = |v: &Value| -> bool {
        if v.get("choices").is_some() {
            return false;
        }
        let has_err_shape =
            v.get("error").is_some() || v.get("status").is_some() || v.get("code").is_some();
        if !has_err_shape {
            return false;
        }
        if let Some(msg) = extract_error_message(v) {
            if mentions_raccoon_quota(&msg) {
                return true;
            }
        }
        mentions_raccoon_quota(&v.to_string())
    };
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if check_val(&v) {
                return true;
            }
        }
    }
    for line in trimmed.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or_else(|| line.trim());
        if candidate.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                if check_val(&v) {
                    return true;
                }
            }
        }
    }
    false
}

/// 识别商汤小浣熊专属业务码与风控错误（兼容 HTTP 200 SSE 与普通 JSON 错误体）：
/// - HTTP 200 且为正常聊天补全/SSE 块（包含 `"choices"`）时直接放行，绝不因模型正文提及错误码误杀账号；
/// - `200109` → `RateLimit`（429），触发 3.5 小时风控保护冷却（`RISK_COOLDOWN_MS`）；
/// - `200108` → `Forbidden`（403），账号模型调用已被风控限制；
/// - `402` / `code == 402` / `积分不足` / `余额不足` / `insufficient` → `Quota`（402）；
/// - `401` / `200003` / `authorization_verify_error` → `Auth`（401）；
/// - `429` → `RateLimit`（429），默认冷却 600 秒。
pub fn classify_raccoon_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    if status == 200 && is_normal_completion_payload(body) {
        return None;
    }

    let now_ms = now_unix_ms();
    let biz_code = extract_business_code(body);
    let lower = body.to_ascii_lowercase();
    let allow_raw_scan = status != 200;

    if biz_code == Some(200109) || (allow_raw_scan && contains_numeric_code(body, "200109")) {
        return Some(
            UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!(
                    "商汤小浣熊账号「{name}」返回 200109，触发 3.5 小时风控保护，已暂停该账号并自动切换"
                ),
            )
            .with_reset_at_ms(now_ms.saturating_add(RISK_COOLDOWN_MS)),
        );
    }

    if biz_code == Some(200108) || (allow_raw_scan && contains_numeric_code(body, "200108")) {
        return Some(UpstreamError::new(
            UpstreamKind::Forbidden,
            403,
            format!("商汤小浣熊账号「{name}」返回 200108，账号模型调用已被风控限制"),
        ));
    }

    if status == 401
        || biz_code == Some(200003)
        || (allow_raw_scan && contains_numeric_code(body, "200003"))
        || error_envelope_mentions_auth_verify_error(body)
        || (allow_raw_scan && lower.contains("authorization_verify_error"))
    {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("商汤小浣熊账号「{name}」认证失效（HTTP {status} / authorization_verify_error），请重新登录或同步凭证"),
        ));
    }

    if status == 402
        || biz_code == Some(402)
        || (allow_raw_scan && contains_numeric_code(body, "402"))
        || error_envelope_mentions_quota(body)
        || (allow_raw_scan && mentions_raccoon_quota(body))
    {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("商汤小浣熊账号「{name}」积分或额度不足（HTTP 402），请领取积分或切换账号"),
        ));
    }

    if status == 429 {
        return Some(
            UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!("商汤小浣熊账号「{name}」触发频率限制（HTTP 429），将冷却 600 秒"),
            )
            .with_reset_at_ms(now_ms.saturating_add(RATE_LIMIT_COOLDOWN_MS)),
        );
    }

    None
}

// ---------- 桌面端回环 OAuth 与微信扫码原生登录 API ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonOAuthStart {
    pub auth_url: String,
    pub state: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonQrStart {
    pub code: String,
    pub qr_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonQrPoll {
    /// `"pending"` | `"logging"` | `"success"` | `"canceled"` | `"expired"`
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<RaccoonCredentials>,
}

fn percent_encode_rfc3986(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// 生成商汤小浣熊桌面端回环 OAuth 授权地址与 64 位小写 hex `state`。
pub fn prepare_loopback_oauth(callback_port: u16) -> RaccoonOAuthStart {
    let mut state_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut state_bytes);
    let state = hex_lower(&state_bytes);
    let redirect_uri = format!("http://127.0.0.1:{callback_port}/auth/callback");
    let encoded_redirect = percent_encode_rfc3986(&redirect_uri);
    let auth_url = format!(
        "{ORIGIN}/authorize?login_source=desktop&appname=%E5%95%86%E6%B1%A4%E5%B0%8F%E6%B5%A3%E7%86%8A&desktop_callback=loopback&redirect={encoded_redirect}&state={state}"
    );
    RaccoonOAuthStart {
        auth_url,
        state,
        redirect_uri,
    }
}

/// 生成商汤小浣熊微信扫码登录二维码参数（`code = <unixMs><32hex>`）。
pub fn start_wechat_qr() -> RaccoonQrStart {
    let mut rand_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut rand_bytes);
    let code = format!("{}{}", now_unix_ms(), hex_lower(&rand_bytes));
    let qr_url = format!(
        "{ORIGIN}/login/mp?code={code}&appname=%E5%B0%8F%E6%B5%A3%E7%86%8A%E5%AE%98%E7%BD%91"
    );
    RaccoonQrStart { code, qr_url }
}

fn build_login_http_client(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(25));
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
            .map_err(|e| AppError::invalid(format!("代理地址不合法（{url}）：{e}")))?
            .no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
        builder = builder.no_proxy().proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| AppError::internal(format!("初始化小浣熊登录客户端失败：{e}")))
}

fn percent_decode_query_val(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_params(callback_url: &str) -> HashMap<String, String> {
    let without_frag = callback_url.split('#').next().unwrap_or(callback_url);
    let query = without_frag
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or(without_frag);
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(
            percent_decode_query_val(k.trim()),
            percent_decode_query_val(v.trim()),
        );
    }
    params
}

fn decode_auth_data_credentials(data: &Value) -> Result<RaccoonCredentials> {
    let access_token = data
        .get("access_token")
        .or_else(|| data.get("accessToken"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("小浣熊认证响应缺少 access_token"))?;
    let refresh_token = data
        .get("refresh_token")
        .or_else(|| data.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let office_identity = data
        .get("office_identity")
        .or_else(|| data.get("officeIdentity"))
        .or_else(|| data.get("org_code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
        .map(str::to_string);
    let user_id = data
        .get("user_id")
        .or_else(|| data.get("userId"))
        .or_else(|| data.get("uid"))
        .and_then(value_as_non_empty_id);
    let mut creds = RaccoonCredentials {
        access_token,
        refresh_token,
        expires_at: None,
        office_identity,
        device_id: Some(Uuid::new_v4().to_string()),
        user_id,
    };
    creds.expires_at = creds.jwt_exp_ms().or_else(|| {
        data.get("expires_at")
            .or_else(|| data.get("expiresAt"))
            .and_then(parse_timestamp_ms)
            .or_else(|| {
                data.get("expires_in")
                    .and_then(value_as_i64)
                    .filter(|&s| s > 0)
                    .map(|s| now_unix_ms().saturating_add(s.saturating_mul(1000)))
            })
    });
    Ok(creds)
}

async fn finalize_raccoon_login(
    client: &reqwest::Client,
    base: &str,
    mut creds: RaccoonCredentials,
) -> RaccoonCredentials {
    // 1. 拉取 user_info 核验账号并捕获 office_identity、user_id 及是否已绑定 trusted_device；
    //    绝不用服务端 trusted_device.device_id 覆盖客户端 UUID `creds.device_id`。
    let mut device_already_bound = false;
    let user_url = format!("{base}/api/web/auth/v1/user_info");
    if let Ok(resp) = client
        .get(&user_url)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .send()
        .await
    {
        if let Ok(text) = resp.text().await {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(data) = v.get("data") {
                    if let Some(org) = data
                        .get("office_identity")
                        .and_then(Value::as_str)
                        .map(str::trim)
                    {
                        creds.office_identity = normalize_office_identity(Some(org));
                    }
                    if let Some(uid) = data
                        .get("id")
                        .or_else(|| data.get("user_id"))
                        .or_else(|| data.get("userId"))
                        .or_else(|| data.get("uid"))
                        .and_then(value_as_non_empty_id)
                    {
                        creds.user_id = Some(uid);
                    }
                    if let Some(td) = data.get("trusted_device").filter(|x| x.is_object()) {
                        let has_td_id = td
                            .get("device_id")
                            .or_else(|| td.get("id"))
                            .and_then(value_as_non_empty_id)
                            .is_some();
                        let is_bound = td
                            .get("bound")
                            .or_else(|| td.get("is_bound"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if has_td_id || is_bound {
                            device_already_bound = true;
                        }
                    }
                    if data
                        .get("device_bound")
                        .or_else(|| data.get("is_device_bound"))
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        device_already_bound = true;
                    }
                }
            }
        }
    }

    // 确保保留客户端侧 client_device_id UUID
    let client_device_id = creds
        .device_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    creds.device_id = Some(client_device_id.clone());

    // 2. 仅当 user_info 尚未显示已绑定可信设备时，尽力绑定桌面端可信设备（POST /api/web/auth/v1/devices_current_bind）
    if !device_already_bound {
        let short_dev: String = client_device_id.replace('-', "").chars().take(8).collect();
        let bind_url = format!("{base}/api/web/auth/v1/devices_current_bind");
        let bind_body = json!({
            "client_device_id_source": "unknown",
            "client_device_id": client_device_id,
            "client_platform": "desktop-macos",
            "client_version": CLIENT_VERSION,
            "device_name": format!("raccoon-{short_dev}"),
            "os": "macos",
            "os_version": "14.5.0",
            "application": "desktop",
            "push_permission": "unknown",
        });
        let _ = client
            .post(&bind_url)
            .timeout(Duration::from_secs(10))
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("Content-Type", "application/json")
            .header("X-Client-Platform", "desktop-macos")
            .header("X-Client-Device-ID", &client_device_id)
            .header("X-Client-Version", CLIENT_VERSION)
            .header("X-Request-Id", Uuid::new_v4().to_string())
            .json(&bind_body)
            .send()
            .await;
    }

    // 3. 尽力领取一次性桌面端首次登录积分奖励（POST /api/web/desktop/v1/login/points/grant）
    let grant_url = format!("{base}/api/web/desktop/v1/login/points/grant");
    let mut grant_req = client
        .post(&grant_url)
        .timeout(Duration::from_secs(10))
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("X-Client-Platform", "desktop-macos")
        .header("X-Client-Version", format!("v{CLIENT_VERSION}"));
    if let Some(org) = normalize_office_identity(creds.office_identity.as_deref()) {
        grant_req = grant_req.header("X-Org-Code", org);
    }
    let _ = grant_req.send().await;

    creds
}

/// 完成商汤小浣熊桌面端回环 OAuth 登录：
/// 提取回调 URL 中的 `authorization_code`（或 `code`）换取双令牌，
/// 拉取 `user_info`（含 `office_identity` 与 `user_id`）并尽力执行可信设备绑定与首次登录积分发放。
pub async fn complete_loopback_oauth(
    callback_url: &str,
    expected_state: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<RaccoonCredentials> {
    let params = parse_query_params(callback_url);
    let expected = expected_state.trim();
    if expected.is_empty() {
        return Err(AppError::unauthorized(
            "商汤小浣熊 OAuth 缺少预期 state 参数，已拦截",
        ));
    }
    let got_state = params
        .get("state")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::unauthorized("商汤小浣熊授权回调缺少 state 参数，已拦截"))?;
    if got_state != expected {
        return Err(AppError::unauthorized(
            "商汤小浣熊 OAuth 回调 state 不匹配，请重新发起登录",
        ));
    }
    let code = params
        .get("authorization_code")
        .or_else(|| params.get("code"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::invalid("商汤小浣熊 OAuth 回调 URL 缺少 authorization_code"))?;

    let base = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ORIGIN)
        .trim_end_matches('/');
    let client = build_login_http_client(proxy_url)?;
    let url = format!("{base}/api/web/auth/v1/login_with_authorization_code");
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&json!({ "authorization_code": code }))
        .send()
        .await
        .map_err(|e| AppError::network(format!("小浣熊兑换授权码网络失败：{e}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).map_err(|_| {
        AppError::upstream(format!("小浣熊兑换授权码响应非合法 JSON（HTTP {status}）"))
    })?;
    let biz_code = parsed
        .get("code")
        .and_then(value_as_i64)
        .unwrap_or(if status >= 400 { status as i64 } else { 0 });
    if biz_code != 0 {
        if biz_code == 200035 {
            return Err(AppError::invalid(
                "小浣熊授权码已失效或已被使用，请重新发起登录",
            ));
        }
        let msg = extract_error_message(&parsed).unwrap_or_else(|| format!("code={biz_code}"));
        return Err(AppError::upstream(format!("小浣熊兑换授权码失败：{msg}")));
    }
    let data = parsed.get("data").unwrap_or(&parsed);
    let creds = decode_auth_data_credentials(data)?;
    Ok(finalize_raccoon_login(&client, base, creds).await)
}

/// 轮询商汤小浣熊微信扫码登录状态；当 `status == "success"` 时自动拉取 `user_info`、
/// 尽力绑定设备并触发一次性桌面端首次登录积分发放。
pub async fn poll_wechat_qr(
    code: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<RaccoonQrPoll> {
    let code = code.trim();
    if code.is_empty() {
        return Err(AppError::invalid("小浣熊扫码 code 不能为空"));
    }
    let base = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ORIGIN)
        .trim_end_matches('/');
    let client = build_login_http_client(proxy_url)?;
    let url = format!("{base}/api/web/auth/v1/login_with_qrcode_code");
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&json!({ "qrcode_code": code }))
        .send()
        .await
        .map_err(|e| AppError::network(format!("小浣熊轮询扫码状态网络失败：{e}")))?;
    let status_code = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Ok(RaccoonQrPoll {
            status: "pending".into(),
            message: format!("等待微信扫码确认（HTTP {status_code}）"),
            expired_at: None,
            credentials: None,
        });
    };
    let biz_code = parsed.get("code").and_then(value_as_i64).unwrap_or(-1);
    if biz_code != 0 {
        return Ok(RaccoonQrPoll {
            status: "pending".into(),
            message: "等待微信扫码确认…".into(),
            expired_at: None,
            credentials: None,
        });
    }
    let Some(data) = parsed.get("data") else {
        return Ok(RaccoonQrPoll {
            status: "pending".into(),
            message: "等待微信扫码确认…".into(),
            expired_at: None,
            credentials: None,
        });
    };
    let qr_status = data
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let expired_at = data
        .get("expired_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match qr_status {
        "success" => {
            let has_access_token = data
                .get("access_token")
                .or_else(|| data.get("accessToken"))
                .and_then(Value::as_str)
                .map(strip_bearer)
                .is_some_and(|s| !s.is_empty());
            if !has_access_token {
                return Ok(RaccoonQrPoll {
                    status: "logging".into(),
                    message: "微信扫码已确认，正在等待令牌下发…".into(),
                    expired_at,
                    credentials: None,
                });
            }
            let creds = decode_auth_data_credentials(data)?;
            let finalized = finalize_raccoon_login(&client, base, creds).await;
            Ok(RaccoonQrPoll {
                status: "success".into(),
                message: "商汤小浣熊微信扫码登录成功".into(),
                expired_at,
                credentials: Some(finalized),
            })
        }
        "logging" => Ok(RaccoonQrPoll {
            status: "logging".into(),
            message: "已扫码，请在手机微信上点击确认登录".into(),
            expired_at,
            credentials: None,
        }),
        "canceled" | "cancelled" => Ok(RaccoonQrPoll {
            status: "canceled".into(),
            message: "用户已取消微信登录".into(),
            expired_at,
            credentials: None,
        }),
        "expired" => Ok(RaccoonQrPoll {
            status: "expired".into(),
            message: "二维码已过期，请重新生成".into(),
            expired_at,
            credentials: None,
        }),
        _ => Ok(RaccoonQrPoll {
            status: "pending".into(),
            message: "等待微信扫码确认…".into(),
            expired_at,
            credentials: None,
        }),
    }
}

// ---------- 本机商汤小浣熊桌面端一键探测与导入 ----------

/// 本机商汤小浣熊桌面端凭证探测结果（只读，不含明文 Token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonLocalProbe {
    pub present: bool,
    pub auth_path: Option<String>,
    pub has_access_token: bool,
    pub has_refresh_token: bool,
    pub expired: bool,
    pub message: String,
}

fn local_auth_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = user_home_dir() {
        // 优先 `~/.box-agent/config/auth.json`
        paths.push(home.join(".box-agent").join("config").join("auth.json"));

        #[cfg(target_os = "macos")]
        {
            paths.push(
                home.join("Library")
                    .join("Application Support")
                    .join("office-raccoon")
                    .join("agent")
                    .join("config")
                    .join("auth.json"),
            );
        }
        #[cfg(target_os = "linux")]
        {
            paths.push(
                home.join(".config")
                    .join("office-raccoon")
                    .join("agent")
                    .join("config")
                    .join("auth.json"),
            );
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            paths.push(
                appdata
                    .join("office-raccoon")
                    .join("agent")
                    .join("config")
                    .join("auth.json"),
            );
        }
    }
    paths
}

fn file_mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn find_local_auth_in_candidates(
    candidates: &[PathBuf],
) -> Option<(PathBuf, Option<RaccoonCredentials>)> {
    let mut newest_existing: Option<(u128, PathBuf)> = None;
    let mut newest_valid: Option<(u128, PathBuf, RaccoonCredentials)> = None;

    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let mtime = file_mtime_nanos(path);
        if newest_existing
            .as_ref()
            .is_none_or(|(best_t, _)| mtime > *best_t)
        {
            newest_existing = Some((mtime, path.clone()));
        }
        if let Ok(creds) = read_auth_file(path) {
            if (!creds.access_token.is_empty() || creds.refresh_token.is_some())
                && newest_valid
                    .as_ref()
                    .is_none_or(|(best_t, _, _)| mtime > *best_t)
            {
                newest_valid = Some((mtime, path.clone(), creds));
            }
        }
    }

    if let Some((_, path, creds)) = newest_valid {
        Some((path, Some(creds)))
    } else {
        newest_existing.map(|(_, path)| (path, None))
    }
}

fn find_local_auth_file() -> Option<(PathBuf, Option<RaccoonCredentials>)> {
    find_local_auth_in_candidates(&local_auth_candidates())
}

fn read_auth_file(path: &Path) -> std::result::Result<RaccoonCredentials, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return Err("auth.json 不是合法 JSON 对象".to_string());
    }
    let _: Value = serde_json::from_str(trimmed).map_err(|e| format!("JSON 解析失败：{e}"))?;
    Ok(RaccoonCredentials::parse(trimmed))
}

/// 探测本机商汤小浣熊桌面端登录凭证（仅只读探测，绝不返回明文 Token）。
pub fn probe_local_raccoon() -> RaccoonLocalProbe {
    let Some((path, maybe_creds)) = find_local_auth_file() else {
        return RaccoonLocalProbe {
            present: false,
            auth_path: None,
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            message: "未检测到本机商汤小浣熊桌面端凭证文件（请先安装并登录小浣熊桌面端）"
                .to_string(),
        };
    };

    let path_str = path.display().to_string();
    let Some(creds) = maybe_creds else {
        return RaccoonLocalProbe {
            present: true,
            auth_path: Some(path_str),
            has_access_token: false,
            has_refresh_token: false,
            expired: false,
            message: "检测到小浣熊 auth.json，但未发现有效 access_token / refresh_token，请先登录"
                .to_string(),
        };
    };

    let has_access = !creds.access_token.is_empty();
    let has_refresh = creds.refresh_token.is_some();
    let expired = creds.needs_refresh();
    let message = if has_access && has_refresh {
        "已检测到本机商汤小浣熊桌面端完整凭证（支持自动续期），可一键导入".to_string()
    } else if has_refresh {
        "已检测到本机商汤小浣熊桌面端 refresh_token，导入后将自动换取新令牌".to_string()
    } else if !expired {
        "已检测到本机商汤小浣熊桌面端 access_token，可一键导入".to_string()
    } else {
        "检测到本机小浣熊桌面端令牌已临近/超过有效期，建议先在客户端刷新登录再导入".to_string()
    };

    RaccoonLocalProbe {
        present: true,
        auth_path: Some(path_str),
        has_access_token: has_access,
        has_refresh_token: has_refresh,
        expired,
        message,
    }
}

/// 从本机商汤小浣熊桌面端一键导入凭证并写入/更新「商汤小浣熊桌面端」供应商。
pub fn import_local_raccoon(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let (path, maybe_creds) = find_local_auth_file().ok_or_else(|| {
        AppError::invalid("未找到本机商汤小浣熊桌面端 auth.json 凭证文件。")
            .with_hint("请先安装并登录商汤小浣熊桌面端，再重试一键导入。")
    })?;

    let creds = maybe_creds.ok_or_else(|| {
        AppError::invalid(format!(
            "小浣熊凭证文件（{}）缺少有效的 access_token 或 refresh_token。",
            path.display()
        ))
        .with_hint("请先打开商汤小浣熊桌面端完成登录。")
    })?;

    if creds.access_token.is_empty() && creds.refresh_token.is_none() {
        return Err(AppError::invalid("小浣熊凭证为空，无法导入。")
            .with_hint("请先打开商汤小浣熊桌面端重新登录。"));
    }

    let cleaned_json = creds.to_cleaned_json();
    let identity = extract_account_identity(&cleaned_json);
    let suffix = identity.as_deref().and_then(short_identity_suffix);
    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        ORIGIN,
        DEFAULT_BASE_URL,
        ApiFormat::Raccoon,
        cleaned_json,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

// ---------- 内部辅助函数 ----------

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let payload = token.trim().split('.').nth(1)?;
    if payload.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn parse_timestamp_ms(v: &Value) -> Option<i64> {
    let raw = if let Some(i) = v.as_i64() {
        i as f64
    } else if let Some(u) = v.as_u64() {
        u as f64
    } else if let Some(f) = v.as_f64() {
        f
    } else {
        let s = v.as_str()?;
        s.trim().parse::<f64>().ok()?
    };
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    // < 1e10 视为 Unix 秒，否则视为 Unix 毫秒
    let ms = if raw < 10_000_000_000.0 {
        (raw * 1000.0).round() as i64
    } else {
        raw.round() as i64
    };
    (ms > 0).then_some(ms)
}

fn value_as_i64(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        Some(i)
    } else if let Some(u) = v.as_u64() {
        i64::try_from(u).ok()
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<i64>().ok()
    } else {
        None
    }
}

fn extract_code_from_value(v: &Value) -> Option<i64> {
    v.get("code")
        .and_then(value_as_i64)
        .or_else(|| v.pointer("/error/code").and_then(value_as_i64))
        .or_else(|| v.pointer("/status/code").and_then(value_as_i64))
}

fn extract_business_code(body: &str) -> Option<i64> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(code) = extract_code_from_value(&v) {
                return Some(code);
            }
        }
    }
    // 兼容 HTTP 200 SSE 场景：`data: {"code":200109,...}`
    for line in trimmed.lines() {
        let candidate = line
            .trim()
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or_else(|| line.trim());
        if candidate.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                if let Some(code) = extract_code_from_value(&v) {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn contains_numeric_code(body: &str, code: &str) -> bool {
    body.contains(&format!("\"code\":{code}"))
        || body.contains(&format!("\"code\": {code}"))
        || body.contains(&format!("\"code\":\"{code}\""))
        || body.contains(&format!("\"code\": \"{code}\""))
}

fn extract_error_message(v: &Value) -> Option<String> {
    for ptr in ["/message", "/msg", "/error/message", "/status/message"] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(payload_json: &str) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let pay = URL_SAFE_NO_PAD.encode(payload_json);
        format!("{hdr}.{pay}.sig")
    }

    #[test]
    fn credentials_parse_raw_jwt_and_json_aliases() {
        let future_exp = 4_102_444_800_i64; // 2100-01-01
        let jwt = fake_jwt(&format!(r#"{{"sub":"uid_42","exp":{future_exp}}}"#));

        // 裸 JWT + Bearer 前缀
        let raw_creds = RaccoonCredentials::parse(&format!("Bearer  {jwt}"));
        assert_eq!(raw_creds.access_token, jwt);
        assert_eq!(raw_creds.refresh_token, None);
        assert_eq!(raw_creds.jwt_sub().as_deref(), Some("uid_42"));
        assert_eq!(raw_creds.jwt_exp_ms(), Some(future_exp * 1000));
        assert!(!raw_creds.needs_refresh());

        // JSON camelCase 别名 + 秒级过期时间
        let past_jwt = fake_jwt(r#"{"sub":9001,"exp":1000}"#);
        let json_raw = format!(
            r#"{{"accessToken":"Bearer {past_jwt}","refreshToken":"rt_abc","expiresAt":1790000000}}"#
        );
        let json_creds = RaccoonCredentials::parse(&json_raw);
        assert_eq!(json_creds.access_token, past_jwt);
        assert_eq!(json_creds.refresh_token.as_deref(), Some("rt_abc"));
        assert_eq!(json_creds.expires_at, Some(1_790_000_000_000));
        assert_eq!(json_creds.jwt_sub().as_deref(), Some("9001"));
        assert!(json_creds.needs_refresh(), "JWT exp 已过期必须判定为需刷新");

        // 距离 expires_at 不足 300s 时触发刷新
        let soon_ms = now_unix_ms() + 120_000;
        let soon_json = format!(r#"{{"access_token":"opaque_tok","expires_at":{soon_ms}}}"#);
        let soon_creds = RaccoonCredentials::parse(&soon_json);
        assert!(soon_creds.needs_refresh());
    }

    #[test]
    fn build_headers_includes_client_metadata_and_x_org_code() {
        fn get<'a>(headers: &'a [(String, String)], k: &str) -> Option<&'a str> {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        }

        // 1. 无 office_identity 时不发 X-Org-Code，但携带桌面端头
        let headers = build_chat_headers("Bearer tok_123");
        assert_eq!(get(&headers, "authorization"), Some("Bearer tok_123"));
        assert_eq!(get(&headers, "connection"), Some("close"));
        assert_eq!(get(&headers, "X-Client-Platform"), Some("desktop-macos"));
        assert_eq!(get(&headers, "X-Client-Version"), Some("v1.3.2"));
        assert_eq!(get(&headers, "X-Raccoon-Language"), Some("zh"));
        assert_eq!(get(&headers, "X-Org-Code"), None);

        // 2. 带 office_identity / orgCode 时必须附带 X-Org-Code 且保留在 to_stored_json 中
        let creds = RaccoonCredentials::parse(
            r#"{"accessToken":"tok_org","refreshToken":"rt_1","officeIdentity":"org_ent_99","deviceId":"dev-uuid-1"}"#,
        );
        assert_eq!(creds.office_identity.as_deref(), Some("org_ent_99"));
        assert_eq!(creds.device_id.as_deref(), Some("dev-uuid-1"));
        let stored = creds.to_stored_json();
        let reparsed = RaccoonCredentials::parse(&stored);
        assert_eq!(reparsed.office_identity.as_deref(), Some("org_ent_99"));
        assert_eq!(reparsed.device_id.as_deref(), Some("dev-uuid-1"));

        let org_headers = build_headers(&creds);
        assert_eq!(get(&org_headers, "X-Org-Code"), Some("org_ent_99"));
        assert_eq!(
            get(&org_headers, "X-Client-Platform"),
            Some("desktop-macos")
        );
        assert_eq!(get(&org_headers, "X-Client-Version"), Some("v1.3.2"));
        assert_eq!(get(&org_headers, "X-Raccoon-Language"), Some("zh"));
    }

    #[test]
    fn loopback_oauth_and_wechat_qr_builders_match_protocol() {
        let oauth = prepare_loopback_oauth(45678);
        assert_eq!(oauth.state.len(), 64);
        assert!(oauth
            .state
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_eq!(oauth.redirect_uri, "http://127.0.0.1:45678/auth/callback");
        assert!(oauth.auth_url.starts_with(
            "https://xiaohuanxiong.com/authorize?login_source=desktop&appname=%E5%95%86%E6%B1%A4%E5%B0%8F%E6%B5%A3%E7%86%8A&desktop_callback=loopback&redirect=http%3A%2F%2F127.0.0.1%3A45678%2Fauth%2Fcallback&state="
        ));

        let qr = start_wechat_qr();
        assert!(qr.code.len() >= 45);
        assert!(qr
            .qr_url
            .starts_with("https://xiaohuanxiong.com/login/mp?code="));
        assert!(qr
            .qr_url
            .ends_with("&appname=%E5%B0%8F%E6%B5%A3%E7%86%8A%E5%AE%98%E7%BD%91"));
        assert!(
            qr.qr_url.len() <= 271,
            "QR URL must fit within V10 271-byte cap"
        );
    }

    #[test]
    fn sanitize_chat_body_maps_thinking_levels_and_strips_fields() {
        // sn-sensenova-* 支持 off，且必须保留 stream_options
        let mut body = json!({
            "model": "sn-sensenova-6-9-flash",
            "reasoning_effort": "off",
            "thinking": { "type": "enabled" },
            "enable_thinking": true,
            "store": true,
            "stream_options": { "include_usage": true },
            "max_completion_tokens": 2048,
            "messages": [
                { "role": "developer", "content": "be concise" },
                { "role": "user", "content": "hi" }
            ]
        });
        sanitize_chat_body("sn-sensenova-6-9-flash", &mut body);
        assert_eq!(body["raccoon_thinking_level"], "off");
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("store").is_none());
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");

        // 不支持关闭思考的模型（如 sn-glm-5-4）：off / none 省略 raccoon_thinking_level
        let mut glm_off = json!({ "reasoning_effort": "off" });
        sanitize_chat_body("sn-glm-5-4", &mut glm_off);
        assert!(glm_off.get("raccoon_thinking_level").is_none());

        let mut glm_none = json!({ "reasoning_effort": "none" });
        sanitize_chat_body("sn-glm-5-4", &mut glm_none);
        assert!(glm_none.get("raccoon_thinking_level").is_none());
        assert!(glm_none.get("reasoning_effort").is_none());

        // sn-deepseek-* / sn-sensenova-* 收到 reasoning_effort: "none" -> raccoon_thinking_level: "off"
        let mut ds_none = json!({ "reasoning_effort": "none" });
        sanitize_chat_body("sn-deepseek-v4-1-flash-1214", &mut ds_none);
        assert_eq!(ds_none["raccoon_thinking_level"], "off");
        assert!(ds_none.get("reasoning_effort").is_none());

        // 官方 5 档映射：minimal->level_1, low->level_2, medium->level_3, high->level_4, xhigh|max->level_5
        for (effort, expect) in [
            ("minimal", "level_1"),
            ("low", "level_2"),
            ("medium", "level_3"),
            ("high", "level_4"),
            ("xhigh", "level_5"),
            ("max", "level_5"),
        ] {
            let mut b = json!({ "reasoning_effort": effort });
            sanitize_chat_body("sn-glm-5-4", &mut b);
            assert_eq!(b["raccoon_thinking_level"], expect, "effort={effort}");
        }
    }

    #[test]
    fn parse_model_catalog_filters_hidden_and_deduplicates() {
        let catalog = json!({
            "code": 0,
            "data": {
                "categories": [
                    {
                        "name": "SenseNova",
                        "models": [
                            { "name": "sn-sensenova-6-9-flash", "visible": true },
                            { "name": "sn-hidden-beta", "visible": false },
                            { "model_name": "sn-glm-5-4" }
                        ]
                    },
                    {
                        "name": "Duplicated",
                        "models": [
                            { "name": "SN-GLM-5-4", "visible": true },
                            { "name": "sn-deepseek-v4-1-flash-1214" }
                        ]
                    }
                ]
            }
        });
        let models = parse_model_catalog(&catalog);
        assert_eq!(
            models,
            vec![
                "sn-sensenova-6-9-flash",
                "sn-glm-5-4",
                "sn-deepseek-v4-1-flash-1214"
            ]
        );

        // 存在 type 字段时严格只保留 type == "chat" 分类，剔除 image/embedding 等非 chat 分类
        let typed_catalog = json!({
            "code": 0,
            "data": {
                "categories": [
                    {
                        "type": "chat",
                        "models": [
                            { "name": "sn-chat-1", "visible": true },
                            { "name": "sn-chat-hidden", "visible": false }
                        ]
                    },
                    {
                        "type": "image",
                        "models": [
                            { "name": "sn-img-gen", "visible": true }
                        ]
                    },
                    {
                        "type": "embedding",
                        "models": [
                            { "name": "sn-emb-1", "visible": true }
                        ]
                    }
                ]
            }
        });
        assert_eq!(parse_model_catalog(&typed_catalog), vec!["sn-chat-1"]);
    }

    #[test]
    fn classify_raccoon_error_handles_risk_and_auth_codes() {
        let before = now_unix_ms();
        // HTTP 200 SSE 中夹带 200109 风控码
        let e200109 = classify_raccoon_error(
            "raccoon-1",
            200,
            "data: {\"status\":{\"code\":200109,\"message\":\"risk control\"}}\n\n",
        )
        .expect("200109 must be classified");
        assert_eq!(e200109.kind, UpstreamKind::RateLimit);
        assert_eq!(e200109.status, 429);
        let reset = e200109.reset_at_ms.expect("200109 must set reset_at_ms");
        assert!(reset >= before + RISK_COOLDOWN_MS - 1000);
        assert!(reset <= before + RISK_COOLDOWN_MS + 10_000);

        // 200108 -> Forbidden 403
        let e200108 = classify_raccoon_error(
            "raccoon-1",
            200,
            r#"{"error":{"code":200108,"message":"account restricted"}}"#,
        )
        .expect("200108 must be classified");
        assert_eq!(e200108.kind, UpstreamKind::Forbidden);
        assert_eq!(e200108.status, 403);

        // 401 / authorization_verify_error -> Auth 401
        let e401 = classify_raccoon_error(
            "raccoon-1",
            200,
            r#"{"error":{"type":"authorization_verify_error"}}"#,
        )
        .expect("authorization_verify_error must be classified");
        assert_eq!(e401.kind, UpstreamKind::Auth);
        assert_eq!(e401.status, 401);

        // 200003 -> Auth 401（而非 502）
        let e200003 = classify_raccoon_error(
            "raccoon-1",
            200,
            r#"{"code":200003,"message":"refresh token expired"}"#,
        )
        .expect("200003 must classify as Auth");
        assert_eq!(e200003.kind, UpstreamKind::Auth);
        assert_eq!(e200003.status, 401);

        // HTTP 402 / JSON code 402 / 积分不足 -> Quota 402
        let q_http = classify_raccoon_error("raccoon-1", 402, "payment required")
            .expect("HTTP 402 must classify as Quota");
        assert_eq!(q_http.kind, UpstreamKind::Quota);
        assert_eq!(q_http.status, 402);

        let q_code = classify_raccoon_error("raccoon-1", 200, r#"{"code":"402","message":"ok"}"#)
            .expect("code 402 must classify as Quota");
        assert_eq!(q_code.kind, UpstreamKind::Quota);
        assert_eq!(q_code.status, 402);

        let q_zh = classify_raccoon_error(
            "raccoon-1",
            200,
            r#"{"code":10099,"message":"账号积分不足"}"#,
        )
        .expect("积分不足 must classify as Quota");
        assert_eq!(q_zh.kind, UpstreamKind::Quota);
        assert_eq!(q_zh.status, 402);

        // HTTP 429 -> RateLimit 600s
        let e429 = classify_raccoon_error("raccoon-1", 429, "too many requests")
            .expect("429 must be classified");
        assert_eq!(e429.kind, UpstreamKind::RateLimit);
        assert_eq!(e429.status, 429);
        assert!(e429.reset_at_ms.is_some());

        // HTTP 200 正常聊天补全/SSE 块内提及 200109 / 200108 / authorization_verify_error 绝不误杀
        assert!(classify_raccoon_error(
            "raccoon-1",
            200,
            r#"{"id":"cmpl-1","choices":[{"delta":{"content":"Error \"code\":200109 or \"code\":200108 and authorization_verify_error"}}]}"#,
        )
        .is_none());
        assert!(classify_raccoon_error(
            "raccoon-1",
            200,
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"content\":\"\\\"code\\\":200109 authorization_verify_error\"}}]}\n\n",
        )
        .is_none());
    }

    #[tokio::test]
    async fn jwt_exp_beats_stale_json_and_sqlite_reread_avoids_replay() {
        let valid_jwt = fake_jwt(r#"{"sub":"u_valid","exp":4102444800}"#);
        let raw_with_stale_exp = json!({
            "access_token": valid_jwt,
            "refresh_token": "rt_1",
            "expires_at": 1000
        })
        .to_string();
        let creds = RaccoonCredentials::parse(&raw_with_stale_exp);
        assert_eq!(creds.effective_expires_at_ms(), Some(4_102_444_800_000));
        assert!(
            !creds.needs_refresh(),
            "有效 JWT exp 不应被陈旧 expires_at 误判过期"
        );

        // 锁内重读 SQLite 最新密文测试
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "raccoon-reread-1";
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &json!({"access_token": valid_jwt, "refresh_token": "rt_new"}).to_string(),
        )
        .unwrap();

        let expired_jwt = fake_jwt(r#"{"sub":"u_valid","exp":1000}"#);
        let stale_raw = json!({"access_token": expired_jwt, "refresh_token": "rt_old"}).to_string();
        let http = reqwest::Client::new();
        let (creds, refreshed) = resolve_credentials_inner(
            &http,
            "raccoon:raccoon-reread-1",
            &stale_raw,
            Some(pid),
            Some(&secrets),
            300,
            false,
        )
        .await
        .unwrap();
        assert_eq!(creds.access_token, valid_jwt);
        assert!(!refreshed);

        // 传入裸过期 JWT（不含 refresh_token）时也必须进锁重读 SQLite，复用已轮换的新令牌
        let bare_expired_jwt = fake_jwt(r#"{"sub":"u_valid","exp":1000}"#);
        let (creds2, refreshed2) = resolve_credentials_inner(
            &http,
            "raccoon:raccoon-reread-2",
            &bare_expired_jwt,
            Some(pid),
            Some(&secrets),
            300,
            false,
        )
        .await
        .unwrap();
        assert_eq!(creds2.access_token, valid_jwt);
        assert!(!refreshed2);
    }

    #[tokio::test]
    async fn loopback_oauth_rejects_missing_empty_and_mismatched_state() {
        let missing = complete_loopback_oauth(
            "http://127.0.0.1:45678/auth/callback?authorization_code=abc",
            "expected_csrf_state_123",
            None,
            Some("http://127.0.0.1:1"),
        )
        .await
        .expect_err("missing state must be rejected");
        assert!(
            missing
                .to_string()
                .contains("商汤小浣熊授权回调缺少 state 参数，已拦截"),
            "unexpected error: {missing}"
        );

        let empty = complete_loopback_oauth(
            "http://127.0.0.1:45678/auth/callback?authorization_code=abc&state=",
            "expected_csrf_state_123",
            None,
            Some("http://127.0.0.1:1"),
        )
        .await
        .expect_err("empty state must be rejected");
        assert!(
            empty
                .to_string()
                .contains("商汤小浣熊授权回调缺少 state 参数，已拦截"),
            "unexpected error: {empty}"
        );

        let mismatched = complete_loopback_oauth(
            "http://127.0.0.1:45678/auth/callback?authorization_code=abc&state=wrong_state",
            "expected_csrf_state_123",
            None,
            Some("http://127.0.0.1:1"),
        )
        .await
        .expect_err("mismatched state must be rejected");
        assert!(
            mismatched.to_string().contains("state 不匹配"),
            "unexpected error: {mismatched}"
        );
    }

    #[test]
    fn refresh_response_filters_personal_office_identity_and_preserves_metadata() {
        let resp_personal = json!({
            "code": 0,
            "data": {
                "access_token": "iam_tok_new",
                "refresh_token": "rt_new",
                "office_identity": "personal",
                "expires_in": 3600
            }
        });
        let updated = parse_refresh_response_credentials(
            &resp_personal,
            "rt_old".into(),
            Some("org_prev".into()),
            Some("client-uuid-1".into()),
            Some("uid_iam_99".into()),
            "raccoon:test",
        )
        .expect("refresh parse should succeed");
        assert_eq!(updated.access_token, "iam_tok_new");
        assert_eq!(updated.refresh_token.as_deref(), Some("rt_new"));
        assert_eq!(updated.office_identity, None);
        assert_eq!(updated.device_id.as_deref(), Some("client-uuid-1"));
        assert_eq!(updated.user_id.as_deref(), Some("uid_iam_99"));

        // 未返回 office_identity 时继承旧值，但若旧值为 "personal" 也必须过滤
        let resp_omitted = json!({
            "code": 0,
            "data": { "access_token": "iam_tok_2" }
        });
        let kept_org = parse_refresh_response_credentials(
            &resp_omitted,
            "rt_old".into(),
            Some("org_ent_1".into()),
            Some("client-uuid-1".into()),
            Some("uid_iam_99".into()),
            "raccoon:test",
        )
        .unwrap();
        assert_eq!(kept_org.office_identity.as_deref(), Some("org_ent_1"));
        assert_eq!(kept_org.refresh_token.as_deref(), Some("rt_old"));

        let stripped_personal = parse_refresh_response_credentials(
            &resp_omitted,
            "rt_old".into(),
            Some("Personal".into()),
            None,
            None,
            "raccoon:test",
        )
        .unwrap();
        assert_eq!(stripped_personal.office_identity, None);
    }

    #[test]
    fn extract_account_identity_uses_user_id_for_non_jwt_iam_tokens() {
        let creds = RaccoonCredentials {
            access_token: "iam_opaque_non_jwt_token_xyz".into(),
            refresh_token: Some("rt_1".into()),
            expires_at: None,
            office_identity: Some("org_7".into()),
            device_id: Some("dev-uuid-7".into()),
            user_id: Some("iam_user_555".into()),
        };
        let stored = creds.to_stored_json();
        let reparsed = RaccoonCredentials::parse(&stored);
        assert_eq!(reparsed.user_id.as_deref(), Some("iam_user_555"));
        assert_eq!(
            extract_account_identity(&stored).as_deref(),
            Some("iam_user_555")
        );
        // 支持数字型 user_id
        assert_eq!(
            extract_account_identity(r#"{"access_token":"opaque","user_id":88001}"#).as_deref(),
            Some("88001")
        );
    }

    #[tokio::test]
    async fn poll_wechat_qr_early_success_without_token_returns_logging_and_finalize_preserves_client_device_id(
    ) {
        use axum::extract::State;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct MockState {
            bind_hits: AtomicUsize,
        }
        let st = Arc::new(MockState {
            bind_hits: AtomicUsize::new(0),
        });

        let app = Router::new()
            .route(
                "/api/web/auth/v1/login_with_qrcode_code",
                post(|Json(body): Json<Value>| async move {
                    let code = body["qrcode_code"].as_str().unwrap_or("");
                    if code == "early_no_tok" {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "status": "success",
                                "expired_at": "2099-01-01T00:00:00Z"
                            }
                        }))
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "status": "success",
                                "access_token": "iam_qr_tok_1",
                                "refresh_token": "iam_qr_rt_1"
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/web/auth/v1/user_info",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "id": "usr_from_userinfo_42",
                            "office_identity": "org_bound_9",
                            "trusted_device": { "device_id": "server_trusted_dev_999" }
                        }
                    }))
                }),
            )
            .route(
                "/api/web/auth/v1/devices_current_bind",
                post(|State(s): State<Arc<MockState>>| async move {
                    s.bind_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "code": 0, "data": { "device_id": "server_bind_id" } }))
                }),
            )
            .route(
                "/api/web/desktop/v1/login/points/grant",
                post(|| async { Json(json!({ "code": 0 })) }),
            )
            .with_state(st.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let origin = format!("http://{addr}");

        // 1. status == "success" 但无 access_token -> 返回 logging 继续轮询，绝不报错
        let early = poll_wechat_qr("early_no_tok", None, Some(&origin))
            .await
            .expect("early success without token should return logging");
        assert_eq!(early.status, "logging");
        assert!(early.credentials.is_none());

        // 2. status == "success" 带 access_token -> 捕获 user_info.data.id，不覆盖 client UUID，且已绑定设备时跳过 devices_current_bind
        let ok = poll_wechat_qr("ready_tok", None, Some(&origin))
            .await
            .expect("qr poll with token should succeed");
        assert_eq!(ok.status, "success");
        let creds = ok.credentials.expect("credentials must be present");
        assert_eq!(creds.user_id.as_deref(), Some("usr_from_userinfo_42"));
        assert_eq!(creds.office_identity.as_deref(), Some("org_bound_9"));
        assert_ne!(
            creds.device_id.as_deref(),
            Some("server_trusted_dev_999"),
            "client UUID device_id must not be overwritten by trusted_device.device_id"
        );
        assert!(creds.device_id.as_deref().is_some_and(|s| s.len() == 36));
        assert_eq!(
            st.bind_hits.load(Ordering::SeqCst),
            0,
            "devices_current_bind must be skipped when user_info indicates device already bound"
        );

        server.abort();
    }

    #[test]
    fn find_local_auth_picks_newest_mtime_across_all_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("auth_older.json");
        let newer = dir.path().join("auth_newer.json");

        std::fs::write(
            &older,
            r#"{"access_token":"old_tok","refresh_token":"old_rt"}"#,
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(
            &newer,
            r#"{"access_token":"new_tok","refresh_token":"new_rt"}"#,
        )
        .unwrap();

        // 即使 older 排在 candidates 前面，也必须选中 mtime 更新的 newer
        let (picked_path, picked_creds) =
            find_local_auth_in_candidates(&[older.clone(), newer.clone()])
                .expect("should find local auth");
        assert_eq!(picked_path, newer);
        assert_eq!(picked_creds.unwrap().access_token, "new_tok");
    }

    #[tokio::test]
    async fn resolve_credentials_returns_full_refreshed_metadata_from_sqlite() {
        let valid_jwt = fake_jwt(r#"{"sub":"u_meta","exp":4102444800}"#);
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "raccoon-meta-1";
        let latest_json = json!({
            "access_token": valid_jwt,
            "refresh_token": "rt_meta_new",
            "office_identity": "org_latest_88",
            "device_id": "client-dev-88",
            "user_id": "uid_88"
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, pid, &latest_json).unwrap();

        let expired_jwt = fake_jwt(r#"{"sub":"u_meta","exp":1000}"#);
        let stale_raw = json!({
            "access_token": expired_jwt,
            "refresh_token": "rt_meta_old",
            "office_identity": "org_stale_1"
        })
        .to_string();
        let http = reqwest::Client::new();
        let resolved = resolve_credentials(
            &http,
            "raccoon:raccoon-meta-1",
            &stale_raw,
            Some(pid),
            Some(&secrets),
        )
        .await
        .expect("resolve_credentials should succeed");
        assert_eq!(resolved.access_token, valid_jwt);
        assert_eq!(resolved.office_identity.as_deref(), Some("org_latest_88"));
        assert_eq!(resolved.device_id.as_deref(), Some("client-dev-88"));
        assert_eq!(resolved.user_id.as_deref(), Some("uid_88"));
    }

    #[test]
    fn raccoon_local_resync_guard_blocks_unrelated_sub() {
        let local = RaccoonCredentials::parse(&fake_jwt(r#"{"sub":"sub_a","exp":4102444800}"#));
        let other = RaccoonCredentials::parse(&fake_jwt(r#"{"sub":"sub_b","exp":1000}"#));
        let same = RaccoonCredentials::parse(&fake_jwt(r#"{"sub":"sub_a","exp":1000}"#));
        let prov = KeyProvider {
            id: "rac-2".into(),
            name: "小浣熊-2号".into(),
            website: None,
            base_url: DEFAULT_BASE_URL.into(),
            api_format: ApiFormat::Raccoon,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert!(!can_resync_local_raccoon(&prov, &other, &local));
        assert!(can_resync_local_raccoon(&prov, &same, &local));
        let local_prov = KeyProvider {
            name: LOCAL_PROVIDER_NAME.into(),
            ..prov
        };
        assert!(!can_resync_local_raccoon(&local_prov, &other, &local));
        let no_sub = RaccoonCredentials::parse("opaque_token_without_jwt");
        assert!(can_resync_local_raccoon(&local_prov, &no_sub, &local));
    }

    #[tokio::test]
    async fn raccoon_value_parse_empty_org_auth_precedence_and_empty_state_guard() {
        // 1. 无 token 的合法 JSON（含非字符串字段）返回空 access_token，绝不把 JSON 原文当 Bearer
        let empty = RaccoonCredentials::parse(r#"{"device_id":12345,"data":"ignored"}"#);
        assert!(empty.access_token.is_empty());
        assert_eq!(empty.device_id.as_deref(), Some("12345"));

        // 2. 刷新响应返回空串 office_identity:"" 必须保留原企业身份
        let resp_empty_org = json!({
            "code": 0,
            "data": { "access_token": "tok_new", "office_identity": "" }
        });
        let parsed = parse_refresh_response_credentials(
            &resp_empty_org,
            "rt_1".into(),
            Some("org_keep".into()),
            None,
            None,
            "raccoon:test",
        )
        .unwrap();
        assert_eq!(parsed.office_identity.as_deref(), Some("org_keep"));

        // 3. HTTP 401 含 insufficient_scope 必须判为 Auth 而非 Quota
        let auth_err = classify_raccoon_error(
            "raccoon-1",
            401,
            r#"{"error":"insufficient_scope","message":"insufficient permissions"}"#,
        )
        .unwrap();
        assert_eq!(auth_err.kind, UpstreamKind::Auth);

        // 4. expected_state 为空时必须拒绝 OAuth 回调
        let err = complete_loopback_oauth(
            "http://127.0.0.1:45678/auth/callback?authorization_code=abc&state=s1",
            "",
            None,
            Some("http://127.0.0.1:1"),
        )
        .await
        .expect_err("empty expected_state must be rejected");
        assert!(err.to_string().contains("state"));
    }
}
