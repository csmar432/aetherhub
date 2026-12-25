//! 心流 iFlow CLI (`iflow`) 内置号池引擎。
//!
//! 协议要点：
//! - 官方 OpenAI 兼容端点：`https://apis.iflow.cn/v1`；
//! - `BXAuth` Cookie 换取 / 续期 API Key：`GET https://platform.iflow.cn/api/openapi/apikey`
//!   （不支持 GET 时自动回退 POST；本地 E2E Mock 仅在 `provider_base_url` 指向 loopback 时
//!   复用同一 loopback origin，严禁向非白名单域名泄漏 `BXAuth` Cookie）；
//! - 凭证兼容 `~/.iflow/settings.json`、`~/.iflow/oauth_creds.json`、JSON 凭证包、
//!   Cookie 请求头（`BXAuth=...`）、Netscape Cookie 行与裸 `sk-...` API Key；
//! - 请求头：`User-Agent: iFlow-Cli` 与按 `scope_key` 确定性派生的 UUID v5 `session-id`，
//!   保证多号池之间绝不共享会话标识。

use super::common::{
    async_lock_for, is_cookie_deletion, jwt_claim_identity, now_unix_secs,
    provider_matches_local_identity, short_identity_suffix, strip_bearer,
    upsert_local_pool_provider_with_identity, user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://apis.iflow.cn/v1";
pub const APIKEY_EXCHANGE_URL: &str = "https://platform.iflow.cn/api/openapi/apikey";
pub const WEBSITE_URL: &str = "https://platform.iflow.cn";
pub const LOCAL_PROVIDER_NAME: &str = "心流 iFlow CLI";
pub const IFLOW_USER_AGENT: &str = "iFlow-Cli";

/// API Key 到期前 300 秒触发 `BXAuth` 自动换票 / 续期。
pub const REFRESH_MARGIN_SECS: i64 = 300;

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);
const IFLOW_HOME_ENV: &str = "AETHERHUB_IFLOW_HOME";

pub const DEFAULT_MODELS: &[&str] = &[
    "Qwen3-Coder",
    "qwen3-coder-plus",
    "qwen3-235b-a22b-thinking-2507",
    "kimi-k2",
    "kimi-k2-0905",
    "glm-4.6",
    "glm-5.3",
    "deepseek-v3.2",
    "deepseek-r1",
];

/// 与其它内置号池模块命名保持一致的别名。
pub const SEED_MODELS: &[&str] = DEFAULT_MODELS;

/// 心流 iFlow CLI 凭证（兼容 `settings.json`、`oauth_creds.json`、Cookie、Netscape 与裸 Key）。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct IflowCredentials {
    pub api_key: Option<String>,
    pub search_api_key: Option<String>,
    pub bx_auth: Option<String>,
    pub cookie: Option<String>,
    pub base_url: Option<String>,
    pub model_name: Option<String>,
    pub selected_auth_type: Option<String>,
    /// API Key 过期时间戳（Unix 秒）。
    pub expire_time: Option<i64>,
    pub email: Option<String>,
    pub user_name: Option<String>,
    pub phone: Option<String>,
}

impl fmt::Debug for IflowCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IflowCredentials")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "search_api_key",
                &self.search_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("bx_auth", &self.bx_auth.as_ref().map(|_| "[REDACTED]"))
            .field("cookie", &self.cookie.as_ref().map(|_| "[REDACTED]"))
            .field("base_url", &self.base_url)
            .field("model_name", &self.model_name)
            .field("selected_auth_type", &self.selected_auth_type)
            .field("expire_time", &self.expire_time)
            .field("email", &self.email)
            .field("user_name", &self.user_name)
            .field("phone", &self.phone)
            .finish()
    }
}

