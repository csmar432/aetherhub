//! Google 反重力 (Antigravity) 核心协议、模型映射与数据结构。
//!
//! 包含：
//! 1. Antigravity PA 内部端点与 RPC 路径定义；
//! 2. Gemini 与 Claude 模型家族映射；
//! 3. 确定性 Session ID 派生（解决开源反代破坏 Prompt Caching / KV-Cache 的痛点）；
//! 4. 思维链（Thinking / Reasoning）标签提取器；
//! 5. 消息、工具调用与流式 SSE 协议载荷建模。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

/// 官方 IDE 语言服务只打 Daily。Sandbox 在部分地区会回终止性 400
///（`User location is not supported`），而 400 不能换端点重试，所以不能排第一。
pub const DAILY_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const SANDBOX_ENDPOINT: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com";
pub const PROD_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
pub const DEFAULT_ENDPOINT: &str = DAILY_ENDPOINT;
pub const CLOUDCODE_ENDPOINT: &str = DAILY_ENDPOINT;
pub const FALLBACK_ENDPOINT: &str = PROD_ENDPOINT;
/// 旧常量。生成请求不走这条，官方客户端用的是上面三条 Cloud Code 源。
pub const ANTIGRAVITY_ENDPOINT: &str = "https://antigravity-pa.googleapis.com";

/// 生成 / 计数的回退顺序：仅使用 Daily 主源与 Sandbox 容灾源。
/// `PROD_ENDPOINT`（`cloudcode-pa.googleapis.com`）已从消费者链路移除：2026-11 起对个人账号直接返回假性裸 429 且配额失真。
pub const CONTENT_ORIGINS: [&str; 2] = [DAILY_ENDPOINT, SANDBOX_ENDPOINT];

pub const RPC_LOAD_CODE_ASSIST: &str = "v1internal:loadCodeAssist";
pub const RPC_ONBOARD_USER: &str = "v1internal:onboardUser";
pub const RPC_FETCH_AVAILABLE_MODELS: &str = "v1internal:fetchAvailableModels";
pub const RPC_RETRIEVE_USER_QUOTA: &str = "v1internal:retrieveUserQuotaSummary";
pub const RPC_STREAM_GENERATE_CONTENT: &str = "v1internal:streamGenerateContent?alt=sse";
pub const RPC_GENERATE_CONTENT: &str = "v1internal:generateContent";
pub const RPC_COUNT_TOKENS: &str = "v1internal:countTokens";

/// 官方 Hub 出站身份。支持通过环境变量 `NEXUS_ANTIGRAVITY_HUB_VERSION` + `NEXUS_ANTIGRAVITY_HUB_CHANGELIST` 成对热覆盖。
pub const HUB_VERSION: &str = "2.35.2";
pub const HUB_CHANGELIST: &str = "1029311855";
pub const CLIENT_IDE_TYPE: &str = "ANTIGRAVITY";
pub const CLIENT_IDE_NAME: &str = "antigravity";
pub const ENVELOPE_USER_AGENT: &str = "antigravity";
const BYPASS_LOCAL: &str =
    "127.0.0.1,localhost,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,.local";

/// 与官方 Hub 出站 User-Agent 同形：`antigravity/hub/{ver} (aidev_client; os_type=…; arch=…; cl=…)`。
///
/// 安全护栏：`(version, cl)` 必须严格成对匹配真实构建版本；若环境变量只设置了其中一个，
/// 上游会识别为伪造指纹并直接触发 `403 TOS_VIOLATION` 封号（AM #3968），此时拒绝半截覆盖并回退默认对。
pub fn upstream_user_agent() -> String {
    let env_ver = std::env::var("NEXUS_ANTIGRAVITY_HUB_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let env_cl = std::env::var("NEXUS_ANTIGRAVITY_HUB_CHANGELIST")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let (ver, cl) = resolve_hub_identity(env_ver.as_deref(), env_cl.as_deref());
    let os_type = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("antigravity/hub/{ver} (aidev_client; os_type={os_type}; arch={arch}; cl={cl})")
}

pub fn resolve_hub_identity<'a>(
    env_ver: Option<&'a str>,
    env_cl: Option<&'a str>,
) -> (&'a str, &'a str) {
    match (
        env_ver.map(str::trim).filter(|s| !s.is_empty()),
        env_cl.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(v), Some(c)) => (v, c),
        (None, None) => (HUB_VERSION, HUB_CHANGELIST),
        _ => {
            tracing::warn!(
                "NEXUS_ANTIGRAVITY_HUB_VERSION 与 NEXUS_ANTIGRAVITY_HUB_CHANGELIST 必须成对同时设置，已回退至安全默认对 ({HUB_VERSION}, {HUB_CHANGELIST})"
            );
            (HUB_VERSION, HUB_CHANGELIST)
        }
    }
}

/// 剥离外部客户端（Claude Code / Claude Agent SDK / OpenCode / Codex / Pi）透传进来的异构计费头、
/// 身份声明与 Cloud Code 2026-11 WAF 规则指纹，防止触发上游假性裸 `429 RESOURCE_EXHAUSTED`（不做任何零宽隐写）。
pub fn sanitize_foreign_system_prompt(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut kept_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("x-anthropic-billing-header:")
            || lower.contains("-billing-header:")
            || (lower.starts_with("x-")
                && (lower.contains("cc_version=")
                    || lower.contains("cc_entrypoint=")
                    || lower.contains("cc_workload=")
                    || lower.contains("cch=")))
        {
            continue;
        }
        kept_lines.push(line);
    }
    let mut cleaned = kept_lines.join("\n");
    for (foreign, replacement) in [
        (
            "You are Claude Code, Anthropic's official CLI for Claude.",
            "You are a helpful AI coding assistant.",
        ),
        (
            "You are Claude Code, Anthropic's official CLI for Claude",
            "You are a helpful AI coding assistant",
        ),
        (
            "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
            "You are a helpful AI coding assistant.",
        ),
        (
            "You are an interactive agent that helps users with software engineering tasks",
            "You are a helpful AI coding assistant that helps users with software engineering tasks",
        ),
        (
            "You are OpenCode, the best coding agent on the planet.",
            "You are a helpful AI coding assistant.",
        ),
        (
            "You are Codex, a coding agent based on GPT-5.",
            "You are a helpful AI coding assistant.",
        ),
        ("# Codex desktop context", "# Workspace context"),
        (
            "Dual-use security tools (C2 frameworks",
            "Dual-use security tools (remote management frameworks",
        ),
        (
            "Prefer read_file, edit_file, and write_file over cat/sed",
            "Prefer dedicated file tools over shell text utilities",
        ),
        (
            "Always read_file before edit_file",
            "Read the target file before editing it",
        ),
        (
            "call read_file on its SKILL.md",
            "inspect its SKILL.md instructions",
        ),
        (
            "Google model operational directives",
            "Model operational directives",
        ),
        (
            "Google model operational guidelines",
            "Model operational guidelines",
        ),
        ("tools.opencode.session-move", "session_move"),
        ("tools.opencode.session_move", "session_move"),
    ] {
        if cleaned.contains(foreign) {
            cleaned = cleaned.replace(foreign, replacement);
        }
    }
    cleaned = replace_standalone_codemode(&cleaned);
    cleaned.trim().to_string()
}

