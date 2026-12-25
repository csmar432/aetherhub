//! 统一隔离 WebView 登录引擎（跨平台 macOS WKWebView + Windows WebView2）。
//!
//! 设计目标：
//! - 每次登录创建独立无痕窗口（`.incognito(true)`；Windows 额外绑定一次性临时 `data_directory`），
//!   彻底杜绝与宿主机默认浏览器 Cookie / 会话串号；
//! - 窗口级代理直通：无认证 HTTP/SOCKS5 代理直接写入 `.proxy_url(...)`，带 `user:pass` 认证的 HTTP/HTTPS
//!   代理自动拉起一次性本机 `127.0.0.1:0` HTTP CONNECT 认证中继，会话结束或关闭窗口自动销毁；
//! - 四种工作模式覆盖全 17 条渠道：
//!   1. **WorkBuddy / CodeBuddy 官方 OAuth 状态轮询**：调用 `workbuddy::start_oauth_login` 并在隔离窗口直接打开官方 `auth_url`，
//!      后台每 2.5s 轮询 `workbuddy::poll_oauth_login`，完成后按 `seed_models_for_base_url` 与身份去重自动入池；
//!   2. **本机回环 OAuth（Trae / CodeArts / 商汤小浣熊）**：绑定本机 `127.0.0.1` 回调端口，在 `.on_navigation()` 与本地 TCP
//!      监听器双通道竞速拦截官方回调并完成 PKCE / ECDSA / ES256 DPoP / 授权码换票入池；
//!   3. **Cookie / LocalStorage 捕获入库**：豆包、美团 CatPaw、科大讯飞 Loomy、微服 QuWork（通过异步后台任务每 900ms 轮询
//!      `window.cookies()`，绝不调用存在 macOS 精确域名缺陷的 `cookies_for_url()`，也绝不阻塞主线程）；
//!   4. **OAuth / Device-Code 隔离授权与辅助控制台**：ChatGPT、Claude、Kiro、Cursor、Kimi Code、Antigravity，
//!      以及 Qoder、ZCode、Amazon Quick（辅助控制台，优先推荐本机 Outpost 收割）。
//! - 严格合规：绝不在日志打印任何原始 Cookie / Token，绝不绕过人机校验（由用户在可见窗口内亲自交互）。

use crate::state::AppState;
use aetherhub_core::AppError;
use aetherhub_gateway::provider::{
    self, bailian_coding, catpaw, codearts, doubao, iflow, kimicode, loomy, opencode_zen, quwork,
    qwen_code, raccoon, trae, workbuddy, WORKBUDDY_DEFAULT_BASE_URL_CN,
    WORKBUDDY_DEFAULT_BASE_URL_INTL,
};
use aetherhub_gateway::UpstreamKind;
use aetherhub_store::activity;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, Endpoint, KeyProviderInput};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{
    AppHandle, Emitter, Manager, State, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// 隔离 WebView 登录状态推送事件名。
pub const WEBVIEW_LOGIN_UPDATE: &str = "webview-login://update";

const CAPTURE_SENTINEL_PREFIX: &str = "https://aetherhub.local/__capture__#";
const COOKIE_POLL_INTERVAL: Duration = Duration::from_millis(900);
const WORKBUDDY_OAUTH_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DOUBAO_ANTIBOT_SETTLE_WINDOW: Duration = Duration::from_millis(1500);
const DOUBAO_COOKIE_SETTLE_WINDOW: Duration = Duration::from_millis(3500);
const MAX_CONSECUTIVE_SAVE_ERRORS: u32 = 6;
const SESSION_RETENTION: Duration = Duration::from_secs(30 * 60);
const TEMP_DIR_PREFIX: &str = "aetherhub-wvlogin-";
const TEMP_DIR_CLEANUP_BACKOFF: &[Duration] = &[
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
    Duration::from_millis(4000),
];
const RELAY_IO_TIMEOUT: Duration = Duration::from_secs(15);

const LOOPBACK_SUCCESS_HTML: &str = r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>授权成功</title></head><body style="font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#f8fafc;color:#0f172a;"><div style="text-align:center;"><h2>授权成功，正在自动入池…</h2><p style="color:#64748b;">窗口将在入池完成后自动关闭，您无需手动操作。</p></div></body></html>"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewLoginStartRequest {
    pub platform: String,
    #[serde(default, alias = "account_name")]
    pub account_name: Option<String>,
    #[serde(default)]
    pub realm: Option<String>,
    #[serde(default, alias = "client_surface")]
    pub client_surface: Option<String>,
    #[serde(default, alias = "proxy_node_id")]
    pub proxy_node_id: Option<String>,
    #[serde(default, alias = "auto_pin_machine_id")]
    pub auto_pin_machine_id: Option<bool>,
    #[serde(default, alias = "authorize_url")]
    pub authorize_url: Option<String>,
    #[serde(default, alias = "oauth_session_id")]
    pub oauth_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewLoginStatusView {
    pub session_id: String,
    pub platform: String,
    /// `"cookie_capture"` | `"oauth_redirect"` | `"workbuddy_oauth_poll"` | `"loopback_oauth"` | `"assisted_console"`
    pub mode: String,
    /// `"open"` | `"capturing"` | `"completed"` | `"cancelled"` | `"failed"`
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_node_id: Option<String>,
    pub window_label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginMode {
    CookieCapture,
    OauthRedirect,
    WorkbuddyOauthPoll,
    LoopbackOauth,
    AssistedConsole,
}

impl LoginMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::CookieCapture => "cookie_capture",
            Self::OauthRedirect => "oauth_redirect",
            Self::WorkbuddyOauthPoll => "workbuddy_oauth_poll",
            Self::LoopbackOauth => "loopback_oauth",
            Self::AssistedConsole => "assisted_console",
        }
    }
}

struct WebviewLoginSession {
    view: WebviewLoginStatusView,
    cancelled: Arc<AtomicBool>,
    #[allow(dead_code)]
    capturing: Arc<AtomicBool>,
    consecutive_save_errors: u32,
    relay_task: Option<JoinHandle<()>>,
    poll_task: Option<JoinHandle<()>>,
    loopback_task: Option<JoinHandle<()>>,
    temp_data_dir: Option<PathBuf>,
    updated_at: Instant,
}

impl WebviewLoginSession {
    fn is_terminal(&self) -> bool {
        matches!(
            self.view.status.as_str(),
            "completed" | "cancelled" | "failed"
        )
    }

    fn cleanup_resources(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(h) = self.relay_task.take() {
            h.abort();
        }
        if let Some(h) = self.poll_task.take() {
            h.abort();
        }
        if let Some(h) = self.loopback_task.take() {
            h.abort();
        }
    }

    fn take_temp_data_dir(&mut self) -> Option<PathBuf> {
        self.temp_data_dir.take()
    }
}

fn remove_temp_dir_with_backoff_sync(dir: &Path, delays: &[Duration]) -> bool {
    if !dir.exists() {
        return true;
    }
    for &delay in delays {
        std::thread::sleep(delay);
        if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
            return true;
        }
    }
    if !dir.exists() {
        return true;
    }
    tracing::debug!(dir = %dir.display(), "临时 WebView 数据目录多次重试后仍被占用，留待下次启动清扫");
    false
}

fn schedule_temp_dir_cleanup(dir: PathBuf) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if !dir.exists() {
                return;
            }
            for &delay in TEMP_DIR_CLEANUP_BACKOFF {
                tokio::time::sleep(delay).await;
                let target = dir.clone();
                let removed = tokio::task::spawn_blocking(move || {
                    !target.exists() || std::fs::remove_dir_all(&target).is_ok()
                })
                .await
                .unwrap_or(false);
                if removed {
                    return;
                }
            }
            tracing::debug!(dir = %dir.display(), "临时 WebView 数据目录退避清理未完成，留待下次启动清扫");
        });
    } else {
        std::thread::spawn(move || {
            let _ = remove_temp_dir_with_backoff_sync(&dir, TEMP_DIR_CLEANUP_BACKOFF);
        });
    }
}

fn take_and_cleanup_session_temp_dir(session_id: &str) {
    let dir = {
        let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        map.get_mut(session_id)
            .and_then(WebviewLoginSession::take_temp_data_dir)
    };
    if let Some(dir) = dir {
        schedule_temp_dir_cleanup(dir);
    }
}

fn sweep_stale_temp_dirs_in(root: &Path, active_dirs: &HashSet<PathBuf>) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(TEMP_DIR_PREFIX) || active_dirs.contains(&path) {
            continue;
        }
        if path.is_dir() && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 应用启动时清扫历史遗留的 `aetherhub-wvlogin-*` 临时目录（避免 Windows WebView2 锁文件残留堆积）。
pub(crate) fn sweep_stale_temp_dirs() {
    let active: HashSet<PathBuf> = {
        let map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter_map(|s| s.temp_data_dir.clone())
            .collect()
    };
    let removed = sweep_stale_temp_dirs_in(&std::env::temp_dir(), &active);
    if removed > 0 {
        tracing::info!(removed, "启动清扫了残留的 WebView 登录临时目录");
    }
}

fn sessions() -> &'static Mutex<HashMap<String, WebviewLoginSession>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, WebviewLoginSession>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_stale_sessions(map: &mut HashMap<String, WebviewLoginSession>) -> Vec<PathBuf> {
    let now = Instant::now();
    let mut leftover_dirs = Vec::new();
    map.retain(|_, s| {
        let stale =
            s.is_terminal() && now.saturating_duration_since(s.updated_at) > SESSION_RETENTION;
        if stale {
            if let Some(dir) = s.take_temp_data_dir() {
                leftover_dirs.push(dir);
            }
        }
        !stale
    });
    leftover_dirs
}

fn update_and_emit(
    app: &AppHandle,
    session_id: &str,
    mutate: impl FnOnce(&mut WebviewLoginSession) -> bool,
) -> Option<WebviewLoginStatusView> {
    let snapshot = {
        let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        let session = map.get_mut(session_id)?;
        if !mutate(session) {
            return None;
        }
        session.updated_at = Instant::now();
        session.view.clone()
    };
    let _ = app.emit(WEBVIEW_LOGIN_UPDATE, &snapshot);
    Some(snapshot)
}

#[allow(clippy::too_many_arguments)]
fn finalize_session(
    app: &AppHandle,
    session_id: &str,
    status: &str,
    message: String,
    account_id: Option<String>,
    account_name: Option<String>,
    callback_url: Option<String>,
    close_window: bool,
) {
    let mut window_label: Option<String> = None;
    let snapshot = update_and_emit(app, session_id, |s| {
        if s.is_terminal() {
            return false;
        }
        s.view.status = status.to_string();
        s.view.message = message;
        if account_id.is_some() {
            s.view.account_id = account_id;
        }
        if account_name.is_some() {
            s.view.account_name = account_name;
        }
        if callback_url.is_some() {
            s.view.callback_url = callback_url;
        }
        window_label = Some(s.view.window_label.clone());
        s.cleanup_resources();
        true
    });
    if snapshot.is_some() && close_window {
        if let Some(label) = window_label {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.close();
            } else {
                // 窗口已不存在时不会再触发 Destroyed，直接回收临时目录
                take_and_cleanup_session_temp_dir(session_id);
            }
        }
    }
}

fn normalize_platform(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "codex" => "chatgpt".to_string(),
        "xhx" => "raccoon".to_string(),
        "wb" | "codebuddy" => "workbuddy".to_string(),
        "kimi-code" => "kimicode".to_string(),
        "qwencode" | "qwen_code" => "qwen-code".to_string(),
        "iflow-cli" | "iflow_cli" | "xinliu" => "iflow".to_string(),
        "opencode_zen" | "opencodezen" | "zen" => "opencode-zen".to_string(),
        "bailian_coding" | "bailian-coding-plan" | "dashscope-coding" => {
            "bailian-coding".to_string()
        }
        "amazon_quick" => "amazon-quick".to_string(),
        other => other.to_string(),
    }
}

fn is_intl_realm(realm: Option<&str>) -> bool {
    realm.map(str::trim).is_some_and(|r| {
        r.eq_ignore_ascii_case("intl")
            || r.eq_ignore_ascii_case("global")
            || r.eq_ignore_ascii_case("en")
    })
}

fn is_cn_realm(realm: Option<&str>) -> bool {
    realm
        .map(str::trim)
        .is_some_and(|r| r.eq_ignore_ascii_case("cn") || r.eq_ignore_ascii_case("zh"))
}

fn normalize_workbuddy_client_surface(raw: Option<&str>) -> String {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        Some(s) => workbuddy::WorkBuddyClientSurface::parse(s)
            .as_str()
            .to_string(),
        None => "codebuddy-cli".to_string(),
    }
}

fn workbuddy_surface_label(surface: &str) -> &'static str {
    match workbuddy::WorkBuddyClientSurface::parse(surface) {
        workbuddy::WorkBuddyClientSurface::CodeBuddyCli => "CodeBuddy CLI",
        workbuddy::WorkBuddyClientSurface::WorkBuddyDesktop => "WorkBuddy 桌面端",
        workbuddy::WorkBuddyClientSurface::CodeBuddyIde => "CodeBuddy IDE",
    }
}

struct PlatformLaunchSpec {
    mode: LoginMode,
    start_url: String,
    title: String,
    init_script: Option<&'static str>,
}

fn resolve_platform_spec(
    req: &WebviewLoginStartRequest,
    platform: &str,
) -> Result<PlatformLaunchSpec, String> {
    let intl = is_intl_realm(req.realm.as_deref());
    let cn = is_cn_realm(req.realm.as_deref());

    match platform {
        "doubao" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: "https://www.doubao.com/chat/".into(),
            title: "豆包官方隔离登录（完成后自动入库）".into(),
            init_script: None,
        }),
        "catpaw" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: "https://catpaw.meituan.com/".into(),
            title: "美团 CatPaw 官方隔离登录（完成后自动入库）".into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "loomy" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: "https://loomy.xunfei.cn/".into(),
            title: "科大讯飞 Loomy 官方隔离登录（完成后自动入库）".into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "quwork" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: "https://quwork.cn/".into(),
            title: "微服 QuWork 官方隔离登录（推荐优先使用本机桌面端同步）".into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "iflow" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: iflow::WEBSITE_URL.into(),
            title: "心流 iFlow 官方隔离登录（登录后自动捕获 BXAuth / API Key 入池）".into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "opencode-zen" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: opencode_zen::WEBSITE_URL.into(),
            title: "OpenCode Zen 官方隔离登录（自动捕获 oc_sk_ 密钥或会话令牌）".into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "bailian-coding" => Ok(PlatformLaunchSpec {
            mode: LoginMode::CookieCapture,
            start_url: bailian_coding::WEBSITE_URL.into(),
            title: "阿里云百炼 Coding Plan 隔离控制台（检测到 sk-sp- 自动入池，或登录后复制粘贴）"
                .into(),
            init_script: Some(LOCALSTORAGE_SENTINEL_SCRIPT),
        }),
        "workbuddy" => {
            let surface = normalize_workbuddy_client_surface(req.client_surface.as_deref());
            let surface_label = workbuddy_surface_label(&surface);
            Ok(PlatformLaunchSpec {
                mode: LoginMode::WorkbuddyOauthPoll,
                start_url: String::new(),
                title: if intl {
                    format!("WorkBuddy / CodeBuddy 国际版官方授权（{surface_label}）")
                } else {
                    format!("WorkBuddy / CodeBuddy 官方授权（{surface_label}）")
                },
                init_script: None,
            })
        }
        "trae" => {
            let is_solo = req
                .client_surface
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase().contains("solo"))
                .unwrap_or(false)
                || req
                    .realm
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase().contains("solo"))
                    .unwrap_or(false);
            let surface_tag = if is_solo { "SOLO" } else { "IDE" };
            Ok(PlatformLaunchSpec {
                mode: LoginMode::LoopbackOauth,
                start_url: String::new(),
                title: if intl {
                    format!("字节 Trae 国际版官方授权（{surface_tag} · 完成后自动入池）")
                } else {
                    format!("字节 Trae 国内版官方授权（{surface_tag} · 完成后自动入池）")
                },
                init_script: None,
            })
        }
        "codearts" => Ok(PlatformLaunchSpec {
            mode: LoginMode::LoopbackOauth,
            start_url: String::new(),
            title: "华为云 CodeArts 官方授权登录（完成后自动入池）".into(),
            init_script: None,
        }),
        "raccoon" => Ok(PlatformLaunchSpec {
            mode: LoginMode::LoopbackOauth,
            start_url: String::new(),
            title: "商汤小浣熊官方桌面端授权登录（完成后自动入池）".into(),
            init_script: None,
        }),
        "chatgpt" | "claude" | "kiro" | "cursor" | "kimicode" | "antigravity" => {
            let auth_url = req
                .authorize_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{platform} 授权模式缺少 authorizeUrl"))?;
            if !(auth_url.starts_with("https://") || auth_url.starts_with("http://")) {
                return Err("授权链接必须为合法的 http/https 地址".into());
            }
            let display = match platform {
                "chatgpt" => "ChatGPT / Codex",
                "claude" => "Claude",
                "kiro" => "Kiro",
                "cursor" => "Cursor",
                "kimicode" => "Kimi Code",
                "antigravity" => "Google Antigravity",
                _ => platform,
            };
            Ok(PlatformLaunchSpec {
                mode: LoginMode::OauthRedirect,
                start_url: auth_url.to_string(),
                title: format!("{display} 官方隔离授权窗口"),
                init_script: None,
            })
        }
        "qoder" => Ok(PlatformLaunchSpec {
            mode: LoginMode::AssistedConsole,
            start_url: if cn {
                "https://qoder.com.cn/account/integrations".into()
            } else {
                "https://qoder.com/account/integrations".into()
            },
            title: "Qoder 隔离控制台（登录后创建并复制 PAT）".into(),
            init_script: None,
        }),
        "zcode" => Ok(PlatformLaunchSpec {
            mode: LoginMode::AssistedConsole,
            start_url: if intl {
                "https://z.ai/".into()
            } else {
                "https://open.bigmodel.cn/usercenter/apikeys".into()
            },
            title: if intl {
                "Z.AI 隔离控制台（登录后复制 API Key）".into()
            } else {
                "智谱 BigModel / ZCode 隔离控制台（登录后复制 API Key）".into()
            },
            init_script: None,
        }),
        "qwen-code" => {
            if let Some(auth_url) = req
                .authorize_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !(auth_url.starts_with("https://") || auth_url.starts_with("http://")) {
                    return Err("授权链接必须为合法的 http/https 地址".into());
                }
                Ok(PlatformLaunchSpec {
                    mode: LoginMode::OauthRedirect,
                    start_url: auth_url.to_string(),
                    title: "通义 Qwen Code 官方隔离授权窗口".into(),
                    init_script: None,
                })
            } else {
                Ok(PlatformLaunchSpec {
                    mode: LoginMode::AssistedConsole,
                    start_url: qwen_code::WEBSITE.into(),
                    title: "通义 Qwen Code 隔离登录窗口（推荐优先使用设备码扫码授权）".into(),
                    init_script: None,
                })
            }
        }
        "amazon-quick" => Ok(PlatformLaunchSpec {
            mode: LoginMode::AssistedConsole,
            start_url: "https://quick.aws.com/".into(),
            title: "Amazon Quick 隔离控制台（推荐优先使用本机 Outpost 收割）".into(),
            init_script: None,
        }),
        other => Err(format!("暂不支持隔离窗口登录的平台：{other}")),
    }
}

