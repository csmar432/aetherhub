//! 阿里云百炼 Coding Plan（`bailian-coding`）内置号池引擎。
//!
//! 协议与安全要点：
//! - 官方 OpenAI 兼容端点：
//!   - 国内版：`https://coding.dashscope.aliyuncs.com/v1`
//!   - 国际版：`https://coding-intl.dashscope.aliyuncs.com/v1`
//! - 兼容百炼 Coding Plan `sk-sp-...` 专用 Key、JSON 凭证包（支持 `region`/`realm`、`base_url`、`label`/`email`）
//!   以及 `.env` / `~/.claude/settings.json` / `~/.qwen/settings.json` 常见字段；
//! - SSRF 安全的 `effective_base_url`：仅在显式配置 `provider_base_url` 为回环 HTTP
//!   （`127.0.0.1:<port>` / `localhost:<port>` / `[::1]:<port>`）时放行以便本地 E2E Mock；
//!   其余情况严格限制为官方国内/国际 Coding Plan 域名，并将 `/apps/anthropic` 自动转换为 `/v1`；
//! - 统一附带 `User-Agent: claude-cli/1.0.88 (external, cli)` 与
//!   `X-DashScope-UserAgent: claude-cli/1.0.88`，满足上游 coding-agent 校验；
//! - 本机一键探测/收割仅读取 `sk-sp-...` Coding Plan Key，并忽略任何指向本机回环网关的配置。

use super::common::{
    sha256_hex, short_identity_suffix, strip_bearer, upsert_local_pool_provider_with_identity,
    user_home_dir,
};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use serde::Serialize;
use serde_json::Value;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_BASE_URL_CN: &str = "https://coding.dashscope.aliyuncs.com/v1";
pub const DEFAULT_BASE_URL_INTL: &str = "https://coding-intl.dashscope.aliyuncs.com/v1";
pub const WEBSITE_URL: &str = "https://bailian.console.aliyun.com";
pub const LOCAL_PROVIDER_NAME: &str = "阿里云百炼 Coding Plan";
pub const CODING_USER_AGENT: &str = "claude-cli/1.0.88 (external, cli)";
pub const DASH_SCOPE_USER_AGENT: &str = "claude-cli/1.0.88";

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);
const BAILIAN_HOME_ENV: &str = "AETHERHUB_BAILIAN_HOME";

pub const DEFAULT_MODELS: &[&str] = &[
    "qwen3-coder-plus",
    "qwen3.8-coder-plus",
    "qwen3.8-max",
    "qwen3.8-flash",
    "glm-5.3",
    "deepseek-v3.2",
    "deepseek-r1",
    "kimi-k2.5",
];

/// 与其它内置号池模块命名保持一致的别名。
pub const SEED_MODELS: &[&str] = DEFAULT_MODELS;

/// 阿里云百炼 Coding Plan 凭证。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct BailianCodingCredentials {
    pub api_key: Option<String>,
    /// 区域标记：`"cn"` 或 `"intl"`。
    pub region: Option<String>,
    pub base_url: Option<String>,
    pub label: Option<String>,
    pub email: Option<String>,
}

impl fmt::Debug for BailianCodingCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BailianCodingCredentials")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("region", &self.region)
            .field("base_url", &self.base_url)
            .field("label", &self.label)
            .field("email", &self.email)
            .finish()
    }
}

