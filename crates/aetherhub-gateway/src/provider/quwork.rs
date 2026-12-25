//! 微服 QuWork 官方网关协议与本地桌面端一键同步适配。
//!
//! 协议要点：
//! - 官方 OpenAI 兼容网关地址：`https://llm.quwork.cn/v1`；
//! - 请求头：`Authorization: Bearer <llm_key>`、`X-QurWork-Env: prod`、`X-QurWork-Version: 1.7.5`；
//! - **关键 QuWork 上游兼容约束**：
//!   - 严禁向任何模型发送 `reasoning_effort: "off"` 或 `"none"`（上游一律返回 HTTP 400）；
//!     遇到 `"off"`/`"none"` 时移除该字段并写入 `"thinking": {"type": "disabled"}`
//!     （`kimi-k3` 除外，该模型同时省略 `thinking` 与 `reasoning_effort`）；
//!   - `glm*` 系列模型仅支持 `thinking`，必须移除 `reasoning_effort`；
//!   - `kimi-k3` 必须同时移除 `thinking` 与 `reasoning_effort`；
//!   - 将 `messages[].role == "developer"` 重写为 `"system"`。

use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://llm.quwork.cn/v1";
pub const WEBSITE: &str = "https://quwork.cn";
pub const QURWORK_VERSION: &str = "1.7.5";
pub const LOCAL_PROVIDER_NAME: &str = "QuWork 桌面端";

/// QuWork 内置模型目录（用户导入后可继续自由增删）。
pub const SEED_MODELS: &[&str] = &[
    "deepseek-flash",
    "deepseek-v4-pro",
    "deepseek-v4-flash",
    "glm-5.3-flash",
    "glm-5.2",
    "kimi-k2.7-code",
    "kimi-k3",
    "qwen3.8-max",
    "qwen3.8-flash",
    "qwen3.7-plus",
    "MiniMax-M2.5",
    "Doubao-Seed-2.0-Code",
];

const MAX_SESSION_JSON_BYTES: usize = 262_144;

/// 解析后的 QuWork 凭证结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuworkCredentials {
    pub llm_key: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
}

impl QuworkCredentials {
    /// 解析 QuWork 凭证：
    /// 1. JSON 对象 `{"llmToken":"...","accessToken":"...","refreshToken":"...","expiresAt":...,"user":{...}}`
    ///    （依次检查 `llmToken` / `llm_token` / `apiKey` / `api_key` / `key`，
    ///    缺失时回退到 `accessToken` / `access_token` / `token`）；
    /// 2. YAML 文本中的 `QURIVS_LLM_API_KEY: <val>` 行；
    /// 3. 裸 `llmToken` / `QURIVS_LLM_API_KEY` 字符串（自动剥离 `Bearer ` 与首尾引号）。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(parsed) = Self::from_json_value(&v) {
                    return parsed;
                }
                if v.is_object() {
                    return Self {
                        llm_key: String::new(),
                        access_token: None,
                        refresh_token: None,
                        expires_at: None,
                        user_id: None,
                        display_name: None,
                    };
                }
            }
        }
        if let Some(yaml_key) = parse_yaml_llm_api_key(trimmed) {
            return Self {
                llm_key: yaml_key,
                access_token: None,
                refresh_token: None,
                expires_at: None,
                user_id: None,
                display_name: None,
            };
        }
        Self {
            llm_key: clean_token(trimmed),
            access_token: None,
            refresh_token: None,
            expires_at: None,
            user_id: None,
            display_name: None,
        }
    }

    fn from_json_value(root: &Value) -> Option<Self> {
        let scope = root
            .get("data")
            .filter(|v| v.is_object())
            .or_else(|| root.get("session").filter(|v| v.is_object()))
            .unwrap_or(root);

        let primary = extract_str_any(
            scope,
            &[
                "llmToken",
                "llm_token",
                "apiKey",
                "api_key",
                "key",
                "QURIVS_LLM_API_KEY",
            ],
        )
        .or_else(|| {
            extract_str_any(
                root,
                &[
                    "llmToken",
                    "llm_token",
                    "apiKey",
                    "api_key",
                    "key",
                    "QURIVS_LLM_API_KEY",
                ],
            )
        });

        let access_token = extract_str_any(scope, &["accessToken", "access_token", "token"])
            .or_else(|| extract_str_any(root, &["accessToken", "access_token", "token"]))
            .map(|s| clean_token(&s))
            .filter(|s| !s.is_empty());

        let refresh_token = extract_str_any(scope, &["refreshToken", "refresh_token"])
            .or_else(|| extract_str_any(root, &["refreshToken", "refresh_token"]))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let expires_at = extract_i64_any(scope, &["expiresAt", "expires_at"])
            .or_else(|| extract_i64_any(root, &["expiresAt", "expires_at"]));

        let llm_key = primary
            .map(|s| clean_token(&s))
            .filter(|s| !s.is_empty())
            .or_else(|| access_token.clone())?;

        let user_obj = scope
            .get("user")
            .or_else(|| scope.get("userInfo"))
            .or_else(|| root.get("user"))
            .or_else(|| root.get("userInfo"));

        let user_id = user_obj
            .and_then(|u| extract_id_any(u, &["id", "userId", "user_id", "uid"]))
            .or_else(|| extract_id_any(scope, &["userId", "user_id", "uid"]))
            .or_else(|| extract_id_any(root, &["userId", "user_id", "uid"]));

        let display_name = user_obj
            .and_then(|u| extract_str_any(u, &["nickname", "name", "username", "phone", "email"]))
            .or_else(|| {
                extract_str_any(scope, &["nickname", "name", "username", "phone", "email"])
            });

        Some(Self {
            llm_key,
            access_token,
            refresh_token,
            expires_at,
            user_id,
            display_name,
        })
    }
}

