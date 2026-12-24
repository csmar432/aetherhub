//! 消费方 Mesh 客户端 (Consumer Client)：配对解析 / 确认，以及密文中继。
//!
//! 这里不接触任何明文：请求在调用方手里就已经加密好，回复也是密文，解密在 [`pump_sealed_response`]。

use crate::e2e::{ResponseItem, ResponseOpener};
use crate::protocol::{
    TunnelFrame, RPC_UPGRADE_PROTOCOL, TUNNEL_UPGRADE_PATH, TUNNEL_UPGRADE_PROTOCOL,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::Deserialize;
use std::time::Duration;
use tokio::sync::mpsc;

/// 协调服务器地址拆出来的部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerAddr {
    pub https: bool,
    pub host: String,
}

/// 明文 `http://` 只允许连本机（自测），或者部署者明确设了 `NEXUS_ALLOW_PLAINTEXT_TUNNEL=1`。
pub fn plaintext_allowed() -> bool {
    std::env::var("NEXUS_ALLOW_PLAINTEXT_TUNNEL").is_ok_and(|v| v.trim() == "1")
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn parse_broker_url(url: &str) -> Result<BrokerAddr, String> {
    let url = url.trim();
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("协调服务器地址必须以 https:// 开头".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split_once(']').map(|(h, _)| h).unwrap_or("")
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()) => h,
            _ => authority,
        }
    };
    if host.is_empty() {
        return Err("协调服务器地址里没有主机名".to_string());
    }
    if !https && !is_loopback(host) && !plaintext_allowed() {
        return Err("协调服务器必须使用 https://（明文 http 只允许连本机回环地址）".to_string());
    }
    Ok(BrokerAddr {
        https,
        host: host.to_string(),
    })
}

/// 把错误和它的整条成因链拼成一句话。reqwest 的 `Display` 只给最外层（"error sending request"），
/// 真正的原因（DNS 解析失败、证书无效、连接被拒）在 `source()` 里，不展开用户就无从判断。
pub(crate) fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(s) = cur {
        let msg = s.to_string();
        if !out.contains(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        cur = s.source();
    }
    out
}

/// 额外信任的根证书（自建 Broker 用私有 CA 时，把 CA 的 PEM 路径放在 `NEXUS_EXTRA_CA_FILE`）。
/// 与独立隧道端口的 TLS 客户端（[`super::tls::client_connector`]）用同一个开关。
fn extra_root_certs() -> Result<Vec<reqwest::Certificate>, String> {
    let Ok(path) = std::env::var("NEXUS_EXTRA_CA_FILE") else {
        return Ok(Vec::new());
    };
    let path = path.trim();
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let pem =
        std::fs::read(path).map_err(|e| format!("读取 NEXUS_EXTRA_CA_FILE（{path}）失败：{e}"))?;
    reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|e| format!("NEXUS_EXTRA_CA_FILE（{path}）里的证书无效：{e}"))
}

/// 连协调服务器的 HTTP 客户端的共同配置：系统根证书之外，再信任 `extra_roots`。
fn client_builder(extra_roots: Vec<reqwest::Certificate>) -> reqwest::ClientBuilder {
    let mut b = reqwest::Client::builder()
        // 协调服务器地址是用户配的、且必须是 https：不跟随重定向，免得被带到别处（尤其是明文 http）。
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15));
    for cert in extra_roots {
        b = b.add_root_certificate(cert);
    }
    b
}

/// 出借隧道专用的 HTTP 客户端（额外根证书取自 `NEXUS_EXTRA_CA_FILE`）。
pub fn tunnel_http_client() -> Result<reqwest::Client, String> {
    tunnel_http_client_with(extra_root_certs()?)
}