impl BailianCodingCredentials {
    /// 解析百炼 Coding Plan 凭证：
    /// 1. JSON 凭证包或 Claude/Qwen `settings.json`（含 `env` 嵌套字段）；
    /// 2. `.env` 行（`DASHSCOPE_API_KEY=sk-sp-...` / `ANTHROPIC_AUTH_TOKEN=sk-sp-...`）；
    /// 3. 单行裸 `sk-sp-...` Key（支持可选 `Bearer ` 前缀）。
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
            // 畸形 JSON 不得回退为明文 API Key 发往上行。
            return Self::default();
        }

        if looks_like_dotenv(trimmed) {
            return parse_dotenv_credentials(trimmed);
        }

        if trimmed.starts_with('[')
            || trimmed.contains(['\r', '\n', '\t'])
            || trimmed.to_ascii_lowercase().starts_with("cookie:")
        {
            return Self::default();
        }

        let token = strip_bearer(trimmed);
        let valid_token = clean_key(&token);
        Self {
            api_key: valid_token,
            ..Self::default()
        }
    }

    fn from_json_value(root: &Value) -> Self {
        let scope = root
            .get("env")
            .filter(|v| v.is_object())
            .or_else(|| root.get("data").filter(|v| v.is_object()))
            .or_else(|| root.get("credentials").filter(|v| v.is_object()))
            .unwrap_or(root);

        let api_key = extract_str_any(
            scope,
            root,
            &[
                "api_key",
                "apiKey",
                "token",
                "key",
                "ANTHROPIC_AUTH_TOKEN",
                "DASHSCOPE_API_KEY",
                "BAILIAN_CODING_API_KEY",
            ],
        )
        .map(|s| strip_bearer(&s))
        .and_then(|s| clean_key(&s));

        let base_url = extract_str_any(
            scope,
            root,
            &[
                "base_url",
                "baseUrl",
                "ANTHROPIC_BASE_URL",
                "DASHSCOPE_BASE_URL",
            ],
        )
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

        let region = extract_str_any(scope, root, &["region", "realm", "BAILIAN_REGION"])
            .and_then(|s| normalize_region(&s).map(str::to_string))
            .or_else(|| base_url.as_deref().and_then(region_from_url));

        let label = extract_str_any(scope, root, &["label", "name", "account"]);
        let email = extract_str_any(scope, root, &["email"]);

        Self {
            api_key,
            region,
            base_url,
            label,
            email,
        }
    }

    /// 计算 SSRF 安全的实际 OpenAI Chat `base_url`：
    /// 1. 显式 `provider_base_url` 为回环 HTTP（`127.0.0.1:<port>` / `localhost:<port>` / `[::1]:<port>`）时直接放行，
    ///    并把末尾 `/apps/anthropic`（或 `/apps/anthropic/v1`）规整为 `/v1`；
    /// 2. 否则仅允许官方 `coding.dashscope.aliyuncs.com` 或 `coding-intl.dashscope.aliyuncs.com` 的 HTTPS 地址，
    ///    统一规整到 `/v1`；
    /// 3. 其它未知域名一律拒绝，按 `region` 或默认回退到国内官方端点。
    pub fn effective_base_url(&self, provider_base_url: Option<&str>) -> String {
        if let Some(raw_provider) = provider_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(loopback) = sanitize_loopback_http(raw_provider) {
                return loopback;
            }
            if let Some(official) = sanitize_official_bailian_url(raw_provider) {
                return official.to_string();
            }
        }
        if let Some(raw_cred) = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(official) = sanitize_official_bailian_url(raw_cred) {
                return official.to_string();
            }
        }
        if self
            .region
            .as_deref()
            .and_then(normalize_region)
            .is_some_and(|r| r == "intl")
        {
            return DEFAULT_BASE_URL_INTL.to_string();
        }
        DEFAULT_BASE_URL_CN.to_string()
    }

    /// 返回规范化区域（`"cn"` 或 `"intl"`）。
    pub fn effective_region(&self, provider_base_url: Option<&str>) -> &'static str {
        let resolved = self.effective_base_url(provider_base_url);
        if resolved.starts_with("https://coding-intl.dashscope.aliyuncs.com") {
            "intl"
        } else if resolved.starts_with("https://coding.dashscope.aliyuncs.com") {
            "cn"
        } else if self
            .region
            .as_deref()
            .and_then(normalize_region)
            .is_some_and(|r| r == "intl")
        {
            "intl"
        } else {
            "cn"
        }
    }

    pub fn account_label(&self) -> Option<String> {
        self.email
            .as_deref()
            .or(self.label.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// 序列化为可写入 `SecretStore` 的规范 JSON 凭证包。
    pub fn to_stored_json(&self) -> String {
        let mut obj = serde_json::Map::new();
        if let Some(v) = self.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("api_key".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.region.as_deref().and_then(normalize_region) {
            obj.insert("region".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self
            .base_url
            .as_deref()
            .and_then(sanitize_official_bailian_url)
        {
            obj.insert("base_url".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.label.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("label".into(), Value::String(v.to_string()));
        }
        if let Some(v) = self.email.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("email".into(), Value::String(v.to_string()));
        }
        Value::Object(obj).to_string()
    }
}

/// 自由函数形式，与 `iflow` / `qwen_code` 模块调用契约保持一致。
pub fn effective_base_url(
    creds: &BailianCodingCredentials,
    provider_base_url: Option<&str>,
) -> String {
    creds.effective_base_url(provider_base_url)
}

/// 校验字符串是否符合阿里云百炼 Coding Plan 专用 `sk-sp-...` Key 形态。
pub fn is_coding_plan_key(raw: &str) -> bool {
    let key = raw.trim();
    key.starts_with("sk-sp-") && key.len() > 6 && !key.chars().any(char::is_whitespace)
}

/// 构造发往百炼 Coding Plan 上游的请求头，满足阿里 coding-agent 校验。
pub fn request_headers(creds: &BailianCodingCredentials, scope_key: &str) -> Vec<(String, String)> {
    let _ = scope_key;
    let mut headers = vec![
        ("User-Agent".to_string(), CODING_USER_AGENT.to_string()),
        (
            "X-DashScope-UserAgent".to_string(),
            DASH_SCOPE_USER_AGENT.to_string(),
        ),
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

/// 提取稳定账号身份（优先 `email` / `label`，否则对 `api_key` 做 SHA-256 摘要，避免明文进日志/索引）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = BailianCodingCredentials::parse(secret_payload);
    creds.account_label().or_else(|| {
        creds.api_key.as_deref().map(|k| {
            let digest = sha256_hex(k.trim().as_bytes());
            format!("bailian-key:{}", &digest[..16])
        })
    })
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

fn normalize_region(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "intl" | "international" | "global" | "sg" | "overseas" => Some("intl"),
        "cn" | "china" | "domestic" => Some("cn"),
        _ => None,
    }
}

fn region_from_url(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    match parsed.host_str()?.to_ascii_lowercase().as_str() {
        "coding-intl.dashscope.aliyuncs.com" => Some("intl".to_string()),
        "coding.dashscope.aliyuncs.com" => Some("cn".to_string()),
        _ => None,
    }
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

fn looks_like_dotenv(trimmed: &str) -> bool {
    trimmed.lines().any(|raw_line| {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let body = line
            .strip_prefix("export ")
            .or_else(|| line.strip_prefix("export\t"))
            .unwrap_or(line);
        let Some((k, _)) = body.split_once('=') else {
            return false;
        };
        let key = k.trim();
        !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn unquote_dotenv_value(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        return t[1..t.len() - 1].trim().to_string();
    }
    match t.split_once(" #") {
        Some((before, _)) => before.trim().to_string(),
        None => t.to_string(),
    }
}

fn parse_dotenv_credentials(raw: &str) -> BailianCodingCredentials {
    let mut dashscope_key: Option<String> = None;
    let mut anthropic_key: Option<String> = None;
    let mut dedicated_key: Option<String> = None;
    let mut base_url: Option<String> = None;
    let mut region: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let body = line
            .strip_prefix("export ")
            .or_else(|| line.strip_prefix("export\t"))
            .unwrap_or(line);
        let Some((k, v)) = body.split_once('=') else {
            continue;
        };
        let name = k.trim();
        let val = unquote_dotenv_value(v);
        if val.is_empty() {
            continue;
        }
        match name {
            "BAILIAN_CODING_API_KEY" => {
                if let Some(clean) = clean_key(&strip_bearer(&val)) {
                    dedicated_key = Some(clean);
                }
            }
            "DASHSCOPE_API_KEY" => {
                if let Some(clean) = clean_key(&strip_bearer(&val)) {
                    dashscope_key = Some(clean);
                }
            }
            "ANTHROPIC_AUTH_TOKEN" => {
                if let Some(clean) = clean_key(&strip_bearer(&val)) {
                    anthropic_key = Some(clean);
                }
            }
            "ANTHROPIC_BASE_URL" | "DASHSCOPE_BASE_URL" => {
                base_url = Some(val.trim_end_matches('/').to_string());
            }
            "BAILIAN_REGION" => {
                region = normalize_region(&val).map(str::to_string);
            }
            _ => {}
        }
    }

    // 多键并存时优先选择符合 `sk-sp-` 特征的 Coding Plan Key。
    let candidates = [dedicated_key, dashscope_key, anthropic_key];
    let api_key = candidates
        .iter()
        .flatten()
        .find(|k| is_coding_plan_key(k))
        .cloned()
        .or_else(|| candidates.into_iter().flatten().next());

    let resolved_region = region.or_else(|| base_url.as_deref().and_then(region_from_url));

    BailianCodingCredentials {
        api_key,
        region: resolved_region,
        base_url,
        label: None,
        email: None,
    }
}

fn rewrite_anthropic_path(raw_path: &str) -> String {
    let trimmed = raw_path.trim_end_matches('/');
    for suffix in ["/apps/anthropic/v1", "/apps/anthropic"] {
        if trimmed.len() >= suffix.len()
            && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            let keep = trimmed[..trimmed.len() - suffix.len()].trim_end_matches('/');
            return format!("{keep}/v1");
        }
    }
    trimmed.to_string()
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
    let path = rewrite_anthropic_path(parsed.path());
    Some(format!("http://{host}:{port}{path}"))
}

fn sanitize_official_bailian_url(raw: &str) -> Option<&'static str> {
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
    match parsed.host_str()?.to_ascii_lowercase().as_str() {
        "coding.dashscope.aliyuncs.com" => Some(DEFAULT_BASE_URL_CN),
        "coding-intl.dashscope.aliyuncs.com" => Some(DEFAULT_BASE_URL_INTL),
        _ => None,
    }
}

fn is_loopback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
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

// ---------- 跨平台本机探测与一键导入 ----------

/// 本机阿里云百炼 Coding Plan 探测结果（只读，不含明文 Key）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BailianCodingLocalProbe {
    pub present: bool,
    pub source_path: Option<String>,
    pub region: Option<String>,
    pub base_url: Option<String>,
    pub has_api_key: bool,
    pub account_label: Option<String>,
    pub message: String,
}

fn bailian_home_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os(BAILIAN_HOME_ENV) {
        let s = override_dir.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    user_home_dir()
}

struct DiscoveredBailian {
    source_path: PathBuf,
    creds: BailianCodingCredentials,
}

fn candidate_files(home: &Path) -> [PathBuf; 4] {
    [
        home.join(".claude").join("settings.json"),
        home.join(".qwen").join("settings.json"),
        home.join(".qwen").join(".env"),
        home.join(".env"),
    ]
}

fn read_coding_plan_candidate(path: &Path) -> Option<BailianCodingCredentials> {
    if !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let mut creds = BailianCodingCredentials::parse(&raw);
    let key = creds.api_key.as_deref()?;
    // 严格只收割百炼 Coding Plan 专用 `sk-sp-...` Key，防止误抓普通 Key 或本机网关 Token。
    if !is_coding_plan_key(key) {
        return None;
    }
    // 忽略任何指向本机回环网关（如 AetherHub 自身）的配置，杜绝自收割循环。
    if creds.base_url.as_deref().is_some_and(is_loopback_url) {
        return None;
    }
    let official_url = creds
        .base_url
        .as_deref()
        .and_then(sanitize_official_bailian_url)
        .unwrap_or_else(|| {
            if creds
                .region
                .as_deref()
                .and_then(normalize_region)
                .is_some_and(|r| r == "intl")
            {
                DEFAULT_BASE_URL_INTL
            } else {
                DEFAULT_BASE_URL_CN
            }
        });
    creds.base_url = Some(official_url.to_string());
    creds.region = region_from_url(official_url).or_else(|| Some("cn".to_string()));
    Some(creds)
}

fn discover_local_bailian_in_home(home: &Path) -> Option<DiscoveredBailian> {
    for path in candidate_files(home) {
        if let Some(creds) = read_coding_plan_candidate(&path) {
            return Some(DiscoveredBailian {
                source_path: path,
                creds,
            });
        }
    }
    None
}

fn probe_local_bailian_in_home(home: Option<&Path>) -> BailianCodingLocalProbe {
    let Some(home) = home else {
        return BailianCodingLocalProbe {
            present: false,
            source_path: None,
            region: None,
            base_url: None,
            has_api_key: false,
            account_label: None,
            message: "无法定位本机用户目录，请检查 HOME/USERPROFILE 或手动粘贴 sk-sp-... Key"
                .into(),
        };
    };

    let Some(found) = discover_local_bailian_in_home(home) else {
        return BailianCodingLocalProbe {
            present: false,
            source_path: None,
            region: None,
            base_url: None,
            has_api_key: false,
            account_label: None,
            message: "未在 ~/.claude/settings.json、~/.qwen/settings.json 或 .env 中检测到百炼 Coding Plan（sk-sp-...）Key"
                .into(),
        };
    };

    let region = found.creds.effective_region(None).to_string();
    let base_url = found.creds.effective_base_url(None);
    let account_label = found.creds.account_label();
    let region_tag = if region == "intl" {
        "国际版"
    } else {
        "国内版"
    };
    let who = account_label
        .as_deref()
        .map(|l| format!("（{l}）"))
        .unwrap_or_default();

    BailianCodingLocalProbe {
        present: true,
        source_path: Some(found.source_path.display().to_string()),
        region: Some(region),
        base_url: Some(base_url),
        has_api_key: true,
        account_label,
        message: format!("已检测到本机阿里云百炼 Coding Plan {region_tag} Key{who}，可一键导入"),
    }
}

/// 探测本机 `~/.claude/settings.json`、`~/.qwen/settings.json` 与 `.env` 中的 `sk-sp-...` Key（支持 `AETHERHUB_BAILIAN_HOME` 覆盖）。
pub fn probe_local_bailian_coding() -> BailianCodingLocalProbe {
    let home = bailian_home_dir();
    probe_local_bailian_in_home(home.as_deref())
}

fn import_local_bailian_in_home(
    db: &Db,
    secrets: &dyn SecretStore,
    home: &Path,
) -> Result<KeyProvider> {
    let found = discover_local_bailian_in_home(home).ok_or_else(|| {
        AppError::invalid(
            "未检测到本机阿里云百炼 Coding Plan（sk-sp-...）Key。",
        )
        .with_hint("请在百炼控制台创建 Coding Plan Key，或配置在 ~/.claude/settings.json / ~/.qwen/settings.json / .env 后重试。")
    })?;

    let base_url = found.creds.effective_base_url(None);
    let stored = found.creds.to_stored_json();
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
        &base_url,
        ApiFormat::BailianCoding,
        stored,
        DEFAULT_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

/// 从本机配置一键导入或更新阿里云百炼 Coding Plan 号池账号。
pub fn import_local_bailian_coding(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let home = bailian_home_dir().ok_or_else(|| {
        AppError::invalid("无法定位本机用户目录，请检查 HOME / USERPROFILE 环境变量。")
    })?;
    import_local_bailian_in_home(db, secrets, &home)
}

fn try_resync_local_bailian_coding(
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &BailianCodingCredentials,
) -> bool {
    let Some(home) = bailian_home_dir() else {
        return false;
    };
    let Some(found) = discover_local_bailian_in_home(&home) else {
        return false;
    };
    if found.creds.api_key == current.api_key {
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
    super::persist_provider_secret(secrets, &provider.id, &found.creds.to_stored_json()).is_ok()
}

fn load_latest_creds(
    provider_id: &str,
    raw_key: &str,
    secrets: Option<&dyn SecretStore>,
) -> BailianCodingCredentials {
    let from_store = secrets
        .filter(|_| !provider_id.trim().is_empty())
        .and_then(|s| key_providers::load_key(s, provider_id).ok())
        .map(|s| s.expose().trim().to_string())
        .filter(|s| !s.is_empty());
    let chosen = from_store.as_deref().unwrap_or(raw_key);
    BailianCodingCredentials::parse(chosen)
}

/// 阿里云百炼 Coding Plan 号池保活探针：
/// 请求 `{effective_base_url}/models` 并严格校验合法 JSON 模型列表（拒绝 HTML/WAF）。
pub async fn keepalive_bailian_coding(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    _margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取百炼 Coding Plan 凭证失败".into());
    };
    let creds = BailianCodingCredentials::parse(secret.expose());
    if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
        if auto_resync_local && try_resync_local_bailian_coding(secrets, provider, &creds) {
            return super::PoolKeepaliveOutcome::ResyncedLocal;
        }
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "百炼 Coding Plan「{}」缺少有效 API Key",
            provider.name
        ));
    }

    let scope = format!("bailian-coding:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let base_url = creds.effective_base_url(Some(&provider.base_url));
    let url = key_providers::endpoint(&base_url, ApiFormat::BailianCoding, Endpoint::Models);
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
                        "百炼 Coding Plan「{}」保活接口返回异常 2xx 响应：{reason}",
                        provider.name
                    )),
                };
            }

            if matches!(status, 401 | 403)
                && auto_resync_local
                && try_resync_local_bailian_coding(secrets, provider, &creds)
            {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }

            super::PoolKeepaliveOutcome::Skipped(format!(
                "百炼 Coding Plan「{}」保活接口返回 HTTP {status}",
                provider.name
            ))
        }
        Err(err) => super::PoolKeepaliveOutcome::Skipped(format!(
            "百炼 Coding Plan 保活请求网络失败：{err}"
        )),
    }
}