/// 只读探测脚本：定期安全检查 `localStorage` 中已登录产生的令牌对象，发现后通过
/// `https://aetherhub.local/__capture__#<encoded_json>` 哨兵导航移交给 Rust 侧 `.on_navigation()` 拦截处理。
///
/// 严格过滤短字符串、布尔/语言标记与空对象，防止未登录着陆页的 `user`/`session` 字段误触发；
/// 不修改页面 DOM、不触发自动点击、不绕过任何验证流程。
const LOCALSTORAGE_SENTINEL_SCRIPT: &str = r#"(function(){
  if (window.__aetherhubCaptureInstalled) return;
  window.__aetherhubCaptureInstalled = true;
  var lastPayload = '';
  var lastSentAt = 0;
  var PAYLOAD_COOLDOWN_MS = 5000;
  window.__aetherhubResetCapture = function() {
    lastPayload = '';
    lastSentAt = 0;
  };
  var exactTokenKeys = [
    'access_token','accessToken','refresh_token','refreshToken',
    'llmToken','llm_token','QURIVS_LLM_API_KEY','X-Passport-Token',
    'passportToken','passport_token','sessionToken','session_token','session',
    'apiKey','api_key','BXAuth','bx_auth','bxAuth','bxauth','bx_auth_token',
    'xhx_token','cloudide_token','CloudIdeToken','x-cloudide-token','iCubeAuthInfo'
  ];
  var nestedAuthKeys = [
    'access_token','accessToken','refresh_token','refreshToken',
    'llmToken','llm_token','QURIVS_LLM_API_KEY','X-Passport-Token',
    'passportToken','passport_token','sessionToken','session_token','session',
    'apiKey','api_key','BXAuth','bx_auth','bxAuth','bxauth','bx_auth_token',
    'xhx_token','cloudide_token','CloudIdeToken','x-cloudide-token',
    'token','Token','jwt','cookie'
  ];
  var trivialValues = {
    'true':1,'false':1,'null':1,'undefined':1,'{}':1,'[]':1,'nan':1,'none':1
  };
  function isJwt(s) {
    if (!s || typeof s !== 'string') return false;
    if (s.length < 36 || s.length > 16384 || !s.startsWith('eyJ')) return false;
    var parts = s.split('.');
    return parts.length === 3 && parts[0].length >= 10 && parts[1].length >= 10 && parts[2].length >= 8;
  }
  function looksUseful(str, minLen) {
    if (!str || typeof str !== 'string') return false;
    var s = str.trim();
    var min = typeof minLen === 'number' ? minLen : 24;
    if (s.length < min || s.length > 16384) return false;
    if (trivialValues[s.toLowerCase()]) return false;
    if (/^\s*$/.test(s) || /[\r\n]/.test(s)) return false;
    if (isJwt(s)) return true;
    if (/\s/.test(s)) return false;
    return true;
  }
  function looksUsefulForKey(key, str) {
    if (!str || typeof str !== 'string') return false;
    var s = str.trim();
    var kl = (key || '').toLowerCase();
    if (kl.indexOf('bxauth') !== -1 || kl.indexOf('bx_auth') !== -1) {
      return looksUseful(s, 12);
    }
    if (s.startsWith('oc_sk_') || s.startsWith('sk-sp-')) {
      return looksUseful(s, 10);
    }
    if ((kl === 'apikey' || kl === 'api_key') && s.startsWith('sk-')) {
      return looksUseful(s, 16);
    }
    return looksUseful(s, 24);
  }
  function looksUsefulCookie(str) {
    if (!str || typeof str !== 'string') return false;
    var s = str.trim();
    return s.length >= 24 && s.length <= 16384 && s.indexOf('=') !== -1 && !/[\r\n]/.test(s);
  }
  function objectHasUsefulAuth(obj, depth) {
    if (!obj || typeof obj !== 'object' || depth > 5) return false;
    if (Array.isArray(obj)) {
      for (var i = 0; i < obj.length; i++) {
        if (objectHasUsefulAuth(obj[i], depth + 1)) return true;
      }
      return false;
    }
    var keys = Object.keys(obj);
    for (var j = 0; j < keys.length; j++) {
      var k = keys[j];
      var v = obj[k];
      if (typeof v === 'string') {
        var kl = k.toLowerCase();
        if (kl === 'cookie') {
          if (looksUsefulCookie(v)) return true;
        } else if (nestedAuthKeys.indexOf(k) !== -1 || kl.indexOf('token') !== -1 || kl.indexOf('jwt') !== -1 || kl.indexOf('apikey') !== -1 || kl.indexOf('api_key') !== -1 || kl.indexOf('bxauth') !== -1 || kl.indexOf('bx_auth') !== -1 || v.trim().startsWith('oc_sk_') || v.trim().startsWith('sk-sp-')) {
          if (looksUsefulForKey(k, v)) return true;
        }
      } else if (v && typeof v === 'object') {
        if (objectHasUsefulAuth(v, depth + 1)) return true;
      }
    }
    return false;
  }
  var companionIdentityKeys = {
    'user':1,'userinfo':1,'user_info':1,'uid':1,'userid':1,'user_id':1,'loginname':1,'account':1
  };
  function scanStorage(storage) {
    var found = {};
    var companions = {};
    var hit = false;
    if (!storage) return { found: found, companions: companions, hit: hit };
    try {
      for (var i = 0; i < storage.length; i++) {
        var k = storage.key(i);
        if (!k) continue;
        var v = storage.getItem(k);
        if (!v) continue;
        var kl = k.toLowerCase();
        var isExact = exactTokenKeys.indexOf(k) !== -1;
        var isCompanion = !!companionIdentityKeys[kl];
        var vt = v.trim();
        var hasKnownKeyPrefix = vt.length < 32768 && (vt.indexOf('oc_sk_') !== -1 || vt.indexOf('sk-sp-') !== -1);
        var isAuthishKey = isExact || isCompanion || kl.indexOf('token') !== -1 || kl.indexOf('jwt') !== -1 || kl.indexOf('auth') !== -1 || kl.indexOf('icube') !== -1 || kl.indexOf('llm') !== -1 || kl.indexOf('passport') !== -1 || kl.indexOf('session') !== -1 || kl.indexOf('user') !== -1 || kl.indexOf('apikey') !== -1 || kl.indexOf('api_key') !== -1 || hasKnownKeyPrefix;
        if (!isAuthishKey) continue;
        var trimmed = v.trim();
        var matchedAuth = false;
        if (trimmed.startsWith('{') && trimmed.length < 32768) {
          try {
            var obj = JSON.parse(trimmed);
            if (obj && typeof obj === 'object' && !Array.isArray(obj)) {
              if (objectHasUsefulAuth(obj, 0)) {
                found[k] = obj;
                hit = true;
                matchedAuth = true;
              } else if (isCompanion && trimmed.length < 8192 && Object.keys(obj).length > 0) {
                companions[k] = obj;
              }
            }
          } catch (_) {}
        } else {
          var isStrictTokenKey = isExact || kl.indexOf('token') !== -1 || kl.indexOf('jwt') !== -1 || kl.indexOf('llm') !== -1 || kl.indexOf('passport') !== -1 || kl.indexOf('icube') !== -1 || kl.indexOf('apikey') !== -1 || kl.indexOf('api_key') !== -1 || kl.indexOf('bxauth') !== -1 || kl.indexOf('bx_auth') !== -1 || trimmed.startsWith('oc_sk_') || trimmed.startsWith('sk-sp-');
          if ((isStrictTokenKey && looksUsefulForKey(k, trimmed)) || isJwt(trimmed)) {
            found[k] = trimmed;
            hit = true;
            matchedAuth = true;
          } else if (isCompanion && trimmed.length > 0 && trimmed.length <= 256 && !trivialValues[trimmed.toLowerCase()] && !/[\r\n]/.test(trimmed)) {
            companions[k] = trimmed;
          }
        }
        if (matchedAuth && (k in companions)) {
          delete companions[k];
        }
      }
    } catch (_) {}
    return { found: found, companions: companions, hit: hit };
  }
  function tick() {
    var empty = { found: {}, companions: {}, hit: false };
    var ls = empty;
    var ss = empty;
    try { ls = scanStorage(window.localStorage); } catch (_) {}
    try { ss = scanStorage(window.sessionStorage); } catch (_) {}
    if (!ls.hit && !ss.hit) return;
    var buildData = function(includeCompanions) {
      var data = {};
      var mergeInto = function(src, suffix) {
        if (!src) return;
        var ks = Object.keys(src);
        for (var i = 0; i < ks.length; i++) {
          var k = ks[i];
          if (!(k in data)) {
            data[k] = src[k];
          } else if (suffix && !((k + suffix) in data)) {
            data[k + suffix] = src[k];
          }
        }
      };
      mergeInto(ls.found, '');
      mergeInto(ss.found, '__session');
      if (includeCompanions) {
        mergeInto(ls.companions, '');
        mergeInto(ss.companions, '__session');
      }
      return data;
    };
    try {
      var payload = JSON.stringify({ href: location.href, storage: buildData(true) });
      if (payload.length > 60000) {
        payload = JSON.stringify({ href: location.href, storage: buildData(false) });
      }
      if (payload.length > 60000) return;
      var now = Date.now();
      if (payload === lastPayload && (now - lastSentAt) < PAYLOAD_COOLDOWN_MS) return;
      lastPayload = payload;
      lastSentAt = now;
      window.location.href = 'https://aetherhub.local/__capture__#' + encodeURIComponent(payload);
    } catch (_) {
      lastPayload = '';
      lastSentAt = 0;
    }
  }
  setInterval(tick, 1500);
})();"#;

// ---------- 代理准备与一次性本机认证 CONNECT 中继 ----------

struct PreparedWebviewProxy {
    proxy_url: Url,
    relay_task: Option<JoinHandle<()>>,
}

