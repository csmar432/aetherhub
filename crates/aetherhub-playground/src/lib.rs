//! `aetherhub-playground` —— 游乐场：多轮对话 + 生图，会话与图片都落本地。
//!
//! 它站在中转 API 那副面孔的**使用**一侧：模型广场告诉你能调什么，接入页告诉你客户端
//! 怎么配，这里直接让你用起来——用的是和客户端完全相同的地址、钥匙与链路。
//!
//! 分层：
//! - [`model`]：领域类型（前端 `ipc/playground.ts` 的镜像）；
//! - [`store`]：三张表的读写（表结构在 `aetherhub-store` 迁移 v3）；
//! - [`images`]：`/v1/images/generations` 客户端 + 图片 / 视频格式嗅探；
//! - [`videos`]：`/v1/videos/*` 客户端（提交 → 轮询 → 拉成片）；
//! - [`service`]：把以上串起来——发一轮、出一批图、出一段视频、停、切回来接着看。
//!
//! 视频和图共用 `playground_images` 表与 `aetherhub-image://` 协议口：区别只在 MIME。
//! 对话的 SSE 解析借 `aetherhub_gateway::playground`，不再写第二份。
//! 号源怎么解成地址与口令不在这里（那要认识网关服务和 shop 会话），由 Tauri 层做。

pub mod images;
pub mod model;
pub mod service;
pub mod store;
pub mod videos;

pub use model::{
    Asset, Attachment, Endpoint, ImageRef, ImageRequest, Kind, Message, Role, Source, Thread,
    ThreadDetail, ThreadSummary, Usage, VideoRequest,
};
pub use service::{ActiveRun, PlaygroundService};

use aetherhub_core::AppError;
use std::net::IpAddr;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

static OUTBOUND_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

#[cfg(test)]
pub(crate) static PROXY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn proxy_slot() -> &'static RwLock<Option<String>> {
    OUTBOUND_PROXY.get_or_init(|| RwLock::new(None))
}

/// 配置游乐场访问非回环地址（外部图片/视频 CDN、远端中转网关）时使用的出站代理。
///
/// 传 `None` 或空白串则清除显式代理，恢复跟随系统代理；
/// 回环地址（`127.0.0.1` / `localhost` / `[::1]`）始终 `.no_proxy()` 直连，不受此项影响。
pub fn set_outbound_proxy(url: Option<String>) {
    let cleaned = url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    match proxy_slot().write() {
        Ok(mut guard) => *guard = cleaned,
        Err(poisoned) => *poisoned.into_inner() = cleaned,
    }
}

/// 读取当前配置的出站代理地址。
pub fn outbound_proxy() -> Option<String> {
    match proxy_slot().read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// 判断 URL 的目标主机是否为本机回环地址（`127.0.0.0/8`、`localhost`、`*.localhost`、`[::1]`）。
///
/// 本地网关走回环地址时必须绕过系统代理（`.no_proxy()`），否则 macOS / Windows 上开着
/// Clash / Surge 等系统代理时会把 `http://127.0.0.1:8787` 劫持过去并回 `502`。
pub fn is_loopback_url(url: &str) -> bool {
    let raw = url.trim();
    if raw.is_empty() {
        return false;
    }
    let rest = match raw.split_once("://") {
        Some((_, r)) => r,
        None => raw,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
        match after_bracket.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else if host_port.bytes().filter(|&b| b == b':').count() <= 1 {
        host_port
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
    } else {
        host_port
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".localhost") && lower.len() > ".localhost".len() {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    false
}

pub(crate) fn build_http_client(
    loopback: bool,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
    outbound_proxy_override: Option<&str>,
) -> Result<reqwest::Client, AppError> {
    let mut builder = reqwest::Client::builder().connect_timeout(connect_timeout);
    if let Some(timeout) = total_timeout {
        builder = builder.timeout(timeout);
    }
    if loopback {
        builder = builder.http1_only().no_proxy();
    } else if let Some(proxy_url) = outbound_proxy_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|e| AppError::internal(format!("出站代理地址无效（{proxy_url}）：{e}")))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| AppError::internal(format!("http 客户端初始化失败：{e}")))
}

pub(crate) fn http_client_for_url(
    url: &str,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
) -> Result<reqwest::Client, AppError> {
    let proxy = outbound_proxy();
    build_http_client(
        is_loopback_url(url),
        connect_timeout,
        total_timeout,
        proxy.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_url_detection_checks_host_only() {
        assert!(is_loopback_url("http://127.0.0.1:8787"));
        assert!(is_loopback_url(
            "http://127.0.0.1:8787/v1/videos/generations"
        ));
        assert!(is_loopback_url("http://127.0.0.2:9000/v1"));
        assert!(is_loopback_url("http://localhost:8787"));
        assert!(is_loopback_url("http://LOCALHOST/v1/images/generations"));
        assert!(is_loopback_url("http://api.localhost:8787/v1"));
        assert!(is_loopback_url("http://[::1]:8787/v1"));
        assert!(is_loopback_url("http://[::1]/v1"));
        assert!(is_loopback_url("http://[::ffff:127.0.0.1]:8787/v1"));

        // 外部 CDN 路径或查询串里出现 localhost / 127.0.0.1 不能误判成回环，否则会变成 .no_proxy() 漏代理。
        assert!(!is_loopback_url(
            "https://cdn.example.com/127.0.0.1/localhost.png"
        ));
        assert!(!is_loopback_url(
            "https://cdn.example.com/img.png?origin=http://localhost:8787"
        ));
        assert!(!is_loopback_url("https://localhost.evil.example/a.mp4"));
        assert!(!is_loopback_url("https://api.openai.com/v1"));
        assert!(!is_loopback_url("http://.localhost:8787"));
        assert!(!is_loopback_url("http://[::1"));
        assert!(!is_loopback_url(""));
    }

    #[test]
    fn outbound_proxy_trims_and_clears_blank_values() {
        let _guard = PROXY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set_outbound_proxy(Some("  http://127.0.0.1:7890  ".into()));
        assert_eq!(outbound_proxy().as_deref(), Some("http://127.0.0.1:7890"));
        set_outbound_proxy(Some("   ".into()));
        assert_eq!(outbound_proxy(), None);
        set_outbound_proxy(None);
        assert_eq!(outbound_proxy(), None);
    }

    #[test]
    fn build_http_client_ignores_bad_proxy_on_loopback_and_validates_on_external() {
        assert!(build_http_client(
            true,
            Duration::from_secs(5),
            None,
            Some("not a valid proxy url"),
        )
        .is_ok());
        assert!(build_http_client(
            false,
            Duration::from_secs(5),
            None,
            Some("http://127.0.0.1:7890"),
        )
        .is_ok());
        assert!(
            build_http_client(false, Duration::from_secs(5), None, Some("://bad-proxy"),).is_err()
        );
    }
}
