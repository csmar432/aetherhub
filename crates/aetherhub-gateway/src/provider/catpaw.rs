//! 美团 CatPaw（猫爪 / CatDesk）原生 4 步 Direct SSE 协议与本地凭证一键接入。
//!
//! 协议流程（基于 `ai.catpaw.meituan.com` / `catx.nocode.cn` 原生 Agent 接口）：
//! 1. `POST /api/agent/conversation/round` — 创建/校验对话轮次；
//! 2. `POST /api/agent/conversation/event` — 上报 `status: "running"` 会话运行态；
//! 3. `POST /api/agent/conversation/turn` (`Accept: text/event-stream`) — 接收流式 SSE，
//!    将上游累计快照（`text` / `reasoningContent`）差分为增量 `Delta`，并提取 `tool_use` 与 `usage`；
//! 4. `POST /api/agent/conversation/event` — 上报 `status: "completed"`（或出错时 `"failed"`）收尾。
//!
//! 凭证支持四种格式（存入 `KeyProvider` 的 `api_key`）：
//! - 本机 `~/.meituan-catpaw/auth.json` 完整 JSON（`{"auth":{"accessToken":"..."},"account":{"uid":...,"loginName":"..."}}`）
//! - 完整 Cookie 串（含 `X-Passport-Token=...` / `passport_token=...` 及其他会话 Cookie，可带 `uid`/`userId`）
//! - `token::uid` 拼接串（与 WorkBuddy 一致，避免与批量导入的 `账号名----凭证` 冲突）
//! - 裸 `X-Passport-Token`（自动按 SHA-256 派生确定性短 `uid`）

use crate::error::{is_context_overflow, UpstreamError, UpstreamKind};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Role, ToolCall,
    ToolChoice, Usage,
};
use crate::sse::SseDecoder;
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://ai.catpaw.meituan.com";
pub const GATEWAY_HOST: &str = "https://catx.nocode.cn";
pub const WEBSITE: &str = "https://catpaw.meituan.com";
pub const LOCAL_PROVIDER_NAME: &str = "美团 CatPaw";

pub const SEED_MODELS: &[&str] = &[
    "LongCat-2.0",
    "deepseek-v4-flash",
    "deepseek-v4-pro",
    "glm-5.3-flash",
    "glm-5.2",
    "MiniMax-M3",
    "kimi-k3",
];

const MODEL_CATALOG_TTL: Duration = Duration::from_secs(5 * 60);
const CONTROL_STEP_TIMEOUT: Duration = Duration::from_secs(20);
const FAILURE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const TURN_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const TURN_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 内置模型 ID 兜底映射（当动态拉取 `/api/agent/maas/model-types` 不可用或未命中时使用）。
const FALLBACK_MODEL_IDS: &[(&str, i64)] = &[
    ("LongCat-2.0", 77),
    ("deepseek-v4-flash", 63),
    ("deepseek-v4-pro", 64),
    ("glm-5.2", 75),
    ("MiniMax-M3", 70),
    ("kimi-k3", 83),
    ("glm-5.3-flash", 91),
];

/// 解析后的 CatPaw 会话凭据。`token` 不进 `Debug`。
#[derive(Clone, PartialEq, Eq)]
pub struct CatpawCredentials {
    pub token: String,
    pub uid: String,
    pub login_name: Option<String>,
    pub extra_cookies: Option<String>,
}

impl fmt::Debug for CatpawCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatpawCredentials")
            .field("token", &"[REDACTED]")
            .field("uid", &self.uid)
            .field("login_name", &self.login_name)
            .finish()
    }
}

impl CatpawCredentials {
    /// 支持四种输入：
    /// 1. `~/.meituan-catpaw/auth.json` JSON；
    /// 2. 完整 Cookie 串（含 `X-Passport-Token=` / `passport_token=`，完整保留其余 Cookie 与可选 `uid`/`userId`）；
    /// 3. `token::uid`（与 WorkBuddy 一致，不再将 `----` 误拆为 token+uid）；
    /// 4. 裸 `X-Passport-Token`（可带 `Bearer ` 前缀）。
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("CatPaw 凭证为空".into());
        }

        if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("CatPaw JSON 凭证解析失败：{e}"))?;
            let token = extract_json_str(
                &v,
                &[
                    "/auth/accessToken",
                    "/auth/access_token",
                    "/accessToken",
                    "/access_token",
                    "/passportToken",
                    "/passport_token",
                    "/token",
                ],
            )
            .map(|s| strip_token_prefix(&s))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "CatPaw JSON 凭证缺少 auth.accessToken".to_string())?;

            let login_name = extract_json_str(
                &v,
                &[
                    "/account/loginName",
                    "/account/login_name",
                    "/loginName",
                    "/login_name",
                    "/account/name",
                ],
            );

            let uid = extract_json_id(
                &v,
                &[
                    "/account/uid",
                    "/account/userId",
                    "/account/user_id",
                    "/account/misId",
                    "/uid",
                    "/userId",
                    "/user_id",
                    "/mis_id",
                ],
            )
            .or_else(|| login_name.clone())
            .unwrap_or_else(|| deterministic_uid(&token));

            let extra_cookies = extract_json_str(&v, &["/cookie", "/auth/cookie"]);

            return Ok(Self {
                token,
                uid,
                login_name,
                extra_cookies,
            });
        }

        if looks_like_cookie_header(trimmed) {
            let cookie_raw = strip_cookie_header_prefix(trimmed);
            let mut x_passport: Option<String> = None;
            let mut fallback_passport: Option<String> = None;
            let mut uid: Option<String> = None;
            for part in cookie_raw.split(';') {
                let Some((k, v)) = part.split_once('=') else {
                    continue;
                };
                let key = k.trim();
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                if key.eq_ignore_ascii_case("x-passport-token") {
                    x_passport = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("passport_token") {
                    fallback_passport = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("uid")
                    || key.eq_ignore_ascii_case("userId")
                    || key.eq_ignore_ascii_case("user_id")
                {
                    uid = Some(val.to_string());
                }
            }
            let token = x_passport
                .or(fallback_passport)
                .ok_or_else(|| "CatPaw Cookie 凭证缺少 X-Passport-Token".to_string())?;
            let uid = uid.unwrap_or_else(|| deterministic_uid(&token));
            return Ok(Self {
                token,
                uid,
                login_name: None,
                extra_cookies: Some(cookie_raw.to_string()),
            });
        }

        if let Some((left, right)) = trimmed.split_once("::") {
            let token = strip_token_prefix(left);
            if token.is_empty() {
                return Err("CatPaw 凭证 token 部分为空".into());
            }
            let uid_raw = right.trim();
            let uid = if uid_raw.is_empty() {
                deterministic_uid(&token)
            } else {
                uid_raw.to_string()
            };
            return Ok(Self {
                token,
                uid,
                login_name: None,
                extra_cookies: None,
            });
        }

        let token = strip_token_prefix(trimmed);
        if token.is_empty() {
            return Err("CatPaw 凭证缺少有效 token".into());
        }
        let uid = deterministic_uid(&token);
        Ok(Self {
            token,
            uid,
            login_name: None,
            extra_cookies: None,
        })
    }
}

fn looks_like_cookie_header(trimmed: &str) -> bool {
    if !trimmed.contains('=') {
        return false;
    }
    if trimmed.contains(';') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("x-passport-token=") || lower.contains("passport_token=")
}

fn strip_cookie_header_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("cookie:") {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

fn strip_token_prefix(raw: &str) -> String {
    let stripped = super::common::strip_bearer(raw);
    let s = stripped.as_str();
    if let Some(rest) = s
        .strip_prefix("X-Passport-Token=")
        .or_else(|| s.strip_prefix("x-passport-token="))
    {
        return rest.split(';').next().unwrap_or(rest).trim().to_string();
    }
    stripped
}

fn extract_json_str(v: &Value, pointers: &[&str]) -> Option<String> {
    for ptr in pointers {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn extract_json_id(v: &Value, pointers: &[&str]) -> Option<String> {
    for ptr in pointers {
        let Some(node) = v.pointer(ptr) else {
            continue;
        };
        if let Some(s) = node.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        } else if let Some(n) = node.as_i64() {
            return Some(n.to_string());
        } else if let Some(n) = node.as_u64() {
            return Some(n.to_string());
        }
    }
    None
}

fn deterministic_uid(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    format!("cp_{hex}")
}

/// 组装美团 CatPaw 已验证的完整原生请求头。
pub fn build_headers(creds: &CatpawCredentials, accept: &str) -> Vec<(String, String)> {
    let trace_id = Uuid::new_v4().simple().to_string();
    let cookie_val = match creds
        .extra_cookies
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(extra) => {
            super::merge_cookie_header(extra, &[format!("X-Passport-Token={}", creds.token)])
                .unwrap_or_else(|| extra.to_string())
        }
        None => format!("X-Passport-Token={}", creds.token),
    };
    vec![
        ("accept".into(), accept.to_string()),
        ("content-type".into(), "application/json".into()),
        ("m-traceid".into(), trace_id),
        (
            "m-appkey".into(),
            "fe_com.sankuai.catpaw.external.front".into(),
        ),
        ("gray-set".into(), "new-agent-sdk".into()),
        ("enableheartbeat".into(), "true".into()),
        ("x-agent-version".into(), "1.0.1".into()),
        ("cookie".into(), cookie_val),
        ("X-Passport-Token".into(), creds.token.clone()),
        ("user-uid".into(), creds.uid.clone()),
        ("user-mis-id".into(), creds.uid.clone()),
    ]
}

fn extract_passport_from_set_cookies(set_cookies: &[String]) -> Option<String> {
    let mut found: Option<String> = None;
    for sc in set_cookies {
        if super::common::is_cookie_deletion(sc) {
            continue;
        }
        let Some(first) = sc.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("x-passport-token") {
            let trimmed = v.trim();
            let unquoted =
                if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
                    &trimmed[1..trimmed.len() - 1]
                } else {
                    trimmed
                };
            let val = strip_token_prefix(unquoted);
            if !val.is_empty() && !val.contains('\r') && !val.contains('\n') {
                found = Some(val);
            }
        }
    }
    found
}

/// 从上游响应头提取轮换的 `X-Passport-Token` 与 `Set-Cookie`，立即同步到内存中的 `CatpawCredentials`，
/// 确保 Step 1（round）轮换的新令牌立即传递到 Steps 2–4。
fn update_creds_from_headers(creds: &mut CatpawCredentials, headers: &reqwest::header::HeaderMap) {
    let set_cookies: Vec<String> = headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|hv| hv.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let header_passport = headers
        .get("x-passport-token")
        .and_then(|hv| hv.to_str().ok())
        .map(strip_token_prefix)
        .filter(|s| !s.is_empty());
    let cookie_passport = extract_passport_from_set_cookies(&set_cookies);
    if let Some(new_tok) = header_passport.clone().or(cookie_passport) {
        if !new_tok.is_empty() && new_tok != creds.token {
            creds.token = new_tok;
        }
    }
    if !set_cookies.is_empty() || header_passport.is_some() {
        let mut updates = set_cookies;
        if let Some(ref hp) = header_passport {
            updates.push(format!("X-Passport-Token={hp}"));
        }
        let existing = creds.extra_cookies.as_deref().unwrap_or("");
        if let Some(merged) = super::merge_cookie_header(existing, &updates) {
            creds.extra_cookies = Some(merged);
        }
    }
}

/// 吸收美团 CatPaw 上游响应中的 `Set-Cookie` 与轮换的 `X-Passport-Token` 并原子写回 SQLite：
/// - JSON 凭证：同时将新 Cookie 合并进 `"cookie"` 字段、若 `X-Passport-Token` 变化则更新 `auth.accessToken`；
/// - 原始 Cookie 串：在持锁状态下合并 `Set-Cookie` 与轮换的 `X-Passport-Token`；
/// - `token::uid` 凭证：若 `X-Passport-Token` 变化则更新 token 部分。
pub fn absorb_response_headers(
    secrets: &dyn SecretStore,
    provider_id: &str,
    existing_secret: &str,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    let pid = provider_id.trim();
    if pid.is_empty() {
        return false;
    }
    let set_cookies: Vec<String> = headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|hv| hv.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let header_passport = headers
        .get("x-passport-token")
        .and_then(|hv| hv.to_str().ok())
        .map(strip_token_prefix)
        .filter(|s| !s.is_empty());

    if set_cookies.is_empty() && header_passport.is_none() {
        return false;
    }

    let cookie_passport = extract_passport_from_set_cookies(&set_cookies);
    let rotated_token = header_passport.clone().or(cookie_passport);

    let lock = super::secret_write_lock_for(pid);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let key_ref = aetherhub_store::keys::key_provider_secret(pid);
    let current = secrets
        .get(&key_ref)
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| existing_secret.to_string());
    let trimmed = current.trim();

    if trimmed.starts_with('{') {
        let Ok(mut v) = serde_json::from_str::<Value>(trimmed) else {
            return false;
        };
        let mut changed = false;
        if let Some(ref new_tok) = rotated_token {
            let old_tok = extract_json_str(
                &v,
                &[
                    "/auth/accessToken",
                    "/auth/access_token",
                    "/accessToken",
                    "/access_token",
                ],
            );
            if old_tok.as_deref() != Some(new_tok.as_str()) {
                if let Some(auth_obj) = v.get_mut("auth").and_then(Value::as_object_mut) {
                    auth_obj.insert("accessToken".into(), Value::String(new_tok.clone()));
                } else if let Some(root_obj) = v.as_object_mut() {
                    root_obj.insert("accessToken".into(), Value::String(new_tok.clone()));
                }
                changed = true;
            }
        }
        if !set_cookies.is_empty() {
            let cur_cookie = extract_json_str(&v, &["/cookie", "/auth/cookie"]).unwrap_or_default();
            if let Some(merged) = super::merge_cookie_header(&cur_cookie, &set_cookies) {
                if let Some(root_obj) = v.as_object_mut() {
                    root_obj.insert("cookie".into(), Value::String(merged));
                    changed = true;
                }
            }
        }
        if changed {
            return secrets
                .set(&key_ref, &aetherhub_core::Secret::new(v.to_string()))
                .is_ok();
        }
        return false;
    }

    // 原始 Cookie 串场景：在持锁状态下合并 Set-Cookie，并同步写入响应头轮换的 X-Passport-Token。
    if looks_like_cookie_header(trimmed) {
        let mut updates = set_cookies;
        if let Some(ref hp) = header_passport {
            updates.push(format!("X-Passport-Token={hp}"));
        }
        if let Some(merged) = super::merge_cookie_header(trimmed, &updates) {
            return secrets
                .set(&key_ref, &aetherhub_core::Secret::new(merged))
                .is_ok();
        }
        return false;
    }

    if let Some((left, right)) = trimmed.split_once("::") {
        if let Some(new_tok) = rotated_token {
            if strip_token_prefix(left) != new_tok {
                let updated = format!("{new_tok}::{}", right.trim());
                return secrets
                    .set(&key_ref, &aetherhub_core::Secret::new(updated))
                    .is_ok();
            }
        }
        return false;
    }

    if let Some(new_tok) = rotated_token {
        if strip_token_prefix(trimmed) != new_tok {
            return secrets
                .set(&key_ref, &aetherhub_core::Secret::new(new_tok))
                .is_ok();
        }
    }
    false
}