impl IflowCredentials {
    /// 解析 iFlow 凭证：
    /// 1. `~/.iflow/settings.json` / `~/.iflow/oauth_creds.json` / 任意 JSON 凭证包；
    /// 2. Netscape Cookie 文本行（含 `BXAuth\t<val>`）；
    /// 3. HTTP Cookie 头（`BXAuth=...; ...` 或 `Cookie: BXAuth=...`）；
    /// 4. 裸 `sk-...` API Key 字符串（自动剥离 `Bearer ` 前缀）。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            return Self::default();
        }

        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.is_object() {
                    return Self::from_json_value(&v);
                }
            }
            // 防止畸形 JSON 原文被当作裸 API Key 发往上行。
            return Self::default();
        }

        if let Some(parsed) = parse_netscape_cookies(trimmed) {
            return parsed;
        }

        if let Some(parsed) = parse_cookie_header(trimmed) {
            return parsed;
        }

        // 拒绝缺少 BXAuth 的 Cookie 头或 Netscape 制表符行回退为裸 API Key。
        if trimmed.to_ascii_lowercase().starts_with("cookie:") || trimmed.contains('\t') {
            return Self::default();
        }

        // 单行裸 API Key（拒绝含控制字符的多行垃圾文本）。
        let token = strip_bearer(trimmed);
        let clean = (!token.is_empty() && !token.contains(['\r', '\n'])).then_some(token);
        Self {
            api_key: clean,
            ..Self::default()
        }
    }

    fn from_json_value(root: &Value) -> Self {
        let scope = root
            .get("data")
            .filter(|v| v.is_object())
            .or_else(|| root.get("credentials").filter(|v| v.is_object()))
            .unwrap_or(root);

        let api_key = extract_str_any(
            scope,
            root,
            &["apiKey", "api_key", "access_token", "accessToken", "token"],
        )
        .map(|s| strip_bearer(&s))
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));

        let search_api_key = extract_str_any(scope, root, &["searchApiKey", "search_api_key"])
            .map(|s| strip_bearer(&s))
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));

        let cookie = extract_str_any(
            scope,
            root,
            &["cookie", "cookies", "cookieHeader", "cookie_header"],
        )
        .map(|s| {
            s.strip_prefix("Cookie:")
                .or_else(|| s.strip_prefix("cookie:"))
                .unwrap_or(&s)
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));

        let bx_auth = extract_str_any(
            scope,
            root,
            &["bx_auth", "bxAuth", "BXAuth", "bxauth", "bx_auth_token"],
        )
        .map(|s| strip_cookie_quotes(&s))
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
        .or_else(|| cookie.as_deref().and_then(extract_bx_auth_from_cookie));

        let base_url = extract_str_any(scope, root, &["baseUrl", "base_url"])
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        let model_name = extract_str_any(scope, root, &["modelName", "model_name", "model"]);
        let selected_auth_type =
            extract_str_any(scope, root, &["selectedAuthType", "selected_auth_type"]);

        let expire_time = extract_value_any(
            scope,
            root,
            &[
                "expire_time",
                "expireTime",
                "expires_at",
                "expiresAt",
                "expiry_date",
                "expiryDate",
            ],
        )
        .and_then(parse_timestamp_secs);

        let email = extract_str_any(scope, root, &["email"]);
        let user_name = extract_str_any(
            scope,
            root,
            &["user_name", "userName", "username", "nickname", "nickName"],
        );
        let phone = extract_str_any(scope, root, &["phone", "mobile"]);

        Self {
            api_key,
            search_api_key,
            bx_auth,
            cookie,
            base_url,
            model_name,
            selected_auth_type,
            expire_time,
            email,
            user_name,
            phone,
        }
    }

    /// 返回可用的 `BXAuth` 值（优先 `bx_auth`，缺失时回退从 `cookie` 提取）。
    pub fn effective_bx_auth(&self) -> Option<String> {
        self.bx_auth
            .as_deref()
            .map(strip_cookie_quotes)
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
            .or_else(|| self.cookie.as_deref().and_then(extract_bx_auth_from_cookie))
    }

    /// 返回是否需要刷新 API Key（缺失或距过期不足 `margin_secs`）。
    pub fn needs_refresh_at(&self, now_secs: i64, margin_secs: i64) -> bool {
        let missing = self.api_key.as_deref().is_none_or(|k| k.trim().is_empty());
        if missing {
            return true;
        }
        match self.expire_time {
            Some(exp) => now_secs.saturating_add(margin_secs) >= exp,
            None => false,
        }
    }

    /// 按默认 300 秒提前量判断是否需要换票续期。
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh_at(now_unix_secs(), REFRESH_MARGIN_SECS)
    }

    /// 序列化为可持久化至 `SecretStore` 的规范 JSON 凭证包。
    pub fn to_stored_json(&self) -> String {
        let mut obj = serde_json::Map::new();
        if let Some(v) = self.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("api_key".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self
            .search_api_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("search_api_key".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.bx_auth.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("bx_auth".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.cookie.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("cookie".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("base_url".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.model_name.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("model_name".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self
            .selected_auth_type
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("selected_auth_type".into(), Value::String(v.to_string()));
        }
        if let Some(exp) = self.expire_time {
            obj.insert("expire_time".into(), json!(exp));
        }
        if let Some(v) = self.email.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("email".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.user_name.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("user_name".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.phone.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("phone".into(), Value::String(v.to_string()));
        }
        Value::Object(obj).to_string()
    }

    fn account_label(&self) -> Option<String> {
        self.email
            .as_deref()
            .or(self.user_name.as_deref())
            .or(self.phone.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn fill_missing_from(&mut self, other: &Self) {
        if self.api_key.is_none() {
            self.api_key = other.api_key.clone();
            self.expire_time = self.expire_time.or(other.expire_time);
        } else if self.expire_time.is_none() {
            self.expire_time = other.expire_time;
        }
        if self.search_api_key.is_none() {
            self.search_api_key = other.search_api_key.clone();
        }
        if self.bx_auth.is_none() {
            self.bx_auth = other.bx_auth.clone();
        }
        if self.cookie.is_none() {
            self.cookie = other.cookie.clone();
        }
        if self.base_url.is_none() {
            self.base_url = other.base_url.clone();
        }
        if self.model_name.is_none() {
            self.model_name = other.model_name.clone();
        }
        if self.selected_auth_type.is_none() {
            self.selected_auth_type = other.selected_auth_type.clone();
        }
        if self.email.is_none() {
            self.email = other.email.clone();
        }
        if self.user_name.is_none() {
            self.user_name = other.user_name.clone();
        }
        if self.phone.is_none() {
            self.phone = other.phone.clone();
        }
    }
}

fn strip_cookie_quotes(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

fn extract_str_any(scope: &Value, root: &Value, keys: &[&str]) -> Option<String> {
    for src in [scope, root] {
        for &key in keys {
            if let Some(val) = src.get(key) {
                if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
                if let Some(n) = val.as_i64() {
                    return Some(n.to_string());
                }
                if let Some(n) = val.as_u64() {
                    return Some(n.to_string());
                }
            }
        }
    }
    None
}

fn extract_value_any<'a>(scope: &'a Value, root: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for src in [scope, root] {
        for &key in keys {
            if let Some(val) = src.get(key) {
                if !val.is_null() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn extract_bx_auth_from_cookie(cookie: &str) -> Option<String> {
    let body = cookie
        .trim()
        .strip_prefix("Cookie:")
        .or_else(|| cookie.trim().strip_prefix("cookie:"))
        .unwrap_or(cookie.trim());
    let mut found: Option<String> = None;
    for part in body.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("BXAuth") {
            let val = strip_cookie_quotes(v);
            if !val.is_empty() && !val.contains(['\r', '\n']) {
                found = Some(val);
            }
        }
    }
    found
}

fn parse_cookie_header(trimmed: &str) -> Option<IflowCredentials> {
    if trimmed.contains(['\r', '\n']) {
        return None;
    }
    let body = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();
    let bx_auth = extract_bx_auth_from_cookie(body)?;
    Some(IflowCredentials {
        bx_auth: Some(bx_auth),
        cookie: Some(body.to_string()),
        ..IflowCredentials::default()
    })
}

fn parse_netscape_cookies(trimmed: &str) -> Option<IflowCredentials> {
    if !trimmed.contains('\t') {
        return None;
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut bx_auth: Option<String> = None;
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let content = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };
        let cols: Vec<&str> = content.split('\t').collect();
        let (name, val) = if cols.len() >= 7 {
            (cols[5].trim(), strip_cookie_quotes(cols[6]))
        } else if cols.len() == 2 {
            (cols[0].trim(), strip_cookie_quotes(cols[1]))
        } else {
            continue;
        };
        if name.is_empty()
            || val.is_empty()
            || name.contains(['\r', '\n'])
            || val.contains(['\r', '\n'])
        {
            continue;
        }
        if name.eq_ignore_ascii_case("BXAuth") {
            bx_auth = Some(val.clone());
        }
        if let Some((_, existing_val)) =
            pairs.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            *existing_val = val;
        } else {
            pairs.push((name.to_string(), val));
        }
    }
    let bx = bx_auth?;
    let cookie = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    Some(IflowCredentials {
        bx_auth: Some(bx),
        cookie: Some(cookie),
        ..IflowCredentials::default()
    })
}

fn parse_timestamp_secs(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                normalize_epoch_secs(i)
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .and_then(|f| normalize_epoch_secs(f as i64))
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(i) = t.parse::<i64>() {
                return normalize_epoch_secs(i);
            }
            if let Ok(f) = t.parse::<f64>() {
                if f.is_finite() && f > 0.0 {
                    return normalize_epoch_secs(f as i64);
                }
            }
            if let Ok(dt) = OffsetDateTime::parse(t, &Rfc3339) {
                return Some(dt.unix_timestamp());
            }
            parse_naive_datetime_utc_secs(t)
        }
        _ => None,
    }
}

fn normalize_epoch_secs(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw >= 1_000_000_000_000 {
        Some(raw / 1000)
    } else {
        Some(raw)
    }
}

/// 解析形如 `YYYY-MM-DD HH:MM:SS` 或 `YYYY-MM-DDTHH:MM:SS` 的无时区时间字符串（按 UTC 处理）。
fn parse_naive_datetime_utc_secs(s: &str) -> Option<i64> {
    let clean = s.trim().replace('T', " ");
    let (date_part, time_part) = clean.split_once(' ')?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: i64 = d_it.next()?.parse().ok()?;
    let day: i64 = d_it.next()?.parse().ok()?;
    if d_it.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time_core = time_part.split('.').next().unwrap_or(time_part);
    let mut t_it = time_core.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let sec: i64 = t_it.next().unwrap_or("0").parse().ok()?;
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32)?;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

/// Howard Hinnant `days_from_civil`：返回相对 1970-01-01 的 UTC 天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn is_valid_http_base_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim())
        .ok()
        .is_some_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 计算 `BXAuth` 换票接口 URL：
/// - 生产环境恒为 `https://platform.iflow.cn/api/openapi/apikey`（防 SSRF / Cookie 泄漏）；
/// - 仅当 `provider_base_url` 明确指向本机回环（`http://127.0.0.1:<port>`、`localhost`、`[::1]`）时，
///   使用该回环 origin 下的 `/api/openapi/apikey`，便于离线 E2E Mock 测试。
pub fn exchange_url_for_base_url(provider_base_url: Option<&str>) -> String {
    if let Some(raw) = provider_base_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = reqwest::Url::parse(raw) {
            if parsed.scheme() == "http" {
                if let Some(host) = parsed.host_str() {
                    if is_loopback_host(host) {
                        return match parsed.port() {
                            Some(port) => format!("http://{host}:{port}/api/openapi/apikey"),
                            None => format!("http://{host}/api/openapi/apikey"),
                        };
                    }
                }
            }
        }
    }
    APIKEY_EXCHANGE_URL.to_string()
}

/// 返回实际生效的 OpenAI 兼容 `base_url`（去掉末尾 `/`）。
pub fn effective_base_url(creds: &IflowCredentials, provider_base_url: Option<&str>) -> String {
    if let Some(url) = provider_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty() && is_valid_http_base_url(s))
    {
        return url.trim_end_matches('/').to_string();
    }
    if let Some(url) = creds
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && is_valid_http_base_url(s))
    {
        return url.trim_end_matches('/').to_string();
    }
    DEFAULT_BASE_URL.to_string()
}

/// 为指定 `scope_key` 派生确定性 UUID v5 `session-id`（多号池之间绝不共享）。
pub fn deterministic_session_id(scope_key: &str) -> String {
    let seed = format!("aetherhub-iflow-session:{}", scope_key.trim());
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, seed.as_bytes())
        .hyphenated()
        .to_string()
}

/// 构造发往 iFlow 上游的请求头（包含 `User-Agent: iFlow-Cli`、按账号隔离的 `session-id` 与可选 `Authorization`）。
pub fn request_headers(creds: &IflowCredentials, scope_key: &str) -> Vec<(String, String)> {
    let mut headers = vec![
        ("User-Agent".to_string(), IFLOW_USER_AGENT.to_string()),
        (
            "session-id".to_string(),
            deterministic_session_id(scope_key),
        ),
    ];
    if let Some(key) = creds
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
    {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
    }
    headers
}

/// 提取稳定账号身份（仅取 `email` / `user_name` / `phone` / JWT claim，避免换票轮换导致拆成重复号）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = IflowCredentials::parse(secret_payload);
    creds
        .email
        .as_deref()
        .or(creds.user_name.as_deref())
        .or(creds.phone.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| creds.api_key.as_deref().and_then(jwt_claim_identity))
}

fn is_html_body(content_type: &str, body: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return true;
    }
    let trimmed = body
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    let head: String = trimmed
        .chars()
        .take(32)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    head.starts_with("<!doctype") || head.starts_with("<html")
}

