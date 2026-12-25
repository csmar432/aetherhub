//! 离线零网络凭证审计、脏 JSON 清洗与防风控卫生护栏（Bundle Guard）。
//!
//! 设计目标：
//! 1. **脏 JSON 容错清洗**：剥离 UTF-8 BOM、Markdown 代码围栏与前后闲聊说明、JSON 外注释
//!    （字符串感知，绝不误伤 `https://`）、尾逗号与全角引号；支持单对象、数组、NDJSON、
//!    拼接对象流、混合纯文本行，以及双重转义 JSON 字符串字段与 Trae `storage.json` 离线解包；
//! 2. **全平台自动嗅探分拣**：覆盖 19+ 平台别名规范化、域名嗅探、专属字段指纹、Token 前缀与
//!    JWT `iss`/`aud`/claims 解析，零网络依赖；
//! 3. **防封号卫生与防降级保护**：
//!    - 清理 `Bearer `、`%3A%3A`、非法换行符；
//!    - 拦截残缺/被截断的 JWT；
//!    - **JWT 优先过期时间修复**：当 `expiresAt`/`expiresIn` 为 0、负数、单位错乱或与真实 JWT
//!      `exp` 偏差超过 120s 时自动以 JWT `exp` 修正，防止误刷新引发上游封号/吊销；
//!    - 隔离已过期且无 `refresh_token` 的访问令牌（WorkBuddy 过期即拦截）；
//!    - 自动检测并重生成多号共用或占位的硬件/设备指纹，防止串联风控；
//!    - 批次内按 `(platform, identity_key)` 去重并保留更强凭证；
//!    - 对照现有号池快照执行防降级保护，拒绝用旧/残凭证覆盖已有健康凭证。

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

/// 最大递归解包深度，防止恶意嵌套消耗栈空间。
const MAX_UNWRAP_DEPTH: usize = 4;

/// 过期时间字段与真实 JWT `exp` 允许的最大偏差（秒）。
const EXPIRY_DRIFT_TOLERANCE_SECS: i64 = 120;

/// 认为本地已有凭证处于“健康状态”的最小剩余有效期（秒）。
const EXISTING_HEALTHY_MARGIN_SECS: i64 = 120;

/// 判定新凭证比本地已有凭证“明显更旧”的宽容窗口（秒）。
const DOWNGRADE_EXPIRY_SLACK_SECS: i64 = 60;

/// 需要检查并清洗的 Token 字段名。
const TOKEN_FIELDS: &[&str] = &[
    "access_token",
    "accessToken",
    "token",
    "refresh_token",
    "refreshToken",
    "id_token",
    "idToken",
    "session",
    "llmToken",
    "llm_token",
    "api_key",
    "apiKey",
    "auth_token",
    "authToken",
    "aiOnlyToken",
    "QURIVS_LLM_API_KEY",
];

/// 需要自动解包双重转义 JSON 字符串的字段名。
const DOUBLE_ENCODED_KEYS: &[&str] = &[
    "credentials",
    "tokens",
    "auth",
    "session_json",
    "data",
    "account",
];

/// 外层包装数组/对象拍平键名。
const WRAPPER_ARRAY_KEYS: &[&str] = &[
    "accounts", "items", "contents", "records", "list", "rows", "users", "export", "result",
    "payload",
];

/// 设备/硬件指纹字段名。
const FINGERPRINT_FIELDS: &[&str] = &[
    "machine_id",
    "machineId",
    "device_id",
    "deviceId",
    "client_device_id",
    "outpost_id",
    "outpostId",
];

/// 绝对时间戳过期字段名。
const ABS_EXPIRY_FIELDS: &[&str] = &[
    "expiresAt",
    "expires_at",
    "expiredAt",
    "expired_at",
    "expiry_date",
    "expiryDate",
    "expire",
    "TokenExpireAt",
    "usable_until",
];

/// 相对有效期（TTL 秒）字段名。
const REL_EXPIRY_FIELDS: &[&str] = &["expiresIn", "expires_in"];

/// Amazon Quick 允许的官方主机后缀白名单。
const AMAZON_QUICK_ALLOWED_SUFFIXES: &[&str] = &[
    "plato.ai.aws.dev",
    "quick.aws.com",
    "quicksight.aws.amazon.com",
];

/// 审计与清洗选项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardOptions {
    #[serde(default)]
    pub platform_hint: Option<String>,
    #[serde(default)]
    pub safe_disabled: bool,
    #[serde(default)]
    pub protect_existing: bool,
    #[serde(default)]
    pub allow_expired: bool,
}

/// 本地数据库中已有凭证的健康摘要，用于防降级覆盖保护。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingCredInfo {
    pub jwt_exp_unix: Option<i64>,
    pub has_refresh: bool,
    pub enabled: bool,
}

/// 本地已有凭证只读快照：键为 `(canonical_platform, lowercase_identity_or_name_or_email)`。
#[derive(Debug, Clone, Default)]
pub struct ExistingCredSnapshot {
    entries: HashMap<(String, String), ExistingCredInfo>,
}

impl ExistingCredSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入一条已有凭证索引记录（自动规范化平台名并转为小写键）。
    pub fn insert(
        &mut self,
        platform: impl AsRef<str>,
        key: impl AsRef<str>,
        info: ExistingCredInfo,
    ) {
        let plat = canonical_platform_name(platform.as_ref())
            .map(str::to_string)
            .unwrap_or_else(|| platform.as_ref().trim().to_ascii_lowercase());
        let norm_key = key.as_ref().trim().to_ascii_lowercase();
        if !plat.is_empty() && !norm_key.is_empty() {
            self.entries.insert((plat, norm_key), info);
        }
    }

    /// 按候选身份键依次查询已有凭证快照（命中首个即返回）。
    pub fn lookup(&self, platform: &str, keys: &[&str]) -> Option<&ExistingCredInfo> {
        let plat = canonical_platform_name(platform)
            .map(str::to_string)
            .unwrap_or_else(|| platform.trim().to_ascii_lowercase());
        for raw_key in keys {
            let norm = raw_key.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if let Some(info) = self.entries.get(&(plat.clone(), norm)) {
                return Some(info);
            }
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

impl From<HashMap<(String, String), ExistingCredInfo>> for ExistingCredSnapshot {
    fn from(map: HashMap<(String, String), ExistingCredInfo>) -> Self {
        let mut snap = Self::new();
        for ((plat, key), info) in map {
            snap.insert(plat, key, info);
        }
        snap
    }
}

/// 单条凭证审计结论状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditItemStatus {
    Ready,
    Repaired,
    Blocked,
    Protected,
}

/// 面向前端/API 的单条凭证预览项（不含明文敏感令牌）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditedEntryPreview {
    pub platform: String,
    pub label: String,
    pub status: AuditItemStatus,
    pub jwt_expires_in_secs: Option<i64>,
    pub has_refresh: bool,
    pub notes: Vec<String>,
}

/// 已清洗并通过护栏校验的待导入载荷。
#[derive(Debug, Clone)]
pub enum PreparedPayload {
    Json(Value),
    PlainLine(String),
}

/// 已准备就绪、可直接交给各平台入库器落盘的单条导入项。
#[derive(Debug, Clone)]
pub struct PreparedImportItem {
    pub platform: &'static str,
    pub label: String,
    pub identity_key: String,
    pub payload: PreparedPayload,
    pub jwt_exp_unix: Option<i64>,
    pub has_refresh: bool,
    pub repaired: bool,
    pub notes: Vec<String>,
}

/// 批量导入预检审计报告。
///
/// - `ready_count`：最终可安全导入的总条目数（即 `AuditedBatch.ready.len()`，包含 `Ready` 与 `Repaired`）；
/// - `repaired_count`：其中经过自动修复的条目数（`AuditItemStatus::Repaired`）；
/// - `blocked_count`：因格式残缺、过期或安全校验失败被拦截的条目数；
/// - `protected_count`：因防降级保护被跳过覆盖的条目数。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleInspectResult {
    pub total_raw: usize,
    pub ready_count: usize,
    pub repaired_count: usize,
    pub blocked_count: usize,
    pub protected_count: usize,
    pub duplicates_merged: usize,
    pub by_platform: BTreeMap<String, usize>,
    pub repairs: Vec<String>,
    pub warnings: Vec<String>,
    pub items: Vec<AuditedEntryPreview>,
}

/// 完整审计批次：包含可直接导入的条目与结构化预检报告。
#[derive(Debug, Clone, Default)]
pub struct AuditedBatch {
    pub ready: Vec<PreparedImportItem>,
    pub inspect: BundleInspectResult,
}

// ============================================================================
// 1. 脏 JSON 预清洗与多格式解析
// ============================================================================

/// 清洗外部复制粘贴带来的脏 JSON 文本：
/// - 去除 UTF-8 BOM；
/// - 剥离 Markdown 代码围栏与前后短闲聊文本；
/// - 字符串感知地去除 `//` 单行注释与 `/* ... */` 块注释（绝不破坏 `https://`）；
/// - 字符串感知地去除 `}` / `]` 前的尾逗号；
/// - 若标准解析仍失败且存在全角/中文引号 `“` / `”`，在字符串外替换为标准 `"`。
pub fn clean_dirty_json(raw: &str) -> (String, Vec<String>) {
    let mut repairs = Vec::new();
    let mut text = raw.to_string();

    if let Some(stripped) = text.strip_prefix('\u{FEFF}') {
        text = stripped.to_string();
        repairs.push("已去除 UTF-8 BOM 头".to_string());
    }

    if let Some(extracted) = extract_markdown_fences(&text) {
        text = extracted;
        repairs.push("已剥离 Markdown 代码围栏与多余说明文本".to_string());
    } else if let Some(trimmed_prose) = strip_surrounding_prose_around_json(&text) {
        text = trimmed_prose;
        repairs.push("已剥离 JSON 前后的说明性文本".to_string());
    }

    let trimmed_before = text.trim();
    if trimmed_before.contains('{') || trimmed_before.contains('[') {
        let (no_comments, had_comments) = strip_comments_outside_strings(&text);
        if had_comments {
            repairs.push("已移除 JSON 中的 // 或 /* */ 注释".to_string());
        }
        let (no_trailing, had_trailing) = strip_trailing_commas_outside_strings(&no_comments);
        if had_trailing {
            repairs.push("已移除 JSON 中的多余尾逗号".to_string());
        }
        text = no_trailing;

        // 仅在当前无法解析为合法 JSON 流且包含全角双引号时，尝试修复全角引号
        if (text.contains('\u{201C}') || text.contains('\u{201D}')) && !is_valid_json_stream(&text)
        {
            let replaced = replace_curly_quotes_outside_strings(&text);
            let (rc, _) = strip_comments_outside_strings(&replaced);
            let (rt, had_rt) = strip_trailing_commas_outside_strings(&rc);
            if is_valid_json_stream(&rt) {
                text = rt;
                if had_rt && !had_trailing {
                    repairs.push("已移除 JSON 中的多余尾逗号".to_string());
                }
                repairs.push("已将中文/全角引号替换为标准 JSON 引号".to_string());
            }
        }
    }

    (text, repairs)
}

/// 提取 Markdown 围栏（`` ```json ... ``` `` 或 `` ``` ... ``` ``）内的主体内容。
fn extract_markdown_fences(input: &str) -> Option<String> {
    if !input.contains("```") {
        return None;
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut current: Vec<&str> = Vec::new();

    for line in input.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            if in_fence {
                blocks.push(current.join("\n"));
                current.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            current.push(line);
        }
    }
    if in_fence && !current.is_empty() {
        blocks.push(current.join("\n"));
    }

    let joined = blocks
        .into_iter()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// 当文本不含围栏、但 JSON 主体前后夹杂少量说明文字时安全剥离；
/// 若前导行疑似纯文本凭证（含 `=`、`::`、`----`、已知 Token 前缀），则不剥离以保留混合格式。
fn strip_surrounding_prose_around_json(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return None;
    }
    let start_idx = trimmed.find(['{', '['])?;
    let end_idx = trimmed.rfind(['}', ']'])?;
    if end_idx <= start_idx {
        return None;
    }
    let prefix = trimmed[..start_idx].trim();
    let suffix = trimmed[end_idx + 1..].trim();
    if prefix.is_empty() && suffix.is_empty() {
        return None;
    }
    // 检查前缀/后缀中不能包含疑似凭证行
    for line in prefix.lines().chain(suffix.lines()) {
        if looks_like_credential_line(line) {
            return None;
        }
    }
    // 只有剥离后的片段经过注释/尾逗号清洗后能解析为合法 JSON 流才采用
    let candidate = &trimmed[start_idx..=end_idx];
    let (c1, _) = strip_comments_outside_strings(candidate);
    let (c2, _) = strip_trailing_commas_outside_strings(&c1);
    if is_valid_json_stream(&c2) {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn looks_like_credential_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    t.contains("----")
        || t.contains("::eyJ")
        || t.contains("%3A%3A")
        || t.contains("%3a%3a")
        || t.contains("sessionid=")
        || t.contains("sid_guard=")
        || t.contains("__Secure-1PSID=")
        || contains_ignore_ascii_case(t, "QURIVS_LLM_API_KEY")
        || t.starts_with("eyJ")
        || t.starts_with("sk-ant-")
        || t.starts_with("xai-")
        || t.starts_with("crsr_")
        || t.starts_with("pt-")
        || t.starts_with("aoa")
        || t.starts_with("aor")
        || t.starts_with("1//")
        || t.starts_with("ya29.")
        || t.starts_with("ghu_")
        || t.starts_with("gho_")
        || t.starts_with("github_pat_")
        || t.starts_with("rt_")
        || t.starts_with("sk-sp-")
        || t.starts_with("oc_sk_")
}

fn is_valid_json_stream(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let mut count = 0usize;
    for item in &mut stream {
        match item {
            Ok(_) => count += 1,
            Err(_) => return false,
        }
    }
    count > 0
}

/// 字符串感知地剥离 `//` 与 `/* ... */` 注释。
/// 保留字符串内部一切内容，并对非字符串中 `http://` / `https://` 等 URI scheme 做防误伤保护。
fn strip_comments_outside_strings(input: &str) -> (String, bool) {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut modified = false;

    while i < len {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }

        // 检查 `//` 单行注释（避开 `scheme://` 如 `https://`）
        if ch == '/' && i + 1 < len && chars[i + 1] == '/' {
            let preceded_by_scheme_colon = i >= 2
                && chars[i - 1] == ':'
                && (chars[i - 2].is_ascii_alphanumeric() || chars[i - 2] == '+');
            if !preceded_by_scheme_colon {
                modified = true;
                i += 2;
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
        }

        // 检查 `/* ... */` 块注释
        if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
            modified = true;
            i += 2;
            while i < len {
                if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    i += 2;
                    break;
                }
                if chars[i] == '\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }

        out.push(ch);
        i += 1;
    }

    (out, modified)
}

/// 字符串感知地剥离 `}` / `]` 之前的尾逗号（允许逗号与闭合符之间存在空白与换行）。
fn strip_trailing_commas_outside_strings(input: &str) -> (String, bool) {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut modified = false;

    while i < len {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == ',' {
            let mut look = i + 1;
            while look < len && chars[look].is_whitespace() {
                look += 1;
            }
            if look < len && (chars[look] == '}' || chars[look] == ']') {
                modified = true;
                i += 1;
                continue;
            }
        }

        out.push(ch);
        i += 1;
    }

    (out, modified)
}

/// 在 ASCII `"..."` 字符串外部将全角/中文双引号 `“` / `”` 替换为标准 `"`。
fn replace_curly_quotes_outside_strings(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in input.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if ch == '\u{201C}' || ch == '\u{201D}' {
            out.push('"');
        } else {
            out.push(ch);
        }
    }
    out
}