fn apply_headers(
    mut req: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        if !v.bytes().any(|b| b == b'\r' || b == b'\n') {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    req
}

struct CachedCatalog {
    fetched_at: Instant,
    models: Vec<(String, i64)>,
}

static MODEL_CATALOG_CACHE: OnceLock<Mutex<HashMap<(String, String), CachedCatalog>>> =
    OnceLock::new();

fn catalog_cache() -> &'static Mutex<HashMap<(String, String), CachedCatalog>> {
    MODEL_CATALOG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 解析 `/api/agent/maas/model-types` 响应 JSON 为 `(modelTypeName, modelTypeId)` 列表。
/// 自动跳过 `auto` 与 `modelTypeId <= 0`。
pub fn parse_model_catalog_value(v: &Value) -> std::result::Result<Vec<(String, i64)>, String> {
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("list").and_then(Value::as_array))
                .or_else(|| d.get("modelTypes").and_then(Value::as_array))
                .or_else(|| d.get("models").and_then(Value::as_array))
        })
        .or_else(|| v.as_array())
        .ok_or_else(|| "CatPaw 模型目录响应缺少 data 数组".to_string())?;

    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj
            .get("modelTypeId")
            .or_else(|| obj.get("model_type_id"))
            .or_else(|| obj.get("id"))
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .unwrap_or(0);
        if id <= 0 {
            continue;
        }
        let name = obj
            .get("modelTypeName")
            .or_else(|| obj.get("model_type_name"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() || name.eq_ignore_ascii_case("auto") {
            continue;
        }
        if !out
            .iter()
            .any(|(existing, _): &(String, i64)| existing.eq_ignore_ascii_case(name))
        {
            out.push((name.to_string(), id));
        }
    }
    Ok(out)
}

/// 动态拉取 CatPaw 模型目录（带 5 分钟按 `(base_url, uid)` 进程内缓存）。
pub async fn fetch_model_catalog(
    http: &reqwest::Client,
    base_url: &str,
    creds: &CatpawCredentials,
) -> std::result::Result<Vec<(String, i64)>, UpstreamError> {
    let mut local = creds.clone();
    fetch_model_catalog_inner(http, base_url, &mut local, None, None, None, false).await
}

/// 强制绕过 5 分钟进程内缓存、实时请求上游拉取 CatPaw 模型目录（供手动「同步模型」使用）。
pub async fn fetch_model_catalog_fresh(
    http: &reqwest::Client,
    base_url: &str,
    creds: &CatpawCredentials,
) -> std::result::Result<Vec<(String, i64)>, UpstreamError> {
    let mut local = creds.clone();
    fetch_model_catalog_inner(http, base_url, &mut local, None, None, None, true).await
}

#[allow(dead_code)]
pub(crate) async fn fetch_model_catalog_with_persist(
    http: &reqwest::Client,
    base_url: &str,
    creds: &CatpawCredentials,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    existing_secret: Option<&str>,
) -> std::result::Result<Vec<(String, i64)>, UpstreamError> {
    let mut local = creds.clone();
    fetch_model_catalog_inner(
        http,
        base_url,
        &mut local,
        provider_id,
        secrets,
        existing_secret,
        false,
    )
    .await
}

#[allow(dead_code)]
pub(crate) async fn fetch_model_catalog_fresh_with_persist(
    http: &reqwest::Client,
    base_url: &str,
    creds: &CatpawCredentials,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    existing_secret: Option<&str>,
) -> std::result::Result<Vec<(String, i64)>, UpstreamError> {
    let mut local = creds.clone();
    fetch_model_catalog_inner(
        http,
        base_url,
        &mut local,
        provider_id,
        secrets,
        existing_secret,
        true,
    )
    .await
}

async fn fetch_model_catalog_inner(
    http: &reqwest::Client,
    base_url: &str,
    creds: &mut CatpawCredentials,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    existing_secret: Option<&str>,
    force_refresh: bool,
) -> std::result::Result<Vec<(String, i64)>, UpstreamError> {
    let root = normalize_base(base_url);
    let cache_key = (root.clone(), creds.uid.clone());

    if !force_refresh {
        let guard = catalog_cache().lock().expect("catpaw model catalog cache");
        if let Some(entry) = guard.get(&cache_key) {
            if entry.fetched_at.elapsed() < MODEL_CATALOG_TTL && !entry.models.is_empty() {
                return Ok(entry.models.clone());
            }
        }
    }

    let url = format!("{root}/api/agent/maas/model-types");
    let orig_token = creds.token.clone();
    let headers = build_headers(creds, "application/json");
    let body = json!({
        "tenant": "CatDesk",
        "scene": "CATX_APP",
        "env": "EXTERNAL",
    });

    let resp = apply_headers(http.post(&url), &headers)
        .timeout(CONTROL_STEP_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("拉取 CatPaw 模型目录失败：{e}"),
            )
        })?;

    let status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let text = resp.text().await.unwrap_or_default();
    if let Some(err) = classify_catpaw_error(LOCAL_PROVIDER_NAME, status, &text) {
        return Err(err);
    }
    if !(200..300).contains(&status) {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            status,
            format!(
                "拉取 CatPaw 模型目录失败（HTTP {status}）：{}",
                snippet(&text)
            ),
        ));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("解析 CatPaw 模型目录 JSON 失败：{e}"),
        )
    })?;
    // 确认响应为合法 JSON 且无业务错误后，才将响应头中轮换的新令牌与 Cookie 同步到内存与密文库，防止 HTML 登录页污染凭证！
    update_creds_from_headers(creds, &resp_headers);
    if let (Some(pid), Some(sec)) = (provider_id, secrets) {
        absorb_response_headers(
            sec,
            pid,
            existing_secret.unwrap_or(&orig_token),
            &resp_headers,
        );
    }
    let models = parse_model_catalog_value(&v)
        .map_err(|msg| UpstreamError::new(UpstreamKind::Upstream, 502, msg))?;

    if !models.is_empty() {
        let mut guard = catalog_cache().lock().expect("catpaw model catalog cache");
        if guard.len() >= 64 && !guard.contains_key(&cache_key) {
            guard.clear();
        }
        guard.insert(
            cache_key,
            CachedCatalog {
                fetched_at: Instant::now(),
                models: models.clone(),
            },
        );
    }

    Ok(models)
}

fn lookup_fallback_model_id(model: &str) -> Option<i64> {
    let want = model.trim();
    FALLBACK_MODEL_IDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(want))
        .map(|(_, id)| *id)
}

fn lookup_catalog_model_id(catalog: &[(String, i64)], model: &str) -> Option<i64> {
    let want = model.trim();
    if want.is_empty() {
        return None;
    }
    // 1. 精确大小写匹配
    if let Some((_, id)) = catalog.iter().find(|(name, _)| name == want) {
        return Some(*id);
    }
    // 2. 大小写不敏感匹配
    if let Some((_, id)) = catalog
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(want))
    {
        return Some(*id);
    }
    // 3. 去除连字符/下划线/点号差异后匹配
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let want_norm = norm(want);
    catalog
        .iter()
        .find(|(name, _)| norm(name) == want_norm)
        .map(|(_, id)| *id)
}

fn strip_catpaw_model_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["catpaw/", "catdesk/", "maozhua/", "provider/"] {
        if lower.starts_with(prefix) {
            return &trimmed[prefix.len()..];
        }
    }
    trimmed
}

#[allow(clippy::too_many_arguments)]
async fn resolve_model_type_id(
    http: &reqwest::Client,
    base_url: &str,
    creds: &mut CatpawCredentials,
    requested_model: &str,
    provider_name: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    existing_secret: Option<&str>,
) -> std::result::Result<i64, UpstreamError> {
    let clean = strip_catpaw_model_prefix(requested_model);
    if let Ok(direct_id) = clean.parse::<i64>() {
        if direct_id > 0 {
            return Ok(direct_id);
        }
    }

    // 先查缓存（不阻塞）；未命中再实时拉目录；目录接口失败时用内置兜底表。
    let root = normalize_base(base_url);
    let cache_key = (root.clone(), creds.uid.clone());
    let cached = {
        let guard = catalog_cache().lock().expect("catpaw model catalog cache");
        guard
            .get(&cache_key)
            .filter(|e| e.fetched_at.elapsed() < MODEL_CATALOG_TTL)
            .map(|e| e.models.clone())
    };
    if let Some(ref models) = cached {
        if let Some(id) = lookup_catalog_model_id(models, clean) {
            return Ok(id);
        }
    }

    match fetch_model_catalog_inner(
        http,
        &root,
        creds,
        provider_id,
        secrets,
        existing_secret,
        cached.is_some(),
    )
    .await
    {
        Ok(models) => {
            if let Some(id) = lookup_catalog_model_id(&models, clean) {
                return Ok(id);
            }
            if let Some(id) = lookup_fallback_model_id(clean) {
                return Ok(id);
            }
            Err(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                404,
                format!("CatPaw「{provider_name}」未找到模型「{clean}」对应的 modelTypeId"),
            ))
        }
        Err(err) => {
            // 鉴权失败直接暴露，避免拿兜底映射去撞下一步再报同一个 401
            if matches!(err.kind, UpstreamKind::Auth | UpstreamKind::Forbidden) {
                return Err(err);
            }
            if let Some(id) = lookup_fallback_model_id(clean) {
                tracing::warn!(
                    provider = provider_name,
                    model = clean,
                    fallback_id = id,
                    %err,
                    "CatPaw 模型目录实时拉取失败，已回退内置 modelTypeId 映射"
                );
                return Ok(id);
            }
            Err(err)
        }
    }
}

/// 将 CatPaw 累计快照文本与已输出前缀做增量差分。
///
/// - `incoming` 以 `accumulated` 开头时，只吐出新增后缀并推进 `accumulated`；
/// - `incoming` 与 `accumulated` 相等或为其前缀（重复/乱序旧快照）时忽略；
/// - `incoming` 不以 `accumulated` 开头时（兼容流式纯增量事件或新分段），直接追加并吐出。
pub fn diff_cumulative_snapshot(accumulated: &mut String, incoming: &str) -> Option<String> {
    if incoming.is_empty() || incoming == accumulated.as_str() {
        return None;
    }
    if incoming.starts_with(accumulated.as_str()) {
        let delta = &incoming[accumulated.len()..];
        if delta.is_empty() {
            return None;
        }
        let out = delta.to_string();
        accumulated.push_str(&out);
        return Some(out);
    }
    if accumulated.starts_with(incoming) {
        return None;
    }
    accumulated.push_str(incoming);
    Some(incoming.to_string())
}

/// 分类 CatPaw HTTP 与业务 JSON 错误体。
pub fn classify_catpaw_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let trimmed = body.trim();
    if status == 401 {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "CatPaw「{name}」登录态已过期或无效（HTTP 401）— 请重新登录本机 CatPaw 客户端并一键同步"
            ),
        ));
    }
    if status == 402 {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("CatPaw「{name}」额度不足（HTTP 402）：{}", snippet(trimmed)),
        ));
    }
    if status == 429 {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!(
                "CatPaw「{name}」触发频率限制（HTTP 429）：{}",
                snippet(trimmed)
            ),
        ));
    }

    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let code = extract_error_code(&v);
            let success = v.get("success").and_then(Value::as_bool);
            let is_error_event = v
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("error"))
                || v.get("error").is_some_and(|e| match e {
                    Value::Null | Value::Bool(false) => false,
                    Value::String(s) => !s.trim().is_empty(),
                    Value::Object(map) => !map.is_empty(),
                    Value::Array(arr) => !arr.is_empty(),
                    _ => true,
                });

            let has_business_err = is_error_event
                || success == Some(false)
                || code.is_some_and(|c| c != 0 && c != 200);

            if has_business_err {
                let msg = extract_error_message(&v);
                return Some(classify_message(name, status, code, &msg));
            }
            if (200..300).contains(&status) {
                return None;
            }
        }
    }

    if (200..300).contains(&status) {
        return None;
    }

    Some(classify_message(name, status, None, &snippet(trimmed)))
}

