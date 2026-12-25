//! OpenCode Zen（`opencode-zen`）内置号池引擎。
//!
//! 协议与安全要点：
//! - 官方 OpenAI 兼容端点：`https://opencode.ai/zen/v1`；
//! - 支持零成本公共免费池（`api_key = "public"`，`FREE_MODELS`）与个人 `oc_sk_...` API Key；
//! - 兼容 `~/.local/share/opencode/auth.json`（`{"opencode":{"type":"api","key":"..."}}` 或
//!   `{"providers":{"opencode":{"apiKey":"..."}}}`）、通用 JSON 与裸 Key / `"public"`；
//! - 本机一键探测/收割兼容 `$XDG_DATA_HOME/opencode/auth.json`、`~/.local/share/opencode/auth.json`
//!   与 `%LOCALAPPDATA%\opencode\auth.json`（支持 `AETHERHUB_OPENCODE_DATA_DIR` 覆盖），
//!   并跳过任何 `nx-` / `nxk-` 灵枢网关令牌，绝不自收割；
//! - 统一附带 `User-Agent: opencode/1.0` 与 `HTTP-Referer: https://opencode.ai`。

use super::common::{
    sha256_hex, short_identity_suffix, strip_bearer, upsert_local_pool_provider_with_identity,
    user_home_dir,
};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{
    self, ApiFormat, AuthField, Endpoint, KeyProvider, KeyProviderInput,
};
use aetherhub_store::{Db, SecretStore};
use serde::Serialize;
use serde_json::Value;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://opencode.ai/zen/v1";
pub const WEBSITE_URL: &str = "https://opencode.ai/zen";
pub const PUBLIC_FREE_KEY: &str = "public";
pub const LOCAL_PROVIDER_NAME: &str = "OpenCode Zen";
pub const FREE_PROVIDER_NAME: &str = "OpenCode Zen (Free)";
pub const OPENCODE_USER_AGENT: &str = "opencode/1.0";
pub const OPENCODE_REFERER: &str = "https://opencode.ai";

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);
const OPENCODE_DATA_DIR_ENV: &str = "AETHERHUB_OPENCODE_DATA_DIR";

pub const FREE_MODELS: &[&str] = &[
    "deepseek-v4-flash-free",
    "minimax-m2.5-free",
    "glm-5.3-flash-free",
    "qwen3.8-coder-free",
];

pub const DEFAULT_MODELS: &[&str] = &[
    "deepseek-v4-flash-free",
    "minimax-m2.5-free",
    "glm-5.3-flash-free",
    "qwen3.8-coder-free",
    "claude-sonnet-4-6",
    "gpt-5.4",
    "gemini-2.5-pro",
];

/// 与其它内置号池模块命名保持一致的别名。
pub const SEED_MODELS: &[&str] = DEFAULT_MODELS;

/// OpenCode Zen 凭证（兼容 `auth.json`、通用 JSON、裸 `oc_sk_...` Key 与 `"public"`）。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OpencodeZenCredentials {
    pub api_key: Option<String>,
    pub email: Option<String>,
    pub label: Option<String>,
}

impl fmt::Debug for OpencodeZenCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpencodeZenCredentials")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("email", &self.email)
            .field("label", &self.label)
            .finish()
    }
}