/// 递归解包双重转义 JSON 字符串字段（`credentials`/`tokens`/`auth`/`session_json`/`data`/`account`）。
fn unwrap_double_encoded(val: &mut Value, repairs: &mut Vec<String>, depth: usize) -> bool {
    if depth >= MAX_UNWRAP_DEPTH {
        return false;
    }
    let mut changed = false;
    match val {
        Value::Array(arr) => {
            for elem in arr.iter_mut() {
                if unwrap_double_encoded(elem, repairs, depth + 1) {
                    changed = true;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if DOUBLE_ENCODED_KEYS.contains(&k.as_str()) {
                    if let Value::String(s) = v {
                        let t = s.trim();
                        if (t.starts_with('{') && t.ends_with('}'))
                            || (t.starts_with('[') && t.ends_with(']'))
                        {
                            let parsed = serde_json::from_str::<Value>(t).ok().or_else(|| {
                                let (cleaned, _) = clean_dirty_json(t);
                                serde_json::from_str::<Value>(&cleaned).ok()
                            });
                            if let Some(inner) = parsed {
                                if inner.is_object() || inner.is_array() {
                                    *v = inner;
                                    changed = true;
                                    push_unique(repairs, "已解包双重转义 JSON 字符串字段");
                                }
                            }
                        }
                    }
                }
                if unwrap_double_encoded(v, repairs, depth + 1) {
                    changed = true;
                }
            }
        }
        _ => {}
    }
    changed
}

/// 识别并解包 Trae 桌面端完整 `storage.json`（含 `iCubeAuthInfo://icube.cloudide`、
/// `telemetry.machineId` 及 `iCubeAuthInfo://icube-dc:<id>`），必要时调用离线 `tc` 解密器。
fn unwrap_trae_storage_object(
    obj: &Map<String, Value>,
    repairs: &mut Vec<String>,
) -> Option<Result<Value, String>> {
    let auth_val = obj.get("iCubeAuthInfo://icube.cloudide")?;

    let machine_id = obj
        .get("telemetry.machineId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut device_id: Option<String> = None;
    let mut private_key_pem: Option<String> = None;
    let mut public_key_pem: Option<String> = None;
    for (k, v) in obj {
        if let Some(rest) = k.strip_prefix("iCubeAuthInfo://icube-dc:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                device_id = Some(trimmed.to_string());
            } else if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                device_id = Some(s.to_string());
            }
            let decoded_dc: Option<Value> = match v {
                Value::Object(_) => Some(v.clone()),
                Value::String(s) => {
                    let t = s.trim();
                    let raw_json = if t.starts_with('{') {
                        Some(t.to_string())
                    } else {
                        crate::provider::trae::decrypt_tc_blob(t).ok()
                    };
                    raw_json
                        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
                        .filter(|val| val.is_object())
                }
                _ => None,
            };
            if let Some(dc) = decoded_dc {
                private_key_pem = str_field(&dc, &["privateKeyPEM", "device_private_key_pem"])
                    .map(str::to_string);
                public_key_pem =
                    str_field(&dc, &["publicKeyPEM", "device_public_key_pem"]).map(str::to_string);
            }
            break;
        }
    }

    let (mut auth_obj, was_encrypted) = match auth_val {
        Value::Object(m) => (m.clone(), false),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(Value::Object(m)) => (m, false),
                    _ => {
                        return Some(Err(
                            "Trae storage.json 中的 iCubeAuthInfo 字段不是合法 JSON 对象"
                                .to_string(),
                        ));
                    }
                }
            } else {
                match crate::provider::trae::decrypt_tc_blob(trimmed) {
                    Ok(decrypted) => match serde_json::from_str::<Value>(decrypted.trim()) {
                        Ok(Value::Object(m)) => (m, true),
                        _ => {
                            return Some(Err(
                                "Trae storage.json 解密后不是合法 JSON 对象".to_string()
                            ));
                        }
                    },
                    Err(e) => {
                        return Some(Err(format!("Trae storage.json 密文离线解密失败: {e}")));
                    }
                }
            }
        }
        _ => {
            return Some(Err(
                "Trae storage.json 中的 iCubeAuthInfo 字段类型不支持".to_string()
            ));
        }
    };

    auth_obj.insert("platform".to_string(), Value::String("trae".to_string()));
    if let Some(mid) = machine_id {
        if !auth_obj.contains_key("machineId") && !auth_obj.contains_key("machine_id") {
            auth_obj.insert("machineId".to_string(), Value::String(mid));
        }
    }
    if let Some(did) = device_id {
        if !auth_obj.contains_key("deviceId") && !auth_obj.contains_key("device_id") {
            auth_obj.insert("deviceId".to_string(), Value::String(did));
        }
    }
    if let Some(priv_pem) = private_key_pem {
        if !auth_obj.contains_key("privateKeyPEM")
            && !auth_obj.contains_key("device_private_key_pem")
        {
            auth_obj.insert("privateKeyPEM".to_string(), Value::String(priv_pem));
        }
    }
    if let Some(pub_pem) = public_key_pem {
        if !auth_obj.contains_key("publicKeyPEM") && !auth_obj.contains_key("device_public_key_pem")
        {
            auth_obj.insert("publicKeyPEM".to_string(), Value::String(pub_pem));
        }
    }

    if was_encrypted {
        push_unique(
            repairs,
            "已离线解密并解包 Trae storage.json 凭证（合并 machineId/deviceId）",
        );
    } else {
        push_unique(
            repairs,
            "已解包 Trae storage.json 凭证（合并 machineId/deviceId）",
        );
    }

    Some(Ok(Value::Object(auth_obj)))
}

#[derive(Debug, Clone)]
enum RawEntry {
    Json {
        value: Value,
        pre_repaired: bool,
        notes: Vec<String>,
    },
    PlainLine {
        line: String,
    },
    BlockedError {
        platform: String,
        label: String,
        reason: String,
    },
}

/// 递归拍平外层数组与常见包装对象（`accounts`/`items`/`contents`/`records`/`list`/`rows`/`users`/`export`/`result`/`payload`/`data`）。
fn flatten_json_entries(
    val: Value,
    inherited_platform: Option<&str>,
    pre_repaired: bool,
    pre_notes: &[String],
    out: &mut Vec<RawEntry>,
    global_repairs: &mut Vec<String>,
    depth: usize,
) {
    if depth >= MAX_UNWRAP_DEPTH + 4 {
        return;
    }
    match val {
        Value::Array(arr) => {
            for elem in arr {
                flatten_json_entries(
                    elem,
                    inherited_platform,
                    pre_repaired,
                    pre_notes,
                    out,
                    global_repairs,
                    depth + 1,
                );
            }
        }
        Value::Object(mut map) => {
            let mut local_notes = pre_notes.to_vec();
            let mut local_repaired = pre_repaired;

            // 0. 若当前对象的已知容器键是双重转义 JSON 字符串，先解包再决定是否拍平
            for key in DOUBLE_ENCODED_KEYS {
                if let Some(v) = map.get_mut(*key) {
                    if let Value::String(s) = v {
                        let t = s.trim();
                        if (t.starts_with('{') && t.ends_with('}'))
                            || (t.starts_with('[') && t.ends_with(']'))
                        {
                            let parsed = serde_json::from_str::<Value>(t).ok().or_else(|| {
                                let (cleaned, _) = clean_dirty_json(t);
                                serde_json::from_str::<Value>(&cleaned).ok()
                            });
                            if let Some(inner) = parsed {
                                if inner.is_object() || inner.is_array() {
                                    *v = inner;
                                    local_repaired = true;
                                    push_unique(&mut local_notes, "已解包双重转义 JSON 字符串字段");
                                    push_unique(global_repairs, "已解包双重转义 JSON 字符串字段");
                                }
                            }
                        }
                    }
                }
            }

            // 1. 检查是否为完整的 Trae storage.json
            if map.contains_key("iCubeAuthInfo://icube.cloudide") {
                match unwrap_trae_storage_object(&map, &mut local_notes) {
                    Some(Ok(unwrapped)) => {
                        for n in &local_notes {
                            push_unique(global_repairs, n);
                        }
                        out.push(RawEntry::Json {
                            value: unwrapped,
                            pre_repaired: true,
                            notes: local_notes,
                        });
                        return;
                    }
                    Some(Err(reason)) => {
                        out.push(RawEntry::BlockedError {
                            platform: "trae".to_string(),
                            label: "trae-storage.json".to_string(),
                            reason,
                        });
                        return;
                    }
                    None => {}
                }
            }

            // 1b. OpenCode auth.json: {"opencode": {"type": "api", "key": "..."}}
            if let Some(Value::Object(oc_map)) = map.get("opencode") {
                let oc_key = ["key", "api_key", "apiKey", "token"].iter().find_map(|k| {
                    oc_map
                        .get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
                if let Some(k) = oc_key {
                    if !has_direct_credential_fields(&map) {
                        let mut oc_obj = oc_map.clone();
                        oc_obj
                            .entry("platform".to_string())
                            .or_insert_with(|| Value::String("opencode-zen".to_string()));
                        oc_obj
                            .entry("api_key".to_string())
                            .or_insert(Value::String(k));
                        push_unique(
                            &mut local_notes,
                            "已解包 OpenCode auth.json（opencode.key）",
                        );
                        for n in &local_notes {
                            push_unique(global_repairs, n);
                        }
                        out.push(RawEntry::Json {
                            value: Value::Object(oc_obj),
                            pre_repaired: true,
                            notes: local_notes,
                        });
                        return;
                    }
                }
            }

            let outer_plat = map
                .get("platform")
                .or_else(|| map.get("vendor"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let next_plat = outer_plat.as_deref().or(inherited_platform);

            // 2. 外层含明确包装数组键（accounts / items / ...）
            for key in WRAPPER_ARRAY_KEYS {
                if let Some(inner) = map.get(*key) {
                    if inner.is_array() {
                        let inner_val = map.remove(*key).unwrap();
                        flatten_json_entries(
                            inner_val,
                            next_plat,
                            local_repaired,
                            &local_notes,
                            out,
                            global_repairs,
                            depth + 1,
                        );
                        return;
                    }
                }
            }

            // 3. `data` / `export` / `result` / `payload` 为数组或纯包装对象时继续下钻
            let has_direct_cred = has_direct_credential_fields(&map);
            if !has_direct_cred {
                for key in ["data", "export", "result", "payload"] {
                    if let Some(inner) = map.get(key) {
                        if inner.is_object() || inner.is_array() {
                            let inner_val = map.remove(key).unwrap();
                            let before = out.len();
                            flatten_json_entries(
                                inner_val,
                                next_plat,
                                local_repaired,
                                &local_notes,
                                out,
                                global_repairs,
                                depth + 1,
                            );
                            if out.len() > before {
                                return;
                            }
                        }
                    }
                }
            }

            // 若外层继承了 platform 而子项缺失，则补写
            if let Some(plat) = inherited_platform {
                if !map.contains_key("platform") && !map.contains_key("vendor") {
                    map.insert("platform".to_string(), Value::String(plat.to_string()));
                }
            }

            let mut item_val = Value::Object(map);
            if unwrap_double_encoded(&mut item_val, &mut local_notes, 0) {
                local_repaired = true;
            }
            for n in &local_notes {
                push_unique(global_repairs, n);
            }
            out.push(RawEntry::Json {
                value: item_val,
                pre_repaired: local_repaired,
                notes: local_notes,
            });
        }
        _ => {}
    }
}

fn has_direct_credential_fields(map: &Map<String, Value>) -> bool {
    const DIRECT_KEYS: &[&str] = &[
        "access_token",
        "accessToken",
        "refresh_token",
        "refreshToken",
        "token",
        "id_token",
        "idToken",
        "api_key",
        "apiKey",
        "cookie",
        "cookies",
        "session",
        "llmToken",
        "llm_token",
        "QURIVS_LLM_API_KEY",
        "accessKey",
        "access_key",
        "access_key_id",
        "accessKeyId",
        "ak",
        "secretKey",
        "secret_key",
        "secret_access_key",
        "secretAccessKey",
        "sk",
        "securityToken",
        "security_token",
        "securitytoken",
        "dpop_private_key_jwk",
        "dpopPrivateKeyJwk",
        "auth_token",
        "authToken",
        "credentials",
        "tokens",
        "auth",
        "claudeAiOauth",
        "sncsSession",
        "pat",
        "tasksEnabled",
        "office_identity",
        "dpopKeyPair",
        "ws_host",
        "outpostId",
    ];
    DIRECT_KEYS.iter().any(|k| map.contains_key(*k))
}

/// 从原始文本抽取全部 JSON 条目与纯文本凭证行（兼容单对象、数组、NDJSON、拼接 JSON 流与混合文本）。
fn extract_raw_entries(raw_text: &str, global_repairs: &mut Vec<String>) -> Vec<RawEntry> {
    let (cleaned, clean_repairs) = clean_dirty_json(raw_text);
    for r in clean_repairs {
        push_unique(global_repairs, &r);
    }

    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut entries = Vec::new();

    // 1. 尝试使用 serde_json 流式反序列化（通吃单对象、数组、NDJSON、拼接 `{...}{...}`）
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
        let mut parsed_any = false;
        let mut last_good_offset = 0usize;
        let mut stream_err = false;
        let mut first_err: Option<String> = None;

        while let Some(res) = stream.next() {
            match res {
                Ok(val) => {
                    parsed_any = true;
                    last_good_offset = stream.byte_offset();
                    flatten_json_entries(val, None, false, &[], &mut entries, global_repairs, 0);
                }
                Err(e) => {
                    stream_err = true;
                    first_err = Some(e.to_string());
                    break;
                }
            }
        }

        if parsed_any && !stream_err {
            return entries;
        }
        if parsed_any && stream_err && last_good_offset < trimmed.len() {
            // 对流式解析中断后的剩余尾部按行兜底解析
            parse_mixed_lines(&trimmed[last_good_offset..], &mut entries, global_repairs);
            return entries;
        }
        if !parsed_any {
            let reason = match first_err {
                Some(err) => format!("JSON 格式损坏或被截断，无法解析（{err}），已拦截"),
                None => "JSON 格式损坏或被截断，无法解析，已拦截".to_string(),
            };
            entries.push(RawEntry::BlockedError {
                platform: "unknown".to_string(),
                label: "json".to_string(),
                reason,
            });
            return entries;
        }
    }

    // 1.5 单份多行 QuWork `.credentials.yaml` 文件：整份作为一条凭证保留，防止按行拆成多个非法账号。
    if !trimmed.starts_with('{')
        && !trimmed.starts_with('[')
        && trimmed.lines().count() > 1
        && trimmed.to_ascii_lowercase().contains("qurivs_llm_api_key:")
    {
        let non_comment_lines: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("//"))
            .collect();
        let yaml_key_count = non_comment_lines
            .iter()
            .filter(|l| {
                let t = l.trim_start_matches('-').trim();
                t.split_once(':').is_some_and(|(k, _)| {
                    k.trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .eq_ignore_ascii_case("QURIVS_LLM_API_KEY")
                })
            })
            .count();
        let looks_like_yaml = non_comment_lines
            .iter()
            .all(|l| l.contains(':') || l.starts_with('-'));
        if yaml_key_count == 1 && looks_like_yaml {
            entries.push(RawEntry::PlainLine {
                line: trimmed.to_string(),
            });
            return entries;
        }
    }

    // 2. 回退到逐行混合解析（行首 `{`/`[` 按脏 JSON 尝试解析，其余非注释行视为纯文本凭证）
    parse_mixed_lines(trimmed, &mut entries, global_repairs);
    entries
}

fn parse_mixed_lines(text: &str, entries: &mut Vec<RawEntry>, global_repairs: &mut Vec<String>) {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if line.starts_with('{') || line.starts_with('[') {
            let (cleaned_line, line_repairs) = clean_dirty_json(line);
            if let Ok(val) = serde_json::from_str::<Value>(&cleaned_line) {
                for r in line_repairs {
                    push_unique(global_repairs, &r);
                }
                flatten_json_entries(val, None, false, &[], entries, global_repairs, 0);
                continue;
            }
        }
        entries.push(RawEntry::PlainLine {
            line: line.to_string(),
        });
    }
}

// ============================================================================
// 2. 全平台规范化与自动嗅探
// ============================================================================

/// 将任意平台别名统一映射为规范平台名（覆盖全生态 19+ 平台）。
pub fn canonical_platform_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "all" => None,
        "chatgpt" | "codex" | "openai-oauth" | "openai_oauth" | "gpt" => Some("chatgpt"),
        "claude" | "claude-code" | "claude_code" | "anthropic-oauth" | "anthropic_oauth" => {
            Some("claude")
        }
        "antigravity" | "google-antigravity" | "google_antigravity" | "ag" => Some("antigravity"),
        "kiro" | "amazon-q" | "amazon_q" | "codewhisperer" => Some("kiro"),
        "qoder" | "qoder-cn" | "qoder_cn" | "cosy" => Some("qoder"),
        "zcode" | "zai" | "z.ai" | "bigmodel" | "zhipu" => Some("zcode"),
        "gemini-web" | "gemini_web" | "geminiweb" | "gemini" => Some("gemini-web"),
        "cursor" => Some("cursor"),
        "workbuddy" | "work-buddy" | "work_buddy" | "codebuddy" | "code-buddy" | "code_buddy"
        | "wb" => Some("workbuddy"),
        "doubao" | "doubao-web" | "doubao_web" | "bytedance-doubao" => Some("doubao"),
        "amazon-quick" | "amazon_quick" | "aws-quick" | "aws_quick" | "quickwork" | "quick" => {
            Some("amazon-quick")
        }
        "trae" | "trae-cn" | "trae_cn" | "trae-intl" | "trae-global" | "trae-solo" | "marscode" => {
            Some("trae")
        }
        "loomy" | "loomyad" | "xunfei-loomy" | "iflytek-loomy" => Some("loomy"),
        "quwork" | "qu-work" | "qu_work" | "qurivs" | "rrzu" => Some("quwork"),
        "raccoon" | "office-raccoon" | "office_raccoon" | "xiaohuanxiong" | "sensetime"
        | "box-agent" => Some("raccoon"),
        "codearts" | "code-arts" | "code_arts" | "huawei-codearts" | "huaweicloud-codearts" => {
            Some("codearts")
        }
        "kimicode" | "kimi-code" | "kimi_code" | "kimi-coding" | "kimi" => Some("kimicode"),
        "qwen-code" | "qwen_code" | "qwencode" | "qwen-cli" | "qwen_cli" | "qwen-oauth" => {
            Some("qwen-code")
        }
        "iflow" | "iflow-cli" | "iflow_cli" | "xinliu" => Some("iflow"),
        "bailian-coding" | "bailian_coding" | "dashscope-coding" | "bailian-coding-plan" => {
            Some("bailian-coding")
        }
        "opencode-zen" | "opencode_zen" | "opencode" | "zen" => Some("opencode-zen"),
        "catpaw" | "cat-paw" | "cat_paw" | "catdesk" | "meituan-catpaw" => Some("catpaw"),
        "copilot" | "github-copilot" | "github_copilot" | "gh-copilot" | "gh_copilot" => {
            Some("copilot")
        }
        "provider" | "key_provider" | "key-provider" | "apikey" | "api_key" | "custom" => {
            Some("provider")
        }
        "openai" => Some("openai_ambiguous"),
        "anthropic" => Some("anthropic_ambiguous"),
        _ => None,
    }
}