async fn prepare_webview_proxy(
    raw_proxy_url: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<PreparedWebviewProxy, String> {
    let trimmed = raw_proxy_url.trim();
    let normalized = if let Some(rest) = trimmed.strip_prefix("socks5h://") {
        format!("socks5://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("SOCKS5H://") {
        format!("socks5://{rest}")
    } else {
        trimmed.to_string()
    };

    let parsed = Url::parse(&normalized).map_err(|e| format!("代理节点地址格式无效：{e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let has_auth = !parsed.username().is_empty() || parsed.password().is_some();

    if !has_auth {
        if scheme == "socks5" {
            if parsed.port().is_none() {
                return Err("SOCKS5 代理地址缺少显式端口（例如 socks5://127.0.0.1:18101）".into());
            }
            return Ok(PreparedWebviewProxy {
                proxy_url: parsed,
                relay_task: None,
            });
        }
        if scheme == "http" {
            if parsed.port().is_some() {
                return Ok(PreparedWebviewProxy {
                    proxy_url: parsed,
                    relay_task: None,
                });
            }
            // url::Url 会剥离默认 80 端口，导致 wry macOS nw_endpoint_create_host(host, "") 崩溃；
            // 统一经本机回环中继赋予显式非 80 端口。
            let upstream_host = parsed
                .host_str()
                .ok_or_else(|| "代理地址缺少主机名".to_string())?
                .to_string();
            let (local_url, relay_task) =
                spawn_http_auth_connect_relay(upstream_host, 80, String::new(), cancelled).await?;
            return Ok(PreparedWebviewProxy {
                proxy_url: local_url,
                relay_task: Some(relay_task),
            });
        }
        return Err(format!(
            "WebView 隔离窗口仅支持 http:// 或 socks5:// 代理协议（当前为 {scheme}://）"
        ));
    }

    if scheme != "http" {
        return Err(
            "带账号密码认证的代理仅支持明文 http:// 代理（不支持 https:// 或带认证 SOCKS5）；建议改用本机无认证中转端口（如 Clash Verge 多端口监听）"
                .into(),
        );
    }

    let upstream_host = parsed
        .host_str()
        .ok_or_else(|| "代理地址缺少主机名".to_string())?
        .to_string();
    let upstream_port = parsed
        .port_or_known_default()
        .ok_or_else(|| "代理地址缺少端口".to_string())?;
    let user = percent_decode(parsed.username());
    let pass = parsed.password().map(percent_decode).unwrap_or_default();
    let basic_token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    let auth_header = format!("Basic {basic_token}");

    let (local_url, relay_task) =
        spawn_http_auth_connect_relay(upstream_host, upstream_port, auth_header, cancelled).await?;
    Ok(PreparedWebviewProxy {
        proxy_url: local_url,
        relay_task: Some(relay_task),
    })
}

async fn spawn_http_auth_connect_relay(
    upstream_host: String,
    upstream_port: u16,
    proxy_auth_value: String,
    cancelled: Arc<AtomicBool>,
) -> Result<(Url, JoinHandle<()>), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("启动本机代理认证中继失败：{e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("读取本机代理中继端口失败：{e}"))?;
    let local_url = Url::parse(&format!("http://127.0.0.1:{}", local_addr.port()))
        .map_err(|e| format!("生成本机中继地址失败：{e}"))?;

    let upstream_addr = format!("{upstream_host}:{upstream_port}");
    let auth_arc = Arc::new(proxy_auth_value);
    let upstream_arc = Arc::new(upstream_addr);

    let handle = tokio::spawn(async move {
        loop {
            if cancelled.load(Ordering::SeqCst) {
                break;
            }
            let accept_res = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
            let Ok(accepted) = accept_res else {
                continue;
            };
            let (client, _) = match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::debug!(error = %err, "本机代理认证中继 accept 遇到瞬态错误，继续监听");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let upstream = upstream_arc.clone();
            let auth = auth_arc.clone();
            let conn_cancelled = cancelled.clone();
            tokio::spawn(async move {
                let _ = handle_relay_connection(client, &upstream, &auth, conn_cancelled).await;
            });
        }
    });

    Ok((local_url, handle))
}

fn rewrite_relay_request_head(head_str: &str, proxy_auth_value: &str) -> Option<String> {
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next()?;
    let is_connect = request_line
        .split_whitespace()
        .next()
        .is_some_and(|m| m.eq_ignore_ascii_case("CONNECT"));

    let mut rewritten = String::with_capacity(head_str.len() + proxy_auth_value.len() + 96);
    rewritten.push_str(request_line);
    rewritten.push_str("\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, _)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("proxy-authorization") {
                continue;
            }
            if !is_connect
                && (key.eq_ignore_ascii_case("connection")
                    || key.eq_ignore_ascii_case("proxy-connection"))
            {
                continue;
            }
        }
        rewritten.push_str(line);
        rewritten.push_str("\r\n");
    }
    if !is_connect {
        rewritten.push_str("Connection: close\r\nProxy-Connection: close\r\n");
    }
    if !proxy_auth_value.is_empty() {
        rewritten.push_str("Proxy-Authorization: ");
        rewritten.push_str(proxy_auth_value);
        rewritten.push_str("\r\n");
    }
    rewritten.push_str("\r\n");
    Some(rewritten)
}

async fn handle_relay_connection(
    mut client: TcpStream,
    upstream_addr: &str,
    proxy_auth_value: &str,
    cancelled: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut header_buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end = match tokio::time::timeout(RELAY_IO_TIMEOUT, async {
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            header_buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_crlf_crlf(&header_buf) {
                return Ok::<Option<usize>, std::io::Error>(Some(pos));
            }
            if header_buf.len() > 32 * 1024 {
                let _ = client
                    .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n")
                    .await;
                return Ok(None);
            }
        }
    })
    .await
    {
        Ok(Ok(Some(pos))) => pos,
        _ => return Ok(()),
    };

    let head_str = String::from_utf8_lossy(&header_buf[..header_end]);
    let trailing = &header_buf[header_end + 4..];

    let Some(rewritten) = rewrite_relay_request_head(&head_str, proxy_auth_value) else {
        return Ok(());
    };

    let mut upstream =
        match tokio::time::timeout(RELAY_IO_TIMEOUT, TcpStream::connect(upstream_addr)).await {
            Ok(Ok(s)) => s,
            _ => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                    .await;
                return Ok(());
            }
        };

    if tokio::time::timeout(RELAY_IO_TIMEOUT, async {
        upstream.write_all(rewritten.as_bytes()).await?;
        if !trailing.is_empty() {
            upstream.write_all(trailing).await?;
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .is_err()
    {
        return Ok(());
    }

    let cancel_watch = async {
        let deadline = tokio::time::Instant::now() + OAUTH_LOGIN_TIMEOUT;
        loop {
            if cancelled.load(Ordering::SeqCst) || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        _ = cancel_watch => {}
    }
    Ok(())
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            if hex.iter().all(u8::is_ascii_hexdigit) {
                if let Ok(val) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or("zz"), 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------- Cookie 匹配与平台凭据组装 / 落库 ----------

fn domain_matches_suffix(domain: Option<&str>, suffixes: &[&str]) -> bool {
    let Some(raw) = domain else {
        return false;
    };
    let clean = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    suffixes.iter().any(|suffix| {
        let s = suffix.trim_start_matches('.').to_ascii_lowercase();
        clean == s || clean.ends_with(&format!(".{s}"))
    })
}

fn is_polluting_cookie_name(name: &str) -> bool {
    let trimmed = name.trim();
    let upper = trimmed.to_ascii_uppercase();
    let lower = trimmed.to_ascii_lowercase();
    upper.starts_with("LARK_SUITE_")
        || lower.starts_with("feishu_")
        || lower.starts_with("lark_")
        || lower == "bear-session"
        || lower == "swp_csrf_token"
}

fn cookie_domain_specificity(domain: Option<&str>) -> (u8, u8, usize) {
    let raw = domain.unwrap_or("").trim().to_ascii_lowercase();
    let is_exact_host = !raw.is_empty() && !raw.starts_with('.');
    let clean = raw.trim_start_matches('.');
    // `passport.*` 子域上的局部 Cookie 不得覆盖主站（`www.*`）或根域 Cookie
    let host_tier: u8 = if clean.starts_with("www.") {
        3
    } else if clean.starts_with("passport.")
        || clean.starts_with("sso.")
        || clean.starts_with("login.")
    {
        0
    } else if is_exact_host {
        2
    } else {
        1
    };
    let labels = clean.split('.').filter(|s| !s.is_empty()).count();
    (
        host_tier,
        if is_exact_host { 1 } else { 0 },
        labels * 100 + clean.len(),
    )
}

fn collect_domain_cookie_entries<'a, I>(entries: I, suffixes: &[&str]) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (Option<&'a str>, &'a str, &'a str)>,
{
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut idx_by_name: HashMap<String, usize> = HashMap::new();
    let mut rank_by_name: HashMap<String, (u8, u8, usize)> = HashMap::new();

    for (domain, raw_name, raw_val) in entries {
        if !domain_matches_suffix(domain, suffixes) {
            continue;
        }
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.is_empty()
            || val.is_empty()
            || is_polluting_cookie_name(name)
            || name.contains('\r')
            || name.contains('\n')
            || val.contains('\r')
            || val.contains('\n')
        {
            continue;
        }
        let rank = cookie_domain_specificity(domain);
        if let Some(&idx) = idx_by_name.get(name) {
            let prev_rank = rank_by_name.get(name).copied().unwrap_or((0, 0, 0));
            if rank >= prev_rank {
                pairs[idx].1 = val.to_string();
                rank_by_name.insert(name.to_string(), rank);
            }
        } else {
            let idx = pairs.len();
            pairs.push((name.to_string(), val.to_string()));
            idx_by_name.insert(name.to_string(), idx);
            rank_by_name.insert(name.to_string(), rank);
        }
    }
    pairs
}

fn collect_domain_cookies(
    cookies: &[tauri::webview::Cookie<'static>],
    suffixes: &[&str],
) -> Vec<(String, String)> {
    collect_domain_cookie_entries(
        cookies.iter().map(|c| (c.domain(), c.name(), c.value())),
        suffixes,
    )
}

fn doubao_cookies_ready(
    pairs: &[(String, String)],
    first_primary_seen_at: &mut Option<Instant>,
    now: Instant,
) -> bool {
    let has_primary = find_cookie_ci(pairs, &["sessionid", "sessionid_ss"]).is_some();
    let has_any_auth = has_primary || find_cookie_ci(pairs, &["sid_guard", "sid_tt"]).is_some();
    if !has_any_auth {
        *first_primary_seen_at = None;
        return false;
    }
    let has_auxiliary =
        find_cookie_ci(pairs, &["sid_tt", "uid_tt", "uid_tt_ss", "multi_sids"]).is_some();
    let has_antibot =
        find_cookie_ci(pairs, &["passport_csrf_token", "s_v_web_id", "ttwid"]).is_some();
    if has_primary && has_auxiliary && has_antibot {
        return true;
    }
    let started = *first_primary_seen_at.get_or_insert(now);
    let elapsed = now.saturating_duration_since(started);
    if has_primary && has_auxiliary {
        return elapsed >= DOUBAO_ANTIBOT_SETTLE_WINDOW;
    }
    elapsed >= DOUBAO_COOKIE_SETTLE_WINDOW
}

fn is_plausible_jwt(raw: &str) -> bool {
    let s = raw
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| raw.trim().strip_prefix("bearer "))
        .unwrap_or(raw.trim())
        .trim();
    if s.len() < 36 || s.len() > 16384 || !s.starts_with("eyJ") {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts[0].len() >= 10
        && parts[1].len() >= 10
        && parts[2].len() >= 8
        && parts.iter().all(|p| {
            p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
        })
}

fn find_cookie_ci<'a>(pairs: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    for &wanted in keys {
        if let Some((_, val)) = pairs
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(wanted) && !v.trim().is_empty())
        {
            return Some(val.as_str());
        }
    }
    None
}

fn format_cookie_header(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn extract_catpaw_from_cookie_pairs(pairs: &[(String, String)]) -> Option<String> {
    let tok = find_cookie_ci(pairs, &["X-Passport-Token", "passport_token", "token"])?;
    if tok.len() < 12 {
        return None;
    }
    let cookie_header = format_cookie_header(pairs);
    let uid = find_cookie_ci(pairs, &["uid", "userId", "user_id", "misId"]);
    let login_name = find_cookie_ci(pairs, &["loginName", "login_name", "username", "u"]);
    let mut out = serde_json::Map::new();
    out.insert("auth".into(), serde_json::json!({ "accessToken": tok }));
    out.insert("cookie".into(), Value::String(cookie_header));
    let mut account = serde_json::Map::new();
    if let Some(u) = uid {
        account.insert("uid".into(), Value::String(u.to_string()));
    }
    if let Some(ln) = login_name {
        account.insert("loginName".into(), Value::String(ln.to_string()));
    }
    if !account.is_empty() {
        out.insert("account".into(), Value::Object(account));
    }
    Some(Value::Object(out).to_string())
}

fn extract_quwork_from_cookie_pairs(pairs: &[(String, String)]) -> Option<String> {
    let llm_tok =
        find_cookie_ci(pairs, &["llmToken", "llm_key", "llm_token"]).filter(|s| s.len() >= 16);
    let access_tok =
        find_cookie_ci(pairs, &["access_token", "accessToken"]).filter(|s| s.len() >= 16);
    let fallback_tok = if llm_tok.is_none() && access_tok.is_none() {
        find_cookie_ci(pairs, &["token"]).filter(|s| s.len() >= 16)
    } else {
        None
    };
    if llm_tok.is_none() && access_tok.is_none() && fallback_tok.is_none() {
        return None;
    }
    let uid = find_cookie_ci(pairs, &["userId", "user_id", "uid"]);
    let mut obj = serde_json::Map::new();
    if let Some(llm) = llm_tok {
        obj.insert("llmToken".into(), Value::String(llm.to_string()));
    }
    if let Some(at) = access_tok.or(fallback_tok) {
        obj.insert("access_token".into(), Value::String(at.to_string()));
    }
    if let Some(u) = uid {
        obj.insert("userId".into(), Value::String(u.to_string()));
        obj.insert("user".into(), serde_json::json!({ "id": u }));
    }
    Some(Value::Object(obj).to_string())
}

fn extract_iflow_from_cookie_pairs(pairs: &[(String, String)]) -> Option<String> {
    let bx_auth = find_cookie_ci(pairs, &["BXAuth", "bx_auth", "bxauth"]).filter(|s| s.len() >= 12);
    let api_key = find_cookie_ci(pairs, &["apiKey", "api_key"])
        .filter(|s| s.starts_with("sk-") && s.len() >= 16);
    if bx_auth.is_none() && api_key.is_none() {
        return None;
    }
    let mut obj = serde_json::Map::new();
    if let Some(bx) = bx_auth {
        obj.insert("bx_auth".into(), Value::String(bx.to_string()));
    }
    if let Some(key) = api_key {
        obj.insert("api_key".into(), Value::String(key.to_string()));
    }
    if let Some(email) = find_cookie_ci(pairs, &["email", "user_email", "userEmail"]) {
        obj.insert("email".into(), Value::String(email.to_string()));
    }
    if let Some(user_name) = find_cookie_ci(
        pairs,
        &["user_name", "userName", "username", "nickname", "nickName"],
    ) {
        obj.insert("user_name".into(), Value::String(user_name.to_string()));
    } else if let Some(uid) = find_cookie_ci(pairs, &["uid", "user_id", "userId"]) {
        obj.insert("user_name".into(), Value::String(uid.to_string()));
    }
    if let Some(phone) = find_cookie_ci(pairs, &["phone", "mobile"]) {
        obj.insert("phone".into(), Value::String(phone.to_string()));
    }
    obj.insert("cookie".into(), Value::String(format_cookie_header(pairs)));
    Some(Value::Object(obj).to_string())
}

fn extract_opencode_zen_from_cookie_pairs(pairs: &[(String, String)]) -> Option<String> {
    let oc_key = pairs.iter().find_map(|(_, v)| {
        let s = v.trim();
        (s.starts_with("oc_sk_") && s.len() >= 10 && !s.chars().any(char::is_whitespace))
            .then_some(s)
    });
    let session_tok = if oc_key.is_none() {
        find_cookie_ci(
            pairs,
            &[
                "session",
                "sessionToken",
                "session_token",
                "auth_token",
                "access_token",
                "accessToken",
            ],
        )
        .filter(|s| s.len() >= 16 && !s.chars().any(char::is_whitespace))
    } else {
        None
    };
    let key = oc_key.or(session_tok)?;
    let mut obj = serde_json::Map::new();
    obj.insert("api_key".into(), Value::String(key.to_string()));
    if let Some(email) = find_cookie_ci(pairs, &["email", "user_email", "userEmail"]) {
        obj.insert("email".into(), Value::String(email.to_string()));
    }
    Some(Value::Object(obj).to_string())
}

fn extract_bailian_coding_from_cookie_pairs(pairs: &[(String, String)]) -> Option<String> {
    let key = pairs.iter().find_map(|(_, v)| {
        let s = v.trim();
        (bailian_coding::is_coding_plan_key(s) && s.len() >= 10).then_some(s)
    })?;
    let mut obj = serde_json::Map::new();
    obj.insert("api_key".into(), Value::String(key.to_string()));
    if let Some(email) = find_cookie_ci(pairs, &["email", "user_email", "userEmail"]) {
        obj.insert("email".into(), Value::String(email.to_string()));
    }
    Some(Value::Object(obj).to_string())
}

fn extract_from_cookies_for_platform(
    platform: &str,
    cookies: &[tauri::webview::Cookie<'static>],
    first_primary_seen_at: &mut Option<Instant>,
    now: Instant,
) -> Option<String> {
    match platform {
        "doubao" => {
            let pairs = collect_domain_cookies(cookies, &["doubao.com"]);
            doubao_cookies_ready(&pairs, first_primary_seen_at, now)
                .then(|| format_cookie_header(&pairs))
        }
        "catpaw" => {
            let pairs = collect_domain_cookies(cookies, &["meituan.com", "nocode.cn"]);
            extract_catpaw_from_cookie_pairs(&pairs)
        }
        "raccoon" => {
            let pairs = collect_domain_cookies(cookies, &["xiaohuanxiong.com"]);
            let tok = find_cookie_ci(&pairs, &["xhx_token", "access_token", "accessToken"])?;
            if tok.len() < 16 {
                return None;
            }
            let rt = find_cookie_ci(&pairs, &["refresh_token", "refreshToken"]);
            let mut obj = serde_json::Map::new();
            obj.insert("access_token".into(), Value::String(tok.to_string()));
            if let Some(rt) = rt {
                obj.insert("refresh_token".into(), Value::String(rt.to_string()));
            }
            Some(Value::Object(obj).to_string())
        }
        "loomy" => {
            let pairs = collect_domain_cookies(cookies, &["xunfei.cn"]);
            let tok = find_cookie_ci(
                &pairs,
                &[
                    "session",
                    "sessionToken",
                    "session_token",
                    "token",
                    "access_token",
                ],
            )?;
            if tok.len() < 16 {
                return None;
            }
            let uid = find_cookie_ci(&pairs, &["userid", "userId", "user_id", "uid"]);
            let mut obj = serde_json::Map::new();
            obj.insert("session".into(), Value::String(tok.to_string()));
            if let Some(uid) = uid {
                obj.insert("userid".into(), Value::String(uid.to_string()));
            }
            Some(Value::Object(obj).to_string())
        }
        "quwork" => {
            let pairs = collect_domain_cookies(cookies, &["quwork.cn"]);
            extract_quwork_from_cookie_pairs(&pairs)
        }
        "iflow" => {
            let pairs = collect_domain_cookies(cookies, &["iflow.cn"]);
            extract_iflow_from_cookie_pairs(&pairs)
        }
        "opencode-zen" => {
            let pairs = collect_domain_cookies(cookies, &["opencode.ai"]);
            extract_opencode_zen_from_cookie_pairs(&pairs)
        }
        "bailian-coding" => {
            let pairs = collect_domain_cookies(cookies, &["aliyun.com", "dashscope.aliyuncs.com"]);
            extract_bailian_coding_from_cookie_pairs(&pairs)
        }
        "workbuddy" => {
            let pairs = collect_domain_cookies(
                cookies,
                &[
                    "tencent.com",
                    "workbuddy.ai",
                    "workbuddy.cn",
                    "codebuddy.cn",
                ],
            );
            let tok = find_cookie_ci(&pairs, &["accessToken", "access_token", "token"])?;
            if tok.len() < 20 {
                return None;
            }
            let rt = find_cookie_ci(&pairs, &["refreshToken", "refresh_token"]);
            let uid = find_cookie_ci(&pairs, &["uid", "userId", "user_id"]);
            let mut obj = serde_json::Map::new();
            obj.insert("accessToken".into(), Value::String(tok.to_string()));
            if let Some(rt) = rt {
                obj.insert("refreshToken".into(), Value::String(rt.to_string()));
            }
            if let Some(uid) = uid {
                obj.insert("uid".into(), Value::String(uid.to_string()));
            }
            Some(Value::Object(obj).to_string())
        }
        "trae" => {
            // 仅捕获真正的 Trae IDE JWT（3 段 eyJ...），严禁捕获网页 sessionid（总是 401）
            let pairs = collect_domain_cookies(cookies, &["trae.cn", "trae.ai"]);
            let tok = find_cookie_ci(
                &pairs,
                &[
                    "x-cloudide-token",
                    "X-Cloudide-Token",
                    "CloudIdeToken",
                    "cloudide_token",
                    "access_token",
                    "accessToken",
                ],
            )?;
            if !is_plausible_jwt(tok) {
                return None;
            }
            let rt = find_cookie_ci(&pairs, &["refresh_token", "refreshToken"]);
            let mut obj = serde_json::Map::new();
            obj.insert("token".into(), Value::String(tok.to_string()));
            if let Some(rt) = rt {
                obj.insert("refresh_token".into(), Value::String(rt.to_string()));
            }
            Some(Value::Object(obj).to_string())
        }
        _ => None,
    }
}

fn find_json_single_key_recursive(v: &Value, wanted: &str) -> Option<String> {
    match v {
        Value::Object(map) => {
            if let Some(val) = map.get(wanted) {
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
            for child in map.values() {
                if let Some(hit) = find_json_single_key_recursive(child, wanted) {
                    return Some(hit);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_json_single_key_recursive(item, wanted)),
        _ => None,
    }
}

fn find_json_string_with_prefix_recursive(
    v: &Value,
    prefix: &str,
    min_len: usize,
) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            (trimmed.starts_with(prefix)
                && trimmed.len() >= min_len
                && !trimmed.chars().any(char::is_whitespace))
            .then(|| trimmed.to_string())
        }
        Value::Object(map) => map
            .values()
            .find_map(|child| find_json_string_with_prefix_recursive(child, prefix, min_len)),
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_json_string_with_prefix_recursive(item, prefix, min_len)),
        _ => None,
    }
}

fn find_json_string_recursive(v: &Value, keys: &[&str]) -> Option<String> {
    for &wanted in keys {
        if let Some(hit) = find_json_single_key_recursive(v, wanted) {
            return Some(hit);
        }
    }
    None
}

fn find_json_user_id_recursive(v: &Value) -> Option<String> {
    if let Some(uid) = find_json_string_recursive(v, &["userId", "user_id", "uid"]) {
        return Some(uid);
    }
    match v {
        Value::Object(map) => {
            for user_key in ["user", "userInfo", "user_info", "account"] {
                if let Some(user_obj) = map.get(user_key).filter(|u| u.is_object()) {
                    if let Some(id) =
                        find_json_string_recursive(user_obj, &["id", "userId", "user_id", "uid"])
                    {
                        return Some(id);
                    }
                }
            }
            for child in map.values() {
                if let Some(hit) = find_json_user_id_recursive(child) {
                    return Some(hit);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_json_user_id_recursive),
        _ => None,
    }
}

fn extract_from_sentinel_payload(platform: &str, raw_json: &str) -> Option<String> {
    let root: Value = serde_json::from_str(raw_json).ok()?;
    let storage = root.get("storage").unwrap_or(&root);

    match platform {
        "catpaw" => {
            let tok = find_json_string_recursive(
                storage,
                &[
                    "accessToken",
                    "access_token",
                    "passportToken",
                    "passport_token",
                    "X-Passport-Token",
                    "token",
                ],
            )?;
            if tok.len() < 12 {
                return None;
            }
            let uid = find_json_string_recursive(storage, &["uid", "userId", "user_id", "misId"])
                .or_else(|| find_json_user_id_recursive(storage));
            let login_name =
                find_json_string_recursive(storage, &["loginName", "login_name", "username"]);
            let cookie = find_json_string_recursive(storage, &["cookie"]);
            let mut auth = serde_json::Map::new();
            auth.insert("accessToken".into(), Value::String(tok));
            let mut out = serde_json::Map::new();
            out.insert("auth".into(), Value::Object(auth));
            if let Some(c) = cookie {
                out.insert("cookie".into(), Value::String(c));
            }
            let mut account = serde_json::Map::new();
            if let Some(uid) = uid {
                account.insert("uid".into(), Value::String(uid));
            }
            if let Some(ln) = login_name {
                account.insert("loginName".into(), Value::String(ln));
            }
            if !account.is_empty() {
                out.insert("account".into(), Value::Object(account));
            }
            Some(Value::Object(out).to_string())
        }
        "raccoon" => {
            let at = find_json_string_recursive(
                storage,
                &["access_token", "accessToken", "xhx_token", "token"],
            )?;
            if at.len() < 16 {
                return None;
            }
            let rt = find_json_string_recursive(storage, &["refresh_token", "refreshToken"]);
            let mut obj = serde_json::Map::new();
            obj.insert("access_token".into(), Value::String(at));
            if let Some(rt) = rt {
                obj.insert("refresh_token".into(), Value::String(rt));
            }
            Some(Value::Object(obj).to_string())
        }
        "loomy" => {
            let sess = find_json_string_recursive(
                storage,
                &[
                    "session",
                    "sessionToken",
                    "session_token",
                    "access_token",
                    "accessToken",
                    "token",
                ],
            )?;
            if sess.len() < 16 {
                return None;
            }
            let uid = find_json_string_recursive(storage, &["userid", "userId", "user_id", "uid"]);
            let phone = find_json_string_recursive(storage, &["phone", "mobile"]);
            let mut obj = serde_json::Map::new();
            obj.insert("session".into(), Value::String(sess));
            if let Some(uid) = uid {
                obj.insert("userid".into(), Value::String(uid));
            }
            if let Some(phone) = phone {
                obj.insert("phone".into(), Value::String(phone));
            }
            Some(Value::Object(obj).to_string())
        }
        "quwork" => {
            let llm = find_json_string_recursive(
                storage,
                &[
                    "llmToken",
                    "llm_token",
                    "QURIVS_LLM_API_KEY",
                    "apiKey",
                    "api_key",
                    "accessToken",
                    "access_token",
                    "token",
                ],
            )?;
            if llm.len() < 16 {
                return None;
            }
            let at = find_json_string_recursive(storage, &["accessToken", "access_token"]);
            let uid = find_json_user_id_recursive(storage);
            let mut obj = serde_json::Map::new();
            obj.insert("llmToken".into(), Value::String(llm));
            if let Some(at) = at {
                obj.insert("accessToken".into(), Value::String(at));
            }
            if let Some(uid) = uid {
                obj.insert("userId".into(), Value::String(uid.clone()));
                obj.insert("user".into(), serde_json::json!({ "id": uid }));
            }
            Some(Value::Object(obj).to_string())
        }
        "iflow" => {
            let api_key = find_json_string_recursive(storage, &["apiKey", "api_key"])
                .filter(|s| s.starts_with("sk-") && s.len() >= 16);
            let bx_auth = find_json_string_recursive(
                storage,
                &["BXAuth", "bx_auth", "bxAuth", "bxauth", "bx_auth_token"],
            )
            .filter(|s| s.len() >= 12);
            if api_key.is_none() && bx_auth.is_none() {
                return None;
            }
            let email = find_json_string_recursive(storage, &["email"]);
            let user_name = find_json_string_recursive(
                storage,
                &["user_name", "userName", "username", "nickname"],
            );
            let mut obj = serde_json::Map::new();
            if let Some(k) = api_key {
                obj.insert("api_key".into(), Value::String(k));
            }
            if let Some(bx) = bx_auth {
                obj.insert("bx_auth".into(), Value::String(bx));
            }
            if let Some(em) = email {
                obj.insert("email".into(), Value::String(em));
            }
            if let Some(un) = user_name {
                obj.insert("user_name".into(), Value::String(un));
            }
            Some(Value::Object(obj).to_string())
        }
        "opencode-zen" => {
            let oc_key = find_json_string_with_prefix_recursive(storage, "oc_sk_", 10);
            let fallback_tok = if oc_key.is_none() {
                find_json_string_recursive(
                    storage,
                    &[
                        "api_key",
                        "apiKey",
                        "session",
                        "sessionToken",
                        "session_token",
                        "access_token",
                        "accessToken",
                        "auth_token",
                        "token",
                    ],
                )
                .filter(|s| s.len() >= 16 && !s.chars().any(char::is_whitespace))
            } else {
                None
            };
            let key = oc_key.or(fallback_tok)?;
            let mut obj = serde_json::Map::new();
            obj.insert("api_key".into(), Value::String(key));
            if let Some(email) = find_json_string_recursive(storage, &["email"]) {
                obj.insert("email".into(), Value::String(email));
            }
            if let Some(label) =
                find_json_string_recursive(storage, &["label", "user_name", "userName", "username"])
            {
                obj.insert("label".into(), Value::String(label));
            }
            Some(Value::Object(obj).to_string())
        }
        "bailian-coding" => {
            let key = find_json_string_with_prefix_recursive(storage, "sk-sp-", 10)?;
            let mut obj = serde_json::Map::new();
            obj.insert("api_key".into(), Value::String(key));
            if let Some(email) = find_json_string_recursive(storage, &["email"]) {
                obj.insert("email".into(), Value::String(email));
            }
            if let Some(label) =
                find_json_string_recursive(storage, &["label", "user_name", "userName", "username"])
            {
                obj.insert("label".into(), Value::String(label));
            }
            Some(Value::Object(obj).to_string())
        }
        "workbuddy" => {
            let at =
                find_json_string_recursive(storage, &["accessToken", "access_token", "token"])?;
            if at.len() < 20 {
                return None;
            }
            let rt = find_json_string_recursive(storage, &["refreshToken", "refresh_token"]);
            let uid = find_json_string_recursive(storage, &["uid", "userId", "user_id"]);
            let mut obj = serde_json::Map::new();
            obj.insert("accessToken".into(), Value::String(at));
            if let Some(rt) = rt {
                obj.insert("refreshToken".into(), Value::String(rt));
            }
            if let Some(uid) = uid {
                obj.insert("uid".into(), Value::String(uid));
            }
            Some(Value::Object(obj).to_string())
        }
        "trae" => {
            if let Some(icube) = storage.get("iCubeAuthInfo://icube.cloudide") {
                if let Some(tok) = find_json_string_recursive(
                    icube,
                    &[
                        "token",
                        "Token",
                        "accessToken",
                        "access_token",
                        "x-cloudide-token",
                        "CloudIdeToken",
                    ],
                ) {
                    if is_plausible_jwt(&tok) {
                        return Some(icube.to_string());
                    }
                }
            }
            let tok = find_json_string_recursive(
                storage,
                &[
                    "x-cloudide-token",
                    "X-Cloudide-Token",
                    "CloudIdeToken",
                    "cloudide_token",
                    "accessToken",
                    "access_token",
                    "token",
                    "Token",
                ],
            )?;
            if !is_plausible_jwt(&tok) {
                return None;
            }
            let rt = find_json_string_recursive(
                storage,
                &["refreshToken", "refresh_token", "RefreshToken"],
            );
            let uid = find_json_string_recursive(storage, &["userId", "user_id", "UserID"]);
            let mut obj = serde_json::Map::new();
            obj.insert("token".into(), Value::String(tok));
            if let Some(rt) = rt {
                obj.insert("refresh_token".into(), Value::String(rt));
            }
            if let Some(uid) = uid {
                obj.insert("user_id".into(), Value::String(uid));
            }
            Some(Value::Object(obj).to_string())
        }
        _ => None,
    }
}

fn build_liveness_client(proxy_url: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(10));
    if let Some(url) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(url)
            .map_err(|e| format!("代理配置无效：{e}"))?
            .no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
        builder = builder.no_proxy().proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| format!("初始化探活客户端失败：{e}"))
}

fn is_html_liveness_response(content_type: &str, body: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return true;
    }
    let prefix: String = body
        .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .chars()
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    prefix.starts_with("<!doctype") || prefix.starts_with("<html")
}

fn detect_json_nonzero_error_code(body: &str) -> Option<(String, Option<String>)> {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(trimmed).ok()?;
    let obj = v.as_object()?;
    let extract_msg = || {
        obj.get("message")
            .or_else(|| obj.get("msg"))
            .or_else(|| obj.get("desc"))
            .or_else(|| obj.get("error"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    for key in ["code", "errcode", "error_code", "err_code", "statusCode"] {
        let Some(val) = obj.get(key) else {
            continue;
        };
        let is_nonzero = match val {
            Value::Number(n) => {
                let code_i64 = n.as_i64().unwrap_or(0);
                code_i64 != 0 && code_i64 != 200
            }
            Value::String(s) => {
                let t = s.trim();
                !(t.is_empty()
                    || t.eq_ignore_ascii_case("ok")
                    || t.eq_ignore_ascii_case("success")
                    || t == "0"
                    || t == "200"
                    || t.chars().all(|c| c == '0'))
            }
            _ => false,
        };
        if is_nonzero {
            let code_str = match val {
                Value::String(s) => s.trim().to_string(),
                other => other.to_string(),
            };
            return Some((code_str, extract_msg()));
        }
    }
    if obj.get("success").and_then(Value::as_bool) == Some(false) {
        return Some(("success=false".to_string(), extract_msg()));
    }
    None
}

/// 轻量只读上游探活（防止未登录着陆页的 localStorage 假值提前关闭登录窗口）：
/// - 空令牌直接拒绝（绝不放行）；
/// - 明确 401/403、平台业务鉴权错误（`UpstreamKind::Auth`）或 HTTP 200 JSON 非零错误 `code`：
///   严格拒绝并返回未登录提示，保持窗口继续等待；
/// - 网络超时/DNS/5xx 瞬态异常：记录警告日志并优雅降级放行，不阻塞用户刚完成的登录。
async fn verify_captured_credential_liveness(
    platform: &str,
    realm: Option<&str>,
    payload: &str,
    proxy_url: Option<&str>,
) -> Result<(), String> {
    if !matches!(
        platform,
        "catpaw"
            | "raccoon"
            | "loomy"
            | "quwork"
            | "workbuddy"
            | "iflow"
            | "opencode-zen"
            | "bailian-coding"
    ) {
        return Ok(());
    }
    match platform {
        "catpaw" => {
            let creds = catpaw::CatpawCredentials::parse(payload)?;
            if creds.token.trim().is_empty() {
                return Err("尚未检测到有效的 CatPaw 登录令牌，等待页面完成登录".into());
            }
        }
        "raccoon" => {
            let creds = raccoon::RaccoonCredentials::parse(payload);
            if creds.access_token.trim().is_empty() {
                return Err("尚未检测到有效的商汤小浣熊 access_token，等待页面完成登录".into());
            }
        }
        "loomy" => {
            let creds = loomy::LoomyCredentials::parse(payload);
            if creds.session.trim().is_empty() {
                return Err("尚未检测到有效的 Loomy 会话令牌，等待页面完成登录".into());
            }
        }
        "quwork" => {
            let creds = quwork::QuworkCredentials::parse(payload);
            if creds.llm_key.trim().is_empty() {
                return Err("尚未检测到有效的 QuWork 登录令牌，等待页面完成登录".into());
            }
        }
        "workbuddy" => {
            let creds = workbuddy::WorkBuddyCredentials::parse(payload);
            if creds.access_token.trim().is_empty() {
                return Err("尚未检测到有效的 WorkBuddy access_token，等待页面完成登录".into());
            }
        }
        "iflow" => {
            let creds = iflow::IflowCredentials::parse(payload);
            if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
                return Err("尚未检测到有效的 iFlow API Key，等待完成换票校验".into());
            }
        }
        "opencode-zen" => {
            let creds = opencode_zen::OpencodeZenCredentials::parse(payload);
            if creds.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) {
                return Err("尚未检测到有效的 OpenCode Zen 密钥或会话令牌，等待完成登录".into());
            }
        }
        "bailian-coding" => {
            let creds = bailian_coding::BailianCodingCredentials::parse(payload);
            if !creds
                .api_key
                .as_deref()
                .is_some_and(bailian_coding::is_coding_plan_key)
            {
                return Err(
                    "尚未检测到有效的百炼 Coding Plan sk-sp- 密钥，等待页面显示或手动复制".into(),
                );
            }
        }
        _ => {}
    }

    let client = build_liveness_client(proxy_url)?;

    let req = match platform {
        "catpaw" => {
            let creds = catpaw::CatpawCredentials::parse(payload)?;
            let url = format!(
                "{}/api/agent/maas/model-types",
                catpaw::DEFAULT_BASE_URL.trim_end_matches('/')
            );
            let mut r = client.post(url).json(&serde_json::json!({
                "tenant": "CatDesk",
                "scene": "CATX_APP",
                "env": "EXTERNAL",
            }));
            for (k, v) in catpaw::build_headers(&creds, "application/json") {
                r = r.header(k, v);
            }
            r
        }
        "raccoon" => {
            let creds = raccoon::RaccoonCredentials::parse(payload);
            let mut r = client
                .get(raccoon::CATALOG_URL)
                .header("Origin", raccoon::ORIGIN)
                .header("Referer", format!("{}/", raccoon::ORIGIN))
                .header("Accept", "application/json");
            for (k, v) in raccoon::build_headers(&creds) {
                r = r.header(k, v);
            }
            r
        }
        "loomy" => {
            let url = key_providers::endpoint(
                loomy::DEFAULT_BASE_URL,
                ApiFormat::Loomy,
                Endpoint::Models,
            );
            let mut r = client.get(url);
            for (k, v) in loomy::build_headers(payload) {
                r = r.header(k, v);
            }
            r
        }
        "quwork" => {
            let url = key_providers::endpoint(
                quwork::DEFAULT_BASE_URL,
                ApiFormat::Quwork,
                Endpoint::Models,
            );
            let mut r = client.get(url);
            for (k, v) in quwork::build_headers(payload) {
                r = r.header(k, v);
            }
            r
        }
        "workbuddy" => {
            let base = if is_intl_realm(realm) {
                WORKBUDDY_DEFAULT_BASE_URL_INTL
            } else {
                WORKBUDDY_DEFAULT_BASE_URL_CN
            };
            let url = key_providers::endpoint(base, ApiFormat::Workbuddy, Endpoint::Models);
            let mut r = client.get(url);
            for (k, v) in workbuddy::build_headers(base, payload) {
                r = r.header(k, v);
            }
            r
        }
        "iflow" => {
            let creds = iflow::IflowCredentials::parse(payload);
            let url = key_providers::endpoint(
                iflow::DEFAULT_BASE_URL,
                ApiFormat::Iflow,
                Endpoint::Models,
            );
            let mut r = client.get(url);
            for (k, v) in iflow::request_headers(&creds, "webview-iflow") {
                r = r.header(k, v);
            }
            r
        }
        "opencode-zen" => {
            let creds = opencode_zen::OpencodeZenCredentials::parse(payload);
            let url = key_providers::endpoint(
                opencode_zen::DEFAULT_BASE_URL,
                ApiFormat::OpencodeZen,
                Endpoint::Models,
            );
            let mut r = client.get(url);
            for (k, v) in opencode_zen::request_headers(&creds, "webview-opencode-zen") {
                r = r.header(k, v);
            }
            r
        }
        "bailian-coding" => {
            let creds = bailian_coding::BailianCodingCredentials::parse(payload);
            let base = if is_intl_realm(realm) {
                bailian_coding::DEFAULT_BASE_URL_INTL
            } else {
                bailian_coding::DEFAULT_BASE_URL_CN
            };
            let url = key_providers::endpoint(base, ApiFormat::BailianCoding, Endpoint::Models);
            let mut r = client.get(url);
            for (k, v) in bailian_coding::request_headers(&creds, "webview-bailian-coding") {
                r = r.header(k, v);
            }
            r
        }
        _ => return Ok(()),
    };

    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let body = resp.text().await.unwrap_or_default();
            evaluate_liveness_http_response(platform, status, &content_type, &body)
        }
        Err(err) => {
            tracing::warn!(
                platform = %platform,
                error = %err,
                "WebView 轻量探活网络异常，优雅降级放行入库"
            );
            Ok(())
        }
    }
}

fn evaluate_liveness_http_response(
    platform: &str,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<(), String> {
    if status == 401 || status == 403 {
        return Err(format!(
            "尚未完成登录校验（{platform} 上游返回 HTTP {status}），等待页面完成登录"
        ));
    }
    let auth_err = match platform {
        "catpaw" => catpaw::classify_catpaw_error(platform, status, body),
        "raccoon" => raccoon::classify_raccoon_error(platform, status, body),
        "loomy" => loomy::classify_loomy_error(platform, status, body),
        "quwork" => quwork::classify_quwork_error(platform, status, body),
        "workbuddy" => workbuddy::classify_workbuddy_error(platform, status, body),
        _ => None,
    };
    if let Some(err) = auth_err.filter(|e| e.kind == UpstreamKind::Auth) {
        return Err(format!(
            "尚未完成登录校验（{}），等待页面完成登录",
            err.message
        ));
    }
    if (200..500).contains(&status) {
        if is_html_liveness_response(content_type, body) {
            return Err(format!(
                "尚未完成登录校验（{platform} 上游返回 HTTP {status} HTML 登录页而非 JSON 响应），等待页面完成登录"
            ));
        }
        if let Some((code, msg)) = detect_json_nonzero_error_code(body) {
            let detail = msg
                .map(|m| format!("code={code}, {m}"))
                .unwrap_or_else(|| format!("code={code}"));
            return Err(format!(
                "尚未完成登录校验（{platform} 上游返回 HTTP {status} 非零业务码 {detail}），等待页面完成登录"
            ));
        }
    }
    if !(200..300).contains(&status) {
        tracing::warn!(
            platform = %platform,
            status,
            "WebView 轻量探活返回非 2xx（非鉴权错误），优雅降级放行入库"
        );
    }
    Ok(())
}

fn extract_jwt_sub(raw_token: &str) -> Option<String> {
    let token = raw_token
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| raw_token.trim().strip_prefix("bearer "))
        .unwrap_or(raw_token.trim())
        .trim();
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    let val: Value = serde_json::from_slice(&decoded).ok()?;
    for key in ["sub", "user_id", "userId", "uid"] {
        if let Some(v) = val.get(key) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            if let Some(n) = v.as_i64() {
                return Some(n.to_string());
            }
            if let Some(n) = v.as_u64() {
                return Some(n.to_string());
            }
        }
    }
    None
}

fn extract_platform_identity(platform: &str, payload: &str, base_url: &str) -> Option<String> {
    match platform {
        "catpaw" => catpaw::extract_account_identity(payload).map(|id| format!("catpaw:{id}")),
        "raccoon" => raccoon::extract_account_identity(payload)
            .or_else(|| {
                let c = raccoon::RaccoonCredentials::parse(payload);
                extract_jwt_sub(&c.access_token)
            })
            .map(|id| format!("raccoon:{id}")),
        "loomy" => loomy::extract_account_identity(payload).map(|id| format!("loomy:{id}")),
        "quwork" => quwork::extract_account_identity(payload).map(|id| format!("quwork:{id}")),
        "workbuddy" => {
            workbuddy::extract_account_identity(payload).map(|id| format!("workbuddy:{id}"))
        }
        "trae" => trae::extract_account_identity(payload)
            .or_else(|| {
                let c = trae::TraeCredentials::parse_with_base_url(payload, base_url).ok()?;
                c.user_id
                    .as_deref()
                    .or(c.email.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| extract_jwt_sub(&c.token))
            })
            .map(|id| format!("trae:{id}")),
        "codearts" => {
            codearts::extract_account_identity(payload).map(|id| format!("codearts:{id}"))
        }
        "iflow" => iflow::extract_account_identity(payload).map(|id| format!("iflow:{id}")),
        "opencode-zen" => {
            opencode_zen::extract_account_identity(payload).map(|id| format!("opencode-zen:{id}"))
        }
        "bailian-coding" => bailian_coding::extract_account_identity(payload)
            .map(|id| format!("bailian-coding:{id}")),
        "qwen-code" => {
            qwen_code::extract_account_identity(payload).map(|id| format!("qwen-code:{id}"))
        }
        _ => None,
    }
}

fn disambiguate_provider_name(existing_names: &[String], base: &str) -> String {
    let trimmed = base.trim();
    let used: HashSet<String> = existing_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    if !trimmed.is_empty() && !used.contains(&trimmed.to_ascii_lowercase()) {
        return trimmed.to_string();
    }
    for n in 2usize..=10_000 {
        let candidate = format!("{trimmed}-{n}");
        if !used.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    format!("{trimmed}-{}", &Uuid::new_v4().simple().to_string()[..6])
}

fn is_transient_unauthenticated_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    err_msg.contains("尚未完成登录")
        || err_msg.contains("尚未完成校验")
        || err_msg.contains("等待页面完成登录")
        || err_msg.contains("未登录")
        || err_msg.contains("尚未就绪")
        || err_msg.contains("未检测到有效的")
        || err_msg.contains("登录已过期")
        || lower.contains("http 401")
        || lower.contains("http 403")
        || lower.contains("error_code=13")
        || lower.contains("code=13")
        || lower.contains("code=710012001")
}

/// 统一处理捕获凭据校验/落库错误：
/// - 始终使用 `tracing::warn!` 记录并把可读中文诊断同步至前端状态栏；
/// - 属于未完成登录的瞬态未认证态时继续等待页面完成登录；
/// - 属于真实入库/解析/校验故障且连续重复达到 [`MAX_CONSECUTIVE_SAVE_ERRORS`] 次时，
///   终止轮询并转为 `"failed"` 暴露真实错误，杜绝静默死循环。
///
/// 返回 `true` 表示会话已终态（应立即退出轮询任务）。
fn handle_save_credential_error(
    app: &AppHandle,
    session_id: &str,
    platform: &str,
    err_msg: &str,
) -> bool {
    tracing::warn!(
        platform = %platform,
        session_id = %session_id,
        reason = %err_msg,
        "WebView 捕获凭据校验或入库失败"
    );

    if is_transient_unauthenticated_error(err_msg) {
        let _ = update_and_emit(app, session_id, |s| {
            if s.is_terminal() {
                return false;
            }
            s.consecutive_save_errors = 0;
            s.view.status = "open".into();
            s.view.message = format!("等待页面完成登录认证：{err_msg}");
            true
        });
        return false;
    }

    let mut reached_limit: Option<u32> = None;
    let _ = update_and_emit(app, session_id, |s| {
        if s.is_terminal() {
            return false;
        }
        s.consecutive_save_errors = s.consecutive_save_errors.saturating_add(1);
        let count = s.consecutive_save_errors;
        if count >= MAX_CONSECUTIVE_SAVE_ERRORS {
            reached_limit = Some(count);
            return false;
        }
        s.view.status = "capturing".into();
        s.view.message =
            format!("凭据入库重试中（{count}/{MAX_CONSECUTIVE_SAVE_ERRORS}）：{err_msg}");
        true
    });

    if let Some(count) = reached_limit {
        finalize_session(
            app,
            session_id,
            "failed",
            format!("登录凭据入库失败（连续失败 {count} 次）：{err_msg}"),
            None,
            None,
            None,
            false,
        );
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn upsert_identity_pool_provider(
    state: &AppState,
    platform: &str,
    format: ApiFormat,
    default_prefix: &str,
    base_url: &str,
    website: &str,
    seed_models: &[&str],
    cleaned_secret: String,
    account_name: Option<&str>,
    suggested_name: Option<&str>,
    proxy_node_id: Option<&str>,
    auto_pin_machine_id: bool,
    activity_msg: String,
) -> Result<(String, String), String> {
    let existing = key_providers::list(&state.db).unwrap_or_default();
    let existing_names: Vec<String> = existing.iter().map(|p| p.name.clone()).collect();
    let incoming_id = extract_platform_identity(platform, &cleaned_secret, base_url);
    let custom_name = account_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let fallback_suggested = suggested_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // 严格按同平台（ApiFormat）+ 同账号身份匹配才原地更新；绝不按跨平台同名直接覆写已有不同账号！
    let mut matched_same_account = None;
    if let Some(ref target_id) = incoming_id {
        for p in &existing {
            if p.api_format != format {
                continue;
            }
            if let Ok(secret) = key_providers::load_key(state.secrets.as_ref(), &p.id) {
                if extract_platform_identity(platform, secret.expose(), &p.base_url).as_deref()
                    == Some(target_id.as_str())
                {
                    matched_same_account = Some(p.clone());
                    break;
                }
            }
        }
    }

    let (name, existing_id, mut models, enabled) = if let Some(matched) = matched_same_account {
        let chosen_name = match custom_name {
            Some(ref custom) if custom.eq_ignore_ascii_case(&matched.name) => matched.name.clone(),
            Some(ref custom) => {
                let collides_other = existing
                    .iter()
                    .any(|p| p.id != matched.id && p.name.trim().eq_ignore_ascii_case(custom));
                if collides_other {
                    matched.name.clone()
                } else {
                    custom.clone()
                }
            }
            None => matched.name.clone(),
        };
        (
            chosen_name,
            Some(matched.id),
            matched.models,
            matched.enabled,
        )
    } else {
        let chosen_name = match custom_name {
            Some(custom) => disambiguate_provider_name(&existing_names, &custom),
            None => match fallback_suggested {
                Some(suggested) => disambiguate_provider_name(&existing_names, &suggested),
                None => provider::next_unused_pool_name(&existing, default_prefix),
            },
        };
        (chosen_name, None, Vec::new(), true)
    };

    for m in seed_models {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: existing_id,
        name: name.clone(),
        website: Some(website.to_string()),
        base_url: base_url.to_string(),
        api_format: format,
        auth_field: AuthField::AuthToken,
        api_key: Some(cleaned_secret),
        models,
        enabled: Some(enabled),
    };
    let saved =
        key_providers::save(&state.db, state.secrets.as_ref(), input).map_err(|e| e.message)?;

    let _ = state.gateway.apply_account_isolation(
        platform,
        &saved.id,
        &saved.name,
        proxy_node_id,
        auto_pin_machine_id,
    );
    state.gateway.platform_forget(platform, &saved.name);
    state.gateway.platform_forget("provider", &saved.name);
    activity::info(&state.db, "accounts", Some(&saved.name), activity_msg);

    Ok((saved.id, saved.name))
}

#[derive(Debug, PartialEq, Eq)]
enum IflowExchangeOutcome {
    Success {
        api_key: String,
        expire_time: Option<i64>,
    },
    Unauthenticated(String),
    MethodNotAllowed(String),
    Transient(String),
}

fn strip_cookie_quotes_local(raw: &str) -> String {
    let t = raw.trim();
    t.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(t)
        .trim()
        .to_string()
}

fn strip_bearer_local(raw: &str) -> String {
    let t = raw.trim();
    match t.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => t[7..].trim().to_string(),
        _ => t.to_string(),
    }
}

fn is_cookie_deletion_local(raw_set_cookie: &str) -> bool {
    let lower = raw_set_cookie.to_ascii_lowercase();
    let Some(first) = raw_set_cookie.split(';').next() else {
        return true;
    };
    let Some((_, val)) = first.split_once('=') else {
        return true;
    };
    if strip_cookie_quotes_local(val).is_empty() {
        return true;
    }
    lower.contains("max-age=0")
        || lower.contains("max-age=-")
        || lower.contains("expires=thu, 01 jan 1970")
}

fn extract_iflow_rotated_bx_auth(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut rotated = None;
    for hv in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(sc) = hv.to_str() else {
            continue;
        };
        if is_cookie_deletion_local(sc) {
            continue;
        }
        let Some(first) = sc.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("BXAuth") {
            let val = strip_cookie_quotes_local(v);
            if !val.is_empty() && !val.contains(['\r', '\n']) {
                rotated = Some(val);
            }
        }
    }
    rotated
}

fn merge_iflow_cookie_header(existing_cookie: Option<&str>, bx_auth: &str) -> String {
    let bx_pair = format!("BXAuth={bx_auth}");
    match existing_cookie.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => provider::merge_cookie_header(existing, std::slice::from_ref(&bx_pair))
            .unwrap_or_else(|| {
                existing
                    .strip_prefix("Cookie:")
                    .or_else(|| existing.strip_prefix("cookie:"))
                    .unwrap_or(existing)
                    .trim()
                    .to_string()
            }),
        None => bx_pair,
    }
}