impl OpencodeZenCredentials {
    /// 解析 OpenCode Zen 凭证：
    /// 1. `~/.local/share/opencode/auth.json`（`{"opencode": {"type": "api", "key": "..."}}`
    ///    或 `{"providers": {"opencode": {"apiKey": "..."}}}`）；
    /// 2. 通用 JSON（`apiKey` / `api_key` / `key` / `token`、`email`、`label`）；
    /// 3. 裸 `oc_sk_...` Key 或 `"public"`。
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
            return Self::default();
        }

        if trimmed.starts_with('[')
            || trimmed.contains(['\r', '\n', '\t', '='])
            || trimmed.to_ascii_lowercase().starts_with("cookie:")
        {
            return Self::default();
        }

        let token = strip_bearer(trimmed);
        let api_key = clean_key(&token).map(normalize_public_key);
        Self {
            api_key,
            ..Self::default()
        }
    }

    fn from_json_value(root: &Value) -> Self {
        let providers_opencode = root
            .get("providers")
            .and_then(|p| {
                p.get("opencode")
                    .or_else(|| p.get("opencode-zen"))
                    .or_else(|| p.get("zen"))
            })
            .filter(|v| v.is_object());
        let direct_opencode = root
            .get("opencode")
            .or_else(|| root.get("opencode-zen"))
            .or_else(|| root.get("zen"))
            .filter(|v| v.is_object());
        let scope = direct_opencode.or(providers_opencode).unwrap_or(root);

        let nested_key_type = scope
            .get("type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        let allow_scope_key = nested_key_type.as_deref() != Some("oauth");

        let api_key = if allow_scope_key {
            extract_str_any(scope, root, &["apiKey", "api_key", "key", "token"])
                .map(|s| strip_bearer(&s))
                .and_then(|s| clean_key(&s))
                .map(normalize_public_key)
        } else {
            None
        };

        let email = extract_str_any(scope, root, &["email"]);
        let label = extract_str_any(scope, root, &["label", "name"]);

        Self {
            api_key,
            email,
            label,
        }
    }

    /// 计算 SSRF 安全的 `base_url`：允许本地回环 HTTP Mock，其余严格限制为 `https://opencode.ai/zen/v1`。
    pub fn effective_base_url(&self, provider_base_url: Option<&str>) -> String {
        if let Some(raw_provider) = provider_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(loopback) = sanitize_loopback_http(raw_provider) {
                return loopback;
            }
            if sanitize_official_zen_url(raw_provider).is_some() {
                return DEFAULT_BASE_URL.to_string();
            }
        }
        DEFAULT_BASE_URL.to_string()
    }

    pub fn is_public_free(&self) -> bool {
        self.api_key.as_deref().is_some_and(is_public_free_key)
    }

    pub fn account_label(&self) -> Option<String> {
        self.email
            .as_deref()
            .or(self.label.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// 序列化为可写入 `SecretStore` 的规范凭证载荷（纯公共免费池直接存 `"public"`）。
    pub fn to_stored_secret(&self) -> String {
        if self.is_public_free() && self.email.is_none() && self.label.is_none() {
            return PUBLIC_FREE_KEY.to_string();
        }
        let mut obj = serde_json::Map::new();
        if let Some(v) = self.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("api_key".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.email.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("email".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.label.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("label".into(), Value::String(v.to_string()));
        }
        Value::Object(obj).to_string()
    }
}

/// 自由函数形式，与 `iflow` / `qwen_code` 模块调用契约保持一致。
pub fn effective_base_url(
    creds: &OpencodeZenCredentials,
    provider_base_url: Option<&str>,
) -> String {
    creds.effective_base_url(provider_base_url)
}

/// 判断是否为 OpenCode Zen 公共免费池 Key（`"public"`）。
pub fn is_public_free_key(raw: &str) -> bool {
    raw.trim().eq_ignore_ascii_case(PUBLIC_FREE_KEY)
}

/// 判断是否为灵枢网关自身签发的令牌（`nx-` / `nxk-`），用于防止本机收割时自吞。
pub fn is_aetherhub_gateway_token(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("nx-") || lower.starts_with("nxk-")
}

/// 构造发往 OpenCode Zen 上游的请求头。
pub fn request_headers(creds: &OpencodeZenCredentials, scope_key: &str) -> Vec<(String, String)> {
    let _ = scope_key;
    let mut headers = vec![
        ("User-Agent".to_string(), OPENCODE_USER_AGENT.to_string()),
        ("HTTP-Referer".to_string(), OPENCODE_REFERER.to_string()),
    ];
    if let Some(key) = creds
        .api_key
        .as_deref()
        .and_then(|s| clean_key(&strip_bearer(s)))
    {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
    }
    headers
}

/// 提取稳定账号身份（优先 `email` / `label`，否则对 `api_key` 做 SHA-256 摘要）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = OpencodeZenCredentials::parse(secret_payload);
    creds.account_label().or_else(|| {
        creds.api_key.as_deref().map(|k| {
            let norm = if is_public_free_key(k) {
                PUBLIC_FREE_KEY
            } else {
                k.trim()
            };
            let digest = sha256_hex(norm.as_bytes());
            format!("opencode-key:{}", &digest[..16])
        })
    })
}

fn normalize_public_key(key: String) -> String {
    if is_public_free_key(&key) {
        PUBLIC_FREE_KEY.to_string()
    } else {
        key
    }
}

fn clean_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || !trimmed.is_ascii()
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn extract_str_any(scope: &Value, root: &Value, keys: &[&str]) -> Option<String> {
    for src in [scope, root] {
        for &key in keys {
            if let Some(s) = src
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn sanitize_loopback_http(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let port = parsed.port()?;
    if !is_loopback {
        return None;
    }
    let path = parsed.path().trim_end_matches('/');
    Some(format!("http://{host}:{port}{path}"))
}

fn sanitize_official_zen_url(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.port().is_some_and(|p| p != 443)
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    if host == "opencode.ai" && (path == "/zen" || path.starts_with("/zen/")) {
        Some(DEFAULT_BASE_URL)
    } else {
        None
    }
}

// ---------- 响应校验 ----------

fn is_html_or_waf(content_type: &str, body: &str) -> bool {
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
    head.starts_with("<!doctype")
        || head.starts_with("<html")
        || head.starts_with("<script")
        || head.starts_with("<head")
        || head.starts_with("<!--")
}

fn parse_model_count_strict(content_type: &str, body: &str) -> std::result::Result<usize, String> {
    if is_html_or_waf(content_type, body) {
        return Err("返回 HTML 或 WAF 拦截页面".into());
    }
    let trimmed = body.trim_start().trim_start_matches('\u{feff}').trim();
    let v: Value =
        serde_json::from_str(trimmed).map_err(|_| "响应不是合法 JSON 模型列表".to_string())?;
    if v.is_object() {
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
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("list").and_then(Value::as_array))
                .or_else(|| d.get("models").and_then(Value::as_array))
        })
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.as_array())
        .ok_or_else(|| "JSON 响应缺少有效模型列表数组".to_string())?;
    if arr.is_empty() {
        return Err("JSON 响应返回空模型列表".to_string());
    }
    Ok(arr.len())
}

// ---------- 一键启用免费公共池 ----------

/// 一键创建或重新启用零成本「OpenCode Zen (Free)」公共免费池（`api_key = "public"` 与 `FREE_MODELS`）。
pub fn enable_public_free_pool(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let existing = key_providers::list(db)
        .unwrap_or_default()
        .into_iter()
        .find(|p| {
            p.api_format == ApiFormat::OpencodeZen
                && p.name.eq_ignore_ascii_case(FREE_PROVIDER_NAME)
        });

    let mut models: Vec<String> = existing
        .as_ref()
        .map(|p| p.models.clone())
        .unwrap_or_default();
    for m in FREE_MODELS {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: existing.as_ref().map(|p| p.id.clone()),
        name: FREE_PROVIDER_NAME.to_string(),
        website: Some(WEBSITE_URL.to_string()),
        base_url: DEFAULT_BASE_URL.to_string(),
        api_format: ApiFormat::OpencodeZen,
        auth_field: AuthField::AuthToken,
        api_key: Some(PUBLIC_FREE_KEY.to_string()),
        models,
        enabled: Some(true),
    };
    key_providers::save(db, secrets, input)
}

/// 兼容共享契约命名的入口，委托至 [`enable_public_free_pool`]。
pub fn import_opencode_zen_public_free(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    enable_public_free_pool(db, secrets)
}

// ---------- 跨平台本机探测与一键导入 ----------

/// 本机 OpenCode Zen 凭证探测结果（只读，不含明文 Key）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpencodeZenLocalProbe {
    pub present: bool,
    pub auth_path: Option<String>,
    pub has_api_key: bool,
    pub is_public_free: bool,
    pub skipped_self_token: bool,
    pub account_label: Option<String>,
    pub message: String,
}