fn check_keepalive_2xx_response(content_type: &str, body: &str) -> std::result::Result<(), String> {
    if is_html_body(content_type, body) {
        return Err("返回 HTML 登录或错误页面".into());
    }
    let trimmed = body
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.get("success").and_then(Value::as_bool) == Some(false) {
                return Err("JSON 响应声明 success=false".into());
            }
            let has_error = v.get("error").is_some_and(|e| match e {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.trim().is_empty(),
                Value::Object(m) => !m.is_empty(),
                Value::Array(a) => !a.is_empty(),
                _ => true,
            });
            if has_error {
                return Err("JSON 响应包含 error 字段".into());
            }
            if let Some(code) = v.get("code") {
                let is_ok = match code {
                    Value::Number(n) => matches!(n.as_i64(), Some(0 | 200)),
                    Value::String(s) => {
                        let t = s.trim();
                        t.is_empty() || t == "0" || t == "200" || t.eq_ignore_ascii_case("ok")
                    }
                    Value::Null => true,
                    _ => false,
                };
                if !is_ok {
                    return Err(format!("JSON 响应业务错误 code={code}"));
                }
            }
        }
    }
    Ok(())
}

enum ExchangeParseOutcome {
    Success {
        api_key: String,
        expire_time: Option<i64>,
    },
    AuthFailed(String),
    RateLimited(String),
    MethodNotAllowed(String),
    TransientError {
        status: u16,
        message: String,
    },
    MissingKey(String),
}