fn parse_iflow_expire_time(val: &Value) -> Option<i64> {
    let probe = serde_json::json!({ "expire_time": val }).to_string();
    iflow::IflowCredentials::parse(&probe).expire_time
}

fn parse_iflow_exchange_response(
    status: u16,
    content_type: &str,
    body: &str,
) -> IflowExchangeOutcome {
    if matches!(status, 401 | 403) {
        return IflowExchangeOutcome::Unauthenticated(format!(
            "BXAuth Cookie 已失效（HTTP {status}）"
        ));
    }
    if matches!(status, 404 | 405) {
        return IflowExchangeOutcome::MethodNotAllowed(format!("iFlow 换票接口返回 HTTP {status}"));
    }
    if status == 429 || status >= 500 {
        return IflowExchangeOutcome::Transient(format!(
            "iFlow 换票接口暂时不可用（HTTP {status}）"
        ));
    }
    if is_html_liveness_response(content_type, body) {
        return if (200..400).contains(&status) {
            IflowExchangeOutcome::Unauthenticated("iFlow 换票接口返回 HTML 登录页".into())
        } else {
            IflowExchangeOutcome::Transient(format!(
                "iFlow 换票接口返回 HTML 异常页（HTTP {status}）"
            ))
        };
    }
    let trimmed = body.trim().trim_start_matches('\u{feff}').trim();
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return if (200..300).contains(&status) {
            IflowExchangeOutcome::Unauthenticated(format!(
                "iFlow 换票响应非合法 JSON（HTTP {status}）"
            ))
        } else {
            IflowExchangeOutcome::Transient(format!("iFlow 换票响应非合法 JSON（HTTP {status}）"))
        };
    };

    let msg = v
        .get("message")
        .or_else(|| v.get("msg"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知错误");

    if let Some(code_val) = v.get("code") {
        let numeric_code = code_val
            .as_i64()
            .or_else(|| code_val.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
        let code_ok = match code_val {
            Value::Number(n) => matches!(n.as_i64(), Some(0 | 200)),
            Value::String(s) => {
                let t = s.trim();
                t.is_empty() || t == "0" || t == "200" || t.eq_ignore_ascii_case("ok")
            }
            Value::Null => true,
            _ => false,
        };
        if !code_ok {
            return match numeric_code {
                Some(404 | 405) => IflowExchangeOutcome::MethodNotAllowed(format!(
                    "iFlow 换票失败（code={code_val}）：{msg}"
                )),
                Some(429 | 500..=599) => IflowExchangeOutcome::Transient(format!(
                    "iFlow 换票暂时失败（code={code_val}）：{msg}"
                )),
                Some(401 | 403) => IflowExchangeOutcome::Unauthenticated(format!(
                    "iFlow 换票鉴权未通过（code={code_val}）：{msg}"
                )),
                _ if (200..400).contains(&status) => IflowExchangeOutcome::Unauthenticated(
                    format!("iFlow 换票未完成（code={code_val}）：{msg}"),
                ),
                _ => IflowExchangeOutcome::Transient(format!(
                    "iFlow 换票异常（HTTP {status}, code={code_val}）：{msg}"
                )),
            };
        }
    }

    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return if (200..400).contains(&status) {
            IflowExchangeOutcome::Unauthenticated(format!("iFlow 换票失败：{msg}"))
        } else {
            IflowExchangeOutcome::Transient(format!("iFlow 换票暂时失败（HTTP {status}）：{msg}"))
        };
    }

    let scope = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
    let api_key = ["apiKey", "api_key", "key"].into_iter().find_map(|k| {
        scope
            .get(k)
            .or_else(|| v.get(k))
            .and_then(Value::as_str)
            .map(strip_bearer_local)
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
    });
    let expire_time = ["expireTime", "expire_time", "expiresAt", "expires_at"]
        .into_iter()
        .find_map(|k| scope.get(k).or_else(|| v.get(k)))
        .and_then(parse_iflow_expire_time);

    match api_key {
        Some(api_key) => IflowExchangeOutcome::Success {
            api_key,
            expire_time,
        },
        None if (200..300).contains(&status) => IflowExchangeOutcome::Unauthenticated(format!(
            "iFlow 换票响应缺少 apiKey（HTTP {status}）"
        )),
        None => {
            IflowExchangeOutcome::Transient(format!("iFlow 换票响应缺少 apiKey（HTTP {status}）"))
        }
    }
}

async fn exchange_iflow_bx_auth_for_webview(
    client: &reqwest::Client,
    bx_auth: &str,
    existing_cookie: Option<&str>,
    exchange_url: &str,
    session_scope: &str,
) -> Result<(String, Option<i64>, Option<String>), String> {
    let cookie_header = merge_iflow_cookie_header(existing_cookie, bx_auth);
    let session_id = iflow::deterministic_session_id(session_scope);
    let mut last_err: Option<String> = None;

    for (idx, method) in [reqwest::Method::GET, reqwest::Method::POST]
        .into_iter()
        .enumerate()
    {
        let mut req = client
            .request(method.clone(), exchange_url)
            .timeout(Duration::from_secs(15))
            .header("User-Agent", iflow::IFLOW_USER_AGENT)
            .header("Accept", "application/json")
            .header("session-id", &session_id)
            .header("Cookie", &cookie_header);
        if method == reqwest::Method::POST {
            req = req.header("Content-Type", "application/json").body("{}");
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("iFlow BXAuth 换票网络请求失败：{e}"))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let content_type = headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.text().await.unwrap_or_default();

        match parse_iflow_exchange_response(status, &content_type, &body) {
            IflowExchangeOutcome::Success {
                api_key,
                expire_time,
            } => {
                let rotated_bx = extract_iflow_rotated_bx_auth(&headers);
                return Ok((api_key, expire_time, rotated_bx));
            }
            IflowExchangeOutcome::MethodNotAllowed(msg) => {
                last_err = Some(msg);
                if idx == 0 {
                    continue;
                }
                return Err(last_err.unwrap_or_default());
            }
            IflowExchangeOutcome::Unauthenticated(msg) => {
                if idx == 0 && (200..300).contains(&status) {
                    last_err = Some(format!("尚未完成登录校验（{msg}），等待页面完成登录"));
                    continue;
                }
                return Err(format!("尚未完成登录校验（{msg}），等待页面完成登录"));
            }
            IflowExchangeOutcome::Transient(msg) => {
                return Err(msg);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| "iFlow BXAuth 换票失败".into()))
}

#[allow(clippy::too_many_arguments)]
async fn save_captured_credential(
    state: &AppState,
    platform: &str,
    realm: Option<&str>,
    account_name: Option<&str>,
    proxy_node_id: Option<&str>,
    proxy_url: Option<&str>,
    auto_pin_machine_id: bool,
    payload: &str,
) -> Result<(String, String, String), String> {
    if platform == "doubao" {
        let saved = doubao::complete_webview_cookie_login_with_origin(
            &state.db,
            &state.secrets,
            doubao::DEFAULT_ORIGIN,
            payload,
            account_name,
            proxy_url,
            auto_pin_machine_id,
        )
        .await?;
        let _ = state.gateway.apply_account_isolation(
            "doubao",
            &saved.provider_id,
            &saved.name,
            proxy_node_id,
            auto_pin_machine_id,
        );
        state.gateway.platform_forget("doubao", &saved.name);
        state.gateway.platform_forget("provider", &saved.name);
        activity::info(
            &state.db,
            "accounts",
            Some(&saved.name),
            "已通过隔离窗口登录并入库豆包账号",
        );
        let msg = if saved.verified {
            format!("豆包隔离登录成功，已校验并入库「{}」", saved.name)
        } else {
            format!("豆包隔离登录成功，已入库「{}」", saved.name)
        };
        return Ok((saved.provider_id, saved.name, msg));
    }

    let intl = is_intl_realm(realm);
    let (format, default_prefix, base_url, website, seed_models, cleaned_secret): (
        ApiFormat,
        &str,
        &str,
        &str,
        &[&str],
        String,
    ) = match platform {
        "catpaw" => {
            catpaw::CatpawCredentials::parse(payload)?;
            (
                ApiFormat::Catpaw,
                "美团 CatPaw",
                catpaw::DEFAULT_BASE_URL,
                catpaw::WEBSITE,
                catpaw::SEED_MODELS,
                payload.trim().to_string(),
            )
        }
        "raccoon" => {
            let parsed = raccoon::RaccoonCredentials::parse(payload);
            if parsed.access_token.is_empty() && parsed.refresh_token.is_none() {
                return Err("未提取到有效的小浣熊令牌".into());
            }
            (
                ApiFormat::Raccoon,
                "商汤小浣熊",
                raccoon::DEFAULT_BASE_URL,
                raccoon::ORIGIN,
                raccoon::SEED_MODELS,
                parsed.to_stored_json(),
            )
        }
        "loomy" => {
            let parsed = loomy::LoomyCredentials::parse(payload);
            if parsed.session.is_empty() {
                return Err("未提取到有效的 Loomy 会话令牌".into());
            }
            (
                ApiFormat::Loomy,
                "Loomy",
                loomy::DEFAULT_BASE_URL,
                loomy::WEBSITE,
                loomy::SEED_MODELS,
                payload.trim().to_string(),
            )
        }
        "quwork" => {
            let parsed = quwork::QuworkCredentials::parse(payload);
            if parsed.llm_key.is_empty() {
                return Err("未提取到有效的 QuWork 令牌".into());
            }
            (
                ApiFormat::Quwork,
                "QuWork",
                quwork::DEFAULT_BASE_URL,
                quwork::WEBSITE,
                quwork::SEED_MODELS,
                payload.trim().to_string(),
            )
        }
        "iflow" => {
            let mut parsed = iflow::IflowCredentials::parse(payload);
            let has_key = parsed
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let has_bx = parsed.effective_bx_auth().is_some();
            if !has_key && !has_bx {
                return Err("未提取到有效的 iFlow BXAuth Cookie 或 API Key".into());
            }
            if !has_key && has_bx {
                let client = build_liveness_client(proxy_url)?;
                let bx = parsed.effective_bx_auth().unwrap_or_default();
                let scope_hash = Uuid::new_v5(&Uuid::NAMESPACE_DNS, bx.as_bytes())
                    .simple()
                    .to_string();
                let exchange_url = iflow::exchange_url_for_base_url(Some(iflow::DEFAULT_BASE_URL));
                let (api_key, expire_time, rotated_bx) = exchange_iflow_bx_auth_for_webview(
                    &client,
                    &bx,
                    parsed.cookie.as_deref(),
                    &exchange_url,
                    &format!("webview-iflow:{scope_hash}"),
                )
                .await?;
                parsed.api_key = Some(api_key);
                if expire_time.is_some() {
                    parsed.expire_time = expire_time;
                }
                if let Some(rot) = rotated_bx {
                    parsed.bx_auth = Some(rot.clone());
                    parsed.cookie = Some(merge_iflow_cookie_header(parsed.cookie.as_deref(), &rot));
                }
            }
            (
                ApiFormat::Iflow,
                iflow::LOCAL_PROVIDER_NAME,
                iflow::DEFAULT_BASE_URL,
                iflow::WEBSITE_URL,
                iflow::DEFAULT_MODELS,
                parsed.to_stored_json(),
            )
        }
        "opencode-zen" => {
            let parsed = opencode_zen::OpencodeZenCredentials::parse(payload);
            if parsed
                .api_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty())
            {
                return Err("未提取到有效的 OpenCode Zen oc_sk_ 密钥或会话令牌".into());
            }
            (
                ApiFormat::OpencodeZen,
                opencode_zen::LOCAL_PROVIDER_NAME,
                opencode_zen::DEFAULT_BASE_URL,
                opencode_zen::WEBSITE_URL,
                opencode_zen::DEFAULT_MODELS,
                parsed.to_stored_secret(),
            )
        }
        "bailian-coding" => {
            let mut parsed = bailian_coding::BailianCodingCredentials::parse(payload);
            if !parsed
                .api_key
                .as_deref()
                .is_some_and(bailian_coding::is_coding_plan_key)
            {
                return Err("未提取到有效的阿里云百炼 Coding Plan sk-sp- 密钥".into());
            }
            let (region, base) = if intl {
                ("intl", bailian_coding::DEFAULT_BASE_URL_INTL)
            } else {
                ("cn", bailian_coding::DEFAULT_BASE_URL_CN)
            };
            if parsed.region.is_none() {
                parsed.region = Some(region.to_string());
            }
            if parsed.base_url.is_none() {
                parsed.base_url = Some(base.to_string());
            }
            (
                ApiFormat::BailianCoding,
                bailian_coding::LOCAL_PROVIDER_NAME,
                base,
                bailian_coding::WEBSITE_URL,
                bailian_coding::DEFAULT_MODELS,
                parsed.to_stored_json(),
            )
        }
        "workbuddy" => {
            let parsed = workbuddy::WorkBuddyCredentials::parse(payload);
            if parsed.access_token.is_empty() && parsed.refresh_token.is_none() {
                return Err("未提取到有效的 WorkBuddy 令牌".into());
            }
            let (base, site) = if intl {
                (WORKBUDDY_DEFAULT_BASE_URL_INTL, "https://www.workbuddy.ai")
            } else {
                (WORKBUDDY_DEFAULT_BASE_URL_CN, "https://www.workbuddy.cn")
            };
            (
                ApiFormat::Workbuddy,
                "WorkBuddy",
                base,
                site,
                workbuddy::seed_models_for_base_url(base),
                parsed.to_stored_json(),
            )
        }
        "trae" => {
            let (base, site, models) = if intl {
                (
                    trae::DEFAULT_INTL_BASE_URL,
                    trae::WEBSITE_INTL,
                    trae::INTL_SEED_MODELS,
                )
            } else {
                (
                    trae::DEFAULT_CN_BASE_URL,
                    trae::WEBSITE_CN,
                    trae::CN_SEED_MODELS,
                )
            };
            let trimmed = payload.trim();
            trae::TraeCredentials::parse_with_base_url(trimmed, base).map_err(|e| e.message)?;
            (
                ApiFormat::Trae,
                if intl { "Trae Global" } else { "Trae CN" },
                base,
                site,
                models,
                trimmed.to_string(),
            )
        }
        other => return Err(format!("不支持自动入库的平台：{other}")),
    };

    let should_check_liveness = platform != "iflow"
        || iflow::IflowCredentials::parse(&cleaned_secret)
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if should_check_liveness {
        verify_captured_credential_liveness(platform, realm, &cleaned_secret, proxy_url).await?;
    }

    let (saved_id, saved_name) = upsert_identity_pool_provider(
        state,
        platform,
        format,
        default_prefix,
        base_url,
        website,
        seed_models,
        cleaned_secret,
        account_name,
        None,
        proxy_node_id,
        auto_pin_machine_id,
        format!("已通过隔离窗口登录并入库 {default_prefix} 账号"),
    )?;

    Ok((
        saved_id,
        saved_name.clone(),
        format!("{default_prefix} 隔离登录成功，已自动入库「{saved_name}」"),
    ))
}

// ---------- 本机回环 OAuth 端口绑定、回调监听与换票入池 ----------

#[derive(Clone)]
enum LoopbackFlow {
    Trae(trae::TraeOAuthStart),
    CodeArts(codearts::CodeArtsOAuthStart),
    Raccoon(raccoon::RaccoonOAuthStart),
}

enum PreparedOAuth {
    None,
    Workbuddy {
        start: workbuddy::WorkBuddyOAuthStart,
        surface_label: &'static str,
    },
    Loopback {
        listener: TcpListener,
        port: u16,
        callback_path: &'static str,
        flow: LoopbackFlow,
    },
}

async fn bind_trae_loopback_listener() -> Result<(TcpListener, u16), String> {
    for addr in ["127.0.0.1:1024", "127.0.0.1:18080", "127.0.0.1:0"] {
        if let Ok(listener) = TcpListener::bind(addr).await {
            if let Ok(local) = listener.local_addr() {
                return Ok((listener, local.port()));
            }
        }
    }
    Err("无法绑定 Trae 本地 OAuth 回调监听端口".into())
}

async fn bind_codearts_loopback_listener() -> Result<(TcpListener, u16), String> {
    for _ in 0..20 {
        if let Ok(listener) = TcpListener::bind("127.0.0.1:0").await {
            if let Ok(local) = listener.local_addr() {
                if local.port() >= 10_000 {
                    return Ok((listener, local.port()));
                }
            }
        }
    }
    for port in 18_400u16..=18_500u16 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            return Ok((listener, port));
        }
    }
    Err("无法绑定 CodeArts 本地 OAuth 回调监听端口（要求端口 >= 10000）".into())
}