fn push_unique_path(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !out.iter().any(|p| p == &candidate) {
        out.push(candidate);
    }
}

fn opencode_auth_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(override_dir) = std::env::var_os(OPENCODE_DATA_DIR_ENV) {
        let s = override_dir.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            let root = PathBuf::from(trimmed);
            push_unique_path(&mut out, root.join("auth.json"));
            push_unique_path(&mut out, root.join("opencode").join("auth.json"));
            return out;
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let s = xdg.to_string_lossy();
        if !s.trim().is_empty() {
            push_unique_path(
                &mut out,
                PathBuf::from(s.trim()).join("opencode").join("auth.json"),
            );
        }
    }
    if let Some(home) = user_home_dir() {
        push_unique_path(
            &mut out,
            home.join(".local")
                .join("share")
                .join("opencode")
                .join("auth.json"),
        );
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let s = local_app_data.to_string_lossy();
        if !s.trim().is_empty() {
            push_unique_path(
                &mut out,
                PathBuf::from(s.trim()).join("opencode").join("auth.json"),
            );
        }
    }
    out
}

struct DiscoveredOpencode {
    auth_path: PathBuf,
    creds: OpencodeZenCredentials,
}

enum ScanOutcome {
    Found(DiscoveredOpencode),
    SkippedSelfToken(PathBuf),
    NotFound,
}