fn extract_error_code(v: &Value) -> Option<i64> {
    let parse_code = |node: &Value| -> Option<i64> {
        node.as_i64()
            .or_else(|| node.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    };
    let mut first_zero_or_ok: Option<i64> = None;
    for ptr in ["/errorCode", "/error/code", "/error/errorCode"] {
        if let Some(n) = v.pointer(ptr).and_then(parse_code) {
            if n != 0 && n != 200 {
                return Some(n);
            }
            if first_zero_or_ok.is_none() {
                first_zero_or_ok = Some(n);
            }
        }
    }
    if let Some(n) = v.pointer("/code").and_then(parse_code) {
        return Some(n);
    }
    if let Some(n) = v.pointer("/data/code").and_then(parse_code) {
        return Some(n);
    }
    first_zero_or_ok
}

fn extract_error_message(v: &Value) -> String {
    for ptr in [
        "/message",
        "/msg",
        "/errorMsg",
        "/errorMessage",
        "/error/message",
        "/error/msg",
        "/data/message",
        "/data/msg",
    ] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    if let Some(s) = v.get("error").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    snippet(&v.to_string())
}

fn classify_message(name: &str, status: u16, code: Option<i64>, msg: &str) -> UpstreamError {
    let lower = msg.to_ascii_lowercase();
    let code_tag = code.map(|c| format!("code={c}：")).unwrap_or_default();

    let is_auth = status == 401
        || matches!(code, Some(401 | 40100 | 40101 | 10001 | 10002 | 40301))
        || lower.contains("passport")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("token expired")
        || lower.contains("invalid token")
        || lower.contains("not login")
        || msg.contains("未登录")
        || msg.contains("登录过期")
        || msg.contains("登录失效")
        || msg.contains("重新登录")
        || msg.contains("鉴权失败");
    if is_auth {
        return UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "CatPaw「{name}」鉴权失效（{code_tag}{msg}）— 请重新登录本机 CatPaw 客户端并同步"
            ),
        );
    }

    if is_context_overflow(msg) {
        return UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("CatPaw「{name}」上下文超长（{code_tag}{msg}）"),
        );
    }

    let is_quota = status == 402
        || lower.contains("quota")
        || lower.contains("insufficient")
        || lower.contains("balance")
        || msg.contains("额度")
        || msg.contains("余额")
        || msg.contains("次数已用完")
        || msg.contains("用尽");
    if is_quota {
        return UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("CatPaw「{name}」配额不足（{code_tag}{msg}）"),
        );
    }

    let is_rl = status == 429
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("qps")
        || msg.contains("频繁")
        || msg.contains("限流");
    if is_rl {
        return UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("CatPaw「{name}」触发频率限制（{code_tag}{msg}）"),
        );
    }

    let is_model = status == 404
        || ((lower.contains("model") || msg.contains("模型"))
            && (lower.contains("not found")
                || lower.contains("unsupported")
                || lower.contains("invalid")
                || msg.contains("不存在")
                || msg.contains("不支持")
                || msg.contains("下架")
                || msg.contains("不可用")));
    if is_model {
        return UpstreamError::new(
            UpstreamKind::ModelUnsupported,
            404,
            format!("CatPaw「{name}」不支持当前模型（{code_tag}{msg}）"),
        );
    }

    if status == 403 {
        return UpstreamError::new(
            UpstreamKind::Forbidden,
            403,
            format!("CatPaw「{name}」无权访问（{code_tag}{msg}）"),
        );
    }

    if status == 400 {
        return UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("CatPaw「{name}」拒绝请求（{code_tag}{msg}）"),
        );
    }

    UpstreamError::new(
        UpstreamKind::Upstream,
        if status >= 400 { status } else { 502 },
        format!("CatPaw「{name}」上游返回错误（{code_tag}{msg}）"),
    )
}

fn image_to_catpaw_block(img: &crate::normalized::ImageInput) -> Option<Value> {
    if img.is_pdf() {
        return None;
    }
    if let Some(url) = img.as_remote_url() {
        Some(json!({
            "type": "image",
            "source": {
                "type": "url",
                "url": url,
            }
        }))
    } else if !img.data.trim().is_empty() {
        Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.effective_image_mime(),
                "data": img.data,
            }
        }))
    } else {
        None
    }
}

fn build_catpaw_messages_and_system(request: &ChatRequest) -> (Vec<Value>, Option<String>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();

    for msg in &request.messages {
        match msg.role {
            Role::System => {
                let t = msg.text.trim();
                if !t.is_empty() {
                    system_parts.push(t.to_string());
                }
            }
            Role::User => {
                let mut content: Vec<Value> = Vec::new();
                if !msg.text.is_empty() {
                    content.push(json!({
                        "type": "text",
                        "text": msg.text,
                    }));
                }
                for img in &msg.images {
                    if let Some(blk) = image_to_catpaw_block(img) {
                        content.push(blk);
                    }
                }
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": " " }));
                }
                messages.push(json!({
                    "type": "user",
                    "content": content,
                }));
            }
            Role::Assistant => {
                let mut content: Vec<Value> = Vec::new();
                if !msg.text.is_empty() {
                    content.push(json!({
                        "type": "text",
                        "text": msg.text,
                    }));
                }
                for tc in &msg.tool_calls {
                    let input_val: Value = serde_json::from_str(&tc.arguments)
                        .unwrap_or_else(|_| json!({ "raw": tc.arguments }));
                    content.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input_val,
                    }));
                }
                if !content.is_empty() {
                    messages.push(json!({
                        "type": "assistant",
                        "content": content,
                    }));
                }
            }
            Role::Tool => {
                let mut content: Vec<Value> = Vec::new();
                for tr in &msg.tool_results {
                    let img_blocks: Vec<Value> =
                        tr.images.iter().filter_map(image_to_catpaw_block).collect();
                    let tr_content = if img_blocks.is_empty() {
                        Value::String(tr.text.clone())
                    } else {
                        let mut blocks = Vec::with_capacity(img_blocks.len() + 1);
                        if !tr.text.is_empty() {
                            blocks.push(json!({
                                "type": "text",
                                "text": tr.text,
                            }));
                        }
                        blocks.extend(img_blocks);
                        Value::Array(blocks)
                    };
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tr.tool_call_id,
                        "name": tr.tool_name,
                        "content": tr_content,
                        "is_error": tr.is_error,
                    }));
                }
                if content.is_empty() {
                    let img_blocks: Vec<Value> = msg
                        .images
                        .iter()
                        .filter_map(image_to_catpaw_block)
                        .collect();
                    if !msg.text.is_empty() || !img_blocks.is_empty() {
                        let tr_content = if img_blocks.is_empty() {
                            Value::String(msg.text.clone())
                        } else {
                            let mut blocks = Vec::with_capacity(img_blocks.len() + 1);
                            if !msg.text.is_empty() {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": msg.text,
                                }));
                            }
                            blocks.extend(img_blocks);
                            Value::Array(blocks)
                        };
                        content.push(json!({
                            "type": "tool_result",
                            "content": tr_content,
                        }));
                    }
                }
                if !content.is_empty() {
                    messages.push(json!({
                        "type": "tool",
                        "content": content,
                    }));
                }
            }
        }
    }

    if messages.is_empty() {
        messages.push(json!({
            "type": "user",
            "content": [{ "type": "text", "text": " " }],
        }));
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    (messages, system)
}

#[allow(clippy::too_many_arguments)]
async fn post_conversation_event(
    http: &reqwest::Client,
    base_url: &str,
    creds: &mut CatpawCredentials,
    conversation_id: &str,
    status: &str,
    provider_name: &str,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    existing_secret: &str,
    timeout: Duration,
) -> std::result::Result<(), UpstreamError> {
    let url = format!("{base_url}/api/agent/conversation/event");
    let headers = build_headers(creds, "application/json");
    let body = json!({
        "conversationId": conversation_id,
        "eventType": "conversation",
        "data": {
            "status": status,
        }
    });
    let resp = apply_headers(http.post(&url), &headers)
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("CatPaw「{provider_name}」上报 conversation/event({status}) 失败：{e}"),
            )
        })?;
    let http_status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let text = resp.text().await.unwrap_or_default();
    if let Some(err) = classify_catpaw_error(provider_name, http_status, &text) {
        return Err(err);
    }
    if !(200..300).contains(&http_status) {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            http_status,
            format!(
                "CatPaw「{provider_name}」conversation/event({status}) 返回 HTTP {http_status}：{}",
                snippet(&text)
            ),
        ));
    }
    let ct_is_html = resp_headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    let body_trimmed = text.trim();
    if ct_is_html
        || (!body_trimmed.is_empty() && serde_json::from_str::<Value>(body_trimmed).is_err())
    {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "CatPaw「{provider_name}」conversation/event({status}) 返回非 JSON 响应：{}",
                snippet(&text)
            ),
        ));
    }
    update_creds_from_headers(creds, &resp_headers);
    if let (Some(pid), Some(sec)) = (provider_id, secrets) {
        absorb_response_headers(sec, pid, existing_secret, &resp_headers);
    }
    Ok(())
}

/// 原生 4 步 Direct SSE 执行入口。
pub async fn execute(
    target: &super::wire::Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> std::result::Result<Completion, UpstreamError> {
    let started = Instant::now();
    let mut creds = CatpawCredentials::parse(&target.api_key).map_err(|msg| {
        UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("CatPaw「{}」凭证无效：{msg}", target.name),
        )
    })?;

    let scope = target
        .scope_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("catpaw:{}", target.name));
    let http = crate::outbound::http_client_for_account(&scope);
    let base_url = normalize_base(&target.base_url);

    let model_type_id = resolve_model_type_id(
        &http,
        &base_url,
        &mut creds,
        &target.upstream_model,
        &target.name,
        target.provider_id.as_deref(),
        target.secrets.as_deref(),
        Some(&target.api_key),
    )
    .await?;

    let conversation_id = request
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let turn_request_id = Uuid::new_v4().to_string();

    // Step 1: POST /api/agent/conversation/round
    let round_url = format!("{base_url}/api/agent/conversation/round");
    let round_headers = build_headers(&creds, "application/json");
    let round_body = json!({
        "conversationId": conversation_id,
        "turnRequestId": turn_request_id,
        "modelTypeId": model_type_id,
        "tenant": "CatDesk",
        "scene": "CATX_APP",
        "env": "EXTERNAL",
    });
    let round_resp = apply_headers(http.post(&round_url), &round_headers)
        .timeout(CONTROL_STEP_TIMEOUT)
        .json(&round_body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("CatPaw「{}」Step 1 (round) 请求失败：{e}", target.name),
            )
        })?;
    let round_status = round_resp.status().as_u16();
    let round_resp_headers = round_resp.headers().clone();
    let round_text = round_resp.text().await.unwrap_or_default();
    if let Some(err) = classify_catpaw_error(&target.name, round_status, &round_text) {
        return Err(err);
    }
    if !(200..300).contains(&round_status) {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            round_status,
            format!(
                "CatPaw「{}」Step 1 (round) 返回 HTTP {round_status}：{}",
                target.name,
                snippet(&round_text)
            ),
        ));
    }
    let round_ct_is_html = round_resp_headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    let round_trimmed = round_text.trim();
    let round_json: Value = if round_ct_is_html {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "CatPaw「{}」Step 1 (round) 返回 HTML 页面：{}",
                target.name,
                snippet(&round_text)
            ),
        ));
    } else if round_trimmed.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(round_trimmed).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!(
                    "CatPaw「{}」Step 1 (round) 返回非 JSON 响应：{e}",
                    target.name
                ),
            )
        })?
    };
    update_creds_from_headers(&mut creds, &round_resp_headers);
    if let (Some(pid), Some(sec)) = (target.provider_id.as_deref(), target.secrets.as_deref()) {
        absorb_response_headers(sec, pid, &target.api_key, &round_resp_headers);
    }
    let round_id = extract_json_id(
        &round_json,
        &["/data/roundId", "/data/id", "/roundId", "/id"],
    );

    // Step 2: POST /api/agent/conversation/event (status: "running")
    post_conversation_event(
        &http,
        &base_url,
        &mut creds,
        &conversation_id,
        "running",
        &target.name,
        target.provider_id.as_deref(),
        target.secrets.as_deref(),
        &target.api_key,
        CONTROL_STEP_TIMEOUT,
    )
    .await?;

    // Step 3: POST /api/agent/conversation/turn (Accept: text/event-stream)
    let turn_res = run_turn_sse(
        &http,
        &base_url,
        &mut creds,
        target,
        request,
        &conversation_id,
        &turn_request_id,
        round_id.as_deref(),
        model_type_id,
        started,
        on_delta,
    )
    .await;

    // Step 4: POST /api/agent/conversation/event (status: "completed" | "failed")
    // - 成功路径（completed）在后台异步上报，SSE EOF 立即返回，不再阻塞最长 20s；
    // - Step 3 鉴权失效（Auth）直接跳过注定 401 的 failed 上报，立即让外层故障转移；
    // - 其余失败路径严格限死 3 秒上限。
    match &turn_res {
        Ok(_) => {
            let bg_http = http.clone();
            let bg_base_url = base_url;
            let mut bg_creds = creds;
            let bg_conv_id = conversation_id;
            let bg_provider_name = target.name.clone();
            let bg_provider_id = target.provider_id.clone();
            let bg_secrets = target.secrets.clone();
            let bg_api_key = target.api_key.clone();
            tokio::spawn(async move {
                let cleanup_fut = post_conversation_event(
                    &bg_http,
                    &bg_base_url,
                    &mut bg_creds,
                    &bg_conv_id,
                    "completed",
                    &bg_provider_name,
                    bg_provider_id.as_deref(),
                    bg_secrets.as_deref(),
                    &bg_api_key,
                    CONTROL_STEP_TIMEOUT,
                );
                let cleanup_res =
                    match tokio::time::timeout(CONTROL_STEP_TIMEOUT, cleanup_fut).await {
                        Ok(res) => res,
                        Err(_) => Err(UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            format!(
                                "CatPaw Step 4 (completed) 上报超时（>{}s）",
                                CONTROL_STEP_TIMEOUT.as_secs()
                            ),
                        )),
                    };
                if let Err(err) = cleanup_res {
                    tracing::debug!(
                        provider = %bg_provider_name,
                        conversation_id = %bg_conv_id,
                        status = "completed",
                        %err,
                        "CatPaw Step 4 会话结束事件上报失败（已忽略，不影响本轮响应）"
                    );
                }
            });
        }
        Err(err) if err.kind == UpstreamKind::Auth => {
            tracing::debug!(
                provider = %target.name,
                conversation_id = %conversation_id,
                "CatPaw Step 3 鉴权失效，跳过 Step 4 failed 上报以加速故障转移"
            );
        }
        Err(_) => {
            let cleanup_fut = post_conversation_event(
                &http,
                &base_url,
                &mut creds,
                &conversation_id,
                "failed",
                &target.name,
                target.provider_id.as_deref(),
                target.secrets.as_deref(),
                &target.api_key,
                FAILURE_CLEANUP_TIMEOUT,
            );
            let cleanup_res = match tokio::time::timeout(FAILURE_CLEANUP_TIMEOUT, cleanup_fut).await
            {
                Ok(res) => res,
                Err(_) => Err(UpstreamError::new(
                    UpstreamKind::Timeout,
                    504,
                    format!(
                        "CatPaw Step 4 (failed) 上报超时（>{}s）",
                        FAILURE_CLEANUP_TIMEOUT.as_secs()
                    ),
                )),
            };
            if let Err(err) = cleanup_res {
                tracing::debug!(
                    provider = %target.name,
                    conversation_id = %conversation_id,
                    status = "failed",
                    %err,
                    "CatPaw Step 4 会话结束事件上报失败（已忽略，不影响本轮响应）"
                );
            }
        }
    }

    turn_res
}