fn clean_token(raw: &str) -> String {
    let mut s = raw.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s = s[1..s.len() - 1].trim();
    }
    super::common::strip_bearer(s)
}

fn parse_yaml_llm_api_key(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('-').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key_name = k.trim().trim_matches(|c| c == '"' || c == '\'');
        if key_name.eq_ignore_ascii_case("QURIVS_LLM_API_KEY") {
            let mut val = v.trim();
            if !(val.starts_with('"') || val.starts_with('\'')) {
                if let Some((before_comment, _)) = val.split_once(" #") {
                    val = before_comment.trim();
                }
            }
            let cleaned = clean_token(val);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn extract_str_any(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn extract_i64_any(v: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        match v.get(k) {
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i);
                }
                if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    return Some(f.round() as i64);
                }
            }
            Some(Value::String(s)) => {
                let t = s.trim();
                if let Ok(i) = t.parse::<i64>() {
                    return Some(i);
                }
                if let Ok(f) = t.parse::<f64>() {
                    if f.is_finite() {
                        return Some(f.round() as i64);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_id_any(v: &Value, keys: &[&str]) -> Option<String> {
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

/// 组装发往 QuWork 上游的标准请求头：
/// - `Authorization: Bearer <llm_key>`
/// - `X-QurWork-Env: prod`
/// - `X-QurWork-Version: 1.7.5`
pub fn build_headers(raw_key: &str) -> Vec<(String, String)> {
    let creds = QuworkCredentials::parse(raw_key);
    vec![
        ("Authorization".into(), format!("Bearer {}", creds.llm_key)),
        ("X-QurWork-Env".into(), "prod".into()),
        ("X-QurWork-Version".into(), QURWORK_VERSION.into()),
    ]
}

/// 清洗发往 QuWork 上游的 Chat Completions 请求体：
/// - 将 `messages[].role == "developer"` 重写为 `"system"`；
/// - `kimi-k3`：同时移除 `thinking` 与 `reasoning_effort`；
/// - 其余模型若 `reasoning_effort` 为 `"off"` / `"none"`，移除该字段并设置
///   `"thinking": {"type": "disabled"}`（绝不向 QuWork 发送 `reasoning_effort: "off"/"none"`）；
/// - `glm*` 模型：移除 `reasoning_effort`（仅支持 `thinking`）。
pub fn sanitize_chat_body(model: &str, body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if msg
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.eq_ignore_ascii_case("developer"))
            {
                if let Some(m) = msg.as_object_mut() {
                    m.insert("role".into(), Value::String("system".into()));
                }
            }
        }
    }

    let model_lower = model.trim().to_ascii_lowercase();
    let bare = model_lower.rsplit('/').next().unwrap_or(&model_lower);
    let is_kimi_k3 =
        bare == "kimi-k3" || bare.starts_with("kimi-k3-") || bare.starts_with("kimi-k3.");
    let is_glm = bare.starts_with("glm");

    if is_kimi_k3 {
        obj.remove("thinking");
        obj.remove("reasoning_effort");
        obj.remove("enable_thinking");
        return;
    }

    let enable_thinking = obj.remove("enable_thinking").and_then(|v| v.as_bool());
    let enable_thinking_false = enable_thinking == Some(false);
    let enable_thinking_true = enable_thinking == Some(true);

    let effort_str = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let effort_off = effort_str
        .as_deref()
        .is_some_and(|s| matches!(s, "off" | "none" | "disabled"));
    let effort_on = effort_str
        .as_deref()
        .is_some_and(|s| matches!(s, "minimal" | "low" | "medium" | "high" | "xhigh" | "max"));

    if effort_off || enable_thinking_false {
        obj.remove("reasoning_effort");
        obj.insert("thinking".into(), json!({ "type": "disabled" }));
    } else if is_glm {
        obj.remove("reasoning_effort");
        if effort_on || enable_thinking_true {
            obj.insert("thinking".into(), json!({ "type": "enabled" }));
        }
    } else if enable_thinking_true {
        obj.insert("thinking".into(), json!({ "type": "enabled" }));
    }
}

/// 识别 QuWork 上游错误：
/// - HTTP `401`/`403` → `UpstreamKind::Auth`
/// - HTTP `402` 或错误体提示积分/额度不足 → `UpstreamKind::Quota`
/// - HTTP `429` → `UpstreamKind::RateLimit`（若错误体明确提示积分/额度不足则归类为 `Quota`）
pub fn classify_quwork_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    if status == 401 || status == 403 {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            status,
            format!(
                "QuWork 账号「{name}」鉴权失效（HTTP {status}），请重新一键同步 QuWork 桌面端或更新 llmToken"
            ),
        ));
    }

    let is_normal_completion = body.trim().starts_with('{')
        && serde_json::from_str::<Value>(body)
            .ok()
            .is_some_and(|v| v.get("choices").is_some());

    if !is_normal_completion
        && (status == 402
            || (status >= 400 && mentions_quota(body))
            || (status == 200 && has_error_envelope_with_quota(body)))
    {
        let code = if status >= 400 { status } else { 402 };
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            code,
            format!(
                "QuWork 账号「{name}」积分或额度不足（HTTP {code}），请检查账号余额或切换其他账号"
            ),
        ));
    }

    if status == 429 {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("QuWork 账号「{name}」触发上游限流（HTTP 429），请稍后重试"),
        ));
    }

    None
}