fn scan_opencode_candidates(candidates: &[PathBuf]) -> ScanOutcome {
    let mut skipped_self_path: Option<PathBuf> = None;
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let creds = OpencodeZenCredentials::parse(&raw);
        let Some(key) = creds.api_key.as_deref() else {
            continue;
        };
        // 绝不收割灵枢网关自身签发的 `nx-` / `nxk-` 令牌。
        if is_aetherhub_gateway_token(key) {
            if skipped_self_path.is_none() {
                skipped_self_path = Some(path.clone());
            }
            continue;
        }
        return ScanOutcome::Found(DiscoveredOpencode {
            auth_path: path.clone(),
            creds,
        });
    }
    match skipped_self_path {
        Some(path) => ScanOutcome::SkippedSelfToken(path),
        None => ScanOutcome::NotFound,
    }
}

/// 探测本机 OpenCode Zen `auth.json`（跳过 `nx-` / `nxk-` 灵枢网关令牌）。
pub fn probe_local_opencode_zen() -> OpencodeZenLocalProbe {
    let candidates = opencode_auth_candidates();
    match scan_opencode_candidates(&candidates) {
        ScanOutcome::Found(found) => {
            let is_public_free = found.creds.is_public_free();
            let account_label = found.creds.account_label();
            let message = if is_public_free {
                "已检测到本机 OpenCode Zen 公共免费配置，可一键启用免费公共池".into()
            } else {
                let who = account_label
                    .as_deref()
                    .map(|l| format!("（{l}）"))
                    .unwrap_or_default();
                format!("已检测到本机 OpenCode Zen API Key{who}，可一键导入")
            };
            OpencodeZenLocalProbe {
                present: true,
                auth_path: Some(found.auth_path.display().to_string()),
                has_api_key: true,
                is_public_free,
                skipped_self_token: false,
                account_label,
                message,
            }
        }
        ScanOutcome::SkippedSelfToken(path) => OpencodeZenLocalProbe {
            present: true,
            auth_path: Some(path.display().to_string()),
            has_api_key: false,
            is_public_free: false,
            skipped_self_token: true,
            account_label: None,
            message: "检测到 OpenCode auth.json 中为灵枢网关令牌（nx-/nxk-），已跳过以防自收割；可直接启用免费公共池或填入个人 Key".into(),
        },
        ScanOutcome::NotFound => OpencodeZenLocalProbe {
            present: false,
            auth_path: None,
            has_api_key: false,
            is_public_free: false,
            skipped_self_token: false,
            account_label: None,
            message: "未检测到本机 OpenCode Zen 登录态（auth.json），可直接点击一键启用免费公共池".into(),
        },
    }
}