/// 探测阿里云百炼 Coding Plan 连通状态、区域与可用模型数（拒绝 HTML/WAF 假 200）。
pub async fn fetch_usage_summary(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
) -> Result<String> {
    let creds = load_latest_creds(&provider.id, raw_key, Some(secrets));
    if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
        return Err(AppError::unauthorized(format!(
            "百炼 Coding Plan「{}」缺少有效 API Key",
            provider.name
        )));
    }

    let scope = format!("bailian-coding:{}", provider.id);
    let http = crate::outbound::http_client_for_account(&scope);
    let base_url = creds.effective_base_url(Some(&provider.base_url));
    let url = key_providers::endpoint(&base_url, ApiFormat::BailianCoding, Endpoint::Models);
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
        .map_err(|e| AppError::network(format!("查询百炼 Coding Plan 状态失败：{e}")))?;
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
            "百炼 Coding Plan「{}」鉴权失败（HTTP {status}）",
            provider.name
        )));
    }
    if !(200..300).contains(&status) {
        return Err(AppError::upstream(format!(
            "百炼 Coding Plan 状态接口返回 HTTP {status}"
        )));
    }

    let count = parse_model_count_strict(&content_type, &body).map_err(|reason| {
        AppError::upstream(format!("百炼 Coding Plan 状态接口返回异常响应：{reason}"))
    })?;

    let region_label = if creds.effective_region(Some(&provider.base_url)) == "intl" {
        "国际版"
    } else {
        "国内版"
    };
    let mut parts = vec![region_label.to_string(), format!("可用模型 {count} 个")];
    if let Some(label) = creds.account_label() {
        parts.push(format!("账号 {label}"));
    }
    Ok(format!("百炼 Coding Plan 状态正常（{}）", parts.join("｜")))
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
    fn parses_plain_json_and_dotenv_credentials() {
        let plain = BailianCodingCredentials::parse("Bearer sk-sp-test1");
        assert_eq!(plain.api_key.as_deref(), Some("sk-sp-test1"));
        assert_eq!(plain.region, None);

        let json_cred = BailianCodingCredentials::parse(
            r#"{
                "apiKey": "sk-sp-test2",
                "realm": "intl",
                "baseUrl": "https://coding-intl.dashscope.aliyuncs.com/apps/anthropic",
                "label": "work",
                "email": "dev@example.com"
            }"#,
        );
        assert_eq!(json_cred.api_key.as_deref(), Some("sk-sp-test2"));
        assert_eq!(json_cred.region.as_deref(), Some("intl"));
        assert_eq!(json_cred.label.as_deref(), Some("work"));
        assert_eq!(json_cred.email.as_deref(), Some("dev@example.com"));

        let dotenv = "\
# Bailian Coding Plan config
export DASHSCOPE_API_KEY=\"sk-sp-test3\"
ANTHROPIC_BASE_URL=https://coding-intl.dashscope.aliyuncs.com/apps/anthropic
";
        let env_cred = BailianCodingCredentials::parse(dotenv);
        assert_eq!(env_cred.api_key.as_deref(), Some("sk-sp-test3"));
        assert_eq!(env_cred.region.as_deref(), Some("intl"));

        let anthropic_env = "ANTHROPIC_AUTH_TOKEN='sk-sp-test4'";
        assert_eq!(
            BailianCodingCredentials::parse(anthropic_env)
                .api_key
                .as_deref(),
            Some("sk-sp-test4")
        );

        // 畸形 JSON 与无关环境变量不得回退为 API Key。
        assert_eq!(BailianCodingCredentials::parse("{broken").api_key, None);
        assert_eq!(BailianCodingCredentials::parse("FOO=bar").api_key, None);
        assert_eq!(
            BailianCodingCredentials::parse("not a valid key").api_key,
            None
        );

        // Debug 输出必须脱敏。
        assert!(!format!("{plain:?}").contains("sk-sp-test1"));
    }

    #[test]
    fn effective_base_url_guards_ssrf_and_rewrites_anthropic_path() {
        let cn = BailianCodingCredentials::parse("sk-sp-test1");
        assert_eq!(cn.effective_base_url(None), DEFAULT_BASE_URL_CN);
        assert_eq!(
            cn.effective_base_url(Some("https://evil.example.com/v1")),
            DEFAULT_BASE_URL_CN
        );
        assert_eq!(
            cn.effective_base_url(Some("http://coding.dashscope.aliyuncs.com/v1")),
            DEFAULT_BASE_URL_CN
        );
        assert_eq!(
            cn.effective_base_url(Some(
                "https://coding-intl.dashscope.aliyuncs.com/apps/anthropic"
            )),
            DEFAULT_BASE_URL_INTL
        );
        assert_eq!(
            cn.effective_base_url(Some(
                "https://coding.dashscope.aliyuncs.com/apps/anthropic/v1"
            )),
            DEFAULT_BASE_URL_CN
        );
        assert_eq!(
            cn.effective_base_url(Some("http://127.0.0.1:18080/apps/anthropic")),
            "http://127.0.0.1:18080/v1"
        );
        assert_eq!(
            cn.effective_base_url(Some("http://localhost:18081/v1/")),
            "http://localhost:18081/v1"
        );
        assert_eq!(
            cn.effective_base_url(Some("http://[::1]:18082/apps/anthropic/v1")),
            "http://[::1]:18082/v1"
        );

        let intl = BailianCodingCredentials::parse(r#"{"api_key":"sk-sp-test1","region":"intl"}"#);
        assert_eq!(intl.effective_base_url(None), DEFAULT_BASE_URL_INTL);
    }

    #[test]
    fn request_headers_include_coding_agent_signature() {
        let creds = BailianCodingCredentials::parse("sk-sp-test1");
        let headers = request_headers(&creds, "bailian-coding:acc-1");
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("User-Agent"), Some(CODING_USER_AGENT));
        assert_eq!(find("X-DashScope-UserAgent"), Some(DASH_SCOPE_USER_AGENT));
        assert_eq!(find("Authorization"), Some("Bearer sk-sp-test1"));
    }

    #[test]
    fn probe_and_import_only_accept_sk_sp_and_ignore_loopback() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::create_dir_all(dir.path().join(".qwen")).unwrap();

        // ~/.claude/settings.json 指向本机回环网关，必须跳过。
        std::fs::write(
            dir.path().join(".claude").join("settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-sp-loop","ANTHROPIC_BASE_URL":"http://127.0.0.1:8787"}}"#,
        )
        .unwrap();
        // ~/.qwen/settings.json 只有普通非 sk-sp Key，必须跳过。
        std::fs::write(
            dir.path().join(".qwen").join("settings.json"),
            r#"{"env":{"DASHSCOPE_API_KEY":"tok_test_1"}}"#,
        )
        .unwrap();
        // ~/.qwen/.env 含合法国际版 sk-sp Key，必须命中。
        std::fs::write(
            dir.path().join(".qwen").join(".env"),
            "DASHSCOPE_API_KEY=sk-sp-test1\nANTHROPIC_BASE_URL=https://coding-intl.dashscope.aliyuncs.com/apps/anthropic\n",
        )
        .unwrap();

        let prev = std::env::var_os(BAILIAN_HOME_ENV);
        std::env::set_var(BAILIAN_HOME_ENV, dir.path());

        let probe = probe_local_bailian_coding();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let imported = import_local_bailian_coding(&db, &secrets);

        if let Some(old) = prev {
            std::env::set_var(BAILIAN_HOME_ENV, old);
        } else {
            std::env::remove_var(BAILIAN_HOME_ENV);
        }

        assert!(probe.present);
        assert!(probe.has_api_key);
        assert_eq!(probe.region.as_deref(), Some("intl"));
        assert_eq!(probe.base_url.as_deref(), Some(DEFAULT_BASE_URL_INTL));

        let saved = imported.unwrap();
        assert_eq!(saved.api_format, ApiFormat::BailianCoding);
        assert_eq!(saved.base_url, DEFAULT_BASE_URL_INTL);
        let stored = key_providers::load_key(&secrets, &saved.id).unwrap();
        let parsed = BailianCodingCredentials::parse(stored.expose());
        assert_eq!(parsed.api_key.as_deref(), Some("sk-sp-test1"));
    }

    #[tokio::test]
    async fn keepalive_and_usage_validate_json_models_and_reject_html() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/apps/anthropic");

        let server = tokio::spawn(async move {
            for step in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let req_lower = req.to_ascii_lowercase();
                assert!(req_lower.starts_with("get /v1/models "));
                assert!(req_lower.contains("user-agent: claude-cli/1.0.88 (external, cli)"));
                assert!(req_lower.contains("x-dashscope-useragent: claude-cli/1.0.88"));
                let resp = match step {
                    0 => {
                        let body = "<!doctype html><html>waf</html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    1 => {
                        let body = r#"{"ok":true}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    2 => {
                        let body = r#"{"data":[]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    _ => {
                        let body = r#"{"data":[{"id":"qwen3-coder-plus"},{"id":"glm-5.3"}]}"#;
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
            key_providers::KeyProviderInput {
                id: None,
                name: "Bailian-test".into(),
                website: Some(WEBSITE_URL.into()),
                base_url,
                api_format: ApiFormat::BailianCoding,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk-sp-test1".into()),
                models: vec!["qwen3-coder-plus".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let html_res = keepalive_bailian_coding(&db, &secrets, &provider, 0, false).await;
        assert!(matches!(
            html_res,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        let non_list = fetch_usage_summary(&db, &secrets, &provider, "sk-sp-test1").await;
        assert!(non_list.is_err());

        let empty_list = keepalive_bailian_coding(&db, &secrets, &provider, 0, false).await;
        assert!(matches!(
            empty_list,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        let summary = fetch_usage_summary(&db, &secrets, &provider, "sk-sp-test1")
            .await
            .unwrap();
        assert!(summary.contains("可用模型 2 个"));
        server.await.unwrap();
    }

    #[test]
    fn resync_rejects_unlabeled_local_overwrite_of_labeled_or_custom_account() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".qwen")).unwrap();
        std::fs::write(
            dir.path().join(".qwen").join(".env"),
            "DASHSCOPE_API_KEY=sk-sp-test2\n",
        )
        .unwrap();

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let labeled = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: "Manual-Bailian".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL_CN.into(),
                api_format: ApiFormat::BailianCoding,
                auth_field: AuthField::AuthToken,
                api_key: Some(r#"{"api_key":"sk-sp-test1","email":"dev@example.com"}"#.into()),
                models: vec!["qwen3-coder-plus".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let unlabeled_custom = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: "Custom-Bailian".into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL_CN.into(),
                api_format: ApiFormat::BailianCoding,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk-sp-test1".into()),
                models: vec!["qwen3-coder-plus".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let local_default = key_providers::save(
            &db,
            &secrets,
            key_providers::KeyProviderInput {
                id: None,
                name: LOCAL_PROVIDER_NAME.into(),
                website: Some(WEBSITE_URL.into()),
                base_url: DEFAULT_BASE_URL_CN.into(),
                api_format: ApiFormat::BailianCoding,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk-sp-test1".into()),
                models: vec!["qwen3-coder-plus".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        let prev = std::env::var_os(BAILIAN_HOME_ENV);
        std::env::set_var(BAILIAN_HOME_ENV, dir.path());

        let cur_labeled = BailianCodingCredentials::parse(
            r#"{"api_key":"sk-sp-test1","email":"dev@example.com"}"#,
        );
        let cur_unlabeled = BailianCodingCredentials::parse("sk-sp-test1");

        let blocked_labeled = try_resync_local_bailian_coding(&secrets, &labeled, &cur_labeled);
        let blocked_custom =
            try_resync_local_bailian_coding(&secrets, &unlabeled_custom, &cur_unlabeled);
        let allowed_local =
            try_resync_local_bailian_coding(&secrets, &local_default, &cur_unlabeled);

        if let Some(old) = prev {
            std::env::set_var(BAILIAN_HOME_ENV, old);
        } else {
            std::env::remove_var(BAILIAN_HOME_ENV);
        }

        assert!(!blocked_labeled);
        assert!(!blocked_custom);
        assert!(allowed_local);
        assert_eq!(
            BailianCodingCredentials::parse(
                key_providers::load_key(&secrets, &labeled.id)
                    .unwrap()
                    .expose()
            )
            .api_key
            .as_deref(),
            Some("sk-sp-test1")
        );
        assert_eq!(
            BailianCodingCredentials::parse(
                key_providers::load_key(&secrets, &local_default.id)
                    .unwrap()
                    .expose()
            )
            .api_key
            .as_deref(),
            Some("sk-sp-test2")
        );
    }
}
