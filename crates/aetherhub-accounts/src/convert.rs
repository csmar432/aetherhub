//! web → session 转换：把一把还活着的**网站** web token 换成真正的**桌面** session token。
//!
//! ## 为什么需要它
//!
//! `type=web` 的 token（网站 WorkOS 会话，`WorkosCursorSessionToken` cookie 里那把）**不能**
//! 直接写进 Cursor 的登录态：写进去 Cursor 一续期就收到服务端的 `shouldLogout: true`，走登出
//! 流程把这个 WorkOS 会话终止，号就掉了（2026-09-16 真机：joshua / jessica）。判据见
//! [`crate::model::Account::can_write_cursor_login`]。
//!
//! 但这把 web token 的网站会话此刻是活的，可以**无密码、无验证码**地完成一次 Cursor 官方的
//! `loginDeepControl` 深链登录，服务端就发一把真正的桌面 `type=session` access **加一把 refresh**
//! 回来。真机验证过三件事：
//! - 带着 web cookie 打开登录页，服务端直接认出账号，不需要再输密码 / 验证码；
//! - 换出来的 access 是 `type=session`、refresh 能反复 `/oauth/token` 续期（durable）；
//! - **转换不作废原来的 web 会话**（换完原 token 还能读 api2）。
//!
//! 转换之后这个号就带上了 refresh，从「仅会话（到期就废）」升级成长期号，可以一直切。
//!
//! ## 边界
//!
//! - 只在切号入口或「凭证与配置」页按需调用（遇到 web-only 号时），**不进任何自动路径**——
//!   它毕竟是拿用户的网站会话去官方登录端点走一遭，该由用户点下去触发。
//! - `loginDeepCallbackControl` 要求双提交 CSRF（先 `GET /api/csrf-token` 种下 `csrf-token`
//!   cookie 并取回 token，POST 时带 `x-csrf-token` 头）。
//! - 上游对离线太久的网站会话会回 `403 FRESH_SIGN_IN_REQUIRED`（要求浏览器重走一次交互式登录），
//!   遇到时直接如实告知用户改走 OAuth 授权，不再笼统报成「会话已过期」或白等 20 秒轮询超时。

use crate::oauth::OauthTokens;
use aetherhub_core::{AppError, ErrorCode, Result, Secret};
use reqwest::cookie::CookieStore;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WEBSITE: &str = "https://cursor.com";
const POLL_BASE: &str = "https://api2.cursor.sh";
const CSRF_HEADER: &str = "x-csrf-token";
const UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

struct Endpoints<'a> {
    website: &'a str,
    poll_base: &'a str,
}

const PRODUCTION: Endpoints<'static> = Endpoints {
    website: WEBSITE,
    poll_base: POLL_BASE,
};

/// 拿 `user_xxx` + 一把活着的 web JWT，换出桌面 session + refresh。
///
/// `user_id` 是 `WorkosCursorSessionToken` cookie 里 `::` 前面那截；`jwt` 是后面那截裸 JWT。
pub async fn web_to_session(user_id: &str, jwt: &str) -> Result<OauthTokens> {
    let proxy = crate::service::current_outbound_proxy();
    web_to_session_with_proxy(user_id, jwt, proxy.as_deref()).await
}

pub async fn web_to_session_with_proxy(
    user_id: &str,
    jwt: &str,
    proxy_url: Option<&str>,
) -> Result<OauthTokens> {
    web_to_session_against(&PRODUCTION, user_id, jwt, proxy_url).await
}