fn parse_json_code_num(code: &Value) -> Option<i64> {
    match code {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_exchange_body(status: u16, content_type: &str, body: &str) -> ExchangeParseOutcome {
    if matches!(status, 401 | 403) {
        return ExchangeParseOutcome::AuthFailed(format!(
            "BXAuth Cookie 已失效（HTTP {status}），请重新登录心流 iFlow 获取 BXAuth"
        ));
    }
    if status == 429 {
        return ExchangeParseOutcome::RateLimited(
            "iFlow 换票接口触发限流（HTTP 429），请稍后重试".into(),
        );
    }
    if is_html_body(content_type, body) {
        if (200..400).contains(&status) {
            return ExchangeParseOutcome::AuthFailed(
                "iFlow 换票接口返回 HTML 登录页，BXAuth Cookie 可能已过期".into(),
            );
        }
        return ExchangeParseOutcome::TransientError {
            status,
            message: format!("iFlow 换票接口返回 HTML 错误页（HTTP {status}）"),
        };
    }
    let Ok(v) = serde_json::from_str::<Value>(body.trim()) else {
        if !(200..300).contains(&status) {
            return ExchangeParseOutcome::TransientError {
                status,
                message: format!("iFlow 换票响应非合法 JSON（HTTP {status}）"),
            };
        }
        return ExchangeParseOutcome::MissingKey(format!(
            "iFlow 换票响应非合法 JSON（HTTP {status}）"
        ));
    };

    let msg = v
        .get("message")
        .or_else(|| v.get("msg"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知错误");

    if status >= 500 {
        return ExchangeParseOutcome::TransientError {
            status,
            message: format!("iFlow 换票服务暂不可用（HTTP {status}）：{msg}"),
        };
    }

    if let Some(code) = v.get("code") {
        let code_ok = match code {
            Value::Number(n) => matches!(n.as_i64(), Some(0 | 200)),
            Value::String(s) => {
                let t = s.trim();
                t.is_empty() || t == "0" || t == "200" || t.eq_ignore_ascii_case("ok")
            }
            Value::Null => true,
            _ => false,
        };
        if !code_ok {
            return match parse_json_code_num(code) {
                Some(401 | 403) => ExchangeParseOutcome::AuthFailed(format!(
                    "iFlow 换票失败（code={code}）：{msg}"
                )),
                Some(429) => ExchangeParseOutcome::RateLimited(format!(
                    "iFlow 换票触发限流（code={code}）：{msg}"
                )),
                Some(405) => ExchangeParseOutcome::MethodNotAllowed(format!(
                    "iFlow 换票方法不被允许（code={code}）：{msg}"
                )),
                Some(c) if (500..=599).contains(&c) || c == 404 => {
                    ExchangeParseOutcome::TransientError {
                        status: c as u16,
                        message: format!("iFlow 换票失败（code={code}）：{msg}"),
                    }
                }
                _ => ExchangeParseOutcome::TransientError {
                    status: if (400..600).contains(&status) {
                        status
                    } else {
                        502
                    },
                    message: format!("iFlow 换票失败（code={code}）：{msg}"),
                },
            };
        }
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        if status == 405 {
            return ExchangeParseOutcome::MethodNotAllowed(format!("iFlow 换票失败：{msg}"));
        }
        return ExchangeParseOutcome::TransientError {
            status: if (400..600).contains(&status) {
                status
            } else {
                502
            },
            message: format!("iFlow 换票失败：{msg}"),
        };
    }

    let scope = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
    let api_key = extract_str_any(scope, &v, &["apiKey", "api_key", "key"])
        .map(|s| strip_bearer(&s))
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));
    let expire_time = extract_value_any(
        scope,
        &v,
        &["expireTime", "expire_time", "expiresAt", "expires_at"],
    )
    .and_then(parse_timestamp_secs);

    match api_key {
        Some(key) => ExchangeParseOutcome::Success {
            api_key: key,
            expire_time,
        },
        None => ExchangeParseOutcome::MissingKey(format!(
            "iFlow 换票响应缺少 apiKey 字段（HTTP {status}）"
        )),
    }
}

fn extract_rotated_bx_auth(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut rotated: Option<String> = None;
    for hv in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(sc) = hv.to_str() else {
            continue;
        };
        if is_cookie_deletion(sc) {
            continue;
        }
        let Some(first) = sc.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("BXAuth") {
            let val = strip_cookie_quotes(v);
            if !val.is_empty() && !val.contains(['\r', '\n']) {
                rotated = Some(val);
            }
        }
    }
    rotated
}

async fn exchange_api_key_with_bx_auth(
    http: &reqwest::Client,
    exchange_url: &str,
    bx_auth: &str,
    existing_cookie: Option<&str>,
    provider_id: &str,
) -> std::result::Result<(String, Option<i64>, Option<String>), UpstreamError> {
    let bx_pair = format!("BXAuth={bx_auth}");
    let cookie_header = match existing_cookie.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => super::merge_cookie_header(existing, std::slice::from_ref(&bx_pair))
            .unwrap_or_else(|| {
                existing
                    .strip_prefix("Cookie:")
                    .or_else(|| existing.strip_prefix("cookie:"))
                    .unwrap_or(existing)
                    .trim()
                    .to_string()
            }),
        None => bx_pair,
    };
    let session_id = deterministic_session_id(&format!("iflow:{provider_id}"));
    let mut last_err: Option<UpstreamError> = None;

    for (idx, method) in [reqwest::Method::GET, reqwest::Method::POST]
        .into_iter()
        .enumerate()
    {
        let mut req = http
            .request(method.clone(), exchange_url)
            .timeout(EXCHANGE_TIMEOUT)
            .header("User-Agent", IFLOW_USER_AGENT)
            .header("Accept", "application/json")
            .header("session-id", &session_id)
            .header("Cookie", &cookie_header);
        if method == reqwest::Method::POST {
            req = req.header("Content-Type", "application/json").body("{}");
        }

        let resp = req.send().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("iFlow「{provider_id}」BXAuth 换票网络请求失败：{e}"),
            )
        })?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let content_type = headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await.unwrap_or_default();

        // 若 GET 返回 404/405，直接回退尝试 POST。
        if idx == 0 && matches!(status, 404 | 405) {
            last_err = Some(UpstreamError::new(
                UpstreamKind::Upstream,
                status,
                format!("iFlow 换票接口 GET 返回 HTTP {status}，尝试 POST 回退"),
            ));
            continue;
        }

        match parse_exchange_body(status, &content_type, &body) {
            ExchangeParseOutcome::Success {
                api_key,
                expire_time,
            } => {
                let rotated_bx = extract_rotated_bx_auth(&headers);
                return Ok((api_key, expire_time, rotated_bx));
            }
            ExchangeParseOutcome::AuthFailed(msg) => {
                return Err(UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    format!("iFlow「{provider_id}」{msg}"),
                ));
            }
            ExchangeParseOutcome::RateLimited(msg) => {
                return Err(UpstreamError::new(
                    UpstreamKind::RateLimit,
                    429,
                    format!("iFlow「{provider_id}」{msg}"),
                ));
            }
            ExchangeParseOutcome::MethodNotAllowed(msg) => {
                let err = UpstreamError::new(
                    UpstreamKind::Upstream,
                    405,
                    format!("iFlow「{provider_id}」{msg}"),
                );
                if idx == 0 {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            ExchangeParseOutcome::TransientError { status, message } => {
                let err = UpstreamError::new(
                    UpstreamKind::Upstream,
                    if (200..300).contains(&status) {
                        502
                    } else {
                        status
                    },
                    format!("iFlow「{provider_id}」{message}"),
                );
                if idx == 0 && status == 404 {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            ExchangeParseOutcome::MissingKey(msg) => {
                let err = UpstreamError::new(
                    UpstreamKind::Upstream,
                    if (200..300).contains(&status) {
                        502
                    } else {
                        status
                    },
                    format!("iFlow「{provider_id}」{msg}"),
                );
                if idx == 0 && (200..300).contains(&status) {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("iFlow「{provider_id}」BXAuth 换票失败"),
        )
    }))
}

fn load_latest_creds(
    provider_id: &str,
    raw_key: &str,
    secrets: Option<&dyn SecretStore>,
) -> IflowCredentials {
    let pid = provider_id.trim();
    if let (Some(sec), false) = (secrets, pid.is_empty()) {
        if let Ok(Some(stored)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            let s = stored.expose();
            if !s.trim().is_empty() {
                return IflowCredentials::parse(s);
            }
        }
    }
    IflowCredentials::parse(raw_key)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_valid_api_key_inner(
    http: &reqwest::Client,
    provider_id: &str,
    raw_key: &str,
    provider_base_url: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    margin_secs: i64,
    force_refresh: bool,
    failed_api_key: Option<&str>,
) -> std::result::Result<(String, bool), UpstreamError> {
    let initial = load_latest_creds(provider_id, raw_key, secrets);
    let now = now_unix_secs();

    if !force_refresh && !initial.needs_refresh_at(now, margin_secs) {
        if let Some(key) = initial.api_key.filter(|s| !s.trim().is_empty()) {
            return Ok((key, false));
        }
    }

    let lock_key = if provider_id.trim().is_empty() {
        "default"
    } else {
        provider_id.trim()
    };
    let lock = async_lock_for("iflow-refresh", lock_key);
    let _guard = lock.lock().await;

    // 持锁后重读 SQLite，避免并发请求重复换票。
    let mut latest = load_latest_creds(provider_id, raw_key, secrets);
    let now_after = now_unix_secs();
    if let Some(key) = latest.api_key.clone().filter(|s| !s.trim().is_empty()) {
        let not_expiring = !latest.needs_refresh_at(now_after, margin_secs);
        let replaced_failed = failed_api_key.is_none_or(|failed| key != failed);
        if (!force_refresh && not_expiring) || (force_refresh && not_expiring && replaced_failed) {
            return Ok((key, false));
        }
    }

    let Some(bx_auth) = latest.effective_bx_auth() else {
        if !force_refresh {
            if let Some(key) = latest.api_key.clone().filter(|s| !s.trim().is_empty()) {
                let strictly_expired = latest.expire_time.is_some_and(|exp| now_after >= exp);
                if !strictly_expired {
                    return Ok((key, false));
                }
            }
        }
        return Err(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("iFlow「{lock_key}」缺少 BXAuth Cookie，无法自动换取或续期 API Key"),
        ));
    };

    let exchange_url = exchange_url_for_base_url(provider_base_url);
    let (new_key, new_exp, rotated_bx) = exchange_api_key_with_bx_auth(
        http,
        &exchange_url,
        &bx_auth,
        latest.cookie.as_deref(),
        lock_key,
    )
    .await?;

    latest.api_key = Some(new_key.clone());
    if new_exp.is_some() {
        latest.expire_time = new_exp;
    }
    if let Some(rot) = rotated_bx {
        latest.bx_auth = Some(rot.clone());
        if let Some(existing_cookie) = latest.cookie.as_deref() {
            if let Some(merged) =
                super::merge_cookie_header(existing_cookie, &[format!("BXAuth={rot}")])
            {
                latest.cookie = Some(merged);
            }
        }
    }

    if let (Some(sec), false) = (secrets, provider_id.trim().is_empty()) {
        if let Err(err) =
            super::persist_provider_secret(sec, provider_id.trim(), &latest.to_stored_json())
        {
            tracing::warn!(
                provider_id = provider_id.trim(),
                %err,
                "心流 iFlow 换票后写回 SQLite 失败"
            );
        }
    }

    Ok((new_key, true))
}

/// 确保拥有有效的 iFlow API Key：
/// - 若已有 `api_key` 且距过期大于 300s，直接返回；
/// - 若缺失或临期且存在 `BXAuth`，自动向 `{exchange_origin}/api/openapi/apikey` 换取并落库。
pub async fn ensure_valid_api_key(
    http: &reqwest::Client,
    provider_id: &str,
    raw_key: &str,
    provider_base_url: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<String, UpstreamError> {
    let (key, _) = ensure_valid_api_key_inner(
        http,
        provider_id,
        raw_key,
        provider_base_url,
        secrets,
        REFRESH_MARGIN_SECS,
        false,
        None,
    )
    .await?;
    Ok(key)
}

/// 遇到上游 401 时强制通过 `BXAuth` 重新换取 API Key（若并发请求已写入新 Key 则直接复用）。
pub async fn force_refresh_on_401(
    http: &reqwest::Client,
    provider_id: &str,
    raw_key: &str,
    provider_base_url: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    failed_api_key: &str,
) -> std::result::Result<String, UpstreamError> {
    let (key, _) = ensure_valid_api_key_inner(
        http,
        provider_id,
        raw_key,
        provider_base_url,
        secrets,
        REFRESH_MARGIN_SECS,
        true,
        Some(failed_api_key),
    )
    .await?;
    Ok(key)
}

// ---------- 本机 ~/.iflow 一键探测与收割 ----------

/// 本机心流 iFlow CLI 凭证探测结果（只读，不含明文 Key / Cookie）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IflowLocalProbe {
    pub present: bool,
    pub settings_path: Option<String>,
    pub oauth_path: Option<String>,
    pub has_api_key: bool,
    pub has_bx_auth: bool,
    pub expired: bool,
    pub model_name: Option<String>,
    pub account_label: Option<String>,
    pub message: String,
}

fn iflow_home_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os(IFLOW_HOME_ENV) {
        let s = override_dir.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    user_home_dir().map(|home| home.join(".iflow"))
}

fn file_mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn read_creds_file(path: &Path) -> Option<(u128, IflowCredentials)> {
    if !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let mtime = file_mtime_nanos(path);
    Some((mtime, IflowCredentials::parse(&raw)))
}

struct DiscoveredIflow {
    settings_path: Option<PathBuf>,
    oauth_path: Option<PathBuf>,
    creds: IflowCredentials,
}

fn discover_local_iflow_in_dir(dir: &Path) -> Option<DiscoveredIflow> {
    let settings_file = dir.join("settings.json");
    let oauth_file = dir.join("oauth_creds.json");

    let settings_entry = read_creds_file(&settings_file);
    let oauth_entry = read_creds_file(&oauth_file);

    if settings_entry.is_none() && oauth_entry.is_none() {
        return None;
    }

    let now = now_unix_secs();
    let mut merged = match (&settings_entry, &oauth_entry) {
        (Some((st, s)), Some((ot, o))) => {
            let s_valid = s.api_key.is_some() && s.expire_time.is_none_or(|exp| now < exp);
            let o_valid = o.api_key.is_some() && o.expire_time.is_none_or(|exp| now < exp);
            let pick_oauth = (o_valid && !s_valid) || (o_valid == s_valid && ot > st);
            if pick_oauth {
                let mut m = o.clone();
                m.fill_missing_from(s);
                m
            } else {
                let mut m = s.clone();
                m.fill_missing_from(o);
                m
            }
        }
        (Some((_, s)), None) => s.clone(),
        (None, Some((_, o))) => o.clone(),
        (None, None) => IflowCredentials::default(),
    };

    if merged.bx_auth.is_none() {
        merged.bx_auth = merged.effective_bx_auth();
    }

    Some(DiscoveredIflow {
        settings_path: settings_entry.map(|_| settings_file),
        oauth_path: oauth_entry.map(|_| oauth_file),
        creds: merged,
    })
}

fn probe_local_iflow_in_dir(dir: Option<&Path>) -> IflowLocalProbe {
    let Some(dir) = dir else {
        return IflowLocalProbe {
            present: false,
            settings_path: None,
            oauth_path: None,
            has_api_key: false,
            has_bx_auth: false,
            expired: false,
            model_name: None,
            account_label: None,
            message: "无法定位本机用户目录，请检查 HOME/USERPROFILE 或手动粘贴 iFlow 凭证".into(),
        };
    };

    let Some(found) = discover_local_iflow_in_dir(dir) else {
        return IflowLocalProbe {
            present: false,
            settings_path: None,
            oauth_path: None,
            has_api_key: false,
            has_bx_auth: false,
            expired: false,
            model_name: None,
            account_label: None,
            message: "未检测到本机 iFlow CLI 配置（~/.iflow/settings.json 或 oauth_creds.json）"
                .into(),
        };
    };

    let has_api_key = found
        .creds
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_bx_auth = found.creds.effective_bx_auth().is_some();
    let expired = has_api_key
        && found
            .creds
            .expire_time
            .is_some_and(|exp| now_unix_secs() >= exp);
    let account_label = found.creds.account_label();
    let model_name = found.creds.model_name.clone();

    let message = if has_api_key && !expired {
        let who = account_label
            .as_deref()
            .map(|l| format!("（账号：{l}）"))
            .unwrap_or_default();
        format!("已检测到本机 iFlow CLI 登录态{who}，可一键同步接入")
    } else if has_bx_auth {
        "已检测到本机 iFlow BXAuth Cookie，可一键导入并自动换取 API Key".into()
    } else if has_api_key {
        "检测到本机 iFlow API Key，但已过期且缺少 BXAuth Cookie，请重新登录 iFlow CLI".into()
    } else {
        "检测到 ~/.iflow 配置文件，但未发现有效 apiKey 或 BXAuth，请先登录 iFlow CLI".into()
    };

    IflowLocalProbe {
        present: true,
        settings_path: found.settings_path.map(|p| p.display().to_string()),
        oauth_path: found.oauth_path.map(|p| p.display().to_string()),
        has_api_key,
        has_bx_auth,
        expired,
        model_name,
        account_label,
        message,
    }
}

/// 探测本机 `~/.iflow/settings.json` 与 `~/.iflow/oauth_creds.json`（支持 `AETHERHUB_IFLOW_HOME` 覆盖）。
pub fn probe_local_iflow() -> IflowLocalProbe {
    let dir = iflow_home_dir();
    probe_local_iflow_in_dir(dir.as_deref())
}

fn import_local_iflow_in_dir(
    db: &Db,
    secrets: &dyn SecretStore,
    dir: &Path,
) -> Result<KeyProvider> {
    let found = discover_local_iflow_in_dir(dir).ok_or_else(|| {
        AppError::invalid(
            "未检测到本机 iFlow CLI 凭证文件（~/.iflow/settings.json 或 oauth_creds.json）。",
        )
        .with_hint("请先安装并登录心流 iFlow CLI，或手动粘贴 apiKey / BXAuth Cookie。")
    })?;

    let has_api_key = found
        .creds
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_bx_auth = found.creds.effective_bx_auth().is_some();
    if !has_api_key && !has_bx_auth {
        return Err(AppError::invalid(
            "本机 ~/.iflow 配置文件中未包含有效 apiKey 或 BXAuth Cookie。",
        )
        .with_hint("请在终端重新执行 iFlow CLI 登录，再重试一键同步。"));
    }

    let base_url = effective_base_url(&found.creds, None);
    let stored = found.creds.to_stored_json();
    let identity = extract_account_identity(&stored);
    let suffix = found
        .creds
        .account_label()
        .or_else(|| identity.clone())
        .and_then(|s| short_identity_suffix(&s));

    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE_URL,
        &base_url,
        ApiFormat::Iflow,
        stored,
        DEFAULT_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

/// 从本机 `~/.iflow` 一键导入或更新心流 iFlow 号池账号。
pub fn import_local_iflow(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let dir = iflow_home_dir().ok_or_else(|| {
        AppError::invalid("无法定位本机用户目录，请检查 HOME / USERPROFILE 环境变量。")
    })?;
    import_local_iflow_in_dir(db, secrets, &dir)
}

fn try_resync_local_iflow(
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &IflowCredentials,
) -> bool {
    let Some(dir) = iflow_home_dir() else {
        return false;
    };
    let Some(found) = discover_local_iflow_in_dir(&dir) else {
        return false;
    };
    let has_local_auth = found
        .creds
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || found.creds.effective_bx_auth().is_some();
    if !has_local_auth {
        return false;
    }
    if found.creds.api_key == current.api_key && found.creds.bx_auth == current.bx_auth {
        return false;
    }
    let local_json = found.creds.to_stored_json();
    if !provider_matches_local_identity(secrets, provider, &local_json, extract_account_identity) {
        return false;
    }
    super::persist_provider_secret(secrets, &provider.id, &local_json).is_ok()
}

/// 心流 iFlow 号池保活入口：
/// - 具备 `BXAuth` 且 API Key 缺失/临期时自动换票并落库；
/// - 否则向 `{base_url}/models` 发送轻量只读心跳（拒绝 HTML/业务错误 200）；
/// - 遇 401/403 时优先通过 `BXAuth` 强制换票，仍失败且开启 `auto_resync_local` 时安全回补本机凭证。
pub async fn keepalive_iflow(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取 iFlow 凭证失败".into());
    };
    let raw_key = secret.expose().trim().to_string();
    let creds = IflowCredentials::parse(&raw_key);
    let scope = format!("iflow:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);

    if creds.needs_refresh_at(now_unix_secs(), margin_secs) {
        if creds.effective_bx_auth().is_some() {
            return match ensure_valid_api_key_inner(
                &http,
                &provider.id,
                &raw_key,
                Some(&provider.base_url),
                Some(secrets),
                margin_secs,
                false,
                None,
            )
            .await
            {
                Ok((_, true)) => super::PoolKeepaliveOutcome::Refreshed,
                Ok((_, false)) => super::PoolKeepaliveOutcome::NotDue,
                Err(err) => {
                    if auto_resync_local && try_resync_local_iflow(secrets, provider, &creds) {
                        super::PoolKeepaliveOutcome::ResyncedLocal
                    } else {
                        super::PoolKeepaliveOutcome::Skipped(err.message)
                    }
                }
            };
        }
        if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty())
            || creds.expire_time.is_some_and(|exp| now_unix_secs() >= exp)
        {
            if auto_resync_local && try_resync_local_iflow(secrets, provider, &creds) {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "iFlow「{}」API Key 已失效或为空，且缺少 BXAuth Cookie",
                provider.name
            ));
        }
    }

    let base_url = effective_base_url(&creds, Some(&provider.base_url));
    let url = key_providers::endpoint(&base_url, ApiFormat::Iflow, Endpoint::Models);
    let mut req = http
        .get(&url)
        .timeout(HEARTBEAT_TIMEOUT)
        .header("Accept", "application/json");
    for (k, v) in request_headers(&creds, &scope) {
        req = req.header(k, v);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = resp.text().await.unwrap_or_default();

            if (200..300).contains(&status) {
                if let Err(reason) = check_keepalive_2xx_response(&content_type, &body) {
                    return super::PoolKeepaliveOutcome::Skipped(format!(
                        "iFlow「{}」保活接口返回异常 2xx 响应：{reason}",
                        provider.name
                    ));
                }
                return super::PoolKeepaliveOutcome::HeartbeatOk;
            }

            if matches!(status, 401 | 403) {
                if let Some(old_key) = creds.api_key.as_deref() {
                    if creds.effective_bx_auth().is_some()
                        && force_refresh_on_401(
                            &http,
                            &provider.id,
                            &raw_key,
                            Some(&provider.base_url),
                            Some(secrets),
                            old_key,
                        )
                        .await
                        .is_ok()
                    {
                        return super::PoolKeepaliveOutcome::Refreshed;
                    }
                }
                if auto_resync_local && try_resync_local_iflow(secrets, provider, &creds) {
                    return super::PoolKeepaliveOutcome::ResyncedLocal;
                }
            }

            super::PoolKeepaliveOutcome::Skipped(format!(
                "iFlow「{}」保活接口返回 HTTP {status}",
                provider.name
            ))
        }
        Err(err) => super::PoolKeepaliveOutcome::Skipped(format!("iFlow 保活请求网络失败：{err}")),
    }
}