async fn bind_ephemeral_loopback_listener() -> Result<(TcpListener, u16), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("无法绑定本地 OAuth 回调监听端口：{e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取本地 OAuth 回调端口失败：{e}"))?
        .port();
    Ok((listener, port))
}

fn is_loopback_callback_url(raw_url: &str, expected_port: u16, expected_path: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    if !matches!(parsed.host_str(), Some("127.0.0.1") | Some("localhost")) {
        return false;
    }
    if parsed.port() != Some(expected_port) {
        return false;
    }
    parsed.path().trim_end_matches('/') == expected_path.trim_end_matches('/')
}

fn parse_http_request_line(raw_head: &str) -> Option<(String, String)> {
    let first_line = raw_head.split("\r\n").next()?.trim();
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    Some((method, target))
}

fn extract_request_target_path(target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        if let Ok(parsed) = Url::parse(target) {
            return parsed.path().trim_end_matches('/').to_string();
        }
    }
    target
        .split(['?', '#'])
        .next()
        .unwrap_or(target)
        .trim_end_matches('/')
        .to_string()
}

/// 在已绑定的本地回环 TCP 监听器上等待单次匹配 `expected_path` 的 OAuth 回调请求：
/// - `OPTIONS` 预检返回 `204` + CORS 允许头并继续等待；
/// - 其他路径（如 `/favicon.ico`）返回 `404` 并继续等待；
/// - 命中 `expected_path` 返回中文 HTML `"授权成功，正在自动入池…"` 并输出完整回调 URL。
async fn wait_loopback_callback(
    listener: TcpListener,
    port: u16,
    expected_path: &str,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let normalized_expected = expected_path.trim_end_matches('/');

    loop {
        if cancelled.load(Ordering::SeqCst) {
            return None;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let accept_res = tokio::time::timeout(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_secs(1)),
            listener.accept(),
        )
        .await;
        let Ok(accepted) = accept_res else {
            continue;
        };
        let (mut stream, _) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!(error = %err, "本机回环回调监听器 accept 遇到瞬态错误，继续等待");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };

        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 2048];
        let read_ok = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if find_crlf_crlf(&buf).is_some()
                            || buf.windows(2).any(|w| w == b"\r\n")
                            || buf.len() >= 32 * 1024
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .await;
        if read_ok.is_err() || buf.is_empty() {
            continue;
        }

        let head = String::from_utf8_lossy(&buf);
        let Some((method, target)) = parse_http_request_line(&head) else {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        };

        if method.eq_ignore_ascii_case("OPTIONS") {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.shutdown().await;
            continue;
        }

        let target_path = extract_request_target_path(&target);

        if target_path == normalized_expected {
            let body = LOOPBACK_SUCCESS_HTML.as_bytes();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(body).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;

            let full_url = if target.starts_with("http://") || target.starts_with("https://") {
                target
            } else if target.starts_with('/') {
                format!("http://127.0.0.1:{port}{target}")
            } else {
                format!("http://127.0.0.1:{port}/{target}")
            };
            return Some(full_url);
        }

        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        let _ = stream.shutdown().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_loopback_oauth_session(
    app: AppHandle,
    session_id: String,
    platform: String,
    flow: LoopbackFlow,
    callback_url: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    proxy_url: Option<String>,
    auto_pin_machine_id: bool,
) {
    let _ = update_and_emit(&app, &session_id, |s| {
        if s.is_terminal() {
            return false;
        }
        s.view.status = "capturing".into();
        s.view.message = "已捕获官方授权回调，正在兑换令牌并写入号池…".into();
        true
    });

    let state: State<'_, AppState> = app.state();
    let result: Result<(String, String, String), String> =
        match flow {
            LoopbackFlow::Trae(start) => {
                async {
                    let creds = trae::complete_oauth_callback(
                        &start,
                        &callback_url,
                        proxy_url.as_deref(),
                        None,
                    )
                    .await
                    .map_err(|e| e.message)?;
                    let stored_json = creds.to_stored_json();
                    let base_url = creds.default_base_url();
                    let website = creds.default_website();
                    let seed_models = creds.seed_models();
                    let default_prefix = match (creds.is_cn(), creds.is_solo()) {
                        (true, false) => "Trae CN",
                        (true, true) => "Trae SOLO CN",
                        (false, false) => "Trae Global",
                        (false, true) => "Trae SOLO Global",
                    };
                    let surface_label = if creds.is_solo() {
                        "Trae SOLO"
                    } else {
                        "Trae IDE"
                    };
                    let suggested = creds
                        .email
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|em| format!("{default_prefix} ({em})"));
                    let (id, name) = upsert_identity_pool_provider(
                &state,
                "trae",
                ApiFormat::Trae,
                default_prefix,
                base_url,
                website,
                seed_models,
                stored_json,
                account_name.as_deref(),
                suggested.as_deref(),
                proxy_node_id.as_deref(),
                auto_pin_machine_id,
                format!("已通过官方回环 OAuth 授权入库 {default_prefix} 账号（{surface_label}）"),
            )?;
                    Ok((
                        id,
                        name.clone(),
                        format!("已通过官方授权入池（{surface_label}）：「{name}」"),
                    ))
                }
                .await
            }
            LoopbackFlow::CodeArts(start) => {
                async {
                    let creds = codearts::complete_oauth_callback(
                        &start,
                        &callback_url,
                        proxy_url.as_deref(),
                        None,
                    )
                    .await
                    .map_err(|e| e.message)?;
                    let stored_json = serde_json::to_string(&creds)
                        .map_err(|e| format!("序列化 CodeArts 凭证失败：{e}"))?;
                    let (id, name) = upsert_identity_pool_provider(
                        &state,
                        "codearts",
                        ApiFormat::Codearts,
                        codearts::LOCAL_PROVIDER_NAME,
                        codearts::DEFAULT_BASE_URL,
                        codearts::WEBSITE,
                        codearts::SEED_MODELS,
                        stored_json,
                        account_name.as_deref(),
                        None,
                        proxy_node_id.as_deref(),
                        auto_pin_machine_id,
                        "已通过官方 PKCE + ES256 DPoP 授权入库华为云 CodeArts 账号".into(),
                    )?;
                    Ok((
                        id,
                        name.clone(),
                        format!("已通过华为云 CodeArts 官方授权入池：「{name}」"),
                    ))
                }
                .await
            }
            LoopbackFlow::Raccoon(start) => {
                async {
                    let creds = raccoon::complete_loopback_oauth(
                        &callback_url,
                        &start.state,
                        proxy_url.as_deref(),
                        None,
                    )
                    .await
                    .map_err(|e| e.message)?;
                    let stored_json = creds.to_stored_json();
                    let (id, name) = upsert_identity_pool_provider(
                        &state,
                        "raccoon",
                        ApiFormat::Raccoon,
                        "商汤小浣熊",
                        raccoon::DEFAULT_BASE_URL,
                        raccoon::ORIGIN,
                        raccoon::SEED_MODELS,
                        stored_json,
                        account_name.as_deref(),
                        None,
                        proxy_node_id.as_deref(),
                        auto_pin_machine_id,
                        "已通过官方桌面端回环 OAuth 授权入库商汤小浣熊账号".into(),
                    )?;
                    Ok((
                        id,
                        name.clone(),
                        format!("已通过商汤小浣熊官方授权入池：「{name}」"),
                    ))
                }
                .await
            }
        };

    match result {
        Ok((id, name, msg)) => {
            finalize_session(
                &app,
                &session_id,
                "completed",
                msg,
                Some(id),
                Some(name),
                None,
                true,
            );
        }
        Err(err_msg) => {
            tracing::warn!(
                platform = %platform,
                session_id = %session_id,
                reason = %err_msg,
                "WebView 本机回环 OAuth 换票或入库失败"
            );
            finalize_session(
                &app,
                &session_id,
                "failed",
                format!("官方授权换票失败：{err_msg}"),
                None,
                None,
                None,
                true,
            );
        }
    }
}

fn is_workbuddy_fatal_poll_error(msg: &str) -> bool {
    msg.contains("12005")
        || msg.contains("11212")
        || msg.contains("11216")
        || msg.contains("state 不能为空")
}

