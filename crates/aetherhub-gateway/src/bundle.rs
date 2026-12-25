//! 跨平台统一 JSON 账号凭证包（导入 / 导出 / 自动嗅探分拣 / 自动入通道）与本机局域网 IP 探测。
//!
//! 设计目标：
//! 1. **免选平台、全生态通吃导入**：自动识别 `aetherhub-accounts` 原生包、`sub2api-data` / `sub2api-bundle`、
//!    `CLIProxyAPI` (`auth-dir/*.json`)、官方客户端原生登录文件（`~/.codex/auth.json`、`~/.claude/.credentials.json`）、
//!    JSON 数组、NDJSON 以及多行混合文本；
//! 2. **全平台对称导出**：支持把本地已登录的 ChatGPT / Claude / Antigravity / Kiro / Qoder /
//!    ZCode / Gemini-Web / Cursor / API 供应商一键导出为 `aetherhub-accounts` 或 `sub2api-data` 兼容 JSON；
//! 3. **导完即用**：开启 `auto_channel`（默认 `true`）时，自动为新导入账号所属平台创建或并入同名通道、
//!    修正未就绪的默认通道，并立即热重建网关内存路由表。

use crate::bundle_guard::{
    self, canonical_platform_name, AuditItemStatus, BundleInspectResult, ExistingCredInfo,
    ExistingCredSnapshot, GuardOptions, PreparedPayload,
};
use crate::service::{ChannelInput, ChannelPatch, GatewayService};
use aetherhub_accounts::NewAccount;
use aetherhub_core::{now_iso, AppError, Result};
use aetherhub_qoder::QoderBackend;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
use aetherhub_store::keys::{
    account_secret, antigravity_secret, chatgpt_secret, claude_secret, key_provider_secret,
    kiro_secret, qoder_secret, zcode_secret, AccountSecret, AntigravitySecret, ChatGptSecret,
    ClaudeSecret, KiroSecret, QoderSecret, ZcodeSecret,
};
use aetherhub_zcode::ZcodeProvider;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const NEXUS_BUNDLE_TYPE: &str = "aetherhub-accounts";
pub const SUB2API_BUNDLE_TYPE: &str = "sub2api-data";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BundleFormat {
    #[default]
    Nexus,
    Sub2api,
    /// `CLIProxyAPI` `auth-dir/*.json` 扁平格式（单账号直接输出 JSON 对象，多账号输出数组）。
    #[serde(rename = "cliproxy")]
    CliProxy,
    /// Codex CLI 官方 `~/.codex/auth.json` 格式（仅导出 ChatGPT / Codex 账号）。
    CodexAuth,
}

impl BundleFormat {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("sub2api" | "sub2api-data" | "sub2api_data") => Self::Sub2api,
            Some("cliproxy" | "cpa" | "cliproxyapi") => Self::CliProxy,
            Some("codex_auth" | "codex-auth" | "auth.json" | "codex") => Self::CodexAuth,
            _ => Self::Nexus,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleExportOptions {
    #[serde(default)]
    pub format: BundleFormat,
    /// 可选平台过滤（如 `["chatgpt", "claude"]`）；为空则导出全部平台。
    #[serde(default)]
    pub platforms: Vec<String>,
    /// 可选账号 ID 过滤；为空则导出所选平台全部账号。
    #[serde(default)]
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleExportResult {
    pub format: BundleFormat,
    pub total: usize,
    pub by_platform: BTreeMap<String, usize>,
    /// 是否包含单次轮换（Single-Use Rotation）的 ChatGPT OAuth `refresh_token`。
    pub has_single_use_refresh: bool,
    /// 格式化后的 JSON 字符串（可直接写入 `.json` 文件或经管道传输）。
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImportOptions {
    pub text: String,
    /// 可选平台提示（如 `"chatgpt"`）；留空或 `"auto"` 则按内容自动嗅探分拣。
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// 导入成功后是否自动创建/并入对应平台通道并热刷新网关（默认 `true`；安全模式开启时不主动参战）。
    #[serde(default = "default_true")]
    pub auto_channel: bool,
    /// 安全模式：新导入账号默认保持停用状态（等绑好独立代理节点后再启用，彻底防未隔离裸奔封号）。
    #[serde(default)]
    pub safe_disabled: bool,
    /// 防降级覆盖保护（默认 `true`）：库里已有更新/更健康的凭证时拒绝被旧凭证降级覆盖。
    #[serde(default = "default_true")]
    pub protect_existing: bool,
    /// 放行已过期且无 refresh_token 的令牌（默认 `false`：直接拦截防 401 撞库）。
    #[serde(default)]
    pub allow_expired: bool,
    /// 可选预设代理节点 ID（支持 `"__auto__"` 自动均衡分配到启用中的代理节点）。
    #[serde(default)]
    pub proxy_node_id: Option<String>,
    /// 是否自动为新导入账号生成并锁定独立 64 位固定机器码（默认 `true`）。
    #[serde(default = "default_true")]
    pub auto_pin_machine_id: bool,
}

impl Default for BundleImportOptions {
    fn default() -> Self {
        Self {
            text: String::new(),
            platform: None,
            note: None,
            auto_channel: true,
            safe_disabled: false,
            protect_existing: true,
            allow_expired: false,
            proxy_node_id: None,
            auto_pin_machine_id: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformImportStats {
    pub accepted: usize,
    pub failed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImportResult {
    pub accepted: usize,
    pub failed: usize,
    #[serde(default)]
    pub repaired: usize,
    #[serde(default)]
    pub blocked: usize,
    #[serde(default)]
    pub protected: usize,
    #[serde(default)]
    pub duplicates_merged: usize,
    pub by_platform: BTreeMap<String, PlatformImportStats>,
    pub ensured_channels: Vec<String>,
    pub default_channel: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repairs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// 探测本机可用于局域网设备访问的 IPv4 地址（不发送任何实际网络包）。
pub fn local_lan_ipv4s() -> Vec<String> {
    let mut found = BTreeSet::new();
    for probe in ["198.18.0.1:80", "8.8.8.8:80", "114.114.114.114:80"] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    let ip = v4.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                        found.insert(ip.to_string());
                    }
                }
            }
        }
    }
    found.into_iter().collect()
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

impl GatewayService {
    /// 导出跨平台明文 JSON 凭证包（支持 `aetherhub-accounts` 原生格式或 `sub2api-data` 兼容格式）。
    pub fn export_bundle(&self, opts: BundleExportOptions) -> Result<BundleExportResult> {
        let want_platform = |p: &str| -> bool {
            opts.platforms.is_empty()
                || opts
                    .platforms
                    .iter()
                    .any(|w| canonical_platform_name(w).unwrap_or(w.trim()) == p)
        };
        let want_id =
            |id: &str| -> bool { opts.ids.is_empty() || opts.ids.iter().any(|w| w.trim() == id) };

        let mut accounts_json: Vec<Value> = Vec::new();
        let mut by_platform: BTreeMap<String, usize> = BTreeMap::new();
        let mut has_single_use_refresh = false;
        let is_sub2api = opts.format == BundleFormat::Sub2api;
        let is_cliproxy = opts.format == BundleFormat::CliProxy;
        let is_codex_auth = opts.format == BundleFormat::CodexAuth;
        let want_platform = |p: &str| -> bool {
            if is_codex_auth && p != "chatgpt" {
                return false;
            }
            want_platform(p)
        };

        let mut push_acct = |plat: &str, entry: Value| {
            *by_platform.entry(plat.to_string()).or_insert(0) += 1;
            accounts_json.push(entry);
        };

        // 1. ChatGPT
        if want_platform("chatgpt") {
            for a in self.chatgpt.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let id_token = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::IdToken))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                if refresh.is_some() {
                    has_single_use_refresh = true;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(v) = id_token {
                    creds.insert("id_token".into(), Value::String(v));
                }
                creds.insert(
                    "chatgpt_account_id".into(),
                    Value::String(a.account_ref.clone()),
                );

                let name = a.email.clone().unwrap_or_else(|| a.account_ref.clone());
                if is_codex_auth {
                    let mut tokens = Map::new();
                    if let Some(v) = creds.get("id_token").cloned() {
                        tokens.insert("id_token".into(), v);
                    }
                    if let Some(v) = creds.get("access_token").cloned() {
                        tokens.insert("access_token".into(), v);
                    }
                    if let Some(v) = creds.get("refresh_token").cloned() {
                        tokens.insert("refresh_token".into(), v);
                    }
                    tokens.insert("account_id".into(), Value::String(a.account_ref.clone()));
                    push_acct(
                        "chatgpt",
                        json!({
                            "auth_mode": "chatgpt",
                            "OPENAI_API_KEY": Value::Null,
                            "tokens": tokens,
                            "last_refresh": now_iso(),
                        }),
                    );
                } else if is_cliproxy {
                    let mut entry = Map::new();
                    entry.insert("type".into(), Value::String("codex".into()));
                    if let Some(ref email) = a.email {
                        entry.insert("email".into(), Value::String(email.clone()));
                    }
                    entry.insert("account_id".into(), Value::String(a.account_ref.clone()));
                    if let Some(v) = creds.get("access_token").cloned() {
                        entry.insert("access_token".into(), v);
                    }
                    if let Some(v) = creds.get("refresh_token").cloned() {
                        entry.insert("refresh_token".into(), v);
                    }
                    if let Some(v) = creds.get("id_token").cloned() {
                        entry.insert("id_token".into(), v);
                    }
                    push_acct("chatgpt", Value::Object(entry));
                } else if is_sub2api {
                    push_acct(
                        "chatgpt",
                        json!({
                            "name": name,
                            "notes": a.note,
                            "platform": "openai",
                            "type": "oauth",
                            "credentials": creds,
                            "extra": { "email": a.email, "plan_type": a.plan_type },
                            "concurrency": 2,
                            "priority": 1,
                        }),
                    );
                } else {
                    push_acct(
                        "chatgpt",
                        json!({
                            "platform": "chatgpt",
                            "type": "oauth",
                            "name": name,
                            "email": a.email,
                            "plan": a.plan_type,
                            "enabled": a.enabled,
                            "note": a.note,
                            "credentials": creds,
                        }),
                    );
                }
            }
        }

        // 2. Claude
        if want_platform("claude") {
            for a in self.claude.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let api_key = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() && api_key.is_none() {
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(v) = api_key {
                    creds.insert("api_key".into(), Value::String(v));
                }
                creds.insert("account_uuid".into(), Value::String(a.account_ref.clone()));
                if let Some(ref em) = a.email {
                    creds.insert("email".into(), Value::String(em.clone()));
                }
                let s2a_type = match a.auth_mode.as_str() {
                    "setup_token" => "setup-token",
                    "api_key" => "apikey",
                    _ => "oauth",
                };
                if is_sub2api {
                    push_acct(
                        "claude",
                        json!({
                            "name": a.label,
                            "notes": a.note,
                            "platform": "anthropic",
                            "type": s2a_type,
                            "credentials": creds,
                            "extra": { "email": a.email, "plan": a.plan_type },
                            "concurrency": 2,
                            "priority": 1,
                        }),
                    );
                } else {
                    push_acct(
                        "claude",
                        json!({
                            "platform": "claude",
                            "type": a.auth_mode.as_str(),
                            "name": a.label,
                            "email": a.email,
                            "plan": a.plan_type,
                            "enabled": a.enabled,
                            "note": a.note,
                            "credentials": creds,
                        }),
                    );
                }
            }
        }

        // 3. Antigravity
        if want_platform("antigravity") {
            for a in self.antigravity.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Refresh))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(ref pid) = a.project_id {
                    creds.insert("project_id".into(), Value::String(pid.clone()));
                }
                if let Some(ref em) = a.email {
                    creds.insert("email".into(), Value::String(em.clone()));
                }
                if is_cliproxy {
                    let mut entry = Map::new();
                    entry.insert("type".into(), Value::String("antigravity".into()));
                    if let Some(ref em) = a.email {
                        entry.insert("email".into(), Value::String(em.clone()));
                    }
                    if let Some(ref pid) = a.project_id {
                        entry.insert("project_id".into(), Value::String(pid.clone()));
                    }
                    if let Some(v) = creds.get("access_token").cloned() {
                        entry.insert("access_token".into(), v);
                    }
                    if let Some(v) = creds.get("refresh_token").cloned() {
                        entry.insert("refresh_token".into(), v);
                    }
                    push_acct("antigravity", Value::Object(entry));
                } else if is_sub2api {
                    push_acct(
                        "antigravity",
                        json!({
                            "name": a.label,
                            "notes": a.note,
                            "platform": "antigravity",
                            "type": "oauth",
                            "credentials": creds,
                            "extra": { "email": a.email, "project_id": a.project_id, "tier": a.tier },
                            "concurrency": 3,
                            "priority": 1,
                        }),
                    );
                } else {
                    push_acct(
                        "antigravity",
                        json!({
                            "platform": "antigravity",
                            "type": "oauth",
                            "name": a.label,
                            "email": a.email,
                            "project_id": a.project_id,
                            "tier": a.tier,
                            "enabled": a.enabled,
                            "note": a.note,
                            "credentials": creds,
                        }),
                    );
                }
            }
        }

