//! 一键接入：把客户端的配置指到本地网关上**它自己的那个口**（`/client/{名字}`），模型按这个
//! 客户端的路由走（见 `aetherhub_gateway::routes`）。
//!
//! 这一层做三件事：把路由记进网关、确保网关开着（接进来的客户端离不开它，所以顺手设成随应用
//! 启动）、把地址和口令交给 `aetherhub-connect` 去改文件。**钥匙从头到尾不经过前端**：前端只交
//! 工具名和路由，拿回的是写了哪些文件。
//!
//! 查状态时顺带比对配置里的端口和口令是不是网关现在的——换过口令、端口被占顺延之后，客户端会
//! 悄悄开始 401 / 连不上，这一步把它当场说出来。

use crate::state::AppState;
use aetherhub_connect::{
    Applied, AuthEnv, ClaudeModels, EnvConflict, Inspection, Layout, Reverted, Target, Tool,
    WireApi,
};
use aetherhub_core::{AppError, Result};
use aetherhub_gateway::routes::{ClaudeRole, ClientRoute};
use aetherhub_gateway::SettingsPatch;
use aetherhub_store::activity;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tauri::State;

fn layout(state: &AppState) -> Layout {
    Layout::discover(state.home_dir.clone(), state.client_backups_dir.clone())
}

const TOOLS: [Tool; 11] = [
    Tool::ClaudeCode,
    Tool::Codex,
    Tool::OpenCode,
    Tool::Grok,
    Tool::Pi,
    Tool::Dsh,
    Tool::Gemini,
    Tool::QwenCode,
    Tool::Droid,
    Tool::Aider,
    Tool::Goose,
];

fn tool_of(id: &str) -> Result<Tool> {
    Tool::parse(id).ok_or_else(|| {
        AppError::invalid(format!("「{id}」没有可以直接写的配置文件。"))
            .with_hint("只有 Claude Code、Codex、OpenCode、Grok CLI、Pi、DeepSeek Harness、Gemini CLI、Qwen Code、Factory Droid、Aider、Goose 有配置文件；其余工具照配置抄进设置面板即可。")
    })
}

/// 配置现在指向哪里。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PointsTo {
    /// 本机回环地址：本地网关。
    Local,
    /// 配了别的地址（官方直连、别家中转）。
    Other,
    /// 没配 / 文件不存在 / 用的不是我们认得的 provider。
    None,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientState {
    pub tool: &'static str,
    #[serde(flatten)]
    pub inspection: Inspection,
    pub points_to: PointsTo,
    /// 指到的是这个客户端自己的口（按客户端路由选模型）。早先的接入指的是全局 `/v1`，
    /// 走默认通道。
    pub scoped: bool,
    /// 配置里的口令和网关现在的一致。没接到本机时为 `None`。
    pub key_ok: Option<bool>,
    /// 配置里的端口和网关现在的一致。没接到本机时为 `None`。
    pub port_ok: Option<bool>,
    /// 会让这个客户端不照配置走的环境变量。
    pub env: Vec<EnvConflict>,
}

fn host_of(url: &str) -> Option<String> {
    let (_, rest) = url.trim().split_once("://")?;
    let hostport = rest.split(['/', '?', '#']).next()?.trim();
    if hostport.is_empty() {
        return None;
    }
    if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let host = &hostport[1..end];
        return (!host.is_empty()).then(|| host.to_ascii_lowercase());
    }
    let host = hostport.split(':').next().unwrap_or(hostport).trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn classify_for_gateway(
    base_url: Option<&str>,
    bind_host: Option<&str>,
    public_url: Option<&str>,
) -> PointsTo {
    let Some(url) = base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return PointsTo::None;
    };
    let Some(host) = host_of(url) else {
        return PointsTo::Other;
    };
    if host == "127.0.0.1" || host == "localhost" || host == "::1" {
        return PointsTo::Local;
    }
    if let Some(bh) = bind_host.map(str::trim).filter(|s| !s.is_empty()) {
        let bh_clean = bh.trim_start_matches('[').trim_end_matches(']');
        if bh_clean != "0.0.0.0" && bh_clean != "::" && host.eq_ignore_ascii_case(bh_clean) {
            return PointsTo::Local;
        }
    }
    if let Some(pub_host) = public_url.and_then(host_of) {
        if host.eq_ignore_ascii_case(&pub_host) {
            return PointsTo::Local;
        }
    }
    PointsTo::Other
}

#[allow(dead_code)]
fn classify(base_url: Option<&str>) -> PointsTo {
    classify_for_gateway(base_url, None, None)
}

