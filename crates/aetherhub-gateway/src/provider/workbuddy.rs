//! 腾讯 WorkBuddy / CodeBuddy / CodeBuddy CLI 原生协议适配。
//!
//! 支持三类完全自洽的客户端出口画像（严禁跨画像混拼请求头）：
//! - `codebuddy-cli`（号池默认）：`CLI/2.185.0 CodeBuddy/2.185.0`、`X-IDE-Type: cli`、
//!   `X-Feature-Module: cli_local`、`X-Agent-Runtime: other` + OpenAI JS SDK Stainless 头；
//! - `workbuddy`（桌面端）：CN `WorkBuddy/5.13.1 WorkBuddy/5.13.1 CLI/2.185.0` /
//!   Global `WorkBuddy/5.12.5 workbuddy-ai/5.12.5 CLI/2.181.0`、`X-Client-*` + Stainless 头；
//! - `codebuddy-ide`（VS Code 插件）：`VSCode/1.107.1 CodeBuddy/2.185.0`、`X-IDE-Type: VSCode`。
//!
//! 同时内置：
//! - 官方 3 步 OAuth 登录（`POST /v2/plugin/auth/state` → `GET /v2/plugin/auth/token` →
//!   `GET /v2/plugin/account` / `/v2/plugin/login/account` + Global 静默激活）；
//! - 本机多账号收割（`~/.workbuddy/auth/*.info`、`CodeBuddyExtension`、`~/.codebuddy`）与
//!   `$wbEncrypted:1`（AES-256-GCM + `WB-AAD\0` field framing + Node `Buffer` 解包）透明解密；
//! - 出站对话请求体清洗（防 `11128` 指纹、`tool_choice` 扁平化、GPT `max_tokens >= 16` 等）；
//! - `11140` 双语义精准区分（软限流 60s 冷却 vs 账号受限 24h 单号冷却）与防吊销单飞续期。

use super::common::{
    async_lock_for, jwt_claim_identity, now_unix_ms, now_unix_secs,
    provider_matches_local_identity, short_identity_suffix, strip_bearer,
    upsert_local_pool_provider_with_identity, user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{ApiFormat, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD};
use base64::Engine;
use regex::Regex;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, UNIX_EPOCH};
use uuid::Uuid;

pub const LOCAL_PROVIDER_NAME: &str = "WorkBuddy 桌面端";
/// 严守反吊销红线：WorkBuddy 刷新提前窗口上限 180 秒，默认 120 秒。
pub const DEFAULT_REFRESH_MARGIN_SECS: i64 = 120;
pub const MAX_REFRESH_MARGIN_SECS: i64 = 180;

/// 11140 账号受限单号冷却时长：24 小时（绝不连坐整池）。
pub const RESTRICTED_ACCOUNT_COOLDOWN_SECS: i64 = 86_400;
/// 11140 模型上游限流软冷却时长：60 秒（绝不误封 24 小时）。
pub const RATE_LIMIT_11140_COOLDOWN_SECS: i64 = 60;
/// 11158 免费号模型门控单号×模型冷却时长：24 小时（不罚整个账号）。
pub const ENTITLEMENT_MODEL_COOLDOWN_SECS: i64 = 86_400;

/// 国内版 WorkBuddy / CodeBuddy 回退模型种子表（在线 `/v3/config` 不可达时使用）。
pub const CN_SEED_MODELS: &[&str] = &[
    "hy4flash-free",
    "hy4std",
    "hy4flash",
    "deepseek-v4.1-flash",
    "deepseek-v4-pro",
    "glm-5.4",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "kimi-k3.1-pro",
    "kimi-k3-1",
    "minimax-m4",
    "step-5",
    "mimo-v2.6-pro",
];

/// 国际版 WorkBuddy / CodeBuddy（`workbuddy.ai` / `codebuddy.ai`）回退模型种子表。
pub const INTL_SEED_MODELS: &[&str] = &[
    "fast-model",
    "balanced-model",
    "primary-model",
    "max-model",
    "hy4flash-free",
    "hy4std",
    "deepseek-v4.1-flash",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-5.6-sol",
    "gpt-5.5",
    "gpt-5.4",
    "grok-4.7",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "glm-5.4",
    "glm-5.3",
    "kimi-k3.1-pro",
    "minimax-m4",
];

pub const CN_REALM_MARKERS: &[&str] = &["copilot.tencent.com", "codebuddy.cn", "workbuddy.cn"];

const DESKTOP_VERSION_CN: &str = "5.13.1";
const DESKTOP_VERSION_INTL: &str = "5.12.5";
const CLI_VERSION_CN: &str = "2.185.0";
const CLI_VERSION_INTL: &str = "2.181.0";

const CODEBUDDY_CLI_UA: &str = "CLI/2.185.0 CodeBuddy/2.185.0";
const DESKTOP_UA_CN: &str = "WorkBuddy/5.13.1 WorkBuddy/5.13.1 CLI/2.185.0";
const DESKTOP_UA_INTL: &str = "WorkBuddy/5.12.5 workbuddy-ai/5.12.5 CLI/2.181.0";
const DESKTOP_DAEMON_UA_INTL: &str = "workbuddy-ai/5.12.5 workbuddy-ai/5.12.5 CLI/2.181.0";
const CODEBUDDY_IDE_UA: &str = "VSCode/1.107.1 CodeBuddy/2.185.0";

const CATALOG_CN_PRODUCT_UA: &str = "WorkBuddy/5.13.1 WorkBuddy/5.13.1 CLI/2.185.0";
const CATALOG_GLOBAL_CLI_UA: &str = "CLI/2.63.2 CodeBuddy/2.63.2";
const CATALOG_GLOBAL_APP_UA: &str = "WorkBuddy/5.8.3";

const WB_AT_REST_SECRET_FALLBACK: &str = "Sik9U5aXhCdwTVEwsEySDOmDoB9r9ntFxHF1fst9LQI=";

/// WorkBuddy / CodeBuddy 客户端出口画像（严格保持三套独立请求头契约，严禁跨画像混拼）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkBuddyClientSurface {
    #[default]
    #[serde(
        rename = "codebuddy-cli",
        alias = "cli",
        alias = "codebuddy_cli",
        alias = "cbc"
    )]
    CodeBuddyCli,
    #[serde(
        rename = "workbuddy",
        alias = "workbuddy-desktop",
        alias = "desktop",
        alias = "wb"
    )]
    WorkBuddyDesktop,
    #[serde(
        rename = "codebuddy-ide",
        alias = "codebuddy",
        alias = "ide",
        alias = "vscode"
    )]
    CodeBuddyIde,
}

impl WorkBuddyClientSurface {
    pub fn parse_explicit(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codebuddy-cli" | "codebuddy_cli" | "cli" | "cbc" => Some(Self::CodeBuddyCli),
            "workbuddy" | "workbuddy-desktop" | "workbuddy_desktop" | "workbuddy-ai"
            | "desktop" | "wb" => Some(Self::WorkBuddyDesktop),
            "codebuddy-ide" | "codebuddy_ide" | "codebuddy" | "ide" | "vscode" | "vs-code" => {
                Some(Self::CodeBuddyIde)
            }
            _ => None,
        }
    }

    pub fn parse(raw: &str) -> Self {
        Self::parse_explicit(raw).unwrap_or(Self::CodeBuddyCli)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CodeBuddyCli => "codebuddy-cli",
            Self::WorkBuddyDesktop => "workbuddy",
            Self::CodeBuddyIde => "codebuddy-ide",
        }
    }

    pub fn oauth_platform(&self, is_intl: bool) -> &'static str {
        match self {
            Self::CodeBuddyCli => "CLI",
            Self::WorkBuddyDesktop => {
                if is_intl {
                    "workbuddy-ai"
                } else {
                    "workbuddy"
                }
            }
            Self::CodeBuddyIde => "ide",
        }
    }

    fn daemon_user_agent(&self, is_intl: bool) -> &'static str {
        match self {
            Self::CodeBuddyCli => CODEBUDDY_CLI_UA,
            Self::WorkBuddyDesktop => {
                if is_intl {
                    DESKTOP_DAEMON_UA_INTL
                } else {
                    DESKTOP_UA_CN
                }
            }
            Self::CodeBuddyIde => CODEBUDDY_IDE_UA,
        }
    }
}

/// 按 `base_url` 所属区域返回对应的 WorkBuddy 回退模型列表。
pub fn seed_models_for_base_url(base_url: &str) -> &'static [&'static str] {
    if is_cn_realm(base_url) {
        CN_SEED_MODELS
    } else {
        INTL_SEED_MODELS
    }
}

/// 根据 base_url 判断是否走国内版 WorkBuddy 身份头。
pub fn is_cn_realm(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    CN_REALM_MARKERS.iter().any(|m| lower.contains(m))
}

/// 识别国际版域提示（`codebuddy.ai` / `workbuddy.ai` / `intl` / `global` / `overseas` / `en` / `us` / `sg`）。
pub fn is_intl_realm_hint(realm: Option<&str>) -> bool {
    realm.map(str::trim).is_some_and(|r| {
        if r.is_empty() {
            return false;
        }
        let lower = r.to_ascii_lowercase();
        lower.contains("workbuddy.ai")
            || lower.contains("codebuddy.ai")
            || matches!(
                lower.as_str(),
                "intl" | "global" | "overseas" | "en" | "us" | "sg"
            )
    })
}

pub(crate) fn effective_base_url<'a>(base_url: &'a str, realm: Option<&str>) -> &'a str {
    let root = base_url.trim().trim_end_matches('/');
    if !root.is_empty() {
        root
    } else if is_intl_realm_hint(realm) {
        super::WORKBUDDY_DEFAULT_BASE_URL_INTL
    } else {
        super::WORKBUDDY_DEFAULT_BASE_URL_CN
    }
}

fn strip_api_path_to_origin(url: &str) -> String {
    let mut s = url.trim().trim_end_matches('/').to_string();
    loop {
        let lower = s.to_ascii_lowercase();
        let trimmed_len = if lower.ends_with("/v2/chat/completions") {
            Some(s.len() - "/v2/chat/completions".len())
        } else if lower.ends_with("/v1/chat/completions") {
            Some(s.len() - "/v1/chat/completions".len())
        } else if lower.ends_with("/v2") {
            Some(s.len() - "/v2".len())
        } else if lower.ends_with("/v1") {
            Some(s.len() - "/v1".len())
        } else {
            None
        };
        if let Some(new_len) = trimmed_len {
            s.truncate(new_len);
            while s.ends_with('/') {
                s.pop();
            }
        } else {
            break;
        }
    }
    s
}

fn catalog_api_root(base_url: &str, realm: Option<&str>) -> String {
    let eff = effective_base_url(base_url, realm);
    strip_api_path_to_origin(eff)
}

fn extract_host(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let no_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let authority = no_scheme.split(['/', '?', '#']).next().unwrap_or("").trim();
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_string())
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 解析 WorkBuddy `/v3/config`、`/v2/enterprises/personal/models` 或 `/v2/models` 响应，
/// 提取启用模型 ID（过滤 `disabled == true` 及 `"auto"` / `"default-model"` 占位项）。
pub fn parse_config_models(v: &Value) -> Vec<String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Vec::new();
        }
    }
    let items = v
        .pointer("/data/models")
        .and_then(Value::as_array)
        .or_else(|| v.get("data").and_then(Value::as_array))
        .or_else(|| v.get("models").and_then(Value::as_array));
    let Some(items) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if item
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let id = item
            .get("id")
            .or_else(|| item.get("model"))
            .or_else(|| item.get("modelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty()
            || id.eq_ignore_ascii_case("auto")
            || id.eq_ignore_ascii_case("default-model")
        {
            continue;
        }
        if seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

/// 解析企业模型目录响应 `GET /console/enterprises/{eid}/config/models`（仅保留 `tags` 含 `"chat"` 的启用对话模型）。
pub fn parse_enterprise_config_models(v: &Value) -> Vec<String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Vec::new();
        }
    }
    let Some(items) = v
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| v.pointer("/data/models").and_then(Value::as_array))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if item
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let has_chat_tag = item
            .get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .any(|t| t.trim().eq_ignore_ascii_case("chat"))
            });
        if !has_chat_tag {
            continue;
        }
        let id = item
            .get("id")
            .or_else(|| item.get("model"))
            .or_else(|| item.get("modelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let low = id.to_ascii_lowercase();
        if id.is_empty()
            || low == "auto"
            || low == "default-model"
            || low.starts_with("nes-")
            || low.starts_with("completion-")
            || low.starts_with("codewise-")
        {
            continue;
        }
        if seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

/// 实时拉取 WorkBuddy 在线模型目录（国内版走 `/v3/config` 并带企业模型目录合并；
/// 国际版双通道拉取 `/v3/config` 并合并 CLI、App 与企业名册，失败回退 `/v2/models`）。
pub async fn fetch_live_model_catalog(
    base_url: &str,
    raw_key: &str,
    scope: Option<&str>,
) -> std::result::Result<Vec<String>, String> {
    let creds = WorkBuddyCredentials::parse(raw_key);
    if creds.access_token.trim().is_empty() {
        return Err("WorkBuddy accessToken 为空，无法拉取在线模型目录".to_string());
    }
    let root = catalog_api_root(base_url, creds.realm.as_deref().or(creds.domain.as_deref()));
    let cn = is_cn_realm(&root);
    let domain = extract_host(creds.domain.as_deref())
        .or_else(|| extract_host(Some(&root)))
        .unwrap_or_else(|| {
            if cn {
                "www.workbuddy.cn".to_string()
            } else {
                "www.workbuddy.ai".to_string()
            }
        });
    let client = match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sc) => crate::outbound::http_client_for_account(sc),
        None => crate::outbound::http_client(),
    };

    let fetch_raw = |path: String, ua: &'static str, extra_headers: bool| {
        let url = format!("{root}{path}");
        let mut req = client
            .get(&url)
            .timeout(Duration::from_secs(20))
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("Accept", "application/json, text/plain, */*")
            .header("X-Product", "SaaS")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-Request-ID", Uuid::new_v4().simple().to_string())
            .header("X-Domain", domain.as_str())
            .header("User-Agent", ua);
        if let Some(ref uid) = creds.uid {
            req = req.header("X-User-Id", uid.as_str());
        }
        if let Some(eid) = creds
            .enterprise_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req = req
                .header("X-Enterprise-Id", eid)
                .header("X-Tenant-Id", eid);
        }
        if extra_headers {
            req = req.header("Connection", "close");
        }
        async move {
            let resp = req
                .send()
                .await
                .map_err(|e| format!("请求 {url} 失败：{e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return Err(format!("{url} 返回 HTTP {status}"));
            }
            serde_json::from_str::<Value>(&text)
                .map_err(|e| format!("{url} 响应 JSON 解析失败：{e}"))
        }
    };

    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    let merge_into = |merged: &mut Vec<String>, seen: &mut HashSet<String>, items: Vec<String>| {
        for m in items {
            if seen.insert(m.clone()) {
                merged.push(m);
            }
        }
    };

    let mut last_err = String::new();
    if cn {
        for path in [
            "/v3/config",
            "/v2/enterprises/personal/models",
            "/v2/models",
        ] {
            match fetch_raw(path.to_string(), CATALOG_CN_PRODUCT_UA, false).await {
                Ok(val) => {
                    let models = parse_config_models(&val);
                    if !models.is_empty() {
                        merge_into(&mut merged, &mut seen, models);
                        break;
                    }
                    last_err = format!("{path} 返回空模型列表");
                }
                Err(e) => last_err = e,
            }
        }
    } else {
        // 国际版：双通道读取 `/v3/config`（CLI 名册 + App 名册）并保序去重合并
        for ua in [CATALOG_GLOBAL_CLI_UA, CATALOG_GLOBAL_APP_UA] {
            match fetch_raw("/v3/config".to_string(), ua, true).await {
                Ok(val) => {
                    let models = parse_config_models(&val);
                    if !models.is_empty() {
                        merge_into(&mut merged, &mut seen, models);
                    } else {
                        last_err = "/v3/config 返回空模型列表".to_string();
                    }
                }
                Err(e) => last_err = e,
            }
        }
        if merged.is_empty() {
            match fetch_raw("/v2/models".to_string(), CATALOG_GLOBAL_CLI_UA, true).await {
                Ok(val) => {
                    let models = parse_config_models(&val);
                    if !models.is_empty() {
                        merge_into(&mut merged, &mut seen, models);
                    }
                }
                Err(e) => {
                    if last_err.is_empty() {
                        last_err = e;
                    }
                }
            }
        }
    }

    // 企业账号追加合并 `/console/enterprises/{eid}/config/models`（仅 tags 含 "chat"）
    if let Some(eid) = creds
        .enterprise_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let ent_path = format!("/console/enterprises/{}/config/models", percent_encode(eid));
        let ent_ua = if cn {
            CATALOG_CN_PRODUCT_UA
        } else {
            DESKTOP_UA_INTL
        };
        if let Ok(val) = fetch_raw(ent_path, ent_ua, !cn).await {
            let ent_models = parse_enterprise_config_models(&val);
            merge_into(&mut merged, &mut seen, ent_models);
        }
    }

    if !merged.is_empty() {
        Ok(merged)
    } else if !last_err.is_empty() {
        Err(last_err)
    } else {
        Err("WorkBuddy 未返回任何可用模型".to_string())
    }
}