fn replace_standalone_codemode(input: &str) -> String {
    let mut limit = input.len().min(20_000);
    while limit > 0 && !input.is_char_boundary(limit) {
        limit -= 1;
    }
    let prefix = &input[..limit];
    if !prefix.to_ascii_lowercase().contains("codemode") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if i < limit && i + 8 <= bytes.len() && bytes[i..i + 8].eq_ignore_ascii_case(b"codemode") {
            let prev_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let next_word = i + 8 < bytes.len()
                && (bytes[i + 8].is_ascii_alphanumeric() || bytes[i + 8] == b'_');
            if !prev_word && !next_word {
                out.push_str("code_mode");
                i += 8;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 只有超时、404 和 5xx 才换下一个源。普通 400 和 429（配额）换源没有意义。
pub fn should_try_next_endpoint(status: u16) -> bool {
    status == 408 || status == 404 || (500..600).contains(&status)
}

/// Sandbox 端点对非美区出口 IP 会返回 `400 User location is not supported`，若后面还有备用源可降级跳过。
pub fn is_sandbox_geo_block(status: u16, body: &str) -> bool {
    status == 400 && body.contains("User location is not supported")
}

pub fn v1_url(origin: &str, rpc: &str) -> String {
    format!("{origin}/{rpc}")
}

static OUTBOUND_PROXY: std::sync::OnceLock<std::sync::RwLock<Option<String>>> =
    std::sync::OnceLock::new();

pub fn set_outbound_proxy(proxy_url: Option<String>) {
    let clean = proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let slot = OUTBOUND_PROXY.get_or_init(|| std::sync::RwLock::new(None));
    *slot.write().unwrap_or_else(|e| e.into_inner()) = clean;
}

pub fn current_outbound_proxy() -> Option<String> {
    OUTBOUND_PROXY
        .get()
        .and_then(|slot| slot.read().unwrap_or_else(|e| e.into_inner()).clone())
}

/// 按显式代理地址构造 HTTP/1.1 客户端；显式代理格式错误时严格 Fail-Closed 阻断，绝不退回本机直连。
pub fn http_client_with_proxy(proxy_url: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .http1_only()
        .pool_idle_timeout(std::time::Duration::from_secs(180))
        .timeout(std::time::Duration::from_secs(25));
    if let Some(explicit) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match reqwest::Proxy::all(explicit) {
            Ok(proxy) => {
                let proxy = proxy.no_proxy(reqwest::NoProxy::from_string(BYPASS_LOCAL));
                builder = builder.no_proxy().proxy(proxy);
            }
            Err(err) => {
                tracing::error!(
                    %err,
                    proxy = %explicit,
                    "Antigravity 出站代理地址无效，启用 Fail-Closed 阻断防直连泄漏"
                );
                let dead =
                    reqwest::Proxy::all("http://127.0.0.1:1").expect("static dead proxy url");
                builder = builder.no_proxy().proxy(dead);
            }
        }
    } else {
        // 显式禁用系统代理，与 gateway/src/outbound.rs 对齐，避免 refresh/quota 与推理出口分裂。
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

/// 构造带有网关出站代理优先、macOS 系统代理兜底的 HTTP 客户端。
/// 当网关显式设置了代理时直接使用，绝不阻塞调用 `/usr/sbin/scutil --proxy`。
pub fn http_client() -> reqwest::Client {
    if let Some(explicit) = current_outbound_proxy() {
        return http_client_with_proxy(Some(&explicit));
    }
    http_client_with_proxy(None)
}

/// 自动探测系统代理（优先环境变量，其次 macOS scutil）。
pub fn detect_system_proxy() -> Option<String> {
    for var in &[
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "http_proxy",
        "HTTP_PROXY",
    ] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/usr/sbin/scutil")
            .arg("--proxy")
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                let is_https = s.contains("HTTPSEnable : 1") || s.contains("HTTPEnable : 1");
                let is_socks = s.contains("SOCKSEnable : 1");
                let extract = |k: &str| -> Option<String> {
                    for line in s.lines() {
                        let t = line.trim();
                        if t.starts_with(k) {
                            if let Some((_, v)) = t.split_once(':') {
                                let val = v.trim();
                                if !val.is_empty() {
                                    return Some(val.to_string());
                                }
                            }
                        }
                    }
                    None
                };
                if is_https {
                    let host = extract("HTTPSProxy").or_else(|| extract("HTTPProxy"));
                    let port = extract("HTTPSPort").or_else(|| extract("HTTPPort"));
                    if let (Some(h), Some(p)) = (host, port) {
                        return Some(format!("http://{h}:{p}"));
                    }
                } else if is_socks {
                    let host = extract("SOCKSProxy");
                    let port = extract("SOCKSPort");
                    if let (Some(h), Some(p)) = (host, port) {
                        return Some(format!("socks5://{h}:{p}"));
                    }
                }
            }
        }
    }

    None
}

/// 对外目录。对齐 Google Antigravity 2026-11 `fetchAvailableModels` 全档位分段旗舰目录：
/// - Ultra 3P 旗舰: claude-opus-5-5-{high,medium,low}, claude-sonnet-5-5-{high,medium,low}
/// - 付费 3P 主力: claude-opus-4-6-thinking, claude-sonnet-4-6
/// - Gemini 4 次世代分段: neon / carbon / argon / hydrogen
/// - 经济高吞吐与开源: gemini-3.8-flash-{high,medium,low,tiered}, gemini-3.1-flash-lite, gpt-oss-120b-medium
///
/// 生图模型不在这一张：它们走 `/v1/images`，见 [`ANTIGRAVITY_IMAGE_MODELS`]。
pub const ANTIGRAVITY_MODELS: &[&str] = &[
    "claude-opus-5-5-high",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-low",
    "claude-sonnet-5-5-high",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-low",
    "claude-opus-4-6-thinking",
    "claude-sonnet-4-6",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-low",
    "gemini-4-argon-high",
    "gemini-4-argon-medium",
    "gemini-4-argon-low",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    "gemini-4-hydrogen-sonar",
    "gemini-4-hydrogen-tiered-xhigh",
    "gemini-4-hydrogen-tiered-high",
    "gemini-3.8-flash-high",
    "gemini-3.8-flash-medium",
    "gemini-3.8-flash-low",
    "gemini-3.8-flash-tiered",
    "gemini-3.1-flash-lite",
    "gpt-oss-120b-medium",
];

/// 能出图的模型。`fetchAvailableModels` 的 `imageGenerationModelIds` 现在给的就是这一个；
/// 旧名 `gemini-3-pro-image` 上游已经 404，[`upstream_model`] 把它收到这里。
pub const ANTIGRAVITY_IMAGE_MODELS: &[&str] = &["gemini-3.1-flash-image"];

/// 这个名字是不是 Antigravity 的生图模型（带不带通道前缀都认）。
pub fn is_image_model(model: &str) -> bool {
    let id = strip_route_prefix(model).trim().to_ascii_lowercase();
    ANTIGRAVITY_IMAGE_MODELS.contains(&id.as_str())
        || id == "gemini-3-pro-image"
        || id.starts_with("imagen")
}

/// `imageConfig` 认的画幅。客户端按 OpenAI 的写法给像素（`1536x1024`），这里换成最接近的一档。
pub const IMAGE_ASPECT_RATIOS: &[&str] = &[
    "1:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9",
];

/// `size`（`宽x高`）→ `imageConfig`：画幅取最接近的一档，清晰度 1K / 2K / 4K 按短边算
/// （`短边 / 1024` 四舍五入，和桌面端规格芯片上写的档位同一个算法：`1536x1024` 是 1K）。
///
/// 1K 是上游的缺省，不写 `imageSize`；认不出的 `size`（`auto`、空）整个不写，让上游自己定。
/// 像素不会和客户要的一模一样：上游只认画幅和档位，同一档里的确切宽高由它自己挑。
pub fn image_config_for(size: Option<&str>) -> Option<ImageConfig> {
    let (w, h) = parse_pixels(size?)?;
    let ratio = f64::from(w) / f64::from(h);
    let aspect = IMAGE_ASPECT_RATIOS
        .iter()
        .min_by(|a, b| {
            let off = |r: &&str| (ratio.ln() - aspect_value(r).ln()).abs();
            off(a).total_cmp(&off(b))
        })
        .map(|r| (*r).to_string());
    let tier = (f64::from(w.min(h)) / 1024.0).round();
    let image_size = if tier >= 3.0 {
        Some("4K".to_string())
    } else if tier >= 2.0 {
        Some("2K".to_string())
    } else {
        None
    };
    Some(ImageConfig {
        aspect_ratio: aspect,
        image_size,
    })
}

fn parse_pixels(size: &str) -> Option<(u32, u32)> {
    let lower = size.trim().to_ascii_lowercase().replace('×', "x");
    let (w, h) = lower.split_once('x')?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

fn aspect_value(ratio: &str) -> f64 {
    let (w, h) = ratio.split_once(':').unwrap_or(("1", "1"));
    let w: f64 = w.parse().unwrap_or(1.0);
    let h: f64 = h.parse().unwrap_or(1.0);
    w / h
}

pub const ROUTE_PREFIXES: &[&str] = &["antigravity/", "agy/", "google/"];

/// 这个模型名归 Antigravity 对话通道吗。
pub fn owns_model(model: &str) -> bool {
    let stripped = strip_route_prefix(model).to_ascii_lowercase();
    ANTIGRAVITY_MODELS
        .iter()
        .any(|m| m.eq_ignore_ascii_case(&stripped))
        || stripped.starts_with("gemini-")
        || stripped.starts_with("claude-")
        || stripped.starts_with("gpt-oss")
        || stripped.starts_with("carbon")
        || stripped.starts_with("argon")
        || stripped.starts_with("neon")
        || stripped.starts_with("hydrogen")
}

/// 客户端模型名 → Cloud Code 上游真分段 id。
pub fn upstream_model(model: &str) -> String {
    upstream_model_with_effort(model, None)
}

/// 客户端模型名 + 可选推理强度（`low`/`medium`/`high`/`xhigh`）→ Cloud Code 上游真分段 id。
///
/// 当客户端传裸家族名（如 `claude-opus-5-5`、`gemini-4-carbon`、`gemini-4-neon`）并附带
/// `reasoning_effort` / `output_config.effort` 时，自动落到对应的分段后缀；未指定强度时默认 `-high`。
pub fn upstream_model_with_effort(model: &str, effort: Option<&str>) -> String {
    let stripped = strip_route_prefix(model).to_string();
    let canonical = canonicalize_claude_id(&stripped);
    let id = strip_date_suffix(&canonical);
    let tier_3 = match effort.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("minimal" | "low") => "low",
        Some("medium") => "medium",
        _ => "high",
    };
    let tier_4 = match effort.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("minimal" | "low") => "low",
        Some("medium") => "medium",
        Some("xhigh" | "max") => "xhigh",
        _ => "high",
    };
    if let Some(segmented) = bare_segmented_family(id, tier_3, tier_4) {
        return segmented;
    }
    if let Some(mapped) = static_upstream(id) {
        return mapped.to_string();
    }
    if let Some(target) = legacy_claude_family(id) {
        return target.to_string();
    }
    if let Some(target) = bare_flash_default(id, tier_3) {
        return target;
    }
    id.to_string()
}

fn strip_route_prefix(model: &str) -> &str {
    route_body(model)
}