fn is_oauth_callback_url(platform: &str, raw_url: &str) -> bool {
    match platform {
        "chatgpt" => {
            raw_url.starts_with("http://localhost:1455/")
                || raw_url.starts_with("http://127.0.0.1:1455/")
        }
        "claude" => {
            raw_url.starts_with("http://localhost:54545/")
                || raw_url.starts_with("http://127.0.0.1:54545/")
        }
        "antigravity" => {
            raw_url.starts_with("http://localhost:51121/")
                || raw_url.starts_with("http://127.0.0.1:51121/")
        }
        "kiro" => raw_url.starts_with("kiro://"),
        _ => false,
    }
}

// ---------- Tauri IPC 命令 ----------

/// 启动一次隔离 WebView 登录会话（跨平台 macOS WKWebView + Windows WebView2）。
#[tauri::command]
pub async fn webview_login_start(
    app: AppHandle,
    state: State<'_, AppState>,
    req: WebviewLoginStartRequest,
) -> aetherhub_core::Result<WebviewLoginStatusView> {
    let platform = normalize_platform(&req.platform);
    let mut spec = resolve_platform_spec(&req, &platform).map_err(AppError::invalid)?;

    let (resolved_node_id, resolved_proxy_url) = super::accounts::resolve_login_proxy(
        &state,
        req.proxy_node_id.clone(),
        "打开隔离登录窗口",
    )?;

    let realm = req
        .realm
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let realm_str = if is_intl_realm(realm.as_deref()) {
        "intl"
    } else {
        "cn"
    };
    let client_surface = req
        .client_surface
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let prepared_oauth = match platform.as_str() {
        "workbuddy" => {
            let surface = normalize_workbuddy_client_surface(client_surface.as_deref());
            let surface_label = workbuddy_surface_label(&surface);
            let wb_start = workbuddy::start_oauth_login(
                realm_str,
                Some(&surface),
                resolved_proxy_url.as_deref(),
                None,
            )
            .await?;
            spec.start_url = wb_start.auth_url.clone();
            PreparedOAuth::Workbuddy {
                start: wb_start,
                surface_label,
            }
        }
        "trae" => {
            let (listener, port) = bind_trae_loopback_listener()
                .await
                .map_err(AppError::internal)?;
            let trae_start = trae::prepare_oauth_login(
                realm.as_deref().unwrap_or(realm_str),
                client_surface.as_deref(),
                port,
            )?;
            spec.start_url = trae_start.authorize_url.clone();
            PreparedOAuth::Loopback {
                listener,
                port,
                callback_path: "/authorize",
                flow: LoopbackFlow::Trae(trae_start),
            }
        }
        "codearts" => {
            let (listener, port) = bind_codearts_loopback_listener()
                .await
                .map_err(AppError::internal)?;
            let ca_start = codearts::prepare_oauth_login(port)?;
            spec.start_url = ca_start.authorize_url.clone();
            PreparedOAuth::Loopback {
                listener,
                port,
                callback_path: "/oauth/callback",
                flow: LoopbackFlow::CodeArts(ca_start),
            }
        }
        "raccoon" => {
            let (listener, port) = bind_ephemeral_loopback_listener()
                .await
                .map_err(AppError::internal)?;
            let rac_start = raccoon::prepare_loopback_oauth(port);
            spec.start_url = rac_start.auth_url.clone();
            PreparedOAuth::Loopback {
                listener,
                port,
                callback_path: "/auth/callback",
                flow: LoopbackFlow::Raccoon(rac_start),
            }
        }
        _ => PreparedOAuth::None,
    };

    let start_url = Url::parse(&spec.start_url)
        .map_err(|e| AppError::invalid(format!("登录目标地址无效：{e}")))?;

    let cancelled = Arc::new(AtomicBool::new(false));
    let capturing = Arc::new(AtomicBool::new(false));
    let window_destroyed = Arc::new(AtomicBool::new(false));

    let prepared_proxy = match resolved_proxy_url.as_deref() {
        Some(url) => Some(
            prepare_webview_proxy(url, cancelled.clone())
                .await
                .map_err(AppError::invalid)?,
        ),
        None => None,
    };

    let session_id = Uuid::new_v4().to_string();
    let short_id = &session_id[..8];
    let window_label = format!("webview-login-{platform}-{short_id}");
    let auto_pin = req.auto_pin_machine_id.unwrap_or(true);
    let account_name = req
        .account_name
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    #[cfg(target_os = "windows")]
    let temp_data_dir: Option<PathBuf> = {
        let dir = std::env::temp_dir().join(format!("{TEMP_DIR_PREFIX}{short_id}"));
        let _ = std::fs::create_dir_all(&dir);
        Some(dir)
    };
    #[cfg(not(target_os = "windows"))]
    let temp_data_dir: Option<PathBuf> = None;

    let initial_message = match (&spec.mode, &prepared_oauth) {
        (LoginMode::WorkbuddyOauthPoll, PreparedOAuth::Workbuddy { surface_label, .. }) => {
            format!(
                "请在弹窗内完成 WorkBuddy / CodeBuddy 登录授权（当前出口：{surface_label}），完成后将自动入池…"
            )
        }
        (LoginMode::LoopbackOauth, PreparedOAuth::Loopback { flow, .. }) => match flow {
            LoopbackFlow::Trae(s) => {
                let surface_label = if s.surface == "trae-solo" {
                    "Trae SOLO"
                } else {
                    "Trae IDE"
                };
                format!(
                    "请在弹窗内完成字节 Trae 官方登录授权（{surface_label}），完成后将自动换票入池…"
                )
            }
            LoopbackFlow::CodeArts(_) => {
                "请在弹窗内完成华为云 CodeArts 官方登录授权，完成后将自动通过 PKCE + DPoP 换票入池…"
                    .into()
            }
            LoopbackFlow::Raccoon(_) => {
                "请在弹窗内完成商汤小浣熊官方桌面端登录授权，完成后将自动换票入池…".into()
            }
        },
        (LoginMode::CookieCapture, _) if platform == "quwork" => {
            "已打开微服 QuWork 独立无痕窗口（推荐优先使用「一键同步本机 QuWork 桌面端」以获取完整凭证）；完成网页登录后将自动捕获并入库。"
                .into()
        }
        (LoginMode::CookieCapture, _) if platform == "opencode-zen" => {
            "已打开 OpenCode Zen 独立无痕登录窗口（登录后自动捕获 oc_sk_ 密钥或会话令牌，也可在面板一键启用免费公共池）。"
                .into()
        }
        (LoginMode::CookieCapture, _) if platform == "bailian-coding" => {
            "已打开阿里云百炼 Coding Plan 隔离控制台（检测到 sk-sp- 密钥将自动入池，否则请登录后复制粘贴）。"
                .into()
        }
        (LoginMode::CookieCapture, _) => {
            "已打开独立无痕登录窗口，请完成登录（登录后自动捕获凭证并入库）".into()
        }
        (LoginMode::OauthRedirect, _) => "已打开独立无痕授权窗口，请完成登录与授权确认".into(),
        (LoginMode::AssistedConsole, _) if platform == "amazon-quick" => {
            "已打开 Amazon Quick 官方控制台（quick.aws.com）。推荐优先使用「本机 Outpost 收割」自动导入；如需手动接入，请登录后复制会话凭证返回粘贴。"
                .into()
        }
        (LoginMode::AssistedConsole, _) => {
            "已打开独立无痕控制台窗口，请在完成登录后复制 PAT / API Key 返回粘贴".into()
        }
        _ => "已打开独立无痕登录窗口，请完成登录授权".into(),
    };

    let initial_view = WebviewLoginStatusView {
        session_id: session_id.clone(),
        platform: platform.clone(),
        mode: spec.mode.as_str().to_string(),
        status: "open".into(),
        message: initial_message,
        account_id: None,
        account_name: account_name.clone(),
        callback_url: None,
        oauth_session_id: req.oauth_session_id.clone(),
        proxy_node_id: resolved_node_id.clone(),
        window_label: window_label.clone(),
    };

    let (proxy_for_builder, relay_handle) = match prepared_proxy {
        Some(p) => (Some(p.proxy_url), p.relay_task),
        None => (None, None),
    };

    let stale_temp_dirs = {
        let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        let leftover = prune_stale_sessions(&mut map);
        map.insert(
            session_id.clone(),
            WebviewLoginSession {
                view: initial_view.clone(),
                cancelled: cancelled.clone(),
                capturing: capturing.clone(),
                consecutive_save_errors: 0,
                relay_task: relay_handle,
                poll_task: None,
                loopback_task: None,
                temp_data_dir: temp_data_dir.clone(),
                updated_at: Instant::now(),
            },
        );
        leftover
    };
    for dir in stale_temp_dirs {
        schedule_temp_dir_cleanup(dir);
    }

    let mut builder =
        WebviewWindowBuilder::new(&app, &window_label, WebviewUrl::External(start_url))
            .incognito(true)
            .title(&spec.title)
            .inner_size(1020.0, 740.0)
            .center();

    if let Some(proxy_url) = proxy_for_builder {
        builder = builder.proxy_url(proxy_url);
    }

    #[cfg(target_os = "windows")]
    if let Some(ref dir) = temp_data_dir {
        builder = builder.data_directory(dir.clone());
    }

    if let Some(script) = spec.init_script {
        builder = builder.initialization_script(script);
    }

    let nav_loopback_target: Option<(u16, &'static str, LoopbackFlow)> = match &prepared_oauth {
        PreparedOAuth::Loopback {
            port,
            callback_path,
            flow,
            ..
        } => Some((*port, *callback_path, flow.clone())),
        _ => None,
    };

    // 安装导航拦截：OAuth 回调 URL + 本机回环 OAuth + localStorage 哨兵捕获（永不阻塞回调线程）
    {
        let nav_app = app.clone();
        let nav_sid = session_id.clone();
        let nav_label = window_label.clone();
        let nav_platform = platform.clone();
        let nav_mode = spec.mode;
        let nav_realm = realm.clone();
        let nav_account_name = account_name.clone();
        let nav_node_id = resolved_node_id.clone();
        let nav_proxy_url = resolved_proxy_url.clone();
        let nav_capturing = capturing.clone();
        let nav_destroyed = window_destroyed.clone();

        builder = builder.on_navigation(move |url| {
            let raw = url.as_str();

            if nav_mode == LoginMode::LoopbackOauth {
                if let Some((lb_port, lb_path, ref lb_flow)) = nav_loopback_target {
                    if is_loopback_callback_url(raw, lb_port, lb_path) {
                        if !nav_capturing.swap(true, Ordering::SeqCst) {
                            let app_c = nav_app.clone();
                            let sid_c = nav_sid.clone();
                            let plat_c = nav_platform.clone();
                            let flow_c = lb_flow.clone();
                            let cb_url = raw.to_string();
                            let name_c = nav_account_name.clone();
                            let node_c = nav_node_id.clone();
                            let proxy_c = nav_proxy_url.clone();
                            tauri::async_runtime::spawn(async move {
                                complete_loopback_oauth_session(
                                    app_c, sid_c, plat_c, flow_c, cb_url, name_c, node_c, proxy_c,
                                    auto_pin,
                                )
                                .await;
                            });
                        }
                        return false;
                    }
                }
            }

            if nav_mode == LoginMode::OauthRedirect && is_oauth_callback_url(&nav_platform, raw) {
                if !nav_capturing.swap(true, Ordering::SeqCst) {
                    let captured = raw.to_string();
                    let app_c = nav_app.clone();
                    let sid_c = nav_sid.clone();
                    tauri::async_runtime::spawn(async move {
                        finalize_session(
                            &app_c,
                            &sid_c,
                            "completed",
                            "已捕获官方授权回调，正在完成令牌兑换…".into(),
                            None,
                            None,
                            Some(captured),
                            true,
                        );
                    });
                }
                return false;
            }

            if nav_mode == LoginMode::CookieCapture && raw.starts_with(CAPTURE_SENTINEL_PREFIX) {
                let encoded = &raw[CAPTURE_SENTINEL_PREFIX.len()..];
                let decoded = percent_decode(encoded);
                if let Some(extracted) = extract_from_sentinel_payload(&nav_platform, &decoded) {
                    if !nav_capturing.swap(true, Ordering::SeqCst) {
                        let app_c = nav_app.clone();
                        let sid_c = nav_sid.clone();
                        let label_c = nav_label.clone();
                        let plat_c = nav_platform.clone();
                        let realm_c = nav_realm.clone();
                        let name_c = nav_account_name.clone();
                        let node_c = nav_node_id.clone();
                        let proxy_c = nav_proxy_url.clone();
                        let cap_flag = nav_capturing.clone();
                        let destroyed_flag = nav_destroyed.clone();

                        tauri::async_runtime::spawn(async move {
                            let _ = update_and_emit(&app_c, &sid_c, |s| {
                                if s.is_terminal() {
                                    return false;
                                }
                                s.view.status = "capturing".into();
                                s.view.message = "已检测到登录凭证，正在校验并写入号池…".into();
                                true
                            });
                            let st: State<'_, AppState> = app_c.state();
                            match save_captured_credential(
                                &st,
                                &plat_c,
                                realm_c.as_deref(),
                                name_c.as_deref(),
                                node_c.as_deref(),
                                proxy_c.as_deref(),
                                auto_pin,
                                &extracted,
                            )
                            .await
                            {
                                Ok((id, name, msg)) => {
                                    finalize_session(
                                        &app_c,
                                        &sid_c,
                                        "completed",
                                        msg,
                                        Some(id),
                                        Some(name),
                                        None,
                                        true,
                                    );
                                }
                                Err(err_msg) => {
                                    let failed = handle_save_credential_error(
                                        &app_c, &sid_c, &plat_c, &err_msg,
                                    );
                                    cap_flag.store(false, Ordering::SeqCst);
                                    if !failed {
                                        if destroyed_flag.load(Ordering::SeqCst) {
                                            finalize_session(
                                                &app_c,
                                                &sid_c,
                                                "cancelled",
                                                "登录窗口已关闭".into(),
                                                None,
                                                None,
                                                None,
                                                false,
                                            );
                                        } else if let Some(win) =
                                            app_c.get_webview_window(&label_c)
                                        {
                                            let _ = win.eval(
                                                "window.__aetherhubResetCapture && window.__aetherhubResetCapture();",
                                            );
                                        }
                                    }
                                }
                            }
                        });
                    } else if let Some(win) = nav_app.get_webview_window(&nav_label) {
                        // 本次哨兵因正在捕获而被丢弃，立即重置页面缓存以免阻塞后续重试
                        let _ = win.eval(
                            "window.__aetherhubResetCapture && window.__aetherhubResetCapture();",
                        );
                    }
                }
                return false;
            }

            true
        });
    }

    let window = match builder.build() {
        Ok(w) => w,
        Err(err) => {
            finalize_session(
                &app,
                &session_id,
                "failed",
                format!("创建隔离登录窗口失败：{err}"),
                None,
                None,
                None,
                false,
            );
            take_and_cleanup_session_temp_dir(&session_id);
            return Err(AppError::internal(format!("创建隔离登录窗口失败：{err}")));
        }
    };

    // 监听窗口销毁：始终在 Destroyed 后按退避重试清理临时目录；
    // 若正处于 `capturing` 换票/写库阶段则忽略取消，由捕获任务自行完成收尾，防止竞态中断。
    {
        let close_app = app.clone();
        let close_sid = session_id.clone();
        let close_capturing = capturing.clone();
        let close_destroyed = window_destroyed.clone();
        window.on_window_event(move |event| {
            if matches!(event, WindowEvent::Destroyed) {
                close_destroyed.store(true, Ordering::SeqCst);
                take_and_cleanup_session_temp_dir(&close_sid);
                if close_capturing.load(Ordering::SeqCst) {
                    return;
                }
                finalize_session(
                    &close_app,
                    &close_sid,
                    "cancelled",
                    "登录窗口已关闭".into(),
                    None,
                    None,
                    None,
                    false,
                );
            }
        });
    }

    match prepared_oauth {
        PreparedOAuth::Workbuddy {
            start: wb_start,
            surface_label,
        } => {
            let poll_app = app.clone();
            let poll_sid = session_id.clone();
            let poll_label = window_label.clone();
            let poll_name = account_name;
            let poll_node_id = resolved_node_id;
            let poll_proxy_url = resolved_proxy_url;
            let poll_cancelled = cancelled;
            let poll_capturing = capturing;

            let poll_handle = tokio::spawn(async move {
                let started_at = Instant::now();
                let mut consecutive_errors: u32 = 0;

                loop {
                    tokio::time::sleep(WORKBUDDY_OAUTH_POLL_INTERVAL).await;
                    if poll_cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    if poll_app.get_webview_window(&poll_label).is_none() {
                        break;
                    }
                    if started_at.elapsed() >= OAUTH_LOGIN_TIMEOUT {
                        finalize_session(
                            &poll_app,
                            &poll_sid,
                            "failed",
                            "WorkBuddy / CodeBuddy 官方授权超时（超过 15 分钟），请重新发起登录"
                                .into(),
                            None,
                            None,
                            None,
                            true,
                        );
                        break;
                    }
                    if poll_capturing.load(Ordering::SeqCst) {
                        continue;
                    }

                    match workbuddy::poll_oauth_login(
                        &wb_start.state,
                        &wb_start.realm,
                        Some(&wb_start.client_surface),
                        &wb_start.base_url,
                        poll_proxy_url.as_deref(),
                    )
                    .await
                    {
                        Ok(workbuddy::WorkBuddyOAuthPoll::Pending) => {
                            consecutive_errors = 0;
                        }
                        Ok(workbuddy::WorkBuddyOAuthPoll::Completed {
                            credentials,
                            display_name,
                            base_url,
                        }) => {
                            if poll_capturing.swap(true, Ordering::SeqCst) {
                                break;
                            }
                            let _ = update_and_emit(&poll_app, &poll_sid, |s| {
                                if s.is_terminal() {
                                    return false;
                                }
                                s.view.status = "capturing".into();
                                s.view.message = format!(
                                    "已获取官方授权令牌（出口：{surface_label}），正在写入号池…"
                                );
                                true
                            });

                            let effective_base = if base_url.trim().is_empty() {
                                if is_intl_realm(Some(&wb_start.realm)) {
                                    WORKBUDDY_DEFAULT_BASE_URL_INTL
                                } else {
                                    WORKBUDDY_DEFAULT_BASE_URL_CN
                                }
                            } else {
                                base_url.trim().trim_end_matches('/')
                            };
                            let website = if workbuddy::is_cn_realm(effective_base) {
                                "https://www.workbuddy.cn"
                            } else {
                                "https://www.workbuddy.ai"
                            };
                            let seed_models = workbuddy::seed_models_for_base_url(effective_base);
                            let default_prefix = if workbuddy::is_cn_realm(effective_base) {
                                "WorkBuddy"
                            } else {
                                "WorkBuddy INTL"
                            };
                            let suggested = display_name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|dn| format!("{default_prefix} ({dn})"));
                            let stored_json = credentials.to_stored_json();

                            let st: State<'_, AppState> = poll_app.state();
                            match upsert_identity_pool_provider(
                                &st,
                                "workbuddy",
                                ApiFormat::Workbuddy,
                                default_prefix,
                                effective_base,
                                website,
                                seed_models,
                                stored_json,
                                poll_name.as_deref(),
                                suggested.as_deref(),
                                poll_node_id.as_deref(),
                                auto_pin,
                                format!(
                                    "已通过官方授权登录并入库 WorkBuddy / CodeBuddy 账号（出口：{surface_label}）"
                                ),
                            ) {
                                Ok((id, name)) => {
                                    finalize_session(
                                        &poll_app,
                                        &poll_sid,
                                        "completed",
                                        format!(
                                            "已通过官方授权入池（出口：{surface_label}）：「{name}」"
                                        ),
                                        Some(id),
                                        Some(name),
                                        None,
                                        true,
                                    );
                                }
                                Err(err_msg) => {
                                    tracing::warn!(
                                        platform = "workbuddy",
                                        session_id = %poll_sid,
                                        reason = %err_msg,
                                        "WorkBuddy OAuth 授权入池失败"
                                    );
                                    finalize_session(
                                        &poll_app,
                                        &poll_sid,
                                        "failed",
                                        format!("WorkBuddy / CodeBuddy 授权入池失败：{err_msg}"),
                                        None,
                                        None,
                                        None,
                                        true,
                                    );
                                }
                            }
                            break;
                        }
                        Err(err) => {
                            let err_msg = err.message;
                            tracing::warn!(
                                platform = "workbuddy",
                                session_id = %poll_sid,
                                reason = %err_msg,
                                "WorkBuddy OAuth 状态轮询异常"
                            );
                            consecutive_errors = consecutive_errors.saturating_add(1);
                            if is_workbuddy_fatal_poll_error(&err_msg)
                                || consecutive_errors >= MAX_CONSECUTIVE_SAVE_ERRORS
                            {
                                finalize_session(
                                    &poll_app,
                                    &poll_sid,
                                    "failed",
                                    format!("WorkBuddy / CodeBuddy 授权轮询失败：{err_msg}"),
                                    None,
                                    None,
                                    None,
                                    true,
                                );
                                break;
                            }
                        }
                    }
                }
            });

            if let Some(session) = sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&session_id)
            {
                session.poll_task = Some(poll_handle);
            }
        }
        PreparedOAuth::Loopback {
            listener,
            port,
            callback_path,
            flow,
        } => {
            let lb_app = app.clone();
            let lb_sid = session_id.clone();
            let lb_platform = platform.clone();
            let lb_name = account_name;
            let lb_node_id = resolved_node_id;
            let lb_proxy_url = resolved_proxy_url;
            let lb_cancelled = cancelled;
            let lb_capturing = capturing;

            let lb_handle = tokio::spawn(async move {
                match wait_loopback_callback(
                    listener,
                    port,
                    callback_path,
                    &lb_cancelled,
                    OAUTH_LOGIN_TIMEOUT,
                )
                .await
                {
                    Some(callback_url) => {
                        if !lb_capturing.swap(true, Ordering::SeqCst) {
                            complete_loopback_oauth_session(
                                lb_app,
                                lb_sid,
                                lb_platform,
                                flow,
                                callback_url,
                                lb_name,
                                lb_node_id,
                                lb_proxy_url,
                                auto_pin,
                            )
                            .await;
                        }
                    }
                    None => {
                        if !lb_cancelled.load(Ordering::SeqCst)
                            && !lb_capturing.load(Ordering::SeqCst)
                        {
                            finalize_session(
                                &lb_app,
                                &lb_sid,
                                "failed",
                                format!(
                                    "{lb_platform} 官方授权等待回调超时（超过 15 分钟），请重新发起登录"
                                ),
                                None,
                                None,
                                None,
                                true,
                            );
                        }
                    }
                }
            });

            if let Some(session) = sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&session_id)
            {
                session.loopback_task = Some(lb_handle);
            }
        }
        PreparedOAuth::None => {
            // Cookie Capture 模式：后台异步轮询 `window.cookies()`（每 900ms，绝不用 cookies_for_url）
            if spec.mode == LoginMode::CookieCapture {
                let poll_app = app.clone();
                let poll_sid = session_id.clone();
                let poll_label = window_label.clone();
                let poll_platform = platform.clone();
                let poll_realm = realm;
                let poll_name = account_name;
                let poll_node_id = resolved_node_id;
                let poll_proxy_url = resolved_proxy_url;
                let poll_cancelled = cancelled;
                let poll_capturing = capturing;
                let poll_destroyed = window_destroyed;

                let poll_handle = tokio::spawn(async move {
                    let mut first_primary_cookie_seen_at: Option<Instant> = None;
                    loop {
                        tokio::time::sleep(COOKIE_POLL_INTERVAL).await;
                        if poll_cancelled.load(Ordering::SeqCst) {
                            break;
                        }
                        if poll_capturing.load(Ordering::SeqCst) {
                            continue;
                        }
                        let Some(win) = poll_app.get_webview_window(&poll_label) else {
                            break;
                        };
                        let Ok(all_cookies) = win.cookies() else {
                            continue;
                        };
                        let Some(payload) = extract_from_cookies_for_platform(
                            &poll_platform,
                            &all_cookies,
                            &mut first_primary_cookie_seen_at,
                            Instant::now(),
                        ) else {
                            continue;
                        };
                        if poll_capturing.swap(true, Ordering::SeqCst) {
                            continue;
                        }
                        let _ = update_and_emit(&poll_app, &poll_sid, |s| {
                            if s.is_terminal() {
                                return false;
                            }
                            s.view.status = "capturing".into();
                            s.view.message = "已检测到登录态 Cookie，正在校验并写入号池…".into();
                            true
                        });

                        let st: State<'_, AppState> = poll_app.state();
                        match save_captured_credential(
                            &st,
                            &poll_platform,
                            poll_realm.as_deref(),
                            poll_name.as_deref(),
                            poll_node_id.as_deref(),
                            poll_proxy_url.as_deref(),
                            auto_pin,
                            &payload,
                        )
                        .await
                        {
                            Ok((id, name, msg)) => {
                                finalize_session(
                                    &poll_app,
                                    &poll_sid,
                                    "completed",
                                    msg,
                                    Some(id),
                                    Some(name),
                                    None,
                                    true,
                                );
                                break;
                            }
                            Err(err_msg) => {
                                let failed = handle_save_credential_error(
                                    &poll_app,
                                    &poll_sid,
                                    &poll_platform,
                                    &err_msg,
                                );
                                poll_capturing.store(false, Ordering::SeqCst);
                                if failed {
                                    break;
                                }
                                if poll_destroyed.load(Ordering::SeqCst) {
                                    finalize_session(
                                        &poll_app,
                                        &poll_sid,
                                        "cancelled",
                                        "登录窗口已关闭".into(),
                                        None,
                                        None,
                                        None,
                                        false,
                                    );
                                    break;
                                }
                            }
                        }
                    }
                });

                if let Some(session) = sessions()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&session_id)
                {
                    session.poll_task = Some(poll_handle);
                }
            }
        }
    }

    let _ = app.emit(WEBVIEW_LOGIN_UPDATE, &initial_view);
    Ok(initial_view)
}