async fn web_to_session_against(
    endpoints: &Endpoints<'_>,
    user_id: &str,
    jwt: &str,
    proxy_url: Option<&str>,
) -> Result<OauthTokens> {
    let user_id = user_id.trim();
    let jwt = jwt.trim();
    if user_id.is_empty() || jwt.is_empty() {
        return Err(AppError::invalid("缺 user_id 或 web token，换不了。")
            .with_hint("这个号没有可用的网站会话；粘一份新的 session token，或用密码授权。"));
    }

    // PKCE：verifier 留在本进程，challenge = sha256(verifier)。
    use base64::Engine;
    use rand::Rng;
    use sha2::{Digest, Sha256};
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = b64.encode(raw);
    let challenge = b64.encode(Sha256::digest(verifier.as_bytes()));
    let uuid = uuid::Uuid::new_v4().to_string();

    // 专用带 cookie jar 的客户端：把 web token 放进 jar，打开登录页与 `/api/csrf-token` 时服务端
    // 还会种下 `cursor-web-target-*` 与 `csrf-token` cookie，后面 callbackControl 要连着一起带。
    // 手动拼 Cookie 头和 jar 混用容易互相覆盖，所以统一交给 jar。
    let jar = Arc::new(reqwest::cookie::Jar::default());
    let website = endpoints.website.trim_end_matches('/');
    let site: reqwest::Url = website
        .parse()
        .map_err(|e| AppError::internal(format!("URL 解析失败：{e}")))?;
    let site_host = site.host_str().unwrap_or("").to_ascii_lowercase();
    let cookie_line = if site_host == "cursor.com" {
        format!("WorkosCursorSessionToken={user_id}%3A%3A{jwt}; Domain=.cursor.com; Path=/")
    } else {
        format!("WorkosCursorSessionToken={user_id}%3A%3A{jwt}; Path=/")
    };
    jar.add_cookie_str(&cookie_line, &site);

    let allowed_host = site_host;
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        // 同站重定向照常跟；一旦跳去 api.workos.com 等外部授权域，说明网站会话不被认，
        // 当场停在 3xx，别跟着拉回一页 200 的登录 HTML 再去白等 20 秒 auth/poll 超时。
        let target_host = attempt.url().host_str().unwrap_or("").to_ascii_lowercase();
        let same_site = target_host == allowed_host
            || (allowed_host == "cursor.com" && target_host.ends_with(".cursor.com"));
        if same_site {
            if attempt.previous().len() >= 10 {
                attempt.error("重定向次数过多")
            } else {
                attempt.follow()
            }
        } else {
            attempt.stop()
        }
    });

    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(UA)
        .redirect(redirect_policy)
        .cookie_provider(jar.clone());
    if let Some(url) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match reqwest::Proxy::all(url) {
            Ok(proxy) => {
                let proxy =
                    proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
                builder = builder.no_proxy().proxy(proxy);
            }
            Err(err) => {
                tracing::warn!(%err, proxy = %url, "Cursor web 转换出站代理地址无效，忽略");
            }
        }
    } else if site.host_str() == Some("127.0.0.1") {
        builder = builder.no_proxy();
    }
    let http = builder
        .build()
        .map_err(|e| AppError::internal(format!("构造 HTTP 客户端失败：{e}")))?;

    // 1) 带 web cookie 打开 loginDeepControl，拿 bootstrap cookie（同站重定向照跟）。
    //    若这一步本身就 3xx 跳向了 SpaceXSI / xAI 统一登录门户（`accounts.spacexsi.com` 等），
    //    说明该账号已迁入 Grok Build 统一认证，旧版 `.cursor.com` Cookie 无法免交互换票，当场返回清晰说明。
    let login_url =
        format!("{website}/loginDeepControl?challenge={challenge}&uuid={uuid}&mode=login");
    let init_resp = http
        .get(&login_url)
        .send()
        .await
        .map_err(|e| AppError::network(format!("打开 Cursor 登录页失败：{e}")))?;
    if init_resp.status().is_redirection() {
        let loc = init_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        if is_spacexsi_sso_redirect(loc) {
            return Err(spacexsi_sso_redirect_error());
        }
    }

    // 2) 取双提交 CSRF token（服务端同时种 `csrf-token` cookie 并返回 `{"token":"…"}`）。
    let csrf_url = format!("{website}/api/csrf-token");
    let csrf_token = fetch_csrf_token(&http, &jar, &site, &csrf_url, &login_url).await?;

    // 3) 完成登录（浏览器里点「继续」做的事）。
    //    - 200：会话通过，去轮询 auth/poll 拿桌面 token；
    //    - 3xx（跳 WorkOS 或 SpaceXSI）：网站会话已过期或已迁入统一认证；
    //    - 403 `FRESH_SIGN_IN_REQUIRED`：会话虽在，但上游要求交互式重登，不允许旧 cookie 静默换票。
    let callback_url = format!("{website}/api/auth/loginDeepCallbackControl");
    let body = serde_json::json!({
        "uuid": uuid,
        "challenge": challenge,
        "redirectTarget": "cursor",
        "mobile": false,
    });
    let mut req = http
        .post(&callback_url)
        .header("origin", website)
        .header("referer", &login_url);
    if let Some(token) = csrf_token.as_deref() {
        req = req.header(CSRF_HEADER, token);
    }
    let cb = req
        .json(&body)
        .send()
        .await
        .map_err(|e| AppError::network(format!("完成 Cursor 登录失败：{e}")))?;
    let status = cb.status();
    if !status.is_success() {
        let location = cb
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let resp_body = cb.text().await.unwrap_or_default();
        return Err(classify_callback_failure(
            status.as_u16(),
            status.is_redirection(),
            location.as_deref(),
            &resp_body,
        ));
    }

    // 4) 轮询 auth/poll 拿桌面 token（api2，凭 verifier，不需要 cookie）。
    let poll_base = endpoints.poll_base.trim_end_matches('/');
    poll_tokens(&http, poll_base, &uuid, &verifier).await
}