/// 从可能带有 `Bearer `、`%3A%3A`、`<jwt>::<uid>` 或 `<uid>::<jwt>` 的令牌串中提取纯 JWT 片段。
fn extract_jwt_candidate(raw: &str) -> Option<String> {
    let stripped = strip_bearer_prefix(raw.trim());
    let decoded_sep = stripped.replace("%3A%3A", "::").replace("%3a%3a", "::");
    let trimmed = decoded_sep.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((left, right)) = trimmed.split_once("::") {
        let l = left.trim();
        let r = right.trim();
        if l.starts_with("eyJ") {
            return Some(l.to_string());
        }
        if r.starts_with("eyJ") {
            return Some(r.to_string());
        }
        if l.split('.').count() == 3 {
            return Some(l.to_string());
        }
        if r.split('.').count() == 3 {
            return Some(r.to_string());
        }
    }
    Some(trimmed.to_string())
}

/// 解析 JWT payload JSON 对象；自动兼容 `Bearer ` 前缀、`<jwt>::<uid>` 与 `<uid>::<jwt>`。
pub fn decode_jwt_payload(token: &str) -> Option<Value> {
    let candidate = extract_jwt_candidate(token)?;
    let mut parts = candidate.split('.');
    let head = parts.next()?;
    let body = parts.next()?;
    let sig = parts.next()?;
    if parts.next().is_some() || head.is_empty() || body.is_empty() || sig.is_empty() {
        return None;
    }
    // 同时校验 header 也是有效 Base64 JSON，防止截断/垃圾串误判
    let head_bytes = decode_base64_flexible(head)?;
    let head_val: Value = serde_json::from_slice(&head_bytes).ok()?;
    if !head_val.is_object() {
        return None;
    }

    let body_bytes = decode_base64_flexible(body)?;
    let body_val: Value = serde_json::from_slice(&body_bytes).ok()?;
    if body_val.is_object() {
        Some(body_val)
    } else {
        None
    }
}

fn decode_base64_flexible(seg: &str) -> Option<Vec<u8>> {
    let no_pad = seg.trim_end_matches('=');
    URL_SAFE_NO_PAD
        .decode(no_pad)
        .or_else(|_| {
            let rem = no_pad.len() % 4;
            let padded = if rem == 0 {
                no_pad.to_string()
            } else {
                format!("{no_pad}{}", "=".repeat(4 - rem))
            };
            STANDARD.decode(padded)
        })
        .ok()
}

/// 从 JWT 提取真实过期时间（Unix 秒）；自动兼容毫秒级 `exp`（`> 1_000_000_000_000`）、
/// `Bearer ` 前缀以及 `<jwt>::<uid>` / `<uid>::<jwt>`。
pub fn extract_jwt_exp_unix(token: &str) -> Option<i64> {
    let claims = decode_jwt_payload(token)?;
    let raw_exp = claims.get("exp").and_then(value_to_i64)?;
    if raw_exp <= 0 {
        return None;
    }
    if raw_exp > 1_000_000_000_000 {
        Some(raw_exp / 1000)
    } else {
        Some(raw_exp)
    }
}

fn detect_jwt_platform(jwt: &str) -> Option<&'static str> {
    let claims = decode_jwt_payload(jwt)?;
    if claims.get("https://api.openai.com/auth").is_some()
        || claims.get("https://api.openai.com/profile").is_some()
    {
        return Some("chatgpt");
    }

    let iss = claims
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let aud = match claims.get("aud") {
        Some(Value::String(s)) => s.to_ascii_lowercase(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase(),
        _ => String::new(),
    };
    let combined = format!("{iss} {aud}");

    if combined.contains("openai.com") {
        return Some("chatgpt");
    }
    if combined.contains("cursor")
        || combined.contains("workos")
        || claims.get("type").and_then(Value::as_str) == Some("session")
    {
        return Some("cursor");
    }
    if combined.contains("z.ai") || combined.contains("bigmodel") || combined.contains("zhipu") {
        return Some("zcode");
    }
    if combined.contains("sensetime") || combined.contains("xiaohuanxiong") {
        return Some("raccoon");
    }
    if combined.contains("tencent")
        || combined.contains("codebuddy")
        || combined.contains("workbuddy")
    {
        return Some("workbuddy");
    }
    if combined.contains("trae") || combined.contains("marscode") || combined.contains("icube") {
        return Some("trae");
    }
    if combined.contains("kimi") || combined.contains("moonshot") {
        return Some("kimicode");
    }
    if combined.contains("qwen.ai") || combined.contains("qwen-code") {
        return Some("qwen-code");
    }
    if combined.contains("iflow.cn") || combined.contains("iflow") {
        return Some("iflow");
    }
    None
}

fn sniff_platform_from_url(url: &str) -> Option<&'static str> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("copilot.tencent.com")
        || lower.contains("workbuddy")
        || lower.contains("codebuddy")
    {
        return Some("workbuddy");
    }
    if lower.contains("doubao.com") {
        return Some("doubao");
    }
    if lower.contains("loomyad.xunfei.cn") || lower.contains("loomy.xunfei.cn") {
        return Some("loomy");
    }
    if lower.contains("quwork.cn") || lower.contains("rrzu.com") {
        return Some("quwork");
    }
    if lower.contains("xiaohuanxiong.com") || lower.contains("sensetime.com") {
        return Some("raccoon");
    }
    if lower.contains("myhuaweicloud.com") || lower.contains("codearts") {
        return Some("codearts");
    }
    if lower.contains("trae.ai") || lower.contains("trae.cn") || lower.contains("mchost.guru") {
        return Some("trae");
    }
    if lower.contains("catpaw.meituan.com") || lower.contains("nocode.cn") {
        return Some("catpaw");
    }
    if lower.contains("api.kimi.com/coding") || lower.contains("api.kimi.ai/coding") {
        return Some("kimicode");
    }
    if lower.contains("portal.qwen.ai") || lower.contains("qwen.ai") {
        return Some("qwen-code");
    }
    if lower.contains("apis.iflow.cn")
        || lower.contains("platform.iflow.cn")
        || lower.contains("iflow.cn")
    {
        return Some("iflow");
    }
    if lower.contains("coding.dashscope.aliyuncs.com")
        || lower.contains("coding-intl.dashscope.aliyuncs.com")
    {
        return Some("bailian-coding");
    }
    if lower.contains("opencode.ai/zen") {
        return Some("opencode-zen");
    }
    if lower.contains("plato.ai.aws.dev")
        || lower.contains("quick.aws.com")
        || lower.contains("quicksight.aws.amazon.com")
    {
        return Some("amazon-quick");
    }
    if lower.contains("githubcopilot.com") {
        return Some("copilot");
    }
    None
}

/// 自动识别 JSON 凭证所属平台：
/// 优先级：显式提示 > 显式平台/格式字段 > URL 域名嗅探 > 平台专属字段指纹 >
/// Token 前缀 > JWT claims > 通用 `provider` 回退。
pub fn classify_json_item(item: &Value, explicit_hint: Option<&str>) -> Option<&'static str> {
    if let Some(h) = explicit_hint.and_then(canonical_platform_name) {
        if h != "openai_ambiguous" && h != "anthropic_ambiguous" {
            return Some(h);
        }
    }

    let creds = item
        .get("credentials")
        .or_else(|| item.get("tokens"))
        .or_else(|| item.get("auth"))
        .or_else(|| item.get("token"))
        .or_else(|| item.get("env"))
        .filter(|v| v.is_object())
        .unwrap_or(item);

    let url_candidates = [
        str_field(
            creds,
            &[
                "base_url",
                "baseUrl",
                "resource_url",
                "resourceUrl",
                "endpoint",
                "ws_host",
                "wsHost",
                "tenant_url",
                "tenantUrl",
                "api_host",
                "account_host",
                "ANTHROPIC_BASE_URL",
                "DASHSCOPE_BASE_URL",
            ],
        ),
        str_field(
            item,
            &[
                "base_url",
                "baseUrl",
                "resource_url",
                "resourceUrl",
                "endpoint",
                "ws_host",
                "wsHost",
                "tenant_url",
                "tenantUrl",
                "api_host",
                "account_host",
                "ANTHROPIC_BASE_URL",
                "DASHSCOPE_BASE_URL",
            ],
        ),
    ];

    let has_base_url = str_field(creds, &["base_url", "baseUrl"])
        .or_else(|| str_field(item, &["base_url", "baseUrl"]))
        .is_some();

    let item_type = str_field(
        item,
        &["type", "auth_mode", "authMode", "auth_kind", "authKind"],
    )
    .unwrap_or("")
    .to_ascii_lowercase();

    // 1. 显式 platform / vendor / api_format / apiFormat
    if let Some(raw_plat) = str_field(item, &["platform", "vendor", "api_format", "apiFormat"])
        .or_else(|| str_field(creds, &["platform", "vendor", "api_format", "apiFormat"]))
    {
        if let Some(mapped) = canonical_platform_name(raw_plat) {
            return match mapped {
                "openai_ambiguous" => {
                    if let Some(u) = url_candidates
                        .into_iter()
                        .flatten()
                        .find_map(sniff_platform_from_url)
                    {
                        Some(u)
                    } else if has_base_url || item_type == "apikey" || item_type == "api_key" {
                        Some("provider")
                    } else {
                        Some("chatgpt")
                    }
                }
                "anthropic_ambiguous" => {
                    if let Some(u) = url_candidates
                        .into_iter()
                        .flatten()
                        .find_map(sniff_platform_from_url)
                    {
                        Some(u)
                    } else if has_base_url {
                        Some("provider")
                    } else {
                        Some("claude")
                    }
                }
                other => Some(other),
            };
        }
    }

    // CLIProxyAPI / auth-dir/*.json 顶层 `type`
    if !item_type.is_empty() {
        if let Some(mapped) = canonical_platform_name(&item_type) {
            if mapped != "provider"
                && mapped != "openai_ambiguous"
                && mapped != "anthropic_ambiguous"
            {
                return Some(mapped);
            }
        }
    }

    // Qwen Code / iFlow settings.json 的 `selectedAuthType` 显式字段
    if let Some(selected_auth) = str_field(item, &["selectedAuthType", "selected_auth_type"])
        .or_else(|| str_field(creds, &["selectedAuthType", "selected_auth_type"]))
    {
        match selected_auth.trim().to_ascii_lowercase().as_str() {
            "iflow" | "iflow-cli" | "oauth-iflow" => return Some("iflow"),
            "qwen-oauth" | "qwen-code" | "qwencode" => return Some("qwen-code"),
            _ => {}
        }
    }

    // 2. base_url / ws_host / tenant_url 域名嗅探（优先于通用 provider）
    for u in url_candidates.into_iter().flatten() {
        if let Some(p) = sniff_platform_from_url(u) {
            return Some(p);
        }
    }

    // 3. 平台专属 Schema 指纹
    if item.get("tasksEnabled").is_some()
        || item.get("tasks_enabled").is_some()
        || creds.get("tasksEnabled").is_some()
        || creds.get("tasks_enabled").is_some()
    {
        return Some("workbuddy");
    }

    if let Some(cookie) =
        str_field(creds, &["cookie", "cookies"]).or_else(|| str_field(item, &["cookie", "cookies"]))
    {
        if cookie.contains("__Secure-1PSID=") {
            return Some("gemini-web");
        }
        if cookie.contains("sessionid=")
            || cookie.contains("sessionid_ss=")
            || cookie.contains("sid_guard=")
            || cookie.contains("sid_tt=")
        {
            return Some("doubao");
        }
        if contains_ignore_ascii_case(cookie, "BXAuth=") {
            return Some("iflow");
        }
    }

    if has_iflow_bxauth_json(item) {
        return Some("iflow");
    }

    if let Some(oc_val) = item.get("opencode") {
        if str_field(oc_val, &["key", "api_key", "apiKey", "token"]).is_some() {
            return Some("opencode-zen");
        }
    }

    if item.get("sncsSession").is_some()
        || creds.get("sncsSession").is_some()
        || str_field(
            item,
            &[
                "ws_host",
                "wsHost",
                "outpostId",
                "outpost_id",
                "actor_arn",
                "actorArn",
            ],
        )
        .is_some()
        || str_field(
            creds,
            &[
                "ws_host",
                "wsHost",
                "outpostId",
                "outpost_id",
                "actor_arn",
                "actorArn",
            ],
        )
        .is_some()
    {
        return Some("amazon-quick");
    }

    if item.get("iCubeAuthInfo://icube.cloudide").is_some()
        || str_field(item, &["userRegion", "user_region", "aiOnlyToken"]).is_some()
        || str_field(creds, &["userRegion", "user_region", "aiOnlyToken"]).is_some()
        || item.get("TokenExpireAt").is_some()
    {
        return Some("trae");
    }

    if str_field(item, &["session"])
        .or_else(|| str_field(creds, &["session"]))
        .is_some()
        && (has_any_key(item, &["userid", "userId", "user_id"])
            || has_any_key(creds, &["userid", "userId", "user_id"]))
    {
        return Some("loomy");
    }

    if str_field(item, &["llmToken", "llm_token", "QURIVS_LLM_API_KEY"]).is_some()
        || str_field(creds, &["llmToken", "llm_token", "QURIVS_LLM_API_KEY"]).is_some()
    {
        return Some("quwork");
    }

    if item.get("office_identity").is_some()
        || creds.get("office_identity").is_some()
        || item.get("officeIdentity").is_some()
        || creds.get("officeIdentity").is_some()
    {
        return Some("raccoon");
    }

    let ak_keys = &[
        "accessKey",
        "access_key",
        "access_key_id",
        "accessKeyId",
        "ak",
        "access",
    ];
    let sk_keys = &[
        "secretKey",
        "secret_key",
        "secret_access_key",
        "secretAccessKey",
        "sk",
        "secret",
    ];
    let has_ak_sk = (str_field(item, ak_keys).is_some() && str_field(item, sk_keys).is_some())
        || (str_field(creds, ak_keys).is_some() && str_field(creds, sk_keys).is_some());
    if has_ak_sk
        || str_field(item, &["securitytoken", "security_token", "securityToken"]).is_some()
        || str_field(creds, &["securitytoken", "security_token", "securityToken"]).is_some()
        || item.get("dpopKeyPair").is_some()
        || creds.get("dpopKeyPair").is_some()
        || item.get("dpop_key_pair").is_some()
        || creds.get("dpop_key_pair").is_some()
        || item.get("dpop_private_key_jwk").is_some()
        || creds.get("dpop_private_key_jwk").is_some()
        || item.get("dpopPrivateKeyJwk").is_some()
        || creds.get("dpopPrivateKeyJwk").is_some()
    {
        return Some("codearts");
    }

    if let Some(scope) = str_field(item, &["scope"]).or_else(|| str_field(creds, &["scope"])) {
        if scope.eq_ignore_ascii_case("kimi-code")
            || scope.to_ascii_lowercase().contains("kimi-code")
        {
            return Some("kimicode");
        }
    }

    if item
        .get("auth")
        .and_then(|a| str_field(a, &["accessToken", "access_token"]))
        .is_some()
        && item
            .get("account")
            .is_some_and(|acc| acc.get("uid").is_some() || acc.get("loginName").is_some())
    {
        return Some("catpaw");
    }

    if item.get("claudeAiOauth").is_some()
        || str_field(creds, &["accountUuid", "account_uuid"]).is_some()
        || str_field(item, &["accountUuid", "account_uuid"]).is_some()
    {
        return Some("claude");
    }

    if let Some(pat) = str_field(creds, &["pat"]).or_else(|| str_field(item, &["pat"])) {
        if pat.starts_with("pt-") {
            return Some("qoder");
        }
    }

    // 4. Token 前缀嗅探
    let access = str_field(
        creds,
        &[
            "access_token",
            "accessToken",
            "token",
            "auth_token",
            "authToken",
        ],
    )
    .or_else(|| {
        str_field(
            item,
            &[
                "access_token",
                "accessToken",
                "token",
                "auth_token",
                "authToken",
            ],
        )
    });
    let refresh = str_field(creds, &["refresh_token", "refreshToken"])
        .or_else(|| str_field(item, &["refresh_token", "refreshToken"]));
    let id_tok = str_field(creds, &["id_token", "idToken"])
        .or_else(|| str_field(item, &["id_token", "idToken"]));
    let api_key = str_field(creds, &["api_key", "apiKey", "setup_token", "setupToken"])
        .or_else(|| str_field(item, &["api_key", "apiKey", "setup_token", "setupToken"]));

    let env_key_1 = str_field(creds, &["BAILIAN_CODING_API_KEY"])
        .or_else(|| str_field(item, &["BAILIAN_CODING_API_KEY"]));
    let env_key_2 = str_field(creds, &["ANTHROPIC_AUTH_TOKEN"])
        .or_else(|| str_field(item, &["ANTHROPIC_AUTH_TOKEN"]));
    let env_key_3 = str_field(creds, &["DASHSCOPE_API_KEY"])
        .or_else(|| str_field(item, &["DASHSCOPE_API_KEY"]));

    for raw_k in [api_key, access, env_key_1, env_key_2, env_key_3]
        .into_iter()
        .flatten()
    {
        let k = strip_bearer_prefix(raw_k);
        if k.starts_with("sk-ant-") {
            return Some("claude");
        }
        if k.starts_with("xai-") {
            return Some("provider");
        }
        if k.starts_with("crsr_") {
            return Some("cursor");
        }
        if k.starts_with("pt-") {
            return Some("qoder");
        }
        if k.starts_with("aoa") {
            return Some("kiro");
        }
        if k.starts_with("ya29.") {
            return Some("antigravity");
        }
        if k.starts_with("ghu_") || k.starts_with("gho_") || k.starts_with("github_pat_") {
            return Some("copilot");
        }
        if k.starts_with("sk-sp-") {
            return Some("bailian-coding");
        }
        if k.starts_with("oc_sk_") {
            return Some("opencode-zen");
        }
    }

    if let Some(rt) = refresh.map(strip_bearer_prefix) {
        if rt.starts_with("aor") {
            return Some("kiro");
        }
        if rt.starts_with("1//") {
            return Some("antigravity");
        }
        if rt.starts_with("sk-ant-ort") {
            return Some("claude");
        }
        if rt.starts_with("rt_") {
            if str_field(
                creds,
                &["profileArn", "profile_arn", "clientId", "client_id"],
            )
            .is_some()
                || str_field(
                    item,
                    &["profileArn", "profile_arn", "clientId", "client_id"],
                )
                .is_some()
            {
                return Some("kiro");
            }
            return Some("chatgpt");
        }
    }

    if str_field(creds, &["profileArn", "profile_arn"]).is_some()
        || str_field(item, &["profileArn", "profile_arn"]).is_some()
    {
        return Some("kiro");
    }

    if str_field(creds, &["project_id", "projectId"]).is_some()
        || str_field(item, &["project_id", "projectId"]).is_some()
    {
        return Some("antigravity");
    }

    // 5. JWT claims 嗅探
    for tok in [access, id_tok, api_key].into_iter().flatten() {
        if let Some(p) = detect_jwt_platform(tok) {
            return Some(p);
        }
    }

    if str_field(creds, &["chatgpt_account_id", "chatgptAccountId"]).is_some()
        || str_field(item, &["chatgpt_account_id", "chatgptAccountId"]).is_some()
        || item.get("tokens").is_some_and(Value::is_object)
    {
        return Some("chatgpt");
    }

    if str_field(
        creds,
        &[
            "cursor_password",
            "cursorPassword",
            "workos_cursor_session_token",
        ],
    )
    .is_some()
        || str_field(
            item,
            &[
                "cursor_password",
                "cursorPassword",
                "workos_cursor_session_token",
            ],
        )
        .is_some()
    {
        return Some("cursor");
    }

    // 6. 通用 provider 回退（必须同时有 base_url 与 api_key）
    if has_base_url && api_key.is_some() {
        return Some("provider");
    }

    // 7. Qwen Code oauth_creds.json（expiry_date + refresh_token + qwen 线索），
    //    置于前缀嗅探、JWT 嗅探与通用 provider 之后，并避开 qoder / bailian。
    let explicit_plat_lower = str_field(item, &["platform", "vendor", "api_format", "apiFormat"])
        .or_else(|| str_field(creds, &["platform", "vendor", "api_format", "apiFormat"]))
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let has_bailian_or_qoder_marker = explicit_plat_lower.contains("qoder")
        || explicit_plat_lower.contains("bailian")
        || explicit_plat_lower.contains("dashscope")
        || item.get("pat").is_some()
        || creds.get("pat").is_some()
        || url_candidates.into_iter().flatten().any(|u| {
            let low = u.to_ascii_lowercase();
            low.contains("dashscope") || low.contains("bailian")
        });
    if !has_bailian_or_qoder_marker {
        let oauth_obj = item
            .get("oauth_creds")
            .or_else(|| item.get("oauthCreds"))
            .or_else(|| creds.get("oauth_creds"))
            .or_else(|| creds.get("oauthCreds"))
            .filter(|v| v.is_object());
        let mut has_expiry_date = false;
        let mut has_rt = false;
        let mut has_qwen_hint = false;
        for obj in oauth_obj.into_iter().chain([creds, item]) {
            if obj.get("expiry_date").is_some() || obj.get("expiryDate").is_some() {
                has_expiry_date = true;
            }
            if str_field(obj, &["refresh_token", "refreshToken"]).is_some() {
                has_rt = true;
            }
            for k in [
                "resource_url",
                "resourceUrl",
                "scope",
                "source",
                "name",
                "label",
                "email",
                "client",
            ] {
                if let Some(s) = obj.get(k).and_then(Value::as_str) {
                    if contains_ignore_ascii_case(s, "qwen") {
                        has_qwen_hint = true;
                    }
                }
            }
        }
        if has_expiry_date && has_rt && has_qwen_hint {
            return Some("qwen-code");
        }
    }

    if let Some(k) = api_key {
        if k.split('.').count() == 2 && !k.contains(char::is_whitespace) {
            return Some("zcode");
        }
    }

    None
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn looks_like_json_property_line(line: &str) -> bool {
    let t = line.trim();
    let Some(rest) = t.strip_prefix('"') else {
        return false;
    };
    let mut escaped = false;
    for (i, ch) in rest.char_indices() {
        if ch == '\n' || ch == '\r' {
            return false;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return rest[i + 1..].trim_start().starts_with(':');
        }
    }
    false
}