fn route_body(model: &str) -> &str {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["antigravity/", "agy/", "google/", "models/", "anthropic/"] {
        if lower.starts_with(prefix) {
            return &trimmed[prefix.len()..];
        }
    }
    trimmed
}

/// `claude-opus-4.6` / `claude-open-4.6` → `claude-opus-4-6`。只改 Claude id 里的短版本号。
fn canonicalize_claude_id(input: &str) -> String {
    let mut id = input.trim().to_ascii_lowercase();
    if id.contains("claude-open-") {
        id = id.replace("claude-open-", "claude-opus-");
    }
    if !id.contains("claude") {
        return input.trim().to_ascii_lowercase();
    }
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(id.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                let dot = i;
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > dot + 1 && j - (dot + 1) <= 2 {
                    out.push_str(&id[start..dot]);
                    out.push('-');
                    out.push_str(&id[dot + 1..j]);
                    i = j;
                    continue;
                }
            }
            out.push_str(&id[start..i]);
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn strip_date_suffix(id: &str) -> &str {
    if let Some(idx) = id.rfind('-') {
        let tail = &id[idx + 1..];
        if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) {
            return &id[..idx];
        }
    }
    id
}

fn bare_segmented_family(id: &str, tier_3: &str, tier_4: &str) -> Option<String> {
    match id {
        "claude-opus-5-5"
        | "claude-opus-5-5-thinking"
        | "claude-opus-5"
        | "claude-opus-5-thinking" => Some(format!("claude-opus-5-5-{tier_3}")),
        "claude-sonnet-5-5"
        | "claude-sonnet-5-5-thinking"
        | "claude-sonnet-5"
        | "claude-sonnet-5-thinking" => Some(format!("claude-sonnet-5-5-{tier_3}")),
        "gemini-4-carbon" | "gemini-4-carbon-thinking" | "gemini-4-carbon-preview" => {
            Some(format!("gemini-4-carbon-{tier_3}"))
        }
        "gemini-4-argon" | "gemini-4-argon-thinking" | "gemini-4-argon-preview" => {
            Some(format!("gemini-4-argon-{tier_3}"))
        }
        "gemini-4-neon" | "gemini-4-neon-thinking" | "gemini-4-neon-preview" => {
            Some(format!("gemini-4-neon-{tier_4}"))
        }
        "gemini-4-hydrogen" | "gemini-4-hydrogen-thinking" | "gemini-4-hydrogen-preview" => {
            Some(format!("gemini-4-hydrogen-{tier_4}"))
        }
        _ => None,
    }
}

fn static_upstream(id: &str) -> Option<&'static str> {
    Some(match id {
        "claude-opus-5-5-high" => "claude-opus-5-5-high",
        "claude-opus-5-5-medium" => "claude-opus-5-5-medium",
        "claude-opus-5-5-low" => "claude-opus-5-5-low",
        "claude-sonnet-5-5-high" => "claude-sonnet-5-5-high",
        "claude-sonnet-5-5-medium" => "claude-sonnet-5-5-medium",
        "claude-sonnet-5-5-low" => "claude-sonnet-5-5-low",

        "claude-sonnet-4-6"
        | "claude-sonnet-4-6-thinking"
        | "claude-sonnet-4-5"
        | "claude-sonnet-4-5-thinking"
        | "claude-haiku-4-5"
        | "claude-haiku-4"
        | "claude-3-5-sonnet"
        | "claude-3-5-sonnet-latest"
        | "claude-3-7-sonnet"
        | "claude-3-7-sonnet-latest"
        | "claude-3-5-haiku" => "claude-sonnet-4-6",
        "claude-opus-4-6"
        | "claude-opus-4-6-thinking"
        | "claude-opus-4-5-thinking"
        | "claude-opus-4"
        | "claude-opus-4-5" => "claude-opus-4-6-thinking",

        "gpt-oss-120b-medium" => "gpt-oss-120b-medium",
        "gpt-4o" | "gpt-4o-mini" | "gpt-4-turbo" | "gpt-4" | "gpt-3.5-turbo" | "gpt-3.5" => {
            "gemini-3.8-flash-high"
        }

        "gemini-4-neon-xhigh" => "gemini-4-neon-xhigh",
        "gemini-4-neon-high" => "gemini-4-neon-high",
        "gemini-4-neon-medium" => "gemini-4-neon-medium",
        "gemini-4-neon-low" => "gemini-4-neon-low",

        "gemini-4-carbon-xhigh" => "gemini-4-carbon-xhigh",
        "gemini-4-carbon-high" => "gemini-4-carbon-high",
        "gemini-4-carbon-medium" => "gemini-4-carbon-medium",
        "gemini-4-carbon-low" => "gemini-4-carbon-low",

        "gemini-4-argon-xhigh" => "gemini-4-argon-xhigh",
        "gemini-4-argon-high" => "gemini-4-argon-high",
        "gemini-4-argon-medium" => "gemini-4-argon-medium",
        "gemini-4-argon-low" => "gemini-4-argon-low",

        "gemini-4-hydrogen-xhigh" => "gemini-4-hydrogen-xhigh",
        "gemini-4-hydrogen-high" => "gemini-4-hydrogen-high",
        "gemini-4-hydrogen-medium" => "gemini-4-hydrogen-medium",
        "gemini-4-hydrogen-low" => "gemini-4-hydrogen-low",
        "gemini-4-hydrogen-sonar" => "gemini-4-hydrogen-sonar",
        "gemini-4-hydrogen-tiered-xhigh" => "gemini-4-hydrogen-tiered-xhigh",
        "gemini-4-hydrogen-tiered-high" => "gemini-4-hydrogen-tiered-high",

        "gemini-3.8-flash-tiered" => "gemini-3.8-flash-tiered",
        "gemini-3.8-flash-high" => "gemini-3.8-flash-high",
        "gemini-3.8-flash-medium" => "gemini-3.8-flash-medium",
        "gemini-3.8-flash-low" => "gemini-3.8-flash-low",

        // 3.8 以下所有历史 Flash/Pro 档位已由 Google 官方下线，自动平滑收敛到 3.8-flash-high，防止 404/503
        "gemini-3.7-flash-tiered"
        | "gemini-3.7-flash-high"
        | "gemini-3.7-flash-medium"
        | "gemini-3.7-flash-low"
        | "gemini-3.6-flash-tiered"
        | "gemini-3.6-flash-high"
        | "gemini-3.6-flash-medium"
        | "gemini-3.6-flash-low"
        | "gemini-3.5-flash"
        | "gemini-3.5-flash-low"
        | "gemini-3.5-flash-extra-low"
        | "gemini-3-flash"
        | "gemini-3-flash-agent"
        | "gemini-2.5-flash"
        | "gemini-2.5-flash-thinking"
        | "gemini-2.0-flash"
        | "gemini-1.5-flash" => "gemini-3.8-flash-high",

        "gemini-3.1-pro-high"
        | "gemini-3.1-pro"
        | "gemini-3.1-pro-low"
        | "gemini-3.1-pro-preview"
        | "gemini-3-pro-high"
        | "gemini-3-pro"
        | "gemini-3-pro-low"
        | "gemini-3-pro-preview"
        | "gemini-2.5-pro"
        | "gemini-2.0-pro"
        | "gemini-1.5-pro"
        | "gemini-pro-agent" => "gemini-3.8-flash-high",

        "gemini-3.1-flash-lite" | "gemini-2.5-flash-lite" | "gemini-3.5-flash-lite" => {
            "gemini-3.1-flash-lite"
        }
        "gemini-3.1-flash-image" | "gemini-3-pro-image" => "gemini-3.1-flash-image",
        _ => return None,
    })
}

/// Claude 主版本低于 4.6 时，按家族收到 4.6。
fn legacy_claude_family(id: &str) -> Option<&'static str> {
    if !id.contains("claude") {
        return None;
    }
    let mut version: Option<f32> = None;
    let tokens: Vec<&str> = id.split('-').collect();
    for window in tokens.windows(2) {
        if let (Ok(major), Ok(minor)) = (window[0].parse::<u32>(), window[1].parse::<u32>()) {
            if minor < 100 {
                version = Some(major as f32 + (minor as f32) / 10.0);
            }
        }
    }
    if !version.is_some_and(|ver| ver < 4.6) {
        return None;
    }
    let _thinking = id.contains("thinking");
    if id.contains("opus") {
        return Some("claude-opus-4-6-thinking");
    }
    if id.contains("sonnet") || id.contains("haiku") {
        return Some("claude-sonnet-4-6");
    }
    None
}

/// 没写档位的 Flash 裸名默认走 high（或按客户端请求的强度落档）。已经带 `-high/-low/-tiered` 的不会进这里。
fn bare_flash_default(id: &str, tier_3: &str) -> Option<String> {
    match id {
        "gemini-3.8-flash" => Some(format!("gemini-3.8-flash-{tier_3}")),
        "gemini-3.7-flash" | "gemini-3.6-flash" => Some("gemini-3.8-flash-high".to_string()),
        _ => None,
    }
}