/// 兼容旧配置包的已知废弃 / 免费受限模型别名映射。
pub fn rewrite_legacy_model(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.eq_ignore_ascii_case("hy3") || trimmed.eq_ignore_ascii_case("hy4-preview-f") {
        "hy4flash-free"
    } else {
        trimmed
    }
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 从 WorkBuddy JWT payload 解析 `exp`（Unix 秒）。
/// 优先信任 JWT 自身 `exp`，避免外部导出文件错误的 `expiresAt=0` 引发误刷新吊销。
pub fn jwt_exp_unix(raw_key: &str) -> Option<i64> {
    let (token, _) = parse_token_and_uid(raw_key);
    let v = decode_jwt_payload(&token)?;
    v.get("exp").and_then(Value::as_i64)
}

fn jwt_iat_unix(token: &str) -> Option<i64> {
    let v = decode_jwt_payload(token)?;
    v.get("iat").and_then(Value::as_i64)
}

/// 只读判断 WorkBuddy 访问令牌是否已过期（不触发刷新，防止上游吊销会话）。
/// - 含 JWT `exp` 时严格按 `now + skew_secs >= exp` 判定；
/// - `access_token` 为空但具备有效 `refresh_token` 时返回 `true`，以便请求期触发首刷；
/// - 非 JWT 令牌回退检查 `creds.expires_at`（`now + skew_secs >= exp`）。
pub fn is_token_expired(raw_key: &str, skew_secs: i64) -> bool {
    let creds = WorkBuddyCredentials::parse(raw_key);
    let now = now_unix_secs();
    if let Some(exp) = jwt_exp_unix(&creds.access_token) {
        return now.saturating_add(skew_secs) >= exp;
    }
    if creds.access_token.trim().is_empty() && creds.has_refresh_token() {
        return true;
    }
    if let Some(exp) = creds.expires_at {
        return now.saturating_add(skew_secs) >= exp;
    }
    false
}

/// 识别 WorkBuddy 专属业务错误码（11140 / 11158 / 11102 / 11128 / 14018 / 14003 / 6004 / 6020-6022 / 12153）：
/// - 仅当 HTTP 200 JSON 含非空 `choices` 数组（或合法 completion object）且无非零业务 `code` 时才判为正常成功，
///   严防 `{"code": 11140, "choices": null}` 绕过；
/// - `11140` 双语义精准区分：
///   - 文案含 `rate-limit` / `rate limit` / `too many` / `限流` → 软限流 `RateLimit`（仅冷却 60s，绝不 24h 误封）；
///   - 其余（如 `request illegal` / `restricted` / `封禁`）→ 账号风控受限 `Quota`（仅单号冷却 24h 并自动接力）；
/// - `11158`：免费号无权调用该 PRO 模型 → 仅 `(该号, 该模型)` 冷却 24 小时，不罚整个号；
/// - `11102`：模型已下架/不存在 → 标记 `ModelUnsupported`；
/// - `11128`：渠道/内容指纹/会话 ID 门控 → `BadRequest`（不惩罚账号）；
/// - `14018`：积分余额耗尽 → `Quota`；
/// - `14003` / `6004` / `6020` / `6021` / `6022`：模型繁忙、限流或容量排队 → `RateLimit`；
/// - `12153`：会话已失效 → `Auth (401)`。
pub fn classify_workbuddy_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let trimmed = body.trim();
    let mut parsed_json = if trimmed.starts_with('{') {
        serde_json::from_str::<Value>(trimmed).ok()
    } else {
        None
    };

    let extract_json_code = |v: &Value| -> Option<String> {
        for ptr in [
            "/code",
            "/error/code",
            "/errCode",
            "/error_code",
            "/data/code",
        ] {
            if let Some(c) = v.pointer(ptr) {
                if let Some(n) = c.as_i64() {
                    return Some(n.to_string());
                }
                if let Some(s) = c.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
            }
        }
        None
    };
    let is_clean_completion_obj = |v: &Value| -> bool {
        let code_clean = matches!(extract_json_code(v).as_deref(), None | Some("0"));
        if !code_clean {
            return false;
        }
        let has_non_empty_choices = v
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let is_chat_object = matches!(
            v.get("object").and_then(Value::as_str),
            Some("chat.completion" | "chat.completion.chunk")
        ) && v.get("choices").is_none_or(Value::is_array);
        has_non_empty_choices || is_chat_object
    };

    if status == 200 {
        if let Some(ref v) = parsed_json {
            if is_clean_completion_obj(v) {
                return None;
            }
        } else {
            let mut saw_sse_line = false;
            let mut saw_clean_completion = false;
            for line in trimmed.lines() {
                let lt = line.trim();
                if lt.starts_with("data:") || lt.starts_with("event:") || lt.starts_with(':') {
                    saw_sse_line = true;
                }
                let Some(rest) = lt.strip_prefix("data:") else {
                    continue;
                };
                let candidate = rest.trim();
                if candidate.starts_with('{') {
                    if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                        if let Some(code) = extract_json_code(&v) {
                            if code != "0" {
                                parsed_json = Some(v);
                                break;
                            }
                        }
                        if is_clean_completion_obj(&v) {
                            saw_clean_completion = true;
                        }
                    }
                }
            }
            if parsed_json.is_none() && (saw_clean_completion || saw_sse_line) {
                return None;
            }
        }
    }

    let json_code: Option<String> = parsed_json.as_ref().and_then(extract_json_code);

    let err_msg_lower = parsed_json
        .as_ref()
        .map(|v| {
            let mut parts = Vec::new();
            for ptr in [
                "/msg",
                "/message",
                "/error/message",
                "/error/msg",
                "/displayMsg",
                "/displayTips",
                "/data/msg",
            ] {
                if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
                    parts.push(s);
                }
            }
            if parts.is_empty() {
                body.to_ascii_lowercase()
            } else {
                parts.join(" ").to_ascii_lowercase()
            }
        })
        .unwrap_or_else(|| body.to_ascii_lowercase());

    let now_ms = now_unix_ms();
    let allow_raw_scan = status != 200;
    let has_code = |code: &str| {
        json_code.as_deref() == Some(code)
            || (allow_raw_scan
                && (body.contains(&format!("\"code\":{code}"))
                    || body.contains(&format!("\"code\": {code}"))
                    || body.contains(&format!("\"code\":\"{code}\""))
                    || body.contains(&format!("\"code\": \"{code}\""))
                    || body.contains(&format!("code={code}"))))
    };
    if has_code("11140") {
        let is_soft_rate_limit = err_msg_lower.contains("rate-limit")
            || err_msg_lower.contains("rate limit")
            || err_msg_lower.contains("too many")
            || err_msg_lower.contains("限流");
        if is_soft_rate_limit {
            return Some(
                UpstreamError::new(
                    UpstreamKind::RateLimit,
                    status.max(429),
                    format!(
                        "WorkBuddy 账号「{name}」触发 11140 上游模型限流，已软冷却 60s 并自动接力其他号"
                    ),
                )
                .with_reset_at_ms(now_ms + RATE_LIMIT_11140_COOLDOWN_SECS * 1000),
            );
        }
        return Some(
            UpstreamError::new(
                UpstreamKind::Quota,
                status.max(429),
                format!("WorkBuddy 账号「{name}」触发 11140 受限，已单号冷却 24h 并自动接力其他号"),
            )
            .with_reset_at_ms(now_ms + RESTRICTED_ACCOUNT_COOLDOWN_SECS * 1000),
        );
    }
    if has_code("11158") {
        return Some(
            UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                status.max(403),
                format!("WorkBuddy 账号「{name}」触发 11158（免费号无权使用该模型），已对该模型门控并自动切号"),
            )
            .with_reset_at_ms(now_ms + ENTITLEMENT_MODEL_COOLDOWN_SECS * 1000),
        );
    }
    if has_code("11102") {
        return Some(UpstreamError::new(
            UpstreamKind::ModelUnsupported,
            status.max(400),
            format!("WorkBuddy 账号「{name}」返回 11102：上游模型已下架或不存在"),
        ));
    }
    if has_code("11128") || has_code("11-128") {
        return Some(UpstreamError::new(
            UpstreamKind::BadRequest,
            status.max(400),
            format!("WorkBuddy 账号「{name}」返回 11128：会话 ID、渠道头或内容指纹校验未通过"),
        ));
    }
    if has_code("14018") {
        return Some(UpstreamError::new(
            UpstreamKind::Quota,
            status.max(402),
            format!("WorkBuddy 账号「{name}」返回 14018：账号积分额度已耗尽"),
        ));
    }
    if has_code("14003") {
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            status.max(429),
            format!("WorkBuddy 账号「{name}」返回 14003：上游模型当前繁忙"),
        ));
    }
    if has_code("6004") || has_code("6020") || has_code("6021") || has_code("6022") {
        let code_label = json_code.as_deref().unwrap_or("6004/602x");
        return Some(UpstreamError::new(
            UpstreamKind::RateLimit,
            status.max(429),
            format!("WorkBuddy 账号「{name}」返回 {code_label}：触发频率限制或容量排队"),
        ));
    }
    if has_code("12153") {
        return Some(UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("WorkBuddy 账号「{name}」返回 12153：登录会话已失效，请重新同步凭证"),
        ));
    }
    None
}

fn value_as_non_empty_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    None
}

/// WorkBuddy / CodeBuddy 完整结构化凭证（兼容裸 token、`token::uid`、扁平 JSON 与官方嵌套 `auth`/`account` 格式）。
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkBuddyCredentials {
    pub access_token: String,
    pub uid: Option<String>,
    pub refresh_token: Option<String>,
    pub device_id: Option<String>,
    pub realm: Option<String>,
    pub enterprise_id: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub client_surface: Option<String>,
    /// 过期时间戳（Unix 秒）；JWT `exp` 永远具有最高优先级。
    pub expires_at: Option<i64>,
}

impl fmt::Debug for WorkBuddyCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkBuddyCredentials")
            .field(
                "access_token",
                if self.access_token.is_empty() {
                    &"<empty>"
                } else {
                    &"[REDACTED]"
                },
            )
            .field("uid", &self.uid)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("device_id", &self.device_id)
            .field("realm", &self.realm)
            .field("enterprise_id", &self.enterprise_id)
            .field("domain", &self.domain)
            .field("client_surface", &self.client_surface)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

fn parse_expiry_unix_secs(v: &Value) -> Option<i64> {
    let raw = match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if raw <= 0 {
        return None;
    }
    if raw > 10_000_000_000 {
        Some(raw / 1000)
    } else {
        Some(raw)
    }
}

impl WorkBuddyCredentials {
    /// 解析 WorkBuddy 凭证（支持 JSON、嵌套 `auth`/`account`、`token::uid`、裸 JWT），
    /// JWT `exp` 始终优先覆盖 JSON `expiresAt`。
    pub fn parse(raw_key: &str) -> Self {
        let (access_token, uid) = parse_token_and_uid(raw_key);
        let trimmed = raw_key.trim();
        let mut refresh_token = None;
        let mut device_id = None;
        let mut realm = None;
        let mut enterprise_id = None;
        let mut domain = None;
        let mut client_surface = None;
        let mut json_expires_at = None;

        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                let obj = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
                let auth_obj = obj
                    .get("auth")
                    .or_else(|| v.get("auth"))
                    .filter(|a| a.is_object());
                let acct_obj = obj
                    .get("account")
                    .or_else(|| v.get("account"))
                    .filter(|a| a.is_object());

                let pick = |keys: &[&str]| -> Option<String> {
                    for &k in keys {
                        for container in [Some(obj), auth_obj, acct_obj, Some(&v)] {
                            if let Some(val) = container.and_then(|c| c.get(k)) {
                                if let Some(s) = value_as_non_empty_string(val) {
                                    return Some(s);
                                }
                            }
                        }
                    }
                    None
                };

                refresh_token = pick(&["refreshToken", "refresh_token"]);
                device_id = pick(&["deviceId", "device_id"]);
                realm = pick(&["realm", "region"]);
                domain = pick(&["domain", "authDomain", "loginDomain", "externalDomain"]);

                client_surface = pick(&[
                    "clientSurface",
                    "client_surface",
                    "surface",
                    "exitSurface",
                    "exit_surface",
                ])
                .map(|s| WorkBuddyClientSurface::parse(&s).as_str().to_string())
                .or_else(|| {
                    pick(&["platform"])
                        .and_then(|p| WorkBuddyClientSurface::parse_explicit(&p))
                        .map(|s| s.as_str().to_string())
                });

                enterprise_id = pick(&[
                    "enterpriseId",
                    "enterprise_id",
                    "orgId",
                    "org_id",
                    "corpId",
                    "corp_id",
                ])
                .or_else(|| {
                    for sub_key in ["enterprise", "account", "user", "org"] {
                        if let Some(sub) = obj.get(sub_key).or_else(|| v.get(sub_key)) {
                            for k in [
                                "enterpriseId",
                                "enterprise_id",
                                "orgId",
                                "org_id",
                                "corpId",
                                "corp_id",
                                "id",
                            ] {
                                if sub_key != "enterprise" && sub_key != "org" && k == "id" {
                                    continue;
                                }
                                if let Some(val) = sub.get(k) {
                                    if let Some(s) = value_as_non_empty_string(val) {
                                        return Some(s);
                                    }
                                }
                            }
                        }
                    }
                    None
                });

                for k in ["expiresAt", "expires_at", "expiredAt", "expired_at"] {
                    for container in [Some(obj), auth_obj, Some(&v)] {
                        if let Some(ts) = container
                            .and_then(|c| c.get(k))
                            .and_then(parse_expiry_unix_secs)
                        {
                            json_expires_at = Some(ts);
                            break;
                        }
                    }
                    if json_expires_at.is_some() {
                        break;
                    }
                }
            }
        }

        // JWT 自身 exp 始终具有最高优先级，避免外部导出文件错误的 expiresAt 引发误刷新吊销。
        let expires_at = jwt_exp_unix(&access_token).or(json_expires_at);

        Self {
            access_token,
            uid,
            refresh_token,
            device_id,
            realm,
            enterprise_id,
            domain,
            client_surface,
            expires_at,
        }
    }

    pub fn effective_surface(&self) -> WorkBuddyClientSurface {
        self.client_surface
            .as_deref()
            .map(WorkBuddyClientSurface::parse)
            .unwrap_or(WorkBuddyClientSurface::CodeBuddyCli)
    }

    pub fn has_refresh_token(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn to_stored_json(&self) -> String {
        let mut obj = Map::new();
        obj.insert(
            "accessToken".into(),
            Value::String(self.access_token.clone()),
        );
        if let Some(ref rt) = self.refresh_token {
            obj.insert("refreshToken".into(), Value::String(rt.clone()));
        }
        if let Some(ref u) = self.uid {
            obj.insert("uid".into(), Value::String(u.clone()));
        }
        if let Some(ref d) = self.device_id {
            obj.insert("deviceId".into(), Value::String(d.clone()));
        }
        if let Some(ref r) = self.realm {
            obj.insert("realm".into(), Value::String(r.clone()));
        }
        if let Some(ref ent) = self.enterprise_id {
            obj.insert("enterpriseId".into(), Value::String(ent.clone()));
        }
        if let Some(ref dom) = self.domain {
            if !dom.trim().is_empty() {
                obj.insert("domain".into(), Value::String(dom.trim().to_string()));
            }
        }
        if let Some(ref surf) = self.client_surface {
            if !surf.trim().is_empty() {
                obj.insert(
                    "clientSurface".into(),
                    Value::String(WorkBuddyClientSurface::parse(surf).as_str().to_string()),
                );
            }
        }
        if let Some(exp) = jwt_exp_unix(&self.access_token).or(self.expires_at) {
            obj.insert("expiresAt".into(), json!(exp));
        }
        Value::Object(obj).to_string()
    }
}

fn is_due_for_refresh(creds: &WorkBuddyCredentials, margin_secs: i64, now: i64) -> bool {
    if !creds.has_refresh_token() {
        return false;
    }
    let clamped_margin = margin_secs.clamp(0, MAX_REFRESH_MARGIN_SECS);
    // 严格防封原则：仅当真实 JWT exp（或明确过期时间）进入 <= now + margin_secs 窗口时才允许刷新；
    // 绝不对仍然有效且未临期的令牌触发刷新，防止上游吊销会话。
    if let Some(jwt_exp) = jwt_exp_unix(&creds.access_token) {
        return jwt_exp <= now.saturating_add(clamped_margin);
    }
    if creds.access_token.trim().is_empty() {
        return true;
    }
    creds
        .expires_at
        .is_some_and(|exp| exp <= now.saturating_add(clamped_margin))
}

#[allow(dead_code)]
pub(crate) fn build_refresh_headers(
    effective_root: &str,
    raw_key: &str,
    creds: &WorkBuddyCredentials,
    refresh_token: &str,
) -> Vec<(String, String)> {
    build_refresh_headers_for_scope(effective_root, raw_key, creds, refresh_token, None)
}