/// 同上，但额外信任的根证书由调用方给出。
///
/// 必须只讲 HTTP/1.1：协议升级（`Upgrade`）在 HTTP/2 里不存在，而 Broker 前面的 Caddy 对
/// https 会经 ALPN 优先协商 h2。每次升级都新开连接，不复用连接池里的旧连接。
pub fn tunnel_http_client_with(
    extra_roots: Vec<reqwest::Certificate>,
) -> Result<reqwest::Client, String> {
    client_builder(extra_roots)
        .http1_only()
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| format!("创建隧道 HTTP 客户端失败：{}", error_chain(&e)))
}

const TUNNEL_OUTDATED: &str =
    "协调服务器版本过旧，还不支持经 HTTPS 建立出借隧道。请联系部署者升级 Broker，或在设置里换成新的协调服务器地址";

/// 等协调服务器答复升级请求的最长时间。
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(15);

/// 向协调服务器发起出借隧道的协议升级。成功返回升级后的双向字节流，此时还没有发握手帧。
///
/// 失败原因尽量翻成用户看得懂的话：Broker 太旧、被限流、或者中间的代理不放行 `Upgrade`。
pub async fn open_tunnel(
    http: &reqwest::Client,
    broker_url: &str,
) -> Result<reqwest::Upgraded, String> {
    open_tunnel_within(http, broker_url, UPGRADE_TIMEOUT).await
}

/// 同 [`open_tunnel`]，但答复升级请求的时限由调用方指定。时限只管「建立」，不能影响建好之后的长连接。
pub async fn open_tunnel_within(
    http: &reqwest::Client,
    broker_url: &str,
    timeout: Duration,
) -> Result<reqwest::Upgraded, String> {
    use reqwest::header::{CONNECTION, UPGRADE};
    let url = format!(
        "{}{}",
        broker_url.trim_end_matches('/'),
        TUNNEL_UPGRADE_PATH
    );
    let resp = http
        .get(&url)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, TUNNEL_UPGRADE_PROTOCOL)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("连不上协调服务器：{}", error_chain(&e)))?;

    if resp.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        let (status, msg, body) = MeshConsumerClient::reason(resp).await;
        return Err(match status {
            404 | 405 => TUNNEL_OUTDATED.to_string(),
            426 => "协调服务器要求协议升级，但中间的代理或网络没有放行 Upgrade 请求头。\
                    请换一个网络，或让部署者开放独立的隧道端口"
                .to_string(),
            429 => "连接协调服务器太频繁，稍后会自动重试".to_string(),
            502..=504 => format!("协调服务器暂时不可用（HTTP {status}），稍后会自动重试"),
            _ => format!(
                "协调服务器拒绝了隧道升级（HTTP {status}）：{}",
                msg.unwrap_or_else(|| body.chars().take(120).collect())
            ),
        });
    }
    let agreed = resp
        .headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(TUNNEL_UPGRADE_PROTOCOL));
    if !agreed {
        return Err(format!(
            "对方同意了协议升级，但不是 {TUNNEL_UPGRADE_PROTOCOL}：这个地址不像是 AetherHub 协调服务器"
        ));
    }
    resp.upgrade()
        .await
        .map_err(|e| format!("隧道协议升级失败：{}", error_chain(&e)))
}

#[derive(Debug, Clone)]
pub struct MeshConsumerClient {
    broker_url: String,
    http_client: reqwest::Client,
}

/// Broker 在配对解析时给的登记信息。每个字段都被 `reg_mac` 覆盖，调用方必须先验证。
#[derive(Debug, Clone, Deserialize)]
pub struct ResolvedRegistration {
    pub lookup_id: String,
    pub node_id: String,
    pub pubkey: String,
    pub device_name: String,
    pub channels: Vec<String>,
    pub models: Vec<String>,
    pub expires_at: i64,
    pub reg_mac: String,
    #[serde(default)]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses_remaining: Option<u32>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

const OUTDATED: &str =
    "协调服务器版本过旧，还不支持端到端加密。请联系部署者升级 Broker，或在设置里换成新的协调服务器地址";

impl MeshConsumerClient {
    pub fn new(broker_url: String) -> Self {
        // 流式推理不能用"总时长"超时掐断——一轮 agent 可能跑好几分钟。改用「连接超时 +
        // 读空闲超时」：只要还在持续吐字节就不断，真正卡死（300s 无数据）才判超时。
        let extra_roots = extra_root_certs().unwrap_or_else(|e| {
            // 额外根证书读不进来：退回只信系统根证书，并把原因写进日志。
            tracing::warn!("{e}");
            Vec::new()
        });
        let http_client = client_builder(extra_roots)
            .read_timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();
        Self {
            broker_url,
            http_client,
        }
    }