/// 查询指定隔离登录会话的当前状态。
#[tauri::command]
pub async fn webview_login_status(
    session_id: String,
) -> aetherhub_core::Result<WebviewLoginStatusView> {
    let map = sessions().lock().unwrap_or_else(|e| e.into_inner());
    map.get(session_id.trim())
        .map(|s| s.view.clone())
        .ok_or_else(|| AppError::invalid("隔离登录会话不存在或已过期"))
}

/// 取消并关闭指定的隔离登录窗口，同时释放代理中继与临时数据目录。
#[tauri::command]
pub async fn webview_login_cancel(
    app: AppHandle,
    session_id: String,
) -> aetherhub_core::Result<()> {
    let sid = session_id.trim();
    finalize_session(
        &app,
        sid,
        "cancelled",
        "已取消隔离窗口登录".into(),
        None,
        None,
        None,
        true,
    );
    // 即便会话已进入终态（如连续入库失败后保留窗口），仍允许用户通过取消命令关闭残留窗口。
    let window_label = {
        let map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        map.get(sid).map(|s| s.view.window_label.clone())
    };
    if let Some(label) = window_label {
        if let Some(win) = app.get_webview_window(&label) {
            let _ = win.close();
        } else {
            take_and_cleanup_session_temp_dir(sid);
        }
    }
    Ok(())
}

type DeviceOauthProxyMap = HashMap<String, (Option<String>, Instant)>;

fn device_oauth_proxy_nodes() -> &'static Mutex<DeviceOauthProxyMap> {
    static MAP: OnceLock<Mutex<DeviceOauthProxyMap>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn device_proxy_key(platform: &str, session_id: &str) -> String {
    format!("{platform}:{session_id}")
}

fn remember_device_oauth_proxy(
    platform: &str,
    session_id: &str,
    resolved_node_id: Option<String>,
    expires_in: u64,
) {
    let ttl = expires_in.clamp(60, 86_400).saturating_add(60);
    let now = Instant::now();
    let expires_at = now + Duration::from_secs(ttl);
    let mut map = device_oauth_proxy_nodes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (_, exp)| *exp > now);
    map.insert(
        device_proxy_key(platform, session_id),
        (resolved_node_id, expires_at),
    );
}

fn resolve_device_oauth_poll_node(
    platform: &str,
    session_id: &str,
    requested_node_id: Option<&str>,
    remove: bool,
) -> Option<String> {
    let key = device_proxy_key(platform, session_id);
    let stored = {
        let mut map = device_oauth_proxy_nodes()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = if remove {
            map.remove(&key)
        } else {
            map.get(&key).cloned()
        };
        entry
            .and_then(|(node, exp)| (Instant::now() < exp).then_some(node))
            .flatten()
    };
    let explicit = requested_node_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__auto__")
        .map(str::to_string);
    stored.or(explicit)
}

fn clear_device_oauth_proxy(platform: &str, session_id: &str) {
    device_oauth_proxy_nodes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&device_proxy_key(platform, session_id));
}

// ---------- Kimi Code 原生 RFC 8628 Device Code OAuth 命令 ----------

#[tauri::command]
pub async fn kimicode_oauth_start(
    state: State<'_, AppState>,
    realm: Option<String>,
    proxy_node_id: Option<String>,
) -> aetherhub_core::Result<kimicode::KimiCodeDeviceStart> {
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Kimi Code 设备授权")?;
    let started =
        kimicode::start_device_oauth(realm.as_deref().unwrap_or("cn"), proxy_url.as_deref())
            .await
            .map_err(AppError::upstream)?;
    remember_device_oauth_proxy(
        "kimicode",
        &started.session_id,
        resolved_node_id,
        started.expires_in,
    );
    Ok(started)
}