/// 组装官方刷新请求头（后台/CLI 框架头 + `X-Auth-Refresh-Source: plugin` + `X-Refresh-Token` + `X-Domain`，
/// 绝不混入对话专属的 `X-Agent-Intent` / `X-Conversation-ID` / `X-Stainless-*`）。
pub(crate) fn build_refresh_headers_for_scope(
    effective_root: &str,
    _raw_key: &str,
    creds: &WorkBuddyCredentials,
    refresh_token: &str,
    scope_key: Option<&str>,
) -> Vec<(String, String)> {
    let origin = strip_api_path_to_origin(effective_root);
    let cn = is_cn_realm(&origin);
    let is_intl = !cn;
    let surface = creds.effective_surface();
    let domain = extract_host(creds.domain.as_deref())
        .or_else(|| extract_host(Some(&origin)))
        .unwrap_or_else(|| {
            if cn {
                "www.workbuddy.cn".to_string()
            } else {
                "www.workbuddy.ai".to_string()
            }
        });

    let mut headers = vec![
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        ("X-Product".into(), "SaaS".into()),
        ("X-Request-ID".into(), Uuid::new_v4().simple().to_string()),
        (
            "User-Agent".into(),
            surface.daemon_user_agent(is_intl).into(),
        ),
        ("X-Domain".into(), domain),
        ("X-Refresh-Token".into(), refresh_token.trim().to_string()),
        ("X-Auth-Refresh-Source".into(), "plugin".into()),
    ];
    if !creds.access_token.trim().is_empty() {
        headers.push((
            "Authorization".into(),
            format!("Bearer {}", creds.access_token.trim()),
        ));
    }
    if let Some(ref u) = creds.uid {
        if !u.trim().is_empty() {
            headers.push(("X-User-Id".into(), u.trim().to_string()));
        }
    }
    if let Some(eid) = creds
        .enterprise_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        headers.push(("X-Enterprise-Id".into(), eid.to_string()));
        headers.push(("X-Tenant-Id".into(), eid.to_string()));
    }
    if surface == WorkBuddyClientSurface::WorkBuddyDesktop {
        let ver = if cn {
            DESKTOP_VERSION_CN
        } else {
            DESKTOP_VERSION_INTL
        };
        let prod = if cn { "WorkBuddy" } else { "workbuddy-ai" };
        headers.push(("X-Client-Version".into(), ver.into()));
        headers.push(("X-Client-Platform".into(), "macos".into()));
        headers.push(("X-Client-Product".into(), prod.into()));
    }
    let effective_dev = scope_key
        .and_then(crate::outbound::pinned_machine_id_for_scope)
        .or_else(|| {
            creds
                .device_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    if let Some(dev) = effective_dev {
        headers.push(("X-Device-Id".into(), dev));
    }
    headers
}

async fn execute_single_refresh(
    provider_id: &str,
    latest_raw: &str,
    creds: WorkBuddyCredentials,
    rt: String,
    base_url: &str,
    secrets: &dyn SecretStore,
) -> Result<String> {
    let origin = catalog_api_root(base_url, creds.realm.as_deref().or(creds.domain.as_deref()));
    let refresh_url = format!("{origin}/v2/plugin/auth/token/refresh");
    let scope = format!("workbuddy:{provider_id}");

    let client = crate::outbound::http_client_for_account(&scope);
    let mut req = client
        .post(&refresh_url)
        .timeout(Duration::from_secs(20))
        .header("Content-Type", "application/json");
    for (k, v) in build_refresh_headers_for_scope(&origin, latest_raw, &creds, &rt, Some(&scope)) {
        req = req.header(k, v);
    }

    let resp = req
        .body("{}")
        .send()
        .await
        .map_err(|e| AppError::network(format!("WorkBuddy 刷新令牌网络失败：{e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let parsed_val = serde_json::from_str::<Value>(&text).ok();
    let biz_code = parsed_val
        .as_ref()
        .and_then(|v| {
            v.get("code")
                .or_else(|| v.pointer("/error/code"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);
    let biz_msg = parsed_val
        .as_ref()
        .and_then(|v| {
            v.get("msg")
                .or_else(|| v.get("message"))
                .or_else(|| v.pointer("/error/message"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .trim()
        .to_string();

    if biz_code == 12153 {
        let detail = if biz_msg.is_empty() {
            "登录会话已失效，请重新登录".to_string()
        } else {
            biz_msg
        };
        return Err(AppError::unauthorized(format!(
            "WorkBuddy 刷新令牌失败（code=12153）：{detail}"
        )));
    }

    if !(200..300).contains(&status) {
        return Err(if biz_code != 0 || !biz_msg.is_empty() {
            AppError::upstream(format!(
                "WorkBuddy 刷新令牌被拒（HTTP {status}, code={biz_code}）：{biz_msg}"
            ))
        } else {
            AppError::upstream(format!("WorkBuddy 刷新令牌被拒（HTTP {status}）"))
        });
    }

    let v = parsed_val.ok_or_else(|| AppError::upstream("WorkBuddy 刷新响应 JSON 解析失败"))?;
    if biz_code != 0 {
        return Err(AppError::upstream(format!(
            "WorkBuddy 刷新令牌返回业务错误（code={biz_code}）：{biz_msg}"
        )));
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);

    let new_access = data
        .get("accessToken")
        .or_else(|| data.get("access_token"))
        .or_else(|| data.get("token"))
        .or_else(|| v.get("accessToken"))
        .or_else(|| v.get("access_token"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            if !biz_msg.is_empty() {
                AppError::upstream(format!(
                    "WorkBuddy 刷新响应缺少 accessToken（code={biz_code}, msg={biz_msg}）"
                ))
            } else {
                AppError::upstream("WorkBuddy 刷新响应缺少 accessToken")
            }
        })?;

    let new_refresh = data
        .get("refreshToken")
        .or_else(|| data.get("refresh_token"))
        .or_else(|| v.get("refreshToken"))
        .or_else(|| v.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(Some(rt));

    let new_uid = data
        .get("uid")
        .or_else(|| data.get("userId"))
        .or_else(|| data.get("user_id"))
        .or_else(|| v.get("uid"))
        .or_else(|| v.get("userId"))
        .or_else(|| v.get("user_id"))
        .and_then(value_as_non_empty_string)
        .or_else(|| extract_jwt_uid(&new_access))
        .or(creds.uid);

    let new_domain = data
        .get("domain")
        .or_else(|| v.get("domain"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(creds.domain);

    let resp_exp = data
        .get("expiresAt")
        .or_else(|| data.get("expires_at"))
        .and_then(parse_expiry_unix_secs)
        .or_else(|| {
            data.get("expiresIn")
                .or_else(|| data.get("expires_in"))
                .and_then(Value::as_i64)
                .filter(|&s| s > 0)
                .map(|s| now_unix_secs().saturating_add(s))
        });

    let updated = WorkBuddyCredentials {
        expires_at: jwt_exp_unix(&new_access).or(resp_exp),
        access_token: new_access,
        uid: new_uid,
        refresh_token: new_refresh,
        device_id: creds.device_id,
        realm: creds.realm,
        enterprise_id: creds.enterprise_id,
        domain: new_domain,
        client_surface: creds.client_surface,
    };

    let persisted = updated.to_stored_json();
    super::persist_provider_secret(secrets, provider_id, &persisted)?;
    Ok(persisted)
}

/// 在严格满足临期条件（`jwt_exp_unix <= now + margin_secs`，且上限严格钳制至 `<= 180s`）且存在
/// `refreshToken` 时，通过账号级隔离代理执行单飞刷新并原子写回 SQLite；未到期返回 `Ok(None)`，失败绝不破坏原凭证。
pub async fn refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<Option<String>> {
    let clamped_margin = margin_secs.clamp(0, MAX_REFRESH_MARGIN_SECS);
    let initial = WorkBuddyCredentials::parse(raw_key);
    let now = now_unix_secs();
    if !is_due_for_refresh(&initial, clamped_margin, now) {
        return Ok(None);
    }

    let lock = async_lock_for("workbuddy", provider_id);
    let _guard = lock.lock().await;

    // 拿到单飞锁后重新从密文库读取最新凭证并二次校验，防止并发重复刷新。
    let latest_raw = secrets
        .get(&aetherhub_store::keys::key_provider_secret(provider_id))
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .unwrap_or_else(|| raw_key.to_string());
    let creds = WorkBuddyCredentials::parse(&latest_raw);
    let now2 = now_unix_secs();
    if !is_due_for_refresh(&creds, clamped_margin, now2) {
        if latest_raw.trim() != raw_key.trim() && !creds.access_token.trim().is_empty() {
            return Ok(Some(latest_raw));
        }
        return Ok(None);
    }
    let Some(rt) = creds.refresh_token.clone().filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };

    let persisted =
        execute_single_refresh(provider_id, &latest_raw, creds, rt, base_url, secrets).await?;
    Ok(Some(persisted))
}

/// 对话撞 401 后的按需单飞强制刷新：
/// - 获取账号级单飞锁后检查密文库是否已被并发请求换新（换新则直接复用，绝不二次刷新）；
/// - 发送唯一一次刷新请求（发出后绝不重试），遇到 `12153` 返回 `AppError::unauthorized`。
pub async fn force_refresh_after_401(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
) -> Result<String> {
    let failed_creds = WorkBuddyCredentials::parse(raw_key);
    let lock = async_lock_for("workbuddy", provider_id);
    let _guard = lock.lock().await;

    let latest_raw = secrets
        .get(&aetherhub_store::keys::key_provider_secret(provider_id))
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .unwrap_or_else(|| raw_key.to_string());
    let creds = WorkBuddyCredentials::parse(&latest_raw);

    if !creds.access_token.trim().is_empty()
        && creds.access_token != failed_creds.access_token
        && !is_token_expired(&latest_raw, 30)
    {
        return Ok(latest_raw);
    }

    let Some(rt) = creds.refresh_token.clone().filter(|s| !s.trim().is_empty()) else {
        return Err(AppError::unauthorized(
            "WorkBuddy 401 后无法刷新：账号缺少 refreshToken，请重新登录",
        ));
    };

    execute_single_refresh(provider_id, &latest_raw, creds, rt, base_url, secrets).await
}

// ---------- 官方 3 步 WorkBuddy / CodeBuddy OAuth 登录 API ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkBuddyOAuthStart {
    pub state: String,
    pub auth_url: String,
    pub base_url: String,
    pub realm: String,
    pub client_surface: String,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum WorkBuddyOAuthPoll {
    Pending,
    Completed {
        credentials: WorkBuddyCredentials,
        display_name: Option<String>,
        base_url: String,
    },
}

fn oauth_http_client(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let norm = crate::outbound::normalize_proxy_url(Some(raw_proxy))
            .map_err(AppError::invalid)?
            .unwrap_or_else(|| raw_proxy.to_string());
        let mut proxy = reqwest::Proxy::all(&norm)
            .map_err(|e| AppError::invalid(format!("代理地址不合法：{e}")))?;
        if let Some(no_proxy) = reqwest::NoProxy::from_string(crate::outbound::BYPASS_LOCAL) {
            proxy = proxy.no_proxy(Some(no_proxy));
        }
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .no_proxy()
            .proxy(proxy)
            .build()
            .map_err(|e| AppError::internal(format!("构造 OAuth HTTP 客户端失败：{e}")))
    } else {
        Ok(crate::outbound::http_client())
    }
}

fn license_error_message(code: i64, msg: &str) -> Option<String> {
    let suffix = if msg.trim().is_empty() {
        String::new()
    } else {
        format!("：{}", msg.trim())
    };
    match code {
        12005 => Some(format!(
            "WorkBuddy / CodeBuddy 授权席位已满（code=12005）{suffix}"
        )),
        11212 => Some(format!(
            "WorkBuddy / CodeBuddy 授权已过期（code=11212）{suffix}"
        )),
        11216 => Some(format!(
            "WorkBuddy / CodeBuddy 试用已过期（code=11216）{suffix}"
        )),
        _ => None,
    }
}

fn append_version_param(auth_url: &str, version: &str) -> String {
    let (before_frag, frag) = match auth_url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (auth_url, None),
    };
    let has_version = before_frag
        .split_once('?')
        .map(|(_, q)| {
            q.split('&')
                .any(|kv| kv.split_once('=').is_some_and(|(k, _)| k == "version"))
        })
        .unwrap_or(false);
    if has_version {
        return auth_url.to_string();
    }
    let sep = if before_frag.contains('?') { '&' } else { '?' };
    let mut out = format!("{before_frag}{sep}version={}", percent_encode(version));
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn make_trace_headers(is_cn: bool) -> Vec<(String, String)> {
    let trace_id = Uuid::new_v4().simple().to_string();
    let span_id = Uuid::new_v4().simple().to_string()[..16].to_string();
    let mut hdrs = vec![("traceparent".into(), format!("00-{trace_id}-{span_id}-01"))];
    if is_cn {
        hdrs.push(("X-Trace-ID".into(), trace_id.clone()));
        hdrs.push(("b3".into(), format!("{trace_id}-{span_id}-1")));
        hdrs.push(("X-B3-TraceId".into(), trace_id));
        hdrs.push(("X-B3-SpanId".into(), span_id));
        hdrs.push(("X-B3-Sampled".into(), "1".into()));
    }
    hdrs
}

/// 第 1 步：发起 WorkBuddy / CodeBuddy OAuth 登录，获取服务端签发的 `state` 与授权页 `authUrl`。
pub async fn start_oauth_login(
    realm: &str,
    client_surface: Option<&str>,
    proxy_url: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<WorkBuddyOAuthStart> {
    let surface = WorkBuddyClientSurface::parse(client_surface.unwrap_or("codebuddy-cli"));
    let is_intl = is_intl_realm_hint(Some(realm));
    let normalized_realm = if is_intl { "global" } else { "cn" };
    let platform = surface.oauth_platform(is_intl);
    let ua = surface.daemon_user_agent(is_intl);
    let version = if is_intl {
        DESKTOP_VERSION_INTL
    } else {
        DESKTOP_VERSION_CN
    };

    let candidates: Vec<String> = if let Some(ov) =
        base_url_override.map(str::trim).filter(|s| !s.is_empty())
    {
        vec![strip_api_path_to_origin(ov)]
    } else if is_intl {
        match surface {
            WorkBuddyClientSurface::WorkBuddyDesktop => vec!["https://www.workbuddy.ai".into()],
            WorkBuddyClientSurface::CodeBuddyCli | WorkBuddyClientSurface::CodeBuddyIde => {
                vec!["https://www.codebuddy.ai".into()]
            }
        }
    } else {
        match surface {
            WorkBuddyClientSurface::WorkBuddyDesktop => vec!["https://www.workbuddy.cn".into()],
            WorkBuddyClientSurface::CodeBuddyCli | WorkBuddyClientSurface::CodeBuddyIde => vec![
                "https://www.codebuddy.cn".into(),
                "https://copilot.tencent.com".into(),
            ],
        }
    };

    let client = oauth_http_client(proxy_url)?;
    let mut last_err: Option<AppError> = None;

    for base in candidates {
        let host = extract_host(Some(&base)).unwrap_or_else(|| "www.workbuddy.cn".into());
        let url = format!(
            "{base}/v2/plugin/auth/state?platform={}",
            percent_encode(platform)
        );
        let mut req = client
            .post(&url)
            .timeout(Duration::from_secs(12))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/plain, */*")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-Product", "SaaS")
            .header("X-Domain", host.as_str())
            .header("X-Custom-Channel-Id", "unknown")
            .header("X-No-Authorization", "true")
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true")
            .header("X-Request-ID", Uuid::new_v4().simple().to_string())
            .header("User-Agent", ua);
        for (k, v) in make_trace_headers(!is_intl) {
            req = req.header(k, v);
        }

        let resp = match req.body("{}").send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(AppError::network(format!(
                    "发起 WorkBuddy OAuth 授权失败（{base}）：{e}"
                )));
                continue;
            }
        };
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<Value>(&text).ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code").and_then(Value::as_i64))
            .unwrap_or(0);
        let msg = parsed
            .as_ref()
            .and_then(|v| {
                v.get("msg")
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .to_string();

        if let Some(lic_msg) = license_error_message(code, &msg) {
            return Err(AppError::upstream(lic_msg));
        }

        if !(200..300).contains(&status) {
            let err = AppError::upstream(format!(
                "发起 WorkBuddy OAuth 授权被拒（HTTP {status}, code={code}）：{msg}"
            ));
            if status >= 500 || status == 408 {
                last_err = Some(err);
                continue;
            }
            return Err(err);
        }

        let Some(v) = parsed else {
            last_err = Some(AppError::upstream(
                "WorkBuddy auth/state 响应 JSON 解析失败",
            ));
            continue;
        };
        if code != 0 {
            return Err(AppError::upstream(format!(
                "发起 WorkBuddy OAuth 授权失败（code={code}）：{msg}"
            )));
        }
        let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
        let state = data
            .get("state")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(state) = state else {
            last_err = Some(AppError::upstream("WorkBuddy auth/state 响应缺少 state"));
            continue;
        };
        let raw_auth_url = data
            .get("authUrl")
            .or_else(|| data.get("auth_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{base}/login?state={}", percent_encode(&state)));
        let auth_url = append_version_param(&raw_auth_url, version);

        return Ok(WorkBuddyOAuthStart {
            state,
            auth_url,
            base_url: base,
            realm: normalized_realm.to_string(),
            client_surface: surface.as_str().to_string(),
        });
    }

    Err(last_err.unwrap_or_else(|| AppError::upstream("无法连接 WorkBuddy OAuth 授权端点")))
}

/// 第 2–3 步：轮询 OAuth 令牌（`11217` 返回 `Pending`）→ 拉取账号档案（`12151` 自动重试 3 次）
/// → 国际版静默尝试注册激活 → 返回结构化 `WorkBuddyCredentials`。
pub async fn poll_oauth_login(
    state: &str,
    realm: &str,
    client_surface: Option<&str>,
    base_url: &str,
    proxy_url: Option<&str>,
) -> Result<WorkBuddyOAuthPoll> {
    let state = state.trim();
    if state.is_empty() {
        return Err(AppError::invalid("OAuth state 不能为空"));
    }
    let surface = WorkBuddyClientSurface::parse(client_surface.unwrap_or("codebuddy-cli"));
    let is_intl = is_intl_realm_hint(Some(realm))
        || (realm.trim().is_empty() && is_intl_realm_hint(Some(base_url)))
        || base_url.to_ascii_lowercase().contains("workbuddy.ai")
        || base_url.to_ascii_lowercase().contains("codebuddy.ai");
    let normalized_realm = if is_intl { "global" } else { "cn" };
    let ua = surface.daemon_user_agent(is_intl);

    let base = if !base_url.trim().is_empty() {
        strip_api_path_to_origin(base_url)
    } else if is_intl {
        match surface {
            WorkBuddyClientSurface::WorkBuddyDesktop => "https://www.workbuddy.ai".into(),
            WorkBuddyClientSurface::CodeBuddyCli | WorkBuddyClientSurface::CodeBuddyIde => {
                "https://www.codebuddy.ai".into()
            }
        }
    } else {
        match surface {
            WorkBuddyClientSurface::WorkBuddyDesktop => "https://www.workbuddy.cn".into(),
            WorkBuddyClientSurface::CodeBuddyCli | WorkBuddyClientSurface::CodeBuddyIde => {
                "https://www.codebuddy.cn".into()
            }
        }
    };

    let client = oauth_http_client(proxy_url)?;
    let encoded_state = percent_encode(state);
    let token_url = format!("{base}/v2/plugin/auth/token?state={encoded_state}");

    // 官方客户端在 auth/token 轮询时严禁发送 X-Domain 头！
    let mut tok_req = client
        .get(&token_url)
        .timeout(Duration::from_secs(12))
        .header("Accept", "application/json, text/plain, */*")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("X-Product", "SaaS")
        .header("X-Request-ID", Uuid::new_v4().simple().to_string())
        .header("X-No-Authorization", "true")
        .header("X-No-User-Id", "true")
        .header("X-No-Enterprise-Id", "true")
        .header("X-No-Department-Info", "true")
        .header("User-Agent", ua);
    for (k, v) in make_trace_headers(!is_intl) {
        tok_req = tok_req.header(k, v);
    }

    let tok_resp = tok_req
        .send()
        .await
        .map_err(|e| AppError::network(format!("轮询 WorkBuddy OAuth 令牌失败：{e}")))?;
    let tok_status = tok_resp.status().as_u16();
    let tok_text = tok_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&tok_status) {
        return Err(AppError::upstream(format!(
            "轮询 WorkBuddy OAuth 令牌返回 HTTP {tok_status}"
        )));
    }
    let tok_json: Value = serde_json::from_str(&tok_text)
        .map_err(|e| AppError::upstream(format!("WorkBuddy auth/token 响应 JSON 解析失败：{e}")))?;
    let code = tok_json.get("code").and_then(Value::as_i64).unwrap_or(0);
    let msg = tok_json
        .get("msg")
        .or_else(|| tok_json.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");

    if code == 11217 {
        return Ok(WorkBuddyOAuthPoll::Pending);
    }
    if code != 0 {
        if msg.to_ascii_lowercase().contains("pending")
            || msg.to_ascii_lowercase().contains("waiting")
        {
            return Ok(WorkBuddyOAuthPoll::Pending);
        }
        return Err(AppError::upstream(format!(
            "WorkBuddy OAuth 轮询失败（code={code}）：{msg}"
        )));
    }

    let data = tok_json
        .get("data")
        .filter(|d| d.is_object())
        .unwrap_or(&tok_json);
    let access_token = data
        .get("accessToken")
        .or_else(|| data.get("access_token"))
        .and_then(Value::as_str)
        .map(strip_bearer)
        .unwrap_or_default();
    if access_token.is_empty() {
        return Ok(WorkBuddyOAuthPoll::Pending);
    }
    let refresh_token = data
        .get("refreshToken")
        .or_else(|| data.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let resp_domain = data
        .get("domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let computed_exp = data
        .get("expiresAt")
        .or_else(|| data.get("expires_at"))
        .and_then(parse_expiry_unix_secs)
        .or_else(|| {
            data.get("expiresIn")
                .or_else(|| data.get("expires_in"))
                .and_then(Value::as_i64)
                .filter(|&s| s > 0)
                .map(|s| {
                    let secs = if s > 100_000_000_000 { s / 1000 } else { s };
                    now_unix_secs().saturating_add(secs)
                })
        });

    // 第 3 步：拉取账号资料（CN: /v2/plugin/account，Global: /v2/plugin/login/account?state=...）
    let account_url = if is_intl {
        format!("{base}/v2/plugin/login/account?state={encoded_state}")
    } else {
        format!("{base}/v2/plugin/account")
    };
    let domain_header = resp_domain
        .clone()
        .or_else(|| extract_host(Some(&base)))
        .unwrap_or_else(|| {
            if is_intl {
                "www.workbuddy.ai".into()
            } else {
                "www.workbuddy.cn".into()
            }
        });

    let mut uid: Option<String> = None;
    let mut enterprise_id: Option<String> = None;
    let mut display_name: Option<String> = None;

    for attempt in 0..=3 {
        let mut acct_req = client
            .get(&account_url)
            .timeout(Duration::from_secs(10))
            .header("Accept", "application/json, text/plain, */*")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-Product", "SaaS")
            .header("X-Request-ID", Uuid::new_v4().simple().to_string())
            .header("Authorization", format!("Bearer {access_token}"))
            .header("X-Domain", domain_header.as_str())
            .header("User-Agent", ua);
        if is_intl {
            acct_req = acct_req
                .header("X-No-User-Id", "true")
                .header("X-No-Enterprise-Id", "true")
                .header("X-No-Department-Info", "true");
        }
        for (k, v) in make_trace_headers(!is_intl) {
            acct_req = acct_req.header(k, v);
        }

        if let Ok(resp) = acct_req.send().await {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    let acct_code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
                    if acct_code == 12151 && attempt < 3 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    if acct_code == 0 {
                        let acct_data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
                        uid = acct_data
                            .get("uid")
                            .or_else(|| acct_data.get("userId"))
                            .or_else(|| acct_data.get("user_id"))
                            .or_else(|| acct_data.get("uin"))
                            .and_then(value_as_non_empty_string);
                        enterprise_id = acct_data
                            .get("enterpriseId")
                            .or_else(|| acct_data.get("enterprise_id"))
                            .and_then(value_as_non_empty_string);
                        display_name = acct_data
                            .get("nickname")
                            .or_else(|| acct_data.get("displayName"))
                            .or_else(|| acct_data.get("name"))
                            .or_else(|| acct_data.get("username"))
                            .or_else(|| acct_data.get("email"))
                            .and_then(value_as_non_empty_string);
                    }
                }
            }
        }
        break;
    }

    // 档案为空时兜底从 JWT payload 提取 uid / nickname / preferred_username / uin
    if let Some(jwt_v) = decode_jwt_payload(&access_token) {
        if uid.is_none() {
            for k in ["uid", "user_id", "userId", "sub", "uin"] {
                if let Some(s) = jwt_v.get(k).and_then(value_as_non_empty_string) {
                    uid = Some(s);
                    break;
                }
            }
        }
        if display_name.is_none() {
            for k in ["nickname", "preferred_username", "name", "email", "uin"] {
                if let Some(s) = jwt_v.get(k).and_then(value_as_non_empty_string) {
                    display_name = Some(s);
                    break;
                }
            }
        }
    }

    // 国际版静默尝试注册激活（非致命，已激活或瞬态错误均忽略）
    if is_intl {
        if let Some(ref u) = uid {
            if !u.trim().is_empty() {
                let reg_url = format!(
                    "{base}/auth/realms/copilot/overseas/user/register?userId={}",
                    percent_encode(u.trim())
                );
                let _ = client
                    .get(&reg_url)
                    .timeout(Duration::from_secs(5))
                    .header("Accept", "application/json, text/plain, */*")
                    .header("Authorization", format!("Bearer {access_token}"))
                    .header("X-User-Id", u.trim())
                    .header("Origin", base.as_str())
                    .header("Referer", format!("{base}/"))
                    .send()
                    .await;
            }
        }
    }

    let expires_at = jwt_exp_unix(&access_token).or(computed_exp);
    let credentials = WorkBuddyCredentials {
        access_token,
        uid,
        refresh_token,
        device_id: None,
        realm: Some(normalized_realm.to_string()),
        enterprise_id,
        domain: resp_domain.or_else(|| extract_host(Some(&base))),
        client_surface: Some(surface.as_str().to_string()),
        expires_at,
    };

    Ok(WorkBuddyOAuthPoll::Completed {
        credentials,
        display_name,
        base_url: base,
    })
}

// ---------- `$wbEncrypted:1` AES-256-GCM 透明解密 ----------

fn derive_wb_at_rest_key(secret: &str) -> ([u8; 32], String) {
    let key_digest = Sha256::digest(secret.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&key_digest);
    let id_digest = Sha256::digest(key);
    let mut key_id = String::with_capacity(16);
    for b in &id_digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(key_id, "{b:02x}");
    }
    (key, key_id)
}

fn build_wb_field_aad(key_id: &str, suite: u32) -> Vec<u8> {
    fn push_lp(buf: &mut Vec<u8>, s: &str) {
        let bytes = s.as_bytes();
        buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut aad = Vec::with_capacity(64 + key_id.len());
    aad.extend_from_slice(b"WB-AAD\0");
    aad.push(0x01);
    push_lp(&mut aad, "WBEV1");
    push_lp(&mut aad, "sym-v1");
    aad.extend_from_slice(&suite.to_be_bytes());
    push_lp(&mut aad, key_id);
    aad.push(0x02);
    aad.push(0x00);
    aad.push(0x00);
    aad
}

fn probe_dynamic_wb_at_rest_key() -> Option<([u8; 32], String)> {
    static CACHED: OnceLock<Option<([u8; 32], String)>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            #[cfg_attr(
                not(any(target_os = "macos", target_os = "windows")),
                allow(unused_mut)
            )]
            let mut candidates: Vec<PathBuf> = Vec::new();
            #[cfg(target_os = "macos")]
            {
                candidates.push(PathBuf::from(
                    "/Applications/WorkBuddy.app/Contents/MacOS/Electron",
                ));
                if let Some(home) = user_home_dir() {
                    candidates.push(
                        home.join("Applications")
                            .join("WorkBuddy.app")
                            .join("Contents")
                            .join("MacOS")
                            .join("Electron"),
                    );
                }
            }
            #[cfg(target_os = "windows")]
            {
                if let Some(local_app) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                    candidates.push(local_app.join("Programs").join("WorkBuddy").join("WorkBuddy.exe"));
                }
            }

            let script = "const b=process._linkedBinding('electron_browser_workbuddy_storage');process.stdout.write(String(b.loggerGet()));";
            for bin in candidates {
                if !bin.is_file() {
                    continue;
                }
                let Ok(mut child) = std::process::Command::new(&bin)
                    .env("ELECTRON_RUN_AS_NODE", "1")
                    .arg("-e")
                    .arg(script)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                else {
                    continue;
                };
                let deadline = Instant::now() + Duration::from_secs(2);
                let finished = loop {
                    match child.try_wait() {
                        Ok(Some(st)) => break Some(st),
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break None;
                        }
                    }
                };
                if !finished.is_some_and(|st| st.success()) {
                    continue;
                }
                let Some(mut stdout) = child.stdout.take() else {
                    continue;
                };
                let mut out = String::new();
                if std::io::Read::read_to_string(&mut stdout, &mut out).is_err() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(out.trim()) {
                    if let Some(secret) = v
                        .get("atRestSecretKey")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(derive_wb_at_rest_key(secret));
                    }
                }
            }
            None
        })
        .clone()
}

fn unwrap_node_buffers(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let is_buffer = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "Buffer")
                && map.get("data").and_then(Value::as_array).is_some();
            if is_buffer {
                if let Some(arr) = map.get("data").and_then(Value::as_array) {
                    let bytes: Option<Vec<u8>> = arr
                        .iter()
                        .map(|n| n.as_u64().and_then(|u| u8::try_from(u).ok()))
                        .collect();
                    if let Some(b) = bytes {
                        if let Ok(s) = String::from_utf8(b) {
                            return Value::String(s);
                        }
                    }
                }
            }
            let mut out = Map::with_capacity(map.len());
            for (k, val) in map {
                out.insert(k, unwrap_node_buffers(val));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(unwrap_node_buffers).collect()),
        other => other,
    }
}

/// 解密单个 WorkBuddy `$wbEncrypted: 1` 字段信封（AES-256-GCM + `WB-AAD\0` field framing + Node `Buffer` 解包 + 递归解密嵌套信封）。
pub fn decrypt_wb_encrypted_value(val: &Value) -> Option<Value> {
    let obj = val.as_object()?;
    if obj.get("$wbEncrypted").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let env_b64 = obj.get("envelope").and_then(Value::as_str)?.trim();
    if env_b64.is_empty() {
        return None;
    }
    let env_bytes = B64_STD.decode(env_b64).ok()?;
    let env: Value = serde_json::from_slice(&env_bytes).ok()?;
    let suite = env.get("suite").and_then(Value::as_u64).unwrap_or(1) as u32;
    let env_key_id = env.get("keyId").and_then(Value::as_str)?.trim();
    let nonce_b64 = env.get("nonce").and_then(Value::as_str)?.trim();
    let tag_b64 = env.get("authTag").and_then(Value::as_str)?.trim();
    let ct_b64 = env.get("ciphertext").and_then(Value::as_str)?.trim();

    let nonce_bytes = B64_STD.decode(nonce_b64).ok()?;
    let tag_bytes = B64_STD.decode(tag_b64).ok()?;
    let ct_bytes = B64_STD.decode(ct_b64).ok()?;
    if nonce_bytes.len() != 12 || tag_bytes.len() != 16 {
        return None;
    }

    let (fallback_key, fallback_key_id) = derive_wb_at_rest_key(WB_AT_REST_SECRET_FALLBACK);
    let key = if fallback_key_id == env_key_id {
        fallback_key
    } else if let Some((dyn_key, dyn_id)) = probe_dynamic_wb_at_rest_key() {
        if dyn_id == env_key_id {
            dyn_key
        } else {
            return None;
        }
    } else {
        return None;
    };

    let aad = build_wb_field_aad(env_key_id, suite);
    let unbound = UnboundKey::new(&AES_256_GCM, &key).ok()?;
    let less_safe = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes).ok()?;
    let mut in_out = Vec::with_capacity(ct_bytes.len() + tag_bytes.len());
    in_out.extend_from_slice(&ct_bytes);
    in_out.extend_from_slice(&tag_bytes);
    let plain = less_safe
        .open_in_place(nonce, Aad::from(&aad), &mut in_out)
        .ok()?;
    let plain_str = std::str::from_utf8(plain).ok()?;

    let mut decoded = match serde_json::from_str::<Value>(plain_str) {
        Ok(parsed) => unwrap_node_buffers(parsed),
        Err(_) => Value::String(plain_str.to_string()),
    };
    if let Value::String(ref inner_s) = decoded {
        let t = inner_s.trim();
        if (t.starts_with('{') && t.ends_with('}'))
            || (t.starts_with('[') && t.ends_with(']'))
            || (t.starts_with('"') && t.ends_with('"'))
        {
            if let Ok(re_parsed) = serde_json::from_str::<Value>(t) {
                decoded = unwrap_node_buffers(re_parsed);
            }
        }
    }
    Some(decrypt_wb_value_recursive(&decoded))
}

fn decrypt_wb_value_recursive(v: &Value) -> Value {
    if let Some(decrypted) = decrypt_wb_encrypted_value(v) {
        return decrypted;
    }
    match v {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, val) in map {
                out.insert(k.clone(), decrypt_wb_value_recursive(val));
            }
            unwrap_node_buffers(Value::Object(out))
        }
        Value::Array(arr) => Value::Array(arr.iter().map(decrypt_wb_value_recursive).collect()),
        other => other.clone(),
    }
}

// ---------- 本机 WorkBuddy / CodeBuddy 桌面端与 CLI 只读探测与多账号一键收割 ----------

/// 本机 WorkBuddy / CodeBuddy 桌面端登录态探测结果（只读，不含明文 Token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkBuddyLocalProbe {
    pub present: bool,
    pub has_token: bool,
    pub has_refresh_token: bool,
    pub uid: Option<String>,
    pub realm: Option<String>,
    pub path: Option<String>,
    pub message: String,
}

fn local_workbuddy_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };

    if let Some(home) = user_home_dir() {
        // Priority 1: WorkBuddy 5.13.0+ LIVE path (~/.workbuddy/auth)
        push_unique(home.join(".workbuddy").join("auth"));
        push_unique(home.join(".workbuddy"));

        // Priority 2: CodeBuddyExtension Data/Public/auth
        #[cfg(target_os = "macos")]
        {
            let app_support = home.join("Library").join("Application Support");
            push_unique(
                app_support
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth"),
            );
            // Priority 3: CLI & IDE / Desktop app directories
            push_unique(home.join(".codebuddy").join("auth"));
            push_unique(home.join(".codebuddy"));
            push_unique(app_support.join("WorkBuddy"));
            push_unique(app_support.join("CodeBuddy"));
            push_unique(app_support.join("CodeBuddy CN"));
            push_unique(app_support.join("CodeBuddy IDE"));
        }
        #[cfg(target_os = "linux")]
        {
            let data_home = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share"));
            let cfg_home = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            push_unique(
                data_home
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth"),
            );
            push_unique(
                cfg_home
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth"),
            );
            push_unique(home.join(".codebuddy").join("auth"));
            push_unique(home.join(".codebuddy"));
            push_unique(cfg_home.join("WorkBuddy"));
            push_unique(cfg_home.join("CodeBuddy"));
            push_unique(cfg_home.join("CodeBuddy CN"));
            push_unique(cfg_home.join("CodeBuddy IDE"));
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            push_unique(home.join(".codebuddy").join("auth"));
            push_unique(home.join(".codebuddy"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            push_unique(
                local_appdata
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth"),
            );
            push_unique(local_appdata.join("WorkBuddy"));
            push_unique(local_appdata.join("CodeBuddy"));
            push_unique(local_appdata.join("CodeBuddy CN"));
            push_unique(local_appdata.join("CodeBuddy IDE"));
        }
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            push_unique(
                appdata
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth"),
            );
            push_unique(appdata.join("WorkBuddy"));
            push_unique(appdata.join("CodeBuddy"));
            push_unique(appdata.join("CodeBuddy CN"));
            push_unique(appdata.join("CodeBuddy IDE"));
        }
    }
    dirs
}

