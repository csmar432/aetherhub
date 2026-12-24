//! 生视频：`POST /v1/videos/generations` → 拿 `request_id` → 轮询 `GET /v1/videos/{id}` →
//! 把成片字节拉回来。
//!
//! 和出图一样走真 HTTP、走网关自己的口：用户在游乐场里出的视频，和他照「接入」页配置后
//! 自己代码里出的，是同一条链路、同一份账。成片先试网关的代下载口
//! （`/v1/videos/{id}/content`，本地网关有），没有再直接拉上游给的临时 URL——那地址会过期，
//! 所以**一定落盘**，不存链接。

use crate::images::http_error_message;
use crate::model::VideoRequest;
use aetherhub_core::AppError;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FetchedVideo {
    pub bytes: Vec<u8>,
    pub request_id: String,
    pub duration_secs: Option<u32>,
    pub resolution: Option<String>,
}

/// 提交请求的等待上限。
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// 一段 15 秒的 1080p 上游要几分钟；官方客户端给 300 秒，这里放宽一点。
pub const GENERATE_TIMEOUT: Duration = Duration::from_secs(420);
const POLL_INTERVAL: Duration = Duration::from_secs(4);
const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// 成片体积上限。15 秒 1080p 也就几十 MB。
const MAX_VIDEO_BYTES: usize = 400 * 1024 * 1024;

pub use crate::{is_loopback_url, outbound_proxy, set_outbound_proxy};

pub async fn generate(
    base_url: &str,
    api_key: &str,
    model: &str,
    req: &VideoRequest,
) -> Result<FetchedVideo, AppError> {
    generate_with_poll(base_url, api_key, model, req, POLL_INTERVAL).await
}