    fn url(&self, path: &str) -> Result<String, String> {
        parse_broker_url(&self.broker_url)?;
        Ok(format!("{}{}", self.broker_url.trim_end_matches('/'), path))
    }

    /// 取出响应里 Broker 写的原因。
    async fn reason(resp: reqwest::Response) -> (u16, Option<String>, String) {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let v = serde_json::from_str::<serde_json::Value>(&body).ok();
        let msg = v.as_ref().and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error"))
                .and_then(|e| e.as_str())
                .map(str::to_string)
        });
        (status.as_u16(), msg, body)
    }

    /// 凭 `lookup_id` 取回出借方登记的信息。
    pub async fn resolve(&self, lookup_id: &str) -> Result<ResolvedRegistration, String> {
        let resp = self
            .http_client
            .post(self.url("/v2/mesh/pair/resolve")?)
            .timeout(std::time::Duration::from_secs(10))
            .json(&serde_json::json!({ "lookup_id": lookup_id }))
            .send()
            .await
            .map_err(|e| format!("连不上协调服务器：{}", error_chain(&e)))?;
        if resp.status().is_success() {
            return resp
                .json::<ResolvedRegistration>()
                .await
                .map_err(|e| format!("解析配对结果失败：{e}"));
        }
        let (status, msg, body) = Self::reason(resp).await;
        Err(match status {
            429 => "尝试次数过多，请等一分钟再试".to_string(),
            // 我们自己的 404 带 JSON 说明；路由根本不存在的 404（旧版 Broker）是空 body。
            404 if msg.is_some() => "配对码不存在或已过期（有效期 10 分钟）".to_string(),
            404 | 405 | 426 => OUTDATED.to_string(),
            _ => format!(
                "协调服务器返回 {status}：{}",
                msg.unwrap_or_else(|| body.chars().take(120).collect())
            ),
        })
    }

    /// 把自己的公钥交给出借方（经 Broker 转交）。成功返回出借方签的回执 MAC。
    pub async fn confirm(
        &self,
        lookup_id: &str,
        consumer_pubkey: &str,
        consumer_name: &str,
        confirm_mac: &str,
    ) -> Result<String, String> {
        let resp = self
            .http_client
            .post(self.url("/v2/mesh/pair/confirm")?)
            .timeout(std::time::Duration::from_secs(20))
            .json(&serde_json::json!({
                "lookup_id": lookup_id,
                "consumer_pubkey": consumer_pubkey,
                "consumer_name": consumer_name,
                "confirm_mac": confirm_mac,
            }))
            .send()
            .await
            .map_err(|e| format!("连不上协调服务器：{}", error_chain(&e)))?;
        if resp.status().is_success() {
            let v: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| format!("解析配对回执失败：{e}"))?;
            return v
                .get("ack_mac")
                .and_then(|a| a.as_str())
                .map(str::to_string)
                .ok_or_else(|| "协调服务器没有返回出借方的回执".to_string());
        }
        let (status, msg, _) = Self::reason(resp).await;
        Err(match status {
            404 if msg.is_some() => "配对码已失效（可能被别人先用了，或已过期）".to_string(),
            404 | 405 | 426 => OUTDATED.to_string(),
            503 => "出借方当前不在线".to_string(),
            504 => "出借方没有及时确认，请让对方保持 AetherHub 开着再试".to_string(),
            _ => format!(
                "出借方拒绝了这次配对：{}",
                msg.unwrap_or_else(|| format!("HTTP {status}"))
            ),
        })
    }

    /// 把一整份密文请求交给 Broker 中继，返回 SSE 响应。
    pub async fn relay(&self, node_id: &str, body: Vec<u8>) -> Result<reqwest::Response, String> {
        let resp = self
            .http_client
            .post(self.url(&format!("/v2/mesh/relay/{node_id}"))?)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            // 回复是 SSE 密文流：不压缩（压缩不了，还可能被中间的代理缓冲住）。
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("请求 Mesh 中继节点失败: {}", error_chain(&e)))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let (status, msg, _) = Self::reason(resp).await;
        Err(match status {
            404 | 405 | 426 => OUTDATED.to_string(),
            413 => "请求太大，超过了 Mesh 的单次上限".to_string(),
            429 => "出借方正忙或请求太频繁，请稍后再试".to_string(),
            503 => "出借节点当前离线，无法中继推理".to_string(),
            _ => format!(
                "协调服务器返回 {status}：{}",
                msg.unwrap_or_else(|| "没有给出原因".to_string())
            ),
        })
    }

    /// 建立一条到指定出借节点的全双工密文中继连接（`Upgrade: nexus-rpc/2`）。
    pub async fn open_bidi_rpc(&self, node_id: &str) -> Result<reqwest::Upgraded, String> {
        use reqwest::header::{CONNECTION, UPGRADE};
        let url = self.url(&format!("/v2/mesh/rpc/{node_id}"))?;
        let http = tunnel_http_client()?;
        let resp = http
            .get(&url)
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, RPC_UPGRADE_PROTOCOL)
            .timeout(UPGRADE_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("连不上协调服务器：{}", error_chain(&e)))?;

        if resp.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            let (status, msg, _) = Self::reason(resp).await;
            return Err(match status {
                404 | 405 => {
                    "协调服务器版本过旧，还不支持全双工 RPC 中继（请升级 Broker）".to_string()
                }
                429 => "出借方正忙或连接太频繁，请稍后再试".to_string(),
                503 => "出借节点当前离线，无法中继请求".to_string(),
                _ => format!(
                    "协调服务器拒绝了全双工中继升级（HTTP {status}）：{}",
                    msg.unwrap_or_else(|| "未知错误".to_string())
                ),
            });
        }
        resp.upgrade()
            .await
            .map_err(|e| format!("全双工中继协议升级失败：{}", error_chain(&e)))
    }
}