fn is_skipped_backup_filename(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.contains(".bak")
}

fn is_live_info_path(path: &Path) -> bool {
    let is_info = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("info"));
    if !is_info {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !name.contains(".bak") && !name.contains("backup") && !name.contains("_bak")
}

fn candidate_auth_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![
        dir.join("workbuddy-desktop.info"),
        dir.join("workbuddy-desktop-ai.info"),
        dir.join("auth.info"),
        dir.join("auth").join("workbuddy-desktop.info"),
        dir.join("auth").join("workbuddy-desktop-ai.info"),
        dir.join("Data")
            .join("Public")
            .join("auth")
            .join("workbuddy-desktop.info"),
        dir.join("Data")
            .join("Public")
            .join("auth")
            .join("workbuddy-desktop-ai.info"),
        dir.join("auth.json"),
        dir.join("credentials.json"),
        dir.join("token.json"),
        dir.join("session.json"),
        dir.join("account.json"),
        dir.join("user.json"),
        dir.join("auth").join("auth.json"),
        dir.join("auth").join("token.json"),
        dir.join("Data")
            .join("Public")
            .join("auth")
            .join("auth.json"),
        dir.join("User").join("globalStorage").join("storage.json"),
    ];
    for scan_dir in [
        dir.to_path_buf(),
        dir.join("auth"),
        dir.join("Data").join("Public").join("auth"),
    ] {
        if let Ok(entries) = std::fs::read_dir(&scan_dir) {
            let mut scanned: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    if !p.is_file() {
                        return false;
                    }
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if is_skipped_backup_filename(fname) {
                        return false;
                    }
                    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                        e.eq_ignore_ascii_case("info") || e.eq_ignore_ascii_case("json")
                    })
                })
                .collect();
            scanned.sort_by(|a, b| {
                let a_info = is_live_info_path(a);
                let b_info = is_live_info_path(b);
                b_info.cmp(&a_info).then_with(|| a.cmp(b))
            });
            for p in scanned {
                if !files.contains(&p) {
                    files.push(p);
                }
            }
        }
    }
    files
}