/// 自动识别纯文本单行凭证所属平台。
pub fn classify_plain_line(line: &str, explicit_hint: Option<&str>) -> Option<&'static str> {
    let t = line.trim();
    if t.is_empty()
        || t.starts_with('#')
        || t.starts_with("//")
        || looks_like_json_property_line(t)
        || t.starts_with('{')
        || t.starts_with('[')
    {
        return None;
    }
    if let Some(h) = explicit_hint.and_then(canonical_platform_name) {
        if h != "openai_ambiguous" && h != "anthropic_ambiguous" {
            return Some(h);
        }
    }

    if t.contains("__Secure-1PSID=") {
        return Some("gemini-web");
    }
    if t.contains("sessionid=")
        || t.contains("sessionid_ss=")
        || t.contains("sid_guard=")
        || t.contains("sid_tt=")
    {
        return Some("doubao");
    }
    if contains_ignore_ascii_case(t, "QURIVS_LLM_API_KEY") {
        return Some("quwork");
    }
    if contains_ignore_ascii_case(t, "BXAuth=") {
        return Some("iflow");
    }

    let bare = strip_bearer_prefix(t);
    if bare.starts_with("sk-ant-") {
        return Some("claude");
    }
    if bare.starts_with("xai-") {
        return Some("provider");
    }
    if bare.starts_with("pt-") || bare.starts_with("cn pt-") || bare.starts_with("global pt-") {
        return Some("qoder");
    }
    if bare.contains("1//") || bare.starts_with("ya29.") {
        return Some("antigravity");
    }
    if bare.starts_with("aoa") || bare.starts_with("aor") {
        return Some("kiro");
    }
    if bare.starts_with("ghu_") || bare.starts_with("gho_") || bare.starts_with("github_pat_") {
        return Some("copilot");
    }
    if bare.starts_with("crsr_") {
        return Some("cursor");
    }
    for seg in bare.split("----").map(str::trim) {
        let tok_part = strip_bearer_prefix(seg);
        if tok_part.starts_with("sk-sp-") {
            return Some("bailian-coding");
        }
        if tok_part.starts_with("oc_sk_") {
            return Some("opencode-zen");
        }
    }

    let decoded_sep = bare.replace("%3A%3A", "::").replace("%3a%3a", "::");
    if decoded_sep.contains("::eyJ")
        || (decoded_sep.starts_with("eyJ") && decoded_sep.contains("::"))
    {
        if let Some(p) = detect_jwt_platform(&decoded_sep) {
            return Some(p);
        }
        return Some("cursor");
    }

    for seg in bare.split("----").map(str::trim) {
        let s = strip_bearer_prefix(seg);
        if s.starts_with("eyJ") {
            if let Some(p) = detect_jwt_platform(s) {
                return Some(p);
            }
        }
    }

    if bare.starts_with("eyJ") {
        if let Some(p) = detect_jwt_platform(bare) {
            return Some(p);
        }
    }

    if bare.contains('@') && bare.contains("----") {
        return Some("cursor");
    }
    if bare.starts_with("rt_") {
        return Some("chatgpt");
    }

    None
}

// ============================================================================
// 3. 主入口：防风控清洗、JWT 优先过期修复、指纹去重与防降级保护
// ============================================================================

struct EvaluatedCandidate {
    platform: &'static str,
    label: String,
    identity_key: String,
    lookup_keys: Vec<String>,
    payload: PreparedPayload,
    jwt_exp_unix: Option<i64>,
    has_refresh: bool,
    repaired: bool,
    notes: Vec<String>,
}

