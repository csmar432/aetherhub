//! 登录态保活和一轮网页生成。
//!
//! `__Secure-1PSID` 是长期身份。真正会过期的是 `__Secure-1PSIDTS`（大约 30 分钟）。
//! 导入后先打 accounts.google.com 的哨兵轮转把它换出来，再去要页面里的 XSRF。

use crate::protocol::{
    extract_bl, extract_upstream_model, extract_xsrf, full_size_image_url,
    generated_images_in_line, image_host_allowed, is_xsrf_error, merge_set_cookie,
    normalize_cookie, parse_follow, prepare_follow, reasoning_in_line, texts_in_line, DeltaTracker,
    FollowUp, WebImage, CHROME_UA, DEFAULT_BL, PAGE_URL,
};
use reqwest::header::{CONTENT_TYPE, LOCATION, SET_COOKIE};

/// 生成时两片之间最多等多久。整段不限时：带思考的长回答本来就要好几分钟，按总时长掐会把
/// 正在稳定出字的回答一起杀掉。
const STREAM_IDLE: std::time::Duration = std::time::Duration::from_secs(120);

/// 换票、开页这类一次性请求的总时长上限。生成请求只等到响应头，正文按 `STREAM_IDLE` 管。
const QUICK_REQUEST: std::time::Duration = std::time::Duration::from_secs(30);
/// 同一份登录态的 `(xsrf, bl)` 温热缓存时长，避免每轮对话都重抓 `GET /app` 整张 HTML 页面。
const WARM_APP_TTL: std::time::Duration = std::time::Duration::from_secs(600);
const MAX_WARM_SESSIONS: usize = 64;
const BYPASS_LOCAL: &str =
    "127.0.0.1,localhost,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,.local";

struct WarmAppEntry {
    key: String,
    fetched_at: std::time::Instant,
    cookie: String,
    xsrf: String,
    bl: String,
}

static WARM_APP_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<WarmAppEntry>>,
> = std::sync::OnceLock::new();

fn cookie_cache_key(cookie: &str) -> String {
    let norm = normalize_cookie(cookie);
    // Deterministic 128-bit FNV-1a (two seeded 64-bit lanes) — zero external crate needed.
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in norm.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0100_0000_01b3) ^ (b as u64);
    }
    format!("{h1:016x}{h2:016x}")
}

fn warm_app_get(cookie: &str) -> Option<(String, String, String)> {
    let key = cookie_cache_key(cookie);
    let lock =
        WARM_APP_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    guard.retain(|e| now.saturating_duration_since(e.fetched_at) < WARM_APP_TTL);
    guard
        .iter()
        .find(|e| e.key == key)
        .map(|e| (e.cookie.clone(), e.xsrf.clone(), e.bl.clone()))
}

fn warm_app_put(raw_cookie: &str, merged_cookie: &str, xsrf: &str, bl: &str) {
    let lock =
        WARM_APP_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    for key in [
        cookie_cache_key(raw_cookie),
        cookie_cache_key(merged_cookie),
    ] {
        guard.retain(|e| e.key != key);
        if guard.len() >= MAX_WARM_SESSIONS {
            guard.pop_front();
        }
        guard.push_back(WarmAppEntry {
            key,
            fetched_at: now,
            cookie: merged_cookie.to_string(),
            xsrf: xsrf.to_string(),
            bl: bl.to_string(),
        });
    }
}

fn warm_app_invalidate(cookie: &str) {
    let key = cookie_cache_key(cookie);
    if let Some(lock) = WARM_APP_CACHE.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|e| e.key != key);
    }
}