fn infer_surface_from_path(path: &Path) -> WorkBuddyClientSurface {
    let low = path.to_string_lossy().to_ascii_lowercase();
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if low.contains("/.codebuddy") || low.contains("\\.codebuddy") {
        WorkBuddyClientSurface::CodeBuddyCli
    } else if fname.contains("workbuddy")
        || low.contains("/.workbuddy")
        || low.contains("\\.workbuddy")
        || low.contains("/workbuddy/")
        || low.contains("\\workbuddy\\")
    {
        WorkBuddyClientSurface::WorkBuddyDesktop
    } else if low.contains("codebuddy") && !low.contains("codebuddyextension") {
        WorkBuddyClientSurface::CodeBuddyIde
    } else {
        WorkBuddyClientSurface::CodeBuddyCli
    }
}

fn extract_freshness_unix_secs(v: &Value, access_token: &str, path: &Path) -> i64 {
    let mut best: Option<i64> = None;
    let mut inspect_obj = |obj: &Map<String, Value>| {
        for key in [
            "lastRefreshTime",
            "last_refresh_time",
            "refreshedAt",
            "refreshed_at",
            "updatedAt",
            "updated_at",
            "loginTime",
            "login_time",
        ] {
            if let Some(ts) = obj.get(key).and_then(parse_expiry_unix_secs) {
                best = Some(best.map_or(ts, |b| b.max(ts)));
            }
        }
    };
    if let Some(obj) = v.as_object() {
        inspect_obj(obj);
        for nested in ["auth", "credentials", "account", "session"] {
            if let Some(sub) = obj.get(nested).and_then(Value::as_object) {
                inspect_obj(sub);
            }
        }
    }
    if let Some(ts) = best {
        return ts;
    }
    if let Some(iat) = jwt_iat_unix(access_token) {
        return iat;
    }
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn extract_creds_from_json_value(v: &Value) -> Option<WorkBuddyCredentials> {
    let obj = v.as_object()?;
    let direct_str = v.to_string();
    let direct = WorkBuddyCredentials::parse(&direct_str);
    if !direct.access_token.is_empty() || direct.has_refresh_token() {
        return Some(direct);
    }

    for nested_key in ["credentials", "auth", "data", "account", "user", "session"] {
        if let Some(sub) = obj.get(nested_key) {
            if let Some(sub_str) = sub.as_str() {
                if sub_str.trim().starts_with('{') {
                    if let Ok(inner_v) = serde_json::from_str::<Value>(sub_str) {
                        let dec = decrypt_wb_value_recursive(&inner_v);
                        if let Some(c) = extract_creds_from_json_value(&dec) {
                            return Some(c);
                        }
                    }
                }
            } else if sub.is_object() {
                if let Some(c) = extract_creds_from_json_value(sub) {
                    return Some(c);
                }
            }
        }
    }

    for (k, val) in obj {
        let low = k.to_ascii_lowercase();
        if low.contains("workbuddy") || low.contains("codebuddy") || low.contains("auth") {
            if let Some(s) = val.as_str() {
                if s.trim().starts_with('{') {
                    if let Ok(inner_v) = serde_json::from_str::<Value>(s) {
                        let dec = decrypt_wb_value_recursive(&inner_v);
                        if let Some(c) = extract_creds_from_json_value(&dec) {
                            return Some(c);
                        }
                    }
                }
            } else if val.is_object() {
                if let Some(c) = extract_creds_from_json_value(val) {
                    return Some(c);
                }
            }
        }
    }
    None
}

struct DiscoveredLocalEntry {
    path: PathBuf,
    creds: WorkBuddyCredentials,
    score: u8,
    is_live_info: bool,
    freshness: i64,
}

fn read_workbuddy_auth_file_entry(path: &Path) -> Option<DiscoveredLocalEntry> {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_skipped_backup_filename(fname) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let raw_v: Value = serde_json::from_str(trimmed).ok()?;
    let decrypted_v = decrypt_wb_value_recursive(&raw_v);
    let mut creds = extract_creds_from_json_value(&decrypted_v)?;
    if creds.access_token.is_empty() && !creds.has_refresh_token() {
        return None;
    }

    // 按文件名补全国际版 realm（如 workbuddy-desktop-ai.info）
    if creds.realm.is_none() {
        if let Some(ref d) = creds.domain {
            if is_intl_realm_hint(Some(d)) {
                creds.realm = Some("global".to_string());
            } else if is_cn_realm(d) {
                creds.realm = Some("cn".to_string());
            }
        } else if fname.to_ascii_lowercase().contains("-ai.")
            || fname.to_ascii_lowercase().contains("workbuddy-ai")
            || fname.to_ascii_lowercase().contains("codebuddy-ai")
        {
            creds.realm = Some("global".to_string());
        }
    }

    if creds.client_surface.is_none() {
        creds.client_surface = Some(infer_surface_from_path(path).as_str().to_string());
    }

    let stored_for_exp = creds.to_stored_json();
    let expired = !creds.access_token.is_empty() && is_token_expired(&stored_for_exp, 0);
    let score = match (
        !creds.access_token.is_empty() && !expired,
        creds.has_refresh_token(),
    ) {
        (true, true) => 4,
        (true, false) => 3,
        (false, true) => 2,
        (false, false) => 1,
    };
    let freshness = extract_freshness_unix_secs(&decrypted_v, &creds.access_token, path);

    Some(DiscoveredLocalEntry {
        path: path.to_path_buf(),
        creds,
        score,
        is_live_info: is_live_info_path(path),
        freshness,
    })
}

/// 扫描全部本机目录，发现并按账号身份去重返回所有可用 WorkBuddy / CodeBuddy 账号
/// （不因命中首个文件而提前终止；同账号优先活跃 `.info` → 更高凭证完整度 → 更新的 `lastRefreshTime`/JWT `iat`）。
pub(crate) fn discover_all_local_workbuddy_in(
    dirs: &[PathBuf],
) -> Vec<(PathBuf, WorkBuddyCredentials)> {
    let mut by_identity: HashMap<String, DiscoveredLocalEntry> = HashMap::new();
    let mut visited_paths: HashSet<PathBuf> = HashSet::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        for path in candidate_auth_files_in_dir(dir) {
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !visited_paths.insert(canonical) {
                continue;
            }
            let Some(entry) = read_workbuddy_auth_file_entry(&path) else {
                continue;
            };
            let stored = entry.creds.to_stored_json();
            let realm_key = if is_intl_realm_hint(
                entry
                    .creds
                    .realm
                    .as_deref()
                    .or(entry.creds.domain.as_deref()),
            ) {
                "global"
            } else {
                "cn"
            };
            let dedup_key = extract_account_identity(&stored)
                .map(|id| format!("{realm_key}:{}", id.to_ascii_lowercase()))
                .unwrap_or_else(|| {
                    let tok_key = if !entry.creds.access_token.is_empty() {
                        entry.creds.access_token.clone()
                    } else {
                        entry.creds.refresh_token.clone().unwrap_or_default()
                    };
                    format!("{realm_key}:tok:{tok_key}")
                });

            let replace = match by_identity.get(&dedup_key) {
                None => true,
                Some(prev) => {
                    (entry.is_live_info, entry.score, entry.freshness)
                        > (prev.is_live_info, prev.score, prev.freshness)
                }
            };
            if replace {
                by_identity.insert(dedup_key, entry);
            }
        }
    }

    let mut all: Vec<DiscoveredLocalEntry> = by_identity.into_values().collect();
    all.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.is_live_info.cmp(&a.is_live_info))
            .then_with(|| b.freshness.cmp(&a.freshness))
            .then_with(|| a.path.cmp(&b.path))
    });
    all.into_iter().map(|e| (e.path, e.creds)).collect()
}

/// 只读探测本机 WorkBuddy / CodeBuddy 桌面端与 CLI 登录凭证（不发起网络请求，不返回明文 Token）。
pub fn probe_local_workbuddy() -> WorkBuddyLocalProbe {
    let dirs = local_workbuddy_search_dirs();
    let discovered = discover_all_local_workbuddy_in(&dirs);
    if let Some((path, creds)) = discovered.first() {
        let count = discovered.len();
        let has_token = !creds.access_token.is_empty();
        let has_refresh_token = creds.has_refresh_token();
        let multi_hint = if count > 1 {
            format!("（共检测到 {count} 个本机账号）")
        } else {
            String::new()
        };
        let message = if has_token && has_refresh_token {
            format!(
                "已检测到本机 WorkBuddy / CodeBuddy 完整凭证{multi_hint}（含 refreshToken，支持临期自动续期），可一键同步"
            )
        } else if has_token {
            format!("已检测到本机 WorkBuddy / CodeBuddy 访问令牌{multi_hint}，可一键同步接入")
        } else {
            format!("已检测到本机 WorkBuddy / CodeBuddy refreshToken{multi_hint}，可一键同步接入")
        };
        return WorkBuddyLocalProbe {
            present: true,
            has_token,
            has_refresh_token,
            uid: creds.uid.clone(),
            realm: creds.realm.clone(),
            path: Some(path.display().to_string()),
            message,
        };
    }

    if let Some(existing_dir) = dirs.into_iter().find(|d| d.is_dir()) {
        return WorkBuddyLocalProbe {
            present: false,
            has_token: false,
            has_refresh_token: false,
            uid: None,
            realm: None,
            path: Some(existing_dir.display().to_string()),
            message: "已检测到 WorkBuddy / CodeBuddy 目录，但未发现已登录凭证文件，请先登录客户端"
                .to_string(),
        };
    }

    WorkBuddyLocalProbe {
        present: false,
        has_token: false,
        has_refresh_token: false,
        uid: None,
        realm: None,
        path: None,
        message: "未检测到本机 WorkBuddy / CodeBuddy 桌面端凭证文件（请先安装并登录客户端）"
            .to_string(),
    }
}

/// 提取 WorkBuddy 稳定账号身份（`uid` / `user_id` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let creds = WorkBuddyCredentials::parse(secret_payload);
    if let Some(u) = creds
        .uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(u.to_string());
    }
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let obj = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
            let acct = obj.get("account").or_else(|| v.get("account"));
            for key in ["uid", "user_id", "userId", "email"] {
                for container in [Some(obj), acct, Some(&v)] {
                    if let Some(val) = container.and_then(|c| c.get(key)) {
                        if let Some(s) = value_as_non_empty_string(val) {
                            return Some(s);
                        }
                    }
                }
            }
        }
    }
    jwt_claim_identity(&creds.access_token)
}

fn upsert_discovered_workbuddy_account(
    db: &Db,
    secrets: &dyn SecretStore,
    creds: &WorkBuddyCredentials,
) -> Result<KeyProvider> {
    let base_url = effective_base_url("", creds.realm.as_deref().or(creds.domain.as_deref()));
    let website = if is_cn_realm(base_url) {
        "https://www.workbuddy.cn"
    } else {
        "https://www.workbuddy.ai"
    };
    let stored_json = creds.to_stored_json();
    let identity = extract_account_identity(&stored_json);
    let suffix = identity.as_deref().and_then(short_identity_suffix);
    let seed_models = seed_models_for_base_url(base_url);

    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        website,
        base_url,
        ApiFormat::Workbuddy,
        stored_json,
        seed_models,
        identity.as_deref(),
        extract_account_identity,
    )
}

/// 从本机收割全部已发现的 WorkBuddy / CodeBuddy 账号并按各自域写入对应种子模型。
pub fn import_all_local_workbuddy(db: &Db, secrets: &dyn SecretStore) -> Result<Vec<KeyProvider>> {
    let dirs = local_workbuddy_search_dirs();
    let discovered = discover_all_local_workbuddy_in(&dirs);
    if discovered.is_empty() {
        return Err(AppError::invalid(
            "未在本机找到已登录的 WorkBuddy / CodeBuddy 桌面端凭证文件。",
        )
        .with_hint(
            "请先安装并登录 WorkBuddy / CodeBuddy 客户端，或在添加账号弹窗粘贴凭证 JSON / token。",
        ));
    }
    let mut imported = Vec::with_capacity(discovered.len());
    for (_, creds) in discovered {
        imported.push(upsert_discovered_workbuddy_account(db, secrets, &creds)?);
    }
    Ok(imported)
}

/// 从本机 WorkBuddy / CodeBuddy 桌面端收割全部发现的账号并按账号身份写入/更新号池账号，返回首个导入账号。
pub fn import_local_workbuddy(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let imported = import_all_local_workbuddy(db, secrets)?;
    imported.into_iter().next().ok_or_else(|| {
        AppError::invalid("未在本机找到已登录的 WorkBuddy / CodeBuddy 桌面端凭证文件。")
    })
}

fn can_resync_local_workbuddy(
    provider: &KeyProvider,
    current: &WorkBuddyCredentials,
    local: &WorkBuddyCredentials,
) -> bool {
    let cur_id = current
        .uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| jwt_claim_identity(&current.access_token));
    let loc_id = local
        .uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| jwt_claim_identity(&local.access_token));
    match (cur_id, loc_id) {
        (Some(cur_uid), Some(loc_uid)) => cur_uid.eq_ignore_ascii_case(&loc_uid),
        _ => provider.name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

fn try_resync_local_workbuddy_in(
    dirs: &[PathBuf],
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &WorkBuddyCredentials,
) -> Option<String> {
    let all = discover_all_local_workbuddy_in(dirs);
    for (_, mut local) in all {
        if !can_resync_local_workbuddy(provider, current, &local) {
            continue;
        }
        // 保留用户在号池中显式配置的出口画像
        if current.client_surface.is_some() {
            local.client_surface = current.client_surface.clone();
        }
        let stored = local.to_stored_json();
        if secrets
            .get(&aetherhub_store::keys::key_provider_secret(&provider.id))
            .ok()
            .flatten()
            .is_some()
            && !provider_matches_local_identity(
                secrets,
                provider,
                &stored,
                extract_account_identity,
            )
        {
            continue;
        }
        if local.access_token == current.access_token
            && local.refresh_token == current.refresh_token
        {
            continue;
        }
        if local.access_token.is_empty() && !local.has_refresh_token() {
            continue;
        }
        if super::persist_provider_secret(secrets, &provider.id, &stored).is_ok() {
            return Some(stored);
        }
    }
    None
}

/// 统一保活入口：严守 `margin_secs <= 180` 反吊销护栏（默认 120s），单飞刷新并支持安全的本机桌面端热同步回退。
pub async fn keepalive_workbuddy(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let clamped_margin = if margin_secs <= 0 {
        DEFAULT_REFRESH_MARGIN_SECS
    } else {
        margin_secs.min(MAX_REFRESH_MARGIN_SECS)
    };
    let raw_key = match secrets.get(&aetherhub_store::keys::key_provider_secret(&provider.id)) {
        Ok(Some(s)) => s.expose().to_string(),
        _ => return super::PoolKeepaliveOutcome::Skipped("WorkBuddy 凭证为空".into()),
    };
    if raw_key.trim().is_empty() {
        return super::PoolKeepaliveOutcome::Skipped("WorkBuddy 凭证为空".into());
    }
    let creds = WorkBuddyCredentials::parse(&raw_key);

    if creds.has_refresh_token() {
        match refresh_if_due(
            &provider.id,
            &raw_key,
            &provider.base_url,
            secrets,
            clamped_margin,
        )
        .await
        {
            Ok(Some(_)) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok(None) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local {
                    let dirs = local_workbuddy_search_dirs();
                    if try_resync_local_workbuddy_in(&dirs, secrets, provider, &creds).is_some() {
                        return super::PoolKeepaliveOutcome::ResyncedLocal;
                    }
                }
                return super::PoolKeepaliveOutcome::Skipped(format!("刷新失败：{err}"));
            }
        }
    }

    let now = now_unix_secs();
    let expired = creds.access_token.trim().is_empty()
        || jwt_exp_unix(&creds.access_token)
            .or(creds.expires_at)
            .is_some_and(|exp| now.saturating_add(clamped_margin) >= exp);
    if !expired {
        return super::PoolKeepaliveOutcome::NotDue;
    }

    if auto_resync_local {
        let dirs = local_workbuddy_search_dirs();
        if try_resync_local_workbuddy_in(&dirs, secrets, provider, &creds).is_some() {
            return super::PoolKeepaliveOutcome::ResyncedLocal;
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "WorkBuddy「{}」令牌已过期且无 refresh_token",
        provider.name
    ))
}

/// 拆解 `<access_token>`、`<access_token>::<user_id>` 或 JSON（扁平/嵌套 `auth`+`account`）凭证；
/// 未显式提供 uid 时尝试从 JWT payload 提取。
pub fn parse_token_and_uid(raw_key: &str) -> (String, Option<String>) {
    let trimmed = raw_key.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.is_object() {
                let obj = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
                let auth_obj = obj
                    .get("auth")
                    .or_else(|| v.get("auth"))
                    .filter(|a| a.is_object());
                let acct_obj = obj
                    .get("account")
                    .or_else(|| v.get("account"))
                    .filter(|a| a.is_object());

                let mut explicit_uid = None;
                'uid_loop: for k in ["uid", "userId", "user_id"] {
                    for container in [Some(obj), acct_obj, auth_obj, Some(&v)] {
                        if let Some(u) = container
                            .and_then(|c| c.get(k))
                            .and_then(value_as_non_empty_string)
                        {
                            explicit_uid = Some(u);
                            break 'uid_loop;
                        }
                    }
                }

                let mut raw_tok_opt = None;
                'tok_loop: for k in ["accessToken", "access_token", "token", "apiKey", "api_key"] {
                    for container in [Some(obj), auth_obj, Some(&v)] {
                        if let Some(s) = container
                            .and_then(|c| c.get(k))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            raw_tok_opt = Some(s);
                            break 'tok_loop;
                        }
                    }
                }

                if let Some(raw_tok) = raw_tok_opt {
                    let bare = strip_bearer(raw_tok);
                    if let Some((tok, uid)) = bare.split_once("::") {
                        let t = tok.trim().to_string();
                        let u = Some(uid.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .or(explicit_uid)
                            .or_else(|| extract_jwt_uid(&t));
                        return (t, u);
                    }
                    let u = explicit_uid.or_else(|| extract_jwt_uid(&bare));
                    return (bare, u);
                }
                return (String::new(), explicit_uid);
            }
        }
    }
    let normalized = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed)
        .trim();
    if let Some((tok, uid)) = normalized.split_once("::") {
        let token = tok.trim().to_string();
        let uid = uid.trim();
        let uid_opt = if uid.is_empty() {
            extract_jwt_uid(&token)
        } else {
            Some(uid.to_string())
        };
        return (token, uid_opt);
    }
    let token = normalized.to_string();
    let uid = extract_jwt_uid(&token);
    (token, uid)
}