async fn fetch_csrf_token(
    http: &reqwest::Client,
    jar: &reqwest::cookie::Jar,
    site: &reqwest::Url,
    csrf_url: &str,
    referer: &str,
) -> Result<Option<String>> {
    if let Some(existing) = read_csrf_cookie(jar, site) {
        return Ok(Some(existing));
    }
    let res = http
        .get(csrf_url)
        .header("accept", "application/json")
        .header("referer", referer)
        .send()
        .await
        .map_err(|e| AppError::network(format!("获取 Cursor CSRF 令牌失败：{e}")))?;
    if !res.status().is_success() {
        return Ok(read_csrf_cookie(jar, site));
    }
    if let Ok(json) = res.json::<serde_json::Value>().await {
        if let Some(tok) = json
            .get("token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(tok.to_string()));
        }
    }
    Ok(read_csrf_cookie(jar, site))
}

fn read_csrf_cookie(jar: &reqwest::cookie::Jar, site: &reqwest::Url) -> Option<String> {
    let header = jar.cookies(site)?;
    let raw = header.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((name, val)) = part.split_once('=') {
            if matches!(name.trim(), "csrf-token" | "cursor-csrf-token") {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn is_spacexsi_sso_redirect(target: Option<&str>) -> bool {
    let Some(raw) = target else { return false };
    let lower = raw.to_ascii_lowercase();
    lower.contains("spacexsi.com") || lower.contains("auth.x.ai") || lower.contains("grok.com")
}

fn spacexsi_sso_redirect_error() -> AppError {
    AppError::new(
        ErrorCode::Unauthorized,
        "登录已跳转至 Grok Build / SpaceXSI 统一认证（accounts.spacexsi.com），旧版 cursor.com 网站 Cookie 无法免交互换票。",
    )
    .with_hint(
        "请对该账号点一次「授权」，在隐私窗口完成 Grok Build 登录以直接拿到长期 refresh_token。",
    )
}

fn classify_callback_failure(
    status: u16,
    is_redirect: bool,
    location: Option<&str>,
    body: &str,
) -> AppError {
    let trimmed = body.trim();
    if is_redirect
        && (is_spacexsi_sso_redirect(location) || is_spacexsi_sso_redirect(Some(trimmed)))
    {
        return spacexsi_sso_redirect_error();
    }
    if trimmed == "FRESH_SIGN_IN_REQUIRED" {
        return AppError::new(
            ErrorCode::Unauthorized,
            "Cursor 要求重新完成一次登录，不能直接用这把旧网站会话换出桌面凭证（FRESH_SIGN_IN_REQUIRED）。",
        )
        .with_hint(
            "上游已限制离线保存的网站 Cookie 免交互换票。请对该账号点一次 OAuth 在浏览器里完成登录以拿到 refresh_token，或在刚完成网页登录时立即转换。",
        );
    }

    let parsed_json = serde_json::from_str::<serde_json::Value>(trimmed).ok();
    let err_code = parsed_json
        .as_ref()
        .and_then(|v| v.get("error").or_else(|| v.get("code")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if err_code.eq_ignore_ascii_case("Invalid CSRF token")
        || err_code.eq_ignore_ascii_case("invalid_csrf_token")
    {
        return AppError::new(
            ErrorCode::Upstream,
            "换桌面登录被 Cursor 的 CSRF 校验拒绝。",
        )
        .with_hint("稍后再试一次；若持续出现，说明 Cursor 登录页的 CSRF 校验规则又有变动。");
    }

    let step_up = (status == 403
        && parsed_json
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(|v| v.as_str())
            .is_some())
        || (status == 409 && trimmed == "approval_required");
    if step_up {
        return AppError::new(
            ErrorCode::Unauthorized,
            "Cursor 要求对该账号做额外本人确认，无法免交互换出桌面登录。",
        )
        .with_hint("请改用 OAuth 在浏览器里完成一次交互式登录以拿到 refresh_token。");
    }

    let _ = is_redirect;
    AppError::new(
        ErrorCode::Unauthorized,
        "Cursor 没认出这个号的网站会话，换不出桌面登录。",
    )
    .with_hint(
        "这把 web token 的网站会话可能已经过期或被登出。到凭证页粘一份新的 session token，\
         或用 OAuth / 密码授权一次拿到 refresh_token。",
    )
}

async fn poll_tokens(
    http: &reqwest::Client,
    poll_base: &str,
    uuid: &str,
    verifier: &str,
) -> Result<OauthTokens> {
    let url = format!(
        "{poll_base}/auth/poll?uuid={}&verifier={}",
        enc(uuid),
        enc(verifier)
    );
    let started = Instant::now();
    // callbackControl 已经 200，token 通常立刻就在；给 20 秒兜住服务端落库的短暂延迟。
    let deadline = Duration::from_secs(20);
    let mut last: Option<u16> = None;
    while started.elapsed() < deadline {
        match http
            .get(&url)
            .header("accept", "application/json")
            .send()
            .await
        {
            Ok(res) => {
                last = Some(res.status().as_u16());
                if res.status().is_success() {
                    if let Ok(json) = res.json::<serde_json::Value>().await {
                        if let Some(t) = read_tokens(&json) {
                            return Ok(t);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
    Err(AppError::new(
        ErrorCode::OauthTimeout,
        format!(
            "换桌面 token 超时（最后状态 {}）。",
            last.map(|s| s.to_string())
                .unwrap_or_else(|| "无响应".into())
        ),
    )
    .with_hint("网络抖动，稍后再点一次切号即可。"))
}

fn read_tokens(json: &serde_json::Value) -> Option<OauthTokens> {
    let pick = |keys: [&str; 2]| -> Option<String> {
        keys.iter().find_map(|k| {
            let s = json.get(*k)?.as_str()?.trim();
            (!s.is_empty()).then(|| s.to_string())
        })
    };
    let email = json
        .get("email")
        .or_else(|| json.pointer("/user/email"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(OauthTokens {
        access_token: Secret::new(pick(["access_token", "accessToken"])?),
        refresh_token: Secret::new(pick(["refresh_token", "refreshToken"])?),
        auth_id: pick(["auth_id", "authId"]),
        email,
    })
}

fn enc(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_credentials_are_rejected_before_any_network() {
        let err = web_to_session("", "jwt").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
        let err = web_to_session("user_1", "  ").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }

    #[test]
    fn read_tokens_takes_either_casing() {
        let camel = serde_json::json!({"accessToken":"at","refreshToken":"rt","authId":"aid"});
        let t = read_tokens(&camel).unwrap();
        assert_eq!(t.access_token.expose(), "at");
        assert_eq!(t.refresh_token.expose(), "rt");
        assert_eq!(t.auth_id.as_deref(), Some("aid"));
        let snake = serde_json::json!({"access_token":"at","refresh_token":"rt"});
        assert!(read_tokens(&snake).is_some());
        // 缺 refresh 就不算成功（web 转换必须同时拿到两把）。
        assert!(read_tokens(&serde_json::json!({"access_token":"at"})).is_none());
    }

    #[test]
    fn callback_failures_are_classified_with_actionable_messages() {
        let fresh = classify_callback_failure(403, false, None, "FRESH_SIGN_IN_REQUIRED\n");
        assert_eq!(fresh.code, ErrorCode::Unauthorized);
        assert!(fresh.message.contains("FRESH_SIGN_IN_REQUIRED"));
        assert!(fresh.hint.unwrap().contains("OAuth"));

        let csrf = classify_callback_failure(403, false, None, r#"{"error":"Invalid CSRF token"}"#);
        assert_eq!(csrf.code, ErrorCode::Upstream);
        assert!(csrf.message.contains("CSRF"));

        let step_up = classify_callback_failure(403, false, None, r#"{"kind":"required"}"#);
        assert_eq!(step_up.code, ErrorCode::Unauthorized);
        assert!(step_up.message.contains("本人确认"));

        let redirect = classify_callback_failure(
            307,
            true,
            Some("https://api.workos.com/user_management/authorize"),
            "",
        );
        assert_eq!(redirect.code, ErrorCode::Unauthorized);
        assert!(redirect.message.contains("没认出这个号的网站会话"));

        let spacexsi = classify_callback_failure(
            302,
            true,
            Some("https://accounts.spacexsi.com/oauth2/auth"),
            "",
        );
        assert_eq!(spacexsi.code, ErrorCode::Unauthorized);
        assert!(spacexsi.message.contains("accounts.spacexsi.com"));
    }

    /// 极简本地 HTTP 桩：顺序处理期待的请求并返回预设响应，顺手把收到的请求头记录下来断言。
    fn spawn_stub_server(
        exchanges: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::with_capacity(exchanges.len());
            for (expected_prefix, raw_resp) in exchanges {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut tmp).unwrap();
                    if n == 0 {
                        break buf.len();
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = stream.read(&mut tmp).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let first_line = head.lines().next().unwrap_or("").to_string();
                assert!(
                    first_line.starts_with(expected_prefix),
                    "expected `{expected_prefix}`, got `{first_line}`"
                );
                seen.push((first_line, head.to_ascii_lowercase()));
                stream.write_all(raw_resp.as_bytes()).unwrap();
                let _ = stream.flush();
            }
            seen
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn web_to_session_sends_double_submit_csrf_and_polls_tokens() {
        let (base, handle) = spawn_stub_server(vec![
            (
                "GET /loginDeepControl?",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ),
            (
                "GET /api/csrf-token",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: csrf-token=csrf_tok_123; Path=/\r\nContent-Length: 24\r\nConnection: close\r\n\r\n{\"token\":\"csrf_tok_123\"}",
            ),
            (
                "POST /api/auth/loginDeepCallbackControl",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            ),
            (
                "GET /auth/poll?",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{\"accessToken\":\"sess_jwt\",\"refreshToken\":\"ref_jwt\",\"authId\":\"u\"}",
            ),
        ]);
        let endpoints = Endpoints {
            website: &base,
            poll_base: &base,
        };
        let tokens = web_to_session_against(&endpoints, "user_01", "web_jwt", None)
            .await
            .unwrap();
        assert_eq!(tokens.access_token.expose(), "sess_jwt");
        assert_eq!(tokens.refresh_token.expose(), "ref_jwt");

        let seen = handle.join().unwrap();
        let callback_headers = &seen[2].1;
        assert!(
            callback_headers.contains("x-csrf-token: csrf_tok_123"),
            "missing x-csrf-token header in:\n{callback_headers}"
        );
        assert!(
            callback_headers.contains("csrf-token=csrf_tok_123")
                && callback_headers.contains("workoscursorsessiontoken=user_01%3a%3aweb_jwt"),
            "missing session or csrf cookie in:\n{callback_headers}"
        );
    }

    #[tokio::test]
    async fn web_to_session_surfaces_fresh_sign_in_required_and_stops_cross_origin_redirect() {
        let (base1, h1) = spawn_stub_server(vec![
            (
                "GET /loginDeepControl?",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ),
            (
                "GET /api/csrf-token",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: csrf-token=t1; Path=/\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"token\":\"t1\"}",
            ),
            (
                "POST /api/auth/loginDeepCallbackControl",
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 22\r\nConnection: close\r\n\r\nFRESH_SIGN_IN_REQUIRED",
            ),
        ]);
        let err = web_to_session_against(
            &Endpoints {
                website: &base1,
                poll_base: &base1,
            },
            "user_01",
            "web_jwt",
            None,
        )
        .await
        .unwrap_err();
        h1.join().unwrap();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(err.message.contains("FRESH_SIGN_IN_REQUIRED"));

        // 未认出会话时上游 307 跳 api.workos.com：应当场停下报错，绝不能跟出去或进 20 秒轮询。
        let (base2, h2) = spawn_stub_server(vec![
            (
                "GET /loginDeepControl?",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ),
            (
                "GET /api/csrf-token",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: csrf-token=t2; Path=/\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"token\":\"t2\"}",
            ),
            (
                "POST /api/auth/loginDeepCallbackControl",
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://api.workos.com/user_management/authorize\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        ]);
        let err2 = web_to_session_against(
            &Endpoints {
                website: &base2,
                poll_base: &base2,
            },
            "user_01",
            "web_jwt",
            None,
        )
        .await
        .unwrap_err();
        h2.join().unwrap();
        assert_eq!(err2.code, ErrorCode::Unauthorized);
        assert!(err2.message.contains("没认出这个号的网站会话"));

        // 首跳直接 307 到 SpaceXSI 统一门户时，应当场短路返回明确提示，不再白打 csrf-token 和 callback。
        let (base3, h3) = spawn_stub_server(vec![(
            "GET /loginDeepControl?",
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://accounts.spacexsi.com/authorize\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )]);
        let err3 = web_to_session_against(
            &Endpoints {
                website: &base3,
                poll_base: &base3,
            },
            "user_01",
            "web_jwt",
            None,
        )
        .await
        .unwrap_err();
        h3.join().unwrap();
        assert_eq!(err3.code, ErrorCode::Unauthorized);
        assert!(err3.message.contains("accounts.spacexsi.com"));
    }
}