        // 4. Kiro
        if want_platform("kiro") {
            for a in self.kiro.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let client_id = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::ClientId))?
                    .map(|s| s.expose().to_string());
                let client_secret = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::ClientSecret))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(v) = client_id {
                    creds.insert("client_id".into(), Value::String(v));
                }
                if let Some(v) = client_secret {
                    creds.insert("client_secret".into(), Value::String(v));
                }
                if let Some(ref arn) = a.stored_profile_arn() {
                    creds.insert("profileArn".into(), Value::String(arn.clone()));
                }
                if let Some(ref m) = a.auth_method {
                    creds.insert("authMethod".into(), Value::String(m.clone()));
                }
                if let Some(ref em) = a.email {
                    creds.insert("email".into(), Value::String(em.clone()));
                }
                push_acct(
                    "kiro",
                    json!({
                        "platform": "kiro",
                        "type": "oauth",
                        "name": a.label,
                        "email": a.email,
                        "enabled": a.enabled,
                        "note": a.note,
                        "notes": a.note,
                        "credentials": creds,
                    }),
                );
            }
        }

        // 5. Qoder
        if want_platform("qoder") {
            for a in self.qoder.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let pat = self
                    .secrets
                    .get(&qoder_secret(&a.id, QoderSecret::Pat))?
                    .map(|s| s.expose().to_string());
                let Some(pat) = pat else { continue };
                push_acct(
                    "qoder",
                    json!({
                        "platform": "qoder",
                        "type": "pat",
                        "name": a.label,
                        "email": a.email,
                        "backend": a.backend.as_str(),
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": {
                            "pat": pat,
                            "backend": a.backend.as_str(),
                        },
                    }),
                );
            }
        }

        // 7. ZCode
        if want_platform("zcode") {
            for a in self.zcode.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let api_key = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                let jwt = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::Jwt))?
                    .map(|s| s.expose().to_string());
                if api_key.is_none() && jwt.is_none() {
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = api_key {
                    creds.insert("api_key".into(), Value::String(v));
                }
                if let Some(v) = jwt {
                    creds.insert("access_token".into(), Value::String(v));
                }
                creds.insert("provider".into(), Value::String(a.provider.as_str().into()));
                push_acct(
                    "zcode",
                    json!({
                        "platform": "zcode",
                        "type": a.plan.as_str(),
                        "name": a.label,
                        "provider": a.provider.as_str(),
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": creds,
                    }),
                );
            }
        }

        // 8. Gemini Web
        if want_platform("gemini-web") {
            for a in self.gemini_web.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(cookie) = self.gemini_web.cookie(a.id.as_str()) else {
                    continue;
                };
                push_acct(
                    "gemini-web",
                    json!({
                        "platform": "gemini-web",
                        "type": "cookie",
                        "name": a.label,
                        "email": a.email,
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": {
                            "cookie": cookie.expose(),
                        },
                    }),
                );
            }
        }

        // 9. Cursor
        if want_platform("cursor") {
            for a in self.accounts.repo.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let refresh = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let access = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Access))?
                    .map(|s| s.expose().to_string());
                let api_key = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                let cursor_pw = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::CursorPassword))?
                    .map(|s| s.expose().to_string());
                if refresh.is_none() && access.is_none() && api_key.is_none() {
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(v) = api_key {
                    creds.insert("api_key".into(), Value::String(v));
                }
                if let Some(v) = cursor_pw {
                    creds.insert("cursor_password".into(), Value::String(v));
                }
                push_acct(
                    "cursor",
                    json!({
                        "platform": "cursor",
                        "type": "oauth",
                        "name": a.email,
                        "email": a.email,
                        "note": a.note,
                        "credentials": creds,
                    }),
                );
            }
        }

        // 10. API Key Providers 与全部内置独立号池（WorkBuddy / 豆包 / Amazon Quick / Trae / Loomy / QuWork / 商汤小浣熊 / CodeArts / Kimi Code / CatPaw / Copilot / Qwen Code / iFlow / 百炼 Coding Plan / OpenCode Zen）
        for p in key_providers::list(&self.db)? {
            let plat = p.api_format.builtin_pool_id().unwrap_or("provider");
            if !want_platform(plat) && !(plat != "provider" && want_platform("provider")) {
                continue;
            }
            if !want_id(&p.id) {
                continue;
            }
            let Some(secret) = self.secrets.get(&key_provider_secret(&p.id))? else {
                continue;
            };
            let creds = json!({
                "api_key": secret.expose(),
                "base_url": p.base_url,
                "api_format": p.api_format.as_str(),
                "auth_field": p.auth_field.as_str(),
                "models": p.models,
                "website": p.website,
            });
            if is_sub2api {
                let s2a_plat = if p.api_format == ApiFormat::Anthropic {
                    "anthropic"
                } else {
                    "openai"
                };
                push_acct(
                    plat,
                    json!({
                        "name": p.name,
                        "platform": s2a_plat,
                        "type": "apikey",
                        "credentials": creds,
                        "concurrency": 5,
                        "priority": 1,
                    }),
                );
            } else {
                push_acct(
                    plat,
                    json!({
                        "platform": plat,
                        "type": "apikey",
                        "id": p.id,
                        "name": p.name,
                        "enabled": p.enabled,
                        "credentials": creds,
                    }),
                );
            }
        }

        let total = accounts_json.len();
        let envelope = if is_cliproxy || is_codex_auth {
            if accounts_json.len() == 1 {
                accounts_json.into_iter().next().unwrap()
            } else {
                Value::Array(accounts_json)
            }
        } else if is_sub2api {
            json!({
                "type": SUB2API_BUNDLE_TYPE,
                "version": 1,
                "exported_at": now_iso(),
                "proxies": [],
                "accounts": accounts_json,
            })
        } else {
            json!({
                "type": NEXUS_BUNDLE_TYPE,
                "version": 1,
                "exported_at": now_iso(),
                "accounts": accounts_json,
            })
        };
        let rendered = serde_json::to_string_pretty(&envelope)
            .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))?;

        Ok(BundleExportResult {
            format: opts.format,
            total,
            by_platform,
            has_single_use_refresh,
            json: rendered,
        })
    }

    /// 离线构建本机现有账号的只读凭证快照（不发任何网络请求），供防降级覆盖保护与保留原有启用态使用。
    fn build_existing_cred_snapshot(&self) -> ExistingCredSnapshot {
        let mut snap = ExistingCredSnapshot::new();
        let insert_keys =
            |snap: &mut ExistingCredSnapshot, plat: &str, keys: &[&str], info: ExistingCredInfo| {
                for k in keys {
                    let t = k.trim();
                    if !t.is_empty() {
                        snap.insert(plat, t, info.clone());
                    }
                }
            };

        if let Ok(list) = key_providers::list(&self.db) {
            for p in list {
                let plat = p.api_format.builtin_pool_id().unwrap_or("provider");
                let raw = self
                    .secrets
                    .get(&key_provider_secret(&p.id))
                    .ok()
                    .flatten()
                    .map(|s| s.expose().to_string())
                    .unwrap_or_default();
                let mut jwt_exp = bundle_guard::extract_jwt_exp_unix(&raw);
                let mut has_refresh = false;
                if raw.trim_start().starts_with('{') {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        for k in [
                            "access_token",
                            "accessToken",
                            "token",
                            "id_token",
                            "idToken",
                        ] {
                            if jwt_exp.is_none() {
                                if let Some(s) = v.get(k).and_then(Value::as_str) {
                                    jwt_exp = bundle_guard::extract_jwt_exp_unix(s);
                                }
                            }
                        }
                        has_refresh = v
                            .get("refresh_token")
                            .or_else(|| v.get("refreshToken"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                    }
                }
                let info = ExistingCredInfo {
                    jwt_exp_unix: jwt_exp,
                    has_refresh,
                    enabled: p.enabled,
                };
                insert_keys(&mut snap, plat, &[&p.id, &p.name], info.clone());
                if plat != "provider" {
                    insert_keys(&mut snap, "provider", &[&p.id, &p.name], info);
                }
            }
        }
        if let Ok(list) = self.chatgpt.list() {
            for a in list {
                let access = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Access))
                    .ok()
                    .flatten();
                let refresh = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Refresh))
                    .ok()
                    .flatten();
                let info = ExistingCredInfo {
                    jwt_exp_unix: access
                        .as_ref()
                        .and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: refresh.is_some(),
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> = vec![id_s.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "chatgpt", &keys, info);
            }
        }
        if let Ok(list) = self.claude.list() {
            for a in list {
                let access = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Access))
                    .ok()
                    .flatten();
                let refresh = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Refresh))
                    .ok()
                    .flatten();
                let info = ExistingCredInfo {
                    jwt_exp_unix: access
                        .as_ref()
                        .and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: refresh.is_some(),
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "claude", &keys, info);
            }
        }
        if let Ok(list) = self.antigravity.list() {
            for a in list {
                let access = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Access))
                    .ok()
                    .flatten();
                let refresh = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Refresh))
                    .ok()
                    .flatten();
                let info = ExistingCredInfo {
                    jwt_exp_unix: access
                        .as_ref()
                        .and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: refresh.is_some(),
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "antigravity", &keys, info);
            }
        }
        if let Ok(list) = self.kiro.list() {
            for a in list {
                let access = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Access))
                    .ok()
                    .flatten();
                let refresh = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Refresh))
                    .ok()
                    .flatten();
                let info = ExistingCredInfo {
                    jwt_exp_unix: access
                        .as_ref()
                        .and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: refresh.is_some(),
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "kiro", &keys, info);
            }
        }
        if let Ok(list) = self.qoder.list() {
            for a in list {
                let pat = self
                    .secrets
                    .get(&qoder_secret(&a.id, QoderSecret::Pat))
                    .ok()
                    .flatten();
                let info = ExistingCredInfo {
                    jwt_exp_unix: pat
                        .as_ref()
                        .and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: false,
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                if let Some(ref uid) = a.user_id {
                    keys.push(uid.as_str());
                }
                insert_keys(&mut snap, "qoder", &keys, info);
            }
        }
        if let Ok(list) = self.zcode.list() {
            for a in list {
                let jwt = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::Jwt))
                    .ok()
                    .flatten();
                let api_key = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::ApiKey))
                    .ok()
                    .flatten();
                let tok = jwt.as_ref().or(api_key.as_ref());
                let info = ExistingCredInfo {
                    jwt_exp_unix: tok.and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: false,
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "zcode", &keys, info);
            }
        }
        if let Ok(list) = self.gemini_web.list() {
            for a in list {
                let info = ExistingCredInfo {
                    jwt_exp_unix: None,
                    has_refresh: a.has_refresh,
                    enabled: a.enabled,
                };
                let id_s = a.id.to_string();
                let mut keys: Vec<&str> =
                    vec![id_s.as_str(), a.label.as_str(), a.account_ref.as_str()];
                if let Some(ref em) = a.email {
                    keys.push(em.as_str());
                }
                insert_keys(&mut snap, "gemini-web", &keys, info);
            }
        }
        if let Ok(list) = self.accounts.repo.list() {
            for a in list {
                let refresh = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Refresh))
                    .ok()
                    .flatten();
                let access = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Access))
                    .ok()
                    .flatten();
                let tok = access.as_ref().or(refresh.as_ref());
                let info = ExistingCredInfo {
                    jwt_exp_unix: tok.and_then(|s| bundle_guard::extract_jwt_exp_unix(s.expose())),
                    has_refresh: refresh.is_some(),
                    enabled: a.archived_at.is_none(),
                };
                let id_s = a.id.to_string();
                insert_keys(
                    &mut snap,
                    "cursor",
                    &[id_s.as_str(), a.email.as_str()],
                    info,
                );
            }
        }
        snap
    }

    /// 离线预检与自动修复预览（零落库、零网络请求），供前端在落库前展示识别分布、自动修复明细与拦截危险项。
    pub fn inspect_bundle(&self, opts: BundleImportOptions) -> Result<BundleInspectResult> {
        let raw = opts.text.trim();
        if raw.is_empty() {
            return Err(AppError::invalid("导入内容为空。"));
        }
        let existing = self.build_existing_cred_snapshot();
        let guard_opts = GuardOptions {
            platform_hint: opts.platform,
            safe_disabled: opts.safe_disabled,
            protect_existing: opts.protect_existing,
            allow_expired: opts.allow_expired,
        };
        let batch = bundle_guard::audit_and_sanitize(raw, &guard_opts, &existing);
        Ok(batch.inspect)
    }

    /// 跨平台万能导入：先过 `bundle_guard` 容错清洗 + JWT 真实过期修复 + 指纹去重 + 防降级保护，再安全落库。
    pub async fn import_bundle(&self, opts: BundleImportOptions) -> Result<BundleImportResult> {
        let raw = opts.text.trim();
        if raw.is_empty() {
            return Err(AppError::invalid("导入内容为空。"));
        }
        let global_note = opts
            .note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let clean_proxy = opts
            .proxy_node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let import_proxy_url: Option<String> = match clean_proxy {
            Some(node) if node != "__auto__" => {
                let resolved = aetherhub_store::proxy_nodes::resolved_node_url(&self.db, node)
                    .ok_or_else(|| {
                        AppError::invalid(
                            "所选代理节点不存在或已停用，请先在「线路与体检」中检查节点状态。",
                        )
                    })?;
                Some(resolved)
            }
            _ => None,
        };

        let existing = self.build_existing_cred_snapshot();
        let pre_sub_ids = self.collect_subscription_account_ids();
        // 在导入落库前先快照已绑定代理的 `(platform, account_id)`，防止指定 `proxy_node_id` 时误覆盖老账号已有代理线路。
        let pre_bound_accounts: std::collections::HashSet<(String, String)> =
            aetherhub_store::proxy_nodes::list_bindings(&self.db)
                .into_iter()
                .map(|b| {
                    (
                        b.platform.trim().to_ascii_lowercase(),
                        b.account_id.trim().to_string(),
                    )
                })
                .collect();
        let guard_opts = GuardOptions {
            platform_hint: opts.platform.clone(),
            safe_disabled: opts.safe_disabled,
            protect_existing: opts.protect_existing,
            allow_expired: opts.allow_expired,
        };
        let batch = bundle_guard::audit_and_sanitize(raw, &guard_opts, &existing);

        let mut result = BundleImportResult {
            repaired: batch.inspect.repaired_count,
            blocked: batch.inspect.blocked_count,
            protected: batch.inspect.protected_count,
            duplicates_merged: batch.inspect.duplicates_merged,
            repairs: batch.inspect.repairs.clone(),
            warnings: batch.inspect.warnings.clone(),
            ..Default::default()
        };
        for preview in &batch.inspect.items {
            if preview.status == AuditItemStatus::Blocked {
                let reason = preview
                    .notes
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "凭证未通过安全预检".to_string());
                Self::record_import_err(&mut result, &preview.platform, reason);
            }
        }

        let mut touched_platforms: BTreeSet<String> = BTreeSet::new();

        for prepared in batch.ready {
            let plat = prepared.platform;
            let pre_existing = existing.lookup(plat, &[&prepared.identity_key, &prepared.label]);
            let preserved_enabled = pre_existing.map(|e| e.enabled);
            let res = match &prepared.payload {
                PreparedPayload::Json(item) => {
                    let item_note = global_note
                        .map(str::to_string)
                        .or_else(|| str_field(item, &["note", "notes"]).map(str::to_string));
                    self.import_one_json_item(
                        plat,
                        item,
                        item_note.as_deref(),
                        opts.safe_disabled,
                        preserved_enabled,
                        import_proxy_url.as_deref(),
                    )
                    .await
                }
                PreparedPayload::PlainLine(line) => {
                    self.import_one_plain_line(
                        plat,
                        line,
                        global_note,
                        opts.safe_disabled,
                        preserved_enabled,
                        import_proxy_url.as_deref(),
                    )
                    .await
                }
            };
            match res {
                Ok(n) if n > 0 => {
                    Self::record_import_ok(&mut result, plat, n);
                    touched_platforms.insert(plat.to_string());
                }
                Ok(_) => {}
                Err(e) => Self::record_import_err(&mut result, plat, e.message),
            }
        }

        // 安全模式：基于导入前后全平台账号 ID 差集，精准停用本次真正新增的订阅账号（兼容无邮箱/裸 token `hash:` 条目及 gemini-web）。
        if opts.safe_disabled {
            for plat in &touched_platforms {
                self.disable_newly_imported_subscriptions(plat, &pre_sub_ids);
            }
        }

        if result.accepted == 0 && result.protected == 0 {
            let first = result
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| "未发现有效账号凭证。".to_string());
            return Err(AppError::invalid(format!("未能导入任何账号：{first}")).with_hint(
                "支持全渠道 JSON 包（含容错修复 BOM/注释/尾逗号/双重转义）、官方 CLI 凭证、Trae storage.json、WorkBuddy/豆包/Loomy/QuWork/小浣熊/CodeArts/Kimi Code/CatPaw/Amazon Quick 与批量凭证行。",
            ));
        }

        // 为本次涉及平台自动应用预选代理线路（支持 "__auto__" 自动均衡分配）与 64 位独立固定机器码
        if clean_proxy.is_some() || opts.auto_pin_machine_id {
            for plat in &touched_platforms {
                if let Some(node) = clean_proxy {
                    if node == "__auto__" {
                        let _ = self.auto_assign_account_proxies(
                            plat,
                            aetherhub_store::proxy_nodes::AutoAssignMode::UnboundOnly,
                        );
                    } else {
                        let canonical = if plat == "codex" {
                            "chatgpt".to_string()
                        } else if let Some(spec) = crate::provider::builtin_pool_spec(plat) {
                            spec.id.to_string()
                        } else {
                            plat.to_ascii_lowercase()
                        };
                        let is_builtin = crate::provider::builtin_pool_spec(&canonical).is_some();
                        for (acc_id, _) in self.collect_platform_accounts_for_isolation(&canonical)
                        {
                            let already_bound = pre_bound_accounts
                                .contains(&(canonical.clone(), acc_id.clone()))
                                || (is_builtin
                                    && pre_bound_accounts
                                        .contains(&("provider".to_string(), acc_id.clone())));
                            if already_bound {
                                continue;
                            }
                            let _ = aetherhub_store::proxy_nodes::bind_account(
                                &self.db,
                                &canonical,
                                &acc_id,
                                Some(node),
                            );
                        }
                    }
                }
                if opts.auto_pin_machine_id {
                    let _ = self.auto_pin_missing_machine_ids(Some(plat));
                }
            }
        }

        self.sync_account_proxies();

        if opts.auto_channel && !opts.safe_disabled && result.accepted > 0 {
            for plat in &touched_platforms {
                if let Ok(Some(ch_id)) = self.ensure_platform_channel_enrolled(plat) {
                    if !result.ensured_channels.contains(&ch_id) {
                        result.ensured_channels.push(ch_id);
                    }
                }
            }
            self.rebuild();
        }

        result.default_channel = self.settings().default_channel;
        Ok(result)
    }

    fn collect_subscription_account_ids(&self) -> std::collections::HashSet<(String, String)> {
        let mut ids = std::collections::HashSet::new();
        if let Ok(list) = self.chatgpt.list() {
            for a in list {
                ids.insert(("chatgpt".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.claude.list() {
            for a in list {
                ids.insert(("claude".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.antigravity.list() {
            for a in list {
                ids.insert(("antigravity".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.kiro.list() {
            for a in list {
                ids.insert(("kiro".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.qoder.list() {
            for a in list {
                ids.insert(("qoder".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.zcode.list() {
            for a in list {
                ids.insert(("zcode".to_string(), a.id.to_string()));
            }
        }
        if let Ok(list) = self.gemini_web.list() {
            for a in list {
                ids.insert(("gemini-web".to_string(), a.id.to_string()));
            }
        }
        ids
    }

    fn disable_newly_imported_subscriptions(
        &self,
        plat: &str,
        pre_ids: &std::collections::HashSet<(String, String)>,
    ) {
        let is_new = |id: &str| !pre_ids.contains(&(plat.to_string(), id.to_string()));
        match plat {
            "chatgpt" => {
                if let Ok(list) = self.chatgpt.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.chatgpt.set_enabled(&a.id, false);
                        }
                    }
                }
            }
            "claude" => {
                if let Ok(list) = self.claude.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.claude.set_enabled(&a.id, false);
                        }
                    }
                }
            }
            "antigravity" => {
                if let Ok(list) = self.antigravity.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.antigravity.set_enabled(a.id.as_str(), false);
                        }
                    }
                }
            }
            "kiro" => {
                if let Ok(list) = self.kiro.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.kiro.set_enabled(&a.id, false);
                        }
                    }
                }
            }
            "qoder" => {
                if let Ok(list) = self.qoder.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.qoder.set_enabled(&a.id, false);
                        }
                    }
                }
            }
            "zcode" => {
                if let Ok(list) = self.zcode.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.zcode.set_enabled(&a.id, false);
                        }
                    }
                }
            }
            "gemini-web" => {
                if let Ok(list) = self.gemini_web.list() {
                    for a in list {
                        if is_new(a.id.as_str()) {
                            let _ = self.gemini_web.set_enabled(a.id.as_str(), false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn record_import_ok(res: &mut BundleImportResult, plat: &str, count: usize) {
        res.accepted += count;
        res.by_platform
            .entry(plat.to_string())
            .or_default()
            .accepted += count;
    }

    fn record_import_err(res: &mut BundleImportResult, plat: &str, msg: String) {
        res.failed += 1;
        let entry = res.by_platform.entry(plat.to_string()).or_default();
        entry.failed += 1;
        if entry.errors.len() < 5 {
            entry.errors.push(msg.clone());
        }
        if res.errors.len() < 10 {
            res.errors.push(format!("[{plat}] {msg}"));
        }
    }

    async fn import_one_json_item(
        &self,
        plat: &str,
        item: &Value,
        note: Option<&str>,
        safe_disabled: bool,
        preserved_enabled: Option<bool>,
        proxy_url: Option<&str>,
    ) -> Result<usize> {
        let creds = item
            .get("credentials")
            .filter(|v| v.is_object())
            .unwrap_or(item);
        let serialized = serde_json::to_string(item)
            .map_err(|e| AppError::internal(format!("序列化条目失败：{e}")))?;

        match plat {
            "chatgpt" => {
                let outcome = self
                    .chatgpt
                    .import_dump_with_proxy(&serialized, note, proxy_url)
                    .await?;
                Ok((outcome.created + outcome.updated) as usize)
            }
            "claude" => {
                let report = self
                    .claude
                    .import_text_with_proxy(&serialized, note, proxy_url)
                    .await?;
                Ok(report.accounts.len())
            }
            "antigravity" => {
                let imported = self
                    .antigravity
                    .import_text_batch_with_proxy(
                        &serialized,
                        note.map(str::to_string),
                        || Ok((None, proxy_url.map(str::to_string))),
                        |_, _| {},
                    )
                    .await?;
                if imported.is_empty() {
                    return Err(AppError::invalid("未能导入有效的 Antigravity 凭证"));
                }
                Ok(imported.len())
            }
            "kiro" => {
                let report = self
                    .kiro
                    .import_dump_with_proxy(&serialized, note, proxy_url)
                    .await?;
                Ok(report.accepted as usize)
            }
            "qoder" => {
                let pat = str_field(creds, &["pat", "token", "api_key"])
                    .ok_or_else(|| AppError::invalid("Qoder JSON 缺少 `pat` 字段"))?;
                let backend_str = str_field(creds, &["backend"])
                    .or_else(|| str_field(item, &["backend"]))
                    .unwrap_or("global");
                let report = self
                    .qoder
                    .import_text_with_proxy(pat, QoderBackend::parse(backend_str), note, proxy_url)
                    .await?;
                Ok(report.accounts.len())
            }
            "zcode" => {
                let token = str_field(
                    creds,
                    &["api_key", "apiKey", "access_token", "jwt", "token"],
                )
                .ok_or_else(|| AppError::invalid("ZCode JSON 缺少 `api_key` 或 `jwt` 字段"))?;
                let prov_str = str_field(creds, &["provider"])
                    .or_else(|| str_field(item, &["provider"]))
                    .unwrap_or("zai");
                let report = self
                    .zcode
                    .import_text(token, ZcodeProvider::parse(prov_str), note)?;
                Ok(report.created + report.updated)
            }
            "gemini-web" => {
                let cookie = str_field(creds, &["cookie"])
                    .ok_or_else(|| AppError::invalid("Gemini-Web JSON 缺少 `cookie` 字段"))?;
                let email = str_field(item, &["email"])
                    .or_else(|| str_field(creds, &["email"]))
                    .map(str::to_string);
                self.gemini_web
                    .import_cookie(cookie, email, note.map(str::to_string))?;
                Ok(1)
            }
            "cursor" => {
                let email = str_field(item, &["email", "name"])
                    .or_else(|| str_field(creds, &["email"]))
                    .unwrap_or("");
                let token = str_field(
                    creds,
                    &[
                        "refresh_token",
                        "refreshToken",
                        "access_token",
                        "accessToken",
                        "api_key",
                        "apiKey",
                    ],
                )
                .ok_or_else(|| AppError::invalid("Cursor JSON 缺少 token 字段"))?;
                let pw = str_field(creds, &["cursor_password", "cursorPassword"]);
                let line = match (email.is_empty(), pw) {
                    (false, Some(p)) => format!("{email}----{p}----{token}"),
                    (false, None) => format!("{email}----{token}"),
                    (true, _) => token.to_string(),
                };
                self.import_cursor_lines(&line, note)
            }
            "provider" => {
                let name = str_field(item, &["name"])
                    .or_else(|| str_field(creds, &["name"]))
                    .unwrap_or("导入供应商")
                    .to_string();
                let base_url = str_field(creds, &["base_url", "baseUrl"])
                    .or_else(|| str_field(item, &["base_url", "baseUrl"]))
                    .ok_or_else(|| AppError::invalid("API 供应商缺少 `base_url`"))?
                    .to_string();
                let api_key = str_field(creds, &["api_key", "apiKey"])
                    .or_else(|| str_field(item, &["api_key", "apiKey"]))
                    .ok_or_else(|| AppError::invalid("API 供应商缺少 `api_key`"))?
                    .to_string();
                let fmt_raw = str_field(creds, &["api_format", "apiFormat"])
                    .or_else(|| str_field(item, &["platform"]))
                    .unwrap_or("openai_chat");
                let api_format = match fmt_raw.to_ascii_lowercase().as_str() {
                    "anthropic" => ApiFormat::Anthropic,
                    "openai_responses" | "responses" => ApiFormat::OpenaiResponses,
                    "workbuddy" | "codebuddy" => ApiFormat::Workbuddy,
                    "codearts" | "codeart" | "madao" => ApiFormat::Codearts,
                    "doubao" => ApiFormat::Doubao,
                    "copilot" => ApiFormat::Copilot,
                    "loomy" | "xunfei" => ApiFormat::Loomy,
                    "quwork" | "qurwork" => ApiFormat::Quwork,
                    "raccoon" | "xhx" | "xiaohuanxiong" => ApiFormat::Raccoon,
                    "kimicode" | "kimi-code" => ApiFormat::Kimicode,
                    "trae" | "trae-cn" | "trae-sg" => ApiFormat::Trae,
                    "catpaw" | "catdesk" => ApiFormat::Catpaw,
                    "amazon_quick" | "amazon-quick" | "aws-quick" | "quickwork" => {
                        ApiFormat::AmazonQuick
                    }
                    "qwen_code" | "qwen-code" | "qwencode" => ApiFormat::QwenCode,
                    "iflow" | "iflow-cli" | "xinliu" => ApiFormat::Iflow,
                    "bailian_coding" | "bailian-coding" | "dashscope-coding" => {
                        ApiFormat::BailianCoding
                    }
                    "opencode_zen" | "opencode-zen" | "zen" => ApiFormat::OpencodeZen,
                    _ => ApiFormat::OpenaiChat,
                };
                let auth_raw =
                    str_field(creds, &["auth_field", "authField"]).unwrap_or("auth_token");
                let auth_field = if auth_raw.eq_ignore_ascii_case("api_key")
                    || auth_raw.eq_ignore_ascii_case("x-api-key")
                {
                    AuthField::ApiKey
                } else {
                    AuthField::AuthToken
                };
                let mut models: Vec<String> = creds
                    .get("models")
                    .or_else(|| item.get("models"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if models.is_empty() {
                    if let Some(mapping) = creds.get("model_mapping").and_then(Value::as_object) {
                        models.extend(mapping.keys().cloned());
                    }
                }
                if models.is_empty() {
                    models.push(if api_format == ApiFormat::Anthropic {
                        "claude-sonnet-4-5".to_string()
                    } else {
                        "gpt-4.1".to_string()
                    });
                }
                let website = str_field(creds, &["website"])
                    .or_else(|| str_field(item, &["website"]))
                    .map(str::to_string);
                let existing_all = key_providers::list(&self.db).unwrap_or_default();
                let name_trimmed = name.trim();
                let existing_row = str_field(item, &["id"])
                    .and_then(|id| {
                        existing_all
                            .iter()
                            .find(|p| p.id == id && p.api_format == api_format)
                    })
                    .or_else(|| {
                        existing_all.iter().find(|p| {
                            p.api_format == api_format && p.name.eq_ignore_ascii_case(name_trimmed)
                        })
                    });
                let existing_id = existing_row.map(|p| p.id.clone());
                let name = if existing_id.is_none()
                    && existing_all
                        .iter()
                        .any(|p| p.name.eq_ignore_ascii_case(name_trimmed))
                {
                    let existing_names: Vec<String> =
                        existing_all.iter().map(|p| p.name.clone()).collect();
                    crate::provider::common::next_unused_name(&existing_names, name_trimmed)
                } else {
                    name
                };
                let resolved_preserved_enabled =
                    existing_row.map(|p| p.enabled).or(preserved_enabled);
                let enabled = if safe_disabled {
                    Some(resolved_preserved_enabled.unwrap_or(false))
                } else {
                    item.get("enabled")
                        .and_then(Value::as_bool)
                        .or(resolved_preserved_enabled)
                };
                key_providers::save(
                    &self.db,
                    self.secrets.as_ref(),
                    KeyProviderInput {
                        id: existing_id,
                        name,
                        website,
                        base_url,
                        api_format,
                        auth_field,
                        models,
                        enabled,
                        api_key: Some(api_key),
                    },
                )?;
                Ok(1)
            }
            other if crate::provider::builtin_pool_spec(other).is_some() => {
                self.import_builtin_pool_json(other, item, safe_disabled, preserved_enabled)
            }
            other => Err(AppError::invalid(format!("不支持导入平台 `{other}`"))),
        }
    }

    /// 导入任意内置独立号池平台（WorkBuddy / 豆包 / Amazon Quick / Trae / Loomy / QuWork / 商汤小浣熊 / CodeArts / Kimi Code / CatPaw / Copilot / Qwen Code / iFlow / 百炼 Coding Plan / OpenCode Zen）的 JSON 凭证。
    fn import_builtin_pool_json(
        &self,
        plat: &str,
        item: &Value,
        safe_disabled: bool,
        preserved_enabled: Option<bool>,
    ) -> Result<usize> {
        let spec = crate::provider::builtin_pool_spec(plat)
            .ok_or_else(|| AppError::invalid(format!("未知内置号池平台：{plat}")))?;
        let merged_codearts_creds: Option<Value> = if spec.format == ApiFormat::Codearts {
            item.get("credentials")
                .and_then(Value::as_object)
                .map(|c_obj| {
                    let mut merged = c_obj.clone();
                    for k in [
                        "refresh_token",
                        "refreshToken",
                        "code_verifier",
                        "codeVerifier",
                        "dpop_private_key_jwk",
                        "dpopPrivateKeyJwk",
                        "dpopKeyPair",
                        "dpop_key_pair",
                    ] {
                        if !merged.contains_key(k) {
                            if let Some(val) = item.get(k).filter(|val| !val.is_null()) {
                                merged.insert(k.to_string(), val.clone());
                            }
                        }
                    }
                    Value::Object(merged)
                })
        } else {
            None
        };
        let creds = merged_codearts_creds
            .as_ref()
            .or_else(|| item.get("credentials").filter(|v| v.is_object()))
            .unwrap_or(item);
        let existing_all = key_providers::list(&self.db).unwrap_or_default();
        let existing_names: Vec<String> = existing_all.iter().map(|p| p.name.clone()).collect();
        let name = str_field(item, &["name", "label", "email", "username"])
            .or_else(|| str_field(creds, &["name", "label", "email", "username", "phone"]))
            .map(str::to_string)
            .unwrap_or_else(|| {
                crate::provider::common::next_unused_name(&existing_names, spec.short_label)
            });

        let api_key = match spec.format {
            ApiFormat::Workbuddy => {
                let tok = str_field(
                    creds,
                    &["api_key", "apiKey", "access_token", "accessToken", "token"],
                )
                .or_else(|| {
                    str_field(
                        item,
                        &["api_key", "apiKey", "access_token", "accessToken", "token"],
                    )
                })
                .ok_or_else(|| AppError::invalid("WorkBuddy JSON 缺少 accessToken / token 字段"))?;
                let uid = str_field(creds, &["uid", "userId", "user_id"])
                    .or_else(|| str_field(item, &["uid", "userId", "user_id"]));
                let refresh_tok = str_field(creds, &["refreshToken", "refresh_token"])
                    .or_else(|| str_field(item, &["refreshToken", "refresh_token"]));
                let device_id = str_field(creds, &["deviceId", "device_id"])
                    .or_else(|| str_field(item, &["deviceId", "device_id"]));
                let realm = str_field(creds, &["realm", "region"])
                    .or_else(|| str_field(item, &["realm", "region"]));
                let domain = str_field(creds, &["domain", "authDomain", "loginDomain"])
                    .or_else(|| str_field(item, &["domain", "authDomain", "loginDomain"]));
                let client_surface = str_field(
                    creds,
                    &[
                        "clientSurface",
                        "client_surface",
                        "surface",
                        "exitSurface",
                        "exit_surface",
                    ],
                )
                .or_else(|| {
                    str_field(
                        item,
                        &[
                            "clientSurface",
                            "client_surface",
                            "surface",
                            "exitSurface",
                            "exit_surface",
                        ],
                    )
                });
                let enterprise_id = str_field(
                    creds,
                    &[
                        "enterpriseId",
                        "enterprise_id",
                        "orgId",
                        "org_id",
                        "corpId",
                        "corp_id",
                    ],
                )
                .or_else(|| {
                    str_field(
                        item,
                        &[
                            "enterpriseId",
                            "enterprise_id",
                            "orgId",
                            "org_id",
                            "corpId",
                            "corp_id",
                        ],
                    )
                });
                let mut parsed_wb = crate::provider::workbuddy::WorkBuddyCredentials::parse(tok);
                if let Some(u) = uid {
                    parsed_wb.uid = Some(u.to_string());
                }
                if let Some(rt) = refresh_tok {
                    parsed_wb.refresh_token = Some(rt.to_string());
                }
                if let Some(dev) = device_id {
                    parsed_wb.device_id = Some(dev.to_string());
                }
                if let Some(r) = realm {
                    parsed_wb.realm = Some(r.to_string());
                }
                if let Some(d) = domain {
                    parsed_wb.domain = Some(d.to_string());
                }
                if let Some(surf) = client_surface {
                    parsed_wb.client_surface = Some(
                        crate::provider::workbuddy::WorkBuddyClientSurface::parse(surf)
                            .as_str()
                            .to_string(),
                    );
                }
                if let Some(ent) = enterprise_id {
                    parsed_wb.enterprise_id = Some(ent.to_string());
                }
                if parsed_wb.has_refresh_token()
                    || parsed_wb.device_id.is_some()
                    || parsed_wb.realm.is_some()
                    || parsed_wb.enterprise_id.is_some()
                    || parsed_wb.client_surface.is_some()
                    || parsed_wb.domain.is_some()
                {
                    parsed_wb.to_stored_json()
                } else if tok.contains("::") || uid.is_none() {
                    tok.to_string()
                } else {
                    format!("{tok}::{}", uid.unwrap())
                }
            }
            ApiFormat::Doubao => str_field(creds, &["cookie", "api_key", "apiKey", "token"])
                .or_else(|| str_field(item, &["cookie", "api_key", "apiKey", "token"]))
                .ok_or_else(|| AppError::invalid("豆包 JSON 缺少 cookie / api_key 字段"))?
                .to_string(),
            ApiFormat::Copilot => str_field(
                creds,
                &[
                    "api_key",
                    "apiKey",
                    "access_token",
                    "accessToken",
                    "token",
                    "github_token",
                ],
            )
            .or_else(|| {
                str_field(
                    item,
                    &[
                        "api_key",
                        "apiKey",
                        "access_token",
                        "accessToken",
                        "token",
                        "github_token",
                    ],
                )
            })
            .ok_or_else(|| AppError::invalid("Copilot JSON 缺少 token 字段"))?
            .to_string(),
            ApiFormat::BailianCoding => {
                let parsed_creds = crate::provider::bailian_coding::BailianCodingCredentials::parse(
                    &creds.to_string(),
                );
                let parsed = if parsed_creds.api_key.is_some() {
                    parsed_creds
                } else {
                    crate::provider::bailian_coding::BailianCodingCredentials::parse(
                        &item.to_string(),
                    )
                };
                if parsed.api_key.is_none() {
                    return Err(AppError::invalid("百炼 Coding Plan JSON 缺少 API Key 字段"));
                }
                parsed.to_stored_json()
            }
            ApiFormat::OpencodeZen => {
                let parsed_creds = crate::provider::opencode_zen::OpencodeZenCredentials::parse(
                    &creds.to_string(),
                );
                let parsed = if parsed_creds.api_key.is_some() {
                    parsed_creds
                } else {
                    crate::provider::opencode_zen::OpencodeZenCredentials::parse(&item.to_string())
                };
                parsed
                    .api_key
                    .ok_or_else(|| AppError::invalid("OpenCode Zen JSON 缺少 API Key 字段"))?
            }
            _ => {
                // 其余高级/JSON 型渠道优先看已有 `credentials.api_key`（如 AetherHub 自身导出的包），
                // 但 QwenCode / iFlow 必须经 `serialize_qwen_or_iflow_creds` 解包并保留完整凭证字段，
                // QuWork 若同时带有 `accessToken`/`refreshToken`/`user` 等字段，必须保留整份 JSON 防止丢失 `user.id` 与 `accessToken`。
                if let Some(norm) =
                    crate::provider::serialize_qwen_or_iflow_creds(spec.format, item, creds)
                {
                    norm
                } else {
                    let preserve_full_json = spec.format == ApiFormat::Quwork
                        && creds.as_object().is_some_and(|m| {
                            m.contains_key("accessToken")
                                || m.contains_key("access_token")
                                || m.contains_key("refreshToken")
                                || m.contains_key("refresh_token")
                                || m.contains_key("user")
                                || m.contains_key("userInfo")
                                || m.contains_key("llmToken")
                                || m.contains_key("llm_token")
                        });
                    if !preserve_full_json {
                        if let Some(raw_k) = str_field(creds, &["api_key", "apiKey"]) {
                            raw_k.to_string()
                        } else {
                            serde_json::to_string(creds).map_err(|e| {
                                AppError::internal(format!("序列化 {plat} 凭证失败：{e}"))
                            })?
                        }
                    } else {
                        serde_json::to_string(creds).map_err(|e| {
                            AppError::internal(format!("序列化 {plat} 凭证失败：{e}"))
                        })?
                    }
                }
            }
        };

        let explicit_base = str_field(creds, &["base_url", "baseUrl"])
            .or_else(|| str_field(item, &["base_url", "baseUrl"]));
        let base_url = if let Some(u) = explicit_base {
            u.to_string()
        } else {
            match spec.format {
                ApiFormat::Workbuddy => {
                    let realm = str_field(item, &["realm", "region"])
                        .or_else(|| str_field(creds, &["realm", "region"]));
                    if crate::provider::workbuddy::is_intl_realm_hint(realm) {
                        crate::provider::WORKBUDDY_DEFAULT_BASE_URL_INTL.to_string()
                    } else {
                        crate::provider::WORKBUDDY_DEFAULT_BASE_URL_CN.to_string()
                    }
                }
                ApiFormat::Trae => crate::provider::trae::TraeCredentials::parse(&api_key)
                    .map(|c| c.default_base_url().to_string())
                    .unwrap_or_else(|_| spec.default_base_url.to_string()),
                ApiFormat::Kimicode => {
                    crate::provider::kimicode::KimiCodeCredentials::parse(&api_key)
                        .base_url
                        .or_else(|| {
                            str_field(creds, &["domain"])
                                .or_else(|| str_field(item, &["domain"]))
                                .and_then(|d| {
                                    crate::provider::kimicode::KimiCodeCredentials::parse(
                                        &serde_json::json!({ "domain": d }).to_string(),
                                    )
                                    .base_url
                                })
                        })
                        .unwrap_or_else(|| spec.default_base_url.to_string())
                }
                ApiFormat::AmazonQuick => {
                    crate::provider::amazon_quick::AmazonQuickCredentials::parse(
                        &api_key,
                        Some(spec.default_base_url),
                    )
                    .map(|c| {
                        format!(
                            "https://{}",
                            c.effective_ws_host(Some(spec.default_base_url))
                        )
                    })
                    .unwrap_or_else(|_| spec.default_base_url.to_string())
                }
                ApiFormat::QwenCode => {
                    let resource = str_field(creds, &["resource_url", "resourceUrl"])
                        .or_else(|| str_field(item, &["resource_url", "resourceUrl"]));
                    let mut parsed =
                        crate::provider::qwen_code::QwenCodeCredentials::parse(&api_key);
                    if parsed
                        .resource_url
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        parsed.resource_url = resource.map(str::to_string);
                    }
                    crate::provider::qwen_code::effective_base_url(&parsed, None)
                }
                ApiFormat::Iflow => spec.default_base_url.to_string(),
                ApiFormat::BailianCoding => {
                    let parsed_item =
                        crate::provider::bailian_coding::BailianCodingCredentials::parse(
                            &item.to_string(),
                        );
                    let mut parsed =
                        crate::provider::bailian_coding::BailianCodingCredentials::parse(&api_key);
                    if parsed.region.is_none() {
                        parsed.region = parsed_item.region;
                    }
                    if parsed.base_url.is_none() {
                        parsed.base_url = parsed_item.base_url;
                    }
                    crate::provider::bailian_coding::effective_base_url(&parsed, None)
                }
                ApiFormat::OpencodeZen => spec.default_base_url.to_string(),
                _ => spec.default_base_url.to_string(),
            }
        };

        let mut models: Vec<String> = creds
            .get("models")
            .or_else(|| item.get("models"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if models.is_empty() {
            if spec.format == ApiFormat::Workbuddy {
                models = crate::provider::workbuddy::seed_models_for_base_url(&base_url)
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
            } else if spec.format == ApiFormat::Trae
                && !base_url.contains("mchost.guru")
                && !base_url.contains(".cn")
            {
                models = crate::provider::trae::INTL_SEED_MODELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
            } else {
                models = spec
                    .default_models
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
            }
        }

        let name_trimmed = name.trim();
        let existing_row = str_field(item, &["id"])
            .and_then(|id| {
                existing_all
                    .iter()
                    .find(|p| p.id == id && p.api_format == spec.format)
            })
            .or_else(|| {
                existing_all.iter().find(|p| {
                    p.api_format == spec.format && p.name.eq_ignore_ascii_case(name_trimmed)
                })
            });
        let existing_id = existing_row.map(|p| p.id.clone());
        let name = if existing_id.is_none()
            && existing_all
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(name_trimmed))
        {
            let existing_names: Vec<String> = existing_all.iter().map(|p| p.name.clone()).collect();
            crate::provider::common::next_unused_name(&existing_names, name_trimmed)
        } else {
            name
        };
        let resolved_preserved_enabled = existing_row.map(|p| p.enabled).or(preserved_enabled);
        let enabled = if safe_disabled {
            Some(resolved_preserved_enabled.unwrap_or(false))
        } else {
            item.get("enabled")
                .and_then(Value::as_bool)
                .or(resolved_preserved_enabled)
                .or(Some(true))
        };
        key_providers::save(
            &self.db,
            self.secrets.as_ref(),
            KeyProviderInput {
                id: existing_id,
                name,
                website: Some(spec.website.to_string()),
                base_url,
                api_format: spec.format,
                auth_field: AuthField::AuthToken,
                models,
                enabled,
                api_key: Some(api_key),
            },
        )?;
        Ok(1)
    }

    async fn import_one_plain_line(
        &self,
        plat: &str,
        line: &str,
        note: Option<&str>,
        safe_disabled: bool,
        preserved_enabled: Option<bool>,
        proxy_url: Option<&str>,
    ) -> Result<usize> {
        match plat {
            "chatgpt" => {
                let out = self
                    .chatgpt
                    .import_dump_with_proxy(line, note, proxy_url)
                    .await?;
                Ok((out.created + out.updated) as usize)
            }
            "claude" => {
                let rep = self
                    .claude
                    .import_text_with_proxy(line, note, proxy_url)
                    .await?;
                Ok(rep.accounts.len())
            }
            "antigravity" => {
                let imported = self
                    .antigravity
                    .import_text_batch_with_proxy(
                        line,
                        note.map(str::to_string),
                        || Ok((None, proxy_url.map(str::to_string))),
                        |_, _| {},
                    )
                    .await?;
                if imported.is_empty() {
                    return Err(AppError::invalid("未能导入有效的 Antigravity 凭证"));
                }
                Ok(imported.len())
            }
            "kiro" => {
                let rep = self
                    .kiro
                    .import_dump_with_proxy(line, note, proxy_url)
                    .await?;
                Ok(rep.accepted as usize)
            }
            "qoder" => {
                let rep = self
                    .qoder
                    .import_text_with_proxy(line, QoderBackend::Global, note, proxy_url)
                    .await?;
                Ok(rep.accounts.len())
            }
            "zcode" => {
                let rep = self.zcode.import_text(line, ZcodeProvider::Zai, note)?;
                Ok(rep.created + rep.updated)
            }
            "gemini-web" => {
                self.gemini_web
                    .import_cookie(line, None, note.map(str::to_string))?;
                Ok(1)
            }
            "cursor" => self.import_cursor_lines(line, note),
            other if crate::provider::builtin_pool_spec(other).is_some() => {
                let (custom_name, cred) = if let Some((l, r)) = line.split_once("----") {
                    (Some(l.trim()), r.trim())
                } else {
                    (None, line.trim())
                };
                let mut obj = Map::new();
                if let Some(n) = custom_name.filter(|s| !s.is_empty()) {
                    obj.insert("name".into(), Value::String(n.to_string()));
                }
                obj.insert("api_key".into(), Value::String(cred.to_string()));
                self.import_builtin_pool_json(
                    other,
                    &Value::Object(obj),
                    safe_disabled,
                    preserved_enabled,
                )
            }
            other => Err(AppError::invalid(format!(
                "纯文本行暂不支持直接导入 `{other}`"
            ))),
        }
    }

    fn import_cursor_lines(&self, text: &str, note: Option<&str>) -> Result<usize> {
        let (accepted, _) = aetherhub_accounts::preview_import(text);
        if accepted.is_empty() {
            return Err(AppError::invalid("未能解析出有效的 Cursor 账号凭证。"));
        }
        let mut count = 0usize;
        for parsed in accepted {
            let mut new_acct: NewAccount = parsed.into();
            if let Some(n) = note {
                new_acct.note = Some(n.to_string());
            }
            self.accounts.repo.upsert(new_acct)?;
            count += 1;
        }
        Ok(count)
    }

    /// 确保 `platform_id` 拥有一条就绪通道并把全部已启用的账号纳管进去；
    /// 若当前 `default_channel` 未就绪（如初始 `cursor` 或悬空通道），顺手切到这条新就绪的通道。
    pub fn ensure_platform_channel_enrolled(&self, platform_id: &str) -> Result<Option<String>> {
        if platform_id == "cursor" {
            let emails: Vec<String> = self
                .accounts
                .repo
                .list()?
                .into_iter()
                .filter(|a| a.archived_at.is_none())
                .map(|a| a.email)
                .collect();
            if !emails.is_empty() {
                let _ = self.enroll(&emails);
            }
            return Ok(None);
        }

        let Some(_info) = crate::platform::platform(platform_id) else {
            return Ok(None);
        };
        let enabled_ids: Vec<String> = self
            .channel_accounts(platform_id)?
            .into_iter()
            .filter(|a| a.enabled)
            .map(|a| a.id)
            .collect();
        if enabled_ids.is_empty() {
            return Ok(None);
        }

        let existing_for_plat: Vec<_> = self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
            .collect();

        let target_channel_id = if existing_for_plat.is_empty() {
            let st = self.create_channel(ChannelInput {
                platform: platform_id.to_string(),
                id: None,
                label: None,
                members: enabled_ids,
                multiplier_bps: 10_000,
            })?;
            st.channels
                .last()
                .map(|c| c.id.to_string())
                .unwrap_or_else(|| platform_id.to_string())
        } else {
            let primary = existing_for_plat
                .iter()
                .find(|c| c.id == platform_id)
                .unwrap_or(&existing_for_plat[0]);
            let already_assigned: BTreeSet<String> = existing_for_plat
                .iter()
                .flat_map(|c| c.members.list().into_iter().map(|m| m.id))
                .collect();
            let mut next_members: Vec<String> =
                primary.members.list().into_iter().map(|m| m.id).collect();
            let mut changed = false;
            for id in enabled_ids {
                if !already_assigned.contains(&id) && !next_members.contains(&id) {
                    next_members.push(id);
                    changed = true;
                }
            }
            let pid = primary.id.clone();
            if changed {
                self.update_channel(
                    &pid,
                    ChannelPatch {
                        label: None,
                        members: Some(next_members),
                        multiplier_bps: None,
                    },
                )?;
            }
            pid
        };

        // 如果当前默认通道不可用（如出厂 `cursor` 或成员为 0 的空通道），自动切到刚就绪的通道。
        let st = self.status()?;
        let cur_def = st.settings.default_channel.trim();
        let def_ready = st
            .channels
            .iter()
            .find(|c| c.id == cur_def)
            .is_some_and(|c| c.ready);
        if !def_ready && cur_def != crate::channel::MESH {
            let _ = self.update_settings(crate::service::SettingsPatch {
                default_channel: Some(target_channel_id.clone()),
                ..Default::default()
            });
        }

        Ok(Some(target_channel_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::SubscriptionServices;
    use aetherhub_accounts::AccountsService;
    use aetherhub_antigravity::AntigravityService;
    use aetherhub_chatgpt::ChatGptService;
    use aetherhub_claude::ClaudeService;
    use aetherhub_cursor::Cursor;
    use aetherhub_gemini_web::GeminiWebService;
    use aetherhub_kiro::KiroService;
    use aetherhub_mesh::{MeshConfig, MeshService};
    use aetherhub_qoder::QoderService;
    use aetherhub_store::{Db, SecretStore, SqliteSecrets};
    use aetherhub_zcode::ZcodeService;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use std::sync::Arc;

    fn make_fake_jwt(payload: Value) -> String {
        let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{head}.{body}.fakesig")
    }

    fn test_gateway() -> Arc<GatewayService> {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path().join("test.db")).unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let cursor = Arc::new(Cursor::at(dir.path().join("cursor")));
        let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
        let subs = SubscriptionServices {
            chatgpt: Arc::new(ChatGptService::new(db.clone(), secrets.clone())),
            kiro: Arc::new(KiroService::new(db.clone(), secrets.clone())),
            zcode: Arc::new(ZcodeService::new(db.clone(), secrets.clone())),
            qoder: Arc::new(QoderService::new(db.clone(), secrets.clone())),
            claude: Arc::new(ClaudeService::new(db.clone(), secrets.clone())),
            antigravity: Arc::new(AntigravityService::new(db.clone(), secrets.clone())),
            gemini_web: Arc::new(GeminiWebService::new(db.clone(), secrets.clone())),
            mesh: Arc::new(MeshService::new(MeshConfig::default())),
        };
        // Keep TempDir path open in SQLite (already opened file handle)
        std::mem::forget(dir);
        Arc::new(GatewayService::with_services(
            db, secrets, cursor, accounts, subs,
        ))
    }

    #[tokio::test]
    async fn sub2api_bundle_mixed_import_and_nexus_roundtrip() {
        let gw1 = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "alice@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_alice_001",
                "chatgpt_plan_type": "pro"
            }
        }));

        let s2a_bundle = json!({
            "type": "sub2api-data",
            "version": 1,
            "accounts": [
                {
                    "name": "Alice Pro",
                    "notes": "主力号",
                    "platform": "openai",
                    "type": "oauth",
                    "credentials": {
                        "access_token": cg_jwt,
                        "refresh_token": "rt_alice_secret_refresh_token_12345"
                    }
                },
                {
                    "name": "Bob Claude",
                    "notes": "Claude Max",
                    "platform": "anthropic",
                    "type": "oauth",
                    "credentials": {
                        "access_token": "oat_bob_claude_access_123456",
                        "refresh_token": "sk-ant-ort01-bob_refresh_123456",
                        "account_uuid": "uuid-bob-001"
                    },
                    "extra": {
                        "email": "bob@claude.test",
                        "plan": "Max"
                    }
                },
                {
                    "name": "Carol Antigravity",
                    "platform": "antigravity",
                    "type": "oauth",
                    "credentials": {
                        "access_token": "ya29.carol_ag_token_123456",
                        "refresh_token": "1//0g_carol_offline_refresh_token",
                        "project_id": "cloudaicompanion-carol",
                        "email": "carol@google.test"
                    }
                },
                {
                    "name": "DeepSeek API",
                    "platform": "openai",
                    "type": "apikey",
                    "credentials": {
                        "api_key": "sk-ds-1234567890",
                        "base_url": "https://api.deepseek.com/v1",
                        "models": ["deepseek-chat", "deepseek-reasoner"]
                    }
                }
            ]
        });

        let imp = gw1
            .import_bundle(BundleImportOptions {
                text: s2a_bundle.to_string(),
                platform: None,
                note: None,
                auto_channel: true,
                ..Default::default()
            })
            .await
            .expect("sub2api mixed bundle should import cleanly");

        assert_eq!(imp.accepted, 4);
        assert_eq!(imp.failed, 0);
        assert_eq!(imp.ensured_channels.len(), 4);
        assert_ne!(imp.default_channel, "cursor");

        // Export in Nexus format and import into a brand-new GatewayService!
        let exported = gw1
            .export_bundle(BundleExportOptions {
                format: BundleFormat::Nexus,
                platforms: Vec::new(),
                ids: Vec::new(),
            })
            .expect("export_bundle should succeed");
        assert_eq!(exported.total, 4);
        assert!(exported.has_single_use_refresh);

        let gw2 = test_gateway();
        let imp2 = gw2
            .import_bundle(BundleImportOptions {
                text: exported.json.clone(),
                platform: None,
                note: None,
                auto_channel: true,
                ..Default::default()
            })
            .await
            .expect("re-importing aetherhub-accounts bundle should succeed");
        assert_eq!(imp2.accepted, 4);
        assert_eq!(imp2.failed, 0);
        assert_eq!(gw2.chatgpt.list().unwrap().len(), 1);
        assert_eq!(gw2.claude.list().unwrap().len(), 1);
        assert_eq!(gw2.antigravity.list().unwrap().len(), 1);
        assert_eq!(key_providers::list(&gw2.db).unwrap().len(), 1);

        // Idempotent re-import into the same instance updates existing rows without duplicates
        let imp3 = gw2
            .import_bundle(BundleImportOptions {
                text: exported.json,
                platform: None,
                note: None,
                auto_channel: true,
                ..Default::default()
            })
            .await
            .expect("idempotent re-import should succeed");
        assert_eq!(imp3.accepted, 4);
        assert_eq!(imp3.failed, 0);
        assert_eq!(key_providers::list(&gw2.db).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cpa_type_tagged_json_array_auto_classifies() {
        let gw = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "dev@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_dev_002",
                "chatgpt_plan_type": "plus"
            }
        }));
        let cpa_files = json!([
            {
                "type": "codex",
                "access_token": cg_jwt,
                "refresh_token": "rt_dev_refresh_99999"
            },
            {
                "type": "claude",
                "accessToken": "oat_cpa_claude_999",
                "refreshToken": "sk-ant-ort01-cpa_999",
                "email": "cpa@claude.test"
            }
        ]);

        let imp = gw
            .import_bundle(BundleImportOptions {
                text: cpa_files.to_string(),
                platform: None,
                note: Some("来自 CPA".into()),
                auto_channel: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp.accepted, 2);
        assert_eq!(imp.by_platform["chatgpt"].accepted, 1);
        assert_eq!(imp.by_platform["claude"].accepted, 1);
    }

    #[tokio::test]
    async fn codex_auth_and_cliproxy_export_round_trip_for_chatgpt_and_antigravity() {
        let gw = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "codex-export@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_codex_exp_01",
                "chatgpt_plan_type": "pro"
            }
        }));
        let seed = json!([
            {
                "type": "codex",
                "access_token": cg_jwt,
                "refresh_token": "rt_codex_export_token_00001"
            },
            {
                "type": "antigravity",
                "email": "ag-export@google.test",
                "project_id": "gcp-proj-export-01",
                "access_token": "ya29.fake_ag_export",
                "refresh_token": "1//fake_ag_refresh_01"
            }
        ]);
        let imp = gw
            .import_bundle(BundleImportOptions {
                text: seed.to_string(),
                platform: None,
                note: None,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp.accepted, 2);

        // 1. Codex 原生 ~/.codex/auth.json 导出并可原样导入回新库
        let codex_auth = gw
            .export_bundle(BundleExportOptions {
                format: BundleFormat::CodexAuth,
                platforms: vec![],
                ids: vec![],
            })
            .unwrap();
        assert_eq!(codex_auth.total, 1);
        assert_eq!(codex_auth.by_platform.get("chatgpt"), Some(&1));
        let parsed_auth: Value = serde_json::from_str(&codex_auth.json).unwrap();
        assert_eq!(parsed_auth["auth_mode"], "chatgpt");
        assert_eq!(parsed_auth["tokens"]["account_id"], "acct_codex_exp_01");
        assert_eq!(
            parsed_auth["tokens"]["refresh_token"],
            "rt_codex_export_token_00001"
        );

        // 2. Antigravity CLIProxyAPI 扁平格式导出并可原样导入回新库
        let ag_cpa = gw
            .export_bundle(BundleExportOptions {
                format: BundleFormat::CliProxy,
                platforms: vec!["antigravity".into()],
                ids: vec![],
            })
            .unwrap();
        assert_eq!(ag_cpa.total, 1);
        let parsed_ag: Value = serde_json::from_str(&ag_cpa.json).unwrap();
        assert_eq!(parsed_ag["type"], "antigravity");
        assert_eq!(parsed_ag["email"], "ag-export@google.test");
        assert_eq!(parsed_ag["project_id"], "gcp-proj-export-01");
        assert_eq!(parsed_ag["refresh_token"], "1//fake_ag_refresh_01");

        // 3. 两个导出文件都能原样导入到一个全新网关
        let gw2 = test_gateway();
        let imp_codex = gw2
            .import_bundle(BundleImportOptions {
                text: codex_auth.json,
                platform: None,
                note: None,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp_codex.accepted, 1);
        assert_eq!(imp_codex.by_platform["chatgpt"].accepted, 1);

        let imp_ag = gw2
            .import_bundle(BundleImportOptions {
                text: ag_cpa.json,
                platform: None,
                note: None,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp_ag.accepted, 1);
        assert_eq!(imp_ag.by_platform["antigravity"].accepted, 1);
    }

    #[tokio::test]
    async fn dirty_workbuddy_and_multi_channel_json_repairs_safely_and_blocks_expired_or_downgrade()
    {
        let gw = test_gateway();
        let future_wb_jwt = make_fake_jwt(json!({
            "uid": "wb_user_001",
            "exp": 4102444800i64
        }));
        let older_wb_jwt = make_fake_jwt(json!({
            "uid": "wb_user_001",
            "exp": 4000000000i64
        }));
        let expired_wb_jwt = make_fake_jwt(json!({
            "uid": "wb_user_expired",
            "exp": 1000i64
        }));

        // 模拟真实群友发来的脏 JSON：UTF-8 BOM + Markdown 代码块 + // 注释 + 尾逗号 + 错误的 expiresAt:0 / expiresIn:0 + 过期账号混入 + 豆包 + Loomy
        let dirty_json = format!(
            "\u{FEFF}```json\n{{\n  // 群友导出的混合包\n  \"accounts\": [\n    {{\n      \"name\": \"WB-Main\",\n      \"accessToken\": \"Bearer {future_wb_jwt}\",\n      \"uid\": \"wb_user_001\",\n      \"expiresAt\": 0,\n      \"expiresIn\": 0,\n      \"tasksEnabled\": true,\n      \"realm\": \"cn\",\n    }},\n    {{\n      \"name\": \"WB-Dead\",\n      \"accessToken\": \"{expired_wb_jwt}\",\n      \"tasksEnabled\": false,\n    }},\n    {{\n      \"name\": \"Loomy-1\",\n      \"session\": \"loomy_sess_valid_999\",\n      \"userid\": \"xf_u_88\",\n    }},\n    {{\n      \"name\": \"Doubao-Bad\",\n      \"cookie\": \"ttwid=only_no_session\",\n    }},\n  ],\n}}\n```"
        );

        // 1. 离线预检：应自动识别 WB / Loomy / Doubao，修复 WB 错误 expiresAt，拦截过期的 WB-Dead 和缺 sessionid 的 Doubao-Bad
        let preview = gw
            .inspect_bundle(BundleImportOptions {
                text: dirty_json.clone(),
                safe_disabled: true,
                protect_existing: true,
                ..Default::default()
            })
            .expect("inspect dirty bundle");
        assert_eq!(preview.ready_count, 2);
        assert_eq!(preview.blocked_count, 2);
        assert!(preview.repaired_count >= 1);
        assert_eq!(preview.by_platform.get("workbuddy"), Some(&1));
        assert_eq!(preview.by_platform.get("loomy"), Some(&1));

        // 2. 安全模式导入：新账号默认保持停用（enabled = false），防止未绑代理裸奔
        let imp = gw
            .import_bundle(BundleImportOptions {
                text: dirty_json,
                safe_disabled: true,
                protect_existing: true,
                auto_channel: true,
                ..Default::default()
            })
            .await
            .expect("safe import should succeed for valid items");
        assert_eq!(imp.accepted, 2);
        assert_eq!(imp.blocked, 2);
        let saved_provs = key_providers::list(&gw.db).unwrap();
        assert_eq!(saved_provs.len(), 2);
        assert!(
            saved_provs.iter().all(|p| !p.enabled),
            "安全模式下新导入账号必须默认停用"
        );

        // 3. 防降级保护：用更老的 JWT（4000000000 < 4102444800）覆盖 WB-Main 必须被拒绝保护
        let downgrade_json = json!({
            "platform": "workbuddy",
            "name": "WB-Main",
            "accessToken": older_wb_jwt,
            "uid": "wb_user_001",
            "tasksEnabled": false
        });
        let imp_downgrade = gw
            .import_bundle(BundleImportOptions {
                text: downgrade_json.to_string(),
                safe_disabled: true,
                protect_existing: true,
                ..Default::default()
            })
            .await
            .expect("downgrade attempt should return protected result without error");
        assert_eq!(imp_downgrade.accepted, 0);
        assert_eq!(imp_downgrade.protected, 1);
    }

    #[tokio::test]
    async fn bundle_import_with_specific_proxy_preserves_existing_bound_accounts() {
        let gw = test_gateway();
        let node_a = gw
            .upsert_proxy_node(aetherhub_store::proxy_nodes::ProxyNodeInput {
                name: "Node-A".into(),
                url: "http://127.0.0.1:18081".into(),
                region: Some("US".into()),
                ..Default::default()
            })
            .unwrap();
        let node_b = gw
            .upsert_proxy_node(aetherhub_store::proxy_nodes::ProxyNodeInput {
                name: "Node-B".into(),
                url: "http://127.0.0.1:18082".into(),
                region: Some("JP".into()),
                ..Default::default()
            })
            .unwrap();

        let jwt_first = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "first@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_proxy_keep_001",
                "chatgpt_plan_type": "pro"
            }
        }));
        let jwt_second = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "second@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_proxy_new_002",
                "chatgpt_plan_type": "plus"
            }
        }));

        // 1. 导入首个账号并绑定到 Node-A
        let imp1 = gw
            .import_bundle(BundleImportOptions {
                text: json!({
                    "type": "codex",
                    "access_token": jwt_first,
                    "refresh_token": "rt_first_keep_proxy_001"
                })
                .to_string(),
                proxy_node_id: Some(node_a.id.clone()),
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp1.accepted, 1);

        let first_acct = gw
            .chatgpt
            .list()
            .unwrap()
            .into_iter()
            .find(|a| a.email.as_deref() == Some("first@openai.test"))
            .unwrap();
        let bindings_after_1 = gw.list_account_proxy_bindings();
        assert_eq!(
            bindings_after_1
                .iter()
                .find(|b| b.platform == "chatgpt" && b.account_id == first_acct.id.as_str())
                .map(|b| b.node_id.as_str()),
            Some(node_a.id.as_str())
        );

        // 2. 再导入第二个同平台账号并指定 Node-B：老账号必须保持原绑定 Node-A，不能被覆盖成 Node-B！
        let imp2 = gw
            .import_bundle(BundleImportOptions {
                text: json!({
                    "type": "codex",
                    "access_token": jwt_second,
                    "refresh_token": "rt_second_new_proxy_002"
                })
                .to_string(),
                proxy_node_id: Some(node_b.id.clone()),
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(imp2.accepted, 1);

        let second_acct = gw
            .chatgpt
            .list()
            .unwrap()
            .into_iter()
            .find(|a| a.email.as_deref() == Some("second@openai.test"))
            .unwrap();
        let bindings_after_2 = gw.list_account_proxy_bindings();
        assert_eq!(
            bindings_after_2
                .iter()
                .find(|b| b.platform == "chatgpt" && b.account_id == first_acct.id.as_str())
                .map(|b| b.node_id.as_str()),
            Some(node_a.id.as_str()),
            "已绑定代理的老账号在导入新账号时绝不能被覆盖为新代理节点"
        );
        assert_eq!(
            bindings_after_2
                .iter()
                .find(|b| b.platform == "chatgpt" && b.account_id == second_acct.id.as_str())
                .map(|b| b.node_id.as_str()),
            Some(node_b.id.as_str()),
            "新导入账号应绑定到指定的 Node-B"
        );
    }

    #[tokio::test]
    async fn pool_import_uses_next_unused_name_without_colliding_after_deletion() {
        let gw = test_gateway();
        // Seed "Copilot-2" (simulating that Copilot #1 was deleted while #2 remains)
        key_providers::save(
            &gw.db,
            gw.secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "GitHub Copilot-2".into(),
                website: Some("https://github.com/features/copilot".into()),
                base_url: crate::provider::copilot::COPILOT_DEFAULT_API_BASE.into(),
                api_format: ApiFormat::Copilot,
                auth_field: AuthField::AuthToken,
                models: vec!["gpt-4.1".into()],
                enabled: Some(true),
                api_key: Some("ghu_existing_slot2".into()),
            },
        )
        .unwrap();

        // Import 2 unnamed Copilot JSON entries -> neither should overwrite "GitHub Copilot-2"
        let bundle = json!([
            { "type": "copilot", "token": "ghu_new_entry_a" },
            { "type": "copilot", "token": "ghu_new_entry_b" }
        ])
        .to_string();
        let res = gw
            .import_bundle(BundleImportOptions {
                text: bundle,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 2, "errors: {:?}", res.errors);

        let all = key_providers::list(&gw.db).unwrap();
        assert_eq!(all.len(), 3, "existing GitHub Copilot-2 must be preserved");
        let slot2 = all.iter().find(|p| p.name == "GitHub Copilot-2").unwrap();
        let slot2_secret = key_providers::load_key(gw.secrets.as_ref(), &slot2.id).unwrap();
        assert_eq!(slot2_secret.expose(), "ghu_existing_slot2");
    }

    #[tokio::test]
    async fn cross_platform_same_name_or_id_does_not_overwrite_other_platform() {
        let gw = test_gateway();
        let copilot = key_providers::save(
            &gw.db,
            gw.secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "SharedAccount".into(),
                website: Some("https://github.com/features/copilot".into()),
                base_url: crate::provider::copilot::COPILOT_DEFAULT_API_BASE.into(),
                api_format: ApiFormat::Copilot,
                auth_field: AuthField::AuthToken,
                models: vec!["gpt-4.1".into()],
                enabled: Some(true),
                api_key: Some("ghu_original_copilot_secret".into()),
            },
        )
        .unwrap();

        let future_exp = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            + 7200;
        let wb_jwt = make_fake_jwt(json!({ "exp": future_exp, "sub": "wb_user_1" }));

        let incoming = json!([
            {
                "id": copilot.id,
                "name": "SharedAccount",
                "platform": "workbuddy",
                "credentials": {
                    "accessToken": wb_jwt,
                    "uid": "wb_uid_1"
                }
            },
            {
                "id": copilot.id,
                "name": "SharedAccount",
                "platform": "provider",
                "credentials": {
                    "api_key": "sk-generic-provider-key",
                    "base_url": "https://api.example.com/v1",
                    "api_format": "openai_chat"
                }
            }
        ])
        .to_string();

        let res = gw
            .import_bundle(BundleImportOptions {
                text: incoming,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 2, "errors: {:?}", res.errors);

        let all = key_providers::list(&gw.db).unwrap();
        assert_eq!(all.len(), 3, "each platform must keep its own provider row");
        let saved_copilot = key_providers::get(&gw.db, &copilot.id).unwrap();
        assert_eq!(saved_copilot.api_format, ApiFormat::Copilot);
        let copilot_secret = key_providers::load_key(gw.secrets.as_ref(), &copilot.id).unwrap();
        assert_eq!(copilot_secret.expose(), "ghu_original_copilot_secret");
        assert!(all.iter().any(|p| p.api_format == ApiFormat::Workbuddy));
        assert!(all.iter().any(|p| p.api_format == ApiFormat::OpenaiChat));
    }

    #[tokio::test]
    async fn safe_disabled_disables_new_gemini_web_bare_cookie_and_rejects_bad_proxy() {
        let gw = test_gateway();
        let existing = gw
            .gemini_web
            .import_cookie(
                "__Secure-1PSID=existing_psid_val; __Secure-1PSIDTS=existing_ts",
                Some("old@google.test".into()),
                None,
            )
            .unwrap();
        assert!(existing.enabled);

        // Nonexistent explicit proxy_node_id must fail up front without leaking host IP
        let bad_proxy_err = gw
            .import_bundle(BundleImportOptions {
                text: "__Secure-1PSID=new_psid_val; __Secure-1PSIDTS=new_ts".into(),
                proxy_node_id: Some("missing-node-id".into()),
                auto_channel: false,
                ..Default::default()
            })
            .await;
        assert!(bad_proxy_err.is_err());

        let res = gw
            .import_bundle(BundleImportOptions {
                text: "__Secure-1PSID=new_psid_val; __Secure-1PSIDTS=new_ts".into(),
                safe_disabled: true,
                auto_channel: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 1, "errors: {:?}", res.errors);

        let all = gw.gemini_web.list().unwrap();
        assert_eq!(all.len(), 2);
        let old_after = all.iter().find(|a| a.id == existing.id).unwrap();
        let new_after = all.iter().find(|a| a.id != existing.id).unwrap();
        assert!(
            old_after.enabled,
            "pre-existing gemini-web account must stay enabled"
        );
        assert!(
            !new_after.enabled,
            "newly imported bare-cookie gemini-web account must be disabled under safe_disabled"
        );
    }
}