/// `http://127.0.0.1:8787/client/claude` → 8787；省略端口时 `https://` 默认 443、`http://` 默认 80。
fn port_of(url: &str) -> Option<u16> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let hostport = rest.split(['/', '?', '#']).next()?.trim();
    if hostport.is_empty() {
        return None;
    }
    if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let after = &hostport[end + 1..];
        if let Some(p_str) = after.strip_prefix(':') {
            return p_str.parse().ok();
        }
    } else if let Some((_, p_str)) = hostport.rsplit_once(':') {
        return p_str.parse().ok();
    }
    if scheme.eq_ignore_ascii_case("https") {
        Some(443)
    } else if scheme.eq_ignore_ascii_case("http") {
        Some(80)
    } else {
        None
    }
}

fn is_scoped(url: &str, tool: Tool) -> bool {
    url.trim_end_matches('/')
        .trim_end_matches("/v1")
        .ends_with(&format!("/client/{}", tool.id()))
}

fn inspect_one(state: &AppState, tool: Tool, key: Option<&str>, port: u16) -> Result<ClientState> {
    let inspection = aetherhub_connect::inspect(&layout(state), tool)?;
    let settings = state.gateway.settings();
    let points_to = classify_for_gateway(
        inspection.base_url.as_deref(),
        Some(settings.bind_host.as_str()),
        settings.public_url.as_deref(),
    );
    let local = points_to == PointsTo::Local;
    let url = inspection.base_url.clone().unwrap_or_default();
    let url_port = port_of(&url);
    let matches_public_port = settings
        .public_url
        .as_deref()
        .and_then(|pu| {
            let pub_host = host_of(pu)?;
            let url_host = host_of(&url)?;
            pub_host
                .eq_ignore_ascii_case(&url_host)
                .then(|| port_of(pu))
                .flatten()
        })
        .is_some_and(|pub_port| url_port == Some(pub_port));
    Ok(ClientState {
        tool: tool.id(),
        points_to,
        scoped: local && is_scoped(&url, tool),
        key_ok: local.then(|| key.is_some() && inspection.api_key.as_deref() == key),
        port_ok: local.then(|| url_port == Some(port) || matches_public_port),
        env: aetherhub_connect::env_conflicts(tool, &state.home_dir),
        inspection,
    })
}

/// 某个工具的配置此刻是什么状态。不碰文件内容以外的任何东西，不弹窗、不写。
#[tauri::command(async)]
pub fn connect_inspect(state: State<'_, AppState>, tool: String) -> Result<ClientState> {
    let tool = tool_of(&tool)?;
    let key = state.gateway.api_key_if_set()?;
    inspect_one(&state, tool, key.as_deref(), state.gateway.effective_port())
}

/// 所有客户端一起查：接入页的总览要一眼看全。
#[tauri::command(async)]
pub fn connect_inspect_all(state: State<'_, AppState>) -> Result<Vec<ClientState>> {
    let key = state.gateway.api_key_if_set()?;
    let port = state.gateway.effective_port();
    TOOLS
        .iter()
        .map(|t| inspect_one(&state, *t, key.as_deref(), port))
        .collect()
}