fn build_turn_payload(
    request: &ChatRequest,
    conversation_id: &str,
    turn_request_id: &str,
    round_id: Option<&str>,
    model_type_id: i64,
) -> Map<String, Value> {
    let (messages, mut system_prompt) = build_catpaw_messages_and_system(request);

    let mut payload = Map::new();
    payload.insert("conversationId".into(), json!(conversation_id));
    payload.insert("turnRequestId".into(), json!(turn_request_id));
    payload.insert("requestId".into(), json!(turn_request_id));
    payload.insert("modelTypeId".into(), json!(model_type_id));
    payload.insert("messages".into(), Value::Array(messages));
    payload.insert("tenant".into(), json!("CatDesk"));
    payload.insert("scene".into(), json!("CATX_APP"));
    payload.insert("env".into(), json!("EXTERNAL"));
    payload.insert("stream".into(), json!(true));
    if let Some(rid) = round_id {
        payload.insert("roundId".into(), json!(rid));
    }

    if !request.tools.is_empty() && request.tool_choice != ToolChoice::None {
        let selected_tools: Vec<&crate::normalized::ToolDef> = match &request.tool_choice {
            ToolChoice::Tool(wanted) => {
                let exact: Vec<_> = request.tools.iter().filter(|t| t.name == *wanted).collect();
                if exact.is_empty() {
                    request
                        .tools
                        .iter()
                        .filter(|t| t.name.eq_ignore_ascii_case(wanted))
                        .collect()
                } else {
                    exact
                }
            }
            _ => request.tools.iter().collect(),
        };

        if !selected_tools.is_empty() {
            let mut tool_configs = Vec::with_capacity(selected_tools.len());
            let mut available_tools = Vec::with_capacity(selected_tools.len());
            for t in &selected_tools {
                let input_schema =
                    if t.grammar || t.parameters.is_null() || !t.parameters.is_object() {
                        json!({
                            "type": "object",
                            "properties": {},
                        })
                    } else {
                        t.parameters.clone()
                    };
                tool_configs.push(json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": input_schema,
                    "fromClient": true,
                }));
                available_tools.push(Value::String(t.name.clone()));
            }
            payload.insert("toolConfigs".into(), Value::Array(tool_configs));
            payload.insert("availableTools".into(), Value::Array(available_tools));

            let tool_instruction = match &request.tool_choice {
                ToolChoice::Tool(wanted) => {
                    Some(format!("You MUST call the tool `{wanted}` in this turn."))
                }
                ToolChoice::Required => {
                    Some("You MUST call at least one available tool in this turn.".to_string())
                }
                _ => None,
            };
            if let Some(instr) = tool_instruction {
                system_prompt = Some(match system_prompt {
                    Some(existing) if !existing.trim().is_empty() => {
                        format!("{existing}\n\n{instr}")
                    }
                    _ => instr,
                });
            }
        }
    }

    if let Some(sys) = system_prompt {
        payload.insert(
            "systemPromptContext".into(),
            json!({
                "systemPromptOverride": sys,
            }),
        );
    }
    if let Some(max_tokens) = request.sampling.max_output_tokens {
        payload.insert("maxTokens".into(), json!(max_tokens));
    }
    if let Some(temp) = request.sampling.temperature {
        payload.insert("temperature".into(), json!(temp));
    }
    if let Some(top_p) = request.sampling.top_p {
        payload.insert("topP".into(), json!(top_p));
    }
    payload
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_sse(
    http: &reqwest::Client,
    base_url: &str,
    creds: &mut CatpawCredentials,
    target: &super::wire::Target,
    request: &ChatRequest,
    conversation_id: &str,
    turn_request_id: &str,
    round_id: Option<&str>,
    model_type_id: i64,
    started: Instant,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> std::result::Result<Completion, UpstreamError> {
    let payload = build_turn_payload(
        request,
        conversation_id,
        turn_request_id,
        round_id,
        model_type_id,
    );

    let turn_url = format!("{base_url}/api/agent/conversation/turn");
    let headers = build_headers(creds, "text/event-stream");
    // 不对整个流式响应施加固定总时长超时，改用「建连/响应头超时 + 逐块空闲超时」，避免长代码/推理流在 300s 被强杀。
    let mut resp = tokio::time::timeout(
        TURN_CONNECT_TIMEOUT,
        apply_headers(http.post(&turn_url), &headers)
            .json(&Value::Object(payload))
            .send(),
    )
    .await
    .map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Timeout,
            504,
            format!(
                "CatPaw「{}」Step 3 (turn) 建连/等待响应头超时（>{}s）",
                target.name,
                TURN_CONNECT_TIMEOUT.as_secs()
            ),
        )
    })?
    .map_err(|e| {
        let kind = if e.is_timeout() {
            UpstreamKind::Timeout
        } else {
            UpstreamKind::Upstream
        };
        let status = if e.is_timeout() { 504 } else { 502 };
        UpstreamError::new(
            kind,
            status,
            format!("CatPaw「{}」Step 3 (turn) 请求失败：{e}", target.name),
        )
    })?;

    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        if let Some(err) = classify_catpaw_error(&target.name, status, &body) {
            return Err(err);
        }
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            status,
            format!(
                "CatPaw「{}」Step 3 (turn) 返回 HTTP {status}：{}",
                target.name,
                snippet(&body)
            ),
        ));
    }
    let turn_resp_headers = resp.headers().clone();
    if turn_resp_headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"))
    {
        let body = resp.text().await.unwrap_or_default();
        if let Some(err) = classify_catpaw_error(&target.name, status, &body) {
            return Err(err);
        }
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "CatPaw「{}」Step 3 (turn) 返回 HTML 页面而非 SSE 流：{}",
                target.name,
                snippet(&body)
            ),
        ));
    }
    let mut absorbed_turn_headers = false;

    let mut decoder = SseDecoder::default();
    let mut state = TurnAcc::new(started);
    let mut head_bytes = Vec::new();
    let mut saw_any_event = false;

    'stream: loop {
        let chunk = tokio::time::timeout(TURN_CHUNK_IDLE_TIMEOUT, resp.chunk())
            .await
            .map_err(|_| {
                UpstreamError::new(
                    UpstreamKind::Timeout,
                    504,
                    format!(
                        "CatPaw「{}」SSE 流空闲超时（>{}s 无新数据块）",
                        target.name,
                        TURN_CHUNK_IDLE_TIMEOUT.as_secs()
                    ),
                )
            })?
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                };
                let code = if e.is_timeout() { 504 } else { 502 };
                UpstreamError::new(
                    kind,
                    code,
                    format!("CatPaw「{}」SSE 流读取中断：{e}", target.name),
                )
            })?;

        if let Some(ref bytes) = chunk {
            if head_bytes.len() < 1024 {
                let take = bytes.len().min(1024 - head_bytes.len());
                head_bytes.extend_from_slice(&bytes[..take]);
            }
        }

        let events = match &chunk {
            Some(bytes) => decoder.push(bytes),
            None => decoder.finish(),
        };

        for ev in events {
            let raw_data = ev.data.trim();
            if raw_data.is_empty() || raw_data == "[DONE]" {
                continue;
            }
            saw_any_event = true;

            if !state.emitted_any {
                if let Some(err) = classify_catpaw_error(&target.name, 200, raw_data) {
                    return Err(err);
                }
            }

            let Ok(v) = serde_json::from_str::<Value>(raw_data) else {
                continue;
            };
            if let Err(err) = apply_turn_event(&target.name, &ev.event, &v, &mut state, on_delta) {
                if !state.emitted_any {
                    return Err(err);
                }
                state.finish_reason = Some(FinishReason::Error);
                break 'stream;
            }
            if !absorbed_turn_headers && state.emitted_any {
                absorbed_turn_headers = true;
                update_creds_from_headers(creds, &turn_resp_headers);
                if let (Some(pid), Some(sec)) =
                    (target.provider_id.as_deref(), target.secrets.as_deref())
                {
                    absorb_response_headers(sec, pid, &target.api_key, &turn_resp_headers);
                }
            }
        }

        if chunk.is_none() {
            break 'stream;
        }
    }

    // 处理 200 返回纯 JSON 错误页（没有 SSE 帧）的情况
    if !saw_any_event && !head_bytes.is_empty() {
        let head_str = String::from_utf8_lossy(&head_bytes);
        if let Some(err) = classify_catpaw_error(&target.name, 200, &head_str) {
            return Err(err);
        }
    }

    // 200 SSE 流未产出任何文本、思考或工具调用时按 502 返回以触发故障转移
    if !state.emitted_any
        || (state.text.is_empty() && state.thinking.is_empty() && state.tool_calls.is_empty())
    {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "CatPaw「{}」返回 HTTP 200 但未输出任何文本、思考或工具调用",
                target.name
            ),
        ));
    }

    for tc in &mut state.tool_calls {
        if tc.arguments.trim().is_empty() {
            tc.arguments = "{}".into();
        }
    }

    let mut usage = state.usage;
    let usage_measured = state.usage_measured;
    if !usage_measured {
        let input_chars: u32 = request
            .messages
            .iter()
            .map(|m| estimate_tokens(&m.text))
            .sum();
        usage.input_tokens = input_chars.max(1);
        usage.output_tokens =
            estimate_tokens(&state.text).saturating_add(estimate_tokens(&state.thinking));
    }

    let finish_reason = state
        .finish_reason
        .unwrap_or(if !state.tool_calls.is_empty() {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        });

    Ok(Completion {
        text: state.text,
        thinking: state.thinking,
        tool_calls: state.tool_calls,
        finish_reason,
        usage,
        usage_measured,
        routed_model: Some(target.upstream_model.clone()),
        ttft_ms: state.ttft_ms,
        turn_ms: started.elapsed().as_millis() as u64,
        raw_response: None,
        thinking_signature: None,
        redacted_thinking: None,
    })
}

struct TurnAcc {
    started: Instant,
    ttft_ms: Option<u64>,
    text: String,
    thinking: String,
    tool_calls: Vec<ToolCall>,
    tool_index_map: HashMap<usize, usize>,
    active_tool_pos: Option<usize>,
    usage: Usage,
    usage_measured: bool,
    finish_reason: Option<FinishReason>,
    emitted_any: bool,
}