/// 执行完整的离线零网络凭证审计、清洗与安全护栏：
/// 返回通过审核的 `ready` 条目与面向前端的 `inspect` 报告。
pub fn audit_and_sanitize(
    raw_text: &str,
    opts: &GuardOptions,
    existing: &ExistingCredSnapshot,
) -> AuditedBatch {
    let now_unix = current_unix_secs();
    let mut inspect = BundleInspectResult::default();

    let raw_entries = extract_raw_entries(raw_text, &mut inspect.repairs);
    inspect.total_raw = raw_entries.len();

    if opts.safe_disabled && !raw_entries.is_empty() {
        inspect.warnings.push(
            "已开启安全导入模式：新账号落库后将保持禁用状态，待绑定独立代理后再启用".to_string(),
        );
    }

    let mut dedup_candidates: Vec<EvaluatedCandidate> = Vec::new();
    let mut dedup_index: HashMap<(&'static str, String), usize> = HashMap::new();
    let mut blocked_previews: Vec<AuditedEntryPreview> = Vec::new();

    for (idx, entry) in raw_entries.into_iter().enumerate() {
        match entry {
            RawEntry::BlockedError {
                platform,
                label,
                reason,
            } => {
                inspect.blocked_count += 1;
                blocked_previews.push(AuditedEntryPreview {
                    platform,
                    label,
                    status: AuditItemStatus::Blocked,
                    jwt_expires_in_secs: None,
                    has_refresh: false,
                    notes: vec![reason],
                });
            }
            RawEntry::Json {
                mut value,
                pre_repaired,
                notes: pre_notes,
            } => {
                let Some(platform) = classify_json_item(&value, opts.platform_hint.as_deref())
                else {
                    inspect.blocked_count += 1;
                    blocked_previews.push(AuditedEntryPreview {
                        platform: "unknown".to_string(),
                        label: format!("entry#{}", idx + 1),
                        status: AuditItemStatus::Blocked,
                        jwt_expires_in_secs: None,
                        has_refresh: false,
                        notes: vec![
                            "无法自动识别该 JSON 凭证所属平台，请指定平台后重试".to_string()
                        ],
                    });
                    continue;
                };

                let mut item_notes = pre_notes;
                let mut repaired = pre_repaired;

                // Step A: Token 与 Cookie 字符串清洗
                if sanitize_json_tokens(&mut value, &mut item_notes, &mut inspect.repairs) {
                    repaired = true;
                }

                // 提取身份与标签（在清洗之后，保证准确）
                let primary_token = extract_primary_json_token(platform, &value);
                let has_refresh = has_json_refresh_token(&value)
                    || (platform == "iflow" && has_iflow_bxauth_json(&value));
                let (label, identity_key, lookup_keys) =
                    extract_json_identity(platform, &value, primary_token.as_deref(), idx);

                // Step B: 残缺/截断 JWT 拦截
                if let Some(tok) = primary_token.as_deref() {
                    if looks_like_jwt_prefix(tok) && decode_jwt_payload(tok).is_none() {
                        inspect.blocked_count += 1;
                        item_notes.push("JWT 令牌格式残缺或被截断，已拦截".to_string());
                        blocked_previews.push(AuditedEntryPreview {
                            platform: platform.to_string(),
                            label,
                            status: AuditItemStatus::Blocked,
                            jwt_expires_in_secs: None,
                            has_refresh,
                            notes: item_notes,
                        });
                        continue;
                    }
                }

                // Step C: JWT 优先过期时间提取与异常 expiresAt/expiresIn 修正
                let jwt_exp_unix = extract_json_jwt_exp(&value, primary_token.as_deref());
                if let Some(exp) = jwt_exp_unix {
                    if repair_json_expiry_fields(
                        &mut value,
                        exp,
                        now_unix,
                        &mut item_notes,
                        &mut inspect.repairs,
                    ) {
                        repaired = true;
                    }
                }

                // Step D: 仅含 refresh_token 告警
                if jwt_exp_unix.is_none() && primary_token.is_none() && has_refresh {
                    let warn = "该账号仅含 refresh_token（缺少有效 access_token），建议导入后先绑定独立代理再启用刷新";
                    push_unique(&mut item_notes, warn);
                    push_unique(&mut inspect.warnings, warn);
                }

                // Step E: 过期令牌隔离
                if let Some(exp) = jwt_exp_unix {
                    if exp <= now_unix && !opts.allow_expired {
                        if platform == "workbuddy" {
                            inspect.blocked_count += 1;
                            item_notes.push(
                                "WorkBuddy 访问令牌已过期（为防风控吊销不主动刷新），已拦截"
                                    .to_string(),
                            );
                            blocked_previews.push(AuditedEntryPreview {
                                platform: platform.to_string(),
                                label,
                                status: AuditItemStatus::Blocked,
                                jwt_expires_in_secs: Some(exp - now_unix),
                                has_refresh,
                                notes: item_notes,
                            });
                            continue;
                        }
                        if !has_refresh {
                            inspect.blocked_count += 1;
                            item_notes.push(
                                "访问令牌已过期且缺少 refresh_token，已拦截（防止批量 401 撞库触发风控）"
                                    .to_string(),
                            );
                            blocked_previews.push(AuditedEntryPreview {
                                platform: platform.to_string(),
                                label,
                                status: AuditItemStatus::Blocked,
                                jwt_expires_in_secs: Some(exp - now_unix),
                                has_refresh,
                                notes: item_notes,
                            });
                            continue;
                        }
                    }
                }

                // Step F: 分通道必填与投毒/SSRF 校验
                if let Err(block_reason) = validate_channel_json_rules(
                    platform,
                    &value,
                    primary_token.as_deref(),
                    has_refresh,
                    &mut item_notes,
                ) {
                    inspect.blocked_count += 1;
                    item_notes.push(block_reason);
                    blocked_previews.push(AuditedEntryPreview {
                        platform: platform.to_string(),
                        label,
                        status: AuditItemStatus::Blocked,
                        jwt_expires_in_secs: jwt_exp_unix.map(|e| e - now_unix),
                        has_refresh,
                        notes: item_notes,
                    });
                    continue;
                }

                let candidate = EvaluatedCandidate {
                    platform,
                    label,
                    identity_key,
                    lookup_keys,
                    payload: PreparedPayload::Json(value),
                    jwt_exp_unix,
                    has_refresh,
                    repaired,
                    notes: item_notes,
                };
                merge_into_batch(
                    candidate,
                    &mut dedup_candidates,
                    &mut dedup_index,
                    &mut inspect,
                );
            }
            RawEntry::PlainLine { line } => {
                let mut cleaned_line = line.clone();
                let mut item_notes = Vec::new();
                let mut repaired = false;

                if sanitize_plain_line(&mut cleaned_line, &mut item_notes, &mut inspect.repairs) {
                    repaired = true;
                }

                let Some(platform) =
                    classify_plain_line(&cleaned_line, opts.platform_hint.as_deref())
                else {
                    inspect.blocked_count += 1;
                    blocked_previews.push(AuditedEntryPreview {
                        platform: "unknown".to_string(),
                        label: format!("line#{}", idx + 1),
                        status: AuditItemStatus::Blocked,
                        jwt_expires_in_secs: None,
                        has_refresh: false,
                        notes: vec![
                            "无法自动识别该行文本凭证所属平台，请指定平台后重试".to_string()
                        ],
                    });
                    continue;
                };

                let has_refresh = plain_line_has_refresh(platform, &cleaned_line);
                let (label, identity_key, lookup_keys) =
                    extract_plain_identity(platform, &cleaned_line, idx);

                // 残缺 JWT 检查
                if let Some(jwt_seg) = extract_plain_jwt_segment(&cleaned_line) {
                    if decode_jwt_payload(&jwt_seg).is_none() {
                        inspect.blocked_count += 1;
                        item_notes.push("JWT 令牌格式残缺或被截断，已拦截".to_string());
                        blocked_previews.push(AuditedEntryPreview {
                            platform: platform.to_string(),
                            label,
                            status: AuditItemStatus::Blocked,
                            jwt_expires_in_secs: None,
                            has_refresh,
                            notes: item_notes,
                        });
                        continue;
                    }
                }

                let jwt_exp_unix = extract_plain_jwt_segment(&cleaned_line)
                    .and_then(|seg| extract_jwt_exp_unix(&seg));

                if let Some(exp) = jwt_exp_unix {
                    if exp <= now_unix && !opts.allow_expired {
                        if platform == "workbuddy" {
                            inspect.blocked_count += 1;
                            item_notes.push(
                                "WorkBuddy 访问令牌已过期（为防风控吊销不主动刷新），已拦截"
                                    .to_string(),
                            );
                            blocked_previews.push(AuditedEntryPreview {
                                platform: platform.to_string(),
                                label,
                                status: AuditItemStatus::Blocked,
                                jwt_expires_in_secs: Some(exp - now_unix),
                                has_refresh,
                                notes: item_notes,
                            });
                            continue;
                        }
                        if !has_refresh {
                            inspect.blocked_count += 1;
                            item_notes.push(
                                "访问令牌已过期且缺少 refresh_token，已拦截（防止批量 401 撞库触发风控）"
                                    .to_string(),
                            );
                            blocked_previews.push(AuditedEntryPreview {
                                platform: platform.to_string(),
                                label,
                                status: AuditItemStatus::Blocked,
                                jwt_expires_in_secs: Some(exp - now_unix),
                                has_refresh,
                                notes: item_notes,
                            });
                            continue;
                        }
                    }
                }

                // 分通道纯文本校验
                if let Err(block_reason) = validate_channel_plain_rules(platform, &cleaned_line) {
                    inspect.blocked_count += 1;
                    item_notes.push(block_reason);
                    blocked_previews.push(AuditedEntryPreview {
                        platform: platform.to_string(),
                        label,
                        status: AuditItemStatus::Blocked,
                        jwt_expires_in_secs: jwt_exp_unix.map(|e| e - now_unix),
                        has_refresh,
                        notes: item_notes,
                    });
                    continue;
                }

                let candidate = EvaluatedCandidate {
                    platform,
                    label,
                    identity_key,
                    lookup_keys,
                    payload: PreparedPayload::PlainLine(cleaned_line),
                    jwt_exp_unix,
                    has_refresh,
                    repaired,
                    notes: item_notes,
                };
                merge_into_batch(
                    candidate,
                    &mut dedup_candidates,
                    &mut dedup_index,
                    &mut inspect,
                );
            }
        }
    }

    // Step G: 去重合并后再对最终候选执行共用或占位设备指纹重生成，避免同账号新旧重复条目的胜出者被误替换真实指纹
    let mut seen_fingerprints: HashSet<String> = HashSet::new();
    for (cand_idx, cand) in dedup_candidates.iter_mut().enumerate() {
        if let PreparedPayload::Json(ref mut value) = cand.payload {
            if sanitize_hardware_fingerprints(
                value,
                cand.platform,
                &cand.identity_key,
                cand_idx,
                &mut seen_fingerprints,
                &mut cand.notes,
                &mut inspect.repairs,
            ) {
                cand.repaired = true;
            }
        }
    }

    // Step H: 现有号池防降级保护 & 汇总最终结果
    let mut ready_items = Vec::new();
    for mut cand in dedup_candidates {
        if opts.protect_existing {
            let key_refs: Vec<&str> = cand.lookup_keys.iter().map(String::as_str).collect();
            if let Some(ex) = existing.lookup(cand.platform, &key_refs) {
                if should_protect_existing(ex, cand.jwt_exp_unix, cand.has_refresh, now_unix) {
                    inspect.protected_count += 1;
                    cand.notes.push(
                        "本地已存在更健康/更新的有效凭证，已启用防降级保护并跳过覆盖".to_string(),
                    );
                    inspect.items.push(AuditedEntryPreview {
                        platform: cand.platform.to_string(),
                        label: cand.label,
                        status: AuditItemStatus::Protected,
                        jwt_expires_in_secs: cand.jwt_exp_unix.map(|e| e - now_unix),
                        has_refresh: cand.has_refresh,
                        notes: cand.notes,
                    });
                    continue;
                }
            }
        }

        let status = if cand.repaired {
            inspect.repaired_count += 1;
            AuditItemStatus::Repaired
        } else {
            AuditItemStatus::Ready
        };
        inspect.ready_count += 1;
        *inspect
            .by_platform
            .entry(cand.platform.to_string())
            .or_insert(0) += 1;

        inspect.items.push(AuditedEntryPreview {
            platform: cand.platform.to_string(),
            label: cand.label.clone(),
            status,
            jwt_expires_in_secs: cand.jwt_exp_unix.map(|e| e - now_unix),
            has_refresh: cand.has_refresh,
            notes: cand.notes.clone(),
        });

        ready_items.push(PreparedImportItem {
            platform: cand.platform,
            label: cand.label,
            identity_key: cand.identity_key,
            payload: cand.payload,
            jwt_exp_unix: cand.jwt_exp_unix,
            has_refresh: cand.has_refresh,
            repaired: cand.repaired,
            notes: cand.notes,
        });
    }

    inspect.items.extend(blocked_previews);

    AuditedBatch {
        ready: ready_items,
        inspect,
    }
}

/// 判断是否应拒绝本次导入以保护已有健康凭证不被降级覆盖。
fn should_protect_existing(
    existing: &ExistingCredInfo,
    incoming_exp: Option<i64>,
    incoming_has_refresh: bool,
    now_unix: i64,
) -> bool {
    let Some(ex_exp) = existing.jwt_exp_unix else {
        return false;
    };
    if ex_exp <= now_unix + EXISTING_HEALTHY_MARGIN_SECS {
        return false;
    }
    let incoming_older = incoming_exp.is_some_and(|inc| inc + DOWNGRADE_EXPIRY_SLACK_SECS < ex_exp);
    let lost_refresh = existing.has_refresh && !incoming_has_refresh;
    let empty_incoming = incoming_exp.is_none() && !incoming_has_refresh;
    incoming_older || lost_refresh || empty_incoming
}

/// 批次内按 `(platform, identity_key)` 去重：保留更强候选（优先 `jwt_exp` 更大，其次 `has_refresh`）。
fn merge_into_batch(
    candidate: EvaluatedCandidate,
    out: &mut Vec<EvaluatedCandidate>,
    index: &mut HashMap<(&'static str, String), usize>,
    inspect: &mut BundleInspectResult,
) {
    let key = (candidate.platform, candidate.identity_key.clone());
    if let Some(&pos) = index.get(&key) {
        inspect.duplicates_merged += 1;
        let msg = format!(
            "批次内发现重复账号「{}」，已自动合并并保留更新/更完整的凭证",
            candidate.label
        );
        push_unique(&mut inspect.repairs, &msg);

        let replace = is_stronger_candidate(&candidate, &out[pos]);
        if replace {
            let mut winner = candidate;
            winner.repaired = true;
            push_unique(&mut winner.notes, &msg);
            out[pos] = winner;
        } else {
            out[pos].repaired = true;
            push_unique(&mut out[pos].notes, &msg);
        }
    } else {
        let pos = out.len();
        index.insert(key, pos);
        out.push(candidate);
    }
}

fn is_stronger_candidate(incoming: &EvaluatedCandidate, existing: &EvaluatedCandidate) -> bool {
    match (incoming.jwt_exp_unix, existing.jwt_exp_unix) {
        (Some(a), Some(b)) if a != b => a > b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => incoming.has_refresh && !existing.has_refresh,
    }
}

// ============================================================================
// 4. 卫生清洗、过期修复、通道校验与设备指纹重生成辅助函数
// ============================================================================

fn sanitize_json_tokens(
    root: &mut Value,
    item_notes: &mut Vec<String>,
    global_repairs: &mut Vec<String>,
) -> bool {
    let mut modified = false;
    sanitize_json_tokens_inner(root, &mut modified, item_notes, global_repairs, 0);
    modified
}

fn sanitize_json_tokens_inner(
    val: &mut Value,
    modified: &mut bool,
    item_notes: &mut Vec<String>,
    global_repairs: &mut Vec<String>,
    depth: usize,
) {
    if depth >= MAX_UNWRAP_DEPTH {
        return;
    }
    let Some(map) = val.as_object_mut() else {
        return;
    };

    for (k, v) in map.iter_mut() {
        if v.is_object()
            && matches!(
                k.as_str(),
                "credentials"
                    | "tokens"
                    | "auth"
                    | "claudeAiOauth"
                    | "oauth_creds"
                    | "oauthCreds"
                    | "data"
                    | "session"
                    | "sncsSession"
            )
        {
            sanitize_json_tokens_inner(v, modified, item_notes, global_repairs, depth + 1);
        } else if TOKEN_FIELDS.contains(&k.as_str()) {
            if let Value::String(s) = v {
                let cleaned = clean_token_string(s);
                if cleaned != *s {
                    *s = cleaned;
                    *modified = true;
                    let msg = "已清理令牌字段中的 Bearer 前缀/URL 编码/换行符";
                    push_unique(item_notes, msg);
                    push_unique(global_repairs, msg);
                }
            }
        } else if k == "cookie" || k == "cookies" {
            if let Value::String(s) = v {
                let cleaned = clean_cookie_string(s);
                if cleaned != *s {
                    *s = cleaned;
                    *modified = true;
                    let msg = "已清理 Cookie 中的非法换行符";
                    push_unique(item_notes, msg);
                    push_unique(global_repairs, msg);
                }
            }
        }
    }
}

fn sanitize_plain_line(
    line: &mut String,
    item_notes: &mut Vec<String>,
    global_repairs: &mut Vec<String>,
) -> bool {
    let original = line.clone();
    let is_cookie = line.contains("sessionid=")
        || line.contains("sessionid_ss=")
        || line.contains("sid_guard=")
        || line.contains("sid_tt=")
        || line.contains("__Secure-1PSID=")
        || contains_ignore_ascii_case(line, "BXAuth=");

    let cleaned = if is_cookie {
        clean_cookie_string(line)
    } else if contains_ignore_ascii_case(line, "QURIVS_LLM_API_KEY:") {
        line.trim().to_string()
    } else {
        let stripped = strip_bearer_prefix(line.trim());
        let decoded = stripped.replace("%3A%3A", "::").replace("%3a%3a", "::");
        decoded.replace(['\r', '\n'], "").trim().to_string()
    };

    if cleaned != original {
        *line = cleaned;
        let msg = if is_cookie {
            "已清理 Cookie 中的非法换行符"
        } else {
            "已清理令牌行中的 Bearer 前缀/URL 编码/换行符"
        };
        push_unique(item_notes, msg);
        push_unique(global_repairs, msg);
        true
    } else {
        false
    }
}

fn clean_token_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.contains(';') && trimmed.contains('='))
        || contains_ignore_ascii_case(trimmed, "QURIVS_LLM_API_KEY:")
    {
        return trimmed.to_string();
    }
    let stripped = strip_bearer_prefix(trimmed);
    let decoded = stripped.replace("%3A%3A", "::").replace("%3a%3a", "::");
    decoded
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t' | ' '))
        .collect()
}

fn clean_cookie_string(raw: &str) -> String {
    raw.replace(['\r', '\n'], "").trim().to_string()
}

fn strip_bearer_prefix(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if s.len() >= 7 && s[..7].eq_ignore_ascii_case("bearer ") {
            s = s[7..].trim_start();
        } else {
            break;
        }
    }
    s
}

fn looks_like_jwt_prefix(raw: &str) -> bool {
    let Some(cand) = extract_jwt_candidate(raw) else {
        return false;
    };
    cand.starts_with("eyJ")
}