/// 写进客户端配置的模型名：路由主模型去掉通道前缀。客户端作用域里裸名就走路由那条通道，
/// 而 Codex 这类客户端要认得模型名才开得了对应的能力（`chatgpt/gpt-5.4` 它不认）。
///
/// `is_channel` 问网关这一段是不是通道前缀：通道是用户建的（`claude-work/…`），不在任何固定的表里。
fn written_model(model: &str, is_channel: impl Fn(&str) -> bool) -> String {
    let m = model.trim();
    match m.split_once('/') {
        Some((head, rest)) if head.eq_ignore_ascii_case("mesh") => rest
            .split_once('/')
            .map(|(_, inner)| inner.trim())
            .filter(|inner| !inner.is_empty())
            .unwrap_or(rest.trim())
            .to_string(),
        Some((head, rest))
            if is_channel(head)
                || aetherhub_gateway::channel::parse_id(head).is_some()
                || head == "codex"
                || head == "xai" =>
        {
            rest.to_string()
        }
        _ => m.to_string(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    #[serde(flatten)]
    pub applied: Applied,
    /// 网关原来关着，这一步把它开了。
    pub gateway_started: bool,
    /// 这一步把「随应用启动」打开了。
    pub autostart_enabled: bool,
    /// 顺手补了 Claude Code 的首次引导标记。
    pub onboarded: bool,
    pub base_url: String,
}

/// 接入 / 更新接入：记下路由 → 确保网关开着 → 备份、合并、写配置。
///
/// 已经接好的客户端改路由也走这里：路由本身即时生效，重写配置只为让客户端菜单里的显示名、
/// 下次启动的默认模型跟上。
#[tauri::command]
pub async fn connect_apply(
    state: State<'_, AppState>,
    tool: String,
    route: ClientRoute,
) -> Result<ConnectResult> {
    let tool = tool_of(&tool)?;
    let route = route.cleaned();
    if route.model.is_empty() {
        return Err(AppError::invalid("先选一个模型。"));
    }
    let written = (tool != Tool::ClaudeCode)
        .then(|| written_model(&route.model, |h| state.gateway.claims_prefix(h)));
    state
        .gateway
        .set_route(tool.id(), Some(route.clone()), written.as_deref())?;

    let mut gateway_started = false;
    if !state.gateway.is_running() {
        state.gateway.start().await?;
        gateway_started = true;
    }
    let mut autostart_enabled = false;
    if !state.gateway.settings().autostart {
        state.gateway.update_settings(SettingsPatch {
            autostart: Some(true),
            ..SettingsPatch::default()
        })?;
        autostart_enabled = true;
    }
    let status = state.gateway.status()?;
    let root = status
        .running
        .map(|r| r.base_url)
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", status.settings.port));
    let base_url = format!("{}/client/{}", root.trim_end_matches('/'), tool.id());
    let key = state.gateway.api_key()?;

    let target = match tool {
        Tool::ClaudeCode => Target {
            base_url: base_url.clone(),
            api_key: key,
            model: String::new(),
            claude: Some(ClaudeModels::gateway(
                route.role_model(ClaudeRole::Sonnet),
                route.role_model(ClaudeRole::Opus),
                route.role_model(ClaudeRole::Haiku),
                route.role_model(ClaudeRole::Fable),
                route.context1m,
            )),
            auth_env: AuthEnv::AuthToken,
            wire_api: WireApi::Responses,
        },
        _ => Target::simple(base_url.clone(), key, written.clone().unwrap_or_default()),
    };
    let applied = aetherhub_connect::apply(&layout(&state), tool, &target)?;
    let onboarded = tool == Tool::ClaudeCode
        && aetherhub_connect::ensure_claude_onboarded(&state.home_dir).unwrap_or(false);

    activity::info(
        &state.db,
        "connect",
        None,
        format!(
            "已把 {} 接到本地网关（{}）{}",
            tool.label(),
            route.model,
            if gateway_started {
                "，网关已开启"
            } else {
                ""
            }
        ),
    );
    Ok(ConnectResult {
        applied,
        gateway_started,
        autostart_enabled,
        onboarded,
        base_url,
    })
}

/// 撤销接入：按清单把备份拷回去；文件是我们建的就删；没清单就只剔掉我们的键。
/// 路由留着——再接一次时还是这套选择。
#[tauri::command(async)]
pub fn connect_revert(state: State<'_, AppState>, tool: String) -> Result<Reverted> {
    let tool = tool_of(&tool)?;
    let reverted = aetherhub_connect::revert(&layout(&state), tool)?;
    activity::info(
        &state.db,
        "connect",
        None,
        format!(
            "已撤销 {} 的接入（还原 {} · 删除 {} · 剔键 {}）",
            tool.label(),
            reverted.restored.len(),
            reverted.removed.len(),
            reverted.stripped.len()
        ),
    );
    Ok(reverted)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectTest {
    pub ok: bool,
    pub text: String,
    /// 客户端报的名字（Claude Code 是档名）。
    pub requested: String,
    /// 路由换算后的模型、落在哪条通道哪个号：从网关的请求明细里取。
    pub target: Option<String>,
    pub channel: Option<String>,
    pub account: Option<String>,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// 照这个客户端的样子发一句：同一个口、同一种方言、配置里写的那个模型名。验证的就是
/// 「它现在打过来会落到哪、通不通」，不是随便挑个模型试试。
#[tauri::command]
pub async fn connect_test(
    state: State<'_, AppState>,
    tool: String,
    prompt: Option<String>,
) -> Result<ConnectTest> {
    let tool = tool_of(&tool)?;
    let status = state.gateway.status()?;
    let Some(running) = status.running else {
        return Err(AppError::invalid("本地网关没开。")
            .with_hint("接入一次会自动开启；也可以去「本地网关」页打开。"));
    };
    let route = status.routes.get(tool.id()).cloned();
    let key = state.gateway.api_key()?;
    let prompt = prompt
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "用一句话介绍你自己，并说出你是哪个模型。".into());
    let client_root = format!(
        "{}/client/{}",
        running.base_url.trim_end_matches('/'),
        tool.id()
    );
    let root = format!("{client_root}/v1");
    let requested = match tool {
        Tool::ClaudeCode => sonnet_alias(route.as_ref()),
        Tool::Gemini => route
            .as_ref()
            .map(|r| written_model(&r.model, |h| state.gateway.claims_prefix(h)))
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "auto".into()),
        _ => route
            .as_ref()
            .map(|r| written_model(&r.model, |h| state.gateway.claims_prefix(h)))
            .unwrap_or_default(),
    };
    let (url, body) = match tool {
        Tool::ClaudeCode | Tool::Droid => (
            format!("{root}/messages"),
            json!({ "model": requested, "max_tokens": 256, "messages": [{ "role": "user", "content": prompt }] }),
        ),
        Tool::OpenCode | Tool::Pi | Tool::Dsh | Tool::QwenCode | Tool::Aider | Tool::Goose => (
            format!("{root}/chat/completions"),
            json!({ "model": requested, "max_tokens": 256, "messages": [{ "role": "user", "content": prompt }] }),
        ),
        Tool::Codex | Tool::Grok => (
            format!("{root}/responses"),
            json!({ "model": requested, "max_output_tokens": 256, "input": prompt, "stream": false }),
        ),
        Tool::Gemini => (
            format!("{client_root}/v1beta/models/{requested}:generateContent"),
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
                "generationConfig": { "maxOutputTokens": 256 }
            }),
        ),
    };
    let started = Instant::now();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| AppError::internal(format!("HTTP 客户端初始化失败：{e}")))?;
    let mut req = client.post(&url);
    if tool == Tool::Gemini {
        req = req.header("x-goog-api-key", &key);
    } else {
        req = req
            .bearer_auth(&key)
            .header("x-api-key", &key)
            .header("anthropic-version", "2023-06-01");
    }
    let resp = req
        .json(&body)
        .send()
        .await
        .map_err(|e| AppError::network(format!("连不上本地网关：{e}")))?;
    let status_code = resp.status();
    let value: Value = resp.json().await.unwrap_or(Value::Null);
    let duration_ms = started.elapsed().as_millis() as u64;
    let latest = state.gateway.requests(1).into_iter().next();
    let (target, channel, account) = latest
        .map(|e| (e.target, e.channel, e.account))
        .unwrap_or((None, None, None));
    if !status_code.is_success() {
        let message = value
            .pointer("/error/message")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("网关返回了错误")
            .to_string();
        return Ok(ConnectTest {
            ok: false,
            text: String::new(),
            requested,
            target,
            channel,
            account,
            duration_ms,
            error: Some(format!("{}：{message}", status_code.as_u16())),
        });
    }
    Ok(ConnectTest {
        ok: true,
        text: reply_text(&value).chars().take(2000).collect(),
        requested,
        target,
        channel,
        account,
        duration_ms,
        error: None,
    })
}