impl TurnAcc {
    fn new(started: Instant) -> Self {
        Self {
            started,
            ttft_ms: None,
            text: String::new(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            tool_index_map: HashMap::new(),
            active_tool_pos: None,
            usage: Usage::default(),
            usage_measured: false,
            finish_reason: None,
            emitted_any: false,
        }
    }

    fn emit_text_delta(&mut self, chunk: &str, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if chunk.is_empty() {
            return;
        }
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
        self.emitted_any = true;
        self.text.push_str(chunk);
        on_delta(Delta::Text(chunk.to_string()));
    }

    fn emit_thinking_delta(&mut self, chunk: &str, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if chunk.is_empty() {
            return;
        }
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
        self.emitted_any = true;
        self.thinking.push_str(chunk);
        on_delta(Delta::Thinking(chunk.to_string()));
    }

    fn emit_text_snapshot(&mut self, incoming: &str, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if let Some(delta) = diff_cumulative_snapshot(&mut self.text, incoming) {
            if self.ttft_ms.is_none() {
                self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
            }
            self.emitted_any = true;
            on_delta(Delta::Text(delta));
        }
    }

    fn emit_thinking_snapshot(&mut self, incoming: &str, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if let Some(delta) = diff_cumulative_snapshot(&mut self.thinking, incoming) {
            if self.ttft_ms.is_none() {
                self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
            }
            self.emitted_any = true;
            on_delta(Delta::Thinking(delta));
        }
    }

    fn upsert_tool_call(
        &mut self,
        index: Option<usize>,
        id: String,
        name: String,
        arguments: String,
        is_delta: bool,
    ) {
        let id_trimmed = id.trim();
        let name_trimmed = name.trim();

        let existing_pos = if !id_trimmed.is_empty() {
            self.tool_calls
                .iter()
                .position(|tc| tc.id == id_trimmed)
                .or_else(|| index.and_then(|idx| self.tool_index_map.get(&idx).copied()))
        } else if let Some(idx) = index {
            self.tool_index_map.get(&idx).copied()
        } else if name_trimmed.is_empty() {
            self.active_tool_pos
        } else {
            None
        };

        if let Some(pos) = existing_pos {
            self.active_tool_pos = Some(pos);
            if let Some(idx) = index {
                self.tool_index_map.insert(idx, pos);
            }
            let existing = &mut self.tool_calls[pos];
            if !name_trimmed.is_empty() {
                existing.name = name_trimmed.to_string();
            }
            if !arguments.is_empty() {
                if is_delta {
                    if existing.arguments == "{}" && arguments.starts_with('{') {
                        existing.arguments = arguments;
                    } else {
                        existing.arguments.push_str(&arguments);
                    }
                } else if arguments == "{}" && !existing.arguments.is_empty() {
                    // 不让空壳 `{}` 覆盖已累积的增量参数
                } else if let Ok(incoming_val) = serde_json::from_str::<Value>(&arguments) {
                    // 非增量完整快照：合法 JSON 绝不字符串拼接；若与已有 JSON 语义等价则跳过，否则整体替换
                    let same_json = serde_json::from_str::<Value>(&existing.arguments)
                        .ok()
                        .is_some_and(|cur_val| cur_val == incoming_val);
                    if !same_json {
                        existing.arguments = arguments;
                    }
                } else if existing.arguments.is_empty()
                    || existing.arguments == "{}"
                    || arguments.starts_with(&existing.arguments)
                {
                    existing.arguments = arguments;
                } else if arguments != existing.arguments {
                    existing.arguments.push_str(&arguments);
                }
            }
            self.emitted_any = true;
            return;
        }

        if name_trimmed.is_empty() {
            // 无活跃工具调用且缺少工具名称的孤立参数/ID 片段一律忽略，杜绝产出空 name 的非法工具调用
            return;
        }
        let call_id = if id_trimmed.is_empty() {
            format!("call_{}", &Uuid::new_v4().simple().to_string()[..12])
        } else {
            id_trimmed.to_string()
        };
        let pos = self.tool_calls.len();
        self.tool_calls.push(ToolCall {
            id: call_id,
            name: name_trimmed.to_string(),
            arguments,
        });
        if let Some(idx) = index {
            self.tool_index_map.insert(idx, pos);
        }
        self.active_tool_pos = Some(pos);
        self.emitted_any = true;
    }
}

fn apply_turn_event(
    provider_name: &str,
    sse_event: &str,
    v: &Value,
    acc: &mut TurnAcc,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> std::result::Result<(), UpstreamError> {
    let ev_type = v
        .get("type")
        .or_else(|| v.get("eventType"))
        .and_then(Value::as_str)
        .unwrap_or(sse_event)
        .trim();
    let ev_type_lower = ev_type.to_ascii_lowercase();
    let is_delta_event = ev_type_lower.contains("delta");

    if ev_type_lower == "error" {
        let code = extract_error_code(v);
        let msg = extract_error_message(v);
        return Err(classify_message(provider_name, 502, code, &msg));
    }

    // 兼容外层 `data` 包装与平铺结构
    let payload = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let event_index = payload
        .get("index")
        .or_else(|| v.get("index"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let mut emitted_text_in_event = false;
    let mut emitted_thinking_in_event = false;

    // 1. 优先消费纯增量 `payload.delta`（原样追加，绝不走前缀去重，且绝不与同事件的 `payload.text` 双重发射）
    if let Some(delta_obj) = payload.get("delta").and_then(Value::as_object) {
        for key in [
            "reasoningContent",
            "reasoning_content",
            "thinking",
            "reasoning",
        ] {
            if let Some(s) = delta_obj.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    acc.emit_thinking_delta(s, on_delta);
                    emitted_thinking_in_event = true;
                }
                break;
            }
        }
        if let Some(s) = delta_obj
            .get("text")
            .or_else(|| delta_obj.get("content"))
            .and_then(Value::as_str)
        {
            if !s.is_empty() {
                acc.emit_text_delta(s, on_delta);
                emitted_text_in_event = true;
            }
        }
        if let Some(partial) = delta_obj
            .get("partial_json")
            .or_else(|| delta_obj.get("partialJson"))
            .or_else(|| delta_obj.get("arguments"))
            .and_then(Value::as_str)
        {
            let id = delta_obj
                .get("id")
                .or_else(|| delta_obj.get("call_id"))
                .or_else(|| delta_obj.get("tool_call_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = delta_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            acc.upsert_tool_call(event_index, id, name, partial.to_string(), true);
        }
    } else if let Some(delta_str) = payload.get("delta").and_then(Value::as_str) {
        if !delta_str.is_empty() {
            if ev_type_lower.contains("think") || ev_type_lower.contains("reason") {
                acc.emit_thinking_delta(delta_str, on_delta);
                emitted_thinking_in_event = true;
            } else {
                acc.emit_text_delta(delta_str, on_delta);
                emitted_text_in_event = true;
            }
        }
    }

    // 2. 顶层思考/正文标量字段：若事件类型含 `delta` 则按纯增量追加，否则按累计快照前缀差分
    if !emitted_thinking_in_event {
        for key in [
            "reasoningContent",
            "reasoning_content",
            "thinking",
            "reasoning",
        ] {
            if let Some(s) = payload.get(key).and_then(Value::as_str) {
                if is_delta_event {
                    acc.emit_thinking_delta(s, on_delta);
                } else {
                    acc.emit_thinking_snapshot(s, on_delta);
                }
                emitted_thinking_in_event = true;
                break;
            }
        }
    }

    if !emitted_text_in_event {
        let scalar_text = payload
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| payload.get("content").and_then(Value::as_str));
        if let Some(s) = scalar_text {
            if is_delta_event {
                acc.emit_text_delta(s, on_delta);
            } else {
                acc.emit_text_snapshot(s, on_delta);
            }
            emitted_text_in_event = true;
        }
    }

    // 3. 提取 content[] 块（完整快照：text / thinking / tool_use）
    let content_arr = payload
        .get("content")
        .and_then(Value::as_array)
        .or_else(|| {
            payload
                .pointer("/message/content")
                .and_then(Value::as_array)
        });
    if let Some(blocks) = content_arr {
        let mut combined_text = String::new();
        let mut combined_thinking = String::new();
        for (idx, blk) in blocks.iter().enumerate() {
            let btype = blk.get("type").and_then(Value::as_str).unwrap_or("");
            match btype {
                "text" => {
                    if let Some(t) = blk.get("text").and_then(Value::as_str) {
                        combined_text.push_str(t);
                    }
                }
                "thinking" | "reasoning" => {
                    if let Some(t) = blk
                        .get("thinking")
                        .or_else(|| blk.get("reasoningContent"))
                        .or_else(|| blk.get("text"))
                        .and_then(Value::as_str)
                    {
                        combined_thinking.push_str(t);
                    }
                }
                "tool_use" => {
                    extract_tool_use_block(blk, Some(idx), false, acc);
                }
                _ => {}
            }
        }
        if !emitted_thinking_in_event && !combined_thinking.is_empty() {
            acc.emit_thinking_snapshot(&combined_thinking, on_delta);
        }
        if !emitted_text_in_event && !combined_text.is_empty() {
            acc.emit_text_snapshot(&combined_text, on_delta);
        }
    }

    // 4. 顶层或单块 tool_use / content_block / toolCalls
    if let Some(cb) = payload
        .get("content_block")
        .or_else(|| payload.get("contentBlock"))
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("tool_use"))
    {
        extract_tool_use_block(cb, event_index, is_delta_event, acc);
    }
    if ev_type_lower == "tool_use"
        || ev_type_lower == "tool_use_delta"
        || payload.get("type").and_then(Value::as_str) == Some("tool_use")
    {
        extract_tool_use_block(payload, event_index, is_delta_event, acc);
    }
    if let Some(tcs) = payload
        .get("toolCalls")
        .or_else(|| payload.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for (i, tc) in tcs.iter().enumerate() {
            let tc_idx = tc
                .get("index")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .or(Some(i));
            extract_tool_use_block(tc, tc_idx, is_delta_event, acc);
        }
    }

    // 5. 提取 usage
    if let Some(u) = payload
        .get("usage")
        .or_else(|| v.get("usage"))
        .or_else(|| payload.pointer("/message/usage"))
        .and_then(Value::as_object)
    {
        apply_usage(u, acc);
    }

    // 6. 提取 finishReason / stopReason
    if let Some(fr) = payload
        .get("finishReason")
        .or_else(|| payload.get("finish_reason"))
        .or_else(|| payload.get("stopReason"))
        .or_else(|| payload.get("stop_reason"))
        .and_then(Value::as_str)
    {
        match fr.to_ascii_lowercase().as_str() {
            "tool_use" | "tool_calls" => acc.finish_reason = Some(FinishReason::ToolCalls),
            "length" | "max_tokens" => acc.finish_reason = Some(FinishReason::Length),
            "content_filter" | "safety" => acc.finish_reason = Some(FinishReason::ContentFilter),
            "stop" | "end_turn" => acc.finish_reason = Some(FinishReason::Stop),
            _ => {}
        }
    }

    Ok(())
}

fn extract_tool_use_block(
    blk: &Value,
    fallback_index: Option<usize>,
    is_delta: bool,
    acc: &mut TurnAcc,
) {
    let idx = blk
        .get("index")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .or(fallback_index);
    let id = blk
        .get("id")
        .or_else(|| blk.get("toolUseId"))
        .or_else(|| blk.get("tool_call_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = blk
        .get("name")
        .or_else(|| blk.pointer("/function/name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (args, treat_as_delta) = if let Some(input) = blk
        .get("input")
        .or_else(|| blk.get("arguments"))
        .or_else(|| blk.get("partial_json"))
        .or_else(|| blk.get("partialJson"))
        .or_else(|| blk.pointer("/function/arguments"))
    {
        match input {
            Value::String(s) => (s.clone(), is_delta),
            Value::Object(map) if map.is_empty() => (String::new(), is_delta),
            other => (
                serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                false,
            ),
        }
    } else {
        (String::new(), is_delta)
    };
    acc.upsert_tool_call(idx, id, name, args, treat_as_delta);
}

fn apply_usage(u: &Map<String, Value>, acc: &mut TurnAcc) {
    let get_u32 = |keys: &[&str]| -> Option<u32> {
        for k in keys {
            if let Some(n) = u.get(*k).and_then(Value::as_u64) {
                return Some(n.min(u32::MAX as u64) as u32);
            }
        }
        None
    };
    let mut touched = false;
    if let Some(v) = get_u32(&[
        "inputTokens",
        "input_tokens",
        "promptTokens",
        "prompt_tokens",
    ]) {
        acc.usage.input_tokens = v;
        touched = true;
    }
    if let Some(v) = get_u32(&[
        "outputTokens",
        "output_tokens",
        "completionTokens",
        "completion_tokens",
    ]) {
        acc.usage.output_tokens = v;
        touched = true;
    }
    if let Some(v) = get_u32(&[
        "cacheReadTokens",
        "cache_read_tokens",
        "cacheReadInputTokens",
        "cache_read_input_tokens",
    ]) {
        acc.usage.cache_read_tokens = v;
        touched = true;
    }
    if let Some(v) = get_u32(&[
        "cacheWriteTokens",
        "cache_write_tokens",
        "cacheCreationInputTokens",
        "cache_creation_input_tokens",
    ]) {
        acc.usage.cache_write_tokens = v;
        touched = true;
    }
    if let Some(v) = get_u32(&["reasoningTokens", "reasoning_tokens"]) {
        acc.usage.reasoning_tokens = v;
        touched = true;
    }
    if touched {
        acc.usage.input_basis = InputBasis::Unspecified;
        acc.usage_measured = true;
    }
}

fn snippet(raw: &str) -> String {
    let s = raw.trim().replace('\n', " ");
    let mut out = String::new();
    for ch in s.chars().take(180) {
        out.push(ch);
    }
    if s.chars().count() > 180 {
        out.push_str("...");
    }
    out
}

// ---------- 本机 CatPaw 桌面端探测与一键导入 ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawLocalProbe {
    pub present: bool,
    pub auth_path: Option<String>,
    pub uid: Option<String>,
    pub login_name: Option<String>,
    pub message: String,
}

fn local_auth_candidates(home: &std::path::Path) -> Vec<PathBuf> {
    vec![
        home.join(".meituan-catpaw").join("auth.json"),
        home.join(".catpaw").join("auth.json"),
    ]
}

fn find_local_auth_path_in(home: &std::path::Path) -> Option<PathBuf> {
    let mut best: Option<(u128, PathBuf)> = None;
    for p in local_auth_candidates(home) {
        if !p.is_file() {
            continue;
        }
        let valid = std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| CatpawCredentials::parse(&raw).ok())
            .is_some_and(|c| !c.token.is_empty());
        if !valid {
            continue;
        }
        let mtime = std::fs::metadata(&p)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(best_t, _)| mtime > *best_t) {
            best = Some((mtime, p));
        }
    }
    best.map(|(_, p)| p)
}

fn find_local_auth_path() -> Option<PathBuf> {
    let home = super::common::user_home_dir()?;
    find_local_auth_path_in(&home)
}

/// 探测本机 `~/.meituan-catpaw/auth.json` / `~/.catpaw/auth.json` 登录态。
pub fn probe_local_catpaw() -> CatpawLocalProbe {
    let path = find_local_auth_path().or_else(|| {
        let home = super::common::user_home_dir()?;
        local_auth_candidates(&home)
            .into_iter()
            .find(|p| p.is_file())
    });
    let Some(path) = path else {
        return CatpawLocalProbe {
            present: false,
            auth_path: None,
            uid: None,
            login_name: None,
            message: "未检测到本机 CatPaw 凭证文件（~/.meituan-catpaw/auth.json 或 ~/.catpaw/auth.json），请先安装并登录美团 CatPaw 客户端".into(),
        };
    };
    let path_str = path.display().to_string();
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            return CatpawLocalProbe {
                present: true,
                auth_path: Some(path_str),
                uid: None,
                login_name: None,
                message: format!("检测到 CatPaw 凭证文件但无法读取：{e}"),
            };
        }
    };
    match CatpawCredentials::parse(&raw) {
        Ok(creds) => {
            let label = creds.login_name.as_deref().unwrap_or(&creds.uid);
            CatpawLocalProbe {
                present: true,
                auth_path: Some(path_str),
                uid: Some(creds.uid.clone()),
                login_name: creds.login_name.clone(),
                message: format!("已检测到美团 CatPaw 登录态（账号：{label}），可一键同步接入"),
            }
        }
        Err(e) => CatpawLocalProbe {
            present: true,
            auth_path: Some(path_str),
            uid: None,
            login_name: None,
            message: format!(
                "检测到 CatPaw 配置文件，但尚未发现有效登录态（{e}），请先在客户端完成登录"
            ),
        },
    }
}

fn extract_cookie_identity(cookie_str: &str) -> Option<String> {
    for part in cookie_str.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        if key.eq_ignore_ascii_case("userId")
            || key.eq_ignore_ascii_case("user_id")
            || key.eq_ignore_ascii_case("uid")
        {
            return Some(val.to_string());
        }
    }
    None
}

/// 提取美团 CatPaw 稳定账号身份（`uid` / `user_id` / `email` / `phone` / `loginName` / JWT / Cookie `userId`）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(id) = extract_json_id(
                &v,
                &[
                    "/account/uid",
                    "/account/userId",
                    "/account/user_id",
                    "/account/misId",
                    "/uid",
                    "/userId",
                    "/user_id",
                    "/mis_id",
                ],
            ) {
                return Some(id);
            }
            if let Some(s) = extract_json_str(
                &v,
                &[
                    "/account/email",
                    "/email",
                    "/account/phone",
                    "/phone",
                    "/account/loginName",
                    "/account/login_name",
                    "/loginName",
                    "/login_name",
                ],
            ) {
                return Some(s);
            }
            if let Some(cookie) = extract_json_str(&v, &["/cookie", "/auth/cookie"]) {
                if let Some(cid) = extract_cookie_identity(&cookie) {
                    return Some(cid);
                }
            }
        }
    } else if !looks_like_cookie_header(trimmed) {
        if let Some((_left, right)) = trimmed.split_once("::") {
            let uid = right.trim();
            if !uid.is_empty() {
                return Some(uid.to_string());
            }
        }
    }
    if let Ok(creds) = CatpawCredentials::parse(trimmed) {
        if let Some(claim) = super::common::jwt_claim_identity(&creds.token) {
            return Some(claim);
        }
        if let Some(ref extra) = creds.extra_cookies {
            if let Some(cid) = extract_cookie_identity(extra) {
                return Some(cid);
            }
        }
    }
    extract_cookie_identity(trimmed).or_else(|| super::common::jwt_claim_identity(trimmed))
}

