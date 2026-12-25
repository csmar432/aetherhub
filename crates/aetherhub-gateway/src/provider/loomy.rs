//! 科大讯飞 Loomy 桌面客户端原生协议与本地凭证一键同步适配。
//!
//! 协议要点：
//! - 上游接口为 OpenAI 兼容格式（默认 `https://loomyad.xunfei.cn/api/v1/chat/completions`）；
//! - 鉴权需同时携带 `Authorization: Bearer <session>` 与 `token: <session>` 双头，
//!   若凭证含 `userid` 则额外附带 `X-User-Id`；
//! - **关键约束**：每次请求必须携带合法 W3C `traceparent`
//!   （`00-<32位小写hex>-<16位小写hex>-01`），缺失会导致 Loomy 上游直接挂起无响应；
//! - 请求体需将 `developer` 角色重写为 `system`，保留 Loomy 原生支持的 OpenAI snake_case
//!   `reasoning_effort`（`"none"` / `"low"` / `"medium"` / `"high"` / `"xhigh"`），不再重写为
//!   `reasoningEffort` 或向用户消息注入 `"/no_think "`；
//! - 业务错误识别：HTTP `401`/`403` 或 JSON 业务码 `100002` / `"100002"` / `"020002"`
//!   判定为鉴权失效，HTTP `402` 或 JSON/SSE `code == "402"` 或积分/余额不足提示判定为额度耗尽
//!   （每日 04:00 重置），HTTP `429` 判定为限流；
//! - 原生讯飞账号登录（`account.xfinfr.com` HMAC-SHA1 签名）：支持手机号短信验证码登录与微信扫码登录。

use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::Engine as _;
use rand::Rng;
use regex::Regex;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

pub const DEFAULT_ORIGIN: &str = "https://loomyad.xunfei.cn";
pub const DEFAULT_BASE_URL: &str = "https://loomyad.xunfei.cn/api/v1";
pub const ACCOUNT_BASE_URL: &str = "https://account.xfinfr.com";
pub const WEBSITE: &str = "https://loomy.xunfei.cn";
pub const LOOMY_VERSION: &str = "0.9.39";
pub const LOCAL_PROVIDER_NAME: &str = "Loomy 桌面端";

const ACCOUNT_APP_ID: &str = "GM3LOOMY";
const ACCOUNT_ACCESS_KEY_ID: &str = "2thryby66wxi53sk";
const ACCOUNT_ACCESS_KEY_SECRET: &str = "zsak6eadrbawz683wf5r3m2snrwj868r";
const LOOMY_SMS_CODE_TTL_SECONDS: i64 = 300;
const LOOMY_SESSION_TTL_SECONDS: i64 = 1_209_600;
const WECHAT_APP_ID: &str = "wx18d60be432287cf8";
const WECHAT_REDIRECT_URI: &str = "https://loomy.xunfei.cn/oauth/wechat/callback";
const WECHAT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Loomy 桌面端内置常用模型清单（含 OSS 实测可用模型，用户导入后可继续增删自定义模型）。
pub const SEED_MODELS: &[&str] = &[
    "deepseek-v4-flash-0731",
    "MiniMax-M3",
    "Kimi-k2.6",
    "qwen-3.8-max",
    "GLM-5.3-Flash",
    "qwen3.8-flash",
    "spark-x",
    "mimo-v2.5",
    "spark-x2.6",
    "deepseek-v4.1-flash-1214",
    "Hy4-Flash",
    "auto",
];

/// 解析后的 Loomy 凭证结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoomyCredentials {
    pub session: String,
    #[serde(default)]
    pub userid: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
}

impl LoomyCredentials {
    /// 解析原始凭证字符串：
    /// - 支持裸 `session` 令牌（自动剥离可选 `Bearer ` 前缀）；
    /// - 支持 JSON 对象 `{"session":"...","userid":"...","phone":"..."}`（兼容嵌套 `state`/`data`/`user` 字段）。
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(parsed) = Self::from_json_value(&v) {
                    return parsed;
                }
                if v.is_object() {
                    return Self {
                        session: String::new(),
                        userid: None,
                        phone: None,
                    };
                }
            }
        }
        Self {
            session: super::common::strip_bearer(trimmed),
            userid: None,
            phone: None,
        }
    }

    fn from_json_value(root: &Value) -> Option<Self> {
        let candidate = root
            .get("state")
            .filter(|v| v.is_object())
            .or_else(|| root.get("data").filter(|v| v.is_object()))
            .unwrap_or(root);

        let session_raw = extract_str_any(
            candidate,
            &[
                "session",
                "sessionToken",
                "session_token",
                "token",
                "accessToken",
                "access_token",
            ],
        )
        .or_else(|| {
            extract_str_any(
                root,
                &[
                    "session",
                    "sessionToken",
                    "session_token",
                    "token",
                    "accessToken",
                    "access_token",
                ],
            )
        })?;

        let session = super::common::strip_bearer(&session_raw);
        if session.is_empty() {
            return None;
        }

        let user_obj = candidate
            .get("user")
            .or_else(|| candidate.get("userInfo"))
            .or_else(|| root.get("user"))
            .or_else(|| root.get("userInfo"));

        let userid = extract_id_any(candidate, &["userid", "userId", "user_id", "uid"])
            .or_else(|| {
                user_obj
                    .and_then(|u| extract_id_any(u, &["userid", "userId", "user_id", "uid", "id"]))
            })
            .or_else(|| extract_id_any(root, &["userid", "userId", "user_id", "uid"]));

        let phone = extract_str_any(
            candidate,
            &["phone", "mobile", "phoneNumber", "phone_number"],
        )
        .or_else(|| {
            user_obj.and_then(|u| {
                extract_str_any(u, &["phone", "mobile", "phoneNumber", "phone_number"])
            })
        })
        .or_else(|| extract_str_any(root, &["phone", "mobile", "phoneNumber", "phone_number"]));

        Some(Self {
            session,
            userid,
            phone,
        })
    }

    /// 序列化为入库密钥串：存在 `userid` 或 `phone` 时保存紧凑 JSON 以保留 `X-User-Id` 信息。
    pub fn to_stored_secret(&self) -> String {
        if self.userid.is_none() && self.phone.is_none() {
            return self.session.clone();
        }
        let mut obj = serde_json::Map::new();
        obj.insert("session".into(), Value::String(self.session.clone()));
        if let Some(ref uid) = self.userid {
            obj.insert("userid".into(), Value::String(uid.clone()));
        }
        if let Some(ref phone) = self.phone {
            obj.insert("phone".into(), Value::String(phone.clone()));
        }
        Value::Object(obj).to_string()
    }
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

fn extract_id_any(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        match v.get(k) {
            Some(Value::String(s)) => {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
            Some(Value::Number(n)) => {
                return Some(n.to_string());
            }
            _ => {}
        }
    }
    None
}

/// 生成合法 W3C `traceparent`：`00-<32位小写hex>-<16位小写hex>-01`。
///
/// **关键**：Loomy 上游缺少 `traceparent` 头时会直接挂起无响应，每次请求必须附带。
pub fn new_traceparent() -> String {
    let mut rng = rand::rng();
    let mut trace_id = [0u8; 16];
    let mut span_id = [0u8; 8];
    rng.fill_bytes(&mut trace_id);
    rng.fill_bytes(&mut span_id);
    if trace_id.iter().all(|&b| b == 0) {
        trace_id[15] = 1;
    }
    if span_id.iter().all(|&b| b == 0) {
        span_id[7] = 1;
    }
    format!(
        "00-{}-{}-01",
        super::common::hex_lower(&trace_id),
        super::common::hex_lower(&span_id)
    )
}

/// 组装发往 Loomy 上游的完整请求头：
/// - `Authorization: Bearer <session>`
/// - `token: <session>`
/// - `traceparent: <w3c>`
/// - `loomy-version: 0.9.39`
/// - 可选 `X-User-Id: <userid>`
pub fn build_headers(raw_key: &str) -> Vec<(String, String)> {
    let creds = LoomyCredentials::parse(raw_key);
    let mut headers = vec![
        ("Authorization".into(), format!("Bearer {}", creds.session)),
        ("token".into(), creds.session),
        ("traceparent".into(), new_traceparent()),
        ("loomy-version".into(), LOOMY_VERSION.into()),
    ];
    if let Some(userid) = creds.userid.filter(|s| !s.trim().is_empty()) {
        headers.push(("X-User-Id".into(), userid));
    }
    headers
}