fn apply_proxy_fail_closed(
    mut builder: reqwest::ClientBuilder,
    proxy: Option<&str>,
) -> reqwest::ClientBuilder {
    let Some(url) = proxy.map(str::trim).filter(|s| !s.is_empty()) else {
        return builder;
    };
    match reqwest::Proxy::all(url) {
        Ok(p) => {
            let p = p.no_proxy(reqwest::NoProxy::from_string(BYPASS_LOCAL));
            builder = builder.no_proxy().proxy(p);
        }
        Err(err) => {
            tracing::error!(%err, proxy = %url, "Gemini Web 出站代理配置无效，启用 Fail-Closed 阻断");
            let dead = reqwest::Proxy::all("http://127.0.0.1:1").expect("static dead proxy");
            builder = builder.no_proxy().proxy(dead);
        }
    }
    builder
}

#[derive(Default)]
struct ProxyClientSlot {
    configured: bool,
    proxy_url: Option<String>,
    client: Option<reqwest::Client>,
}

static OUTBOUND_PROXY: std::sync::OnceLock<std::sync::RwLock<Option<String>>> =
    std::sync::OnceLock::new();
static SESSION_SLOT: std::sync::OnceLock<std::sync::RwLock<ProxyClientSlot>> =
    std::sync::OnceLock::new();
static IMAGE_SLOT: std::sync::OnceLock<std::sync::RwLock<ProxyClientSlot>> =
    std::sync::OnceLock::new();

pub fn set_outbound_proxy(proxy_url: Option<String>) {
    let clean = proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let lock = OUTBOUND_PROXY.get_or_init(|| std::sync::RwLock::new(None));
    *lock.write().expect("gemini web outbound proxy") = clean;
}

fn current_proxy() -> Option<String> {
    OUTBOUND_PROXY
        .get()
        .and_then(|l| l.read().expect("gemini web outbound proxy").clone())
}

fn client_from_slot(
    slot_cell: &'static std::sync::OnceLock<std::sync::RwLock<ProxyClientSlot>>,
    build: impl FnOnce(Option<&str>) -> reqwest::Client,
) -> reqwest::Client {
    let wanted = current_proxy();
    let lock = slot_cell.get_or_init(|| std::sync::RwLock::new(ProxyClientSlot::default()));
    {
        let g = lock.read().expect("gemini client slot");
        if g.configured && g.proxy_url == wanted {
            if let Some(c) = &g.client {
                return c.clone();
            }
        }
    }
    let mut g = lock.write().expect("gemini client slot");
    if g.configured && g.proxy_url == wanted {
        if let Some(c) = &g.client {
            return c.clone();
        }
    }
    let c = build(wanted.as_deref());
    g.configured = true;
    g.proxy_url = wanted;
    g.client = Some(c.clone());
    c
}