fn extract_primary_json_token(platform: &str, item: &Value) -> Option<String> {
    let containers = nested_cred_containers(item);
    let keys: &[&str] = if platform == "quwork" {
        &[
            "llmToken",
            "llm_token",
            "QURIVS_LLM_API_KEY",
            "apiKey",
            "api_key",
            "key",
            "access_token",
            "accessToken",
            "token",
            "auth_token",
            "authToken",
            "aiOnlyToken",
        ]
    } else if platform == "bailian-coding" {
        &[
            "api_key",
            "apiKey",
            "key",
            "token",
            "access_token",
            "accessToken",
            "BAILIAN_CODING_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "DASHSCOPE_API_KEY",
        ]
    } else if platform == "opencode-zen" {
        &[
            "api_key",
            "apiKey",
            "key",
            "token",
            "access_token",
            "accessToken",
        ]
    } else {
        &[
            "access_token",
            "accessToken",
            "token",
            "auth_token",
            "authToken",
            "aiOnlyToken",
            "llmToken",
            "llm_token",
            "QURIVS_LLM_API_KEY",
            "api_key",
            "apiKey",
        ]
    };
    for key in keys {
        for obj in &containers {
            if let Some(s) = str_field(obj, &[key]) {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn extract_json_jwt_exp(item: &Value, primary_token: Option<&str>) -> Option<i64> {
    if let Some(tok) = primary_token {
        if let Some(exp) = extract_jwt_exp_unix(tok) {
            return Some(exp);
        }
    }
    // 回退检查 id_token
    for obj in nested_cred_containers(item) {
        if let Some(id_tok) = str_field(obj, &["id_token", "idToken"]) {
            if let Some(exp) = extract_jwt_exp_unix(id_tok) {
                return Some(exp);
            }
        }
    }
    None
}

fn has_iflow_bxauth_json(item: &Value) -> bool {
    for obj in nested_cred_containers(item) {
        if str_field(
            obj,
            &["BXAuth", "bxauth", "bx_auth", "bxAuth", "bx_auth_token"],
        )
        .is_some()
        {
            return true;
        }
        if let Some(cookie) =
            str_field(obj, &["cookie", "cookies", "cookieHeader", "cookie_header"])
        {
            if contains_ignore_ascii_case(cookie, "BXAuth=") {
                return true;
            }
        }
    }
    false
}

fn has_json_refresh_token(item: &Value) -> bool {
    for obj in nested_cred_containers(item) {
        if str_field(obj, &["refresh_token", "refreshToken"]).is_some() {
            return true;
        }
    }
    false
}

/// 使用 JWT 真实 `exp` 修复对象及嵌套凭证容器中的异常 `expiresAt`/`expires_at`/`expiresIn` 等字段。
fn repair_json_expiry_fields(
    root: &mut Value,
    jwt_exp: i64,
    now_unix: i64,
    item_notes: &mut Vec<String>,
    global_repairs: &mut Vec<String>,
) -> bool {
    let mut fixed = false;
    repair_expiry_in_object(root, jwt_exp, now_unix, &mut fixed, 0);
    if fixed {
        let msg = "已用 JWT 真实过期时间修正异常的 expiresAt/expiresIn（防止误刷新引发封号/吊销）";
        push_unique(item_notes, msg);
        push_unique(global_repairs, msg);
    }
    fixed
}

fn repair_expiry_in_object(
    val: &mut Value,
    jwt_exp: i64,
    now_unix: i64,
    fixed: &mut bool,
    depth: usize,
) {
    if depth >= MAX_UNWRAP_DEPTH {
        return;
    }
    let Some(map) = val.as_object_mut() else {
        return;
    };

    let mut keys_to_remove: Vec<String> = Vec::new();
    let remaining_secs = (jwt_exp - now_unix).max(0);

    for (k, v) in map.iter_mut() {
        if ABS_EXPIRY_FIELDS.contains(&k.as_str()) {
            let prefer_ms = matches!(
                k.as_str(),
                "expiresAt" | "expiredAt" | "expiry_date" | "expiryDate" | "TokenExpireAt"
            );
            match v {
                Value::Number(_) => {
                    let prev = value_to_i64(v).unwrap_or(0);
                    let prev_was_ms = prev > 1_000_000_000_000;
                    let prev_secs = if prev_was_ms { prev / 1000 } else { prev };
                    let unit_wrong = prefer_ms && prev > 0 && !prev_was_ms;
                    if prev <= 0
                        || (prev_secs - jwt_exp).abs() > EXPIRY_DRIFT_TOLERANCE_SECS
                        || unit_wrong
                    {
                        let target = if prefer_ms || prev_was_ms {
                            jwt_exp.saturating_mul(1000)
                        } else {
                            jwt_exp
                        };
                        *v = json!(target);
                        *fixed = true;
                    }
                }
                Value::String(s) => {
                    let t = s.trim();
                    if let Ok(num) = t.parse::<i64>() {
                        let prev_was_ms = num > 1_000_000_000_000;
                        let prev_secs = if prev_was_ms { num / 1000 } else { num };
                        if num <= 0 || (prev_secs - jwt_exp).abs() > EXPIRY_DRIFT_TOLERANCE_SECS {
                            let target = if prefer_ms || prev_was_ms {
                                jwt_exp.saturating_mul(1000)
                            } else {
                                jwt_exp
                            };
                            *v = json!(target);
                            *fixed = true;
                        }
                    } else {
                        let parsed_ts = parse_rfc3339_unix(t);
                        let bad = parsed_ts
                            .is_none_or(|ts| (ts - jwt_exp).abs() > EXPIRY_DRIFT_TOLERANCE_SECS);
                        if bad {
                            if let Some(rfc) = format_unix_rfc3339(jwt_exp) {
                                *v = Value::String(rfc);
                                *fixed = true;
                            }
                        }
                    }
                }
                Value::Null => {
                    let target = if prefer_ms {
                        jwt_exp.saturating_mul(1000)
                    } else {
                        jwt_exp
                    };
                    *v = json!(target);
                    *fixed = true;
                }
                _ => {}
            }
        } else if REL_EXPIRY_FIELDS.contains(&k.as_str()) {
            let prev = value_to_i64(v).unwrap_or(0);
            if prev <= 0 {
                keys_to_remove.push(k.clone());
                *fixed = true;
            } else if (prev - remaining_secs).abs() > EXPIRY_DRIFT_TOLERANCE_SECS {
                if remaining_secs > 0 {
                    *v = json!(remaining_secs);
                } else {
                    keys_to_remove.push(k.clone());
                }
                *fixed = true;
            }
        } else if matches!(
            k.as_str(),
            "credentials"
                | "tokens"
                | "auth"
                | "claudeAiOauth"
                | "data"
                | "session"
                | "sncsSession"
        ) && v.is_object()
        {
            repair_expiry_in_object(v, jwt_exp, now_unix, fixed, depth + 1);
        }
    }

    for k in keys_to_remove {
        map.remove(&k);
    }
}

/// 分通道必填字段、域名白名单与投毒检查。
fn validate_channel_json_rules(
    platform: &'static str,
    item: &Value,
    primary_token: Option<&str>,
    has_refresh: bool,
    item_notes: &mut Vec<String>,
) -> Result<(), String> {
    let containers = nested_cred_containers(item);
    match platform {
        "workbuddy" => {
            if primary_token.is_none() {
                return Err("WorkBuddy 凭证缺少有效访问令牌，已拦截".to_string());
            }
            let base = find_in_containers(&containers, &["base_url", "baseUrl", "endpoint"]);
            let realm = find_in_containers(&containers, &["realm", "region"]);
            let is_intl = base.is_some_and(|b| !crate::provider::workbuddy::is_cn_realm(b))
                || realm.is_some_and(|r| crate::provider::workbuddy::is_intl_realm_hint(Some(r)));
            let is_cn = base.is_some_and(crate::provider::workbuddy::is_cn_realm) || !is_intl;
            if is_cn {
                push_unique(item_notes, "已识别 WorkBuddy 国内版 (CN)");
            } else {
                push_unique(item_notes, "已识别 WorkBuddy 国际版 (Intl)");
            }
        }
        "doubao" => {
            let cookie = find_in_containers(
                &containers,
                &["cookie", "cookies", "token", "api_key", "apiKey"],
            )
            .unwrap_or("");
            if !has_valid_doubao_cookie(cookie) {
                return Err(
                    "豆包 Cookie 缺少 sessionid/sessionid_ss/sid_guard/sid_tt 关键字段，已拦截"
                        .to_string(),
                );
            }
        }
        "codearts" => {
            let has_ak = find_in_containers(
                &containers,
                &[
                    "accessKey",
                    "access_key",
                    "access_key_id",
                    "accessKeyId",
                    "ak",
                    "access",
                ],
            )
            .is_some();
            let has_sk = find_in_containers(
                &containers,
                &[
                    "secretKey",
                    "secret_key",
                    "secret_access_key",
                    "secretAccessKey",
                    "sk",
                    "secret",
                ],
            )
            .is_some();
            let has_tok = find_in_containers(
                &containers,
                &[
                    "auth_token",
                    "authToken",
                    "access_token",
                    "accessToken",
                    "token",
                    "api_key",
                    "apiKey",
                ],
            )
            .is_some();
            let has_dpop_refresh = has_refresh
                && containers.iter().any(|c| {
                    c.get("dpop_private_key_jwk").is_some()
                        || c.get("dpopPrivateKeyJwk").is_some()
                        || c.get("dpopKeyPair").is_some()
                        || c.get("dpop_key_pair").is_some()
                });
            if !(has_ak && has_sk) && !has_tok && !has_dpop_refresh {
                return Err(
                    "CodeArts 凭证缺少 (accessKey + secretKey) 或 auth_token，已拦截".to_string(),
                );
            }
        }
        "amazon-quick" => {
            for key in [
                "ws_host",
                "wsHost",
                "tenant_url",
                "tenantUrl",
                "base_url",
                "baseUrl",
            ] {
                if let Some(raw_host) = find_in_containers(&containers, &[key]) {
                    if !is_safe_amazon_quick_host(raw_host) {
                        return Err(format!(
                            "Amazon Quick 的 {key}（{raw_host}）不在官方域名白名单内，已拦截（防止 SSRF/畸形主机）"
                        ));
                    }
                }
            }
            let has_client_creds = find_in_containers(&containers, &["client_id", "clientId"])
                .is_some()
                && find_in_containers(&containers, &["client_secret", "clientSecret"]).is_some();
            let has_id_tok = find_in_containers(&containers, &["id_token", "idToken"]).is_some();
            let has_valid_cred =
                primary_token.is_some() || has_id_tok || (has_refresh && has_client_creds);
            if !has_valid_cred {
                return Err(
                    "Amazon Quick 凭证缺少有效访问令牌（或 refresh_token + client_id/client_secret），已拦截"
                        .to_string(),
                );
            }
        }
        "catpaw" => {
            let has_tok = find_in_containers(
                &containers,
                &[
                    "accessToken",
                    "access_token",
                    "passportToken",
                    "passport_token",
                    "token",
                    "api_key",
                    "apiKey",
                ],
            )
            .is_some();
            if !has_tok {
                return Err("CatPaw 凭证缺少有效 accessToken/token，已拦截".to_string());
            }
        }
        "loomy" => {
            let has_valid_loomy =
                find_in_containers(&containers, &["api_key", "apiKey"]).is_some_and(|raw_k| {
                    let parsed = crate::provider::loomy::LoomyCredentials::parse(raw_k);
                    !parsed.session.is_empty() && !parsed.session.trim_start().starts_with('{')
                }) || containers.iter().any(|c| {
                    let parsed = crate::provider::loomy::LoomyCredentials::parse(&c.to_string());
                    !parsed.session.is_empty() && !parsed.session.trim_start().starts_with('{')
                });
            if !has_valid_loomy {
                return Err("Loomy 凭证缺少非空 session / token 字段，已拦截".to_string());
            }
        }
        "quwork" => {
            let has_tok = find_in_containers(
                &containers,
                &[
                    "llmToken",
                    "llm_token",
                    "QURIVS_LLM_API_KEY",
                    "accessToken",
                    "access_token",
                    "token",
                    "api_key",
                    "apiKey",
                    "key",
                ],
            )
            .is_some();
            if !has_tok {
                return Err(
                    "QuWork 凭证缺少 llmToken / QURIVS_LLM_API_KEY / accessToken，已拦截"
                        .to_string(),
                );
            }
        }
        "raccoon" | "kimicode" | "trae" | "qwen-code"
            if primary_token.is_none() && !has_refresh =>
        {
            return Err(format!(
                "{platform} 凭证缺少有效 access_token 与 refresh_token，已拦截"
            ));
        }
        "iflow" if primary_token.is_none() && !has_refresh && !has_iflow_bxauth_json(item) => {
            return Err("iFlow 凭证缺少 BXAuth Cookie 或有效 apiKey/token，已拦截".to_string());
        }
        "bailian-coding" if primary_token.is_none() => {
            return Err("百炼 Coding Plan 凭证缺少 API Key，已拦截".to_string());
        }
        "opencode-zen" if primary_token.is_none() => {
            return Err("OpenCode Zen 凭证缺少 API Key，已拦截".to_string());
        }
        _ => {}
    }
    Ok(())
}

fn validate_channel_plain_rules(platform: &'static str, line: &str) -> Result<(), String> {
    let t = line.trim();
    if t.is_empty() {
        return Err("凭证内容为空，已拦截".to_string());
    }
    match platform {
        "doubao" => {
            if !has_valid_doubao_cookie(t) {
                return Err(
                    "豆包 Cookie 缺少 sessionid/sessionid_ss/sid_guard/sid_tt 关键字段，已拦截"
                        .to_string(),
                );
            }
        }
        "amazon-quick"
            if (t.starts_with("http://")
                || t.starts_with("https://")
                || t.starts_with("ws://")
                || t.starts_with("wss://"))
                && !is_safe_amazon_quick_host(t) =>
        {
            return Err("Amazon Quick 主机地址不在官方白名单内，已拦截".to_string());
        }
        _ => {}
    }
    Ok(())
}

fn has_valid_doubao_cookie(cookie: &str) -> bool {
    !cookie.contains('\r')
        && !cookie.contains('\n')
        && (cookie.contains("sessionid=")
            || cookie.contains("sessionid_ss=")
            || cookie.contains("sid_guard=")
            || cookie.contains("sid_tt="))
}

fn is_safe_amazon_quick_host(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty()
        || t.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@')
    {
        return false;
    }
    let after_scheme = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("wss://"))
        .or_else(|| t.strip_prefix("http://"))
        .or_else(|| t.strip_prefix("ws://"))
        .unwrap_or(t);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    {
        return false;
    }
    AMAZON_QUICK_ALLOWED_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// 检测并自动重生成多号共用或占位设备指纹（`machine_id`/`machineId`/`device_id`/`deviceId`/`client_device_id`/`outpost_id`/`outpostId`）。
fn sanitize_hardware_fingerprints(
    root: &mut Value,
    platform: &str,
    identity_key: &str,
    item_index: usize,
    seen_fingerprints: &mut HashSet<String>,
    item_notes: &mut Vec<String>,
    global_repairs: &mut Vec<String>,
) -> bool {
    let mut item_collected: Vec<String> = Vec::new();
    let mut repaired = false;
    sanitize_fingerprints_inner(
        root,
        platform,
        identity_key,
        item_index,
        seen_fingerprints,
        &mut item_collected,
        &mut repaired,
        0,
    );
    for fp in item_collected {
        seen_fingerprints.insert(fp);
    }
    if repaired {
        let msg = "检测到多号共用或占位设备指纹，已自动重生成独立指纹防止串联封号";
        push_unique(item_notes, msg);
        push_unique(global_repairs, msg);
    }
    repaired
}

#[allow(clippy::too_many_arguments)]
fn sanitize_fingerprints_inner(
    val: &mut Value,
    platform: &str,
    identity_key: &str,
    item_index: usize,
    seen_fingerprints: &HashSet<String>,
    item_collected: &mut Vec<String>,
    repaired: &mut bool,
    depth: usize,
) {
    if depth >= MAX_UNWRAP_DEPTH {
        return;
    }
    let Some(map) = val.as_object_mut() else {
        return;
    };

    for (k, v) in map.iter_mut() {
        if FINGERPRINT_FIELDS.contains(&k.as_str()) {
            if let Value::String(s) = v {
                let norm = s.trim().to_ascii_lowercase();
                if is_placeholder_fingerprint(&norm) || seen_fingerprints.contains(&norm) {
                    let want_hex64 = s.trim().len() == 64 && !s.contains('-');
                    let mut salt = 0u32;
                    let replacement = loop {
                        let cand = generate_deterministic_fingerprint(
                            platform,
                            identity_key,
                            item_index,
                            k,
                            salt,
                            want_hex64,
                        );
                        let cand_norm = cand.to_ascii_lowercase();
                        if !seen_fingerprints.contains(&cand_norm)
                            && !item_collected.contains(&cand_norm)
                        {
                            break cand;
                        }
                        salt += 1;
                    };
                    item_collected.push(replacement.to_ascii_lowercase());
                    *s = replacement;
                    *repaired = true;
                } else {
                    item_collected.push(norm);
                }
            }
        } else if matches!(
            k.as_str(),
            "credentials" | "tokens" | "auth" | "extra" | "metadata"
        ) && v.is_object()
        {
            sanitize_fingerprints_inner(
                v,
                platform,
                identity_key,
                item_index,
                seen_fingerprints,
                item_collected,
                repaired,
                depth + 1,
            );
        }
    }
}

fn is_placeholder_fingerprint(norm: &str) -> bool {
    if norm.len() < 8 {
        return true;
    }
    if matches!(
        norm,
        "default"
            | "test"
            | "null"
            | "none"
            | "unknown"
            | "placeholder"
            | "changeme"
            | "example"
            | "12345678"
            | "1234567890"
    ) {
        return true;
    }
    let stripped: String = norm.chars().filter(|c| *c != '-' && *c != '_').collect();
    if stripped.is_empty() {
        return true;
    }
    if stripped.chars().all(|c| c == '0') {
        return true;
    }
    let first = stripped.chars().next().unwrap();
    stripped.chars().all(|c| c == first)
}

fn generate_deterministic_fingerprint(
    platform: &str,
    identity_key: &str,
    item_index: usize,
    field: &str,
    salt: u32,
    hex64: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!("aetherhub-bundle-guard-fp:{platform}:{identity_key}:{item_index}:{field}:{salt}")
            .as_bytes(),
    );
    let digest = hasher.finalize();
    if hex64 {
        hex_encode(&digest)
    } else {
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        // 按 RFC 4122 UUIDv4 规范置位
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid::from_bytes(bytes).to_string()
    }
}

// ============================================================================
// 5. 身份键、标签与通用工具
// ============================================================================

fn extract_json_identity(
    platform: &str,
    item: &Value,
    primary_token: Option<&str>,
    idx: usize,
) -> (String, String, Vec<String>) {
    let containers = nested_cred_containers(item);
    let jwt_claims = primary_token.and_then(decode_jwt_payload).or_else(|| {
        find_in_containers(&containers, &["id_token", "idToken"]).and_then(decode_jwt_payload)
    });

    let mut ordered_keys: Vec<String> = Vec::new();
    let mut push_key = |raw: Option<&str>| {
        if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            let low = s.to_ascii_lowercase();
            if !ordered_keys.contains(&low) {
                ordered_keys.push(low);
            }
        }
    };

    // 1. 优先 email
    let email = find_in_containers(&containers, &["email", "user_email", "userEmail"])
        .map(str::to_string)
        .or_else(|| {
            jwt_claims.as_ref().and_then(|c| {
                str_field(c, &["email", "preferred_username"])
                    .or_else(|| {
                        c.get("https://api.openai.com/profile")
                            .and_then(|p| str_field(p, &["email"]))
                    })
                    .map(str::to_string)
            })
        });
    push_key(email.as_deref());

    // 2. 其次 uid / user_id / accountUuid / loginName
    let uid = find_in_containers_or_num(
        &containers,
        &[
            "uid",
            "user_id",
            "userId",
            "userid",
            "account_uid",
            "accountUuid",
            "account_uuid",
            "loginName",
            "chatgpt_account_id",
            "chatgptAccountId",
        ],
    )
    .or_else(|| {
        jwt_claims
            .as_ref()
            .and_then(|c| find_in_containers_or_num(&[c], &["uid", "user_id", "userId", "sub"]))
    });
    push_key(uid.as_deref());

    // 3. 其次 sub / account_ref / actor_arn
    let account_ref = find_in_containers(
        &containers,
        &["sub", "account_ref", "accountRef", "actor_arn", "actorArn"],
    )
    .map(str::to_string);
    push_key(account_ref.as_deref());

    // 4. 其次 name / label / username
    let name = find_in_containers(&containers, &["name", "label", "username", "display_name"])
        .map(str::to_string);
    push_key(name.as_deref());

    // 5. 兜底使用主令牌/完整对象短哈希
    let fallback_seed = primary_token
        .map(str::to_string)
        .or_else(|| {
            find_in_containers(&containers, &["cookie", "cookies", "session"]).map(str::to_string)
        })
        .unwrap_or_else(|| format!("{item}:{idx}"));
    let short_hash = short_sha256(&fallback_seed);

    let identity_key = ordered_keys
        .first()
        .cloned()
        .unwrap_or_else(|| format!("hash:{short_hash}"));
    if !ordered_keys.contains(&identity_key) {
        ordered_keys.push(identity_key.clone());
    }

    let label = name
        .or(email)
        .or(uid)
        .or(account_ref)
        .unwrap_or_else(|| format!("{platform}#{}", &short_hash[..8]));

    (label, identity_key, ordered_keys)
}

fn extract_plain_identity(platform: &str, line: &str, idx: usize) -> (String, String, Vec<String>) {
    let mut keys = Vec::new();
    let mut email_or_uid: Option<String> = None;

    if let Some(jwt_seg) = extract_plain_jwt_segment(line) {
        if let Some(claims) = decode_jwt_payload(&jwt_seg) {
            if let Some(e) = str_field(&claims, &["email", "preferred_username"]) {
                email_or_uid = Some(e.to_string());
                keys.push(e.to_ascii_lowercase());
            }
            if let Some(u) = find_in_containers_or_num(&[&claims], &["uid", "user_id", "sub"]) {
                if email_or_uid.is_none() {
                    email_or_uid = Some(u.clone());
                }
                let low = u.to_ascii_lowercase();
                if !keys.contains(&low) {
                    keys.push(low);
                }
            }
        }
    }

    // `email----...` 或 `<uid>::<jwt>`
    if let Some(first) = line.split("----").next().map(str::trim) {
        if first.contains('@') && !first.contains(' ') {
            if email_or_uid.is_none() {
                email_or_uid = Some(first.to_string());
            }
            let low = first.to_ascii_lowercase();
            if !keys.contains(&low) {
                keys.push(low);
            }
        }
    }

    let fallback_line;
    let hash_input = if line.is_empty() {
        fallback_line = format!("line:{idx}");
        fallback_line.as_str()
    } else {
        line
    };
    let short_hash = short_sha256(hash_input);
    let identity_key = keys
        .first()
        .cloned()
        .unwrap_or_else(|| format!("hash:{short_hash}"));
    if !keys.contains(&identity_key) {
        keys.push(identity_key.clone());
    }
    let label = email_or_uid.unwrap_or_else(|| format!("{platform}#{}", &short_hash[..8]));

    (label, identity_key, keys)
}

fn extract_plain_jwt_segment(line: &str) -> Option<String> {
    let t = strip_bearer_prefix(line.trim());
    if let Some(cand) = extract_jwt_candidate(t) {
        if cand.starts_with("eyJ") {
            return Some(cand);
        }
    }
    for seg in t.split("----").map(str::trim) {
        let s = strip_bearer_prefix(seg);
        if s.starts_with("eyJ") {
            return Some(s.to_string());
        }
    }
    None
}

fn plain_line_has_refresh(platform: &str, line: &str) -> bool {
    let t = line.trim();
    if platform == "iflow" && contains_ignore_ascii_case(t, "BXAuth=") {
        return true;
    }
    if t.contains("1//") || t.starts_with("aor") || t.starts_with("rt_") {
        return true;
    }
    if matches!(platform, "trae" | "chatgpt" | "kiro" | "claude") && t.contains("----") {
        let parts: Vec<&str> = t.split("----").map(str::trim).collect();
        if parts.get(1).is_some_and(|s| !s.is_empty()) {
            return true;
        }
    }
    false
}

fn nested_cred_containers(item: &Value) -> Vec<&Value> {
    let mut out = vec![item];
    for key in [
        "credentials",
        "tokens",
        "auth",
        "account",
        "claudeAiOauth",
        "oauth_creds",
        "oauthCreds",
        "data",
        "session",
        "sncsSession",
        "env",
    ] {
        if let Some(sub) = item.get(key).filter(|v| v.is_object()) {
            out.push(sub);
            if key == "credentials" {
                for sub_key in ["auth", "tokens", "session", "data", "sncsSession"] {
                    if let Some(grandchild) = sub.get(sub_key).filter(|v| v.is_object()) {
                        out.push(grandchild);
                    }
                }
            }
        }
    }
    out
}

fn find_in_containers<'a>(containers: &[&'a Value], keys: &[&str]) -> Option<&'a str> {
    for obj in containers {
        if let Some(s) = str_field(obj, keys) {
            return Some(s);
        }
    }
    None
}