fn count_models_from_json(v: &Value) -> Option<usize> {
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("list").and_then(Value::as_array))
                .or_else(|| d.get("models").and_then(Value::as_array))
        })
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.as_array())?;
    Some(arr.len())
}

fn format_expiry_utc(expire_secs: i64) -> Option<String> {
    let dt = OffsetDateTime::from_unix_timestamp(expire_secs).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute()
    ))
}

/// 查询心流 iFlow 连通状态、可用模型数与 Key 有效期摘要（遇 401 时若带 `BXAuth` 自动换票重试一次）。
pub async fn fetch_usage_summary(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
) -> Result<String> {
    let scope = format!("iflow:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let mut active_key = ensure_valid_api_key(
        &http,
        &provider.id,
        raw_key,
        Some(&provider.base_url),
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
        let mut creds = load_latest_creds(&provider.id, raw_key, Some(secrets));
        creds.api_key = Some(active_key.clone());
        let base_url = effective_base_url(&creds, Some(&provider.base_url));
        let url = key_providers::endpoint(&base_url, ApiFormat::Iflow, Endpoint::Models);

        let mut req = http
            .get(&url)
            .timeout(HEARTBEAT_TIMEOUT)
            .header("Accept", "application/json");
        for (k, v) in request_headers(&creds, &scope) {
            req = req.header(k, v);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 iFlow 状态失败：{e}")))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await.unwrap_or_default();

        if status == 401 && attempt == 0 && creds.effective_bx_auth().is_some() {
            if let Ok(refreshed) = force_refresh_on_401(
                &http,
                &provider.id,
                raw_key,
                Some(&provider.base_url),
                Some(secrets),
                &active_key,
            )
            .await
            {
                active_key = refreshed;
                continue;
            }
        }

        if matches!(status, 401 | 403) {
            return Err(AppError::unauthorized(format!(
                "iFlow「{}」鉴权失败（HTTP {status}）",
                provider.name
            )));
        }
        if !(200..300).contains(&status) {
            return Err(AppError::upstream(format!(
                "iFlow 状态接口返回 HTTP {status}"
            )));
        }
        if let Err(reason) = check_keepalive_2xx_response(&content_type, &body) {
            return Err(AppError::upstream(format!(
                "iFlow 状态接口返回异常响应：{reason}"
            )));
        }

        let mut parts = Vec::new();
        if let Ok(v) = serde_json::from_str::<Value>(body.trim()) {
            if let Some(count) = count_models_from_json(&v) {
                parts.push(format!("可用模型 {count} 个"));
            }
        }
        let latest = load_latest_creds(&provider.id, raw_key, Some(secrets));
        if let Some(exp_str) = latest.expire_time.and_then(format_expiry_utc) {
            parts.push(format!("Key 有效期至 {exp_str}"));
        }
        if let Some(label) = latest.account_label() {
            parts.push(format!("账号 {label}"));
        }

        return Ok(if parts.is_empty() {
            "iFlow 状态正常".to_string()
        } else {
            format!("iFlow 状态正常（{}）", parts.join("｜"))
        });
    }

    Err(AppError::unauthorized(format!(
        "iFlow「{}」鉴权失败，请重新同步或更新 BXAuth Cookie",
        provider.name
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::key_providers::AuthField;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parses_settings_oauth_cookie_netscape_and_plain_key() {
        let settings = IflowCredentials::parse(
            r#"{
                "apiKey": "sk_test_123",
                "searchApiKey": "sk_test_search",
                "baseUrl": "https://apis.iflow.cn/v1/",
                "modelName": "Qwen3-Coder",
                "selectedAuthType": "oauth-iflow"
            }"#,
        );
        assert_eq!(settings.api_key.as_deref(), Some("sk_test_123"));
        assert_eq!(settings.search_api_key.as_deref(), Some("sk_test_search"));
        assert_eq!(
            settings.base_url.as_deref(),
            Some("https://apis.iflow.cn/v1")
        );
        assert_eq!(settings.model_name.as_deref(), Some("Qwen3-Coder"));
        assert_eq!(settings.selected_auth_type.as_deref(), Some("oauth-iflow"));

        let oauth = IflowCredentials::parse(
            r#"{
                "access_token": "Bearer tok_test_1",
                "bxAuth": "bxauth_test_1",
                "expireTime": 1900000000000,
                "email": "alice@example.com",
                "user_name": "alice"
            }"#,
        );
        assert_eq!(oauth.api_key.as_deref(), Some("tok_test_1"));
        assert_eq!(oauth.bx_auth.as_deref(), Some("bxauth_test_1"));
        assert_eq!(oauth.expire_time, Some(1_900_000_000));
        assert_eq!(oauth.email.as_deref(), Some("alice@example.com"));
        assert_eq!(oauth.user_name.as_deref(), Some("alice"));

        let from_cookie = IflowCredentials::parse("Cookie: foo=bar; BXAuth=bxauth_test_2; baz=1");
        assert_eq!(from_cookie.bx_auth.as_deref(), Some("bxauth_test_2"));
        assert_eq!(from_cookie.api_key, None);

        let netscape = "\
# Netscape HTTP Cookie File
#HttpOnly_.iflow.cn\tTRUE\t/\tTRUE\t1900000000\tBXAuth\tbxauth_test_3
.iflow.cn\tTRUE\t/\tFALSE\t1900000000\tlang\tzh
";
        let from_netscape = IflowCredentials::parse(netscape);
        assert_eq!(from_netscape.bx_auth.as_deref(), Some("bxauth_test_3"));
        assert_eq!(
            from_netscape.cookie.as_deref(),
            Some("BXAuth=bxauth_test_3; lang=zh")
        );

        let plain = IflowCredentials::parse("Bearer sk_test_plain");
        assert_eq!(plain.api_key.as_deref(), Some("sk_test_plain"));
        assert_eq!(plain.bx_auth, None);

        // 畸形 JSON、缺 BXAuth 的 Cookie 头与 Netscape 行不得回退为明文 API Key。
        let malformed = IflowCredentials::parse("{not valid json");
        assert_eq!(malformed.api_key, None);
        let no_bx_cookie = IflowCredentials::parse("Cookie: foo=bar; lang=zh");
        assert_eq!(no_bx_cookie.api_key, None);
        let no_bx_netscape =
            IflowCredentials::parse(".iflow.cn\tTRUE\t/\tFALSE\t1900000000\tlang\tzh");
        assert_eq!(no_bx_netscape.api_key, None);

        // Windows UTF-8 BOM 与全小写 bxauth 字段
        let bom_json = IflowCredentials::parse("\u{feff}{\"bxauth\":\"bxauth_test_bom\"}");
        assert_eq!(bom_json.bx_auth.as_deref(), Some("bxauth_test_bom"));
    }

    #[test]
    fn request_headers_isolate_session_id_per_account() {
        let creds = IflowCredentials::parse("sk_test_123");
        let h1 = request_headers(&creds, "iflow:acc-1");
        let h2 = request_headers(&creds, "iflow:acc-2");
        let h1_again = request_headers(&creds, "iflow:acc-1");

        fn find<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
        assert_eq!(find(&h1, "User-Agent"), Some("iFlow-Cli"));
        assert_eq!(find(&h1, "Authorization"), Some("Bearer sk_test_123"));

        let s1 = find(&h1, "session-id").expect("session-id");
        let s2 = find(&h2, "session-id").expect("session-id");
        assert!(Uuid::parse_str(s1).is_ok());
        assert_eq!(s1, find(&h1_again, "session-id").expect("session-id"));
        assert_ne!(s1, s2);
    }

    #[test]
    fn exchange_url_guards_ssrf_and_allows_loopback_mock() {
        assert_eq!(
            exchange_url_for_base_url(None),
            "https://platform.iflow.cn/api/openapi/apikey"
        );
        assert_eq!(
            exchange_url_for_base_url(Some("https://evil.example.com/v1")),
            "https://platform.iflow.cn/api/openapi/apikey"
        );
        assert_eq!(
            exchange_url_for_base_url(Some("http://127.0.0.1:18080/v1")),
            "http://127.0.0.1:18080/api/openapi/apikey"
        );
        assert_eq!(
            exchange_url_for_base_url(Some("http://[::1]:18081/v1")),
            "http://[::1]:18081/api/openapi/apikey"
        );
    }

    #[tokio::test]
    async fn bxauth_exchange_supports_post_fallback_and_persists_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");

        let server = tokio::spawn(async move {
            let mut seen_methods = Vec::new();
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                seen_methods.push(first_line.to_string());
                assert!(req.contains("BXAuth=bxauth_test_1"));
                let resp = if step == 0 {
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let body =
                        r#"{"code":200,"data":{"apiKey":"sk_test_new","expireTime":2000000000}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: BXAuth=bxauth_test_rot; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            seen_methods
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let saved = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: "iFlow-test".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: base_url.clone(),
                api_format: ApiFormat::Iflow,
                auth_field: AuthField::AuthToken,
                api_key: Some(r#"{"bx_auth":"bxauth_test_1","email":"u@example.com"}"#.into()),
                models: vec!["Qwen3-Coder".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let http = crate::outbound::http_client_for_account(&format!("iflow:{}", saved.id));
        let key = ensure_valid_api_key(
            &http,
            &saved.id,
            r#"{"bx_auth":"bxauth_test_1"}"#,
            Some(&base_url),
            Some(&secrets),
        )
        .await
        .unwrap();
        assert_eq!(key, "sk_test_new");

        let persisted = key_providers::load_key(&secrets, &saved.id).unwrap();
        let parsed = IflowCredentials::parse(persisted.expose());
        assert_eq!(parsed.api_key.as_deref(), Some("sk_test_new"));
        assert_eq!(parsed.bx_auth.as_deref(), Some("bxauth_test_rot"));
        assert_eq!(parsed.expire_time, Some(2_000_000_000));
        assert_eq!(parsed.email.as_deref(), Some("u@example.com"));

        let methods = server.await.unwrap();
        assert!(methods[0].starts_with("GET /api/openapi/apikey"));
        assert!(methods[1].starts_with("POST /api/openapi/apikey"));
    }

    #[tokio::test]
    async fn keepalive_rejects_html_200_and_usage_summary_retries_on_401() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");

        let server = tokio::spawn(async move {
            for step in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = match step {
                    0 => {
                        let body = "<!doctype html><html>login</html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    1 => {
                        assert!(req.contains("GET /v1/models"));
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    }
                    2 => {
                        assert!(req.contains("GET /api/openapi/apikey"));
                        let body = r#"{"success":true,"data":{"apiKey":"sk_test_refreshed","expireTime":2000000000}}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => {
                        assert!(
                            req.contains("Authorization: Bearer sk_test_refreshed")
                                || req.contains("authorization: Bearer sk_test_refreshed")
                        );
                        let body = r#"{"data":[{"id":"Qwen3-Coder"},{"id":"kimi-k2"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let html_provider = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: "iFlow-html".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: base_url.clone(),
                api_format: ApiFormat::Iflow,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk_test_123".into()),
                models: vec!["Qwen3-Coder".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let outcome = keepalive_iflow(&db, &secrets, &html_provider, 300, false).await;
        assert!(matches!(
            outcome,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        let raw =
            r#"{"api_key":"sk_test_stale","bx_auth":"bxauth_test_1","expire_time":2000000000}"#;
        let retry_provider = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: "iFlow-usage".into(),
                website: Some(WEBSITE_URL.into()),
                base_url,
                api_format: ApiFormat::Iflow,
                auth_field: AuthField::AuthToken,
                api_key: Some(raw.into()),
                models: vec!["Qwen3-Coder".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let summary = fetch_usage_summary(&db, &secrets, &retry_provider, raw)
            .await
            .unwrap();
        assert!(summary.contains("可用模型 2 个"));
        server.await.unwrap();
    }

    #[test]
    fn parse_exchange_body_distinguishes_auth_from_transient_and_rate_limit() {
        assert!(matches!(
            parse_exchange_body(200, "text/html", "<html>login</html>"),
            ExchangeParseOutcome::AuthFailed(_)
        ));
        assert!(matches!(
            parse_exchange_body(502, "text/html", "<html>bad gateway</html>"),
            ExchangeParseOutcome::TransientError { status: 502, .. }
        ));
        assert!(matches!(
            parse_exchange_body(429, "text/html", "<html>rate limited</html>"),
            ExchangeParseOutcome::RateLimited(_)
        ));
        assert!(matches!(
            parse_exchange_body(
                200,
                "application/json",
                r#"{"success":false,"code":429,"msg":"busy"}"#
            ),
            ExchangeParseOutcome::RateLimited(_)
        ));
        assert!(matches!(
            parse_exchange_body(
                200,
                "application/json",
                r#"{"success":false,"code":503,"msg":"down"}"#
            ),
            ExchangeParseOutcome::TransientError { status: 503, .. }
        ));
        assert!(matches!(
            parse_exchange_body(
                200,
                "application/json",
                r#"{"success":false,"code":405,"msg":"use post"}"#
            ),
            ExchangeParseOutcome::MethodNotAllowed(_)
        ));
        assert!(matches!(
            parse_exchange_body(
                200,
                "application/json",
                r#"{"success":false,"code":401,"msg":"expired"}"#
            ),
            ExchangeParseOutcome::AuthFailed(_)
        ));
        assert!(matches!(
            parse_exchange_body(
                200,
                "application/json",
                r#"{"success":false,"msg":"temporary error"}"#
            ),
            ExchangeParseOutcome::TransientError { status: 502, .. }
        ));
    }

    #[test]
    fn probe_and_import_respect_iflow_home_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"apiKey":"sk_test_123","modelName":"Qwen3-Coder","baseUrl":"https://apis.iflow.cn/v1"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("oauth_creds.json"),
            r#"{"bx_auth":"bxauth_test_1","email":"dev@example.com"}"#,
        )
        .unwrap();

        let prev = std::env::var_os(IFLOW_HOME_ENV);
        std::env::set_var(IFLOW_HOME_ENV, dir.path());

        let probe = probe_local_iflow();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let imported = import_local_iflow(&db, &secrets);

        if let Some(old) = prev {
            std::env::set_var(IFLOW_HOME_ENV, old);
        } else {
            std::env::remove_var(IFLOW_HOME_ENV);
        }

        assert!(probe.present);
        assert!(probe.has_api_key);
        assert!(probe.has_bx_auth);
        assert_eq!(probe.account_label.as_deref(), Some("dev@example.com"));
        let saved = imported.unwrap();
        assert_eq!(saved.api_format, ApiFormat::Iflow);
        assert_eq!(saved.name, LOCAL_PROVIDER_NAME);
        let stored = key_providers::load_key(&secrets, &saved.id).unwrap();
        let creds = IflowCredentials::parse(stored.expose());
        assert_eq!(creds.api_key.as_deref(), Some("sk_test_123"));
        assert_eq!(creds.bx_auth.as_deref(), Some("bxauth_test_1"));
    }
}