/// 清洗发往 Loomy 上游的 Chat Completions 请求体：
/// 1. 将 `messages[].role == "developer"` 重写为 `"system"`；
/// 2. Loomy 原生支持 OpenAI snake_case `reasoning_effort`
///    （`"none"` / `"low"` / `"medium"` / `"high"` / `"xhigh"`），完整保留合法值，
///    绝不改写为驼峰 `reasoningEffort`，也绝不向用户消息注入 `"/no_think "`；
/// 3. 将 `enable_thinking: false` / `thinking: false` / `thinking.type == "disabled"`
///    归一化为 `reasoning_effort: "none"`（若尚未显式指定 `reasoning_effort`），并清理不兼容字段。
pub fn sanitize_chat_body(body: &mut Value) {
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

    let raw_effort = obj
        .get("reasoning_effort")
        .or_else(|| obj.get("reasoningEffort"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let thinking_disabled_obj = obj
        .get("thinking")
        .and_then(Value::as_object)
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| {
            t.eq_ignore_ascii_case("disabled")
                || t.eq_ignore_ascii_case("none")
                || t.eq_ignore_ascii_case("off")
        })
        || obj.get("thinking") == Some(&Value::Bool(false));
    let disable_thinking = obj
        .get("enable_thinking")
        .and_then(Value::as_bool)
        .is_some_and(|b| !b)
        || thinking_disabled_obj;

    // 清理 Loomy 不兼容的非标准/驼峰思考字段，但保留标准 snake_case `reasoning_effort`。
    obj.remove("enable_thinking");
    obj.remove("reasoningEffort");
    obj.remove("thinking");

    if let Some(eff) = raw_effort {
        let normalized = match eff.as_str() {
            "none" | "off" | "disabled" => Some("none"),
            "minimal" | "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" | "max" => Some("xhigh"),
            _ => None,
        };
        if let Some(valid) = normalized {
            obj.insert("reasoning_effort".into(), Value::String(valid.into()));
        } else {
            obj.remove("reasoning_effort");
        }
    } else if disable_thinking {
        obj.insert("reasoning_effort".into(), Value::String("none".into()));
    }
}

/// 解析 Loomy `GET /api/v1/models` 响应，支持标准 OpenAI `data[]` 与 `{data: {list: []}}` 两种结构；
/// 当条目包含 `type` 字段时仅保留 `type == "chat"` 的对话模型，并大小写不敏感去重。
pub fn parse_loomy_models(v: &Value) -> Vec<String> {
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("list").and_then(Value::as_array))
                .or_else(|| d.get("models").and_then(Value::as_array))
        })
        .or_else(|| v.get("list").and_then(Value::as_array))
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if seen.insert(s.to_ascii_lowercase()) {
                out.push(s.to_string());
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(ty) = obj.get("type").and_then(Value::as_str).map(str::trim) {
            if !ty.is_empty() && !ty.eq_ignore_ascii_case("chat") {
                continue;
            }
        }
        let id = obj
            .get("id")
            .or_else(|| obj.get("model"))
            .or_else(|| obj.get("model_id"))
            .or_else(|| obj.get("modelId"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(id) = id {
            if seen.insert(id.to_ascii_lowercase()) {
                out.push(id.to_string());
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

fn mentions_loomy_quota(text: &str) -> bool {
    if text.contains("积分不足") || text.contains("余额不足") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("insufficient")
        && (lower.contains("points")
            || lower.contains("point")
            || lower.contains("balance")
            || lower.contains("credits")
            || lower.contains("credit")
            || lower.contains("quota"))
}

fn extract_error_text(v: &Value) -> String {
    let mut parts = Vec::new();
    for ptr in [
        "/message",
        "/msg",
        "/desc",
        "/error/message",
        "/error/msg",
        "/header/message",
    ] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                parts.push(s);
            }
        }
    }
    parts.join(" ")
}

fn classify_loomy_json_value(name: &str, v: &Value) -> Option<UpstreamError> {
    if v.get("choices").is_some() {
        return None;
    }
    if let Some(code) = extract_business_code(v) {
        if matches!(code.as_str(), "100002" | "020002") {
            return Some(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!(
                    "Loomy 账号「{name}」登录会话已失效（业务码 {code}），请重新一键同步 Loomy 桌面端或更新 session 凭证"
                ),
            ));
        }
        if code == "402" {
            return Some(UpstreamError::new(
                UpstreamKind::Quota,
                402,
                format!(
                    "Loomy 账号「{name}」积分不足（业务码 402），每日 04:00 重置，请稍后再试或切换账号"
                ),
            ));
        }
    }
    let has_err_shape = v.get("error").is_some()
        || extract_business_code(v).is_some_and(|c| c != "0" && c != "000000")
        || v.get("msg").is_some()
        || v.get("message").is_some()
        || v.get("desc").is_some();
    if has_err_shape && mentions_loomy_quota(&extract_error_text(v)) {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!(
                "Loomy 账号「{name}」积分或余额不足（HTTP 402），每日 04:00 重置，请稍后再试或切换账号"
            ),
        ));
    }
    None
}

/// 识别 Loomy 上游的 HTTP 与 HTTP 200 JSON/SSE 业务错误：
/// - HTTP `401`/`403` 或 JSON/SSE 业务码 `100002` / `"100002"` / `"020002"` → `UpstreamKind::Auth` (401)
/// - HTTP `402` 或 JSON/SSE 业务码 `402` 或 `积分不足`/`余额不足`/`insufficient` (`points`/`balance`/`credits`) → `UpstreamKind::Quota` (402)
/// - HTTP `429` → `UpstreamKind::RateLimit` (429)
pub fn classify_loomy_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    if status == 401 || status == 403 {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!(
                "Loomy 账号「{name}」登录会话失效（HTTP {status}），请重新一键同步 Loomy 桌面端或更新 session 凭证"
            ),
        ));
    }
    if status == 402 {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!(
                "Loomy 账号「{name}」积分不足（HTTP 402），每日 04:00 重置，请稍后再试或切换账号"
            ),
        ));
    }

    if status == 200 && is_normal_completion_payload(body) {
        return None;
    }

    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(err) = classify_loomy_json_value(name, &v) {
                return Some(err);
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
                if let Some(err) = classify_loomy_json_value(name, &v) {
                    return Some(err);
                }
            }
        }
    }

    if status != 200 && mentions_loomy_quota(trimmed) {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!(
                "Loomy 账号「{name}」积分或余额不足（HTTP {status}），每日 04:00 重置，请稍后再试或切换账号"
            ),
        ));
    }

    if status == 429 {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Loomy 账号「{name}」触发上游限流（HTTP 429），请稍后重试"),
        ));
    }

    None
}

// ---------- 原生讯飞账号 HMAC-SHA1 登录 API（手机短信 + 微信扫码） ----------

/// 微信扫码发起结果（供 Tauri / WebView 展示二维码并进入轮询）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomyWechatQrStart {
    pub uuid: String,
    pub state: String,
    pub qr_url: String,
    pub auth_url: String,
}

/// 微信扫码单次轮询结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomyWechatQrPoll {
    /// `"waiting"` | `"scanned"` | `"confirmed"` | `"need_phone"` | `"cancelled"` | `"expired"` | `"error"`
    pub status: String,
    pub errcode: Option<i64>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<LoomyCredentials>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
}