fn find_in_containers_or_num(containers: &[&Value], keys: &[&str]) -> Option<String> {
    for obj in containers {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                match v {
                    Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
                    Value::Number(n) => return Some(n.to_string()),
                    _ => {}
                }
            }
        }
    }
    None
}

fn str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn has_any_key(obj: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|k| {
        obj.get(*k)
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
    })
}

fn value_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    OffsetDateTime::parse(s.trim(), &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp())
}

fn format_unix_rfc3339(secs: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn short_sha256(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    hex_encode(&digest[..8])
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn push_unique(list: &mut Vec<String>, msg: &str) {
    if !list.iter().any(|existing| existing == msg) {
        list.push(msg.to_string());
    }
}

// ============================================================================
// 6. 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jwt(claims: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
        let sig = URL_SAFE_NO_PAD.encode("dummy-signature-bytes");
        format!("{header}.{payload}.{sig}")
    }

    #[test]
    fn dirty_json_cleans_bom_fences_comments_urls_trailing_commas_and_double_encoded() {
        let future_exp = current_unix_secs() + 7200;
        let jwt = make_jwt(json!({
            "iss": "https://auth.openai.com",
            "email": "alice@example.com",
            "exp": future_exp
        }));
        let inner_creds = json!({
            "access_token": format!("Bearer {jwt}"),
            "refresh_token": "rt_valid_refresh"
        })
        .to_string();
        let inner_escaped = serde_json::to_string(&inner_creds).unwrap();

        let raw = format!(
            "\u{FEFF}这是我导出的账号，请查收：\n```json\n{{\n  // 保留 URL 中的双斜杠\n  \"platform\": \"chatgpt\",\n  \"baseUrl\": \"https://api.openai.com/v1\", /* 块注释 */\n  \"credentials\": {inner_escaped},\n}}\n```\n谢谢！"
        );

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.inspect.total_raw, 1);
        assert_eq!(batch.inspect.ready_count, 1);
        assert_eq!(batch.inspect.blocked_count, 0);
        assert_eq!(batch.ready.len(), 1);
        assert_eq!(batch.ready[0].platform, "chatgpt");
        assert!(batch.ready[0].repaired);
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("BOM")));
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("围栏")));
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("注释")));
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("尾逗号")));
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("双重转义")));

        let PreparedPayload::Json(val) = &batch.ready[0].payload else {
            panic!("expected Json payload");
        };
        assert_eq!(
            val.get("baseUrl").and_then(Value::as_str),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(
            val["credentials"]["access_token"].as_str(),
            Some(jwt.as_str())
        );
    }

    #[test]
    fn workbuddy_bogus_zero_expiry_repaired_from_true_jwt_exp() {
        let future_exp = current_unix_secs() + 3600;
        let jwt = make_jwt(json!({
            "iss": "codebuddy.tencent.com",
            "uid": "wb_user_42",
            "exp": future_exp
        }));
        let raw = json!({
            "tasksEnabled": true,
            "baseUrl": "https://copilot.tencent.com",
            "accessToken": jwt,
            "expiresAt": 0,
            "expiresIn": 0
        })
        .to_string();

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.inspect.blocked_count, 0);
        assert_eq!(batch.inspect.ready_count, 1);
        assert_eq!(batch.inspect.repaired_count, 1);
        assert_eq!(batch.ready[0].platform, "workbuddy");
        assert_eq!(batch.ready[0].jwt_exp_unix, Some(future_exp));
        assert_eq!(batch.inspect.items[0].status, AuditItemStatus::Repaired);

        let PreparedPayload::Json(val) = &batch.ready[0].payload else {
            panic!("expected Json payload");
        };
        assert_eq!(val["expiresAt"].as_i64(), Some(future_exp * 1000));
        assert!(val.get("expiresIn").is_none());
        assert!(batch
            .inspect
            .repairs
            .iter()
            .any(|r| r.contains("JWT 真实过期时间")));
    }

    #[test]
    fn expired_jwt_without_refresh_token_is_blocked() {
        let past_exp = current_unix_secs() - 600;
        let jwt = make_jwt(json!({
            "iss": "https://auth.openai.com",
            "email": "expired@example.com",
            "exp": past_exp
        }));
        let raw = json!({
            "platform": "chatgpt",
            "access_token": jwt
        })
        .to_string();

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.ready.len(), 0);
        assert_eq!(batch.inspect.ready_count, 0);
        assert_eq!(batch.inspect.blocked_count, 1);
        assert_eq!(batch.inspect.items[0].status, AuditItemStatus::Blocked);
        assert!(batch.inspect.items[0]
            .notes
            .iter()
            .any(|n| n.contains("已过期")));
    }

    #[test]
    fn truncated_or_corrupt_jwt_is_blocked() {
        let raw = json!({
            "platform": "chatgpt",
            "access_token": "eyJhbGciOiJIUzI1NiJ9.bad"
        })
        .to_string();

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.ready.len(), 0);
        assert_eq!(batch.inspect.blocked_count, 1);
        assert_eq!(batch.inspect.items[0].status, AuditItemStatus::Blocked);
        assert!(batch.inspect.items[0]
            .notes
            .iter()
            .any(|n| n.contains("残缺或被截断")));
    }

    #[test]
    fn shared_hardware_fingerprint_auto_regenerated_for_second_account() {
        let future_exp = current_unix_secs() + 3600;
        let jwt1 = make_jwt(json!({"email": "u1@test.com", "exp": future_exp}));
        let jwt2 = make_jwt(json!({"email": "u2@test.com", "exp": future_exp}));
        let shared_mid = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        let raw = json!([
            {
                "platform": "trae",
                "email": "u1@test.com",
                "token": jwt1,
                "machineId": shared_mid,
                "device_id": "dev-unique-111111"
            },
            {
                "platform": "trae",
                "email": "u2@test.com",
                "token": jwt2,
                "machineId": shared_mid,
                "device_id": "00000000-0000-0000-0000-000000000000"
            }
        ])
        .to_string();

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.ready.len(), 2);
        let PreparedPayload::Json(v1) = &batch.ready[0].payload else {
            panic!("expected Json");
        };
        let PreparedPayload::Json(v2) = &batch.ready[1].payload else {
            panic!("expected Json");
        };
        assert_eq!(v1["machineId"].as_str(), Some(shared_mid));
        assert_ne!(v2["machineId"].as_str(), Some(shared_mid));
        assert_eq!(v2["machineId"].as_str().unwrap().len(), 64);
        assert_ne!(
            v2["device_id"].as_str(),
            Some("00000000-0000-0000-0000-000000000000")
        );
        assert!(batch.ready[1].repaired);
        assert!(batch.inspect.repairs.iter().any(|r| r.contains("独立指纹")));
    }

    #[test]
    fn in_batch_duplicates_merged_keeping_newer_jwt() {
        let exp_old = current_unix_secs() + 600;
        let exp_new = current_unix_secs() + 7200;
        let jwt_old = make_jwt(json!({"email": "dup@example.com", "exp": exp_old}));
        let jwt_new = make_jwt(json!({"email": "dup@example.com", "exp": exp_new}));

        let raw = json!([
            { "platform": "chatgpt", "email": "dup@example.com", "access_token": jwt_old },
            { "platform": "chatgpt", "email": "dup@example.com", "access_token": jwt_new }
        ])
        .to_string();

        let batch =
            audit_and_sanitize(&raw, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.inspect.total_raw, 2);
        assert_eq!(batch.inspect.duplicates_merged, 1);
        assert_eq!(batch.ready.len(), 1);
        assert_eq!(batch.ready[0].jwt_exp_unix, Some(exp_new));
    }

    #[test]
    fn downgrade_protection_skips_older_incoming_over_healthy_existing() {
        let now = current_unix_secs();
        let existing_exp = now + 7200;
        let older_exp = now + 1200;

        let mut snapshot = ExistingCredSnapshot::new();
        snapshot.insert(
            "chatgpt",
            "boss@example.com",
            ExistingCredInfo {
                jwt_exp_unix: Some(existing_exp),
                has_refresh: true,
                enabled: true,
            },
        );

        let jwt_older = make_jwt(json!({"email": "boss@example.com", "exp": older_exp}));
        let raw = json!({
            "platform": "chatgpt",
            "email": "boss@example.com",
            "access_token": jwt_older,
            "refresh_token": "rt_older"
        })
        .to_string();

        let opts = GuardOptions {
            protect_existing: true,
            ..Default::default()
        };
        let batch = audit_and_sanitize(&raw, &opts, &snapshot);
        assert_eq!(batch.ready.len(), 0);
        assert_eq!(batch.inspect.protected_count, 1);
        assert_eq!(batch.inspect.items[0].status, AuditItemStatus::Protected);
    }

    #[test]
    fn auto_sniffs_all_ten_new_channels_without_platform_field() {
        let future_exp = current_unix_secs() + 3600;
        let generic_jwt = make_jwt(json!({"sub": "u_generic", "exp": future_exp}));

        let cases: Vec<(&str, Value)> = vec![
            (
                "workbuddy",
                json!({ "tasksEnabled": true, "accessToken": generic_jwt }),
            ),
            (
                "doubao",
                json!({ "cookie": "sessionid=abc123; sid_guard=xyz" }),
            ),
            (
                "loomy",
                json!({ "session": "loomy_sess_99", "userid": "10086" }),
            ),
            ("quwork", json!({ "llmToken": "qw_token_123456" })),
            (
                "raccoon",
                json!({ "office_identity": "rac_id_1", "access_token": generic_jwt }),
            ),
            (
                "kimicode",
                json!({ "scope": "kimi-code", "access_token": generic_jwt }),
            ),
            (
                "codearts",
                json!({ "accessKey": "AK_DEMO_123", "secretKey": "SK_DEMO_456" }),
            ),
            ("trae", json!({ "userRegion": "cn", "token": generic_jwt })),
            (
                "catpaw",
                json!({ "auth": { "accessToken": "cp_passport_token" }, "account": { "uid": 7788 } }),
            ),
            (
                "amazon-quick",
                json!({
                    "ws_host": "tenant1.plato.ai.aws.dev",
                    "outpostId": "outpost-99887766",
                    "access_token": generic_jwt
                }),
            ),
        ];

        for (expected, val) in cases {
            assert_eq!(
                classify_json_item(&val, None),
                Some(expected),
                "failed to auto-sniff platform {expected} from {val}"
            );
            let batch = audit_and_sanitize(
                &val.to_string(),
                &GuardOptions::default(),
                &ExistingCredSnapshot::new(),
            );
            assert_eq!(
                batch.ready.len(),
                1,
                "expected {expected} item to pass audit: {:?}",
                batch.inspect.items
            );
            assert_eq!(batch.ready[0].platform, expected);
        }
    }

    #[test]
    fn doubao_cookie_missing_sessionid_blocked_and_newline_cookie_auto_cleaned() {
        let bad = json!({
            "platform": "doubao",
            "cookie": "foo=bar; baz=qux"
        })
        .to_string();
        let bad_batch =
            audit_and_sanitize(&bad, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(bad_batch.ready.len(), 0);
        assert_eq!(bad_batch.inspect.blocked_count, 1);

        let good_dirty = json!({
            "platform": "doubao",
            "cookie": "sessionid=abc12345;\n sid_guard=xyz987\r\n"
        })
        .to_string();
        let good_batch = audit_and_sanitize(
            &good_dirty,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(good_batch.ready.len(), 1);
        assert_eq!(good_batch.inspect.blocked_count, 0);
        assert!(good_batch.ready[0].repaired);
        let PreparedPayload::Json(val) = &good_batch.ready[0].payload else {
            panic!("expected Json");
        };
        assert_eq!(
            val["cookie"].as_str(),
            Some("sessionid=abc12345; sid_guard=xyz987")
        );
    }

    #[test]
    fn amazon_quick_unsafe_ws_host_is_blocked() {
        let future_exp = current_unix_secs() + 3600;
        let jwt = make_jwt(json!({"sub": "aq_user", "exp": future_exp}));
        let evil = json!({
            "platform": "amazon-quick",
            "ws_host": "evil.example.com",
            "outpostId": "outpost-12345678",
            "access_token": jwt
        })
        .to_string();

        let batch = audit_and_sanitize(
            &evil,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(batch.ready.len(), 0);
        assert_eq!(batch.inspect.blocked_count, 1);
        assert_eq!(batch.inspect.items[0].status, AuditItemStatus::Blocked);
        assert!(batch.inspect.items[0]
            .notes
            .iter()
            .any(|n| n.contains("白名单")));
    }

    #[test]
    fn trae_storage_json_unwrapped_with_machine_and_device_id() {
        let future_exp = current_unix_secs() + 3600;
        let jwt = make_jwt(json!({"iss": "trae", "sub": "trae_u1", "exp": future_exp}));
        let inner = json!({
            "token": jwt,
            "refreshToken": "trae_rt_1",
            "userRegion": "cn"
        })
        .to_string();
        let storage = json!({
            "iCubeAuthInfo://icube.cloudide": inner,
            "telemetry.machineId": "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
            "iCubeAuthInfo://icube-dc:device-abc-999999": "1"
        })
        .to_string();

        let batch = audit_and_sanitize(
            &storage,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(batch.ready.len(), 1);
        assert_eq!(batch.ready[0].platform, "trae");
        assert!(batch.ready[0].repaired);
        let PreparedPayload::Json(val) = &batch.ready[0].payload else {
            panic!("expected Json");
        };
        assert_eq!(
            val["machineId"].as_str(),
            Some("1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef")
        );
        assert_eq!(val["deviceId"].as_str(), Some("device-abc-999999"));
    }

    #[test]
    fn loomy_export_roundtrip_and_dsh_state_pass_validation() {
        // 1. AetherHub exported bundle with JSON secret inside credentials.api_key
        let exported = json!({
            "platform": "loomy",
            "name": "Loomy-1",
            "credentials": {
                "api_key": "{\"session\": \"sess_abc_123\", \"userid\": \"u100\"}"
            }
        })
        .to_string();
        let batch = audit_and_sanitize(
            &exported,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(batch.ready.len(), 1, "{:?}", batch.inspect.items);
        assert_eq!(batch.ready[0].platform, "loomy");
        let PreparedPayload::Json(val) = &batch.ready[0].payload else {
            panic!("expected Json");
        };
        // Spaces inside JSON string under api_key must NOT be stripped by clean_token_string
        assert_eq!(
            val["credentials"]["api_key"].as_str(),
            Some("{\"session\": \"sess_abc_123\", \"userid\": \"u100\"}")
        );

        // 2. DSH / desktop JSON with `state.sessionToken`
        let dsh = json!({
            "state": {
                "sessionToken": "sess_dsh_999",
                "user": { "id": "u200" }
            }
        })
        .to_string();
        let batch2 = audit_and_sanitize(
            &dsh,
            &GuardOptions {
                platform_hint: Some("loomy".into()),
                ..GuardOptions::default()
            },
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(batch2.ready.len(), 1, "{:?}", batch2.inspect.items);

        // 3. Empty Loomy JSON without any token must still be blocked
        let bad = json!({ "platform": "loomy", "name": "empty" }).to_string();
        let batch3 =
            audit_and_sanitize(&bad, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch3.ready.len(), 0);
        assert_eq!(batch3.inspect.blocked_count, 1);
    }

    #[test]
    fn codearts_huawei_session_and_amazon_quick_sncs_and_quwork_yaml() {
        // 1. CodeArts HuaweiCloudSession.json auto-detected & validated
        let huawei = json!({
            "credentials": {
                "access_key_id": "AK_HW_1",
                "secret_access_key": "SK_HW_1",
                "securityToken": "STS_HW_1"
            },
            "refresh_token": "rt_hw_1",
            "dpop_private_key_jwk": { "kty": "EC", "crv": "P-256" }
        })
        .to_string();
        let ca_batch = audit_and_sanitize(
            &huawei,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(ca_batch.ready.len(), 1, "{:?}", ca_batch.inspect.items);
        assert_eq!(ca_batch.ready[0].platform, "codearts");

        // 2. Amazon Quick {"sncsSession": {...}} passes when token present, blocked when only outpostId
        let future_exp = current_unix_secs() + 3600;
        let jwt = make_jwt(json!({"sub": "aq_sncs", "exp": future_exp}));
        let sncs_ok = json!({
            "sncsSession": {
                "accessToken": jwt,
                "wsHost": "demo.plato.ai.aws.dev"
            }
        })
        .to_string();
        let aq_ok = audit_and_sanitize(
            &sncs_ok,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(aq_ok.ready.len(), 1, "{:?}", aq_ok.inspect.items);
        assert_eq!(aq_ok.ready[0].platform, "amazon-quick");

        let sncs_bad = json!({
            "sncsSession": {
                "outpostId": "outpost-only-no-token"
            }
        })
        .to_string();
        let aq_bad = audit_and_sanitize(
            &sncs_bad,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(aq_bad.ready.len(), 0);
        assert_eq!(aq_bad.inspect.blocked_count, 1);

        // 3. QuWork YAML preserved intact (both as multi-line raw text & inside api_key)
        let yaml = "QURIVS_ENV: prod\nQURIVS_LLM_API_KEY: qw_live_abc123\n";
        let qw_yaml_batch = audit_and_sanitize(
            yaml,
            &GuardOptions {
                platform_hint: Some("quwork".into()),
                ..GuardOptions::default()
            },
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(
            qw_yaml_batch.ready.len(),
            1,
            "{:?}",
            qw_yaml_batch.inspect.items
        );
        let PreparedPayload::PlainLine(kept_yaml) = &qw_yaml_batch.ready[0].payload else {
            panic!("expected PlainLine");
        };
        assert!(kept_yaml.contains('\n'), "YAML newlines must be preserved");
        assert!(kept_yaml.contains("QURIVS_LLM_API_KEY: qw_live_abc123"));

        // 4. QuWork JSON with valid llmToken + expired web accessToken must NOT be blocked
        let expired_jwt = make_jwt(json!({"sub": "qw_web", "exp": current_unix_secs() - 3600}));
        let qw_mixed = json!({
            "platform": "quwork",
            "llmToken": "qw_static_llm_token",
            "accessToken": expired_jwt
        })
        .to_string();
        let qw_mixed_batch = audit_and_sanitize(
            &qw_mixed,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(
            qw_mixed_batch.ready.len(),
            1,
            "valid llmToken should not be blocked by expired web accessToken: {:?}",
            qw_mixed_batch.inspect.items
        );
    }

    #[test]
    fn corrupt_json_emits_single_blocked_error_and_rejects_property_lines() {
        let broken = "{\n  \"cookie\": \"sessionid=abc123; sid_tt=xyz\",\n  \"refresh_token\": \"1//0g_fake_token\"\n";
        let batch = audit_and_sanitize(
            broken,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert!(
            batch.ready.is_empty(),
            "corrupt JSON must not fall through to plain line parsing"
        );
        assert_eq!(batch.inspect.blocked_count, 1);
        assert_eq!(
            classify_plain_line("\"cookie\": \"sessionid=abc123\",", None),
            None
        );
        assert_eq!(
            classify_plain_line("\"cookie\": \"sessionid=abc123\",", Some("doubao")),
            None
        );
    }

    #[test]
    fn duplicate_same_account_preserves_winner_real_fingerprint() {
        let now = current_unix_secs();
        let older_jwt = make_jwt(json!({ "sub": "same_user", "exp": now + 1800 }));
        let newer_jwt = make_jwt(json!({ "sub": "same_user", "exp": now + 7200 }));
        let real_mid = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let bundle = json!([
            {
                "platform": "workbuddy",
                "name": "Alice",
                "uid": "uid_same",
                "accessToken": older_jwt,
                "deviceId": real_mid
            },
            {
                "platform": "workbuddy",
                "name": "Alice",
                "uid": "uid_same",
                "accessToken": newer_jwt,
                "deviceId": real_mid
            }
        ])
        .to_string();
        let batch = audit_and_sanitize(
            &bundle,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(batch.ready.len(), 1);
        assert_eq!(batch.inspect.duplicates_merged, 1);
        let PreparedPayload::Json(val) = &batch.ready[0].payload else {
            panic!("expected Json payload");
        };
        assert_eq!(
            val.get("deviceId").and_then(Value::as_str),
            Some(real_mid),
            "winning duplicate must retain its original hardware fingerprint"
        );
    }

    #[test]
    fn quwork_lowercase_yaml_is_classified_and_preserved() {
        let yaml = "qurivs_env: prod\nqurivs_llm_api_key: qw_lower_abc123\n";
        let batch =
            audit_and_sanitize(yaml, &GuardOptions::default(), &ExistingCredSnapshot::new());
        assert_eq!(batch.ready.len(), 1, "{:?}", batch.inspect.items);
        assert_eq!(batch.ready[0].platform, "quwork");
        let PreparedPayload::PlainLine(kept) = &batch.ready[0].payload else {
            panic!("expected PlainLine");
        };
        assert!(kept.contains('\n'), "lowercase YAML newlines must be kept");
        assert!(kept.contains("qurivs_llm_api_key: qw_lower_abc123"));
    }

    #[test]
    fn qwen_code_and_iflow_detection_avoids_collisions_and_keeps_refreshable_expired_tokens() {
        let now = current_unix_secs();
        let expired_payload =
            URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"u1","exp":{}}}"#, now - 3600));
        let expired_jwt = format!("eyJhbGciOiJub25lIn0.{expired_payload}.sig");

        // 1. Qwen Code via resource_url + expired access_token + refresh_token -> NOT blocked
        let qw_url_json = json!({
            "access_token": expired_jwt,
            "refresh_token": "rt-qwen-0123456789abcdef",
            "resource_url": "portal.qwen.ai",
            "expiry_date": (now - 3600) * 1000
        })
        .to_string();
        let qw_url_batch = audit_and_sanitize(
            &qw_url_json,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(
            qw_url_batch.ready.len(),
            1,
            "{:?}",
            qw_url_batch.inspect.items
        );
        assert_eq!(qw_url_batch.ready[0].platform, "qwen-code");
        assert!(qw_url_batch.ready[0].has_refresh);
        assert_eq!(qw_url_batch.inspect.blocked_count, 0);

        // 2. Qwen Code via oauth_creds shape with qwen hint (no resource_url)
        let qw_oauth_json = json!({
            "oauth_creds": {
                "access_token": "tok_test_1",
                "refresh_token": "rt-qwen-0123456789abcdef",
                "expiry_date": (now + 3600) * 1000,
                "scope": "qwen-code"
            }
        })
        .to_string();
        let qw_oauth_batch = audit_and_sanitize(
            &qw_oauth_json,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(
            qw_oauth_batch.ready.len(),
            1,
            "{:?}",
            qw_oauth_batch.inspect.items
        );
        assert_eq!(qw_oauth_batch.ready[0].platform, "qwen-code");

        // 3. Must NOT collide with qoder or bailian/dashscope
        let qoder_item = json!({
            "pat": "pt-qoder-test",
            "refresh_token": "rt_qoder_1",
            "expiry_date": (now + 3600) * 1000,
            "name": "qwen-named-qoder"
        });
        assert_eq!(classify_json_item(&qoder_item, None), Some("qoder"));
        let bailian_item = json!({
            "base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "refresh_token": "rt_bailian_1",
            "expiry_date": (now + 3600) * 1000,
            "name": "qwen-bailian"
        });
        assert_ne!(classify_json_item(&bailian_item, None), Some("qwen-code"));

        // 4. iFlow detection: BXAuth plain cookie, BXAuth JSON with expired access_token, apis.iflow.cn, platform.iflow.cn, selectedAuthType
        let iflow_cookie_batch = audit_and_sanitize(
            "BXAuth=bxauth_test_1; other=val",
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(iflow_cookie_batch.ready.len(), 1);
        assert_eq!(iflow_cookie_batch.ready[0].platform, "iflow");
        assert!(iflow_cookie_batch.ready[0].has_refresh);

        let iflow_expired_json = json!({
            "selectedAuthType": "iflow",
            "access_token": expired_jwt,
            "BXAuth": "bxauth_test_1"
        })
        .to_string();
        let iflow_exp_batch = audit_and_sanitize(
            &iflow_expired_json,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(
            iflow_exp_batch.ready.len(),
            1,
            "{:?}",
            iflow_exp_batch.inspect.items
        );
        assert_eq!(iflow_exp_batch.ready[0].platform, "iflow");
        assert_eq!(iflow_exp_batch.inspect.blocked_count, 0);

        assert_eq!(
            classify_json_item(&json!({"base_url": "https://apis.iflow.cn/v1"}), None),
            Some("iflow")
        );
        assert_eq!(
            classify_json_item(&json!({"endpoint": "https://platform.iflow.cn/api"}), None),
            Some("iflow")
        );
        assert_eq!(
            classify_json_item(&json!({"selectedAuthType": "iflow"}), None),
            Some("iflow")
        );
        assert_eq!(
            classify_json_item(&json!({"selectedAuthType": "oauth-iflow"}), None),
            Some("iflow")
        );

        // 5. camelCase bxAuth with expired JWT must stay refreshable (not blocked)
        let iflow_camel_bx = json!({
            "selectedAuthType": "oauth-iflow",
            "access_token": expired_jwt,
            "bxAuth": "bxauth_test_2"
        })
        .to_string();
        let iflow_camel_batch = audit_and_sanitize(
            &iflow_camel_bx,
            &GuardOptions::default(),
            &ExistingCredSnapshot::new(),
        );
        assert_eq!(iflow_camel_batch.ready.len(), 1);
        assert!(iflow_camel_batch.ready[0].has_refresh);
        assert_eq!(iflow_camel_batch.inspect.blocked_count, 0);

        // 6. OpenAI rt_ token or generic provider with "qwen" in name must NOT be misclassified as qwen-code
        let openai_qwen_name = json!({
            "refresh_token": "rt_openai_test_1",
            "expiry_date": (now + 3600) * 1000,
            "name": "qwen-named-openai"
        });
        assert_eq!(classify_json_item(&openai_qwen_name, None), Some("chatgpt"));
        let relay_qwen_name = json!({
            "base_url": "https://relay.example.com/v1",
            "api_key": "sk_test_123",
            "refresh_token": "ref_generic_1",
            "expiry_date": (now + 3600) * 1000,
            "name": "qwen-relay"
        });
        assert_eq!(classify_json_item(&relay_qwen_name, None), Some("provider"));
    }

    #[test]
    fn bailian_coding_and_opencode_zen_auto_classify_without_colliding_with_dashscope() {
        let empty = ExistingCredSnapshot::new();

        // Bare "bailian" must NOT alias to bailian-coding
        assert_eq!(canonical_platform_name("bailian"), None);
        assert_eq!(
            canonical_platform_name("bailian-coding"),
            Some("bailian-coding")
        );
        assert_eq!(
            canonical_platform_name("opencode-zen"),
            Some("opencode-zen")
        );

        // sk-sp- plain line and named line -> bailian-coding
        let sp_plain = audit_and_sanitize("sk-sp-test1", &GuardOptions::default(), &empty);
        assert_eq!(sp_plain.ready.len(), 1);
        assert_eq!(sp_plain.ready[0].platform, "bailian-coding");

        let sp_named =
            audit_and_sanitize("cn-plan----sk-sp-test1", &GuardOptions::default(), &empty);
        assert_eq!(sp_named.ready.len(), 1);
        assert_eq!(sp_named.ready[0].platform, "bailian-coding");

        // coding & coding-intl URLs -> bailian-coding; regular dashscope -> provider
        assert_eq!(
            classify_json_item(
                &json!({"base_url": "https://coding.dashscope.aliyuncs.com/v1", "api_key": "tok_test_1"}),
                None
            ),
            Some("bailian-coding")
        );
        assert_eq!(
            classify_json_item(
                &json!({"base_url": "https://coding-intl.dashscope.aliyuncs.com/v1", "api_key": "tok_test_1"}),
                None
            ),
            Some("bailian-coding")
        );
        assert_eq!(
            classify_json_item(
                &json!({"base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1", "api_key": "tok_test_1"}),
                None
            ),
            Some("provider")
        );

        // oc_sk_ plain line, opencode.ai/zen URL, and OpenCode auth.json -> opencode-zen
        let oc_plain = audit_and_sanitize("oc_sk_test1", &GuardOptions::default(), &empty);
        assert_eq!(oc_plain.ready.len(), 1);
        assert_eq!(oc_plain.ready[0].platform, "opencode-zen");

        let oc_named =
            audit_and_sanitize("my-zen----oc_sk_test1", &GuardOptions::default(), &empty);
        assert_eq!(oc_named.ready.len(), 1);
        assert_eq!(oc_named.ready[0].platform, "opencode-zen");

        assert_eq!(
            classify_json_item(
                &json!({"base_url": "https://opencode.ai/zen/v1", "api_key": "public"}),
                None
            ),
            Some("opencode-zen")
        );
        let auth_json = r#"{"opencode":{"type":"api","key":"oc_test_1"}}"#;
        let auth_batch = audit_and_sanitize(auth_json, &GuardOptions::default(), &empty);
        assert_eq!(auth_batch.ready.len(), 1, "{:?}", auth_batch.inspect.items);
        assert_eq!(auth_batch.ready[0].platform, "opencode-zen");
        assert_eq!(auth_batch.inspect.blocked_count, 0);
        match &auth_batch.ready[0].payload {
            PreparedPayload::Json(v) => {
                assert_eq!(v.get("api_key").and_then(Value::as_str), Some("oc_test_1"));
            }
            PreparedPayload::PlainLine(s) => panic!("expected json payload, got {s}"),
        }

        // 3-field plain lines with email----pass----token must NOT fall through to cursor
        let sp_3part = audit_and_sanitize(
            "user@example.com----pass----sk-sp-test1",
            &GuardOptions::default(),
            &empty,
        );
        assert_eq!(sp_3part.ready.len(), 1);
        assert_eq!(sp_3part.ready[0].platform, "bailian-coding");

        let oc_3part = audit_and_sanitize(
            "user@example.com----pass----oc_sk_test1",
            &GuardOptions::default(),
            &empty,
        );
        assert_eq!(oc_3part.ready.len(), 1);
        assert_eq!(oc_3part.ready[0].platform, "opencode-zen");

        // Claude/Qwen settings.json with nested env must classify and pass Ready
        let claude_settings = r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-sp-test1","ANTHROPIC_BASE_URL":"https://coding-intl.dashscope.aliyuncs.com/apps/anthropic"}}"#;
        let claude_batch = audit_and_sanitize(claude_settings, &GuardOptions::default(), &empty);
        assert_eq!(
            claude_batch.ready.len(),
            1,
            "{:?}",
            claude_batch.inspect.items
        );
        assert_eq!(claude_batch.ready[0].platform, "bailian-coding");
        assert_eq!(claude_batch.inspect.blocked_count, 0);

        let qwen_settings = r#"{"env":{"DASHSCOPE_API_KEY":"sk-sp-test2"}}"#;
        let qwen_batch = audit_and_sanitize(qwen_settings, &GuardOptions::default(), &empty);
        assert_eq!(qwen_batch.ready.len(), 1, "{:?}", qwen_batch.inspect.items);
        assert_eq!(qwen_batch.ready[0].platform, "bailian-coding");
        assert_eq!(qwen_batch.inspect.blocked_count, 0);

        let env_url_only = r#"{"env":{"BAILIAN_CODING_API_KEY":"tok_test_1","DASHSCOPE_BASE_URL":"https://coding.dashscope.aliyuncs.com/v1"}}"#;
        let env_url_batch = audit_and_sanitize(env_url_only, &GuardOptions::default(), &empty);
        assert_eq!(
            env_url_batch.ready.len(),
            1,
            "{:?}",
            env_url_batch.inspect.items
        );
        assert_eq!(env_url_batch.ready[0].platform, "bailian-coding");

        // Regular non-sk-sp DashScope env settings must NOT misclassify as bailian-coding
        let regular_ds = r#"{"env":{"DASHSCOPE_API_KEY":"sk-regular-1","ANTHROPIC_BASE_URL":"https://dashscope.aliyuncs.com/compatible-mode/v1"}}"#;
        let regular_v: Value = serde_json::from_str(regular_ds).unwrap();
        assert_ne!(classify_json_item(&regular_v, None), Some("bailian-coding"));
    }
}