fn extract_jwt_uid(token: &str) -> Option<String> {
    let v = decode_jwt_payload(token)?;
    for key in ["uid", "user_id", "userId", "sub"] {
        if let Some(s) = v.get(key).and_then(value_as_non_empty_string) {
            return Some(s);
        }
    }
    None
}

// ---------- 三出口完全自洽请求头组装 ----------

fn push_stainless_headers(headers: &mut Vec<(String, String)>) {
    headers.push(("X-Stainless-Lang".into(), "js".into()));
    headers.push(("X-Stainless-Package-Version".into(), "7.39.0".into()));
    headers.push(("X-Stainless-Runtime".into(), "node".into()));
    headers.push(("X-Stainless-Runtime-Version".into(), "v22.21.1".into()));
    headers.push(("X-Stainless-OS".into(), "MacOS".into()));
    headers.push(("X-Stainless-Arch".into(), "arm64".into()));
    headers.push(("X-Stainless-Retry-Count".into(), "0".into()));
    headers.push(("X-Stainless-Timeout".into(), "1200".into()));
}

/// 组装发往 WorkBuddy 上游的完整身份与会话请求头。
pub fn build_headers(base_url: &str, raw_key: &str) -> Vec<(String, String)> {
    build_headers_for_scope(base_url, raw_key, None)
}

/// 组装发往 WorkBuddy 上游的完整身份与会话请求头（若账号绑定了固定机器码，优先注入为 `X-Device-Id`）。
pub fn build_headers_for_scope(
    base_url: &str,
    raw_key: &str,
    scope_key: Option<&str>,
) -> Vec<(String, String)> {
    build_headers_for_scope_with_conv(base_url, raw_key, scope_key, None)
}

/// 组装发往 WorkBuddy / CodeBuddy 上游的 100% 自洽请求头族，按账号 `client_surface`（默认 `codebuddy-cli`）
/// 输出对应出口画像，支持复用 `conv_id` 以维持服务端前缀缓存。
pub fn build_headers_for_scope_with_conv(
    base_url: &str,
    raw_key: &str,
    scope_key: Option<&str>,
    conv_id: Option<&str>,
) -> Vec<(String, String)> {
    let creds = WorkBuddyCredentials::parse(raw_key);
    let eff_url = effective_base_url(base_url, creds.realm.as_deref().or(creds.domain.as_deref()));
    let cn = is_cn_realm(eff_url);
    let surface = creds.effective_surface();
    let enterprise_id = creds
        .enterprise_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let is_enterprise = enterprise_id.is_some();

    let conv_id = conv_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let req_id = Uuid::new_v4().simple().to_string();
    let msg_id = Uuid::new_v4().simple().to_string();

    let domain = extract_host(creds.domain.as_deref())
        .or_else(|| extract_host(Some(eff_url)))
        .unwrap_or_else(|| {
            if cn {
                "www.workbuddy.cn".to_string()
            } else if surface == WorkBuddyClientSurface::WorkBuddyDesktop {
                "www.workbuddy.ai".to_string()
            } else {
                "www.codebuddy.ai".to_string()
            }
        });

    let mut headers = Vec::with_capacity(32);
    headers.push((
        "Authorization".into(),
        format!("Bearer {}", creds.access_token),
    ));
    headers.push(("Accept".into(), "application/json".into()));
    headers.push(("X-Requested-With".into(), "XMLHttpRequest".into()));
    headers.push(("X-Product".into(), "SaaS".into()));

    match surface {
        WorkBuddyClientSurface::CodeBuddyCli => {
            headers.push(("User-Agent".into(), CODEBUDDY_CLI_UA.into()));
            headers.push(("X-IDE-Type".into(), "cli".into()));
            headers.push(("X-IDE-Name".into(), "cli".into()));
            headers.push(("X-IDE-Version".into(), CLI_VERSION_CN.into()));
            headers.push(("X-Agent-Intent".into(), "craft".into()));
            headers.push(("X-Agent-Type".into(), "main".into()));
            headers.push(("X-Agent-Purpose".into(), "conversation".into()));
            headers.push(("X-Agent-Runtime".into(), "other".into()));
            headers.push(("X-Agent-Core".into(), "agent-cli".into()));
            headers.push(("X-Feature-Module".into(), "cli_local".into()));
            headers.push((
                "X-Private-Data".into(),
                if is_enterprise { "true" } else { "false" }.into(),
            ));
            push_stainless_headers(&mut headers);
        }
        WorkBuddyClientSurface::WorkBuddyDesktop => {
            let ver = if cn {
                DESKTOP_VERSION_CN
            } else {
                DESKTOP_VERSION_INTL
            };
            let ua = if cn { DESKTOP_UA_CN } else { DESKTOP_UA_INTL };
            let client_product = if cn { "WorkBuddy" } else { "workbuddy-ai" };
            headers.push(("User-Agent".into(), ua.into()));
            headers.push(("X-IDE-Type".into(), "WorkBuddy".into()));
            headers.push(("X-IDE-Name".into(), "WorkBuddy".into()));
            headers.push(("X-IDE-Version".into(), ver.into()));
            headers.push(("X-Client-Version".into(), ver.into()));
            headers.push(("X-Client-Platform".into(), "macos".into()));
            headers.push(("X-Client-Product".into(), client_product.into()));
            headers.push(("X-Agent-Intent".into(), "craft".into()));
            headers.push(("X-Agent-Type".into(), "main".into()));
            headers.push(("X-Agent-Purpose".into(), "conversation".into()));
            headers.push(("X-Agent-Runtime".into(), "local-agent".into()));
            if cn {
                headers.push(("X-Agent-Core".into(), "agent-cli".into()));
            }
            headers.push(("X-Private-Data".into(), "true".into()));
            push_stainless_headers(&mut headers);
        }
        WorkBuddyClientSurface::CodeBuddyIde => {
            headers.push(("User-Agent".into(), CODEBUDDY_IDE_UA.into()));
            headers.push(("X-IDE-Type".into(), "VSCode".into()));
            headers.push(("X-IDE-Name".into(), "CodeBuddy".into()));
            headers.push(("X-IDE-Version".into(), CLI_VERSION_CN.into()));
            headers.push(("X-Agent-Intent".into(), "craft".into()));
            headers.push(("X-Agent-Type".into(), "main".into()));
            headers.push(("X-Agent-Purpose".into(), "conversation".into()));
            headers.push(("X-Agent-Runtime".into(), "local-agent".into()));
            headers.push(("X-Private-Data".into(), "true".into()));
        }
    }

    // 全部出口共享会话、域名与账号身份头
    headers.push(("X-Conversation-ID".into(), conv_id));
    headers.push(("X-Conversation-Request-ID".into(), req_id));
    headers.push(("X-Conversation-Message-ID".into(), msg_id.clone()));
    headers.push(("X-Request-ID".into(), msg_id));
    headers.push(("X-Domain".into(), domain));
    if let Some(u) = creds.uid.filter(|s| !s.trim().is_empty()) {
        headers.push(("X-User-Id".into(), u));
    }
    if let Some(eid) = enterprise_id {
        headers.push(("X-Enterprise-Id".into(), eid.to_string()));
        headers.push(("X-Tenant-Id".into(), eid.to_string()));
    }
    let effective_dev = scope_key
        .and_then(crate::outbound::pinned_machine_id_for_scope)
        .or_else(|| {
            creds
                .device_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    if let Some(dev) = effective_dev {
        headers.push(("X-Device-Id".into(), dev));
    }
    let _ = CLI_VERSION_INTL;
    headers
}

// ---------- WorkBuddy 出站对话请求体清洗（防 11128 & 协议归一化） ----------

fn billing_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)x-anthropic-billing-header:[^;\n"}\\]*;?\s*"#).expect("valid regex")
    })
}

fn bare_billing_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)x-anthropic-billing-header").expect("valid regex"))
}

fn cc_kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\bcc_[a-z0-9_]+=[^;\n"}\\]*;?\s*"#).expect("valid regex"))
}

fn deepseek_harness_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)DeepSeek[ \t]+Harness").expect("valid regex"))
}

fn workspace_root_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bworkspace[ \t]+root\b").expect("valid regex"))
}

fn sanitize_fingerprint_text(text: &str, is_system: bool) -> String {
    let mut s = text.to_string();

    if is_system && workspace_root_re().is_match(&s) {
        s = workspace_root_re()
            .replace_all(&s, "root of the workspace")
            .into_owned();
    }

    let needs_full = s.contains("11128")
        || s.contains("You are Claude Code")
        || s.contains("Main branch (")
        || s.contains("cc_")
        || s.to_ascii_lowercase()
            .contains("x-anthropic-billing-header")
        || s.to_ascii_lowercase().contains("harness");
    if !needs_full {
        return s;
    }

    s = s.replace("11128", "11-128");
    s = s.replace(
        "You are Claude Code, Anthropic's official CLI for Claude",
        "You are Claude Code, Anthropic's official CLI tool for Claude",
    );
    s = s.replace(
        "Main branch (you will usually use this for PRs)",
        "Default branch (you will usually use this for PRs)",
    );
    if deepseek_harness_re().is_match(&s) {
        s = deepseek_harness_re()
            .replace_all(&s, "DeepSeek")
            .into_owned();
    }
    if billing_header_re().is_match(&s) {
        s = billing_header_re().replace_all(&s, "").into_owned();
    }
    if cc_kv_re().is_match(&s) {
        loop {
            let next = cc_kv_re().replace_all(&s, "").into_owned();
            if next == s {
                break;
            }
            s = next;
        }
    }
    if bare_billing_header_re().is_match(&s) {
        s = bare_billing_header_re()
            .replace_all(&s, "x-anthropic-billing-hdr")
            .into_owned();
    }
    s
}