/// 进程里按当前代理配置只建一次，之后都是同一个客户端的克隆（`reqwest::Client` 内部是 `Arc`）。
pub fn http_client() -> reqwest::Client {
    client_from_slot(&SESSION_SLOT, |proxy| {
        let b = apply_proxy_fail_closed(
            reqwest::Client::builder()
                .http1_only()
                .connect_timeout(std::time::Duration::from_secs(15)),
            proxy,
        );
        b.build().unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 只有 1PSID 时也去换一张短票。失败不阻断：有的浏览器导出会被设备绑定拒绝。
pub async fn refresh_session(client: &reqwest::Client, cookie: &str) -> String {
    let cookie = normalize_cookie(cookie);
    if crate::protocol::cookie_value(&cookie, "__Secure-1PSID").is_none() {
        return cookie;
    }
    let subset = cookie_subset(&cookie, &["__Secure-1PSID", "__Secure-1PSIDTS"]);
    let resp = client
        .post("https://accounts.google.com/RotateCookies")
        .header("Accept", "*/*")
        .header("Content-Type", "application/json")
        .header("Origin", "https://accounts.google.com")
        .header("User-Agent", CHROME_UA)
        .header("Cookie", subset)
        .body("[000,\"-0000000000000000000\"]")
        .timeout(QUICK_REQUEST)
        .send()
        .await;
    let Ok(resp) = resp else { return cookie };
    if !resp.status().is_success() {
        return cookie;
    }
    let set_cookies = set_cookie_headers(&resp);
    merge_set_cookie(&cookie, &set_cookies)
}

pub async fn open_app(
    client: &reqwest::Client,
    cookie: &str,
) -> Result<(String, String, String), String> {
    let resp = client
        .get(PAGE_URL)
        .header("User-Agent", CHROME_UA)
        .header("Accept", "text/html")
        .header("Cookie", cookie)
        .timeout(QUICK_REQUEST)
        .send()
        .await
        .map_err(|err| format!("打开 Gemini 网页失败：{err}"))?;
    if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
        return Err("Cookie 已被 Gemini 拒绝".into());
    }
    let set_cookies = set_cookie_headers(&resp);
    let html = resp
        .text()
        .await
        .map_err(|err| format!("读取 Gemini 页面失败：{err}"))?;
    let cookie = merge_set_cookie(cookie, &set_cookies);
    let xsrf = extract_xsrf(&html).ok_or_else(|| {
        "页面里没有登录令牌。只贴 __Secure-1PSID 时，需要先换到短票；若仍没有，这份票已经失效。"
            .to_string()
    })?;
    let bl = extract_bl(&html).unwrap_or_else(|| DEFAULT_BL.to_string());
    Ok((cookie, xsrf, bl))
}

pub struct TurnOutput {
    pub text: String,
    pub thinking: String,
    pub upstream_model: Option<String>,
    pub cookie: String,
    pub follow: Option<FollowUp>,
    /// 这一轮生成的图（开着出图工具时才有）。地址要带登录态去拉，见 [`download_image`]。
    pub images: Vec<WebImage>,
}

pub async fn generate(
    client: &reqwest::Client,
    cookie: &str,
    model: &str,
    prompt: &str,
    follow: Option<&FollowUp>,
    on_piece: &mut (dyn FnMut(bool, String) + Send),
) -> Result<TurnOutput, String> {
    let raw_cookie = cookie;
    let (mut cookie, xsrf, bl) = match warm_app_get(raw_cookie) {
        Some(cached) => cached,
        None => {
            let fresh = open_app(client, raw_cookie).await?;
            warm_app_put(raw_cookie, &fresh.0, &fresh.1, &fresh.2);
            fresh
        }
    };
    let mut prepared = prepare_follow(prompt, model, &cookie, &xsrf, &bl, follow);
    let mut resp = post(client, &prepared).await?;
    if resp.status().as_u16() == 400 {
        let set_cookies = set_cookie_headers(&resp);
        let merged = merge_set_cookie(&cookie, &set_cookies);
        let body = resp.text().await.unwrap_or_default();
        if is_xsrf_error(&body) {
            warm_app_invalidate(raw_cookie);
            warm_app_invalidate(&cookie);
            warm_app_invalidate(&merged);
            let fresh = open_app(client, &merged).await?;
            warm_app_put(raw_cookie, &fresh.0, &fresh.1, &fresh.2);
            cookie = fresh.0;
            prepared = prepare_follow(prompt, model, &cookie, &fresh.1, &fresh.2, follow);
            resp = post(client, &prepared).await?;
        } else {
            return Err(format!("Gemini 网页返回 400：{}", clip(&body, 240)));
        }
    }
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        warm_app_invalidate(raw_cookie);
        warm_app_invalidate(&cookie);
        return Err("Cookie 已被 Gemini 拒绝".into());
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Gemini 网页返回 {status}：{}", clip(&body, 240)));
    }
    let set_cookies = set_cookie_headers(&resp);
    let cookie = merge_set_cookie(&cookie, &set_cookies);
    let mut text_tracker = DeltaTracker::default();
    let mut think_tracker = DeltaTracker::default();
    let mut text = String::new();
    let mut thinking = String::new();
    let mut upstream = None;
    let mut images = Vec::new();
    let mut raw = String::new();
    // 按字节攒、按整行解码：一个汉字的三个字节可能被拆在两片里，逐片解码会变成乱码。
    let mut buf: Vec<u8> = Vec::new();
    let mut resp = resp;
    loop {
        // 两片之间最多等这么久。不设整段总时长：长回答本来就要几分钟。
        let next = tokio::time::timeout(STREAM_IDLE, resp.chunk())
            .await
            .map_err(|_| format!("网页版 {} 秒没有新内容", STREAM_IDLE.as_secs()))?;
        let Some(chunk) = next.map_err(|err| format!("读取网页流失败：{err}"))? else {
            break;
        };
        buf.extend_from_slice(&chunk);
        while let Some(idx) = buf.iter().position(|b| *b == b'\n') {
            let bytes: Vec<u8> = buf.drain(..=idx).collect();
            let line = String::from_utf8_lossy(&bytes[..bytes.len() - 1]).into_owned();
            raw.push_str(&line);
            raw.push('\n');
            ingest(
                &line,
                &mut text_tracker,
                &mut think_tracker,
                &mut text,
                &mut thinking,
                &mut upstream,
                &mut images,
                on_piece,
            );
        }
    }
    let rest = String::from_utf8_lossy(&buf).into_owned();
    if !rest.trim().is_empty() {
        raw.push_str(&rest);
        ingest(
            &rest,
            &mut text_tracker,
            &mut think_tracker,
            &mut text,
            &mut thinking,
            &mut upstream,
            &mut images,
            on_piece,
        );
    }
    if text.is_empty() && thinking.is_empty() && images.is_empty() {
        return Err(format!("Gemini 网页没有返回内容帧（{} 字节）", raw.len()));
    }
    let next_turn = follow.map(|f| f.turn + 1).unwrap_or(1);
    Ok(TurnOutput {
        text,
        thinking,
        upstream_model: upstream,
        cookie,
        follow: parse_follow(&raw, next_turn),
        images,
    })
}

#[allow(clippy::too_many_arguments)]
fn ingest(
    line: &str,
    text_tracker: &mut DeltaTracker,
    think_tracker: &mut DeltaTracker,
    text: &mut String,
    thinking: &mut String,
    upstream: &mut Option<String>,
    images: &mut Vec<WebImage>,
    on_piece: &mut (dyn FnMut(bool, String) + Send),
) {
    if let Some(name) = extract_upstream_model(line) {
        *upstream = Some(name);
    }
    // 每一帧都是目前为止的全量：有图的最后一帧说了算。
    let found = generated_images_in_line(line);
    if !found.is_empty() {
        *images = found;
    }
    if let Some(full) = reasoning_in_line(line) {
        let delta = think_tracker.push(&full);
        if !delta.is_empty() {
            thinking.push_str(&delta);
            on_piece(true, delta);
        }
    }
    for full in texts_in_line(line) {
        let delta = text_tracker.push(&full);
        if !delta.is_empty() {
            text.push_str(&delta);
            on_piece(false, delta);
        }
    }
}

/// 一张生成图的字节上限。原图（`=s2048`）一般一两 MB，40 MB 已经是「不对劲」的量。
const MAX_IMAGE_BYTES: usize = 40 * 1024 * 1024;

/// 拉图最多跟几次跳转。
const MAX_IMAGE_HOPS: usize = 5;

/// 拉图专用的客户端：**不自动跟跳转**。原图地址会跳到另一个 Google 域名，reqwest 自动跳转
/// 时一换主机就把 Cookie 头摘掉，那一跳就成了匿名请求。所以手动跟：每一跳都先确认还是
/// Google 的域名，再带上登录态。
fn image_client() -> reqwest::Client {
    client_from_slot(&IMAGE_SLOT, |proxy| {
        let b = apply_proxy_fail_closed(
            reqwest::Client::builder()
                .http1_only()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(15)),
            proxy,
        );
        b.build().unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 把网页生成的一张图拉回来，返回字节和 MIME。地址要带登录态才拉得到；只往 Google 的域名带。
pub async fn download_image(cookie: &str, url: &str) -> Result<(Vec<u8>, String), String> {
    let client = image_client();
    let mut next = full_size_image_url(url);
    for _ in 0..=MAX_IMAGE_HOPS {
        if !image_host_allowed(&next) {
            return Err(format!(
                "Gemini 给的图片地址不在 Google 的域名下，没去拉：{}",
                clip(&next, 120)
            ));
        }
        let resp = client
            .get(&next)
            .header("User-Agent", CHROME_UA)
            .header("Referer", "https://gemini.google.com/")
            .header("Cookie", cookie)
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
            .map_err(|err| format!("拉 Gemini 生成的图失败：{err}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("拉 Gemini 生成的图失败：{status} 没有给跳转地址"))?;
            next = resp
                .url()
                .join(location)
                .map_err(|err| format!("拉 Gemini 生成的图失败：跳转地址不对（{err}）"))?
                .to_string();
            continue;
        }
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(format!("Gemini 不让拉这张生成的图（HTTP {status}）"));
        }
        if !status.is_success() {
            return Err(format!("拉 Gemini 生成的图失败：HTTP {status}"));
        }
        let declared = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let bytes = resp
            .bytes()
            .await
            .map_err(|err| format!("拉 Gemini 生成的图中断：{err}"))?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err("Gemini 生成的图超过 40MB，拒收".into());
        }
        let mime = if declared.starts_with("image/") {
            declared
        } else if let Some(sniffed) = sniff_image(&bytes) {
            sniffed.to_string()
        } else {
            // 多半是一张登录页：拉图这一步没认这份登录态。
            return Err(format!(
                "拉回来的不是图片（{}），Gemini 可能没认这份登录态",
                if declared.is_empty() {
                    "没有类型"
                } else {
                    declared.as_str()
                }
            ));
        };
        return Ok((bytes.to_vec(), mime));
    }
    Err(format!(
        "拉 Gemini 生成的图跳转了 {MAX_IMAGE_HOPS} 次还没到头"
    ))
}

/// 没写 Content-Type 时按文件头认：只认常见的三种。
fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn post(
    client: &reqwest::Client,
    prepared: &crate::protocol::PreparedRequest,
) -> Result<reqwest::Response, String> {
    let mut req = client.post(&prepared.url).body(prepared.body.clone());
    for (key, value) in &prepared.headers {
        req = req.header(key, value);
    }
    req.send()
        .await
        .map_err(|err| format!("连接 Gemini 网页失败：{err}"))
}

fn set_cookie_headers(resp: &reqwest::Response) -> Vec<String> {
    resp.headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok().map(|s| s.to_string()))
        .collect()
}

fn cookie_subset(cookie: &str, names: &[&str]) -> String {
    names
        .iter()
        .filter_map(|name| {
            crate::protocol::cookie_value(cookie, name).map(|value| format!("{name}={value}"))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_app_cache_reuses_and_invalidates_xsrf_per_cookie() {
        let raw = "__Secure-1PSID=abc123";
        let merged = "__Secure-1PSID=abc123; __Secure-1PSIDTS=ts456";
        warm_app_put(raw, merged, "xsrf-tok", "boq_assistant_2026");
        assert_eq!(
            warm_app_get(raw),
            Some((
                merged.to_string(),
                "xsrf-tok".to_string(),
                "boq_assistant_2026".to_string()
            ))
        );
        assert_eq!(
            warm_app_get(merged),
            Some((
                merged.to_string(),
                "xsrf-tok".to_string(),
                "boq_assistant_2026".to_string()
            ))
        );
        warm_app_invalidate(raw);
        assert!(warm_app_get(raw).is_none());
    }
}