#[tauri::command]
pub async fn kimicode_oauth_poll(
    state: State<'_, AppState>,
    session_id: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> aetherhub_core::Result<kimicode::KimiCodeDevicePoll> {
    let res = kimicode::poll_device_oauth(
        &state.db,
        state.secrets.as_ref(),
        &session_id,
        account_name.as_deref(),
    )
    .await
    .map_err(AppError::upstream)?;
    if res.status == "completed" {
        let resolved_node =
            resolve_device_oauth_poll_node("kimicode", &session_id, proxy_node_id.as_deref(), true);
        if let (Some(pid), Some(name)) = (res.provider_id.as_deref(), res.name.as_deref()) {
            let _ = state.gateway.apply_account_isolation(
                "kimicode",
                pid,
                name,
                resolved_node.as_deref(),
                auto_pin_machine_id.unwrap_or(true),
            );
            state.gateway.platform_forget("kimicode", name);
            state.gateway.platform_forget("provider", name);
            activity::info(
                &state.db,
                "accounts",
                Some(name),
                "已通过设备授权登录导入 Kimi Code 账号",
            );
        }
    } else if res.status != "pending" {
        clear_device_oauth_proxy("kimicode", &session_id);
    }
    Ok(res)
}

#[tauri::command]
pub fn kimicode_oauth_cancel(session_id: String) -> bool {
    clear_device_oauth_proxy("kimicode", &session_id);
    kimicode::cancel_device_oauth(&session_id)
}

// ---------- 通义 Qwen Code 原生 RFC 8628 Device Code OAuth 命令 ----------

#[tauri::command]
pub async fn qwencode_oauth_start(
    state: State<'_, AppState>,
    proxy_node_id: Option<String>,
) -> aetherhub_core::Result<qwen_code::QwenCodeDeviceStart> {
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Qwen Code 设备授权")?;
    let started = qwen_code::start_device_oauth(proxy_url.as_deref())
        .await
        .map_err(AppError::upstream)?;
    remember_device_oauth_proxy(
        "qwen-code",
        &started.session_id,
        resolved_node_id,
        started.expires_in,
    );
    Ok(started)
}

#[tauri::command]
pub async fn qwencode_oauth_poll(
    state: State<'_, AppState>,
    session_id: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> aetherhub_core::Result<qwen_code::QwenCodeDevicePoll> {
    let res = qwen_code::poll_device_oauth(
        &state.db,
        state.secrets.as_ref(),
        &session_id,
        account_name.as_deref(),
    )
    .await
    .map_err(AppError::upstream)?;
    if res.status == "completed" {
        let resolved_node = resolve_device_oauth_poll_node(
            "qwen-code",
            &session_id,
            proxy_node_id.as_deref(),
            true,
        );
        if let (Some(pid), Some(name)) = (res.provider_id.as_deref(), res.name.as_deref()) {
            let _ = state.gateway.apply_account_isolation(
                "qwen-code",
                pid,
                name,
                resolved_node.as_deref(),
                auto_pin_machine_id.unwrap_or(true),
            );
            state.gateway.platform_forget("qwen-code", name);
            state.gateway.platform_forget("provider", name);
            activity::info(
                &state.db,
                "accounts",
                Some(name),
                "已通过设备授权登录导入 Qwen Code 账号",
            );
        }
    } else if res.status != "pending" {
        clear_device_oauth_proxy("qwen-code", &session_id);
    }
    Ok(res)
}

#[tauri::command]
pub fn qwencode_oauth_cancel(session_id: String) -> bool {
    clear_device_oauth_proxy("qwen-code", &session_id);
    qwen_code::cancel_device_oauth(&session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_domain_cookie_entries_filters_lark_feishu_and_prefers_specific_host() {
        let entries = vec![
            (Some("www.doubao.com"), "sessionid", "www_sid_winner"),
            (Some(".doubao.com"), "sessionid", "dot_sid_loser"),
            (Some(".doubao.com"), "LARK_SUITE_SESSION", "pollute_1"),
            (Some("www.doubao.com"), "feishu_dpop_keypair", "pollute_2"),
            (Some(".doubao.com"), "lark_oapi_csrf_token", "pollute_3"),
            (Some(".doubao.com"), "sid_tt", "valid_sid_tt"),
        ];
        let pairs = collect_domain_cookie_entries(entries, &["doubao.com"]);
        assert_eq!(
            find_cookie_ci(&pairs, &["sessionid"]),
            Some("www_sid_winner")
        );
        assert_eq!(find_cookie_ci(&pairs, &["sid_tt"]), Some("valid_sid_tt"));
        assert!(find_cookie_ci(&pairs, &["LARK_SUITE_SESSION"]).is_none());
        assert!(find_cookie_ci(&pairs, &["feishu_dpop_keypair"]).is_none());
        assert!(find_cookie_ci(&pairs, &["lark_oapi_csrf_token"]).is_none());
    }

    #[test]
    fn doubao_cookies_ready_waits_for_auxiliary_antibot_or_settle_window() {
        let t0 = Instant::now();
        let mut first_seen = None;

        // 仅收到单条 sessionid 时进入 3.5s 稳定期，不立刻截断半写入 Cookie jar
        let partial = vec![("sessionid".into(), "sid_1".into())];
        assert!(!doubao_cookies_ready(&partial, &mut first_seen, t0));
        assert!(first_seen.is_some());
        assert!(!doubao_cookies_ready(
            &partial,
            &mut first_seen,
            t0 + Duration::from_millis(2000)
        ));
        // 达到 3.5s 稳定窗口后放行
        assert!(doubao_cookies_ready(
            &partial,
            &mut first_seen,
            t0 + Duration::from_millis(3600)
        ));

        // 具备主会话 + 辅助 Cookie（sid_tt）但尚未出现风控 Cookie（passport_csrf_token / s_v_web_id / ttwid）时，
        // 额外等待 1.5s 稳定期后再放行
        let mut first_seen_no_antibot = None;
        let without_antibot = vec![
            ("sessionid".into(), "sid_2".into()),
            ("sid_tt".into(), "tt_2".into()),
        ];
        assert!(!doubao_cookies_ready(
            &without_antibot,
            &mut first_seen_no_antibot,
            t0
        ));
        assert!(!doubao_cookies_ready(
            &without_antibot,
            &mut first_seen_no_antibot,
            t0 + Duration::from_millis(1000)
        ));
        assert!(doubao_cookies_ready(
            &without_antibot,
            &mut first_seen_no_antibot,
            t0 + Duration::from_millis(1600)
        ));

        // 同时具备主会话 + 辅助 Cookie + 风控 Cookie（如 ttwid / passport_csrf_token / s_v_web_id）时立即放行
        let mut first_seen_full = None;
        let full = vec![
            ("sessionid".into(), "sid_3".into()),
            ("sid_tt".into(), "tt_3".into()),
            ("ttwid".into(), "ttwid_val_3".into()),
        ];
        assert!(doubao_cookies_ready(&full, &mut first_seen_full, t0));
    }

    #[test]
    fn client_surface_defaults_to_codebuddy_cli_and_deserializes_cleanly() {
        let req: WebviewLoginStartRequest = serde_json::from_value(serde_json::json!({
            "platform": "workbuddy",
            "realm": "cn"
        }))
        .expect("deserialize without clientSurface");
        assert!(req.client_surface.is_none());
        assert_eq!(
            normalize_workbuddy_client_surface(req.client_surface.as_deref()),
            "codebuddy-cli"
        );
        assert_eq!(
            normalize_workbuddy_client_surface(Some("   ")),
            "codebuddy-cli"
        );
        assert_eq!(
            normalize_workbuddy_client_surface(Some("workbuddy")),
            "workbuddy"
        );
        assert_eq!(
            normalize_workbuddy_client_surface(Some("codebuddy-ide")),
            "codebuddy-ide"
        );

        let req_camel: WebviewLoginStartRequest = serde_json::from_value(serde_json::json!({
            "platform": "trae",
            "clientSurface": "trae-solo"
        }))
        .expect("deserialize camelCase clientSurface");
        assert_eq!(req_camel.client_surface.as_deref(), Some("trae-solo"));

        let req_snake: WebviewLoginStartRequest = serde_json::from_value(serde_json::json!({
            "platform": "workbuddy",
            "client_surface": "codebuddy-ide"
        }))
        .expect("deserialize snake_case client_surface");
        assert_eq!(req_snake.client_surface.as_deref(), Some("codebuddy-ide"));
    }

    #[test]
    fn platform_spec_uses_real_oauth_modes_and_hardened_urls() {
        let make_req = |platform: &str| WebviewLoginStartRequest {
            platform: platform.into(),
            account_name: None,
            realm: Some("cn".into()),
            client_surface: None,
            proxy_node_id: None,
            auto_pin_machine_id: None,
            authorize_url: None,
            oauth_session_id: None,
        };

        let wb = resolve_platform_spec(&make_req("workbuddy"), "workbuddy").unwrap();
        assert_eq!(wb.mode, LoginMode::WorkbuddyOauthPoll);
        assert!(wb.init_script.is_none());

        let tr = resolve_platform_spec(&make_req("trae"), "trae").unwrap();
        assert_eq!(tr.mode, LoginMode::LoopbackOauth);
        assert!(tr.init_script.is_none());

        let ca = resolve_platform_spec(&make_req("codearts"), "codearts").unwrap();
        assert_eq!(ca.mode, LoginMode::LoopbackOauth);
        assert!(ca.init_script.is_none());

        let rac = resolve_platform_spec(&make_req("raccoon"), "raccoon").unwrap();
        assert_eq!(rac.mode, LoginMode::LoopbackOauth);
        assert!(rac.init_script.is_none());

        let aq = resolve_platform_spec(&make_req("amazon-quick"), "amazon-quick").unwrap();
        assert_eq!(aq.mode, LoginMode::AssistedConsole);
        assert_eq!(aq.start_url, "https://quick.aws.com/");
        assert!(aq.title.contains("Outpost"));

        let qw = resolve_platform_spec(&make_req("quwork"), "quwork").unwrap();
        assert_eq!(qw.mode, LoginMode::CookieCapture);
        assert!(qw.title.contains("桌面端同步"));
    }

    #[test]
    fn catpaw_rejects_generic_lt_cookie_stores_root_cookie_and_delegates_identity() {
        let only_lt = vec![("lt".into(), "generic_lt_cookie_1234567890".into())];
        assert!(extract_catpaw_from_cookie_pairs(&only_lt).is_none());

        let valid = vec![
            (
                "X-Passport-Token".into(),
                "passport_token_abcdef1234567890".into(),
            ),
            ("userId".into(), "99887766".into()),
            ("loginName".into(), "meituan_dev".into()),
        ];
        let payload = extract_catpaw_from_cookie_pairs(&valid).expect("valid catpaw payload");
        let parsed: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            parsed.pointer("/auth/accessToken").and_then(Value::as_str),
            Some("passport_token_abcdef1234567890")
        );
        assert!(
            parsed
                .pointer("/cookie")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("X-Passport-Token=")),
            "cookie must be stored at root /cookie"
        );
        assert_eq!(
            parsed.pointer("/account/uid").and_then(Value::as_str),
            Some("99887766")
        );
        assert_eq!(
            parsed.pointer("/account/loginName").and_then(Value::as_str),
            Some("meituan_dev")
        );
        assert_eq!(
            extract_platform_identity("catpaw", &payload, catpaw::DEFAULT_BASE_URL),
            Some("catpaw:99887766".to_string())
        );
    }

    #[test]
    fn loomy_sentinel_supports_nested_session_and_nonzero_code_detection() {
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'session'"));

        let payload = serde_json::json!({
            "storage": {
                "loomy-auth-session": {
                    "session": "loomy_session_token_abcdef1234567890",
                    "userid": "loomy_user_42"
                }
            }
        })
        .to_string();
        let extracted = extract_from_sentinel_payload("loomy", &payload).expect("loomy session");
        let v: Value = serde_json::from_str(&extracted).unwrap();
        assert_eq!(
            v.get("session").and_then(Value::as_str),
            Some("loomy_session_token_abcdef1234567890")
        );
        assert_eq!(
            v.get("userid").and_then(Value::as_str),
            Some("loomy_user_42")
        );

        assert!(detect_json_nonzero_error_code(r#"{"code": 100002, "msg": "未登录"}"#).is_some());
        assert!(
            detect_json_nonzero_error_code(r#"{"code": "020002", "desc": "invalid"}"#).is_some()
        );
        assert!(detect_json_nonzero_error_code(r#"{"code": 0, "data": []}"#).is_none());
        assert!(detect_json_nonzero_error_code(r#"{"code": 200, "data": []}"#).is_none());
        assert!(detect_json_nonzero_error_code(r#"{"object": "list", "data": []}"#).is_none());
    }

    #[test]
    fn quwork_sentinel_and_cookie_preserve_user_id_for_dedup() {
        let sentinel = serde_json::json!({
            "storage": {
                "quwork_state": {
                    "llmToken": "qw_llm_token_1234567890abcdef",
                    "user": { "id": "qw_uid_7788" }
                }
            }
        })
        .to_string();
        let extracted = extract_from_sentinel_payload("quwork", &sentinel).expect("quwork");
        assert_eq!(
            extract_platform_identity("quwork", &extracted, quwork::DEFAULT_BASE_URL),
            Some("quwork:qw_uid_7788".to_string())
        );

        let cookie_pairs = vec![
            ("llmToken".into(), "qw_llm_cookie_1234567890abcdef".into()),
            ("userId".into(), "qw_uid_9900".into()),
        ];
        let from_cookie = extract_quwork_from_cookie_pairs(&cookie_pairs).expect("quwork cookie");
        assert_eq!(
            extract_platform_identity("quwork", &from_cookie, quwork::DEFAULT_BASE_URL),
            Some("quwork:qw_uid_9900".to_string())
        );
    }

    #[tokio::test]
    async fn verify_liveness_rejects_empty_tokens_instead_of_returning_ok() {
        assert!(
            verify_captured_credential_liveness("raccoon", None, "{}", None)
                .await
                .is_err()
        );
        assert!(
            verify_captured_credential_liveness("loomy", None, "{}", None)
                .await
                .is_err()
        );
        assert!(
            verify_captured_credential_liveness("quwork", None, "{}", None)
                .await
                .is_err()
        );
        assert!(
            verify_captured_credential_liveness("workbuddy", None, "{}", None)
                .await
                .is_err()
        );
        assert!(
            verify_captured_credential_liveness("catpaw", None, "{}", None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn loopback_port_binders_and_http_callback_listener_work() {
        let (_ca_listener, ca_port) = bind_codearts_loopback_listener()
            .await
            .expect("bind codearts port");
        assert!(
            ca_port >= 10_000,
            "codearts port must be >= 10000, got {ca_port}"
        );

        let (_tr_listener, tr_port) = bind_trae_loopback_listener().await.expect("bind trae port");
        assert!(tr_port > 0);

        let (listener, port) = bind_ephemeral_loopback_listener()
            .await
            .expect("bind ephemeral port");
        assert!(is_loopback_callback_url(
            &format!("http://127.0.0.1:{port}/auth/callback?authorization_code=abc&state=xyz"),
            port,
            "/auth/callback"
        ));
        assert!(is_loopback_callback_url(
            &format!("http://localhost:{port}/auth/callback?authorization_code=abc"),
            port,
            "/auth/callback"
        ));
        assert!(!is_loopback_callback_url(
            &format!("http://127.0.0.1:{port}/wrong"),
            port,
            "/auth/callback"
        ));
        assert!(!is_loopback_callback_url(
            "https://example.com/auth/callback",
            port,
            "/auth/callback"
        ));

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_c = cancelled.clone();
        let server = tokio::spawn(async move {
            wait_loopback_callback(
                listener,
                port,
                "/auth/callback",
                &cancelled_c,
                Duration::from_secs(5),
            )
            .await
        });

        // 1. /favicon.ico 应返回 404 且继续监听
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(resp.starts_with("HTTP/1.1 404"));
        }

        // 2. OPTIONS 预检应返回 204 并继续监听
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(b"OPTIONS /auth/callback HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(resp.starts_with("HTTP/1.1 204"));
        }

        // 3. 命中回调路径应返回中文成功 HTML 并捕获完整回调 URL
        {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(
                b"GET /auth/callback?authorization_code=code_ok&state=st_1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(resp.starts_with("HTTP/1.1 200 OK"));
            assert!(resp.contains("授权成功，正在自动入池"));
        }

        let captured = server.await.unwrap().expect("captured loopback callback");
        assert_eq!(
            captured,
            format!("http://127.0.0.1:{port}/auth/callback?authorization_code=code_ok&state=st_1")
        );
    }

    #[test]
    fn trae_capture_rejects_web_sessionid_and_requires_jwt() {
        assert!(!is_plausible_jwt("sessionid_plain_hex_1234567890abcdef"));
        let fake_jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyXzEyMyIsImV4cCI6MTk5OTk5OTk5OX0.signature123456";
        assert!(is_plausible_jwt(fake_jwt));

        // 哨兵载荷若仅含网页 sessionid / 短 token，绝不可被当作 Trae IDE 凭证
        let web_only = serde_json::json!({
            "storage": {
                "token": "web_session_not_a_jwt_1234567890",
                "user": "true"
            }
        })
        .to_string();
        assert!(extract_from_sentinel_payload("trae", &web_only).is_none());

        let with_jwt = serde_json::json!({
            "storage": {
                "CloudIdeToken": fake_jwt
            }
        })
        .to_string();
        let extracted = extract_from_sentinel_payload("trae", &with_jwt).expect("valid jwt");
        assert!(extracted.contains("token"));
    }

    #[test]
    fn disambiguate_provider_name_and_error_classification() {
        let existing = vec!["工作号".to_string(), "工作号-2".to_string()];
        assert_eq!(disambiguate_provider_name(&existing, "工作号"), "工作号-3");
        assert_eq!(disambiguate_provider_name(&existing, "新账号"), "新账号");

        assert!(is_transient_unauthenticated_error(
            "豆包登录态尚未完成校验（code=13），等待页面完成登录"
        ));
        assert!(is_transient_unauthenticated_error(
            "尚未完成登录校验（catpaw 上游返回 HTTP 401），等待页面完成登录"
        ));
        assert!(!is_transient_unauthenticated_error(
            "SQLite UNIQUE constraint failed: key_providers.name"
        ));
    }

    #[test]
    fn find_json_string_recursive_respects_key_priority_across_tree() {
        let storage = serde_json::json!({
            "analytics": {
                "token": "analytics_shadow_token_1234567890"
            },
            "quwork_state": {
                "llmToken": "qw_real_llm_token_abcdef1234567890",
                "accessToken": "qw_real_access_token_abcdef123456"
            }
        });
        assert_eq!(
            find_json_string_recursive(&storage, &["llmToken", "accessToken", "token"]).as_deref(),
            Some("qw_real_llm_token_abcdef1234567890")
        );

        let sentinel = serde_json::json!({ "storage": storage }).to_string();
        let extracted =
            extract_from_sentinel_payload("quwork", &sentinel).expect("extract quwork sentinel");
        let parsed: Value = serde_json::from_str(&extracted).unwrap();
        assert_eq!(
            parsed.get("llmToken").and_then(Value::as_str),
            Some("qw_real_llm_token_abcdef1234567890")
        );
        assert_eq!(
            parsed.get("accessToken").and_then(Value::as_str),
            Some("qw_real_access_token_abcdef123456")
        );

        let catpaw_storage = serde_json::json!({
            "analytics": { "token": "analytics_fake_token_1234567890" },
            "meituan_passport": { "X-Passport-Token": "mt_real_passport_token_9876543210" },
            "userInfo": { "id": "mt_uid_5566", "loginName": "catpaw_dev" }
        });
        let catpaw_sentinel = serde_json::json!({ "storage": catpaw_storage }).to_string();
        let catpaw_extracted =
            extract_from_sentinel_payload("catpaw", &catpaw_sentinel).expect("extract catpaw");
        let catpaw_parsed: Value = serde_json::from_str(&catpaw_extracted).unwrap();
        assert_eq!(
            catpaw_parsed
                .pointer("/auth/accessToken")
                .and_then(Value::as_str),
            Some("mt_real_passport_token_9876543210")
        );
        assert_eq!(
            catpaw_parsed
                .pointer("/account/uid")
                .and_then(Value::as_str),
            Some("mt_uid_5566")
        );
    }

    #[test]
    fn liveness_guard_rejects_success_false_and_html_responses() {
        let (code, msg) =
            detect_json_nonzero_error_code(r#"{"success": false, "message": "not authenticated"}"#)
                .expect("success=false must be detected");
        assert_eq!(code, "success=false");
        assert_eq!(msg.as_deref(), Some("not authenticated"));

        assert!(detect_json_nonzero_error_code(r#"{"success": true, "data": []}"#).is_none());

        assert!(is_html_liveness_response("text/html; charset=utf-8", "ok"));
        assert!(is_html_liveness_response(
            "application/octet-stream",
            "  <!DOCTYPE html><html><body>Login</body></html>"
        ));
        assert!(is_html_liveness_response(
            "",
            "\u{feff}<HTML><head></head></HTML>"
        ));
        assert!(!is_html_liveness_response(
            "application/json",
            r#"{"object":"list","data":[]}"#
        ));
    }

    #[test]
    fn extract_quwork_from_cookie_pairs_preserves_llm_token_access_token_and_uid() {
        let pairs = vec![
            ("llmToken".into(), "qw_llm_cookie_token_1234567890".into()),
            (
                "access_token".into(),
                "qw_access_cookie_token_abcdef12".into(),
            ),
            ("user_id".into(), "qw_user_4242".into()),
        ];
        let payload = extract_quwork_from_cookie_pairs(&pairs).expect("quwork cookie payload");
        let v: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            v.get("llmToken").and_then(Value::as_str),
            Some("qw_llm_cookie_token_1234567890")
        );
        assert_eq!(
            v.get("access_token").and_then(Value::as_str),
            Some("qw_access_cookie_token_abcdef12")
        );
        assert_eq!(
            v.get("userId").and_then(Value::as_str),
            Some("qw_user_4242")
        );

        let parsed = quwork::QuworkCredentials::parse(&payload);
        assert_eq!(parsed.llm_key, "qw_llm_cookie_token_1234567890");
        assert_eq!(
            parsed.access_token.as_deref(),
            Some("qw_access_cookie_token_abcdef12")
        );
        assert_eq!(parsed.user_id.as_deref(), Some("qw_user_4242"));

        // Verify sentinel script scans both localStorage and sessionStorage and tracks companion keys
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("scanStorage(window.localStorage)"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("scanStorage(window.sessionStorage)"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("companionIdentityKeys"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'apiKey'"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'api_key'"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("__aetherhubResetCapture"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("PAYLOAD_COOLDOWN_MS"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("buildData(false)"));
    }

    #[test]
    fn iflow_and_qwen_code_specs_and_cookie_capture_work() {
        let make_req = |platform: &str, authorize_url: Option<&str>| WebviewLoginStartRequest {
            platform: platform.into(),
            account_name: None,
            realm: Some("cn".into()),
            client_surface: None,
            proxy_node_id: None,
            auto_pin_machine_id: None,
            authorize_url: authorize_url.map(str::to_string),
            oauth_session_id: None,
        };

        assert_eq!(normalize_platform("iflow-cli"), "iflow");
        assert_eq!(normalize_platform("qwencode"), "qwen-code");
        assert_eq!(normalize_platform("qwen_code"), "qwen-code");

        let iflow_spec = resolve_platform_spec(&make_req("iflow", None), "iflow").unwrap();
        assert_eq!(iflow_spec.mode, LoginMode::CookieCapture);
        assert_eq!(iflow_spec.start_url, "https://platform.iflow.cn");
        assert!(iflow_spec.init_script.is_some());

        let qwen_console =
            resolve_platform_spec(&make_req("qwen-code", None), "qwen-code").unwrap();
        assert_eq!(qwen_console.mode, LoginMode::AssistedConsole);
        assert_eq!(qwen_console.start_url, "https://chat.qwen.ai");

        let qwen_oauth = resolve_platform_spec(
            &make_req(
                "qwen-code",
                Some("https://chat.qwen.ai/authorize?user_code=ABCD"),
            ),
            "qwen-code",
        )
        .unwrap();
        assert_eq!(qwen_oauth.mode, LoginMode::OauthRedirect);

        let pairs = vec![("BXAuth".into(), "bxauth_test_123456".into())];
        let captured = extract_iflow_from_cookie_pairs(&pairs).expect("capture BXAuth cookie");
        let parsed = iflow::IflowCredentials::parse(&captured);
        assert_eq!(
            parsed.effective_bx_auth().as_deref(),
            Some("bxauth_test_123456")
        );

        let sentinel_non_sk = serde_json::json!({
            "storage": { "apiKey": "plain_not_sk_aaa" }
        })
        .to_string();
        assert!(extract_from_sentinel_payload("iflow", &sentinel_non_sk).is_none());

        let sentinel_sk = serde_json::json!({
            "storage": { "apiKey": "sk-test-iflow-aa" }
        })
        .to_string();
        let extracted = extract_from_sentinel_payload("iflow", &sentinel_sk).expect("sk key");
        assert_eq!(
            iflow::IflowCredentials::parse(&extracted)
                .api_key
                .as_deref(),
            Some("sk-test-iflow-aa")
        );
    }

    #[test]
    fn extract_request_target_path_supports_absolute_form_uris() {
        assert_eq!(
            extract_request_target_path("/auth/callback?code=123#frag"),
            "/auth/callback"
        );
        assert_eq!(
            extract_request_target_path("http://127.0.0.1:18234/auth/callback?code=123"),
            "/auth/callback"
        );
        assert_eq!(
            extract_request_target_path("http://localhost:18234/oauth/callback/?state=ok"),
            "/oauth/callback"
        );
    }

    #[tokio::test]
    async fn loopback_callback_accepts_absolute_form_request_uri() {
        let (listener, port) = bind_ephemeral_loopback_listener().await.unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_c = cancelled.clone();
        let server = tokio::spawn(async move {
            wait_loopback_callback(
                listener,
                port,
                "/auth/callback",
                &cancelled_c,
                Duration::from_secs(5),
            )
            .await
        });

        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "GET http://127.0.0.1:{port}/auth/callback?code=abs_ok HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));

        let captured = server.await.unwrap().expect("absolute-form callback");
        assert_eq!(
            captured,
            format!("http://127.0.0.1:{port}/auth/callback?code=abs_ok")
        );
    }

    #[test]
    fn relay_request_rewrite_forces_close_on_non_connect_and_injects_auth() {
        let http_head = "GET http://example.com/a HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic old";
        let rewritten = rewrite_relay_request_head(http_head, "Basic new").unwrap();
        assert!(rewritten.contains("Connection: close\r\nProxy-Connection: close\r\n"));
        assert!(!rewritten.contains("keep-alive"));
        assert!(rewritten.contains("Proxy-Authorization: Basic new\r\n"));
        assert!(!rewritten.contains("Basic old"));

        let connect_head = "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443";
        let connect_rewritten = rewrite_relay_request_head(connect_head, "Basic new").unwrap();
        assert!(!connect_rewritten.contains("Connection: close"));
        assert!(connect_rewritten.contains("Proxy-Authorization: Basic new\r\n"));
    }

    #[tokio::test]
    async fn liveness_fails_closed_on_invalid_proxy_and_4xx_html_or_nonzero_json() {
        let valid_loomy = r#"{"session":"loomy_session_token_abcdef1234567890"}"#;
        let err = verify_captured_credential_liveness(
            "loomy",
            None,
            valid_loomy,
            Some("http://[::1:bad"),
        )
        .await
        .expect_err("invalid proxy must fail closed");
        assert!(err.contains("代理配置无效"));

        assert!(evaluate_liveness_http_response(
            "loomy",
            400,
            "text/html; charset=utf-8",
            "<html><body>Login</body></html>"
        )
        .is_err());
        assert!(evaluate_liveness_http_response(
            "catpaw",
            400,
            "application/json",
            r#"{"code": 10002, "msg": "token expired"}"#
        )
        .is_err());
        assert!(evaluate_liveness_http_response(
            "loomy",
            503,
            "text/html",
            "<html>503 Service Unavailable</html>"
        )
        .is_ok());
    }

    #[test]
    fn sweep_stale_temp_dirs_removes_only_inactive_prefixed_dirs() {
        let root = tempfile::tempdir().unwrap();
        let stale = root.path().join(format!("{TEMP_DIR_PREFIX}stale001"));
        let active = root.path().join(format!("{TEMP_DIR_PREFIX}active02"));
        let other = root.path().join("unrelated-dir");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let mut active_set = HashSet::new();
        active_set.insert(active.clone());

        let removed = sweep_stale_temp_dirs_in(root.path(), &active_set);
        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(active.exists());
        assert!(other.exists());

        assert!(remove_temp_dir_with_backoff_sync(
            &active,
            &[Duration::from_millis(1)]
        ));
        assert!(!active.exists());
    }

    #[test]
    fn iflow_cookie_capture_exchange_parser_and_device_proxy_pinning() {
        let pairs = vec![
            ("BXAuth".into(), "bxauth_test_aa".into()),
            ("email".into(), "alice@example.com".into()),
            ("waf_tag".into(), "keep_me".into()),
        ];
        let captured = extract_iflow_from_cookie_pairs(&pairs).expect("capture iflow cookie");
        let parsed = iflow::IflowCredentials::parse(&captured);
        assert_eq!(parsed.email.as_deref(), Some("alice@example.com"));
        assert_eq!(
            parsed.effective_bx_auth().as_deref(),
            Some("bxauth_test_aa")
        );

        assert_eq!(
            parse_iflow_exchange_response(200, "application/json", "{}"),
            IflowExchangeOutcome::Unauthenticated("iFlow 换票响应缺少 apiKey（HTTP 200）".into())
        );
        assert!(matches!(
            parse_iflow_exchange_response(503, "text/html", "<html>503</html>"),
            IflowExchangeOutcome::Transient(_)
        ));
        assert!(matches!(
            parse_iflow_exchange_response(200, "application/json", r#"{"code":405,"msg":"POST"}"#),
            IflowExchangeOutcome::MethodNotAllowed(_)
        ));
        assert_eq!(
            parse_iflow_exchange_response(
                200,
                "application/json",
                r#"{"success":true,"data":{"apiKey":"sk_test_1","expireTime":1760000000}}"#,
            ),
            IflowExchangeOutcome::Success {
                api_key: "sk_test_1".into(),
                expire_time: Some(1_760_000_000),
            }
        );

        let merged = merge_iflow_cookie_header(Some("waf_tag=keep_me; BXAuth=old_bx"), "new_bx");
        assert!(merged.contains("waf_tag=keep_me"));
        assert!(merged.contains("BXAuth=new_bx"));
        assert!(!merged.contains("old_bx"));

        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'BXAuth'"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'bx_auth'"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'bxAuth'"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("'bxauth'"));

        remember_device_oauth_proxy("qwen-code", "sess-test-1", Some("node-a".into()), 300);
        assert_eq!(
            resolve_device_oauth_poll_node("qwen-code", "sess-test-1", Some("__auto__"), false),
            Some("node-a".into())
        );
        assert_eq!(
            resolve_device_oauth_poll_node("qwen-code", "sess-test-1", Some("__auto__"), true),
            Some("node-a".into())
        );
        assert_eq!(
            resolve_device_oauth_poll_node("qwen-code", "sess-test-1", Some("__auto__"), true),
            None
        );
    }

    #[test]
    fn opencode_zen_and_bailian_coding_specs_and_capture_work() {
        let make_req = |platform: &str| WebviewLoginStartRequest {
            platform: platform.into(),
            account_name: None,
            realm: Some("cn".into()),
            client_surface: None,
            proxy_node_id: None,
            auto_pin_machine_id: None,
            authorize_url: None,
            oauth_session_id: None,
        };

        assert_eq!(normalize_platform("opencode_zen"), "opencode-zen");
        assert_eq!(normalize_platform("zen"), "opencode-zen");
        assert_eq!(normalize_platform("bailian_coding"), "bailian-coding");
        assert_eq!(normalize_platform("dashscope-coding"), "bailian-coding");
        assert_eq!(normalize_platform("bailian"), "bailian");

        let zen_spec = resolve_platform_spec(&make_req("opencode-zen"), "opencode-zen").unwrap();
        assert_eq!(zen_spec.mode, LoginMode::CookieCapture);
        assert_eq!(zen_spec.start_url, "https://opencode.ai/zen");
        assert!(zen_spec.init_script.is_some());

        let bl_spec = resolve_platform_spec(&make_req("bailian-coding"), "bailian-coding").unwrap();
        assert_eq!(bl_spec.mode, LoginMode::CookieCapture);
        assert_eq!(bl_spec.start_url, "https://bailian.console.aliyun.com");
        assert!(bl_spec.init_script.is_some());

        let zen_cookie =
            extract_opencode_zen_from_cookie_pairs(&[("api_key".into(), "oc_sk_test1".into())])
                .expect("capture oc_sk_ cookie");
        assert_eq!(
            opencode_zen::OpencodeZenCredentials::parse(&zen_cookie)
                .api_key
                .as_deref(),
            Some("oc_sk_test1")
        );

        let zen_sentinel = serde_json::json!({
            "storage": { "zen": { "key": "oc_sk_test2" } }
        })
        .to_string();
        let zen_extracted =
            extract_from_sentinel_payload("opencode-zen", &zen_sentinel).expect("oc_sk_ sentinel");
        assert_eq!(
            opencode_zen::OpencodeZenCredentials::parse(&zen_extracted)
                .api_key
                .as_deref(),
            Some("oc_sk_test2")
        );

        let bl_cookie_non_sp =
            extract_bailian_coding_from_cookie_pairs(&[("api_key".into(), "sk-regular-1".into())]);
        assert!(bl_cookie_non_sp.is_none());

        let bl_cookie =
            extract_bailian_coding_from_cookie_pairs(&[("key".into(), "sk-sp-test1".into())])
                .expect("capture sk-sp- cookie");
        assert_eq!(
            bailian_coding::BailianCodingCredentials::parse(&bl_cookie)
                .api_key
                .as_deref(),
            Some("sk-sp-test1")
        );

        let bl_sentinel = serde_json::json!({
            "storage": { "cfg": { "codingKey": "sk-sp-test2" } }
        })
        .to_string();
        let bl_extracted =
            extract_from_sentinel_payload("bailian-coding", &bl_sentinel).expect("sk-sp- sentinel");
        assert_eq!(
            bailian_coding::BailianCodingCredentials::parse(&bl_extracted)
                .api_key
                .as_deref(),
            Some("sk-sp-test2")
        );
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("oc_sk_"));
        assert!(LOCALSTORAGE_SENTINEL_SCRIPT.contains("sk-sp-"));
    }
}