/// Claude Code 平时默认发的是 Sonnet 那一档的档名。
fn sonnet_alias(route: Option<&ClientRoute>) -> String {
    let one_m = route.is_some_and(|r| r.context1m);
    let m = ClaudeModels::gateway("", "", "", "", one_m);
    m.sonnet.model
}

fn reply_text(v: &Value) -> String {
    if let Some(parts) = v.get("content").and_then(Value::as_array) {
        return parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
    }
    if let Some(s) = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return s.to_string();
    }
    if let Some(parts) = v
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        let text = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        if !text.is_empty() {
            return text;
        }
    }
    if let Some(s) = v.get("output_text").and_then(Value::as_str) {
        return s.to_string();
    }
    v.get("output")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("message"))
                .flat_map(|i| {
                    i.get("content")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::to_string))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_tells_local_and_other_apart() {
        assert_eq!(classify(Some("http://127.0.0.1:8787")), PointsTo::Local);
        assert_eq!(classify(Some("http://localhost:9000/v1")), PointsTo::Local);
        assert_eq!(classify(Some("https://api.anthropic.com")), PointsTo::Other);
        assert_eq!(
            classify_for_gateway(
                Some("https://gw.example.com/client/claude"),
                Some("0.0.0.0"),
                Some("https://gw.example.com")
            ),
            PointsTo::Local
        );
        assert_eq!(
            classify_for_gateway(
                Some("http://192.168.1.50:8787/client/codex"),
                Some("192.168.1.50"),
                None
            ),
            PointsTo::Local
        );
        assert_eq!(classify(None), PointsTo::None);
        assert_eq!(classify(Some("  ")), PointsTo::None);
    }

    #[test]
    fn unknown_tools_are_refused_with_a_hint() {
        let err = tool_of("cline").unwrap_err();
        assert!(err.hint.is_some());
        assert_eq!(tool_of("claude").unwrap(), Tool::ClaudeCode);
        assert_eq!(tool_of("codex").unwrap(), Tool::Codex);
        assert_eq!(tool_of("gemini").unwrap(), Tool::Gemini);
        assert_eq!(tool_of("qwencode").unwrap(), Tool::QwenCode);
        assert_eq!(tool_of("droid").unwrap(), Tool::Droid);
        assert_eq!(tool_of("aider").unwrap(), Tool::Aider);
        assert_eq!(tool_of("goose").unwrap(), Tool::Goose);
        assert!(TOOLS.contains(&Tool::Gemini));
        assert!(TOOLS.contains(&Tool::QwenCode));
        assert!(TOOLS.contains(&Tool::Droid));
        assert!(TOOLS.contains(&Tool::Aider));
        assert!(TOOLS.contains(&Tool::Goose));
        assert!(err.hint.as_deref().unwrap().contains("Gemini CLI"));
        assert!(err.hint.as_deref().unwrap().contains("Qwen Code"));
        assert!(err.hint.as_deref().unwrap().contains("Factory Droid"));
        assert!(err.hint.as_deref().unwrap().contains("Aider"));
        assert!(err.hint.as_deref().unwrap().contains("Goose"));
    }

    #[test]
    fn scope_and_port_are_read_off_the_url() {
        assert!(is_scoped(
            "http://127.0.0.1:8787/client/claude",
            Tool::ClaudeCode
        ));
        assert!(is_scoped(
            "http://127.0.0.1:8787/client/codex/v1",
            Tool::Codex
        ));
        assert!(is_scoped(
            "http://127.0.0.1:8787/client/gemini",
            Tool::Gemini
        ));
        assert!(is_scoped(
            "http://127.0.0.1:8787/client/qwencode/v1",
            Tool::QwenCode
        ));
        assert!(is_scoped("http://127.0.0.1:8787/client/droid", Tool::Droid));
        assert!(is_scoped(
            "http://127.0.0.1:8787/client/aider/v1",
            Tool::Aider
        ));
        assert!(is_scoped("http://127.0.0.1:8787/client/goose", Tool::Goose));
        assert!(!is_scoped("http://127.0.0.1:8787/v1", Tool::Codex));
        assert!(!is_scoped(
            "http://127.0.0.1:8787/client/claude",
            Tool::Codex
        ));
        assert_eq!(port_of("http://127.0.0.1:8790/client/codex/v1"), Some(8790));
        assert_eq!(port_of("http://localhost/v1"), Some(80));
        assert_eq!(port_of("https://gw.example.com/v1"), Some(443));
    }

    #[test]
    fn written_model_drops_only_channel_prefixes() {
        let none = |_: &str| false;
        assert_eq!(written_model("chatgpt/gpt-5.4", none), "gpt-5.4");
        assert_eq!(
            written_model("mesh/mac-studio/gpt-6.2-sol", none),
            "gpt-6.2-sol"
        );
        assert_eq!(
            written_model("provider/deepseek-v4-pro", none),
            "deepseek-v4-pro"
        );
        assert_eq!(written_model("codex/gpt-5.5", none), "gpt-5.5");
        assert_eq!(
            written_model("openrouter/anthropic/claude", none),
            "openrouter/anthropic/claude"
        );
        assert_eq!(written_model("gpt-5.4", none), "gpt-5.4");
        // 用户建的通道：前缀由网关说了算。
        let user = |h: &str| h == "claude-work";
        assert_eq!(
            written_model("claude-work/claude-sonnet-5", user),
            "claude-sonnet-5"
        );
        assert_eq!(
            written_model("openrouter/anthropic/claude", user),
            "openrouter/anthropic/claude"
        );
    }

    #[test]
    fn reply_text_reads_all_four_dialects() {
        assert_eq!(
            reply_text(&json!({ "content": [{ "type": "text", "text": "a" }] })),
            "a"
        );
        assert_eq!(
            reply_text(&json!({ "choices": [{ "message": { "content": "b" } }] })),
            "b"
        );
        assert_eq!(
            reply_text(
                &json!({ "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "c" }] }] })
            ),
            "c"
        );
        assert_eq!(
            reply_text(
                &json!({ "candidates": [{ "content": { "parts": [{ "text": "d" }, { "text": "e" }] } }] })
            ),
            "de"
        );
    }
}