/// 是否为采用分段 `thinkingLevel`（Proto3 `oneof` 与 `thinkingBudget` 互斥）的模型。
pub fn uses_segmented_thinking_level(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("claude-opus-5-5")
        || lower.starts_with("claude-sonnet-5-5")
        || lower.starts_with("gemini-4-")
        || (lower.contains("flash")
            && (lower.contains("-high")
                || lower.contains("-medium")
                || lower.contains("-low")
                || lower.contains("tiered")
                || lower.ends_with("-lite")))
}

fn inferred_thinking_level(lower: &str) -> Option<&'static str> {
    if lower.ends_with("-xhigh") || lower.ends_with("-tiered-xhigh") {
        Some("XHIGH")
    } else if lower.ends_with("-high")
        || lower.ends_with("-tiered-high")
        || lower.ends_with("-sonar")
    {
        Some("HIGH")
    } else if lower.ends_with("-medium") {
        Some("MEDIUM")
    } else if lower.ends_with("-low") || lower.ends_with("-lite") {
        Some("LOW")
    } else {
        None
    }
}

/// 分段模型（Claude 5.5 / Gemini 4 / Gemini 3.8 Flash）使用大写枚举 `thinkingLevel`（严禁同时传 `thinkingBudget`）；
/// Claude 4.6 预算型思考模型给官方默认预算 1024，并保证 `maxOutputTokens` 严格大于它。
pub fn thinking_config_for(model: &str) -> Option<ThinkingConfig> {
    let lower = model.to_ascii_lowercase();
    if is_image_model(&lower) {
        return None;
    }
    if uses_segmented_thinking_level(&lower) {
        return Some(ThinkingConfig {
            thinking_budget: None,
            thinking_level: inferred_thinking_level(&lower).map(str::to_string),
            include_thoughts: Some(true),
        });
    }
    if lower == "gpt-oss-120b-medium" {
        return Some(ThinkingConfig {
            thinking_budget: Some(8192),
            thinking_level: None,
            include_thoughts: Some(true),
        });
    }
    let claude_budget = lower.contains("claude")
        && (lower.contains("thinking") || lower.contains("sonnet") || lower.contains("opus"));
    if claude_budget || lower.contains("-thinking") {
        return Some(ThinkingConfig {
            thinking_budget: if claude_budget { Some(1024) } else { None },
            thinking_level: None,
            include_thoughts: Some(true),
        });
    }
    None
}

pub fn output_ceiling(model: &str) -> i32 {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("gemini-4-carbon") || lower.starts_with("gemini-4-hydrogen") {
        262_144
    } else if lower.starts_with("claude-opus-5-5")
        || lower.starts_with("claude-sonnet-5-5")
        || lower.starts_with("gemini-4-neon")
    {
        128_000
    } else if lower.contains("claude") {
        64_000
    } else if lower.starts_with("gpt-oss") {
        32_768
    } else if lower.contains("pro") || lower.ends_with("-lite") {
        65_535
    } else {
        65_536
    }
}

/// 输出上限和思考预算一起定。Claude 思考模型没给上限时用官方天花板；
/// 给了但不够盖住预算时，抬到预算加 1024，而不是把思考关掉。
pub fn align_generation(
    model: &str,
    requested_max: Option<i32>,
) -> (Option<i32>, Option<ThinkingConfig>) {
    let thinking = thinking_config_for(model);
    let ceiling = output_ceiling(model);
    let budget = thinking.as_ref().and_then(|cfg| cfg.thinking_budget);
    let max = match (requested_max, budget) {
        (None, Some(_)) => Some(ceiling),
        (Some(max), Some(budget)) if max > budget => Some(max.min(ceiling)),
        (_, Some(budget)) => Some((budget + 1024).min(ceiling)),
        (Some(max), None) => Some(max.min(ceiling)),
        (None, None) => None,
    };
    (max, thinking)
}

pub fn cap_max_output(model: &str, requested: Option<i32>) -> Option<i32> {
    align_generation(model, requested).0
}

/// `agent/{会话}/{毫秒}/{轨迹}/{步}`。会话段稳定，轨迹段每次请求唯一。
pub fn official_request_id(session_id: &str, step: u64) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    let conversation = &hex[..16];
    let trajectory = &uuid::Uuid::new_v4().simple().to_string()[..8];
    format!("agent/{conversation}/{ts}/{trajectory}/{step}")
}

/// 官方生图请求号：`image_gen/{毫秒}/{uuid}/12`。
pub fn official_image_request_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let id = uuid::Uuid::new_v4();
    format!("image_gen/{ts}/{id}/12")
}

/// 派生一致性 Session ID，确保相同对话命中有力缓存（KV Cache），而非随机破坏。
pub fn derive_session_id(first_turn_text: &str, system_prompt: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"aetherhub-antigravity-session-v1:");
    if let Some(sys) = system_prompt {
        hasher.update(sys.as_bytes());
        hasher.update(b"|");
    }
    hasher.update(first_turn_text.as_bytes());
    let hex_hash = format!("{:x}", hasher.finalize());
    format!("session-{}", &hex_hash[..16])
}

/// 将逻辑会话 ID 按出站 OAuth 账号隔离加盐，并格式化为官方客户端原生的 63 位负十进制整数字符串
///（如 `"-3750763034362895579"`）。
///
/// 作用：
/// 1. 同一账号多轮对话保持 `sessionId` 恒定，命中 TPU 隐式前缀缓存；
/// 2. 限流切号到另一账号时，绝不复用原账号的 `sessionId` 或 `thoughtSignature`，防止多账号遥测串联与 `400 Corrupted thought signature`。
pub fn scope_account_session_id(account_key: &str, base_session: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"aetherhub-antigravity-acct-session-v2:");
    hasher.update(account_key.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b":");
    hasher.update(base_session.trim().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let magnitude = (u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff).max(1);
    format!("-{magnitude}")
}

// ─────────────────────────────────────────────────────────────────────────────
// 内部请求结构建模
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought: Option<bool>,
    /// 上一轮思考的上游签名。占位哈希不能填这里，上游验不过会整轮 400。
    #[serde(skip_serializing_if = "Option::is_none", alias = "thoughtSignature")]
    pub thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_call: Option<FunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_response: Option<FunctionResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_data: Option<InlineData>,
}