/// RFC 1321 纯 Rust MD5（零额外 crate 依赖）。
fn md5_digest(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            let off = i * 4;
            *w = u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(tmp.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

fn loomy_content_md5(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    base64::engine::general_purpose::STANDARD.encode(md5_digest(body.as_bytes()))
}

fn escape_rfc3986(value: &str) -> String {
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

fn build_escaped_path(raw_path: &str) -> String {
    let mut clean = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        format!("/{raw_path}")
    };
    if clean.len() > 1 && clean.ends_with('/') {
        clean.pop();
    }
    clean
        .split('/')
        .map(|seg| {
            if seg.is_empty() {
                String::new()
            } else {
                escape_rfc3986(seg)
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn build_escaped_query_string(query: &[(&str, &str)]) -> String {
    query
        .iter()
        .map(|(k, v)| format!("{}={}", escape_rfc3986(k), escape_rfc3986(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn format_rfc1123_gmt(dt: time::OffsetDateTime) -> String {
    let wk = match dt.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    let mon = match dt.month() {
        time::Month::January => "Jan",
        time::Month::February => "Feb",
        time::Month::March => "Mar",
        time::Month::April => "Apr",
        time::Month::May => "May",
        time::Month::June => "Jun",
        time::Month::July => "Jul",
        time::Month::August => "Aug",
        time::Month::September => "Sep",
        time::Month::October => "Oct",
        time::Month::November => "Nov",
        time::Month::December => "Dec",
    };
    format!(
        "{wk}, {:02} {mon} {:04} {:02}:{:02}:{:02} GMT",
        dt.day(),
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// 构造讯飞 `account.xfinfr.com` HMAC-SHA1 待签名规范串：
/// `METHOD\nescapedPath\nescapedQuery\nbase64(md5(body))\ncontentType\nRFC1123Date\nUUIDNonce\n\n`。
pub fn build_account_signing_string(
    method: &str,
    path: &str,
    query: &[(&str, &str)],
    body: &str,
    content_type: &str,
    date: &str,
    nonce: &str,
) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n\n",
        method.to_ascii_uppercase(),
        build_escaped_path(path),
        build_escaped_query_string(query),
        loomy_content_md5(body),
        content_type,
        date,
        nonce
    )
}

/// 计算讯飞 `account.xfinfr.com` HMAC-SHA1 请求签名头（含 `Authorization: account <keyId>:<sig>`、`Date`、`Nonce`、`Content-Type` 与可选 `Content-MD5`）。
pub fn sign_account_headers(
    method: &str,
    path: &str,
    query: &[(&str, &str)],
    body: &str,
    content_type: &str,
    date: &str,
    nonce: &str,
) -> Vec<(String, String)> {
    let string_to_sign =
        build_account_signing_string(method, path, query, body, content_type, date, nonce);
    let key = hmac::Key::new(
        hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        ACCOUNT_ACCESS_KEY_SECRET.as_bytes(),
    );
    let tag = hmac::sign(&key, string_to_sign.as_bytes());
    let sig = base64::engine::general_purpose::STANDARD.encode(tag.as_ref());

    let mut headers = vec![
        (
            "Authorization".to_string(),
            format!("account {ACCOUNT_ACCESS_KEY_ID}:{sig}"),
        ),
        ("Date".to_string(), date.to_string()),
        ("Nonce".to_string(), nonce.to_string()),
        ("Content-Type".to_string(), content_type.to_string()),
    ];
    let md5 = loomy_content_md5(body);
    if !md5.is_empty() {
        headers.push(("Content-MD5".to_string(), md5));
    }
    headers
}

fn build_account_envelope(param: Value) -> Value {
    json!({
        "base": {
            "appid": ACCOUNT_APP_ID,
            "modelid": "Web",
            "version": "1.0.0",
            "devid": "web",
            "ua": "Loomy|Desktop|Electron|macOS",
            "traceid": Uuid::new_v4().simple().to_string(),
        },
        "param": param,
    })
}

fn build_login_http_client(proxy_url: Option<&str>, timeout_secs: u64) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(timeout_secs));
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
        .map_err(|e| AppError::internal(format!("初始化 Loomy 登录客户端失败：{e}")))
}

async fn post_account_api(
    client: &reqwest::Client,
    path: &str,
    param: Value,
    base_override: Option<&str>,
) -> Result<Value> {
    let base = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ACCOUNT_BASE_URL)
        .trim_end_matches('/');
    let body_str = build_account_envelope(param).to_string();
    let date = format_rfc1123_gmt(time::OffsetDateTime::now_utc());
    let nonce = Uuid::new_v4().to_string();
    let signed = sign_account_headers(
        "POST",
        path,
        &[],
        &body_str,
        "application/json",
        &date,
        &nonce,
    );

    let url = format!("{base}{path}");
    let mut req = client.post(&url);
    for (k, v) in signed {
        req = req.header(k, v);
    }
    let resp = req
        .body(body_str)
        .send()
        .await
        .map_err(|e| AppError::network(format!("讯飞账号请求失败（{path}）：{e}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).map_err(|_| {
        AppError::upstream(format!(
            "讯飞账号响应不是合法 JSON（{path}，HTTP {status}）"
        ))
    })?;
    let code = extract_business_code(&parsed).unwrap_or_default();
    if code != "000000" && code != "0" {
        let msg = parsed
            .get("desc")
            .or_else(|| parsed.get("message"))
            .or_else(|| parsed.get("msg"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("讯飞账号业务错误（code={code}）"));
        return Err(AppError::upstream(msg));
    }
    Ok(parsed.get("data").cloned().unwrap_or(Value::Null))
}

async fn trigger_first_login_points(client: &reqwest::Client, creds: &LoomyCredentials) {
    let raw = creds.to_stored_secret();
    let url = format!("{DEFAULT_BASE_URL}/points/first-login");
    let mut req = client
        .post(&url)
        .timeout(Duration::from_secs(8))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    for (k, v) in build_headers(&raw) {
        req = req.header(k, v);
    }
    let _ = req.body("{}").send().await;
}

/// 发送 Loomy 讯飞账号手机短信验证码，返回 `msgid`。
pub async fn sms_send_code(
    phone: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<String> {
    let phone = phone.trim();
    if phone.is_empty() {
        return Err(AppError::invalid("手机号不能为空"));
    }
    let client = build_login_http_client(proxy_url, 25)?;
    let data = post_account_api(
        &client,
        "/login/phone/sendMsgCode",
        json!({
            "ccode": "86",
            "phone": phone,
            "expire": LOOMY_SMS_CODE_TTL_SECONDS,
        }),
        base_override,
    )
    .await?;
    extract_id_any(&data, &["msgid"]).ok_or_else(|| AppError::upstream("短信验证码响应缺少 msgid"))
}

/// 使用手机号 + 短信验证码 + `msgid` 登录 Loomy，返回完整凭证并尽力触发首次登录积分初始化。
pub async fn sms_login_verify(
    phone: &str,
    code: &str,
    msgid: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<LoomyCredentials> {
    let phone = phone.trim();
    let code = code.trim();
    let msgid = msgid.trim();
    if phone.is_empty() || code.is_empty() || msgid.is_empty() {
        return Err(AppError::invalid("手机号、验证码与 msgid 均不能为空"));
    }
    let client = build_login_http_client(proxy_url, 25)?;
    let data = post_account_api(
        &client,
        "/login/phone/checkCode",
        json!({
            "ccode": "86",
            "phone": phone,
            "mcode": code,
            "msgid": msgid,
            "expire": LOOMY_SESSION_TTL_SECONDS,
        }),
        base_override,
    )
    .await?;
    let session = extract_str_any(&data, &["session"])
        .map(|s| super::common::strip_bearer(&s))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("Loomy 登录响应缺少 session"))?;
    let userid = extract_id_any(&data, &["userid", "userId", "uid"])
        .ok_or_else(|| AppError::upstream("Loomy 登录响应缺少 userid"))?;
    let creds = LoomyCredentials {
        session,
        userid: Some(userid),
        phone: Some(phone.to_string()),
    };
    if base_override.is_none() {
        trigger_first_login_points(&client, &creds).await;
    }
    Ok(creds)
}

/// 微信首次扫码登录（`bind == 0`）时发送手机绑定短信验证码，返回 `msgid`。
pub async fn wechat_bind_send_msg(
    rcode: &str,
    phone: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<String> {
    let rcode = rcode.trim();
    let phone = phone.trim();
    if rcode.is_empty() || phone.is_empty() {
        return Err(AppError::invalid("微信绑定 rcode 与手机号均不能为空"));
    }
    let client = build_login_http_client(proxy_url, 25)?;
    let data = post_account_api(
        &client,
        "/login/thirdAccount/bind/sendMsg",
        json!({
            "rcode": rcode,
            "ccode": "86",
            "phone": phone,
            "expire": LOOMY_SMS_CODE_TTL_SECONDS,
        }),
        base_override,
    )
    .await?;
    extract_id_any(&data, &["msgid"])
        .ok_or_else(|| AppError::upstream("微信绑定短信验证码响应缺少 msgid"))
}

/// 微信首次扫码登录（`bind == 0`）时校验手机绑定短信验证码，返回完整凭证并尽力触发首次登录积分初始化。
pub async fn wechat_bind_check_code(
    rcode: &str,
    phone: &str,
    code: &str,
    msgid: &str,
    proxy_url: Option<&str>,
    base_override: Option<&str>,
) -> Result<LoomyCredentials> {
    let rcode = rcode.trim();
    let phone = phone.trim();
    let code = code.trim();
    let msgid = msgid.trim();
    if rcode.is_empty() || phone.is_empty() || code.is_empty() || msgid.is_empty() {
        return Err(AppError::invalid(
            "微信绑定 rcode、手机号、验证码与 msgid 均不能为空",
        ));
    }
    let client = build_login_http_client(proxy_url, 25)?;
    let data = post_account_api(
        &client,
        "/login/thirdAccount/bind/checkCode",
        json!({
            "rcode": rcode,
            "ccode": "86",
            "phone": phone,
            "mcode": code,
            "msgid": msgid,
            "expire": LOOMY_SESSION_TTL_SECONDS,
        }),
        base_override,
    )
    .await?;
    let session = extract_str_any(&data, &["session"])
        .map(|s| super::common::strip_bearer(&s))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("微信绑定登录响应缺少 session"))?;
    let userid = extract_id_any(&data, &["userid", "userId", "uid"])
        .ok_or_else(|| AppError::upstream("微信绑定登录响应缺少 userid"))?;
    let creds = LoomyCredentials {
        session,
        userid: Some(userid),
        phone: extract_str_any(&data, &["phone"]).or_else(|| Some(phone.to_string())),
    };
    if base_override.is_none() {
        trigger_first_login_points(&client, &creds).await;
    }
    Ok(creds)
}

fn build_wechat_auth_url(state: &str) -> String {
    format!(
        "https://open.weixin.qq.com/connect/qrconnect?appid={}&redirect_uri={}&response_type=code&scope=snsapi_login&state={}#wechat_redirect",
        escape_rfc3986(WECHAT_APP_ID),
        escape_rfc3986(WECHAT_REDIRECT_URI),
        escape_rfc3986(state)
    )
}

fn extract_wechat_uuid(html: &str) -> Option<String> {
    static RE_IMG: OnceLock<Regex> = OnceLock::new();
    static RE_POLL: OnceLock<Regex> = OnceLock::new();
    let re_img =
        RE_IMG.get_or_init(|| Regex::new(r"/connect/qrcode/([A-Za-z0-9_\-=+/]{6,64})").unwrap());
    if let Some(caps) = re_img.captures(html) {
        if let Some(m) = caps.get(1) {
            return Some(m.as_str().to_string());
        }
    }
    let re_poll =
        RE_POLL.get_or_init(|| Regex::new(r"l/qrconnect\?uuid=([A-Za-z0-9_\-=+/]{6,64})").unwrap());
    re_poll
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// 校验拉取到的微信二维码字节是否为合法图片（长度 >= 200、非 `text/html` 且匹配常见图片魔数），
/// 返回对应的图片 MIME；若校验失败返回 `None` 以便回退为官方确认链接。
fn detect_qr_image_mime(content_type: Option<&str>, bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 200 {
        return None;
    }
    if let Some(ct) = content_type {
        if ct.to_ascii_lowercase().contains("text/html") {
            return None;
        }
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// 发起 Loomy 微信开放平台扫码登录：拉取微信 `qrconnect` 页提取 `uuid` 与二维码 URL。
pub async fn start_wechat_qr(proxy_url: Option<&str>) -> Result<LoomyWechatQrStart> {
    let state = Uuid::new_v4().to_string();
    let auth_url = build_wechat_auth_url(&state);
    let client = build_login_http_client(proxy_url, 30)?;
    let resp = client
        .get(&auth_url)
        .header("User-Agent", WECHAT_UA)
        .header("Referer", "https://open.weixin.qq.com/")
        .send()
        .await
        .map_err(|e| AppError::network(format!("微信授权页拉取失败：{e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(AppError::upstream(format!("微信授权页返回 HTTP {status}")));
    }
    let html = resp.text().await.unwrap_or_default();
    let uuid = extract_wechat_uuid(&html)
        .ok_or_else(|| AppError::upstream("微信授权页未包含二维码 uuid（页面结构可能已变化）"))?;
    let qr_img_url = format!(
        "https://open.weixin.qq.com/connect/qrcode/{}",
        escape_rfc3986(&uuid)
    );
    let fallback_qr_url = format!(
        "https://open.weixin.qq.com/connect/confirm?uuid={}",
        escape_rfc3986(&uuid)
    );
    // 直接通过同出口代理拉取微信官方二维码图片并转为 data URI，避免前端把图片 URL 二次编码进 SVG 导致扫码无效；
    // 严格校验长度、Content-Type 非 text/html 及图片魔数，防止误把 HTML 错误页编码成损坏的 data:image/jpeg。
    let qr_url = match client
        .get(&qr_img_url)
        .header("User-Agent", WECHAT_UA)
        .header("Referer", &auth_url)
        .send()
        .await
    {
        Ok(img_resp) if img_resp.status().is_success() => {
            let content_type = img_resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            match img_resp.bytes().await {
                Ok(bytes) => {
                    if let Some(mime) = detect_qr_image_mime(content_type.as_deref(), &bytes) {
                        format!(
                            "data:{mime};base64,{}",
                            base64::engine::general_purpose::STANDARD.encode(&bytes)
                        )
                    } else {
                        fallback_qr_url
                    }
                }
                Err(_) => fallback_qr_url,
            }
        }
        _ => fallback_qr_url,
    };
    Ok(LoomyWechatQrStart {
        uuid,
        state,
        qr_url,
        auth_url,
    })
}

fn parse_wechat_poll_body(body: &str) -> (Option<i64>, String) {
    static RE_ERR: OnceLock<Regex> = OnceLock::new();
    static RE_CODE: OnceLock<Regex> = OnceLock::new();
    let re_err = RE_ERR.get_or_init(|| Regex::new(r"wx_errcode\s*=\s*(\d+)").unwrap());
    let re_code = RE_CODE.get_or_init(|| Regex::new(r"wx_code\s*=\s*'([^']*)'").unwrap());
    let errcode = re_err
        .captures(body)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());
    let code = re_code
        .captures(body)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default();
    (errcode, code)
}

/// 轮询微信扫码状态；当返回 `405 + wx_code` 时自动调用讯飞 `/login/thirdAccount/bind/auth`
/// 并在 `bind == 1` 时调用 `/login/thirdAccount/bind/skip` 换取 `LoomyCredentials` + 尽力触发 `first-login`。
pub async fn poll_wechat_qr(
    uuid: &str,
    last_errcode: Option<i64>,
    proxy_url: Option<&str>,
) -> Result<LoomyWechatQrPoll> {
    let uuid = uuid.trim();
    if uuid.is_empty() {
        return Err(AppError::invalid("微信二维码 uuid 不能为空"));
    }
    let client = build_login_http_client(proxy_url, 40)?;
    let mut poll_url = format!(
        "https://long.open.weixin.qq.com/connect/l/qrconnect?uuid={}",
        escape_rfc3986(uuid)
    );
    if let Some(last) = last_errcode {
        poll_url.push_str(&format!("&last={last}"));
    }
    poll_url.push_str(&format!("&_={}", super::common::now_unix_ms()));

    let resp = client
        .get(&poll_url)
        .header("User-Agent", WECHAT_UA)
        .header("Referer", build_wechat_auth_url(""))
        .send()
        .await
        .map_err(|e| AppError::network(format!("微信扫码轮询失败：{e}")))?;
    let body = resp.text().await.unwrap_or_default();
    let (errcode, wx_code) = parse_wechat_poll_body(&body);

    match errcode {
        Some(404) => Ok(LoomyWechatQrPoll {
            status: "scanned".into(),
            errcode: Some(404),
            message: "已扫码，请在微信客户端点击确认登录".into(),
            credentials: None,
            rcode: None,
            nickname: None,
        }),
        Some(403) => Ok(LoomyWechatQrPoll {
            status: "cancelled".into(),
            errcode: Some(403),
            message: "用户已取消微信登录".into(),
            credentials: None,
            rcode: None,
            nickname: None,
        }),
        Some(402) => Ok(LoomyWechatQrPoll {
            status: "expired".into(),
            errcode: Some(402),
            message: "微信二维码已过期，请重新获取".into(),
            credentials: None,
            rcode: None,
            nickname: None,
        }),
        Some(405) if !wx_code.is_empty() => {
            let auth_data = post_account_api(
                &client,
                "/login/thirdAccount/bind/auth",
                json!({
                    "tcode": { "code": wx_code },
                    "type": "wx",
                }),
                None,
            )
            .await?;
            let rcode = extract_str_any(&auth_data, &["rcode"])
                .ok_or_else(|| AppError::upstream("微信授权响应缺少 rcode"))?;
            let bind = auth_data.get("bind").and_then(Value::as_i64).unwrap_or(0);
            let nickname = extract_str_any(&auth_data, &["nickname"]);
            if bind == 1 {
                let skip_data = post_account_api(
                    &client,
                    "/login/thirdAccount/bind/skip",
                    json!({
                        "rcode": rcode,
                        "expire": LOOMY_SESSION_TTL_SECONDS,
                    }),
                    None,
                )
                .await?;
                let session = extract_str_any(&skip_data, &["session"])
                    .map(|s| super::common::strip_bearer(&s))
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::upstream("微信登录响应缺少 session"))?;
                let userid = extract_id_any(&skip_data, &["userid", "userId", "uid"])
                    .ok_or_else(|| AppError::upstream("微信登录响应缺少 userid"))?;
                let creds = LoomyCredentials {
                    session,
                    userid: Some(userid),
                    phone: extract_str_any(&skip_data, &["phone"]),
                };
                trigger_first_login_points(&client, &creds).await;
                Ok(LoomyWechatQrPoll {
                    status: "confirmed".into(),
                    errcode: Some(405),
                    message: "微信扫码登录成功".into(),
                    credentials: Some(creds),
                    rcode: None,
                    nickname,
                })
            } else {
                Ok(LoomyWechatQrPoll {
                    status: "need_phone".into(),
                    errcode: Some(405),
                    message: "首次微信登录需要绑定手机号".into(),
                    credentials: None,
                    rcode: Some(rcode),
                    nickname,
                })
            }
        }
        Some(405) => Ok(LoomyWechatQrPoll {
            status: "scanned".into(),
            errcode: Some(405),
            message: "已扫码，正在等待微信返回授权码".into(),
            credentials: None,
            rcode: None,
            nickname: None,
        }),
        other => Ok(LoomyWechatQrPoll {
            status: "waiting".into(),
            errcode: other,
            message: "等待使用微信扫描二维码…".into(),
            credentials: None,
            rcode: None,
            nickname: None,
        }),
    }
}

fn extract_business_code(v: &Value) -> Option<String> {
    let candidates = [
        v.get("code"),
        v.get("errCode"),
        v.get("error_code"),
        v.pointer("/error/code"),
        v.pointer("/header/code"),
    ];
    for val in candidates.into_iter().flatten() {
        match val {
            Value::Number(n) => return Some(n.to_string()),
            Value::String(s) => {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

// ---------- 本机 Loomy 桌面客户端探测与一键导入 ----------

/// 本机 Loomy 桌面客户端探测结果（只读，不向前端泄露明文 session）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomyLocalProbe {
    pub present: bool,
    pub has_session: bool,
    pub path: Option<String>,
    pub userid: Option<String>,
    pub phone: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
struct DiscoveredLoomySession {
    creds: LoomyCredentials,
    path: PathBuf,
    timestamp_ms: i64,
    file_mtime_ms: i64,
}

#[cfg(any(target_os = "windows", test))]
fn windows_user_hash(username: &str) -> String {
    super::common::sha256_hex(username.as_bytes())[..12].to_string()
}

fn loomy_data_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let app_support = home.join("Library/Application Support");
            roots.push(app_support.join("loomy"));
            roots.push(app_support.join("Loomy"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(public_dir) = std::env::var_os("PUBLIC").map(PathBuf::from) {
            let public_loomy = public_dir.join("Loomy");
            if let Ok(username) = std::env::var("USERNAME") {
                let trimmed = username.trim();
                if !trimmed.is_empty() {
                    let hash = windows_user_hash(trimmed);
                    roots.push(public_loomy.join(&hash).join("userData"));
                    let lower = trimmed.to_ascii_lowercase();
                    if lower != trimmed {
                        roots.push(
                            public_loomy
                                .join(windows_user_hash(&lower))
                                .join("userData"),
                        );
                    }
                }
            }
            if let Ok(entries) = std::fs::read_dir(&public_loomy) {
                for entry in entries.flatten() {
                    let ud = entry.path().join("userData");
                    if ud.is_dir() {
                        roots.push(ud);
                    }
                }
            }
        }
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            roots.push(appdata.join("loomy"));
            roots.push(appdata.join("Loomy"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let cfg = home.join(".config");
            roots.push(cfg.join("loomy"));
            roots.push(cfg.join("Loomy"));
        }
    }
    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_timestamp_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let raw = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            if raw <= 0 {
                return None;
            }
            // 小于 1e12 视作 Unix 秒，转换为毫秒。
            Some(if raw < 1_000_000_000_000 {
                raw.saturating_mul(1000)
            } else {
                raw
            })
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(raw) = t.parse::<i64>() {
                if raw > 0 {
                    return Some(if raw < 1_000_000_000_000 {
                        raw.saturating_mul(1000)
                    } else {
                        raw
                    });
                }
            }
            parse_iso8601_rough_ms(t)
        }
        _ => None,
    }
}

/// 轻量解析 ISO-8601 时间戳为可比较的毫秒值（用于比较会话新旧）。
fn parse_iso8601_rough_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let millis: i64 = if bytes.get(19) == Some(&b'.') {
        let frac: String = s[20..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(3)
            .collect();
        if frac.is_empty() {
            0
        } else {
            let mut padded = frac;
            while padded.len() < 3 {
                padded.push('0');
            }
            padded.parse().unwrap_or(0)
        }
    } else {
        0
    };
    let approx_secs = (year - 1970) * 31_557_600
        + (month - 1) * 2_629_800
        + (day - 1) * 86_400
        + hour * 3_600
        + min * 60
        + sec;
    Some(approx_secs.saturating_mul(1000).saturating_add(millis))
}

fn extract_session_timestamp_ms(v: &Value) -> i64 {
    let scopes = [Some(v), v.get("state"), v.get("data")];
    let keys = [
        "loggedInAt",
        "logged_in_at",
        "updatedAt",
        "updated_at",
        "loginTime",
        "login_time",
        "timestamp",
        "createdAt",
        "created_at",
    ];
    let mut best = 0i64;
    for scope in scopes.into_iter().flatten() {
        for &k in &keys {
            if let Some(ts) = scope.get(k).and_then(parse_timestamp_value) {
                best = best.max(ts);
            }
        }
    }
    best
}

fn read_auth_session_json_file(path: &Path) -> Option<DiscoveredLoomySession> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let creds = LoomyCredentials::from_json_value(&v)?;
    Some(DiscoveredLoomySession {
        creds,
        path: path.to_path_buf(),
        timestamp_ms: extract_session_timestamp_ms(&v),
        file_mtime_ms: file_mtime_ms(path),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 从任意文本切片中按括号配平提取首个合法 JSON 对象。
fn extract_balanced_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, &b) in bytes[start..].iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[start..=start + idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn decode_utf16le_lossy(bytes: &[u8]) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

fn try_parse_candidate_text(
    text: &str,
    path: &Path,
    mtime_ms: i64,
) -> Option<DiscoveredLoomySession> {
    let mut cursor = text;
    // 最多扫描窗口内的若干个 `{` 起点，避免畸形字节前缀干扰。
    for _ in 0..8 {
        let Some(brace_pos) = cursor.find('{') else {
            break;
        };
        let slice = &cursor[brace_pos..];
        if let Some(obj_str) = extract_balanced_json_object(slice) {
            if let Ok(v) = serde_json::from_str::<Value>(obj_str) {
                if let Some(creds) = LoomyCredentials::from_json_value(&v) {
                    return Some(DiscoveredLoomySession {
                        creds,
                        path: path.to_path_buf(),
                        timestamp_ms: extract_session_timestamp_ms(&v),
                        file_mtime_ms: mtime_ms,
                    });
                }
            }
        }
        cursor = &slice[1..];
    }
    None
}

/// 扫描单个 LevelDB `.log` / `.ldb` 文件字节，兼容 UTF-8 与 UTF-16LE 编码的 `loomy-auth-session` 记录。
fn scan_leveldb_bytes(bytes: &[u8], path: &Path, mtime_ms: i64) -> Vec<DiscoveredLoomySession> {
    const KEY_UTF8: &[u8] = b"loomy-auth-session";
    const WINDOW_UTF8: usize = 16 * 1024;
    const WINDOW_UTF16: usize = 32 * 1024;

    let mut found = Vec::new();

    // 1. UTF-8 / Latin-1 键扫描（支持值本身为 UTF-8 或紧跟的 UTF-16LE）
    let mut offset = 0usize;
    while offset < bytes.len() {
        let Some(rel) = find_subslice(&bytes[offset..], KEY_UTF8) else {
            break;
        };
        let after = offset + rel + KEY_UTF8.len();
        let end_u8 = (after + WINDOW_UTF8).min(bytes.len());
        let window_u8 = String::from_utf8_lossy(&bytes[after..end_u8]);
        if let Some(sess) = try_parse_candidate_text(&window_u8, path, mtime_ms) {
            found.push(sess);
        } else {
            let end_u16 = (after + WINDOW_UTF16).min(bytes.len());
            for align in 0..=1 {
                if after + align < end_u16 {
                    let decoded = decode_utf16le_lossy(&bytes[after + align..end_u16]);
                    if let Some(sess) = try_parse_candidate_text(&decoded, path, mtime_ms) {
                        found.push(sess);
                        break;
                    }
                }
            }
        }
        offset = after;
    }

    // 2. UTF-16LE 键扫描
    let key_u16: Vec<u8> = "loomy-auth-session"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut offset16 = 0usize;
    while offset16 < bytes.len() {
        let Some(rel) = find_subslice(&bytes[offset16..], &key_u16) else {
            break;
        };
        let after = offset16 + rel + key_u16.len();
        let end = (after + WINDOW_UTF16).min(bytes.len());
        for align in 0..=1 {
            if after + align < end {
                let decoded = decode_utf16le_lossy(&bytes[after + align..end]);
                if let Some(sess) = try_parse_candidate_text(&decoded, path, mtime_ms) {
                    found.push(sess);
                    break;
                }
            }
        }
        offset16 = after;
    }

    found
}

fn scan_leveldb_dir(dir: &Path) -> Vec<DiscoveredLoomySession> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_ldb_or_log = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("log") || ext.eq_ignore_ascii_case("ldb"));
        if !is_ldb_or_log {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mtime = file_mtime_ms(&path);
        results.extend(scan_leveldb_bytes(&bytes, &path, mtime));
    }
    results
}

fn discover_local_loomy_session_in_roots(
    roots: &[PathBuf],
) -> (Option<PathBuf>, Option<DiscoveredLoomySession>) {
    let mut detected_dir: Option<PathBuf> = None;
    let mut candidates: Vec<DiscoveredLoomySession> = Vec::new();

    // 始终同时扫描 auth-session.json 与 Local Storage/leveldb/*.{log,ldb}，绝不因前者存在而跳过更新的 LevelDB 记录。
    for root in roots {
        if root.exists() && detected_dir.is_none() {
            detected_dir = Some(root.clone());
        }
        let auth_file = root.join("auth-session.json");
        if auth_file.is_file() {
            if let Some(sess) = read_auth_session_json_file(&auth_file) {
                candidates.push(sess);
            }
        }
        let leveldb_dir = root.join("Local Storage").join("leveldb");
        if leveldb_dir.is_dir() {
            if detected_dir.is_none() {
                detected_dir = Some(leveldb_dir.clone());
            }
            candidates.extend(scan_leveldb_dir(&leveldb_dir));
        }
    }

    let best = candidates
        .into_iter()
        .max_by_key(|c| (c.file_mtime_ms, c.timestamp_ms));
    (detected_dir, best)
}

fn discover_local_loomy_session() -> (Option<PathBuf>, Option<DiscoveredLoomySession>) {
    let roots = loomy_data_roots();
    discover_local_loomy_session_in_roots(&roots)
}

/// 探测本机是否已安装并登录 Loomy 桌面客户端（只读探测，绝不返回明文 session）。
pub fn probe_local_loomy() -> LoomyLocalProbe {
    let (detected_dir, found) = discover_local_loomy_session();
    if let Some(sess) = found {
        let who = sess
            .creds
            .phone
            .as_deref()
            .or(sess.creds.userid.as_deref())
            .map(|s| format!("（账号：{s}）"))
            .unwrap_or_default();
        return LoomyLocalProbe {
            present: true,
            has_session: !sess.creds.session.is_empty(),
            path: Some(sess.path.display().to_string()),
            userid: sess.creds.userid,
            phone: sess.creds.phone,
            message: format!("已检测到本机 Loomy 桌面端登录态{who}，可一键同步接入"),
        };
    }

    if let Some(dir) = detected_dir {
        LoomyLocalProbe {
            present: true,
            has_session: false,
            path: Some(dir.display().to_string()),
            userid: None,
            phone: None,
            message: "已检测到本机 Loomy 桌面端数据目录，但尚未发现有效登录态，请先在 Loomy 桌面端登录账号".into(),
        }
    } else {
        LoomyLocalProbe {
            present: false,
            has_session: false,
            path: None,
            userid: None,
            phone: None,
            message: "未检测到本机 Loomy 桌面客户端数据目录（请先安装并登录 Loomy 桌面端）".into(),
        }
    }
}

/// 提取科大讯飞 Loomy 稳定账号身份（`user_id` / `uid` / `email` / `phone` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = LoomyCredentials::parse(secret_payload);
    if let Some(uid) = creds
        .userid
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
                .get("state")
                .filter(|x| x.is_object())
                .or_else(|| v.get("data").filter(|x| x.is_object()))
                .unwrap_or(&v);
            for key in ["user_id", "userId", "userid", "uid", "email", "phone"] {
                if let Some(val) = scope.get(key).or_else(|| v.get(key)) {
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
        .phone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| super::common::jwt_claim_identity(&creds.session))
}

/// 从本机 Loomy 桌面客户端一键读取登录态，按账号身份创建或更新号池账号。
pub fn import_local_loomy(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let (_, found) = discover_local_loomy_session();
    let sess = found.ok_or_else(|| {
        AppError::invalid(
            "未在本机 Loomy 桌面端检测到有效登录会话（auth-session.json / LevelDB）。",
        )
        .with_hint("请先安装并登录科大讯飞 Loomy 桌面客户端，然后重试一键同步。")
    })?;

    let stored = sess.creds.to_stored_secret();
    let identity = extract_account_identity(&stored);
    let suffix = sess
        .creds
        .phone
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
        ApiFormat::Loomy,
        stored,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

pub(crate) fn should_resync_local_loomy(
    auto_resync_local: bool,
    provider_name: &str,
    current_userid: Option<&str>,
    local_userid: Option<&str>,
) -> bool {
    if !auto_resync_local {
        return false;
    }
    let cur = current_userid.map(str::trim).filter(|s| !s.is_empty());
    let loc = local_userid.map(str::trim).filter(|s| !s.is_empty());
    match (cur, loc) {
        (Some(c), Some(l)) => c.eq_ignore_ascii_case(l),
        (Some(_), None) => false,
        (None, Some(_)) | (None, None) => provider_name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

pub(crate) fn absorb_loomy_set_cookies(
    secrets: &dyn SecretStore,
    provider_id: &str,
    current_raw: &str,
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
    if set_cookies.is_empty() {
        return false;
    }

    let mut rotated_session: Option<String> = None;
    for sc in &set_cookies {
        if super::common::is_cookie_deletion(sc) {
            continue;
        }
        let Some(first) = sc.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() || val.contains('\r') || val.contains('\n') {
            continue;
        }
        if key.eq_ignore_ascii_case("session")
            || key.eq_ignore_ascii_case("loomy_session")
            || key.eq_ignore_ascii_case("token")
        {
            rotated_session = Some(val.to_string());
        }
    }
    let Some(new_sess) = rotated_session else {
        return false;
    };

    let lock = super::secret_write_lock_for(pid);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let key_ref = aetherhub_store::keys::key_provider_secret(pid);
    let latest_raw = secrets
        .get(&key_ref)
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| current_raw.to_string());
    let mut creds = LoomyCredentials::parse(&latest_raw);
    if creds.session == new_sess {
        return false;
    }
    creds.session = new_sess;
    secrets
        .set(
            &key_ref,
            &aetherhub_core::Secret::new(creds.to_stored_secret()),
        )
        .is_ok()
}

/// Loomy 轻量只读保活（`GET /models` + 校验 2xx/未过期后吸收 `Set-Cookie` + 解析实时对话模型目录 + 仅对同账号/本机桌面端自动重同步）。
pub async fn keepalive_loomy(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    keepalive_loomy_with_models(db, secrets, provider, auto_resync_local)
        .await
        .0
}

/// 带实时模型目录解析的 Loomy 保活入口（供 R2-C 在保活成功时顺带写回最新 `models` 目录）。
pub async fn keepalive_loomy_with_models(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    auto_resync_local: bool,
) -> (super::PoolKeepaliveOutcome, Option<Vec<String>>) {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return (
            super::PoolKeepaliveOutcome::Skipped("读取 Loomy 凭证失败".into()),
            None,
        );
    };
    let current_raw = secret.expose().trim().to_string();
    let current = LoomyCredentials::parse(&current_raw);
    if current.session.is_empty() {
        return (
            super::PoolKeepaliveOutcome::Skipped("Loomy session 为空".into()),
            None,
        );
    }

    let url = key_providers::endpoint(&provider.base_url, ApiFormat::Loomy, Endpoint::Models);
    let client = crate::outbound::http_client_for_account(&format!("loomy:{}", provider.id));
    let mut req = client.get(&url).timeout(Duration::from_secs(15));
    for (k, v) in build_headers(&current_raw) {
        req = req.header(k, v);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            return (
                super::PoolKeepaliveOutcome::Skipped(format!("Loomy 保活请求网络失败：{err}")),
                None,
            );
        }
    };

    let status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let body = resp.text().await.unwrap_or_default();

    let classified_err = classify_loomy_error(&provider.name, status, &body);
    let is_auth_expired = status == 401
        || status == 403
        || classified_err
            .as_ref()
            .is_some_and(|e| e.kind == UpstreamKind::Auth);

    if is_auth_expired {
        if auto_resync_local
            && (provider.name.starts_with(LOCAL_PROVIDER_NAME) || current.userid.is_some())
        {
            let (_, found) = discover_local_loomy_session();
            if let Some(sess) = found {
                let local_secret = sess.creds.to_stored_secret();
                if should_resync_local_loomy(
                    auto_resync_local,
                    &provider.name,
                    current.userid.as_deref(),
                    sess.creds.userid.as_deref(),
                ) && super::common::provider_matches_local_identity(
                    secrets,
                    provider,
                    &local_secret,
                    extract_account_identity,
                ) && !sess.creds.session.is_empty()
                    && sess.creds.session != current.session
                    && super::persist_provider_secret(secrets, &provider.id, &local_secret).is_ok()
                {
                    return (super::PoolKeepaliveOutcome::ResyncedLocal, None);
                }
            }
        }
        return (
            super::PoolKeepaliveOutcome::Skipped(format!(
                "Loomy「{}」登录态已失效（HTTP {status}）",
                provider.name
            )),
            None,
        );
    }

    if let Some(err) = classified_err {
        return (
            super::PoolKeepaliveOutcome::Skipped(format!(
                "Loomy「{}」保活接口返回异常：{}",
                provider.name, err.message
            )),
            None,
        );
    }

    if !(200..300).contains(&status) {
        return (
            super::PoolKeepaliveOutcome::Skipped(format!(
                "Loomy「{}」保活接口返回 HTTP {status}",
                provider.name
            )),
            None,
        );
    }

    let content_type = resp_headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let trimmed_body = body
        .trim_start()
        .trim_start_matches('\u{feff}')
        .trim_start();
    let head_lower: String = trimmed_body
        .chars()
        .take(32)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if content_type.to_ascii_lowercase().contains("text/html")
        || head_lower.starts_with("<!doctype")
        || head_lower.starts_with("<html")
    {
        return (
            super::PoolKeepaliveOutcome::Skipped(format!(
                "Loomy「{}」保活接口返回异常 HTML 页面（HTTP {status}）",
                provider.name
            )),
            None,
        );
    }

    let live_models = serde_json::from_str::<Value>(&body)
        .ok()
        .map(|v| parse_loomy_models(&v))
        .filter(|m| !m.is_empty());

    let rotated = absorb_loomy_set_cookies(secrets, &provider.id, &current_raw, &resp_headers);
    let outcome = if rotated {
        super::PoolKeepaliveOutcome::Refreshed
    } else {
        super::PoolKeepaliveOutcome::HeartbeatOk
    };
    (outcome, live_models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_raw_and_json_credentials() {
        let raw = LoomyCredentials::parse("Bearer sess_abc_123 ");
        assert_eq!(raw.session, "sess_abc_123");
        assert_eq!(raw.userid, None);
        assert_eq!(raw.phone, None);

        let json_cred = LoomyCredentials::parse(
            r#"{"session":"Bearer sess_xyz","userid":"u_42","phone":"13800138000"}"#,
        );
        assert_eq!(json_cred.session, "sess_xyz");
        assert_eq!(json_cred.userid.as_deref(), Some("u_42"));
        assert_eq!(json_cred.phone.as_deref(), Some("13800138000"));
    }

    #[test]
    fn new_traceparent_matches_w3c_format() {
        let tp = new_traceparent();
        let parts: Vec<&str> = tp.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
        assert_eq!(parts[3], "01");
        assert!(parts[1].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert!(parts[2].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_ne!(parts[1], "00000000000000000000000000000000");
        assert_ne!(parts[2], "0000000000000000");
    }

    #[test]
    fn build_headers_includes_dual_auth_traceparent_and_userid() {
        let headers = build_headers(r#"{"session":"tok_999","userid":"uid_77"}"#);
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Authorization"), Some("Bearer tok_999"));
        assert_eq!(get("token"), Some("tok_999"));
        assert_eq!(get("loomy-version"), Some(LOOMY_VERSION));
        assert_eq!(get("X-User-Id"), Some("uid_77"));
        let tp = get("traceparent").expect("traceparent must exist");
        assert!(tp.starts_with("00-") && tp.ends_with("-01"));
    }

    #[test]
    fn sanitize_chat_body_rewrites_developer_and_preserves_snake_case_reasoning_effort() {
        // 1. reasoning_effort == "none" -> 保留 snake_case reasoning_effort，绝不注入 /no_think，移除 enable_thinking
        let mut body = json!({
            "model": "deepseek-v4-flash-0731",
            "reasoning_effort": "none",
            "enable_thinking": false,
            "messages": [
                {"role": "developer", "content": "Be concise."},
                {"role": "user", "content": "Hello Loomy"}
            ]
        });
        sanitize_chat_body(&mut body);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "Hello Loomy");
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body.get("reasoningEffort").is_none());
        assert!(body.get("enable_thinking").is_none());

        // 2. 所有合法 snake_case reasoning_effort 均原样保留，绝不改写为驼峰 reasoningEffort
        for eff in ["none", "low", "medium", "high", "xhigh"] {
            let mut b = json!({
                "model": "spark-x",
                "reasoning_effort": eff,
                "messages": [{"role": "user", "content": "Solve this"}]
            });
            sanitize_chat_body(&mut b);
            assert_eq!(b["reasoning_effort"], eff);
            assert!(b.get("reasoningEffort").is_none());
            assert_eq!(b["messages"][0]["content"], "Solve this");
        }

        // 3. reasoning_effort == "off" 与 thinking.type == "disabled" -> 归一为 snake_case "none"，绝不注入 /no_think
        let mut body_off = json!({
            "model": "spark-x",
            "reasoning_effort": "off",
            "thinking": { "type": "enabled" },
            "messages": [{ "role": "user", "content": "Quick reply" }]
        });
        sanitize_chat_body(&mut body_off);
        assert_eq!(body_off["reasoning_effort"], "none");
        assert!(body_off.get("reasoningEffort").is_none());
        assert!(body_off.get("thinking").is_none());
        assert_eq!(body_off["messages"][0]["content"], "Quick reply");

        let mut body_think_off = json!({
            "model": "spark-x",
            "thinking": { "type": "disabled" },
            "messages": [{ "role": "user", "content": "No think please" }]
        });
        sanitize_chat_body(&mut body_think_off);
        assert!(body_think_off.get("thinking").is_none());
        assert!(body_think_off.get("reasoningEffort").is_none());
        assert_eq!(body_think_off["reasoning_effort"], "none");
        assert_eq!(body_think_off["messages"][0]["content"], "No think please");
    }

    #[test]
    fn account_hmac_sha1_signing_and_md5_match_rfc_and_protocol() {
        // RFC 1321 MD5 向量校验
        assert_eq!(
            super::super::common::hex_lower(&md5_digest(b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            super::super::common::hex_lower(&md5_digest(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );

        let body = r#"{"base":{"appid":"GM3LOOMY"},"param":{"phone":"13800138000"}}"#;
        let date = "Wed, 24 Dec 2026 07:00:00 GMT";
        let nonce = "11111111-2222-4333-8444-555555555555";
        let canonical = build_account_signing_string(
            "post",
            "/login/phone/sendMsgCode/",
            &[],
            body,
            "application/json",
            date,
            nonce,
        );
        let expected_md5 = loomy_content_md5(body);
        assert_eq!(
            canonical,
            format!(
                "POST\n/login/phone/sendMsgCode\n\n{expected_md5}\napplication/json\n{date}\n{nonce}\n\n"
            )
        );

        let headers = sign_account_headers(
            "POST",
            "/login/phone/sendMsgCode",
            &[],
            body,
            "application/json",
            date,
            nonce,
        );
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        let auth = get("Authorization").expect("Authorization header");
        assert_eq!(
            auth,
            "account 2thryby66wxi53sk:yf3cu3CYTmCUIOmoo8bh1uZc7Ak="
        );
        assert_eq!(get("Content-MD5"), Some("HAqGwfpAtchm38FlLtoLKA=="));
        assert_eq!(get("Date"), Some(date));
        assert_eq!(get("Nonce"), Some(nonce));
        assert_eq!(get("Content-Type"), Some("application/json"));

        // 验证 SEED_MODELS 包含全部 OSS 实测模型
        for expected in [
            "deepseek-v4-flash-0731",
            "MiniMax-M3",
            "Kimi-k2.6",
            "qwen-3.8-max",
            "GLM-5.3-Flash",
            "qwen3.8-flash",
            "spark-x",
            "mimo-v2.5",
        ] {
            assert!(
                SEED_MODELS.contains(&expected),
                "SEED_MODELS must include {expected}"
            );
        }
    }

    #[test]
    fn parse_loomy_models_filters_chat_and_supports_both_shapes() {
        let openai_shape = json!({
            "data": [
                { "id": "spark-x2.6", "type": "chat" },
                { "id": "bge-embed", "type": "embedding" },
                { "id": "GLM-5.3-Flash" },
                { "id": "SPARK-X2.6", "type": "chat" }
            ]
        });
        assert_eq!(
            parse_loomy_models(&openai_shape),
            vec!["spark-x2.6", "GLM-5.3-Flash"]
        );

        let nested_list = json!({
            "code": 0,
            "data": {
                "list": [
                    { "model": "deepseek-v4.1-flash-1214", "type": "chat" },
                    { "model": "flux-img", "type": "image" },
                    { "name": "qwen3.8-flash", "type": "CHAT" }
                ]
            }
        });
        assert_eq!(
            parse_loomy_models(&nested_list),
            vec!["deepseek-v4.1-flash-1214", "qwen3.8-flash"]
        );
    }

    #[test]
    fn classify_loomy_error_handles_business_codes_and_http_statuses() {
        let auth_100002 =
            classify_loomy_error("loomy-1", 200, r#"{"code":100002,"msg":"session expired"}"#)
                .expect("100002 should classify as Auth");
        assert_eq!(auth_100002.kind, UpstreamKind::Auth);
        assert_eq!(auth_100002.status, 401);

        let auth_020002 =
            classify_loomy_error("loomy-1", 200, r#"{"code":"020002","msg":"invalid token"}"#)
                .expect("020002 should classify as Auth");
        assert_eq!(auth_020002.kind, UpstreamKind::Auth);
        assert_eq!(auth_020002.status, 401);

        let quota = classify_loomy_error("loomy-1", 402, "insufficient credits")
            .expect("402 should classify as Quota");
        assert_eq!(quota.kind, UpstreamKind::Quota);
        assert_eq!(quota.status, 402);

        let quota_json_code = classify_loomy_error("loomy-1", 200, r#"{"code":"402","msg":"ok"}"#)
            .expect("JSON code 402 should classify as Quota");
        assert_eq!(quota_json_code.kind, UpstreamKind::Quota);
        assert_eq!(quota_json_code.status, 402);

        let quota_sse_zh = classify_loomy_error(
            "loomy-1",
            200,
            "data: {\"code\":500,\"message\":\"当前账户积分不足，请明日重试\"}\n\n",
        )
        .expect("SSE 积分不足 should classify as Quota");
        assert_eq!(quota_sse_zh.kind, UpstreamKind::Quota);
        assert_eq!(quota_sse_zh.status, 402);

        let quota_en = classify_loomy_error(
            "loomy-1",
            200,
            r#"{"error":{"message":"insufficient balance for request"}}"#,
        )
        .expect("insufficient balance should classify as Quota");
        assert_eq!(quota_en.kind, UpstreamKind::Quota);
        assert_eq!(quota_en.status, 402);

        let rate = classify_loomy_error("loomy-1", 429, "too many requests")
            .expect("429 should classify as RateLimit");
        assert_eq!(rate.kind, UpstreamKind::RateLimit);
        assert_eq!(rate.status, 429);

        // 正常聊天响应不误判
        assert!(classify_loomy_error(
            "loomy-1",
            200,
            r#"{"id":"cmpl-1","choices":[{"message":{"content":"code 100002 积分不足"}}]}"#
        )
        .is_none());
    }

    #[test]
    fn leveldb_scanner_extracts_utf8_and_utf16le_newest_session() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"junk\x01loomy-auth-session\x01{\"session\":\"old_tok\",\"userid\":\"u1\",\"loggedInAt\":1700000000000}tail");
        let u16_entry = "loomy-auth-session{\"session\":\"new_tok\",\"userid\":\"u2\",\"updatedAt\":1750000000000}";
        for u in u16_entry.encode_utf16() {
            blob.extend_from_slice(&u.to_le_bytes());
        }

        let found = scan_leveldb_bytes(&blob, Path::new("/tmp/000001.ldb"), 100);
        assert_eq!(found.len(), 2);
        let newest = found.into_iter().max_by_key(|s| s.timestamp_ms).unwrap();
        assert_eq!(newest.creds.session, "new_tok");
        assert_eq!(newest.creds.userid.as_deref(), Some("u2"));
        assert_eq!(windows_user_hash("alice").len(), 12);
    }

    #[test]
    fn discover_local_loomy_scans_both_auth_json_and_leveldb_picking_freshest_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let auth_file = root.join("auth-session.json");
        std::fs::write(
            &auth_file,
            r#"{"session":"stale_auth_json_tok","userid":"u_old"}"#,
        )
        .unwrap();

        // 确保 leveldb 文件的 mtime 严格晚于 auth-session.json
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ldb_dir = root.join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&ldb_dir).unwrap();
        std::fs::write(
            ldb_dir.join("000005.log"),
            b"prefix\x01loomy-auth-session\x01{\"session\":\"fresh_ldb_tok\",\"userid\":\"u_new\"}suffix",
        )
        .unwrap();

        let (_, best) = discover_local_loomy_session_in_roots(&[root]);
        let best = best.expect("should discover freshest session across both sources");
        assert_eq!(best.creds.session, "fresh_ldb_tok");
        assert_eq!(best.creds.userid.as_deref(), Some("u_new"));
    }

    #[test]
    fn loomy_resync_guard_and_set_cookie_absorption_protect_multi_accounts() {
        use aetherhub_store::key_providers::{AuthField, KeyProviderInput};

        // 1. 反覆盖守卫：仅允许本机桌面端同名账号或 userid 精确一致的账号重同步
        assert!(should_resync_local_loomy(
            true,
            LOCAL_PROVIDER_NAME,
            None,
            Some("u1")
        ));
        assert!(should_resync_local_loomy(
            true,
            "Loomy-2",
            Some("u1"),
            Some("u1")
        ));
        assert!(!should_resync_local_loomy(
            true,
            "Loomy-2",
            Some("u2"),
            Some("u1")
        ));
        assert!(!should_resync_local_loomy(
            true,
            "Loomy-2",
            None,
            Some("u1")
        ));
        assert!(!should_resync_local_loomy(true, "Loomy-2", None, None));
        assert!(!should_resync_local_loomy(
            false,
            LOCAL_PROVIDER_NAME,
            Some("u1"),
            Some("u1")
        ));

        // 2. Set-Cookie 吸收：过滤 Max-Age=0 / Expires=1970 删除指令，并在锁内重读 SQLite 保留最新 userid/phone
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let saved = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "Loomy-2".into(),
                website: None,
                base_url: DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::Loomy,
                auth_field: AuthField::AuthToken,
                models: vec!["spark-x2.6".into()],
                enabled: Some(true),
                api_key: Some(r#"{"session":"old_s","userid":"u2","phone":"13900000000"}"#.into()),
            },
        )
        .unwrap();

        let mut del_hdrs = reqwest::header::HeaderMap::new();
        del_hdrs.append(
            reqwest::header::SET_COOKIE,
            "session=wiped; Max-Age=0; Path=/".parse().unwrap(),
        );
        del_hdrs.append(
            reqwest::header::SET_COOKIE,
            "token=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
                .parse()
                .unwrap(),
        );
        assert!(!absorb_loomy_set_cookies(
            &secrets, &saved.id, "old_s", &del_hdrs
        ));

        let mut ok_hdrs = reqwest::header::HeaderMap::new();
        ok_hdrs.append(
            reqwest::header::SET_COOKIE,
            "loomy_session=new_s_99; Max-Age=86400; HttpOnly"
                .parse()
                .unwrap(),
        );
        assert!(absorb_loomy_set_cookies(
            &secrets, &saved.id, "old_s", &ok_hdrs
        ));
        let stored = key_providers::load_key(&secrets, &saved.id).unwrap();
        let parsed = LoomyCredentials::parse(stored.expose());
        assert_eq!(parsed.session, "new_s_99");
        assert_eq!(parsed.userid.as_deref(), Some("u2"));
        assert_eq!(parsed.phone.as_deref(), Some("13900000000"));
    }

    #[test]
    fn qr_image_magic_bytes_validation_rejects_html_and_short_bodies() {
        // 合法 JPEG / PNG / GIF / WebP (>= 200 bytes)
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.resize(256, 0x11);
        assert_eq!(
            detect_qr_image_mime(Some("image/jpeg"), &jpeg),
            Some("image/jpeg")
        );
        // 即使缺失 Content-Type，魔数有效且长度达标仍可识别
        assert_eq!(detect_qr_image_mime(None, &jpeg), Some("image/jpeg"));

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(256, 0x22);
        assert_eq!(
            detect_qr_image_mime(Some("image/png"), &png),
            Some("image/png")
        );

        let mut gif = b"GIF89a".to_vec();
        gif.resize(256, 0x33);
        assert_eq!(
            detect_qr_image_mime(Some("image/gif"), &gif),
            Some("image/gif")
        );

        let mut webp = b"RIFF\x00\x01\x00\x00WEBP".to_vec();
        webp.resize(256, 0x44);
        assert_eq!(
            detect_qr_image_mime(Some("image/webp"), &webp),
            Some("image/webp")
        );

        // text/html 必须拒绝（即使长度 >= 200 且伪造魔数）
        assert_eq!(
            detect_qr_image_mime(Some("text/html; charset=utf-8"), &jpeg),
            None
        );

        // HTML 错误页主体无合法魔数，即使 Content-Type 缺失也必须拒绝
        let mut html_page = b"<!DOCTYPE html><html><body>WeChat error</body></html>".to_vec();
        html_page.resize(300, b' ');
        assert_eq!(detect_qr_image_mime(None, &html_page), None);
        assert_eq!(detect_qr_image_mime(Some("image/jpeg"), &html_page), None);

        // 过短字节 (< 200) 必须拒绝
        let short_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert_eq!(detect_qr_image_mime(Some("image/jpeg"), &short_jpeg), None);
    }

    #[tokio::test]
    async fn wechat_bind_send_msg_and_check_code_sign_and_exchange_credentials() {
        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::{Json, Router};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Capture {
            send_payload: Option<Value>,
            send_auth: Option<String>,
            send_md5: Option<String>,
            check_payload: Option<Value>,
            check_auth: Option<String>,
            check_md5: Option<String>,
        }

        let state = Arc::new(Mutex::new(Capture::default()));

        let app =
            Router::new()
                .route(
                    "/login/thirdAccount/bind/sendMsg",
                    post(
                        |State(st): State<Arc<Mutex<Capture>>>,
                         headers: HeaderMap,
                         body: String| async move {
                            let parsed: Value = serde_json::from_str(&body).unwrap();
                            let date = headers.get("Date").unwrap().to_str().unwrap();
                            let nonce = headers.get("Nonce").unwrap().to_str().unwrap();
                            let expected_headers = sign_account_headers(
                                "POST",
                                "/login/thirdAccount/bind/sendMsg",
                                &[],
                                &body,
                                "application/json",
                                date,
                                nonce,
                            );
                            let expected_auth = expected_headers
                                .iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("Authorization"))
                                .map(|(_, v)| v.clone())
                                .unwrap();
                            let got_auth = headers
                                .get("Authorization")
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .to_string();
                            assert_eq!(got_auth, expected_auth);
                            let mut guard = st.lock().unwrap();
                            guard.send_payload = Some(parsed);
                            guard.send_auth = Some(got_auth);
                            guard.send_md5 = headers
                                .get("Content-MD5")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            Json(json!({
                                "code": "000000",
                                "data": { "msgid": "wx_bind_msg_901" }
                            }))
                        },
                    ),
                )
                .route(
                    "/login/thirdAccount/bind/checkCode",
                    post(
                        |State(st): State<Arc<Mutex<Capture>>>,
                         headers: HeaderMap,
                         body: String| async move {
                            let parsed: Value = serde_json::from_str(&body).unwrap();
                            let date = headers.get("Date").unwrap().to_str().unwrap();
                            let nonce = headers.get("Nonce").unwrap().to_str().unwrap();
                            let expected_headers = sign_account_headers(
                                "POST",
                                "/login/thirdAccount/bind/checkCode",
                                &[],
                                &body,
                                "application/json",
                                date,
                                nonce,
                            );
                            let expected_auth = expected_headers
                                .iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("Authorization"))
                                .map(|(_, v)| v.clone())
                                .unwrap();
                            let got_auth = headers
                                .get("Authorization")
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .to_string();
                            assert_eq!(got_auth, expected_auth);
                            let mut guard = st.lock().unwrap();
                            guard.check_payload = Some(parsed);
                            guard.check_auth = Some(got_auth);
                            guard.check_md5 = headers
                                .get("Content-MD5")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            Json(json!({
                                "code": "000000",
                                "data": {
                                    "session": "wx_bound_sess_77",
                                    "userid": "wx_bound_uid_77"
                                }
                            }))
                        },
                    ),
                )
                .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let origin = format!("http://{addr}");

        let msgid = wechat_bind_send_msg("rc_xyz_1", "13800138000", None, Some(&origin))
            .await
            .expect("wechat_bind_send_msg must succeed");
        assert_eq!(msgid, "wx_bind_msg_901");

        let creds = wechat_bind_check_code(
            "rc_xyz_1",
            "13800138000",
            "654321",
            &msgid,
            None,
            Some(&origin),
        )
        .await
        .expect("wechat_bind_check_code must succeed");
        assert_eq!(creds.session, "wx_bound_sess_77");
        assert_eq!(creds.userid.as_deref(), Some("wx_bound_uid_77"));
        assert_eq!(creds.phone.as_deref(), Some("13800138000"));

        {
            let cap = state.lock().unwrap();
            let sp = cap.send_payload.as_ref().unwrap();
            assert_eq!(sp["base"]["appid"], ACCOUNT_APP_ID);
            assert_eq!(sp["param"]["rcode"], "rc_xyz_1");
            assert_eq!(sp["param"]["ccode"], "86");
            assert_eq!(sp["param"]["phone"], "13800138000");
            assert_eq!(sp["param"]["expire"], 300);
            assert!(cap
                .send_auth
                .as_deref()
                .unwrap()
                .starts_with(&format!("account {ACCOUNT_ACCESS_KEY_ID}:")));
            assert!(cap.send_md5.is_some());

            let cp = cap.check_payload.as_ref().unwrap();
            assert_eq!(cp["param"]["rcode"], "rc_xyz_1");
            assert_eq!(cp["param"]["ccode"], "86");
            assert_eq!(cp["param"]["phone"], "13800138000");
            assert_eq!(cp["param"]["mcode"], "654321");
            assert_eq!(cp["param"]["msgid"], "wx_bind_msg_901");
            assert_eq!(cp["param"]["expire"], 1_209_600);
            assert!(cap.check_md5.is_some());
        }

        // 空参数校验
        assert!(wechat_bind_send_msg("", "13800138000", None, Some(&origin))
            .await
            .is_err());
        assert!(
            wechat_bind_check_code("rc", "13800138000", "", "msg", None, Some(&origin))
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn loomy_tokenless_json_yields_empty_session_and_keepalive_skips_200_biz_error() {
        let empty_obj = LoomyCredentials::parse(r#"{"userid":"u_1"}"#);
        assert!(empty_obj.session.is_empty());

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":"402","msg":"积分不足"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let prov = key_providers::save(
            &db,
            &secrets,
            aetherhub_store::key_providers::KeyProviderInput {
                id: None,
                name: "loomy-err-200".into(),
                website: None,
                base_url: format!("http://{addr}/v1"),
                api_format: ApiFormat::Loomy,
                auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
                models: vec!["auto".into()],
                enabled: Some(true),
                api_key: Some("sess_valid_1".into()),
            },
        )
        .unwrap();
        let outcome = keepalive_loomy(&db, &secrets, &prov, false).await;
        assert!(matches!(
            outcome,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));
        srv.await.unwrap();
    }
}