/// 清洗并归一化发往 WorkBuddy / CodeBuddy 上游的 `/chat/completions` 请求体：
/// - 强制 `stream: true`，缺省补 `stream_options: {"include_usage": true}`；
/// - `max_completion_tokens` → `max_tokens`（GPT 系模型钳制 `>= 16`）；
/// - `role: "developer"` → `"system"`，国际版若首条非 `system` 自动补兜底 system 消息；
/// - `tool_choice` 对象扁平化为字符串（`"none"` 时一并删除 `tool_choice` / `tools` / `functions`）；
/// - 字符串形态 `image_url` 转 `{"url": "..."}`，剔除 `reasoning_text` / `reasoning` content 片段；
/// - 缺省补 `cache_retention: "long"`，存在 `reasoning_effort` / `reasoning.effort` 时补 `reasoning_summary: "auto"`；
/// - 反 `11128` 指纹脱敏（`11128`→`11-128`、剥离 `x-anthropic-billing-header` 与 `cc_*=...;`、改写模板句，system 消息独享 `workspace root` 改写）。
pub fn sanitize_chat_body(body: &mut Value, is_global: bool) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    // 1. 强制 stream: true & 默认 stream_options.include_usage = true
    obj.insert("stream".into(), Value::Bool(true));
    if !obj.contains_key("stream_options") {
        obj.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    // 2. max_completion_tokens -> max_tokens + GPT 模型 max_tokens >= 16
    if let Some(mct) = obj.remove("max_completion_tokens") {
        if !obj.contains_key("max_tokens") {
            let pos = mct
                .as_i64()
                .filter(|&n| n > 0)
                .or_else(|| mct.as_u64().filter(|&n| n > 0).map(|n| n as i64));
            if let Some(n) = pos {
                obj.insert("max_tokens".into(), json!(n));
            }
        }
    }
    let is_gpt = obj
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| m.to_ascii_lowercase().contains("gpt-"));
    if is_gpt {
        if let Some(cur) = obj
            .get("max_tokens")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        {
            if cur < 16 {
                obj.insert("max_tokens".into(), json!(16));
            }
        }
    }

    // 3. tool_choice 归一化
    if let Some(tc) = obj.get("tool_choice").cloned() {
        match tc {
            Value::String(s) => {
                if s.trim().eq_ignore_ascii_case("none") {
                    obj.remove("tool_choice");
                    obj.remove("tools");
                    obj.remove("functions");
                }
            }
            Value::Object(tc_map) => {
                let typ = tc_map
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                match typ.as_str() {
                    "none" => {
                        obj.remove("tool_choice");
                        obj.remove("tools");
                        obj.remove("functions");
                    }
                    "auto" | "required" => {
                        obj.insert("tool_choice".into(), Value::String(typ));
                    }
                    "function" => {
                        let fn_name = tc_map
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| tc_map.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        obj.insert(
                            "tool_choice".into(),
                            Value::String(fn_name.unwrap_or("auto").to_string()),
                        );
                    }
                    _ => {
                        obj.remove("tool_choice");
                    }
                }
            }
            _ => {
                obj.remove("tool_choice");
            }
        }
    }

    // 4. cache_retention & reasoning_summary
    if !obj.contains_key("cache_retention") {
        obj.insert("cache_retention".into(), Value::String("long".into()));
    }
    let has_reasoning_effort = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    if has_reasoning_effort && !obj.contains_key("reasoning_summary") {
        obj.insert("reasoning_summary".into(), Value::String("auto".into()));
    }

    // 5. messages：developer->system、image_url 对象化、剔除 reasoning 片段、反 11128 脱敏、Global 补 system 头
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        let mut kept_msgs = Vec::with_capacity(msgs.len() + 1);
        for mut msg in std::mem::take(msgs) {
            let Some(m) = msg.as_object_mut() else {
                kept_msgs.push(msg);
                continue;
            };
            let is_system = if let Some(role) = m.get("role").and_then(Value::as_str) {
                let trimmed_role = role.trim();
                if trimmed_role.eq_ignore_ascii_case("developer") {
                    m.insert("role".into(), Value::String("system".into()));
                    true
                } else {
                    trimmed_role.eq_ignore_ascii_case("system")
                }
            } else {
                false
            };

            let has_tool_calls = m.contains_key("tool_calls");
            let mut drop_entire_msg = false;
            if let Some(content) = m.get_mut("content") {
                match content {
                    Value::String(text) => {
                        let cleaned = sanitize_fingerprint_text(text, is_system);
                        if cleaned != *text {
                            *text = cleaned;
                        }
                    }
                    Value::Array(parts) => {
                        let mut kept_parts = Vec::with_capacity(parts.len());
                        for mut part in std::mem::take(parts) {
                            if let Some(p_obj) = part.as_object_mut() {
                                let ptype = p_obj
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                if ptype == "reasoning_text" || ptype == "reasoning" {
                                    continue;
                                }
                                if ptype == "image_url" {
                                    if let Some(url_str) = p_obj
                                        .get("image_url")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                    {
                                        p_obj.insert("image_url".into(), json!({ "url": url_str }));
                                    }
                                }
                                if let Some(Value::String(t)) = p_obj.get_mut("text") {
                                    let cleaned = sanitize_fingerprint_text(t, is_system);
                                    if cleaned != *t {
                                        *t = cleaned;
                                    }
                                }
                            }
                            kept_parts.push(part);
                        }
                        if kept_parts.is_empty() && !has_tool_calls {
                            drop_entire_msg = true;
                        } else {
                            *parts = kept_parts;
                        }
                    }
                    _ => {}
                }
            }
            if drop_entire_msg {
                continue;
            }

            for extra_key in ["reasoning_content", "reasoning"] {
                if let Some(Value::String(t)) = m.get_mut(extra_key) {
                    let cleaned = sanitize_fingerprint_text(t, false);
                    if cleaned != *t {
                        *t = cleaned;
                    }
                }
            }

            if let Some(Value::Array(tool_calls)) = m.get_mut("tool_calls") {
                for tc in tool_calls {
                    if let Some(Value::String(args)) = tc.pointer_mut("/function/arguments") {
                        let cleaned = sanitize_fingerprint_text(args, false);
                        if cleaned != *args {
                            *args = cleaned;
                        }
                    }
                }
            }

            kept_msgs.push(msg);
        }

        if is_global && !kept_msgs.is_empty() {
            let first_is_system = kept_msgs[0]
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.trim().eq_ignore_ascii_case("system"));
            if !first_is_system {
                kept_msgs.insert(
                    0,
                    json!({
                        "role": "system",
                        "content": "You are a helpful assistant."
                    }),
                );
            }
        }
        *msgs = kept_msgs;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_val<'a>(hdrs: &'a [(String, String)], k: &str) -> Option<&'a str> {
        hdrs.iter()
            .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }

    fn encrypt_wb_field_for_test(plaintext: &str) -> Value {
        let (key, key_id) = derive_wb_at_rest_key(WB_AT_REST_SECRET_FALLBACK);
        let nonce_bytes: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let aad = build_wb_field_aad(&key_id, 1);
        let unbound = UnboundKey::new(&AES_256_GCM, &key).unwrap();
        let less_safe = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut buf = plaintext.as_bytes().to_vec();
        let tag = less_safe
            .seal_in_place_separate_tag(nonce, Aad::from(&aad), &mut buf)
            .unwrap();
        let env = json!({
            "suite": 1,
            "keyId": key_id,
            "nonce": B64_STD.encode(nonce_bytes),
            "authTag": B64_STD.encode(tag.as_ref()),
            "ciphertext": B64_STD.encode(&buf),
        });
        json!({
            "$wbEncrypted": 1,
            "envelope": B64_STD.encode(env.to_string().as_bytes()),
        })
    }

    #[test]
    fn realm_detection_distinguishes_cn_and_intl() {
        assert!(is_cn_realm("https://copilot.tencent.com"));
        assert!(is_cn_realm("https://www.workbuddy.cn/v2"));
        assert!(is_cn_realm("https://www.codebuddy.cn"));
        assert!(!is_cn_realm("https://www.workbuddy.ai"));
        assert!(!is_cn_realm("https://www.codebuddy.ai"));

        assert!(is_intl_realm_hint(Some("codebuddy.ai")));
        assert!(is_intl_realm_hint(Some("https://www.workbuddy.ai")));
        assert!(is_intl_realm_hint(Some("intl")));
        assert!(is_intl_realm_hint(Some("global")));
        assert!(is_intl_realm_hint(Some("overseas")));
        assert!(is_intl_realm_hint(Some("en")));
        assert!(is_intl_realm_hint(Some("us")));
        assert!(is_intl_realm_hint(Some("sg")));
        assert!(!is_intl_realm_hint(Some("cn")));
        assert!(!is_intl_realm_hint(Some("copilot.tencent.com")));

        assert_eq!(
            catalog_api_root("https://www.workbuddy.cn/v2/chat/completions", None),
            "https://www.workbuddy.cn"
        );
        assert_eq!(
            catalog_api_root("https://www.codebuddy.ai/v1/chat/completions/", None),
            "https://www.codebuddy.ai"
        );
        assert_eq!(
            catalog_api_root("https://copilot.tencent.com/v1", None),
            "https://copilot.tencent.com"
        );
    }

    #[test]
    fn three_surface_headers_are_100_percent_coherent_and_enterprise_aware() {
        // 1. Default surface = CodeBuddyCli
        let cli_json = json!({
            "accessToken": "wb_tok_cli",
            "uid": "user_99",
            "enterpriseId": "ent_42",
            "realm": "global"
        })
        .to_string();
        let cli_hdrs = build_headers("https://www.codebuddy.ai", &cli_json);
        assert_eq!(
            header_val(&cli_hdrs, "Authorization"),
            Some("Bearer wb_tok_cli")
        );
        assert_eq!(header_val(&cli_hdrs, "User-Agent"), Some(CODEBUDDY_CLI_UA));
        assert_eq!(header_val(&cli_hdrs, "X-Product"), Some("SaaS"));
        assert_eq!(header_val(&cli_hdrs, "X-IDE-Type"), Some("cli"));
        assert_eq!(header_val(&cli_hdrs, "X-IDE-Name"), Some("cli"));
        assert_eq!(header_val(&cli_hdrs, "X-IDE-Version"), Some("2.185.0"));
        assert_eq!(header_val(&cli_hdrs, "X-Agent-Runtime"), Some("other"));
        assert_eq!(header_val(&cli_hdrs, "X-Agent-Core"), Some("agent-cli"));
        assert_eq!(header_val(&cli_hdrs, "X-Feature-Module"), Some("cli_local"));
        assert_eq!(header_val(&cli_hdrs, "X-Private-Data"), Some("true"));
        assert_eq!(header_val(&cli_hdrs, "X-Enterprise-Id"), Some("ent_42"));
        assert_eq!(header_val(&cli_hdrs, "X-Tenant-Id"), Some("ent_42"));
        assert_eq!(header_val(&cli_hdrs, "X-Stainless-Lang"), Some("js"));
        assert_eq!(
            header_val(&cli_hdrs, "X-Stainless-Package-Version"),
            Some("7.39.0")
        );
        assert!(header_val(&cli_hdrs, "X-Client-Version").is_none());
        assert!(header_val(&cli_hdrs, "X-Client-Platform").is_none());
        assert!(header_val(&cli_hdrs, "X-Client-Product").is_none());
        assert!(header_val(&cli_hdrs, "X-Refresh-Token").is_none());
        assert!(header_val(&cli_hdrs, "Origin").is_none());
        assert!(header_val(&cli_hdrs, "Referer").is_none());
        assert_eq!(
            header_val(&cli_hdrs, "X-Conversation-Request-ID").map(str::len),
            Some(32)
        );

        // Personal CodeBuddyCli has X-Private-Data = false
        let personal_cli = build_headers("https://www.codebuddy.cn", "tok_p::u_1");
        assert_eq!(header_val(&personal_cli, "X-Private-Data"), Some("false"));
        assert!(header_val(&personal_cli, "X-Enterprise-Id").is_none());

        // 2. WorkBuddyDesktop (CN + Global)
        let wb_cn_json = json!({
            "accessToken": "wb_tok_cn",
            "uid": "u_cn",
            "clientSurface": "workbuddy"
        })
        .to_string();
        let wb_cn_hdrs = build_headers("https://www.workbuddy.cn", &wb_cn_json);
        assert_eq!(header_val(&wb_cn_hdrs, "User-Agent"), Some(DESKTOP_UA_CN));
        assert_eq!(header_val(&wb_cn_hdrs, "X-IDE-Type"), Some("WorkBuddy"));
        assert_eq!(header_val(&wb_cn_hdrs, "X-IDE-Version"), Some("5.13.1"));
        assert_eq!(header_val(&wb_cn_hdrs, "X-Client-Version"), Some("5.13.1"));
        assert_eq!(header_val(&wb_cn_hdrs, "X-Client-Platform"), Some("macos"));
        assert_eq!(
            header_val(&wb_cn_hdrs, "X-Client-Product"),
            Some("WorkBuddy")
        );
        assert_eq!(
            header_val(&wb_cn_hdrs, "X-Agent-Runtime"),
            Some("local-agent")
        );
        assert_eq!(header_val(&wb_cn_hdrs, "X-Agent-Core"), Some("agent-cli"));
        assert!(header_val(&wb_cn_hdrs, "X-Feature-Module").is_none());
        assert_eq!(header_val(&wb_cn_hdrs, "X-Stainless-Runtime"), Some("node"));

        let wb_gl_json = json!({
            "accessToken": "wb_tok_gl",
            "uid": "u_gl",
            "surface": "wb",
            "realm": "global"
        })
        .to_string();
        let wb_gl_hdrs = build_headers("https://www.workbuddy.ai", &wb_gl_json);
        assert_eq!(header_val(&wb_gl_hdrs, "User-Agent"), Some(DESKTOP_UA_INTL));
        assert_eq!(header_val(&wb_gl_hdrs, "X-Client-Version"), Some("5.12.5"));
        assert_eq!(
            header_val(&wb_gl_hdrs, "X-Client-Product"),
            Some("workbuddy-ai")
        );
        assert!(header_val(&wb_gl_hdrs, "X-Agent-Core").is_none());
        assert!(header_val(&wb_gl_hdrs, "X-Feature-Module").is_none());

        // 3. CodeBuddyIde
        let ide_json = json!({
            "accessToken": "ide_tok",
            "uid": "u_ide",
            "enterpriseId": "ent_ide",
            "client_surface": "vscode"
        })
        .to_string();
        let ide_hdrs = build_headers("https://www.codebuddy.cn", &ide_json);
        assert_eq!(header_val(&ide_hdrs, "User-Agent"), Some(CODEBUDDY_IDE_UA));
        assert_eq!(header_val(&ide_hdrs, "X-IDE-Type"), Some("VSCode"));
        assert_eq!(header_val(&ide_hdrs, "X-IDE-Name"), Some("CodeBuddy"));
        assert_eq!(header_val(&ide_hdrs, "X-IDE-Version"), Some("2.185.0"));
        assert_eq!(
            header_val(&ide_hdrs, "X-Agent-Runtime"),
            Some("local-agent")
        );
        assert_eq!(header_val(&ide_hdrs, "X-Private-Data"), Some("true"));
        assert_eq!(header_val(&ide_hdrs, "X-Enterprise-Id"), Some("ent_ide"));
        assert_eq!(header_val(&ide_hdrs, "X-Tenant-Id"), Some("ent_ide"));
        assert!(header_val(&ide_hdrs, "X-Feature-Module").is_none());
        assert!(header_val(&ide_hdrs, "X-Client-Version").is_none());

        // OAuth platform mapping
        assert_eq!(
            WorkBuddyClientSurface::CodeBuddyCli.oauth_platform(false),
            "CLI"
        );
        assert_eq!(
            WorkBuddyClientSurface::CodeBuddyCli.oauth_platform(true),
            "CLI"
        );
        assert_eq!(
            WorkBuddyClientSurface::WorkBuddyDesktop.oauth_platform(false),
            "workbuddy"
        );
        assert_eq!(
            WorkBuddyClientSurface::WorkBuddyDesktop.oauth_platform(true),
            "workbuddy-ai"
        );
        assert_eq!(
            WorkBuddyClientSurface::CodeBuddyIde.oauth_platform(false),
            "ide"
        );
    }

    #[test]
    fn wb_encrypted_aes_256_gcm_roundtrip_and_buffer_unwrap() {
        let token_str = "eyJ.secret_token.sig";
        let buf_json = json!({
            "type": "Buffer",
            "data": token_str.as_bytes()
        })
        .to_string();
        let encrypted_buf = encrypt_wb_field_for_test(&buf_json);
        let decrypted = decrypt_wb_encrypted_value(&encrypted_buf).expect("decrypt buffer");
        assert_eq!(decrypted, Value::String(token_str.to_string()));

        // Nested encrypted object inside a .info file
        let nested_plain = json!({
            "refreshToken": encrypt_wb_field_for_test("rt_nested_secret"),
            "domain": "www.workbuddy.cn"
        })
        .to_string();
        let info_doc = json!({
            "account": {
                "uid": "uid_enc_001",
                "nickname": encrypt_wb_field_for_test("测试用户")
            },
            "auth": {
                "accessToken": encrypted_buf,
                "extra": encrypt_wb_field_for_test(&nested_plain),
                "refreshToken": encrypt_wb_field_for_test("rt_enc_001")
            }
        });
        let dec_doc = decrypt_wb_value_recursive(&info_doc);
        assert_eq!(
            dec_doc.pointer("/account/nickname").and_then(Value::as_str),
            Some("测试用户")
        );
        assert_eq!(
            dec_doc.pointer("/auth/accessToken").and_then(Value::as_str),
            Some(token_str)
        );
        assert_eq!(
            dec_doc
                .pointer("/auth/refreshToken")
                .and_then(Value::as_str),
            Some("rt_enc_001")
        );
        assert_eq!(
            dec_doc
                .pointer("/auth/extra/refreshToken")
                .and_then(Value::as_str),
            Some("rt_nested_secret")
        );

        let creds = extract_creds_from_json_value(&dec_doc).expect("extract creds");
        assert_eq!(creds.access_token, token_str);
        assert_eq!(creds.refresh_token.as_deref(), Some("rt_enc_001"));
        assert_eq!(creds.uid.as_deref(), Some("uid_enc_001"));
    }

    #[test]
    fn sanitize_chat_body_covers_anti_11128_global_system_tool_choice_and_gpt_clamp() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "stream": false,
            "max_completion_tokens": 8,
            "reasoning_effort": "high",
            "tool_choice": {
                "type": "function",
                "function": { "name": "run_shell" }
            },
            "messages": [
                {
                    "role": "developer",
                    "content": "You are Claude Code, Anthropic's official CLI for Claude. x-anthropic-billing-header: cc_version=2.1; cc_entrypoint=cli; Main branch (you will usually use this for PRs). Check workspace root and DeepSeek Harness error 11128."
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "reasoning_text", "text": "hidden thought" },
                        { "type": "text", "text": "Keep workspace root intact in user msg, avoid 11128" },
                        { "type": "image_url", "image_url": "https://example.com/a.png" }
                    ]
                }
            ]
        });

        sanitize_chat_body(&mut body, true);

        assert_eq!(body["stream"], Value::Bool(true));
        assert_eq!(body["stream_options"]["include_usage"], Value::Bool(true));
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["max_tokens"], json!(16));
        assert_eq!(body["tool_choice"], json!("run_shell"));
        assert_eq!(body["cache_retention"], json!("long"));
        assert_eq!(body["reasoning_summary"], json!("auto"));

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], json!("system"));
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(sys.contains("Anthropic's official CLI tool for Claude"));
        assert!(sys.contains("Default branch (you will usually use this for PRs)"));
        assert!(sys.contains("root of the workspace"));
        assert!(!sys.contains("DeepSeek Harness"));
        assert!(sys.contains("DeepSeek"));
        assert!(!sys.contains("x-anthropic-billing-header"));
        assert!(!sys.contains("cc_entrypoint="));
        assert!(!sys.contains("11128"));
        assert!(sys.contains("11-128"));

        let user_parts = msgs[1]["content"].as_array().unwrap();
        assert_eq!(user_parts.len(), 2, "reasoning_text 必须被剔除");
        let user_text = user_parts[0]["text"].as_str().unwrap();
        assert!(
            user_text.contains("workspace root"),
            "非 system 消息中的 workspace root 必须原样保留"
        );
        assert!(!user_text.contains("11128"));
        assert!(user_text.contains("11-128"));
        assert_eq!(
            user_parts[1]["image_url"],
            json!({ "url": "https://example.com/a.png" })
        );

        // Global without system head -> prepends fallback system; tool_choice: none removes tools
        let mut gl_body = json!({
            "model": "hy4flash-free",
            "tool_choice": "none",
            "tools": [{"type": "function"}],
            "functions": [{"name": "foo"}],
            "messages": [
                { "role": "user", "content": "hi" }
            ]
        });
        sanitize_chat_body(&mut gl_body, true);
        assert!(gl_body.get("tool_choice").is_none());
        assert!(gl_body.get("tools").is_none());
        assert!(gl_body.get("functions").is_none());
        let gl_msgs = gl_body["messages"].as_array().unwrap();
        assert_eq!(gl_msgs.len(), 2);
        assert_eq!(gl_msgs[0]["role"], json!("system"));
        assert_eq!(gl_msgs[0]["content"], json!("You are a helpful assistant."));
    }

    #[test]
    fn classify_error_guards_http200_null_choices_and_dual_11140_semantics() {
        // HTTP 200 正常补全正文即便包含 " 11140 " 也绝不可误判
        let valid_completion = r#"{"id":"cmpl_1","object":"chat.completion","choices":[{"message":{"content":"错误码 11140 表示风控"}}]}"#;
        assert!(classify_workbuddy_error("wb-1", 200, valid_completion).is_none());

        let valid_chunk = r#"{"id":"cmpl_2","object":"chat.completion.chunk","choices":[{"delta":{"content":" 11140 "}}]}"#;
        assert!(classify_workbuddy_error("wb-1", 200, valid_chunk).is_none());

        // HTTP 200 + choices: null + code: 11140 必须被捕获，绝不能放行！
        let null_choices_ban = r#"{"code":11140,"msg":"request illegal","choices":null}"#;
        let e_ban = classify_workbuddy_error("wb-1", 200, null_choices_ban).unwrap();
        assert_eq!(e_ban.kind, UpstreamKind::Quota);
        assert!(e_ban.reset_at_ms.unwrap() >= now_unix_ms() + 80_000_000);

        // 11140 软限流文案 → RateLimit (60s 冷却，绝非 24h 封禁)
        let soft_11140 = r#"{"code":11140,"msg":"The model provider is rate-limiting requests. Please wait.","choices":null}"#;
        let e_soft = classify_workbuddy_error("wb-1", 200, soft_11140).unwrap();
        assert_eq!(e_soft.kind, UpstreamKind::RateLimit);
        let reset_delta_ms = e_soft.reset_at_ms.unwrap() - now_unix_ms();
        assert!(reset_delta_ms > 0 && reset_delta_ms <= 120_000);

        // 11128 / 12153 / 6020 / 6021 / 6022
        assert_eq!(
            classify_workbuddy_error("wb-1", 400, r#"{"code":11128,"msg":"blocked"}"#)
                .unwrap()
                .kind,
            UpstreamKind::BadRequest
        );
        let e_12153 =
            classify_workbuddy_error("wb-1", 401, r#"{"code":12153,"msg":"session dead"}"#)
                .unwrap();
        assert_eq!(e_12153.kind, UpstreamKind::Auth);
        assert_eq!(e_12153.status, 401);

        for qcode in [6020, 6021, 6022] {
            let body = format!(r#"{{"code":{qcode},"msg":"capacity queue"}}"#);
            assert_eq!(
                classify_workbuddy_error("wb-1", 429, &body).unwrap().kind,
                UpstreamKind::RateLimit
            );
        }
    }

    #[test]
    fn jwt_exp_and_non_jwt_expires_at_and_legacy_alias_work() {
        let expired_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u1","exp":1000}"#);
        let expired_jwt = format!("hdr.{expired_payload}.sig");
        assert_eq!(jwt_exp_unix(&expired_jwt), Some(1000));
        assert!(is_token_expired(&expired_jwt, 0));

        let valid_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u1","exp":4102444800}"#);
        let valid_jwt = format!("hdr.{valid_payload}.sig");
        assert!(!is_token_expired(&valid_jwt, 120));

        // 非 JWT 令牌回退检查 expiresAt
        let non_jwt_expired = json!({
            "accessToken": "opaque_token_abc",
            "expiresAt": 1000
        })
        .to_string();
        assert!(is_token_expired(&non_jwt_expired, 0));
        let non_jwt_valid = json!({
            "accessToken": "opaque_token_abc",
            "expiresAt": 4102444800i64
        })
        .to_string();
        assert!(!is_token_expired(&non_jwt_valid, 120));

        assert_eq!(rewrite_legacy_model("hy3"), "hy4flash-free");
        assert_eq!(rewrite_legacy_model("hy4-preview-f"), "hy4flash-free");
        assert_eq!(
            rewrite_legacy_model("claude-sonnet-4-6"),
            "claude-sonnet-4-6"
        );
    }

    #[tokio::test]
    async fn workbuddy_credentials_jwt_exp_wins_and_refresh_if_due_respects_anti_ban_guard() {
        let valid_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u_jwt","exp":4102444800}"#);
        let valid_jwt = format!("hdr.{valid_payload}.sig");
        let raw_json = json!({
            "accessToken": valid_jwt,
            "refreshToken": "rt_valid_1",
            "uid": "u_jwt",
            "deviceId": "dev_1",
            "realm": "cn",
            "clientSurface": "codebuddy-ide",
            "expiresAt": 0
        })
        .to_string();

        let creds = WorkBuddyCredentials::parse(&raw_json);
        assert_eq!(creds.access_token, valid_jwt);
        assert_eq!(creds.refresh_token.as_deref(), Some("rt_valid_1"));
        assert_eq!(creds.client_surface.as_deref(), Some("codebuddy-ide"));
        assert_eq!(
            creds.effective_surface(),
            WorkBuddyClientSurface::CodeBuddyIde
        );
        assert_eq!(creds.expires_at, Some(4_102_444_800));
        assert!(creds.has_refresh_token());
        assert!(!is_due_for_refresh(&creds, 120, now_unix_secs()));

        let stored = creds.to_stored_json();
        let reparsed = WorkBuddyCredentials::parse(&stored);
        assert_eq!(reparsed.client_surface.as_deref(), Some("codebuddy-ide"));

        let db = std::sync::Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let res = refresh_if_due(
            "wb-anti-ban",
            &raw_json,
            "https://copilot.tencent.com",
            &secrets,
            120,
        )
        .await
        .unwrap();
        assert!(res.is_none(), "有效未临期 JWT 绝不可触发刷新");
    }

    #[test]
    fn refresh_headers_have_plugin_source_and_no_chat_only_headers() {
        let raw_json = json!({
            "accessToken": "wb_acc_999",
            "refreshToken": "wb_rt_888",
            "uid": 123456789u64,
            "deviceId": "dev_xyz_01",
            "enterpriseId": "ent_77",
            "realm": "intl",
            "clientSurface": "workbuddy"
        })
        .to_string();

        let creds = WorkBuddyCredentials::parse(&raw_json);
        assert_eq!(creds.uid.as_deref(), Some("123456789"));
        assert_eq!(creds.device_id.as_deref(), Some("dev_xyz_01"));
        assert_eq!(
            creds.effective_surface(),
            WorkBuddyClientSurface::WorkBuddyDesktop
        );

        let ref_hdrs = build_refresh_headers(
            super::super::WORKBUDDY_DEFAULT_BASE_URL_INTL,
            &raw_json,
            &creds,
            "wb_rt_888",
        );
        assert_eq!(
            header_val(&ref_hdrs, "Authorization"),
            Some("Bearer wb_acc_999")
        );
        assert_eq!(header_val(&ref_hdrs, "X-Refresh-Token"), Some("wb_rt_888"));
        assert_eq!(
            header_val(&ref_hdrs, "X-Auth-Refresh-Source"),
            Some("plugin")
        );
        assert_eq!(header_val(&ref_hdrs, "X-Domain"), Some("www.workbuddy.ai"));
        assert_eq!(header_val(&ref_hdrs, "X-Enterprise-Id"), Some("ent_77"));
        assert_eq!(header_val(&ref_hdrs, "X-Tenant-Id"), Some("ent_77"));
        assert_eq!(header_val(&ref_hdrs, "X-Device-Id"), Some("dev_xyz_01"));
        assert_eq!(
            header_val(&ref_hdrs, "User-Agent"),
            Some(DESKTOP_DAEMON_UA_INTL)
        );
        assert!(header_val(&ref_hdrs, "X-Agent-Intent").is_none());
        assert!(header_val(&ref_hdrs, "X-Conversation-ID").is_none());
        assert!(header_val(&ref_hdrs, "X-Stainless-Lang").is_none());

        // 反吊销护栏：即使调用方传入 600s，也必须严格钳制在 <= 180s
        let exp = now_unix_secs() + 300;
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"uid":42,"exp":{exp}}}"#));
        let jwt = format!("hdr.{payload}.sig");
        let creds_300 = WorkBuddyCredentials::parse(
            &json!({"accessToken": jwt, "refreshToken": "rt"}).to_string(),
        );
        assert!(
            !is_due_for_refresh(&creds_300, 600, now_unix_secs()),
            "剩余 300s 时即便传入 margin=600 也必须钳制到 180s 而拒绝提前刷新"
        );
    }

    #[test]
    fn local_workbuddy_multi_account_discovery_and_encrypted_info_and_safe_resync() {
        let tmp = std::env::temp_dir().join(format!("wb-local-test-{}", Uuid::new_v4().simple()));
        let auth_dir = tmp.join(".workbuddy").join("auth");
        let cli_dir = tmp.join(".codebuddy").join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        std::fs::create_dir_all(&cli_dir).unwrap();

        let payload_cn = URL_SAFE_NO_PAD.encode(r#"{"uid":"uid_local_1","exp":4102444800}"#);
        let jwt_cn = format!("hdr.{payload_cn}.sig");
        std::fs::write(
            auth_dir.join("workbuddy-desktop.info"),
            json!({
                "account": { "uid": "uid_local_1" },
                "auth": {
                    "accessToken": encrypt_wb_field_for_test(&jwt_cn),
                    "refreshToken": encrypt_wb_field_for_test("rt_local_1"),
                    "domain": "www.workbuddy.cn",
                    "lastRefreshTime": 2000
                }
            })
            .to_string(),
        )
        .unwrap();
        // Backup file should be skipped
        std::fs::write(
            auth_dir.join("workbuddy-desktop.info.bak"),
            r#"{"accessToken":"should_skip","uid":"uid_bak"}"#,
        )
        .unwrap();

        let payload_gl = URL_SAFE_NO_PAD.encode(r#"{"uid":"uid_local_2","exp":4102444800}"#);
        let jwt_gl = format!("hdr.{payload_gl}.sig");
        std::fs::write(
            cli_dir.join("auth.json"),
            json!({
                "accessToken": jwt_gl,
                "refreshToken": "rt_local_2",
                "uid": "uid_local_2",
                "realm": "global"
            })
            .to_string(),
        )
        .unwrap();

        let all = discover_all_local_workbuddy_in(&[auth_dir.clone(), cli_dir.clone()]);
        assert_eq!(all.len(), 2, "必须同时发现 CN .info 与 Global CLI 两个账号");
        let cn_entry = all
            .iter()
            .find(|(_, c)| c.uid.as_deref() == Some("uid_local_1"))
            .expect("CN encrypted .info account");
        assert_eq!(cn_entry.1.access_token, jwt_cn);
        assert_eq!(cn_entry.1.refresh_token.as_deref(), Some("rt_local_1"));
        assert_eq!(
            cn_entry.1.effective_surface(),
            WorkBuddyClientSurface::WorkBuddyDesktop
        );

        let gl_entry = all
            .iter()
            .find(|(_, c)| c.uid.as_deref() == Some("uid_local_2"))
            .expect("Global CLI account");
        assert_eq!(
            gl_entry.1.effective_surface(),
            WorkBuddyClientSurface::CodeBuddyCli
        );

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let unrelated = KeyProvider {
            id: "wb-other".into(),
            name: "WorkBuddy-账号2".into(),
            website: None,
            base_url: super::super::WORKBUDDY_DEFAULT_BASE_URL_CN.into(),
            api_format: ApiFormat::Workbuddy,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let cur_other = WorkBuddyCredentials::parse(r#"{"accessToken":"old","uid":"uid_other_9"}"#);
        assert!(
            try_resync_local_workbuddy_in(
                &[auth_dir.clone(), cli_dir.clone()],
                &secrets,
                &unrelated,
                &cur_other
            )
            .is_none(),
            "严禁覆盖不同 uid 的无关多账号"
        );

        let matching = KeyProvider {
            id: "wb-match".into(),
            name: "WorkBuddy-自定义名".into(),
            ..unrelated.clone()
        };
        let cur_match = WorkBuddyCredentials::parse(r#"{"accessToken":"old","uid":"uid_local_2"}"#);
        assert!(
            try_resync_local_workbuddy_in(
                &[auth_dir.clone(), cli_dir.clone()],
                &secrets,
                &matching,
                &cur_match
            )
            .is_some(),
            "同 uid 的第二个本机账号也必须支持安全热同步"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn mock_origin_oauth_login_flow_pending_then_completed() {
        use axum::extract::State;
        use axum::http::{HeaderMap, Uri};
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        #[derive(Clone)]
        struct MockState {
            poll_hits: Arc<AtomicUsize>,
            account_hits: Arc<AtomicUsize>,
            token_had_x_domain: Arc<AtomicUsize>,
        }

        let st = MockState {
            poll_hits: Arc::new(AtomicUsize::new(0)),
            account_hits: Arc::new(AtomicUsize::new(0)),
            token_had_x_domain: Arc::new(AtomicUsize::new(0)),
        };

        let app = Router::new()
            .route(
                "/v2/plugin/auth/state",
                post(|uri: Uri| async move {
                    assert_eq!(uri.query(), Some("platform=CLI"));
                    Json(json!({
                        "code": 0,
                        "data": {
                            "state": "st_mock_123",
                            "authUrl": "https://www.codebuddy.cn/login?state=st_mock_123"
                        }
                    }))
                }),
            )
            .route(
                "/v2/plugin/auth/token",
                get(
                    |State(s): State<MockState>, headers: HeaderMap, uri: Uri| async move {
                        assert_eq!(uri.query(), Some("state=st_mock_123"));
                        if headers.contains_key("x-domain") {
                            s.token_had_x_domain.fetch_add(1, Ordering::SeqCst);
                        }
                        let hit = s.poll_hits.fetch_add(1, Ordering::SeqCst);
                        if hit == 0 {
                            Json(json!({ "code": 11217, "msg": "waiting for login" }))
                        } else {
                            let jwt_payload =
                                URL_SAFE_NO_PAD.encode(r#"{"sub":"u_oauth_7","exp":4102444800}"#);
                            Json(json!({
                                "code": 0,
                                "data": {
                                    "accessToken": format!("hdr.{jwt_payload}.sig"),
                                    "refreshToken": "rt_oauth_7",
                                    "expiresIn": 7200,
                                    "domain": "www.codebuddy.cn"
                                }
                            }))
                        }
                    },
                ),
            )
            .route(
                "/v2/plugin/account",
                get(|State(s): State<MockState>| async move {
                    let hit = s.account_hits.fetch_add(1, Ordering::SeqCst);
                    if hit == 0 {
                        // First call returns 12151 (account not ready) -> must retry!
                        Json(json!({ "code": 12151, "msg": "not ready" }))
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "uid": "uid_acct_77",
                                "nickname": "Alice",
                                "enterpriseId": "ent_999"
                            }
                        }))
                    }
                }),
            )
            .with_state(st.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let started = start_oauth_login("cn", Some("codebuddy-cli"), None, Some(&base))
            .await
            .expect("start oauth");
        assert_eq!(started.state, "st_mock_123");
        assert!(started.auth_url.contains("version=5.13.1"));
        assert_eq!(started.client_surface, "codebuddy-cli");
        assert_eq!(started.realm, "cn");

        // Poll 1 -> 11217 Pending
        let p1 = poll_oauth_login(
            &started.state,
            &started.realm,
            Some(&started.client_surface),
            &started.base_url,
            None,
        )
        .await
        .expect("poll 1");
        assert!(matches!(p1, WorkBuddyOAuthPoll::Pending));

        // Poll 2 -> Completed + /v2/plugin/account (after 12151 retry)
        let p2 = poll_oauth_login(
            &started.state,
            &started.realm,
            Some(&started.client_surface),
            &started.base_url,
            None,
        )
        .await
        .expect("poll 2");
        let WorkBuddyOAuthPoll::Completed {
            credentials,
            display_name,
            base_url: out_base,
        } = p2
        else {
            panic!("expected Completed");
        };
        assert_eq!(out_base, base);
        assert_eq!(display_name.as_deref(), Some("Alice"));
        assert_eq!(credentials.uid.as_deref(), Some("uid_acct_77"));
        assert_eq!(credentials.enterprise_id.as_deref(), Some("ent_999"));
        assert_eq!(credentials.refresh_token.as_deref(), Some("rt_oauth_7"));
        assert_eq!(credentials.domain.as_deref(), Some("www.codebuddy.cn"));
        assert_eq!(
            credentials.effective_surface(),
            WorkBuddyClientSurface::CodeBuddyCli
        );
        assert_eq!(
            st.token_had_x_domain.load(Ordering::SeqCst),
            0,
            "auth/token 轮询严禁发送 X-Domain 头"
        );
        assert_eq!(st.account_hits.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[test]
    fn parses_v3_config_enterprise_models_and_openai_models() {
        let v3_cn = json!({
            "code": 0,
            "data": {
                "models": [
                    {"id": "auto", "disabled": false},
                    {"id": "default-model", "disabled": false},
                    {"id": "hy4flash-free", "disabled": false},
                    {"id": "retired-model", "disabled": true},
                    {"id": "deepseek-v4.1-flash", "disabled": false},
                    {"id": "hy4flash-free", "disabled": false}
                ]
            }
        });
        assert_eq!(
            parse_config_models(&v3_cn),
            vec![
                "hy4flash-free".to_string(),
                "deepseek-v4.1-flash".to_string()
            ]
        );

        let ent_cfg = json!({
            "code": 0,
            "data": [
                {"id": "ent-claude-4", "tags": ["chat", "reasoning"], "disabled": false},
                {"id": "ent-embed-1", "tags": ["embedding"], "disabled": false},
                {"id": "ent-disabled", "tags": ["chat"], "disabled": true},
                {"id": "nes-fast", "tags": ["chat"], "disabled": false}
            ]
        });
        assert_eq!(
            parse_enterprise_config_models(&ent_cfg),
            vec!["ent-claude-4".to_string()]
        );

        let v3_err = json!({"code": 12153, "data": {"models": [{"id": "hy4std"}]}});
        assert!(parse_config_models(&v3_err).is_empty());

        let openai_v2 = json!({
            "data": [
                {"id": "fast-model"},
                {"id": "gpt-6.2-astra"},
                {"id": "auto"}
            ]
        });
        assert_eq!(
            parse_config_models(&openai_v2),
            vec!["fast-model".to_string(), "gpt-6.2-astra".to_string()]
        );

        assert_eq!(
            seed_models_for_base_url("https://copilot.tencent.com"),
            CN_SEED_MODELS
        );
        assert_eq!(
            seed_models_for_base_url("https://www.workbuddy.ai"),
            INTL_SEED_MODELS
        );
    }

    #[test]
    fn empty_access_token_with_refresh_token_is_expired_and_conv_id_sticky() {
        let only_rt = json!({
            "accessToken": "",
            "refreshToken": "rt_only_valid",
            "uid": "u9"
        })
        .to_string();
        assert!(
            is_token_expired(&only_rt, 120),
            "空 accessToken 且有 refreshToken 必须返回 expired=true 以触发请求期首刷"
        );

        let hdrs = build_headers_for_scope_with_conv(
            "https://copilot.tencent.com",
            "wb_tok::u1",
            None,
            Some("sticky-conv-uuid-1234"),
        );
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "X-Conversation-ID" && v == "sticky-conv-uuid-1234"));
    }

    #[tokio::test]
    async fn workbuddy_sse_200_refresh_rotation_and_tool_args_json_preserved() {
        // 1. HTTP 200 正常 SSE 流含错误码正文不得误报错误
        let ok_sse = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{\"content\":\"code=11140 \\\"code\\\":14018\"}}]}\n\ndata: [DONE]\n\n";
        assert!(classify_workbuddy_error("wb-1", 200, ok_sse).is_none());

        // HTTP 200 SSE 错误帧仍能被捕获
        let err_sse = "data: {\"code\":11140,\"msg\":\"restricted\"}\n\n";
        let err = classify_workbuddy_error("wb-1", 200, err_sse).unwrap();
        assert_eq!(err.kind, UpstreamKind::Quota);

        // 2. tool_calls arguments 中的指纹脱敏不能吞掉 JSON 的 `"`、`}`、`\`
        let mut body = json!({
            "model": "glm-5.3",
            "messages": [{
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "run",
                        "arguments": "{\"cmd\":\"x-anthropic-billing-header:abc; cc_ver=1.2\\nnext\"}"
                    }
                }]
            }]
        });
        sanitize_chat_body(&mut body, false);
        let cleaned_args = body["messages"][0]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let parsed_args: Value = serde_json::from_str(cleaned_args)
            .expect("tool_calls arguments must remain valid JSON after sanitization");
        assert_eq!(parsed_args["cmd"].as_str().unwrap(), "\nnext");

        // 3. refresh_if_due 锁内发现并发协程已轮换出未过期令牌时，必须返回 Ok(Some(latest_raw))
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let stale_raw = json!({
            "accessToken": "wb_stale",
            "refreshToken": "rt_stale",
            "expiresAt": 1000
        })
        .to_string();
        let rotated_raw = json!({
            "accessToken": "wb_rotated",
            "refreshToken": "rt_rotated",
            "expiresAt": 4_102_444_800i64
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, "wb-rot-1", &rotated_raw).unwrap();
        let out = refresh_if_due("wb-rot-1", &stale_raw, "http://127.0.0.1:1", &secrets, 120)
            .await
            .unwrap();
        assert_eq!(out.as_deref(), Some(rotated_raw.as_str()));
    }

    #[test]
    fn classify_workbuddy_error_catches_12153_after_empty_or_zero_code_sse_chunk() {
        let sse_after_empty = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[]}\n\ndata: {\"code\":12153,\"msg\":\"session expired\"}\n\n";
        let err1 = classify_workbuddy_error("wb-1", 200, sse_after_empty)
            .expect("must catch 12153 after empty choices chunk");
        assert_eq!(err1.kind, UpstreamKind::Auth);
        assert_eq!(err1.status, 401);

        let sse_after_zero =
            "event: message\ndata: {\"code\":0,\"msg\":\"ok\"}\n\ndata: {\"code\":12153,\"msg\":\"session expired\"}\n\n";
        let err2 = classify_workbuddy_error("wb-1", 200, sse_after_zero)
            .expect("must catch 12153 after code:0 chunk");
        assert_eq!(err2.kind, UpstreamKind::Auth);
        assert_eq!(err2.status, 401);

        let normal_sse =
            "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{\"content\":\"错误码 12153\"}}]}\n\ndata: [DONE]\n\n";
        assert!(classify_workbuddy_error("wb-1", 200, normal_sse).is_none());
    }
}