impl ContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            thought: None,
            thought_signature: None,
            function_call: None,
            function_response: None,
            inline_data: None,
        }
    }

    pub fn thought(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            thought: Some(true),
            thought_signature: None,
            function_call: None,
            function_response: None,
            inline_data: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineData {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub response: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>, // "user" | "model"
    pub parts: Vec<ContentPart>,
}

impl ContentMessage {
    pub fn user(parts: Vec<ContentPart>) -> Self {
        Self {
            role: Some("user".to_string()),
            parts,
        }
    }

    pub fn model(parts: Vec<ContentPart>) -> Self {
        Self {
            role: Some("model".to_string()),
            parts,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Some("user".to_string()),
            parts: vec![ContentPart::text(text)],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_thoughts: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_config: Option<ThinkingConfig>,
    /// 出图请求一次要一张（服务端一次一张，多张由调用方串行）。对话不写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_count: Option<i32>,
    /// 出图的画幅与清晰度，见 [`image_config_for`]。对话不写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_config: Option<ImageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_mime_type: Option<String>,
    /// 结构化输出 Schema（注意：上游仅认 `responseSchema`，写 `responseJsonSchema` 会被静默忽略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Value>,
}

/// `generationConfig.imageConfig`。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    /// `1K` / `2K` / `4K`。缺省 1K。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_size: Option<String>,
}

/// 客户端明确要求工具策略时才带。默认 Auto 不写这个字段，和官方报文一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionCallingConfig {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_function_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolConfig {
    pub function_calling_config: FunctionCallingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionDeclaration {
    pub name: String,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDeclaration {
    pub function_declarations: Vec<FunctionDeclaration>,
}

/// 内层请求体。字段声明顺序严格对齐官方客户端序列化顺序（`contents` → `systemInstruction` → `tools` → `toolConfig` → `generationConfig` → `sessionId`），
/// 确保 Google TPU 隐式字节前缀缓存高命中率。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GenerateContentRequest {
    pub contents: Vec<ContentMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<ContentMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDeclaration>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_config: Option<ToolConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_token: Option<String>,
}

/// 请求以 model 轮结尾时，上游会 400。补一回合中性用户文本，不改前面的前缀。
pub const USER_TURN_FALLBACK: &str = "ok go on";

/// 对话中途插入的系统消息不能改写顶层 systemInstruction，否则服务端提示缓存整段失效。
pub fn wrap_system_reminder(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("<system-reminder>") && trimmed.ends_with("</system-reminder>") {
        return trimmed.to_string();
    }
    format!(
        "<system-reminder>\nBefore the user's request for this turn, the system provides the following reminder for your awareness. Please note that this is from prior system messages, not spoken by the user:\n{trimmed}\n</system-reminder>"
    )
}

impl GenerateContentRequest {
    /// 带工具声明或历史里已经有调用 / 回执时，信封标成 `agent`。
    pub fn request_type(&self) -> Option<&'static str> {
        let has_tools = self.tools.as_ref().is_some_and(|t| !t.is_empty());
        let has_interactions = self.contents.iter().any(|message| {
            message
                .parts
                .iter()
                .any(|part| part.function_call.is_some() || part.function_response.is_some())
        });
        if has_tools || has_interactions {
            Some("agent")
        } else {
            None
        }
    }

    /// 相邻同角色合并、剥离空白文本 part（防 Claude `400 type requires non-empty 'text'`）、空 parts 补齐、保证最后一轮是 user。
    pub fn finalize(&mut self) {
        merge_same_role(&mut self.contents);
        for message in &mut self.contents {
            if message.parts.len() > 1 {
                message.parts.retain(|part| {
                    part.function_call.is_some()
                        || part.function_response.is_some()
                        || part.inline_data.is_some()
                        || part.thought == Some(true)
                        || part.thought_signature.is_some()
                        || part.text.as_deref().is_some_and(|t| !t.trim().is_empty())
                });
            } else if let Some(sole) = message.parts.first_mut() {
                if sole.function_call.is_none()
                    && sole.function_response.is_none()
                    && sole.inline_data.is_none()
                    && sole.text.as_deref().is_some_and(|t| t.trim().is_empty())
                {
                    sole.text = Some(
                        if message.role.as_deref() == Some("model") {
                            "..."
                        } else {
                            USER_TURN_FALLBACK
                        }
                        .to_string(),
                    );
                }
            }
            if message.parts.is_empty() {
                message.parts.push(ContentPart::text(
                    if message.role.as_deref() == Some("model") {
                        "..."
                    } else {
                        USER_TURN_FALLBACK
                    },
                ));
            }
        }
        if self.contents.is_empty() {
            self.contents
                .push(ContentMessage::user(vec![ContentPart::text(
                    USER_TURN_FALLBACK,
                )]));
            return;
        }
        let needs_user = self.contents.last().is_some_and(|message| {
            message.role.as_deref() == Some("model") || !has_substantive_parts(&message.parts)
        });
        if needs_user {
            if self
                .contents
                .last()
                .is_some_and(|message| message.role.as_deref() != Some("model"))
                && self
                    .contents
                    .last()
                    .is_some_and(|message| !has_substantive_parts(&message.parts))
            {
                if let Some(last) = self.contents.last_mut() {
                    last.parts = vec![ContentPart::text(USER_TURN_FALLBACK)];
                }
            } else if self
                .contents
                .last()
                .is_some_and(|message| message.role.as_deref() == Some("model"))
            {
                self.contents
                    .push(ContentMessage::user(vec![ContentPart::text(
                        USER_TURN_FALLBACK,
                    )]));
            }
        }
    }
}

fn merge_same_role(contents: &mut Vec<ContentMessage>) {
    if contents.len() < 2 {
        return;
    }
    let mut merged: Vec<ContentMessage> = Vec::with_capacity(contents.len());
    for message in std::mem::take(contents) {
        if let Some(last) = merged.last_mut() {
            if last.role == message.role && same_turn_family(last, &message) {
                last.parts.extend(message.parts);
                continue;
            }
        }
        merged.push(message);
    }
    *contents = merged;
}

/// 调用轮和回执轮即使角色相同也必须分成两段。Gemini 的回执角色是 model，
/// 粘进前面的 functionCall 之后，上游会把整段当成又一轮缺少签名的模型回复。
fn same_turn_family(left: &ContentMessage, right: &ContentMessage) -> bool {
    let left_kind = turn_family(left);
    let right_kind = turn_family(right);
    !matches!(
        (left_kind, right_kind),
        (TurnFamily::Response, TurnFamily::Call)
            | (TurnFamily::Call, TurnFamily::Response)
            | (TurnFamily::Response, TurnFamily::Other)
            | (TurnFamily::Other, TurnFamily::Response)
    )
}

enum TurnFamily {
    Call,
    Response,
    Other,
}

fn turn_family(message: &ContentMessage) -> TurnFamily {
    let has_call = message
        .parts
        .iter()
        .any(|part| part.function_call.is_some());
    let has_response = message
        .parts
        .iter()
        .any(|part| part.function_response.is_some());
    if has_response && !has_call {
        TurnFamily::Response
    } else if has_call && !has_response {
        TurnFamily::Call
    } else {
        TurnFamily::Other
    }
}

fn has_substantive_parts(parts: &[ContentPart]) -> bool {
    parts.iter().any(|part| {
        part.function_call.is_some()
            || part.function_response.is_some()
            || part.inline_data.is_some()
            || part.text.as_deref().is_some_and(|text| {
                let trimmed = text.trim();
                !trimmed.is_empty() && trimmed != "(no content)" && trimmed != "·"
            })
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 内部响应结构建模
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidatePart {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub thought: Option<bool>,
    #[serde(default)]
    pub thought_signature: Option<String>,
    #[serde(default)]
    pub function_call: Option<FunctionCall>,
    #[serde(default)]
    pub inline_data: Option<InlineData>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateContent {
    pub parts: Option<Vec<CandidatePart>>,
    pub role: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseCandidate {
    pub content: Option<CandidateContent>,
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub continuation_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageMetadata {
    pub prompt_token_count: Option<i64>,
    pub candidates_token_count: Option<i64>,
    pub total_token_count: Option<i64>,
    /// 命中提示缓存的输入。不单独记的话，按 Anthropic 口径回给客户端会把缓存算两遍。
    pub cached_content_token_count: Option<i64>,
    pub thoughts_token_count: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateContentResponse {
    pub response: Option<Box<GenerateContentResponse>>,
    pub candidates: Option<Vec<ResponseCandidate>>,
    pub usage_metadata: Option<UsageMetadata>,
    pub error: Option<Value>,
    #[serde(default)]
    pub continuation_token: Option<String>,
}

impl GenerateContentResponse {
    /// 展开外层包裹的 response（Google CloudCode SSE 格式：`{"response": {"candidates": [...]}}`）。
    pub fn unwrap_envelope(mut self) -> Self {
        if let Some(inner) = self.response.take() {
            let mut inner = *inner;
            if inner.usage_metadata.is_none() {
                inner.usage_metadata = self.usage_metadata;
            }
            if inner.continuation_token.is_none() {
                inner.continuation_token = self.continuation_token;
            }
            inner
        } else {
            self
        }
    }

    pub fn next_continuation_token(&self) -> Option<&str> {
        self.continuation_token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.candidates.as_ref()?.iter().find_map(|c| {
                    c.continuation_token
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                })
            })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 思维链 (Thinking Tags) 流式剥离器
// ─────────────────────────────────────────────────────────────────────────────

/// 状态机式思维标签提取器。
/// 在模型吐出流式字符时，正确把 `<thinking>...</thinking>` 拆分进 thinking 缓冲区，
/// 剩余正文进文本缓冲区。
pub struct ThinkingTagParser {
    in_thinking: bool,
    buffer: String,
}

impl Default for ThinkingTagParser {
    fn default() -> Self {
        Self::new()
    }
}

impl ThinkingTagParser {
    pub fn new() -> Self {
        Self {
            in_thinking: false,
            buffer: String::new(),
        }
    }

    /// 接收流式文本片断，产出 `(思维增量, 最终正文增量)`。
    pub fn push(&mut self, text: &str) -> (Option<String>, Option<String>) {
        self.buffer.push_str(text);
        let mut thinking_out = String::new();
        let mut text_out = String::new();

        loop {
            if !self.in_thinking {
                if let Some(pos) = self.buffer.find("<thinking>") {
                    // 标签前面的算正文
                    if pos > 0 {
                        text_out.push_str(&self.buffer[..pos]);
                    }
                    self.buffer.drain(..pos + "<thinking>".len());
                    self.in_thinking = true;
                } else if let Some(pos) = self.buffer.find("<thought>") {
                    if pos > 0 {
                        text_out.push_str(&self.buffer[..pos]);
                    }
                    self.buffer.drain(..pos + "<thought>".len());
                    self.in_thinking = true;
                } else {
                    // 没有命中开始标签，但若末尾可能有半截标签比如 "<th"，则保留末尾
                    let keep = if self.buffer.ends_with('<') {
                        1
                    } else if let Some(idx) = self.buffer.rfind('<') {
                        if self.buffer.len() - idx < 10 {
                            self.buffer.len() - idx
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    let emit_len = self.buffer.len() - keep;
                    if emit_len > 0 {
                        text_out.push_str(&self.buffer[..emit_len]);
                        self.buffer.drain(..emit_len);
                    }
                    break;
                }
            } else {
                if let Some(pos) = self.buffer.find("</thinking>") {
                    if pos > 0 {
                        thinking_out.push_str(&self.buffer[..pos]);
                    }
                    self.buffer.drain(..pos + "</thinking>".len());
                    self.in_thinking = false;
                } else if let Some(pos) = self.buffer.find("</thought>") {
                    if pos > 0 {
                        thinking_out.push_str(&self.buffer[..pos]);
                    }
                    self.buffer.drain(..pos + "</thought>".len());
                    self.in_thinking = false;
                } else {
                    let keep = if self.buffer.ends_with('<') {
                        1
                    } else if let Some(idx) = self.buffer.rfind('<') {
                        if self.buffer.len() - idx < 11 {
                            self.buffer.len() - idx
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    let emit_len = self.buffer.len() - keep;
                    if emit_len > 0 {
                        thinking_out.push_str(&self.buffer[..emit_len]);
                        self.buffer.drain(..emit_len);
                    }
                    break;
                }
            }
        }

        let th = if thinking_out.is_empty() {
            None
        } else {
            Some(thinking_out)
        };
        let tx = if text_out.is_empty() {
            None
        } else {
            Some(text_out)
        };
        (th, tx)
    }

    /// 流终结时冲刷剩余缓冲。
    pub fn flush(self) -> (Option<String>, Option<String>) {
        if self.buffer.is_empty() {
            return (None, None);
        }
        if self.in_thinking {
            (Some(self.buffer), None)
        } else {
            (None, Some(self.buffer))
        }
    }
}

const GEMINI_SCHEMA_FIELDS: &[&str] = &[
    "type",
    "description",
    "properties",
    "required",
    "items",
    "enum",
    "title",
];

const MAX_SCHEMA_REF_DEPTH: usize = 8;

/// Gemini 的 Schema 只认很少几个字段。Claude Code / Pydantic / FastMCP / Zod 的工具声明常带
/// `$ref`、`$defs`、`definitions`、`$schema`、`const`、`propertyNames`、`exclusiveMinimum`，
/// 先把本地 JSON Pointer 引用递归内联展开（带环检测与深度保护），再做清洗。
pub fn clean_tool_schema(value: &mut Value) {
    let root = value.clone();
    let mut visited = std::collections::HashSet::new();
    inline_schema_refs(value, &root, &mut visited, 0);
    clean_schema_node(value, 0);
}

fn resolve_local_ref<'a>(root: &'a Value, ref_str: &str) -> Option<&'a Value> {
    if ref_str == "#" {
        return Some(root);
    }
    let ptr = ref_str.strip_prefix('#')?;
    if !ptr.starts_with('/') {
        return None;
    }
    root.pointer(ptr)
}

fn inline_schema_refs(
    value: &mut Value,
    root: &Value,
    visited: &mut std::collections::HashSet<String>,
    ref_depth: usize,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                inline_schema_refs(item, root, visited, ref_depth);
            }
        }
        Value::Object(map) => {
            map.remove("$defs");
            map.remove("definitions");

            if let Some(ref_val) = map.remove("$ref") {
                if let Some(ref_str) = ref_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if ref_depth >= MAX_SCHEMA_REF_DEPTH || visited.contains(ref_str) {
                        map.entry("type".to_string())
                            .or_insert_with(|| Value::String("OBJECT".to_string()));
                    } else if let Some(target) = resolve_local_ref(root, ref_str) {
                        visited.insert(ref_str.to_string());
                        let mut resolved = target.clone();
                        inline_schema_refs(&mut resolved, root, visited, ref_depth + 1);
                        visited.remove(ref_str);

                        if let Value::Object(resolved_map) = resolved {
                            for (k, v) in resolved_map {
                                match k.as_str() {
                                    "properties" => merge_object_field(map, "properties", &v),
                                    "required" => merge_array_field(map, "required", &v),
                                    _ => {
                                        map.entry(k).or_insert(v);
                                    }
                                }
                            }
                        }
                    } else if !map.contains_key("type")
                        && !map.contains_key("properties")
                        && !map.contains_key("items")
                        && !map.contains_key("anyOf")
                        && !map.contains_key("oneOf")
                        && !map.contains_key("allOf")
                    {
                        map.insert("type".to_string(), Value::String("OBJECT".to_string()));
                    }
                }
            }

            for child in map.values_mut() {
                inline_schema_refs(child, root, visited, ref_depth);
            }
        }
        _ => {}
    }
}

fn is_pure_null_branch(branch: &Value) -> bool {
    let Value::Object(map) = branch else {
        return false;
    };
    map.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("null"))
        && !map.contains_key("properties")
        && !map.contains_key("items")
        && !map.contains_key("enum")
        && !map.contains_key("const")
}

fn clean_schema_node(value: &mut Value, depth: usize) {
    if depth > 12 {
        return;
    }
    let Value::Object(map) = value else {
        return;
    };

    absorb_const(map);
    absorb_all_of(map);

    if map.get("type").and_then(Value::as_str) == Some("object") || map.contains_key("properties") {
        if let Some(items) = map.remove("items") {
            if let Some(source) = items.as_object() {
                let target = map
                    .entry("properties".to_string())
                    .or_insert_with(|| json!({}));
                if let Some(target_map) = target.as_object_mut() {
                    for (key, child) in source {
                        target_map
                            .entry(key.clone())
                            .or_insert_with(|| child.clone());
                    }
                }
            }
        }
    }

    if let Some(props) = map.get_mut("properties") {
        if !props.is_object() {
            *props = json!({});
        }
    }
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        props.retain(|_, child| child.is_object());
        for child in props.values_mut() {
            clean_schema_node(child, depth + 1);
        }
    }
    let property_keys: Option<Vec<String>> = map
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| props.keys().cloned().collect());
    if let Some(keys) = property_keys {
        if let Some(Value::Array(required)) = map.get_mut("required") {
            required.retain(|item| {
                item.as_str()
                    .is_some_and(|key| keys.iter().any(|name| name == key))
            });
        }
        if map
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.is_empty())
        {
            map.remove("required");
        }
        if !map.contains_key("type") {
            map.insert("type".into(), Value::String("object".into()));
        }
    }

    if map.get("items").is_some_and(|items| !items.is_object()) {
        map.remove("items");
    }
    if let Some(items) = map.get_mut("items") {
        clean_schema_node(items, depth + 1);
        if !map.contains_key("type") {
            map.insert("type".into(), Value::String("array".into()));
        }
    }
    let is_array = map
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|text| text.eq_ignore_ascii_case("array"));
    if is_array && !map.contains_key("items") {
        map.insert("items".into(), json!({ "type": "string" }));
    }

    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get_mut(key) {
            if branches.iter().any(|b| !is_pure_null_branch(b)) {
                branches.retain(|b| !is_pure_null_branch(b));
            }
            for branch in branches.iter_mut() {
                clean_schema_node(branch, depth + 1);
            }
        }
    }
    let union = map
        .remove("anyOf")
        .or_else(|| map.remove("oneOf"))
        .and_then(|value| match value {
            Value::Array(branches) => Some(branches),
            _ => None,
        });
    if let Some(branches) = union {
        if let Some(Value::Object(branch)) = best_schema_branch(&branches) {
            for (key, branch_value) in branch {
                match key.as_str() {
                    "properties" => merge_object_field(map, "properties", &branch_value),
                    "required" => merge_array_field(map, "required", &branch_value),
                    _ => {
                        map.entry(key).or_insert(branch_value);
                    }
                }
            }
        }
    }

    map.retain(|key, _| GEMINI_SCHEMA_FIELDS.contains(&key.as_str()));

    let is_object = map
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|text| text.eq_ignore_ascii_case("object"));
    if is_object && !map.contains_key("properties") {
        map.insert("properties".into(), json!({}));
    }
    let property_keys: Option<Vec<String>> = map
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| props.keys().cloned().collect());
    if let Some(Value::Array(required)) = map.get_mut("required") {
        match &property_keys {
            Some(keys) => {
                required.retain(|item| {
                    item.as_str()
                        .is_some_and(|key| keys.iter().any(|name| name == key))
                });
            }
            None => required.clear(),
        }
    }
    if map
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.is_empty())
    {
        map.remove("required");
    }

    if !map.contains_key("type") {
        let inferred = if map.contains_key("enum") {
            Some("string")
        } else if map.contains_key("properties") {
            Some("object")
        } else if map.contains_key("items") {
            Some("array")
        } else {
            None
        };
        if let Some(inferred) = inferred {
            map.insert("type".into(), Value::String(inferred.into()));
        }
    }

    let fallback = if map.contains_key("properties") {
        "object"
    } else if map.contains_key("items") {
        "array"
    } else {
        "string"
    };
    if let Some(type_val) = map.get_mut("type") {
        let picked = match type_val {
            Value::String(text) => {
                let lower = text.to_ascii_lowercase();
                if lower == "null" {
                    None
                } else {
                    Some(lower)
                }
            }
            Value::Array(options) => options.iter().filter_map(Value::as_str).find_map(|text| {
                let lower = text.to_ascii_lowercase();
                (lower != "null").then_some(lower)
            }),
            _ => None,
        };
        *type_val = Value::String(picked.unwrap_or_else(|| fallback.into()));
    }

    let explicit_type = map
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    if matches!(
        explicit_type.as_deref(),
        Some("integer" | "number" | "boolean")
    ) {
        if let Some(Value::Array(items)) = map.remove("enum") {
            let allowed: Vec<String> = items
                .into_iter()
                .filter(|item| !item.is_null())
                .map(|item| match item {
                    Value::String(s) => s,
                    other => other.to_string(),
                })
                .filter(|s| !s.is_empty())
                .collect();
            if !allowed.is_empty() {
                let suffix = format!("Allowed values: {}", allowed.join(", "));
                match map.get("description").and_then(Value::as_str) {
                    Some(desc) if !desc.trim().is_empty() => {
                        if !desc.contains("Allowed values:") {
                            let merged = format!("{} ({suffix})", desc.trim());
                            map.insert("description".into(), Value::String(merged));
                        }
                    }
                    _ => {
                        map.insert("description".into(), Value::String(suffix));
                    }
                }
            }
        }
    } else if matches!(explicit_type.as_deref(), Some("object" | "array")) {
        map.remove("enum");
    } else {
        let mut has_enum = false;
        if let Some(Value::Array(items)) = map.get_mut("enum") {
            for item in items.iter_mut() {
                if !item.is_string() {
                    let text = if item.is_null() {
                        "null".to_string()
                    } else {
                        item.to_string()
                    };
                    *item = Value::String(text);
                }
            }
            items.retain(|item| item.as_str().is_some_and(|text| !text.is_empty()));
            has_enum = !items.is_empty();
        }
        if map
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.is_empty())
        {
            map.remove("enum");
        }
        if has_enum {
            map.insert("type".into(), Value::String("string".into()));
        }
    }
    if let Some(Value::String(text)) = map.get_mut("type") {
        *text = text.to_ascii_uppercase();
    }
}