fn mentions_quota(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    body.contains("积分不足")
        || body.contains("额度不足")
        || body.contains("余额不足")
        || body.contains("配额不足")
        || lower.contains("insufficient_quota")
        || lower.contains("quota_exceeded")
        || lower.contains("quota exceeded")
        || lower.contains("insufficient credits")
        || lower.contains("insufficient balance")
        || lower.contains("out of credits")
}

fn has_error_envelope_with_quota(body: &str) -> bool {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    let is_err = v.get("error").is_some()
        || v.get("code")
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0);
    is_err && mentions_quota(body)
}

// ---------- 本机 QuWork 桌面客户端探测与一键导入 ----------

/// 本机 QuWork 桌面客户端探测结果（只读，不泄露明文凭证）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuworkLocalProbe {
    pub present: bool,
    pub source: Option<String>,
    pub path: Option<String>,
    pub user_id: Option<String>,
    pub display_name: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
struct DiscoveredQuworkSession {
    creds: QuworkCredentials,
    raw_session_json: Option<String>,
    source: &'static str,
    path: PathBuf,
}

impl DiscoveredQuworkSession {
    fn to_stored_secret(&self) -> String {
        if let Some(ref raw) = self.raw_session_json {
            let t = raw.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        self.creds.llm_key.clone()
    }
}

fn quwork_sqlite_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = super::common::user_home_dir()?;
        Some(home.join("Library/Application Support/qurwork-desktop/qurwork-desktop.sqlite"))
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from)?;
        Some(
            appdata
                .join("qurwork-desktop")
                .join("qurwork-desktop.sqlite"),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let home = super::common::user_home_dir()?;
        Some(home.join(".config/qurwork-desktop/qurwork-desktop.sqlite"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

fn quwork_credentials_yaml_path() -> Option<PathBuf> {
    let home = super::common::user_home_dir()?;
    Some(
        home.join(".qurwork-desktop-dsh")
            .join(".dsh")
            .join(".credentials.yaml"),
    )
}

fn read_session_from_sqlite_raw(path: &Path) -> Option<(QuworkCredentials, String)> {
    if !path.is_file() {
        return None;
    }
    // 连同 -wal / -shm 拷贝至独立临时目录后再只读打开，避免桌面端锁库与遗漏 WAL 未落盘事务。
    let copy = super::common::TempSqliteCopy::copy_from(path, "aetherhub-quwork").ok()?;
    let conn = Connection::open_with_flags(
        &copy.db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;

    let primary_sql =
        "SELECT session_json FROM auth_session WHERE id = 1 AND schema_version = 2 AND length(session_json) <= 262144";
    let fallback_sql = "SELECT session_json FROM auth_session ORDER BY id DESC LIMIT 1";

    let raw_json = conn
        .query_row(primary_sql, [], |r| r.get::<_, String>(0))
        .ok()
        .or_else(|| {
            conn.query_row(fallback_sql, [], |r| r.get::<_, String>(0))
                .ok()
        })?;

    if raw_json.len() > MAX_SESSION_JSON_BYTES {
        return None;
    }
    let creds = QuworkCredentials::parse(&raw_json);
    (!creds.llm_key.is_empty()).then_some((creds, raw_json))
}

#[cfg(test)]
fn read_session_from_sqlite(path: &Path) -> Option<QuworkCredentials> {
    read_session_from_sqlite_raw(path).map(|(c, _)| c)
}

fn read_session_from_yaml(path: &Path) -> Option<QuworkCredentials> {
    if !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let key = parse_yaml_llm_api_key(&text)?;
    Some(QuworkCredentials {
        llm_key: key,
        access_token: None,
        refresh_token: None,
        expires_at: None,
        user_id: None,
        display_name: None,
    })
}

fn discover_local_quwork_session() -> (Option<PathBuf>, Option<DiscoveredQuworkSession>) {
    let mut detected_path: Option<PathBuf> = None;

    if let Some(sqlite_path) = quwork_sqlite_path() {
        if sqlite_path.is_file() {
            detected_path = Some(sqlite_path.clone());
            if let Some((creds, raw_json)) = read_session_from_sqlite_raw(&sqlite_path) {
                return (
                    detected_path,
                    Some(DiscoveredQuworkSession {
                        creds,
                        raw_session_json: Some(raw_json),
                        source: "sqlite",
                        path: sqlite_path,
                    }),
                );
            }
        }
    }

    if let Some(yaml_path) = quwork_credentials_yaml_path() {
        if yaml_path.is_file() {
            if detected_path.is_none() {
                detected_path = Some(yaml_path.clone());
            }
            if let Some(creds) = read_session_from_yaml(&yaml_path) {
                return (
                    detected_path,
                    Some(DiscoveredQuworkSession {
                        creds,
                        raw_session_json: None,
                        source: "credentials_yaml",
                        path: yaml_path,
                    }),
                );
            }
        }
    }

    (detected_path, None)
}

/// 探测本机是否已安装并登录 QuWork 桌面客户端（只读探测，绝不返回明文密钥）。
pub fn probe_local_quwork() -> QuworkLocalProbe {
    let (detected_path, found) = discover_local_quwork_session();
    if let Some(sess) = found {
        let who = sess
            .creds
            .display_name
            .as_deref()
            .or(sess.creds.user_id.as_deref())
            .map(|s| format!("（账号：{s}）"))
            .unwrap_or_default();
        return QuworkLocalProbe {
            present: true,
            source: Some(sess.source.to_string()),
            path: Some(sess.path.display().to_string()),
            user_id: sess.creds.user_id,
            display_name: sess.creds.display_name,
            message: format!("已检测到本机 QuWork 桌面端凭证{who}，可一键同步接入"),
        };
    }

    if let Some(path) = detected_path {
        QuworkLocalProbe {
            present: true,
            source: None,
            path: Some(path.display().to_string()),
            user_id: None,
            display_name: None,
            message: "已检测到本机 QuWork 桌面端数据文件，但尚未发现有效登录凭证，请先在 QuWork 桌面端登录账号".into(),
        }
    } else {
        QuworkLocalProbe {
            present: false,
            source: None,
            path: None,
            user_id: None,
            display_name: None,
            message: "未检测到本机 QuWork 桌面客户端数据文件（请先安装并登录 QuWork 桌面端）"
                .into(),
        }
    }
}

/// 提取微服 QuWork 稳定账号身份（`user_id` / `uid` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = QuworkCredentials::parse(secret_payload);
    if let Some(uid) = creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(uid.to_string());
    }
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let scope = v
                .get("data")
                .filter(|x| x.is_object())
                .or_else(|| v.get("session").filter(|x| x.is_object()))
                .unwrap_or(&v);
            for key in ["user_id", "userId", "uid", "email"] {
                if let Some(val) = scope
                    .get(key)
                    .or_else(|| scope.get("user").and_then(|u| u.get(key)))
                    .or_else(|| v.get(key))
                {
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
    creds
        .access_token
        .as_deref()
        .and_then(super::common::jwt_claim_identity)
        .or_else(|| super::common::jwt_claim_identity(&creds.llm_key))
}

/// 从本机 QuWork 桌面客户端一键读取登录凭证，按账号身份创建或更新号池账号。
pub fn import_local_quwork(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let (_, found) = discover_local_quwork_session();
    let sess = found.ok_or_else(|| {
        AppError::invalid(
            "未在本机 QuWork 桌面端检测到有效登录凭证（qurwork-desktop.sqlite / .credentials.yaml）。",
        )
        .with_hint("请先安装并登录 QuWork 桌面客户端，然后重试一键同步。")
    })?;

    let stored = sess.to_stored_secret();
    let identity = extract_account_identity(&stored);
    let suffix = sess
        .creds
        .display_name
        .as_deref()
        .or(identity.as_deref())
        .and_then(super::common::short_identity_suffix);

    let effective_base_name = if identity.is_some() {
        LOCAL_PROVIDER_NAME.to_string()
    } else {
        let all = key_providers::list(db).unwrap_or_default();
        let existing_same_key = all.iter().find(|p| {
            if p.api_format != ApiFormat::Quwork {
                return false;
            }
            secrets
                .get(&aetherhub_store::keys::key_provider_secret(&p.id))
                .ok()
                .flatten()
                .is_some_and(|s| {
                    extract_account_identity(s.expose()).is_none()
                        && QuworkCredentials::parse(s.expose()).llm_key == sess.creds.llm_key
                })
        });
        if let Some(found) = existing_same_key {
            found.name.clone()
        } else {
            let default_owned_by_identified = all.iter().any(|p| {
                p.api_format == ApiFormat::Quwork
                    && p.name.eq_ignore_ascii_case(LOCAL_PROVIDER_NAME)
                    && secrets
                        .get(&aetherhub_store::keys::key_provider_secret(&p.id))
                        .ok()
                        .flatten()
                        .and_then(|s| extract_account_identity(s.expose()))
                        .is_some()
            });
            if default_owned_by_identified {
                let all_names: Vec<String> = all.iter().map(|p| p.name.clone()).collect();
                super::common::next_unused_name(&all_names, LOCAL_PROVIDER_NAME)
            } else {
                LOCAL_PROVIDER_NAME.to_string()
            }
        }
    };

    super::common::upsert_local_pool_provider_with_identity(
        db,
        secrets,
        &effective_base_name,
        suffix.as_deref(),
        WEBSITE,
        DEFAULT_BASE_URL,
        ApiFormat::Quwork,
        stored,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

pub(crate) fn should_resync_local_quwork(
    auto_resync_local: bool,
    provider_name: &str,
    current_user_id: Option<&str>,
    local_user_id: Option<&str>,
) -> bool {
    if !auto_resync_local {
        return false;
    }
    let cur = current_user_id.map(str::trim).filter(|s| !s.is_empty());
    let loc = local_user_id.map(str::trim).filter(|s| !s.is_empty());
    match (cur, loc) {
        (Some(c), Some(l)) => c.eq_ignore_ascii_case(l),
        // 库内账号已绑定明确身份（如 SQLite session_json 含 user_id）时，
        // 拒绝无身份匿名本地凭证（如 .credentials.yaml）回写，避免跨号覆盖 `"QuWork 桌面端-*"` 并抹掉 user_id / access_token。
        (Some(_), None) => false,
        (None, Some(_)) | (None, None) => provider_name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

fn check_keepalive_2xx_response(content_type: &str, body: &str) -> std::result::Result<(), String> {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return Err("返回 text/html 页面".into());
    }
    let trimmed = body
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
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.get("success").and_then(Value::as_bool) == Some(false) {
                return Err("JSON 响应声明 success=false".into());
            }
            let has_error_field = v.get("error").is_some_and(|e| match e {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.trim().is_empty(),
                Value::Object(m) => !m.is_empty(),
                Value::Array(a) => !a.is_empty(),
                _ => true,
            });
            if has_error_field {
                return Err("JSON 响应包含 error 字段".into());
            }
            for key in ["code", "errorCode"] {
                if let Some(node) = v.get(key) {
                    let nonzero = match node {
                        Value::Number(n) => n.as_i64().is_some_and(|c| c != 0),
                        Value::String(s) => {
                            let t = s.trim();
                            !t.is_empty() && t != "0"
                        }
                        _ => false,
                    };
                    if nonzero {
                        return Err(format!("JSON 响应业务错误 {key}={node}"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// QuWork 保活：优先发送轻量只读 `/models` 心跳校验登录态；
/// 仅当心跳返回 `401`/`403` 且开启自动重同步，并且该账号为本机桌面端或与本机 `user_id` 精确匹配时，
/// 才从本机 SQLite/YAML 回补新凭证，绝不覆盖健康的非本机多号。
pub async fn keepalive_quwork(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取 QuWork 凭证失败".into());
    };
    let current_raw = secret.expose().trim().to_string();
    let current = QuworkCredentials::parse(&current_raw);

    if current.llm_key.is_empty() {
        return super::PoolKeepaliveOutcome::Skipped("QuWork llmToken 为空".into());
    }

    let current_identity = extract_account_identity(&current_raw);

    let url = key_providers::endpoint(&provider.base_url, ApiFormat::Quwork, Endpoint::Models);
    let client = crate::outbound::http_client_for_account(&format!("quwork:{}", provider.id));
    let mut req = client.get(&url).timeout(Duration::from_secs(15));
    for (k, v) in build_headers(&current_raw) {
        req = req.header(k, v);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = resp.text().await.unwrap_or_default();
                if let Err(reason) = check_keepalive_2xx_response(&content_type, &body) {
                    return super::PoolKeepaliveOutcome::Skipped(format!(
                        "QuWork「{}」保活接口返回异常 2xx 响应：{reason}",
                        provider.name
                    ));
                }
                return super::PoolKeepaliveOutcome::HeartbeatOk;
            }
            if (status == 401 || status == 403)
                && auto_resync_local
                && (provider.name.starts_with(LOCAL_PROVIDER_NAME) || current_identity.is_some())
            {
                let (_, found) = discover_local_quwork_session();
                if let Some(sess) = found {
                    let local_secret = sess.to_stored_secret();
                    let local_identity = extract_account_identity(&local_secret);
                    if should_resync_local_quwork(
                        auto_resync_local,
                        &provider.name,
                        current_identity.as_deref(),
                        local_identity.as_deref(),
                    ) && super::common::provider_matches_local_identity(
                        secrets,
                        provider,
                        &local_secret,
                        extract_account_identity,
                    ) && !sess.creds.llm_key.is_empty()
                        && sess.creds.llm_key != current.llm_key
                        && super::persist_provider_secret(secrets, &provider.id, &local_secret)
                            .is_ok()
                    {
                        return super::PoolKeepaliveOutcome::ResyncedLocal;
                    }
                }
            }
            super::PoolKeepaliveOutcome::Skipped(format!(
                "QuWork「{}」保活接口返回 HTTP {status}",
                provider.name
            ))
        }
        Err(err) => super::PoolKeepaliveOutcome::Skipped(format!("QuWork 保活请求网络失败：{err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raw_json_and_yaml_credentials() {
        let raw = QuworkCredentials::parse("Bearer qw_raw_key_123");
        assert_eq!(raw.llm_key, "qw_raw_key_123");

        let json_llm = QuworkCredentials::parse(
            r#"{"llmToken":"qw_llm_tok","accessToken":"qw_acc_tok","refreshToken":"qw_rt_1","expiresAt":1800000000,"user":{"id":"u100","nickname":"Tester"}}"#,
        );
        assert_eq!(json_llm.llm_key, "qw_llm_tok");
        assert_eq!(json_llm.access_token.as_deref(), Some("qw_acc_tok"));
        assert_eq!(json_llm.refresh_token.as_deref(), Some("qw_rt_1"));
        assert_eq!(json_llm.expires_at, Some(1_800_000_000));
        assert_eq!(json_llm.user_id.as_deref(), Some("u100"));
        assert_eq!(json_llm.display_name.as_deref(), Some("Tester"));

        let json_snake = QuworkCredentials::parse(
            r#"{"llm_token":"qw_s","refresh_token":"qw_rt_2","expires_at":1900000000000}"#,
        );
        assert_eq!(json_snake.refresh_token.as_deref(), Some("qw_rt_2"));
        assert_eq!(json_snake.expires_at, Some(1_900_000_000_000));

        let json_fallback = QuworkCredentials::parse(r#"{"access_token":"qw_fallback_acc"}"#);
        assert_eq!(json_fallback.llm_key, "qw_fallback_acc");

        let yaml = QuworkCredentials::parse(
            "# QuWork credentials\nOTHER_KEY: foo\nQURIVS_LLM_API_KEY: \"qw_yaml_key_888\"\n",
        );
        assert_eq!(yaml.llm_key, "qw_yaml_key_888");
    }

    #[test]
    fn build_headers_sets_required_quwork_headers() {
        let headers = build_headers(r#"{"llmToken":"qw_key_42"}"#);
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Authorization"), Some("Bearer qw_key_42"));
        assert_eq!(get("X-QurWork-Env"), Some("prod"));
        assert_eq!(get("X-QurWork-Version"), Some(QURWORK_VERSION));
    }

    #[test]
    fn sanitize_chat_body_enforces_quwork_model_rules() {
        // 1. 普通模型遇到 reasoning_effort: "off" -> 移除并改为 thinking: {type: disabled}
        let mut ds = json!({
            "model": "deepseek-v4-pro",
            "reasoning_effort": "off",
            "messages": [
                {"role": "developer", "content": "sys"},
                {"role": "user", "content": "hi"}
            ]
        });
        sanitize_chat_body("deepseek-v4-pro", &mut ds);
        assert_eq!(ds["messages"][0]["role"], "system");
        assert!(ds.get("reasoning_effort").is_none());
        assert_eq!(ds["thinking"], json!({"type": "disabled"}));

        // 2. GLM 模型始终移除 reasoning_effort，仅保留 thinking
        let mut glm = json!({
            "model": "glm-5.3-flash",
            "reasoning_effort": "high",
            "thinking": {"type": "enabled"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        sanitize_chat_body("glm-5.3-flash", &mut glm);
        assert!(glm.get("reasoning_effort").is_none());
        assert_eq!(glm["thinking"], json!({"type": "enabled"}));

        // 3. kimi-k3 同时移除 thinking 与 reasoning_effort 与 enable_thinking
        let mut kimi = json!({
            "model": "kimi-k3",
            "reasoning_effort": "none",
            "thinking": {"type": "disabled"},
            "enable_thinking": false,
            "messages": [{"role": "developer", "content": "rules"}]
        });
        sanitize_chat_body("kimi-k3", &mut kimi);
        assert_eq!(kimi["messages"][0]["role"], "system");
        assert!(kimi.get("reasoning_effort").is_none());
        assert!(kimi.get("thinking").is_none());
        assert!(kimi.get("enable_thinking").is_none());

        // 4. enable_thinking: false -> 转为 thinking: {type: disabled} 并删除 enable_thinking
        let mut ds_disable = json!({
            "model": "deepseek-v4-pro",
            "enable_thinking": false,
            "messages": [{"role": "user", "content": "hi"}]
        });
        sanitize_chat_body("deepseek-v4-pro", &mut ds_disable);
        assert!(ds_disable.get("enable_thinking").is_none());
        assert_eq!(ds_disable["thinking"], json!({"type": "disabled"}));

        // 4b. enable_thinking: true -> 始终删除 enable_thinking 并映射为 thinking: {type: enabled}（kimi-k3 除外）
        let mut ds_enable = json!({
            "model": "deepseek-v4-pro",
            "enable_thinking": true,
            "messages": [{"role": "user", "content": "hi"}]
        });
        sanitize_chat_body("deepseek-v4-pro", &mut ds_enable);
        assert!(ds_enable.get("enable_thinking").is_none());
        assert_eq!(ds_enable["thinking"], json!({"type": "enabled"}));

        let mut kimi_enable = json!({
            "model": "kimi-k3",
            "enable_thinking": true,
            "messages": [{"role": "user", "content": "hi"}]
        });
        sanitize_chat_body("kimi-k3", &mut kimi_enable);
        assert!(kimi_enable.get("enable_thinking").is_none());
        assert!(kimi_enable.get("thinking").is_none());

        // 5. GLM 模型收到 reasoning_effort = low/medium/high/xhigh/max -> 转为 thinking: {type: enabled}
        for eff in ["low", "medium", "high", "xhigh", "max"] {
            let mut glm_eff = json!({
                "model": "glm-5.3-flash",
                "reasoning_effort": eff,
                "messages": [{"role": "user", "content": "hi"}]
            });
            sanitize_chat_body("glm-5.3-flash", &mut glm_eff);
            assert!(glm_eff.get("reasoning_effort").is_none(), "eff={eff}");
            assert_eq!(glm_eff["thinking"], json!({"type": "enabled"}), "eff={eff}");
        }
    }

    #[test]
    fn classify_quwork_error_handles_auth_quota_and_ratelimit() {
        let auth = classify_quwork_error("qw-1", 401, "unauthorized").unwrap();
        assert_eq!(auth.kind, UpstreamKind::Auth);
        assert_eq!(auth.status, 401);

        let forbidden = classify_quwork_error("qw-1", 403, "forbidden").unwrap();
        assert_eq!(forbidden.kind, UpstreamKind::Auth);
        assert_eq!(forbidden.status, 403);

        let quota =
            classify_quwork_error("qw-1", 429, r#"{"error":{"message":"当前账号积分不足"}}"#)
                .unwrap();
        assert_eq!(quota.kind, UpstreamKind::Quota);

        let rl = classify_quwork_error(
            "qw-1",
            429,
            r#"{"error":{"message":"rate limit exceeded"}}"#,
        )
        .unwrap();
        assert_eq!(rl.kind, UpstreamKind::RateLimit);
        assert_eq!(rl.status, 429);
    }

    #[test]
    fn reads_session_from_sqlite_and_yaml_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("qurwork-desktop.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE auth_session (id INTEGER PRIMARY KEY, schema_version INTEGER, session_json TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO auth_session (id, schema_version, session_json) VALUES (1, 2, ?1)",
                [r#"{"llmToken":"qw_db_token_99","user":{"id":"u99","name":"Alice"}}"#],
            )
            .unwrap();
        }
        let creds = read_session_from_sqlite(&db_path).expect("should read sqlite session");
        assert_eq!(creds.llm_key, "qw_db_token_99");
        assert_eq!(creds.user_id.as_deref(), Some("u99"));
        assert_eq!(creds.display_name.as_deref(), Some("Alice"));

        let yaml_path = dir.path().join(".credentials.yaml");
        std::fs::write(&yaml_path, "QURIVS_LLM_API_KEY: 'qw_yaml_fallback_77'\n").unwrap();
        let yaml_creds = read_session_from_yaml(&yaml_path).expect("should read yaml fallback");
        assert_eq!(yaml_creds.llm_key, "qw_yaml_fallback_77");

        // WAL 模式未 checkpoint 的最新 llmToken 也能被 TempSqliteCopy 连同 -wal/-shm 一并读出
        let wal_db_path = dir.path().join("qurwork-wal.sqlite");
        let wal_conn = Connection::open(&wal_db_path).unwrap();
        wal_conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        wal_conn
            .execute(
                "CREATE TABLE auth_session (id INTEGER PRIMARY KEY, schema_version INTEGER, session_json TEXT)",
                [],
            )
            .unwrap();
        wal_conn
            .execute(
                "INSERT INTO auth_session (id, schema_version, session_json) VALUES (1, 2, ?1)",
                [r#"{"llmToken":"qw_wal_live_token","accessToken":"qw_wal_acc"}"#],
            )
            .unwrap();
        // 故意保持 wal_conn 打开不 checkpoint，验证复制 -wal/-shm 可读取热数据
        let (wal_creds, raw_json) =
            read_session_from_sqlite_raw(&wal_db_path).expect("should read live WAL session");
        assert_eq!(wal_creds.llm_key, "qw_wal_live_token");
        assert!(raw_json.contains("qw_wal_acc"));
        drop(wal_conn);
    }

    #[test]
    fn quwork_resync_guard_blocks_unrelated_multi_accounts() {
        assert!(should_resync_local_quwork(
            true,
            LOCAL_PROVIDER_NAME,
            None,
            Some("u1")
        ));
        assert!(should_resync_local_quwork(
            true,
            "QuWork-2",
            Some("u1"),
            Some("u1")
        ));
        assert!(!should_resync_local_quwork(
            true,
            "QuWork-2",
            Some("u2"),
            Some("u1")
        ));
        assert!(!should_resync_local_quwork(
            true,
            "QuWork-2",
            None,
            Some("u1")
        ));
        assert!(!should_resync_local_quwork(true, "QuWork-2", None, None));
        assert!(!should_resync_local_quwork(
            false,
            LOCAL_PROVIDER_NAME,
            Some("u1"),
            Some("u1")
        ));
        // P2-11: 库内已有明确身份（SQLite session_json）时，绝不允许匿名 YAML（None 身份）覆盖
        assert!(!should_resync_local_quwork(
            true,
            LOCAL_PROVIDER_NAME,
            Some("u1"),
            None
        ));
        assert!(!should_resync_local_quwork(
            true,
            "QuWork 桌面端-Alice",
            Some("u1"),
            None
        ));
        let stored_id = extract_account_identity(
            r#"{"llmToken":"qw_old","accessToken":"acc_1","user":{"id":"u100","nickname":"Alice"}}"#,
        );
        let yaml_id = extract_account_identity("qw_yaml_only_key");
        assert_eq!(stored_id.as_deref(), Some("u100"));
        assert_eq!(yaml_id, None);
        assert!(!should_resync_local_quwork(
            true,
            "QuWork 桌面端-Alice",
            stored_id.as_deref(),
            yaml_id.as_deref()
        ));
    }

    #[test]
    fn keepalive_2xx_rejects_html_and_json_business_errors() {
        assert!(check_keepalive_2xx_response(
            "application/json",
            r#"{"object":"list","data":[{"id":"deepseek-v4-pro"}]}"#
        )
        .is_ok());
        assert!(check_keepalive_2xx_response(
            "application/json",
            r#"{"code":0,"success":true,"data":[]}"#
        )
        .is_ok());
        assert!(check_keepalive_2xx_response(
            "text/html; charset=utf-8",
            "<div>please login</div>"
        )
        .is_err());
        assert!(check_keepalive_2xx_response(
            "text/plain",
            "  <!DOCTYPE html><html><body>Login</body></html>"
        )
        .is_err());
        assert!(check_keepalive_2xx_response(
            "application/octet-stream",
            "<html><body>Error</body></html>"
        )
        .is_err());
        assert!(check_keepalive_2xx_response(
            "application/json",
            r#"{"code":401,"message":"token expired"}"#
        )
        .is_err());
        assert!(check_keepalive_2xx_response(
            "application/json",
            r#"{"error":{"message":"invalid api key"}}"#
        )
        .is_err());
        assert!(check_keepalive_2xx_response(
            "application/json",
            r#"{"success":false,"message":"session expired"}"#
        )
        .is_err());
    }

    #[tokio::test]
    async fn keepalive_quwork_rejects_html_and_business_error_on_http_200() {
        use aetherhub_store::key_providers::{AuthField, KeyProviderInput};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Request 1: HTTP 200 HTML login page
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "<!DOCTYPE html><html><body>Login Required</body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            // Request 2: HTTP 200 JSON business error
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"code":40100,"success":false,"message":"invalid token"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "qw-ka-test".into(),
                website: None,
                base_url: format!("http://{addr}/v1"),
                api_format: ApiFormat::Quwork,
                auth_field: AuthField::AuthToken,
                models: vec!["deepseek-v4-pro".into()],
                enabled: Some(true),
                api_key: Some(r#"{"llmToken":"qw_tok_1","user":{"id":"u1"}}"#.into()),
            },
        )
        .unwrap();

        let r1 = keepalive_quwork(&db, &secrets, &saved, false).await;
        assert!(
            matches!(r1, super::super::PoolKeepaliveOutcome::Skipped(_)),
            "HTTP 200 HTML page must not return HeartbeatOk, got {r1:?}"
        );
        let r2 = keepalive_quwork(&db, &secrets, &saved, false).await;
        assert!(
            matches!(r2, super::super::PoolKeepaliveOutcome::Skipped(_)),
            "HTTP 200 JSON business error must not return HeartbeatOk, got {r2:?}"
        );
        server.await.unwrap();
    }

    #[test]
    fn quwork_tokenless_json_yields_empty_llm_key() {
        let empty = QuworkCredentials::parse(r#"{"user":{"id":"u1"}}"#);
        assert!(empty.llm_key.is_empty());
        let blank = QuworkCredentials::parse("{}");
        assert!(blank.llm_key.is_empty());
    }
}