/// 从本机 `auth.json` 一键导入 OpenCode Zen 账号（跳过 `nx-` / `nxk-` 网关令牌）。
pub fn import_local_opencode_zen(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let candidates = opencode_auth_candidates();
    let found = match scan_opencode_candidates(&candidates) {
        ScanOutcome::Found(found) => found,
        ScanOutcome::SkippedSelfToken(_) => {
            return Err(AppError::invalid(
                "本机 OpenCode auth.json 仅包含灵枢网关自身令牌（nx-/nxk-），已拒绝自收割。",
            )
            .with_hint("请使用「启用免费公共池」，或手动粘贴 OpenCode Zen 官方 API Key。"));
        }
        ScanOutcome::NotFound => {
            return Err(
                AppError::invalid("未检测到本机 OpenCode Zen 凭证文件（auth.json）。")
                    .with_hint("请先登录 OpenCode，或直接一键启用零成本免费公共池。"),
            );
        }
    };

    if found.creds.is_public_free() && found.creds.account_label().is_none() {
        return enable_public_free_pool(db, secrets);
    }

    let stored = found.creds.to_stored_secret();
    let identity = extract_account_identity(&stored);
    let suffix = found
        .creds
        .account_label()
        .and_then(|s| short_identity_suffix(&s))
        .or_else(|| {
            found.creds.api_key.as_deref().and_then(|k| {
                let len = k.chars().count();
                (len >= 4).then(|| k.chars().skip(len - 4).collect())
            })
        });

    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE_URL,
        DEFAULT_BASE_URL,
        ApiFormat::OpencodeZen,
        stored,
        DEFAULT_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

fn try_resync_local_opencode_zen(
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &OpencodeZenCredentials,
) -> bool {
    if current.is_public_free() {
        return false;
    }
    let candidates = opencode_auth_candidates();
    let ScanOutcome::Found(found) = scan_opencode_candidates(&candidates) else {
        return false;
    };
    if found.creds.is_public_free() || found.creds.api_key == current.api_key {
        return false;
    }
    match (current.account_label(), found.creds.account_label()) {
        (Some(cur_label), Some(found_label)) => {
            if !cur_label.eq_ignore_ascii_case(&found_label) {
                return false;
            }
        }
        (Some(_), None) => return false,
        (None, Some(_)) | (None, None) => {
            if !provider.name.starts_with(LOCAL_PROVIDER_NAME) {
                return false;
            }
        }
    }
    super::persist_provider_secret(secrets, &provider.id, &found.creds.to_stored_secret()).is_ok()
}

fn load_latest_creds(
    provider_id: &str,
    raw_key: &str,
    secrets: Option<&dyn SecretStore>,
) -> OpencodeZenCredentials {
    let from_store = secrets
        .filter(|_| !provider_id.trim().is_empty())
        .and_then(|s| key_providers::load_key(s, provider_id).ok())
        .map(|s| s.expose().trim().to_string())
        .filter(|s| !s.is_empty());
    let chosen = from_store.as_deref().unwrap_or(raw_key);
    OpencodeZenCredentials::parse(chosen)
}

/// OpenCode Zen 号池保活探针：请求 `{effective_base_url}/models` 并校验合法 JSON 模型列表。
pub async fn keepalive_opencode_zen(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    _margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取 OpenCode Zen 凭证失败".into());
    };
    let creds = OpencodeZenCredentials::parse(secret.expose());
    if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
        if auto_resync_local && try_resync_local_opencode_zen(secrets, provider, &creds) {
            return super::PoolKeepaliveOutcome::ResyncedLocal;
        }
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "OpenCode Zen「{}」缺少有效 API Key",
            provider.name
        ));
    }

    let scope = format!("opencode-zen:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let base_url = creds.effective_base_url(Some(&provider.base_url));
    let url = key_providers::endpoint(&base_url, ApiFormat::OpencodeZen, Endpoint::Models);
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
                return match parse_model_count_strict(&content_type, &body) {
                    Ok(_) => super::PoolKeepaliveOutcome::HeartbeatOk,
                    Err(reason) => super::PoolKeepaliveOutcome::Skipped(format!(
                        "OpenCode Zen「{}」保活接口返回异常 2xx 响应：{reason}",
                        provider.name
                    )),
                };
            }

            if matches!(status, 401 | 403)
                && auto_resync_local
                && try_resync_local_opencode_zen(secrets, provider, &creds)
            {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }

            super::PoolKeepaliveOutcome::Skipped(format!(
                "OpenCode Zen「{}」保活接口返回 HTTP {status}",
                provider.name
            ))
        }
        Err(err) => {
            super::PoolKeepaliveOutcome::Skipped(format!("OpenCode Zen 保活请求网络失败：{err}"))
        }
    }
}