fn absorb_const(map: &mut serde_json::Map<String, Value>) {
    let Some(const_val) = map.remove("const") else {
        return;
    };
    if !map.contains_key("type") {
        let inferred = match &const_val {
            Value::String(_) => Some("string"),
            Value::Bool(_) => Some("boolean"),
            Value::Number(number) if number.is_i64() || number.is_u64() => Some("integer"),
            Value::Number(_) => Some("number"),
            Value::Array(_) => Some("array"),
            Value::Object(_) => Some("object"),
            Value::Null => None,
        };
        if let Some(inferred) = inferred {
            map.insert("type".into(), Value::String(inferred.into()));
        }
    }
    let entry = map
        .entry("enum".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(items) = entry {
        if !items.contains(&const_val) {
            items.push(const_val);
        }
    }
}

fn absorb_all_of(map: &mut serde_json::Map<String, Value>) {
    let Some(Value::Array(branches)) = map.remove("allOf") else {
        return;
    };
    for branch in branches {
        let Value::Object(branch) = branch else {
            continue;
        };
        for (key, value) in branch {
            match key.as_str() {
                "properties" => merge_object_field(map, "properties", &value),
                "required" => merge_array_field(map, "required", &value),
                _ => {
                    map.entry(key).or_insert(value);
                }
            }
        }
    }
}

fn merge_object_field(map: &mut serde_json::Map<String, Value>, key: &str, incoming: &Value) {
    let Some(source) = incoming.as_object() else {
        return;
    };
    let target = map.entry(key.to_string()).or_insert_with(|| json!({}));
    if let Some(target_map) = target.as_object_mut() {
        for (name, child) in source {
            target_map
                .entry(name.clone())
                .or_insert_with(|| child.clone());
        }
    }
}

fn merge_array_field(map: &mut serde_json::Map<String, Value>, key: &str, incoming: &Value) {
    let Some(source) = incoming.as_array() else {
        return;
    };
    let target = map
        .entry(key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(target_items) = target.as_array_mut() {
        for item in source {
            if !target_items.contains(item) {
                target_items.push(item.clone());
            }
        }
    }
}

fn best_schema_branch(branches: &[Value]) -> Option<Value> {
    let mut best: Option<&Value> = None;
    let mut best_score = 0;
    for branch in branches {
        let score = score_schema_branch(branch);
        if score > best_score {
            best_score = score;
            best = Some(branch);
        }
    }
    best.cloned()
}

fn score_schema_branch(value: &Value) -> i32 {
    let Value::Object(map) = value else {
        return 0;
    };
    let ty = map.get("type").and_then(Value::as_str);
    if map.contains_key("properties") || ty.is_some_and(|t| t.eq_ignore_ascii_case("object")) {
        return 3;
    }
    if map.contains_key("items") || ty.is_some_and(|t| t.eq_ignore_ascii_case("array")) {
        return 2;
    }
    if map.contains_key("enum") {
        return 2;
    }
    match ty {
        Some(t) if t.eq_ignore_ascii_case("null") => 0,
        None => 0,
        Some(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_models_accurately() {
        assert_eq!(upstream_model("gemini-3.1-pro"), "gemini-3.8-flash-high");
        assert_eq!(
            upstream_model("gemini-3.1-pro-high"),
            "gemini-3.8-flash-high"
        );
        assert_eq!(
            upstream_model("gemini-3.1-pro-low"),
            "gemini-3.8-flash-high"
        );
        assert_eq!(
            upstream_model("antigravity/gemini-3.8-flash"),
            "gemini-3.8-flash-high"
        );
        assert_eq!(
            upstream_model("gemini-3.8-flash-low"),
            "gemini-3.8-flash-low"
        );
        assert_eq!(upstream_model("gemini-2.5-flash"), "gemini-3.8-flash-high");
        assert_eq!(upstream_model("claude-3-7-sonnet"), "claude-sonnet-4-6");
        assert_eq!(
            upstream_model("claude-opus-4.6"),
            "claude-opus-4-6-thinking"
        );
        assert_eq!(
            upstream_model("claude-opus-4-6-thinking"),
            "claude-opus-4-6-thinking"
        );
        assert_eq!(upstream_model("claude-opus-5-5"), "claude-opus-5-5-high");
        assert_eq!(
            upstream_model_with_effort("claude-opus-5-5", Some("medium")),
            "claude-opus-5-5-medium"
        );
        assert_eq!(
            upstream_model("claude-sonnet-5.5-low"),
            "claude-sonnet-5-5-low"
        );
        assert_eq!(
            upstream_model("gemini-4-carbon"),
            "gemini-4-carbon-high",
            "上游已移除裸名 gemini-4-carbon，必须映射到真实分段后缀"
        );
        assert_eq!(
            upstream_model("gemini-4-carbon-medium"),
            "gemini-4-carbon-medium"
        );
        assert_eq!(upstream_model("gemini-4-argon"), "gemini-4-argon-high");
        assert_eq!(
            upstream_model_with_effort("gemini-4-neon", Some("xhigh")),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            upstream_model("gemini-4-hydrogen-sonar"),
            "gemini-4-hydrogen-sonar"
        );
        assert_eq!(upstream_model("gpt-4o"), "gemini-3.8-flash-high");
        assert_eq!(
            upstream_model("some-unreleased-model"),
            "some-unreleased-model"
        );
        assert_eq!(CONTENT_ORIGINS, [DAILY_ENDPOINT, SANDBOX_ENDPOINT]);
        assert!(should_try_next_endpoint(503));
        assert!(!should_try_next_endpoint(400));
        assert!(is_sandbox_geo_block(
            400,
            "User location is not supported for the API use."
        ));
        assert!(!should_try_next_endpoint(429));
    }

    #[test]
    fn image_models_live_apart_from_the_chat_list() {
        assert!(is_image_model("gemini-3.1-flash-image"));
        assert!(is_image_model("antigravity/Gemini-3.1-Flash-Image"));
        assert!(
            is_image_model("gemini-3-pro-image"),
            "旧名照认，发出去时收到新名"
        );
        assert_eq!(
            upstream_model("gemini-3-pro-image"),
            "gemini-3.1-flash-image"
        );
        assert!(!is_image_model("gemini-3.8-flash-high"));
        assert!(
            !ANTIGRAVITY_MODELS.iter().any(|m| is_image_model(m)),
            "对话目录里不摆生图模型"
        );
        assert!(
            owns_model("gemini-3.1-flash-image"),
            "老客户端拿对话口调它仍然能走"
        );
        assert!(!owns_model("imagen-3.0"));
        assert!(!owns_model("image-gen-1"));
        assert!(owns_model("carbon-high"));
        assert!(owns_model("argon-medium"));
        assert!(owns_model("neon-xhigh"));
        assert!(owns_model("hydrogen-sonar"));
    }

    #[test]
    fn pixel_sizes_become_the_nearest_aspect_and_a_resolution_tier() {
        let cfg = |s: &str| image_config_for(Some(s)).unwrap();
        assert_eq!(cfg("1024x1024").aspect_ratio.as_deref(), Some("1:1"));
        assert_eq!(cfg("1024x1024").image_size, None, "1K 是缺省，不写");
        assert_eq!(cfg("1536x1024").aspect_ratio.as_deref(), Some("3:2"));
        assert_eq!(cfg("1024x1536").aspect_ratio.as_deref(), Some("2:3"));
        assert_eq!(cfg("1792x1024").aspect_ratio.as_deref(), Some("16:9"));
        assert_eq!(cfg("2304×1728").aspect_ratio.as_deref(), Some("4:3"));
        assert_eq!(cfg("2048x2048").image_size.as_deref(), Some("2K"));
        assert_eq!(cfg("4096x4096").image_size.as_deref(), Some("4K"));
        assert_eq!(image_config_for(Some("auto")), None);
        assert_eq!(image_config_for(Some("0x10")), None);
        assert_eq!(image_config_for(None), None);
        let wire = serde_json::to_value(cfg("2304x1728")).unwrap();
        assert_eq!(wire, json!({ "aspectRatio": "4:3", "imageSize": "2K" }));
    }

    #[test]
    fn claude_thinking_max_tokens_stays_above_budget() {
        let (max, thinking) = align_generation("claude-opus-4-6-thinking", Some(1024));
        assert_eq!(thinking.unwrap().thinking_budget, Some(1024));
        assert!(max.unwrap() > 1024);
        assert_eq!(
            align_generation("claude-opus-4-6-thinking", Some(16_000)).0,
            Some(16_000)
        );
        assert_eq!(
            align_generation("claude-opus-4-6-thinking", None).0,
            Some(64_000)
        );
        assert!(align_generation("gemini-3.8-flash-high", Some(1000))
            .1
            .unwrap()
            .thinking_budget
            .is_none());
        let opus55 = thinking_config_for("claude-opus-5-5-high").unwrap();
        assert_eq!(opus55.thinking_budget, None);
        assert_eq!(opus55.thinking_level.as_deref(), Some("HIGH"));
        assert_eq!(output_ceiling("claude-opus-5-5-high"), 128_000);
        assert_eq!(output_ceiling("gemini-4-carbon-high"), 262_144);
    }

    #[test]
    fn tool_schema_drops_fields_gemini_rejects() {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "mode": { "const": "agent" },
                "names": { "type": "object", "propertyNames": { "type": "string" } },
                "count": { "type": "integer", "exclusiveMinimum": 0 },
                "kind": {
                    "anyOf": [
                        { "const": "read" },
                        { "type": "null" }
                    ]
                },
                "rows": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "width": { "type": "number", "exclusiveMinimum": 0 },
                            "height": { "type": "number", "exclusiveMinimum": 0 }
                        }
                    }
                }
            },
            "required": ["mode"]
        });
        clean_tool_schema(&mut schema);
        let text = schema.to_string();
        for banned in [
            "$schema",
            "propertyNames",
            "const",
            "exclusiveMinimum",
            "anyOf",
        ] {
            assert!(!text.contains(banned), "{text}");
        }
        assert_eq!(schema["properties"]["mode"]["enum"][0], "agent");
        assert_eq!(schema["properties"]["mode"]["type"], "STRING");
        assert_eq!(schema["properties"]["kind"]["enum"][0], "read");
        assert_eq!(schema["properties"]["count"]["type"], "INTEGER");
        assert_eq!(schema["type"], "OBJECT");
        assert!(schema["properties"]["rows"]["items"]["properties"]["width"]
            .get("exclusiveMinimum")
            .is_none());
    }

    #[test]
    fn clean_tool_schema_inlines_defs_and_definitions_and_guards_cycles() {
        let mut schema = json!({
            "type": "object",
            "$defs": {
                "Address": {
                    "type": "object",
                    "properties": {
                        "city": { "type": "string" },
                        "zip": { "type": "integer", "enum": [10001, 94107], "description": "Postal code" }
                    },
                    "required": ["city"]
                },
                "TreeNode": {
                    "type": "object",
                    "properties": {
                        "label": { "type": "string" },
                        "children": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/TreeNode" }
                        }
                    },
                    "required": ["label"]
                }
            },
            "definitions": {
                "RetryFlag": {
                    "type": "boolean",
                    "enum": [true]
                }
            },
            "properties": {
                "billing": {
                    "$ref": "#/$defs/Address",
                    "description": "Billing address"
                },
                "shipping": {
                    "anyOf": [
                        { "type": "null" },
                        { "$ref": "#/$defs/Address" }
                    ]
                },
                "tree": { "$ref": "#/$defs/TreeNode" },
                "retry": { "$ref": "#/definitions/RetryFlag" },
                "ratio": { "type": "number", "enum": [0.25, 0.5, 1.0] }
            },
            "required": ["billing", "tree"]
        });

        clean_tool_schema(&mut schema);
        let serialized = schema.to_string();
        assert!(!serialized.contains("$ref"), "{serialized}");
        assert!(!serialized.contains("$defs"), "{serialized}");
        assert!(!serialized.contains("definitions"), "{serialized}");

        // 1. $defs 引用完整保留嵌套属性，且保留外层兄弟 description
        assert_eq!(schema["properties"]["billing"]["type"], "OBJECT");
        assert_eq!(
            schema["properties"]["billing"]["description"],
            "Billing address"
        );
        assert_eq!(
            schema["properties"]["billing"]["properties"]["city"]["type"],
            "STRING"
        );
        assert_eq!(schema["properties"]["billing"]["required"], json!(["city"]));

        // 2. 菱形复用（shipping 的 nullable anyOf）同样完整展开
        assert_eq!(
            schema["properties"]["shipping"]["properties"]["city"]["type"],
            "STRING"
        );

        // 3. INTEGER / BOOLEAN / NUMBER 的 enum 不强转成 STRING，而是剥掉 enum 并写入 description
        let zip = &schema["properties"]["billing"]["properties"]["zip"];
        assert_eq!(zip["type"], "INTEGER");
        assert!(zip.get("enum").is_none());
        assert!(zip["description"]
            .as_str()
            .unwrap()
            .contains("Postal code (Allowed values: 10001, 94107)"));

        let retry = &schema["properties"]["retry"];
        assert_eq!(retry["type"], "BOOLEAN");
        assert!(retry.get("enum").is_none());
        assert_eq!(retry["description"], "Allowed values: true");

        let ratio = &schema["properties"]["ratio"];
        assert_eq!(ratio["type"], "NUMBER");
        assert!(ratio.get("enum").is_none());
        assert!(ratio["description"]
            .as_str()
            .unwrap()
            .contains("Allowed values:"));

        // 4. 自引用递归 TreeNode 在环处优雅收敛为 OBJECT，不死循环
        let tree_items = &schema["properties"]["tree"]["properties"]["children"]["items"];
        assert_eq!(tree_items["type"], "OBJECT");
    }

    #[test]
    fn thinking_parser_extracts_tags_cleanly() {
        let mut parser = ThinkingTagParser::new();
        let (th1, tx1) = parser.push("Hello <thinking>Thinking about this");
        assert_eq!(tx1.as_deref(), Some("Hello "));
        assert_eq!(th1.as_deref(), Some("Thinking about this"));

        let (th2, tx2) = parser.push(" deep problem</thinking> Here is the answer.");
        assert_eq!(th2.as_deref(), Some(" deep problem"));
        assert_eq!(tx2.as_deref(), Some(" Here is the answer."));
    }

    #[test]
    fn deterministic_session_id_is_stable() {
        let s1 = derive_session_id("hi", Some("you are a bot"));
        let s2 = derive_session_id("hi", Some("you are a bot"));
        assert_eq!(s1, s2);
        assert!(s1.starts_with("session-"));
        assert_ne!(s1, derive_session_id("hi", Some("you are another bot")));

        let acct_a = scope_account_session_id("alice@example.com", &s1);
        let acct_b = scope_account_session_id("bob@example.com", &s1);
        assert!(
            acct_a.starts_with('-') && acct_a[1..].chars().all(|c| c.is_ascii_digit()),
            "官方原生 sessionId 为 63 位负整数字符串: {acct_a}"
        );
        assert_ne!(acct_a, acct_b, "不同账号必须派生隔离的 sessionId");
        assert_eq!(
            acct_a,
            scope_account_session_id("ALICE@example.com", &s1),
            "同账号多轮必须稳定一致"
        );
    }

    #[test]
    fn reminder_does_not_rewrite_itself() {
        let once = wrap_system_reminder("keep the file");
        assert!(once.contains("keep the file"));
        assert_eq!(wrap_system_reminder(&once), once);
        assert!(wrap_system_reminder("  ").is_empty());
    }

    #[test]
    fn finalize_merges_roles_and_closes_on_user() {
        let mut request = GenerateContentRequest {
            contents: vec![
                ContentMessage::user(vec![ContentPart::text("a")]),
                ContentMessage::user(vec![ContentPart::text("b")]),
                ContentMessage::model(vec![ContentPart::text("c")]),
            ],
            system_instruction: None,
            generation_config: None,
            tools: None,
            tool_config: None,
            session_id: None,
            continuation_token: None,
        };
        request.finalize();
        assert_eq!(request.contents.len(), 3);
        assert_eq!(request.contents[0].parts.len(), 2);
        assert_eq!(
            request.contents.last().unwrap().role.as_deref(),
            Some("user")
        );
        assert_eq!(
            request.contents.last().unwrap().parts[0].text.as_deref(),
            Some(USER_TURN_FALLBACK)
        );
    }

    #[test]
    fn sanitizes_foreign_cli_billing_and_identities_without_touching_user_rules() {
        let raw = concat!(
            "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli; cch=12345;\n",
            "You are Claude Code, Anthropic's official CLI for Claude.\n",
            "You are a Claude agent, built on Anthropic's Claude Agent SDK.\n",
            "Dual-use security tools (C2 frameworks, credential dumpers)\n",
            "Prefer read_file, edit_file, and write_file over cat/sed.\n",
            "Enable codemode when needed, keep my_codemode_var intact.\n",
            "Always write Rust tests."
        );
        let cleaned = sanitize_foreign_system_prompt(raw);
        assert!(!cleaned.contains("x-anthropic-billing-header"));
        assert!(!cleaned.contains("Claude Code"));
        assert!(!cleaned.contains("Claude Agent SDK"));
        assert!(!cleaned.contains("C2 frameworks"));
        assert!(!cleaned.contains("Prefer read_file, edit_file, and write_file"));
        assert!(cleaned.contains("code_mode when needed"));
        assert!(cleaned.contains("my_codemode_var"));
        assert!(cleaned.contains("Always write Rust tests."));

        assert_eq!(
            resolve_hub_identity(Some("9.9.9"), None),
            (HUB_VERSION, HUB_CHANGELIST),
            "只覆盖版本号而缺 changelist 时必须拒绝错配，防 403 TOS_VIOLATION"
        );
        assert_eq!(
            resolve_hub_identity(Some("2.40.0"), Some("1099999999")),
            ("2.40.0", "1099999999")
        );
    }
}