async fn generate_with_poll(
    base_url: &str,
    api_key: &str,
    model: &str,
    req: &VideoRequest,
    poll_interval: Duration,
) -> Result<FetchedVideo, AppError> {
    // 本地网关走回环地址时必须 `.no_proxy()` 直连，防止 macOS / Windows 上开着 Clash / Surge 时
    // 把 `127.0.0.1:8787` 劫持过去回 502；回退拉外部 CDN 成片时再单建支持代理的媒体客户端。
    let gateway_client = crate::http_client_for_url(base_url, Duration::from_secs(5), None)?;
    let base = base_url.trim_end_matches('/');

    let mut body = serde_json::json!({ "model": model, "prompt": req.prompt });
    if let (Some(b64), Some(mime)) = (req.image_base64.as_deref(), req.image_mime.as_deref()) {
        if !b64.is_empty() {
            body["image"] = serde_json::json!({ "url": format!("data:{mime};base64,{b64}") });
        }
    }
    if let Some(d) = req.duration {
        body["duration"] = serde_json::json!(d);
    }
    if let Some(a) = req.aspect_ratio.as_deref().filter(|s| !s.is_empty()) {
        body["aspect_ratio"] = serde_json::json!(a);
    }
    if let Some(r) = req.resolution.as_deref().filter(|s| !s.is_empty()) {
        body["resolution"] = serde_json::json!(r);
    }

    let res = gateway_client
        .post(format!("{base}/v1/videos/generations"))
        .bearer_auth(api_key)
        .timeout(START_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| AppError::network(format!("连不上网关：{e}")))?;
    let status = res.status();
    let text = res
        .text()
        .await
        .map_err(|e| AppError::network(format!("读响应中断：{e}")))?;
    if !status.is_success() {
        return Err(AppError::upstream(http_error_message(
            status.as_u16(),
            &text,
        )));
    }
    let v: serde_json::Value = serde_json::from_str(&text)
        .map_err(|_| AppError::upstream("网关返回的不是 JSON，拿不到任务号。"))?;
    let request_id = v["request_id"]
        .as_str()
        .or_else(|| v["id"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("请求成功，但响应里没有 request_id。"))?
        .to_string();

    let started = Instant::now();
    let done = loop {
        if started.elapsed() > GENERATE_TIMEOUT {
            return Err(AppError::network(format!(
                "上游在 {} 分钟内没有把视频做完（任务 {request_id}），这次放弃了。",
                GENERATE_TIMEOUT.as_secs() / 60
            ))
            .with_hint("缩短时长或降低分辨率再试。"));
        }
        tokio::time::sleep(poll_interval).await;
        let res = gateway_client
            .get(format!("{base}/v1/videos/{request_id}"))
            .bearer_auth(api_key)
            .timeout(POLL_TIMEOUT)
            .send()
            .await
            .map_err(|e| AppError::network(format!("查任务状态失败：{e}")))?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if status.as_u16() == 202 && text.trim().is_empty() {
            continue;
        }
        if !status.is_success() {
            return Err(AppError::upstream(http_error_message(
                status.as_u16(),
                &text,
            )));
        }
        let st: serde_json::Value =
            serde_json::from_str(&text).map_err(|_| AppError::upstream("任务状态不是 JSON。"))?;
        match st["status"].as_str().unwrap_or("pending") {
            "done" | "completed" | "succeeded" => break st,
            "failed" | "error" => {
                let why = st["error"]["message"]
                    .as_str()
                    .or_else(|| st["error"].as_str())
                    .unwrap_or("上游没说原因");
                return Err(AppError::upstream(format!("视频生成失败：{why}")));
            }
            "expired" => return Err(AppError::upstream("视频任务已过期，上游没有保留结果。")),
            _ => {}
        }
    };

    let url = done["video"]["url"]
        .as_str()
        .or_else(|| done["url"].as_str())
        .filter(|s| !s.is_empty());
    let bytes = match download(
        &gateway_client,
        &format!("{base}/v1/videos/{request_id}/content"),
        Some(api_key),
    )
    .await
    {
        Ok(b) => b,
        Err(first) => match url {
            Some(u) => {
                if !u.starts_with("https://") && !u.starts_with("http://") {
                    return Err(AppError::upstream("成片地址不是 http(s)。"));
                }
                let media_client;
                let dl_client = if crate::is_loopback_url(u) {
                    if crate::is_loopback_url(base_url) {
                        &gateway_client
                    } else {
                        media_client = crate::http_client_for_url(u, Duration::from_secs(5), None)?;
                        &media_client
                    }
                } else {
                    media_client = crate::http_client_for_url(u, Duration::from_secs(10), None)?;
                    &media_client
                };
                download(dl_client, u, None).await?
            }
            None => return Err(first),
        },
    };
    Ok(FetchedVideo {
        bytes,
        request_id,
        duration_secs: done["video"]["duration"]
            .as_f64()
            .map(|d| d.round() as u32)
            .or(req.duration),
        resolution: done["video"]["resolution"]
            .as_str()
            .map(str::to_string)
            .or_else(|| req.resolution.clone()),
    })
}

async fn download(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
) -> Result<Vec<u8>, AppError> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(AppError::upstream("成片地址不是 http(s)。"));
    }
    let mut req = client.get(url).timeout(DOWNLOAD_TIMEOUT);
    if let Some(k) = bearer {
        req = req.bearer_auth(k);
    }
    let res = req
        .send()
        .await
        .map_err(|e| AppError::network(format!("下载视频失败：{e}")))?;
    if !res.status().is_success() {
        return Err(AppError::upstream(format!(
            "下载视频失败：返回 {}。",
            res.status().as_u16()
        )));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|e| AppError::network(format!("下载视频中断：{e}")))?;
    if bytes.is_empty() {
        return Err(AppError::upstream("成片是空的。"));
    }
    if bytes.len() > MAX_VIDEO_BYTES {
        return Err(AppError::upstream("成片超过 400MB，拒收。"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                return String::from_utf8_lossy(&buf).into_owned();
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn write_http_response(
        stream: &mut std::net::TcpStream,
        status: &str,
        content_type: &str,
        body: &[u8],
    ) {
        use std::io::Write;
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let _ = stream.flush();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn loopback_video_gateway_bypasses_proxy_and_external_fallback_uses_proxy() {
        let _guard = crate::PROXY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let gw_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gw_port = gw_listener.local_addr().unwrap().port();
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();

        let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
        let mp4_for_proxy = mp4_bytes.clone();

        let gw_thread = std::thread::spawn(move || {
            // 1. POST /v1/videos/generations
            let (mut s1, _) = gw_listener.accept().unwrap();
            let r1 = read_http_request(&mut s1);
            assert!(r1.starts_with("POST /v1/videos/generations "), "{r1}");
            write_http_response(
                &mut s1,
                "200 OK",
                "application/json",
                br#"{"request_id":"vid-42"}"#,
            );

            // 2. GET /v1/videos/vid-42
            let (mut s2, _) = gw_listener.accept().unwrap();
            let r2 = read_http_request(&mut s2);
            assert!(r2.starts_with("GET /v1/videos/vid-42 "), "{r2}");
            write_http_response(
                &mut s2,
                "200 OK",
                "application/json",
                br#"{"status":"completed","video":{"url":"http://video-cdn.example.invalid/vid-42.mp4","duration":8.0,"resolution":"720p"}}"#,
            );

            // 3. GET /v1/videos/vid-42/content -> 404，触发外部 URL 回退下载
            let (mut s3, _) = gw_listener.accept().unwrap();
            let r3 = read_http_request(&mut s3);
            assert!(r3.starts_with("GET /v1/videos/vid-42/content "), "{r3}");
            write_http_response(
                &mut s3,
                "404 Not Found",
                "application/json",
                br#"{"error":"not cached"}"#,
            );
        });

        let proxy_thread = std::thread::spawn(move || {
            let (mut s, _) = proxy_listener.accept().unwrap();
            let req_text = read_http_request(&mut s);
            assert!(
                req_text.contains("video-cdn.example.invalid/vid-42.mp4"),
                "外部成片 URL 应通过出站代理拉取：{req_text}"
            );
            write_http_response(&mut s, "200 OK", "video/mp4", &mp4_for_proxy);
        });

        crate::set_outbound_proxy(Some(format!("http://127.0.0.1:{proxy_port}")));
        let result = generate_with_poll(
            &format!("http://127.0.0.1:{gw_port}"),
            "sk-local",
            "veo-3",
            &VideoRequest {
                prompt: "ocean waves".into(),
                ..Default::default()
            },
            Duration::from_millis(5),
        )
        .await;
        crate::set_outbound_proxy(None);

        gw_thread.join().unwrap();
        proxy_thread.join().unwrap();

        let video = result.unwrap();
        assert_eq!(video.request_id, "vid-42");
        assert_eq!(video.bytes, mp4_bytes);
        assert_eq!(video.duration_secs, Some(8));
        assert_eq!(video.resolution.as_deref(), Some("720p"));
    }
}