// ───────────────────────── SSE 与回复解密 ─────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// 最小的 SSE 解析：只认 `event:` 与 `data:`，注释行（心跳）直接略过。
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

/// 一行 Base64 密文最大约 256 KiB；留足余量，再大就是对端不对劲。
const SSE_MAX_LINE: usize = 2 * 1024 * 1024;

impl SseDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if self.event.is_some() || !self.data.is_empty() {
                    out.push(SseEvent {
                        event: self.event.take(),
                        data: self.data.join("\n"),
                    });
                    self.data.clear();
                }
            } else if line.starts_with(':') {
                // 心跳 / 注释
            } else {
                let (field, value) = line.split_once(':').unwrap_or((&line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => self.event = Some(value.to_string()),
                    "data" => self.data.push(value.to_string()),
                    _ => {}
                }
            }
        }
        if self.buf.len() > SSE_MAX_LINE {
            return Err("中继流里出现了异常长的一行".to_string());
        }
        Ok(out)
    }
}

fn failure(code: &str, message: impl Into<String>) -> TunnelFrame {
    TunnelFrame::Error {
        stream_id: 0,
        code: code.to_string(),
        message: message.into(),
    }
}

/// 读完 Broker 回的 SSE，逐段解密，把还原出的事件交给 `tx`。
///
/// 任何一种不正常的结束（被截断、解密失败、Broker 报错）都会以一个 `Error` 事件收尾，
/// 调用方不会把残缺的回复当成成功。
pub async fn pump_sealed_response(
    mut resp: reqwest::Response,
    mut opener: ResponseOpener,
    tx: mpsc::Sender<TunnelFrame>,
) {
    let mut sse = SseDecoder::default();
    loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                let _ = tx
                    .send(failure("STREAM_ERROR", format!("Mesh 流传输中断: {e}")))
                    .await;
                return;
            }
        };
        let events = match sse.push(&chunk) {
            Ok(ev) => ev,
            Err(e) => {
                let _ = tx.send(failure("BAD_STREAM", e)).await;
                return;
            }
        };
        for ev in events {
            match ev.event.as_deref() {
                Some("error") => {
                    // Broker 自己报的错（出借方离线 / 超时），不含任何用户内容。
                    let v: serde_json::Value = serde_json::from_str(&ev.data).unwrap_or_default();
                    let code = v
                        .get("code")
                        .and_then(|c| c.as_str())
                        .unwrap_or("RELAY_ERROR");
                    let msg = v
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("中继出错");
                    let _ = tx.send(failure(code, msg)).await;
                    return;
                }
                Some("end") => {}
                _ => {
                    let Ok(bytes) = BASE64.decode(ev.data.trim()) else {
                        let _ = tx
                            .send(failure("BAD_STREAM", "中继流里有无法解码的数据"))
                            .await;
                        return;
                    };
                    match opener.push(&bytes) {
                        Ok(items) => {
                            for item in items {
                                if let ResponseItem::Event(json) = item {
                                    // 认不出的事件（更新版本新增的）直接跳过。
                                    if let Ok(frame) = serde_json::from_slice::<TunnelFrame>(&json)
                                    {
                                        if tx.send(frame).await.is_err() {
                                            return; // 调用方不要了
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(failure("E2E_FAILED", format!("端到端解密失败：{e}")))
                                .await;
                            return;
                        }
                    }
                }
            }
        }
    }
    if !opener.is_ended() {
        let _ = tx
            .send(failure("TRUNCATED", "Mesh 对端连接中断，回复不完整"))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_required_except_for_loopback_and_an_explicit_override() {
        assert_eq!(
            parse_broker_url("https://nexus.roviix.com").unwrap(),
            BrokerAddr {
                https: true,
                host: "nexus.roviix.com".into()
            }
        );
        assert_eq!(
            parse_broker_url("https://nexus.roviix.com:8443/base?x=1")
                .unwrap()
                .host,
            "nexus.roviix.com"
        );
        assert_eq!(
            parse_broker_url("https://u:p@h.example/").unwrap().host,
            "h.example"
        );
        for ok in [
            "http://127.0.0.1:8790",
            "http://localhost:8790",
            "http://[::1]:8790",
        ] {
            assert!(parse_broker_url(ok).is_ok(), "{ok}");
        }
        assert_eq!(parse_broker_url("http://[::1]:8790").unwrap().host, "::1");
        for bad in [
            "http://nexus.roviix.com",
            "http://10.0.0.5:8790",
            "ftp://x",
            "nexus.roviix.com",
            "https://",
            "",
        ] {
            assert!(parse_broker_url(bad).is_err(), "{bad:?} 不该被接受");
        }
    }

    #[test]
    fn the_sse_decoder_handles_split_chunks_comments_and_crlf() {
        let mut d = SseDecoder::default();
        assert!(d.push(b": ping\n\nda").unwrap().is_empty());
        assert!(d.push(b"ta: AAEC").unwrap().is_empty());
        let ev = d.push(b"\n\nevent: end\r\ndata: {}\r\n\r\n").unwrap();
        assert_eq!(
            ev,
            vec![
                SseEvent {
                    event: None,
                    data: "AAEC".into()
                },
                SseEvent {
                    event: Some("end".into()),
                    data: "{}".into()
                },
            ]
        );
        // 多行 data 用换行拼接;没有分隔空行就不产出。
        let ev = d.push(b"data: a\ndata: b\n\ndata: pending\n").unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data, "a\nb");
        // 异常长的一行不会无限吃内存。
        let mut d = SseDecoder::default();
        assert!(d.push(&vec![b'x'; SSE_MAX_LINE + 1]).is_err());
    }
}