/// 探测 OpenCode Zen 连通状态与可用模型数（拒绝 HTML/WAF 假 200）。
pub async fn fetch_usage_summary(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
) -> Result<String> {
    let creds = load_latest_creds(&provider.id, raw_key, Some(secrets));
    if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
        return Err(AppError::unauthorized(format!(
            "OpenCode Zen「{}」缺少有效 API Key",
            provider.name
        )));
    }

    let scope = format!("opencode-zen:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let base_url = creds.effective_base_url(Some(&provider.base_url));
    let url = key_providers::endpoint(&base_url, ApiFormat::OpencodeZen, Endpoint::Models);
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
        .map_err(|e| AppError::network(format!("查询 OpenCode Zen 状态失败：{e}")))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap_or_default();

    if matches!(status, 401 | 403) {
        return Err(AppError::unauthorized(format!(
            "OpenCode Zen「{}」鉴权失败（HTTP {status}）",
            provider.name
        )));
    }
    if !(200..300).contains(&status) {
        return Err(AppError::upstream(format!(
            "OpenCode Zen 状态接口返回 HTTP {status}"
        )));
    }

    let count = parse_model_count_strict(&content_type, &body).map_err(|reason| {
        AppError::upstream(format!("OpenCode Zen 状态接口返回异常响应：{reason}"))
    })?;

    let mut parts = Vec::new();
    if creds.is_public_free() {
        parts.push("免费公共池".to_string());
    }
    parts.push(format!("可用模型 {count} 个"));
    if let Some(label) = creds.account_label() {
        parts.push(format!("账号 {label}"));
    }
    Ok(format!("OpenCode Zen 状态正常（{}）", parts.join("｜")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parses_auth_json_providers_generic_and_plain_keys() {
        let auth_json = OpencodeZenCredentials::parse(
            r#"{"opencode":{"type":"api","key":"oc_test_1","email":"dev@example.com"}}"#,
        );
        assert_eq!(auth_json.api_key.as_deref(), Some("oc_test_1"));
        assert_eq!(auth_json.email.as_deref(), Some("dev@example.com"));

        let nested =
            OpencodeZenCredentials::parse(r#"{"providers":{"opencode":{"apiKey":"oc_test_2"}}}"#);
        assert_eq!(nested.api_key.as_deref(), Some("oc_test_2"));

        let generic =
            OpencodeZenCredentials::parse(r#"{"token":"oc_test_3","email":"u@example.com"}"#);
        assert_eq!(generic.api_key.as_deref(), Some("oc_test_3"));
        assert_eq!(generic.email.as_deref(), Some("u@example.com"));

        let plain = OpencodeZenCredentials::parse("oc_test_1");
        assert_eq!(plain.api_key.as_deref(), Some("oc_test_1"));

        let public = OpencodeZenCredentials::parse("PUBLIC");
        assert_eq!(public.api_key.as_deref(), Some(PUBLIC_FREE_KEY));
        assert!(public.is_public_free());
        assert_eq!(public.to_stored_secret(), PUBLIC_FREE_KEY);

        // 无关 provider 条目、OAuth 条目与畸形 JSON 不得误提取。
        let unrelated =
            OpencodeZenCredentials::parse(r#"{"anthropic":{"type":"api","key":"tok_test_1"}}"#);
        assert_eq!(unrelated.api_key, None);
        let oauth_only =
            OpencodeZenCredentials::parse(r#"{"opencode":{"type":"oauth","access":"tok_test_1"}}"#);
        assert_eq!(oauth_only.api_key, None);
        assert_eq!(OpencodeZenCredentials::parse("{invalid").api_key, None);

        // Debug 输出必须脱敏。
        assert!(!format!("{plain:?}").contains("oc_test_1"));
    }

    #[test]
    fn effective_base_url_and_headers_match_contract() {
        let creds = OpencodeZenCredentials::parse("oc_test_1");
        assert_eq!(creds.effective_base_url(None), DEFAULT_BASE_URL);
        assert_eq!(
            creds.effective_base_url(Some("https://evil.example.com/v1")),
            DEFAULT_BASE_URL
        );
        assert_eq!(
            creds.effective_base_url(Some("https://opencode.ai/zen")),
            DEFAULT_BASE_URL
        );
        assert_eq!(
            creds.effective_base_url(Some("http://127.0.0.1:19090/zen/v1/")),
            "http://127.0.0.1:19090/zen/v1"
        );
        assert_eq!(
            creds.effective_base_url(Some("http://127.0.0.1:19090/zen/../v1/")),
            "http://127.0.0.1:19090/v1"
        );

        let headers = request_headers(&creds, "opencode-zen:acc-1");
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("User-Agent"), Some(OPENCODE_USER_AGENT));
        assert_eq!(find("HTTP-Referer"), Some(OPENCODE_REFERER));
        assert_eq!(find("Authorization"), Some("Bearer oc_test_1"));
    }

    #[test]
    fn enable_public_free_pool_creates_and_reenables_idempotently() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());

        let created = enable_public_free_pool(&db, &secrets).unwrap();
        assert_eq!(created.name, FREE_PROVIDER_NAME);
        assert_eq!(created.api_format, ApiFormat::OpencodeZen);
        assert_eq!(created.base_url, DEFAULT_BASE_URL);
        assert!(created.enabled);
        assert_eq!(
            created.models,
            FREE_MODELS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            key_providers::load_key(&secrets, &created.id)
                .unwrap()
                .expose(),
            PUBLIC_FREE_KEY
        );

        // 停用后经别名函数重新启用应原位恢复。
        key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: Some(created.id.clone()),
                name: created.name.clone(),
                website: created.website.clone(),
                base_url: created.base_url.clone(),
                api_format: created.api_format,
                auth_field: created.auth_field,
                api_key: None,
                models: created.models.clone(),
                enabled: Some(false),
            },
        )
        .unwrap();

        let reenabled = import_opencode_zen_public_free(&db, &secrets).unwrap();
        assert_eq!(reenabled.id, created.id);
        assert!(reenabled.enabled);
    }

    #[test]
    fn probe_and_import_skip_aetherhub_gateway_tokens() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"opencode":{"type":"api","key":"nxk-test1"}}"#,
        )
        .unwrap();

        let prev = std::env::var_os(OPENCODE_DATA_DIR_ENV);
        std::env::set_var(OPENCODE_DATA_DIR_ENV, dir.path());

        let self_probe = probe_local_opencode_zen();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let self_import = import_local_opencode_zen(&db, &secrets);

        // 切换为合法个人 Key 后可正常导入。
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"providers":{"opencode":{"apiKey":"oc_test_1","email":"zen@example.com"}}}"#,
        )
        .unwrap();
        let real_probe = probe_local_opencode_zen();
        let real_import = import_local_opencode_zen(&db, &secrets);

        if let Some(old) = prev {
            std::env::set_var(OPENCODE_DATA_DIR_ENV, old);
        } else {
            std::env::remove_var(OPENCODE_DATA_DIR_ENV);
        }

        assert!(self_probe.skipped_self_token);
        assert!(!self_probe.has_api_key);
        assert!(self_import.is_err());

        assert!(real_probe.present);
        assert!(real_probe.has_api_key);
        assert!(!real_probe.skipped_self_token);
        let saved = real_import.unwrap();
        assert_eq!(saved.api_format, ApiFormat::OpencodeZen);
        let stored = key_providers::load_key(&secrets, &saved.id).unwrap();
        let parsed = OpencodeZenCredentials::parse(stored.expose());
        assert_eq!(parsed.api_key.as_deref(), Some("oc_test_1"));
        assert!(is_aetherhub_gateway_token("nx-test1"));
        assert!(is_aetherhub_gateway_token("nxk-test1"));
        assert!(!is_aetherhub_gateway_token("oc_test_1"));
    }

    #[tokio::test]
    async fn keepalive_and_usage_verify_headers_and_model_list_json() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/zen/v1");

        let server = tokio::spawn(async move {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let req_lower = req.to_ascii_lowercase();
                assert!(req_lower.starts_with("get /zen/v1/models "));
                assert!(req_lower.contains("user-agent: opencode/1.0"));
                assert!(req_lower.contains("http-referer: https://opencode.ai"));
                assert!(req_lower.contains("authorization: bearer public"));
                let resp = match step {
                    0 => {
                        let body = "<html>blocked</html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    1 => {
                        let body = r#"{"data":[]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => {
                        let body = r#"{"data":[{"id":"deepseek-v4-flash-free"},{"id":"minimax-m2.5-free"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let provider = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "OpenCode-test".into(),
                website: Some(WEBSITE_URL.into()),
                base_url,
                api_format: ApiFormat::OpencodeZen,
                auth_field: AuthField::AuthToken,
                api_key: Some(PUBLIC_FREE_KEY.into()),
                models: vec!["deepseek-v4-flash-free".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let bad = keepalive_opencode_zen(&db, &secrets, &provider, 0, false).await;
        assert!(matches!(
            bad,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        let empty_list = keepalive_opencode_zen(&db, &secrets, &provider, 0, false).await;
        assert!(matches!(
            empty_list,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        let summary = fetch_usage_summary(&db, &secrets, &provider, PUBLIC_FREE_KEY)
            .await
            .unwrap();
        assert!(summary.contains("免费公共池"));
        assert!(summary.contains("可用模型 2 个"));
        server.await.unwrap();
    }

    #[test]
    fn resync_rejects_unlabeled_local_overwrite_of_labeled_or_custom_account() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"opencode":{"type":"api","key":"oc_test_2"}}"#,
        )
        .unwrap();

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let labeled = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "Manual-Zen".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::OpencodeZen,
                auth_field: AuthField::AuthToken,
                api_key: Some(r#"{"api_key":"oc_test_1","email":"zen@example.com"}"#.into()),
                models: vec!["deepseek-v4-flash-free".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let unlabeled_custom = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "Custom-Zen".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::OpencodeZen,
                auth_field: AuthField::AuthToken,
                api_key: Some("oc_test_1".into()),
                models: vec!["deepseek-v4-flash-free".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let local_default = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: LOCAL_PROVIDER_NAME.into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::OpencodeZen,
                auth_field: AuthField::AuthToken,
                api_key: Some("oc_test_1".into()),
                models: vec!["deepseek-v4-flash-free".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let prev = std::env::var_os(OPENCODE_DATA_DIR_ENV);
        std::env::set_var(OPENCODE_DATA_DIR_ENV, dir.path());

        let cur_labeled =
            OpencodeZenCredentials::parse(r#"{"api_key":"oc_test_1","email":"zen@example.com"}"#);
        let cur_unlabeled = OpencodeZenCredentials::parse("oc_test_1");

        let blocked_labeled = try_resync_local_opencode_zen(&secrets, &labeled, &cur_labeled);
        let blocked_custom =
            try_resync_local_opencode_zen(&secrets, &unlabeled_custom, &cur_unlabeled);
        let allowed_local = try_resync_local_opencode_zen(&secrets, &local_default, &cur_unlabeled);

        if let Some(old) = prev {
            std::env::set_var(OPENCODE_DATA_DIR_ENV, old);
        } else {
            std::env::remove_var(OPENCODE_DATA_DIR_ENV);
        }

        assert!(!blocked_labeled);
        assert!(!blocked_custom);
        assert!(allowed_local);
        assert_eq!(
            OpencodeZenCredentials::parse(
                key_providers::load_key(&secrets, &labeled.id)
                    .unwrap()
                    .expose()
            )
            .api_key
            .as_deref(),
            Some("oc_test_1")
        );
        assert_eq!(
            OpencodeZenCredentials::parse(
                key_providers::load_key(&secrets, &local_default.id)
                    .unwrap()
                    .expose()
            )
            .api_key
            .as_deref(),
            Some("oc_test_2")
        );
    }
}