/// 从本机 `~/.meituan-catpaw/auth.json` 一键导入并按账号身份写入/更新美团 CatPaw 号池账号。
pub fn import_local_catpaw(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let path = find_local_auth_path().ok_or_else(|| {
        AppError::invalid("未找到本机美团 CatPaw 凭证文件（~/.meituan-catpaw/auth.json）。")
            .with_hint("请先安装并登录美团 CatPaw 桌面客户端，然后重试一键同步。")
    })?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| AppError::invalid(format!("读取 CatPaw 凭证文件失败：{e}")))?;
    let creds = CatpawCredentials::parse(&raw).map_err(|e| {
        AppError::invalid(format!("CatPaw 凭证文件缺少有效登录态：{e}"))
            .with_hint("请打开美团 CatPaw 客户端确认已登录账号后重试。")
    })?;

    let payload = raw.trim().to_string();
    let identity = extract_account_identity(&payload);
    let suffix = creds
        .login_name
        .as_deref()
        .or(identity.as_deref())
        .and_then(super::common::short_identity_suffix);

    super::common::upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE,
        DEFAULT_BASE_URL,
        ApiFormat::Catpaw,
        payload,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

pub(crate) fn should_resync_local_catpaw(
    auto_resync_local: bool,
    provider_name: &str,
    current_uid: &str,
    local_uid: Option<&str>,
) -> bool {
    if !auto_resync_local {
        return false;
    }
    let cur = current_uid.trim();
    let loc = local_uid.map(str::trim).filter(|s| !s.is_empty());
    match (!cur.is_empty(), loc) {
        (true, Some(l)) => cur.eq_ignore_ascii_case(l),
        _ => provider_name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

fn check_catpaw_keepalive_2xx(
    provider_name: &str,
    headers: &reqwest::header::HeaderMap,
    text: &str,
) -> std::result::Result<(), String> {
    let ct = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ct.to_ascii_lowercase().contains("text/html") {
        return Err("返回 text/html 页面".into());
    }
    let trimmed = text
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    let head_lower: String = trimmed
        .chars()
        .take(32)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if head_lower.starts_with("<!doctype") || head_lower.starts_with("<html") {
        return Err("返回 HTML 登录或错误页面".into());
    }
    if let Some(err) = classify_catpaw_error(provider_name, 200, trimmed) {
        return Err(err.message);
    }
    Ok(())
}

/// 美团 CatPaw 轻量只读保活（调用 `/api/agent/maas/model-types`）：
/// - 严格通过 `http_client_for_account("catpaw:{id}")` 走账号隔离代理；
/// - 仅在确认 HTTP 2xx、非 HTML 且无 JSON 业务错误后才吸收响应中的 `Set-Cookie` 与轮换 `X-Passport-Token`；
/// - 遇到 401 / 40100 登录态失效且允许自动同步本机客户端时，仅对本机同名账号或 `uid` 精确一致的账号
///   从 `~/.meituan-catpaw/auth.json` 热写回更新后的令牌，绝不覆盖其他多号。
pub async fn keepalive_catpaw(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取 CatPaw 凭证失败".into());
    };
    let current_raw = secret.expose().trim().to_string();
    let Ok(creds) = CatpawCredentials::parse(&current_raw) else {
        return super::PoolKeepaliveOutcome::Skipped("CatPaw 凭证格式无效".into());
    };

    let root = normalize_base(&provider.base_url);
    let url = format!("{root}/api/agent/maas/model-types");
    let client = crate::outbound::http_client_for_account(&format!("catpaw:{}", provider.id));
    let headers = build_headers(&creds, "application/json");
    let body = json!({
        "tenant": "CatDesk",
        "scene": "CATX_APP",
        "env": "EXTERNAL",
    });

    let resp = match apply_headers(client.post(&url), &headers)
        .timeout(Duration::from_secs(15))
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return super::PoolKeepaliveOutcome::Skipped(format!("CatPaw 保活请求网络失败：{err}"));
        }
    };

    let status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let text = resp.text().await.unwrap_or_default();

    let classified = classify_catpaw_error(&provider.name, status, &text);
    let is_auth_expired = status == 401
        || classified
            .as_ref()
            .is_some_and(|e| e.kind == UpstreamKind::Auth);

    if is_auth_expired {
        if auto_resync_local {
            if let Some(path) = find_local_auth_path() {
                if let Ok(local_raw) = std::fs::read_to_string(&path) {
                    if let Ok(local_creds) = CatpawCredentials::parse(&local_raw) {
                        let local_uid = (!local_creds.uid.trim().is_empty())
                            .then_some(local_creds.uid.as_str());
                        if should_resync_local_catpaw(
                            auto_resync_local,
                            &provider.name,
                            &creds.uid,
                            local_uid,
                        ) && super::common::provider_matches_local_identity(
                            secrets,
                            provider,
                            local_raw.trim(),
                            extract_account_identity,
                        ) && !local_creds.token.is_empty()
                            && local_creds.token != creds.token
                            && super::persist_provider_secret(
                                secrets,
                                &provider.id,
                                local_raw.trim(),
                            )
                            .is_ok()
                        {
                            return super::PoolKeepaliveOutcome::ResyncedLocal;
                        }
                    }
                }
            }
        }
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "CatPaw「{}」登录态已失效（HTTP {status}）",
            provider.name
        ));
    }

    if !(200..300).contains(&status) {
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "CatPaw「{}」保活接口返回 HTTP {status}",
            provider.name
        ));
    }

    if let Err(reason) = check_catpaw_keepalive_2xx(&provider.name, &resp_headers, &text) {
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "CatPaw「{}」保活接口返回异常 2xx 响应：{reason}",
            provider.name
        ));
    }

    let rotated = absorb_response_headers(secrets, &provider.id, &current_raw, &resp_headers);
    if rotated {
        super::PoolKeepaliveOutcome::Refreshed
    } else {
        super::PoolKeepaliveOutcome::HeartbeatOk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_credential_formats_and_uid_fallbacks() {
        // 1. auth.json with numeric uid
        let json_num =
            r#"{"auth":{"accessToken":"tok_abc"},"account":{"uid":123456,"loginName":"alice"}}"#;
        let c1 = CatpawCredentials::parse(json_num).unwrap();
        assert_eq!(c1.token, "tok_abc");
        assert_eq!(c1.uid, "123456");
        assert_eq!(c1.login_name.as_deref(), Some("alice"));

        // 2. auth.json with string uid
        let json_str = r#"{"auth":{"accessToken":"tok_str"},"account":{"uid":"u_999"}}"#;
        let c2 = CatpawCredentials::parse(json_str).unwrap();
        assert_eq!(c2.token, "tok_str");
        assert_eq!(c2.uid, "u_999");

        // 3. auth.json without uid falls back to loginName
        let json_login =
            r#"{"auth":{"accessToken":"tok_login"},"account":{"loginName":"bob_meituan"}}"#;
        let c3 = CatpawCredentials::parse(json_login).unwrap();
        assert_eq!(c3.uid, "bob_meituan");

        // 4. token::uid（与 WorkBuddy 一致，避免与批量导入账号名----凭证冲突）
        let c4 = CatpawCredentials::parse("my_passport_tok::uid_42").unwrap();
        assert_eq!(c4.token, "my_passport_tok");
        assert_eq!(c4.uid, "uid_42");
        assert_eq!(
            extract_account_identity("my_passport_tok::uid_42").as_deref(),
            Some("uid_42")
        );

        // 4b. ---- 不再按 token----uid 拆分
        let c4_dash = CatpawCredentials::parse("my_passport_tok----uid_42").unwrap();
        assert_eq!(c4_dash.token, "my_passport_tok----uid_42");
        assert_ne!(c4_dash.uid, "uid_42");
        assert!(c4_dash.uid.starts_with("cp_"));

        // 5. raw token -> deterministic short id
        let c5a = CatpawCredentials::parse("X-Passport-Token=raw_only_tok").unwrap();
        let c5b = CatpawCredentials::parse("raw_only_tok").unwrap();
        assert_eq!(c5a.token, "raw_only_tok");
        assert_eq!(c5a.uid, c5b.uid);
        assert!(c5a.uid.starts_with("cp_"));
        assert_eq!(
            c5a.extra_cookies.as_deref(),
            Some("X-Passport-Token=raw_only_tok")
        );

        // 6. 完整 Cookie 串：X-Passport-Token / passport_token 位于任意位置，同时提取 uid 并保留全部 Cookie
        let c6 = CatpawCredentials::parse(
            "mt_sess=s2; userId=888001; x-passport-token=tok_mid_99; region=cn",
        )
        .unwrap();
        assert_eq!(c6.token, "tok_mid_99");
        assert_eq!(c6.uid, "888001");
        assert_eq!(
            c6.extra_cookies.as_deref(),
            Some("mt_sess=s2; userId=888001; x-passport-token=tok_mid_99; region=cn")
        );
        let c6_headers = build_headers(&c6, "application/json");
        let c6_cookie = c6_headers
            .iter()
            .find(|(k, _)| k == "cookie")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(c6_cookie.contains("mt_sess=s2"));
        assert!(c6_cookie
            .to_ascii_lowercase()
            .contains("x-passport-token=tok_mid_99"));
        assert_eq!(
            c6_cookie
                .to_ascii_lowercase()
                .matches("x-passport-token=")
                .count(),
            1
        );

        let c6b = CatpawCredentials::parse("Cookie: foo=bar; passport_token=tok_fb_77; uid=u_77")
            .unwrap();
        assert_eq!(c6b.token, "tok_fb_77");
        assert_eq!(c6b.uid, "u_77");
        assert_eq!(
            c6b.extra_cookies.as_deref(),
            Some("foo=bar; passport_token=tok_fb_77; uid=u_77")
        );
    }

    #[test]
    fn builds_all_verified_catpaw_headers() {
        let creds = CatpawCredentials::parse("tok_xyz::uid_7").unwrap();
        let headers = build_headers(&creds, "text/event-stream");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("accept"), Some("text/event-stream"));
        assert_eq!(get("content-type"), Some("application/json"));
        assert_eq!(get("m-traceid").map(str::len), Some(32));
        assert_eq!(
            get("m-appkey"),
            Some("fe_com.sankuai.catpaw.external.front")
        );
        assert_eq!(get("gray-set"), Some("new-agent-sdk"));
        assert_eq!(get("enableheartbeat"), Some("true"));
        assert_eq!(get("x-agent-version"), Some("1.0.1"));
        assert_eq!(get("cookie"), Some("X-Passport-Token=tok_xyz"));
        assert_eq!(get("X-Passport-Token"), Some("tok_xyz"));
        assert_eq!(get("user-uid"), Some("uid_7"));
        assert_eq!(get("user-mis-id"), Some("uid_7"));
    }

    #[test]
    fn cumulative_snapshot_diff_emits_exact_deltas() {
        let mut acc = String::new();
        assert_eq!(
            diff_cumulative_snapshot(&mut acc, "你好"),
            Some("你好".into())
        );
        assert_eq!(diff_cumulative_snapshot(&mut acc, "你好"), None);
        assert_eq!(
            diff_cumulative_snapshot(&mut acc, "你好，世界"),
            Some("，世界".into())
        );
        assert_eq!(
            diff_cumulative_snapshot(&mut acc, "你好"),
            None,
            "旧前缀快照不重复输出"
        );
        assert_eq!(diff_cumulative_snapshot(&mut acc, "!"), Some("!".into()));
        assert_eq!(acc, "你好，世界!");
    }

    #[test]
    fn parses_model_catalog_and_skips_auto_or_zero_id() {
        let raw = json!({
            "code": 0,
            "data": [
                { "modelTypeName": "auto", "modelTypeId": 0 },
                { "modelTypeName": "LongCat-2.0", "modelTypeId": 77 },
                { "modelTypeName": "deepseek-v4-pro", "modelTypeId": 64 },
                { "modelTypeName": "invalid-zero", "modelTypeId": 0 },
                { "modelTypeName": "glm-5.3-flash", "modelTypeId": 91 }
            ]
        });
        let catalog = parse_model_catalog_value(&raw).unwrap();
        assert_eq!(
            catalog,
            vec![
                ("LongCat-2.0".to_string(), 77),
                ("deepseek-v4-pro".to_string(), 64),
                ("glm-5.3-flash".to_string(), 91),
            ]
        );
        assert_eq!(lookup_catalog_model_id(&catalog, "longcat-2.0"), Some(77));
        assert_eq!(lookup_fallback_model_id("kimi-k3"), Some(83));
        assert_eq!(lookup_fallback_model_id("MiniMax-M3"), Some(70));
    }

    #[test]
    fn classifies_catpaw_business_and_http_errors() {
        assert!(
            classify_catpaw_error("cp", 200, r#"{"code":0,"success":true,"data":{}}"#).is_none()
        );
        assert!(classify_catpaw_error("cp", 200, r#"{"code":200,"data":{}}"#).is_none());
        assert!(classify_catpaw_error("cp", 200, r#"{"code":0,"error":"","data":{}}"#).is_none());

        let auth = classify_catpaw_error(
            "cp",
            200,
            r#"{"code":401,"success":false,"message":"passport token expired"}"#,
        )
        .unwrap();
        assert_eq!(auth.kind, UpstreamKind::Auth);
        assert_eq!(auth.status, 401);

        let rl = classify_catpaw_error(
            "cp",
            429,
            r#"{"code":429,"message":"请求过于频繁，请稍后重试"}"#,
        )
        .unwrap();
        assert_eq!(rl.kind, UpstreamKind::RateLimit);

        let quota = classify_catpaw_error(
            "cp",
            200,
            r#"{"code":10050,"success":false,"message":"今日调用额度已用尽"}"#,
        )
        .unwrap();
        assert_eq!(quota.kind, UpstreamKind::Quota);

        let model = classify_catpaw_error(
            "cp",
            200,
            r#"{"code":404,"success":false,"message":"模型不存在或已下架"}"#,
        )
        .unwrap();
        assert_eq!(model.kind, UpstreamKind::ModelUnsupported);
    }

    #[test]
    fn absorb_response_headers_updates_catpaw_json_token_and_cookies() {
        use aetherhub_store::key_providers::{AuthField, KeyProviderInput};

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "cp-test".into(),
                website: None,
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::Catpaw,
                auth_field: AuthField::AuthToken,
                models: vec!["LongCat-2.0".into()],
                enabled: Some(true),
                api_key: Some(
                    r#"{"auth":{"accessToken":"tok_old"},"account":{"uid":1001}}"#.into(),
                ),
            },
        )
        .unwrap();

        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.append(
            reqwest::header::SET_COOKIE,
            "X-Passport-Token=tok_rotated_99; Path=/; HttpOnly"
                .parse()
                .unwrap(),
        );
        hdrs.append(
            reqwest::header::SET_COOKIE,
            "mt_sess=abc123; Path=/".parse().unwrap(),
        );
        assert!(absorb_response_headers(
            &secrets,
            &saved.id,
            r#"{"auth":{"accessToken":"tok_old"},"account":{"uid":1001}}"#,
            &hdrs,
        ));
        let stored = key_providers::load_key(&secrets, &saved.id).unwrap();
        let parsed = CatpawCredentials::parse(stored.expose()).unwrap();
        assert_eq!(parsed.token, "tok_rotated_99");
        assert_eq!(parsed.uid, "1001");
        assert!(parsed
            .extra_cookies
            .as_deref()
            .unwrap_or("")
            .contains("mt_sess=abc123"));

        // Max-Age=0 删除指令不得覆盖有效 X-Passport-Token
        let mut del_hdrs = reqwest::header::HeaderMap::new();
        del_hdrs.append(
            reqwest::header::SET_COOKIE,
            "X-Passport-Token=wiped; Max-Age=0; Path=/".parse().unwrap(),
        );
        assert!(!absorb_response_headers(
            &secrets,
            &saved.id,
            stored.expose(),
            &del_hdrs,
        ));
        let after_del = key_providers::load_key(&secrets, &saved.id).unwrap();
        assert_eq!(
            CatpawCredentials::parse(after_del.expose()).unwrap().token,
            "tok_rotated_99"
        );

        // 原始 Cookie 串场景：Set-Cookie 与 X-Passport-Token 头同时到达时两者都要生效
        let raw_saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "cp-raw-cookie".into(),
                website: None,
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::Catpaw,
                auth_field: AuthField::AuthToken,
                models: vec!["LongCat-2.0".into()],
                enabled: Some(true),
                api_key: Some("X-Passport-Token=old_raw; mt_sess=s1".into()),
            },
        )
        .unwrap();
        let mut both_hdrs = reqwest::header::HeaderMap::new();
        both_hdrs.append(
            reqwest::header::SET_COOKIE,
            "mt_sess=s2; Path=/".parse().unwrap(),
        );
        both_hdrs.insert("x-passport-token", "new_header_tok".parse().unwrap());
        assert!(absorb_response_headers(
            &secrets,
            &raw_saved.id,
            "X-Passport-Token=old_raw; mt_sess=s1",
            &both_hdrs,
        ));
        let updated_raw = key_providers::load_key(&secrets, &raw_saved.id).unwrap();
        assert!(updated_raw.expose().contains("mt_sess=s2"));
        assert!(updated_raw
            .expose()
            .contains("X-Passport-Token=new_header_tok"));
        // P0-2: 回写后的 Cookie 串下次解析必须完整保留 mt_sess=s2 并带进请求头
        let reparsed = CatpawCredentials::parse(updated_raw.expose()).unwrap();
        assert_eq!(reparsed.token, "new_header_tok");
        assert!(reparsed
            .extra_cookies
            .as_deref()
            .unwrap_or("")
            .contains("mt_sess=s2"));
        let next_headers = build_headers(&reparsed, "application/json");
        let next_cookie = next_headers
            .iter()
            .find(|(k, _)| k == "cookie")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(next_cookie.contains("mt_sess=s2"));
        assert!(next_cookie.contains("X-Passport-Token=new_header_tok"));

        // P0-1: token::uid 场景轮换 X-Passport-Token 保持 :: 分隔符
        let colon_saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "cp-colon".into(),
                website: None,
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::Catpaw,
                auth_field: AuthField::AuthToken,
                models: vec!["LongCat-2.0".into()],
                enabled: Some(true),
                api_key: Some("tok_v1::uid_colon".into()),
            },
        )
        .unwrap();
        let mut rot_hdrs = reqwest::header::HeaderMap::new();
        rot_hdrs.insert("x-passport-token", "tok_v2".parse().unwrap());
        assert!(absorb_response_headers(
            &secrets,
            &colon_saved.id,
            "tok_v1::uid_colon",
            &rot_hdrs,
        ));
        let updated_colon = key_providers::load_key(&secrets, &colon_saved.id).unwrap();
        assert_eq!(updated_colon.expose(), "tok_v2::uid_colon");
    }

    #[test]
    fn catpaw_resync_guard_blocks_unrelated_multi_accounts() {
        assert!(!should_resync_local_catpaw(
            true,
            LOCAL_PROVIDER_NAME,
            "u_old",
            Some("u_local")
        ));
        assert!(should_resync_local_catpaw(
            true,
            LOCAL_PROVIDER_NAME,
            "",
            Some("u_local")
        ));
        assert!(should_resync_local_catpaw(
            true,
            LOCAL_PROVIDER_NAME,
            "u_local",
            Some("u_local")
        ));
        assert!(should_resync_local_catpaw(
            true,
            "CatPaw-2",
            "1001",
            Some("1001")
        ));
        assert!(!should_resync_local_catpaw(
            true,
            "CatPaw-2",
            "1002",
            Some("1001")
        ));
        assert!(!should_resync_local_catpaw(true, "CatPaw-2", "1002", None));
        assert!(!should_resync_local_catpaw(
            false,
            LOCAL_PROVIDER_NAME,
            "1001",
            Some("1001")
        ));
    }

    #[test]
    fn delta_events_preserve_repeated_tokens_and_never_double_emit_with_snapshot() {
        let mut acc = TurnAcc::new(Instant::now());
        let mut emitted_text = Vec::new();
        let mut emitted_thinking = Vec::new();
        let mut cb = |d: Delta| match d {
            Delta::Text(s) => emitted_text.push(s),
            Delta::Thinking(s) => emitted_thinking.push(s),
            _ => {}
        };

        // 1. 重复单字符增量（"a"+"a"、"0"+"0"、"\n"+"\n"）通过 payload.delta.text 绝不丢字
        for tok in ["a", "a", "0", "0", "\n", "\n"] {
            let ev = json!({
                "type": "content_block_delta",
                "delta": { "text": tok },
                "text": "SHOULD_NOT_DOUBLE_EMIT"
            });
            apply_turn_event("cp", "", &ev, &mut acc, &mut cb).unwrap();
        }

        // 2. event_type 含 delta 时顶层 text/reasoningContent 也按纯增量追加
        for tok in ["1", "1"] {
            let ev = json!({
                "type": "thinking_delta",
                "reasoningContent": tok
            });
            apply_turn_event("cp", "", &ev, &mut acc, &mut cb).unwrap();
        }
        drop(cb);
        assert_eq!(acc.text, "aa00\n\n");
        assert_eq!(emitted_text, vec!["a", "a", "0", "0", "\n", "\n"]);
        assert_eq!(acc.thinking, "11");
        assert_eq!(emitted_thinking, vec!["1", "1"]);
    }

    #[test]
    fn streaming_tool_calls_append_partial_deltas_by_index_without_minting_uuid() {
        let mut acc = TurnAcc::new(Instant::now());
        let mut noop = |_d: Delta| {};

        apply_turn_event(
            "cp",
            "",
            &json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "tool_use", "id": "call_fixed_1", "name": "read_file", "input": {} }
            }),
            &mut acc,
            &mut noop,
        )
        .unwrap();
        apply_turn_event(
            "cp",
            "",
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "{\"path\":" }
            }),
            &mut acc,
            &mut noop,
        )
        .unwrap();
        apply_turn_event(
            "cp",
            "",
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "\"/tmp/a.txt\"}" }
            }),
            &mut acc,
            &mut noop,
        )
        .unwrap();

        assert_eq!(acc.tool_calls.len(), 1);
        assert_eq!(acc.tool_calls[0].id, "call_fixed_1");
        assert_eq!(acc.tool_calls[0].name, "read_file");
        assert_eq!(acc.tool_calls[0].arguments, "{\"path\":\"/tmp/a.txt\"}");
        assert!(acc.emitted_any);

        assert_eq!(
            strip_catpaw_model_prefix("catdesk/LongCat-2.0"),
            "LongCat-2.0"
        );
        assert_eq!(
            strip_catpaw_model_prefix("maozhua/glm-5.3-flash"),
            "glm-5.3-flash"
        );
    }

    #[tokio::test]
    async fn turn_sse_midstream_error_breaks_outer_loop_immediately_and_empty_200_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 场景 1：中途报错后服务端保持连接不关，必须靠 'stream 标签立即跳出而不是干等 300s
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let chunk = "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hi\"}}\n\n\
                         data: {\"type\":\"error\",\"message\":\"upstream interrupted\"}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n",
                chunk.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            // 故意保持连接打开 5 秒，如果未正确 break 'stream 将超时失败
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut creds = CatpawCredentials::parse("tok_test::uid_1").unwrap();
        let target = super::super::wire::Target {
            name: "cp-test".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: format!("http://{addr}"),
            api_key: "tok_test::uid_1".into(),
            format: ApiFormat::Catpaw,
            auth: aetherhub_store::key_providers::AuthField::AuthToken,
            upstream_model: "LongCat-2.0".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let req = ChatRequest::default();
        let mut noop = |_d: Delta| {};

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            run_turn_sse(
                &http,
                &format!("http://{addr}"),
                &mut creds,
                &target,
                &req,
                "conv-1",
                "turn-1",
                None,
                77,
                Instant::now(),
                &mut noop,
            ),
        )
        .await
        .expect("mid-stream error must exit outer loop immediately without hanging")
        .expect("partial output + mid-stream error yields FinishReason::Error");
        assert_eq!(res.text, "hi");
        assert_eq!(res.finish_reason, FinishReason::Error);
        hold_server.abort();

        // 场景 2：空 200 SSE 流（无正文/思考/工具调用）必须返回 502 以便故障转移
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let empty_server = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = "data: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let err = run_turn_sse(
            &http,
            &format!("http://{addr2}"),
            &mut creds,
            &target,
            &req,
            "conv-2",
            "turn-2",
            None,
            77,
            Instant::now(),
            &mut noop,
        )
        .await
        .expect_err("empty 200 SSE stream must return 502 error");
        assert_eq!(err.status, 502);
        empty_server.await.unwrap();
    }

    #[test]
    fn sse_error_event_passes_numeric_code_to_classifier_and_includes_dot_catpaw_candidate() {
        let mut acc = TurnAcc::new(Instant::now());
        let mut noop = |_d: Delta| {};
        let err = apply_turn_event(
            "cp",
            "",
            &json!({
                "type": "error",
                "code": 40100,
                "message": "session state invalid"
            }),
            &mut acc,
            &mut noop,
        )
        .expect_err("numeric auth code 40100 in SSE error event must classify as Auth");
        assert_eq!(err.kind, UpstreamKind::Auth);
        assert_eq!(err.status, 401);

        let err_nested = apply_turn_event(
            "cp",
            "",
            &json!({
                "type": "error",
                "error": { "code": "40101", "message": "expired" }
            }),
            &mut acc,
            &mut noop,
        )
        .expect_err("nested string numeric auth code 40101 must classify as Auth");
        assert_eq!(err_nested.kind, UpstreamKind::Auth);

        let candidates = local_auth_candidates(std::path::Path::new("/tmp/home"));
        assert!(candidates.contains(&PathBuf::from("/tmp/home/.meituan-catpaw/auth.json")));
        assert!(candidates.contains(&PathBuf::from("/tmp/home/.catpaw/auth.json")));
    }

    #[tokio::test]
    async fn resolve_model_type_id_propagates_rotated_token_into_in_memory_creds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":0,"data":[{"modelTypeName":"LongCat-2.0","modelTypeId":77}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Passport-Token: tok_fresh_from_catalog\r\nSet-Cookie: mt_cat_sess=fresh_cookie; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut creds = CatpawCredentials::parse("tok_stale::uid_rot_test").unwrap();
        let id = resolve_model_type_id(
            &http,
            &format!("http://{addr}"),
            &mut creds,
            "LongCat-2.0",
            "cp-rot",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(id, 77);
        assert_eq!(creds.token, "tok_fresh_from_catalog");
        assert!(creds
            .extra_cookies
            .as_deref()
            .unwrap_or("")
            .contains("mt_cat_sess=fresh_cookie"));
        server.await.unwrap();
    }

    #[test]
    fn upsert_tool_call_replaces_valid_json_snapshots_without_concatenation() {
        let mut acc = TurnAcc::new(Instant::now());
        acc.upsert_tool_call(
            Some(0),
            "call_1".into(),
            "search".into(),
            r#"{"a": 1, "b": 2}"#.into(),
            false,
        );
        // 等价 JSON（不同键序/空白）的完整快照绝不能拼接
        acc.upsert_tool_call(
            Some(0),
            "call_1".into(),
            "search".into(),
            r#"{"b":2,"a":1}"#.into(),
            false,
        );
        let parsed1: Value = serde_json::from_str(&acc.tool_calls[0].arguments).unwrap();
        assert_eq!(parsed1, json!({"a": 1, "b": 2}));

        // 更新后的完整快照应整体替换而非拼接
        acc.upsert_tool_call(
            Some(0),
            "call_1".into(),
            "search".into(),
            r#"{"b":2,"a":1,"c":3}"#.into(),
            false,
        );
        let parsed2: Value = serde_json::from_str(&acc.tool_calls[0].arguments).unwrap();
        assert_eq!(parsed2, json!({"a": 1, "b": 2, "c": 3}));
    }

    #[test]
    fn build_turn_payload_handles_tool_choice_grammar_tools_tool_images_and_pdfs() {
        use crate::normalized::{ImageInput, Message, ToolDef, ToolResult};

        let mut user_msg = Message::text(Role::User, "check these");
        user_msg.images = vec![
            ImageInput {
                data: "JVBERi0xLjQK".into(),
                mime_type: "application/pdf".into(),
            },
            ImageInput {
                data: "https://example.com/spec.pdf?v=1".into(),
                mime_type: String::new(),
            },
            ImageInput {
                data: "iVBORw0KGgo=".into(),
                mime_type: "image/png".into(),
            },
        ];

        let mut tool_msg = Message::text(Role::Tool, "");
        tool_msg.tool_results = vec![ToolResult {
            tool_call_id: "call_ss_1".into(),
            tool_name: "screenshot".into(),
            text: "captured".into(),
            is_error: false,
            images: vec![
                ImageInput {
                    data: "iVBORw0KGgoScreenshot=".into(),
                    mime_type: "image/png".into(),
                },
                ImageInput {
                    data: "JVBERi0xLjQK".into(),
                    mime_type: "application/pdf".into(),
                },
            ],
        }];

        let req = ChatRequest {
            model: "LongCat-2.0".into(),
            messages: vec![
                Message::text(Role::System, "Be concise."),
                user_msg,
                tool_msg,
            ],
            tools: vec![
                ToolDef {
                    name: "apply_patch".into(),
                    description: "patch files".into(),
                    parameters: Value::Null,
                    grammar: true,
                    namespace: None,
                },
                ToolDef {
                    name: "other_tool".into(),
                    description: "other".into(),
                    parameters: json!({"type": "object", "properties": {"x": {"type": "string"}}}),
                    grammar: false,
                    namespace: None,
                },
            ],
            tool_choice: ToolChoice::Tool("apply_patch".into()),
            ..ChatRequest::default()
        };

        let payload = build_turn_payload(&req, "conv-1", "turn-1", None, 77);

        // ToolChoice::Tool 仅保留指定工具，且为 grammar/null 工具输出合法空 object schema
        let available = payload["availableTools"].as_array().unwrap();
        assert_eq!(available, &vec![json!("apply_patch")]);
        let configs = payload["toolConfigs"].as_array().unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0]["name"], "apply_patch");
        assert_eq!(
            configs[0]["inputSchema"],
            json!({"type": "object", "properties": {}})
        );
        let sys_override = payload["systemPromptContext"]["systemPromptOverride"]
            .as_str()
            .unwrap();
        assert!(sys_override.contains("Be concise."));
        assert!(sys_override.contains("apply_patch"));

        // User 消息过滤 PDF，仅保留图片
        let messages = payload["messages"].as_array().unwrap();
        let user_content = messages[0]["content"].as_array().unwrap();
        assert_eq!(user_content.len(), 2);
        assert_eq!(user_content[0]["type"], "text");
        assert_eq!(user_content[1]["type"], "image");
        assert_eq!(user_content[1]["source"]["media_type"], "image/png");

        // Tool 消息保留非 PDF 的 tr.images 截图块，同时不发送 PDF
        let tool_content = messages[1]["content"].as_array().unwrap();
        let tr_blocks = tool_content[0]["content"].as_array().unwrap();
        assert_eq!(tr_blocks.len(), 2);
        assert_eq!(tr_blocks[0], json!({"type": "text", "text": "captured"}));
        assert_eq!(tr_blocks[1]["type"], "image");
        assert_eq!(tr_blocks[1]["source"]["data"], "iVBORw0KGgoScreenshot=");
    }

    #[test]
    fn classify_catpaw_error_uses_extract_error_code_for_nested_and_error_code_fields() {
        let e1 = classify_catpaw_error(
            "cp",
            200,
            r#"{"errorCode":40100,"message":"session invalid"}"#,
        )
        .unwrap();
        assert_eq!(e1.kind, UpstreamKind::Auth);

        let e2 = classify_catpaw_error(
            "cp",
            200,
            r#"{"error":{"code":"40101","message":"expired"}}"#,
        )
        .unwrap();
        assert_eq!(e2.kind, UpstreamKind::Auth);

        let e3 =
            classify_catpaw_error("cp", 200, r#"{"data":{"code":40100,"msg":"please retry"}}"#)
                .unwrap();
        assert_eq!(e3.kind, UpstreamKind::Auth);

        let e4 = classify_catpaw_error(
            "cp",
            200,
            r#"{"code":0,"errorCode":40100,"message":"token invalid"}"#,
        )
        .unwrap();
        assert_eq!(e4.kind, UpstreamKind::Auth);
    }

    #[test]
    fn keepalive_2xx_validation_rejects_html_and_business_errors() {
        let mut html_hdrs = reqwest::header::HeaderMap::new();
        html_hdrs.insert(
            reqwest::header::CONTENT_TYPE,
            "text/html; charset=utf-8".parse().unwrap(),
        );
        assert!(check_catpaw_keepalive_2xx("cp", &html_hdrs, "<div>login</div>").is_err());

        let json_hdrs = reqwest::header::HeaderMap::new();
        assert!(check_catpaw_keepalive_2xx(
            "cp",
            &json_hdrs,
            "<!DOCTYPE html><html><body>SSO</body></html>"
        )
        .is_err());
        assert!(check_catpaw_keepalive_2xx(
            "cp",
            &json_hdrs,
            r#"{"code":500,"message":"internal error"}"#
        )
        .is_err());
        assert!(check_catpaw_keepalive_2xx(
            "cp",
            &json_hdrs,
            r#"{"success":false,"message":"denied"}"#
        )
        .is_err());
        assert!(check_catpaw_keepalive_2xx(
            "cp",
            &json_hdrs,
            r#"{"errorCode":10050,"message":"quota exhausted"}"#
        )
        .is_err());
        assert!(check_catpaw_keepalive_2xx(
            "cp",
            &json_hdrs,
            r#"{"code":0,"success":true,"data":[]}"#
        )
        .is_ok());
    }

    #[test]
    fn find_local_auth_path_skips_empty_logged_out_file_and_falls_through() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join(".meituan-catpaw").join("auth.json");
        let fallback = dir.path().join(".catpaw").join("auth.json");
        std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(fallback.parent().unwrap()).unwrap();

        // 主目录为空壳未登录文件，必须跳过并落到 ~/.catpaw/auth.json
        std::fs::write(&primary, r#"{"auth":{}}"#).unwrap();
        std::fs::write(
            &fallback,
            r#"{"auth":{"accessToken":"tok_fallback_valid"},"account":{"uid":42}}"#,
        )
        .unwrap();

        let chosen = find_local_auth_path_in(dir.path()).expect("should fall through to .catpaw");
        assert_eq!(chosen, fallback);
    }

    #[tokio::test]
    async fn resolve_model_type_id_forces_refresh_on_cache_miss() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let uid = format!("uid_miss_{}", Uuid::new_v4().simple());

        // 预热旧缓存（仅含 OldModel）
        {
            let mut guard = catalog_cache().lock().unwrap();
            guard.insert(
                (base_url.clone(), uid.clone()),
                CachedCatalog {
                    fetched_at: Instant::now(),
                    models: vec![("OldModel".into(), 11)],
                },
            );
        }

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":0,"data":[{"modelTypeName":"FreshModel-9","modelTypeId":999}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut creds = CatpawCredentials::parse(&format!("tok_miss::{uid}")).unwrap();
        let id = resolve_model_type_id(
            &http,
            &base_url,
            &mut creds,
            "FreshModel-9",
            "cp-miss",
            None,
            None,
            None,
        )
        .await
        .expect("cache miss must force-refresh upstream catalog");
        assert_eq!(id, 999);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn execute_spawns_step4_completed_in_background_and_skips_step4_on_auth_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 场景 1：Step 3 成功后，即使 Step 4 completed 故意阻塞 5s，execute() 也必须立即返回
        let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        let server1 = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener1.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/api/agent/conversation/round") {
                        let body = r#"{"code":0,"data":{"roundId":"r1"}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("/api/agent/conversation/event")
                        && req.contains("\"completed\"")
                    {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let body = r#"{"code":0}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("/api/agent/conversation/event") {
                        let body = r#"{"code":0}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("/api/agent/conversation/turn") {
                        let body = "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"fast-ok\"}}\n\ndata: [DONE]\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let target1 = super::super::wire::Target {
            name: "cp-fast-step4".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: format!("http://{addr1}"),
            api_key: "tok_fast::uid_fast".into(),
            format: ApiFormat::Catpaw,
            auth: aetherhub_store::key_providers::AuthField::AuthToken,
            upstream_model: "77".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let req = ChatRequest::default();
        let mut noop = |_d: Delta| {};
        let comp = tokio::time::timeout(Duration::from_secs(2), execute(&target1, &req, &mut noop))
            .await
            .expect("execute() must return immediately without waiting for slow Step-4 completed")
            .expect("turn succeeded");
        assert_eq!(comp.text, "fast-ok");
        server1.abort();

        // 场景 2：Step 3 返回 401 Auth 时，必须跳过 Step 4 failed POST
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let failed_events = Arc::new(AtomicUsize::new(0));
        let failed_events_srv = failed_events.clone();
        let server2 = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener2.accept().await else {
                    break;
                };
                let failed_counter = failed_events_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/api/agent/conversation/round") {
                        let body = r#"{"code":0,"data":{"roundId":"r2"}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("/api/agent/conversation/event") {
                        if req.contains("\"failed\"") {
                            failed_counter.fetch_add(1, Ordering::SeqCst);
                        }
                        let body = r#"{"code":0}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("/api/agent/conversation/turn") {
                        let body = r#"{"code":401,"message":"passport token expired"}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let target2 = super::super::wire::Target {
            name: "cp-auth-skip-step4".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: format!("http://{addr2}"),
            api_key: "tok_expired::uid_exp".into(),
            format: ApiFormat::Catpaw,
            auth: aetherhub_store::key_providers::AuthField::AuthToken,
            upstream_model: "77".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let err = execute(&target2, &req, &mut noop)
            .await
            .expect_err("Step 3 401 must return Auth error");
        assert_eq!(err.kind, UpstreamKind::Auth);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            failed_events.load(Ordering::SeqCst),
            0,
            "Auth failure in Step 3 must skip Step 4 failed POST"
        );
        server2.abort();
    }

    #[tokio::test]
    async fn keepalive_catpaw_rejects_html_and_json_errors_without_overwriting_cookies() {
        use aetherhub_store::key_providers::{AuthField, KeyProviderInput};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Request 1: HTTP 200 HTML login page carrying poisoning Set-Cookie
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "<!DOCTYPE html><html><body>SSO Login</body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: mt_sess=poison_html; Path=/\r\nSet-Cookie: X-Passport-Token=poison_tok; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            // Request 2: HTTP 200 JSON business error carrying poisoning Set-Cookie
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"errorCode":50001,"success":false,"message":"backend error"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: mt_sess=poison_json; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let orig_secret = "X-Passport-Token=good_tok; mt_sess=good_sess";
        let saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "cp-ka-guard".into(),
                website: None,
                base_url: format!("http://{addr}"),
                api_format: ApiFormat::Catpaw,
                auth_field: AuthField::AuthToken,
                models: vec!["LongCat-2.0".into()],
                enabled: Some(true),
                api_key: Some(orig_secret.into()),
            },
        )
        .unwrap();

        let r1 = keepalive_catpaw(&db, &secrets, &saved, false).await;
        assert!(
            matches!(r1, super::super::PoolKeepaliveOutcome::Skipped(_)),
            "HTTP 200 HTML page must be rejected, got {r1:?}"
        );
        let after_r1 = key_providers::load_key(&secrets, &saved.id).unwrap();
        assert_eq!(
            after_r1.expose(),
            orig_secret,
            "HTML login page Set-Cookie must never overwrite valid SQLite cookies"
        );

        let r2 = keepalive_catpaw(&db, &secrets, &saved, false).await;
        assert!(
            matches!(r2, super::super::PoolKeepaliveOutcome::Skipped(_)),
            "HTTP 200 JSON business error must be rejected, got {r2:?}"
        );
        let after_r2 = key_providers::load_key(&secrets, &saved.id).unwrap();
        assert_eq!(
            after_r2.expose(),
            orig_secret,
            "JSON error page Set-Cookie must never overwrite valid SQLite cookies"
        );
        server.await.unwrap();
    }

    #[test]
    fn catpaw_cookie_last_match_and_tool_call_delta_guards() {
        // 1. 重复 Cookie 取最后一项（最新值）
        let parsed = CatpawCredentials::parse(
            "X-Passport-Token=old_tok; uid=100; X-Passport-Token=new_tok; uid=200",
        )
        .unwrap();
        assert_eq!(parsed.token, "new_tok");
        assert_eq!(parsed.uid, "200");

        // 2. payload.id（消息/事件 ID）不能冒充 tool_call id，且空 name 工具调用绝不入队
        let mut acc = TurnAcc::new(Instant::now());
        let mut noop = |_: Delta| {};
        apply_turn_event(
            "cp-1",
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "call_real_1",
                    "name": "read_file",
                    "input": {}
                }
            }),
            &mut acc,
            &mut noop,
        )
        .unwrap();
        apply_turn_event(
            "cp-1",
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "id": "evt_msg_999",
                "index": 0,
                "delta": { "partial_json": "{\"path\":\"a.rs\"}" }
            }),
            &mut acc,
            &mut noop,
        )
        .unwrap();
        assert_eq!(acc.tool_calls.len(), 1);
        assert_eq!(acc.tool_calls[0].id, "call_real_1");
        assert_eq!(acc.tool_calls[0].name, "read_file");
        assert_eq!(acc.tool_calls[0].arguments, "{\"path\":\"a.rs\"}");

        // 无工具名的孤立 id 片段不产出空名工具调用
        acc.upsert_tool_call(Some(9), "orphan_id".into(), "".into(), "{}".into(), true);
        assert_eq!(acc.tool_calls.len(), 1);
    }
}
