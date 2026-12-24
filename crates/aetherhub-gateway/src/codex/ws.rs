//! Codex Responses WebSocket v2 传输层（`wss://chatgpt.com/backend-api/codex/responses`）。
//!
//! 对齐官方 `codex-rs` (`v0.172+`) 主推理路径：
//! - 握手协议头：`OpenAI-Beta: responses_websockets=2026-02-06`（WSv2）+
//!   `Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits`（RFC 7692 帧压缩）；
//! - TLS 栈：首选 `boring2` + `tokio-boring2` 发起后量子混合密钥交换（`X25519MLKEM768` `0x11ec`、
//!   零 GREASE、零 ALPN，完全复刻纯 HTTP/1.1 Upgrade 握手特征），保留 `tokio-rustls` 兜底与
//!   `ws://` 明文单元测试桩；
//! - 跨轮连接池与增量续传：按 `(namespace, session_id)` 复用温热 WS 会话（最长 55 分钟寿命避开
//!   OpenAI 60 分钟硬断连，180 秒空闲淘汰），自动计算 `previous_response_id` 增量 `input`；
//!   遇断连、`websocket_connection_limit_reached` 或 `previous_response_not_found` 零感知回退全量重连；
//! - 边缘亲和性：自动携带并回写受控基础设施 Cookie 罐（`__oailb`, `__cflb`, `__cf_bm` 等）；
//! - 分帧规则：严格只发 Text 帧；超过 `FRAGMENT_SIZE (1 MiB)` 时自动切分为 `Text(FIN=0)` +
//!   `Continue` 分片帧（`RSV1` 仅置首帧）；收到 Binary 帧按协议违规报错；
//! - 心跳保活（CPA #8514 修复）：收到上游 `Ping` 立即回 `Pong` **并刷新空闲读超时**；
//! - 优雅回退：当握手返回 `426 Upgrade Required` / `405` 或单请求体 `>= 15 MiB` 时，交由调用方
//!   无缝回退至 Zstd 压缩的 HTTP POST SSE 路径。

use crate::error::{UpstreamError, UpstreamKind};
use crate::outbound;
use crate::sse::SseEvent;
use base64::Engine as _;
use boring2::ssl::{ConnectConfiguration, SslConnector, SslMethod, SslVersion};
use boring2::x509::store::X509StoreBuilder;
use boring2::x509::X509;
use rand::Rng as _;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// 官方 WSv2 协议标识常量。
pub const WS_BETA_HEADER_VALUE: &str = "responses_websockets=2026-02-06";

/// 单条上行消息分片阈值（对齐 `codex-rs` `FRAGMENT_SIZE = 1 MiB`）。
pub const FRAGMENT_SIZE: usize = 1024 * 1024;

/// 上行走 WebSocket 的最大负载字节数（`>= 15 MiB` 自动走 HTTP SSE 桥接，对齐 sub2api / codex-rs）。
pub const MAX_WS_PAYLOAD_BYTES: usize = 15 * 1024 * 1024;

/// 单条下行组装消息上限（16 MiB）。
const MAX_INBOUND_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// OpenAI WSv2 服务端硬上限为 60 分钟，提前在 55 分钟主动轮换避免回合中途被掐。
const MAX_WS_SESSION_LIFETIME: Duration = Duration::from_secs(55 * 60);

/// 温热 WebSocket 空闲保活上限（3 分钟无新轮次则自然回收）。
const MAX_WS_SESSION_IDLE: Duration = Duration::from_secs(180);

/// 单实例最多缓存的温热 WebSocket 连接数。
const MAX_POOLED_WS_SESSIONS: usize = 32;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

enum WsStream {
    Plain(TcpStream),
    Boring(Box<tokio_boring2::SslStream<TcpStream>>),
    Rustls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for WsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Boring(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Boring(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Boring(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Boring(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Rustls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// RFC 7692 `permessage-deflate` 协商结果与编解码上下文。
struct WsDeflate {
    compressor: flate2::Compress,
    decompressor: flate2::Decompress,
    client_no_context_takeover: bool,
    server_no_context_takeover: bool,
}

impl WsDeflate {
    fn new(client_no_context_takeover: bool, server_no_context_takeover: bool) -> Self {
        Self {
            compressor: flate2::Compress::new(flate2::Compression::fast(), false),
            decompressor: flate2::Decompress::new(false),
            client_no_context_takeover,
            server_no_context_takeover,
        }
    }

    fn compress_message(&mut self, plain: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(plain.len() / 2 + 16);
        let mut in_pos = 0;
        let mut chunk = [0u8; 16 * 1024];
        while in_pos < plain.len() {
            let before_in = self.compressor.total_in();
            let before_out = self.compressor.total_out();
            self.compressor
                .compress(&plain[in_pos..], &mut chunk, flate2::FlushCompress::None)
                .map_err(|e| format!("WS deflate 压缩失败：{e}"))?;
            let consumed = (self.compressor.total_in() - before_in) as usize;
            let produced = (self.compressor.total_out() - before_out) as usize;
            in_pos += consumed;
            out.extend_from_slice(&chunk[..produced]);
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        loop {
            let before_out = self.compressor.total_out();
            let status = self
                .compressor
                .compress(&[], &mut chunk, flate2::FlushCompress::Sync)
                .map_err(|e| format!("WS deflate Sync 刷新失败：{e}"))?;
            let produced = (self.compressor.total_out() - before_out) as usize;
            out.extend_from_slice(&chunk[..produced]);
            if matches!(status, flate2::Status::Ok) || produced < chunk.len() {
                break;
            }
        }
        if out.ends_with(&[0x00, 0x00, 0xff, 0xff]) {
            out.truncate(out.len() - 4);
        }
        if self.client_no_context_takeover {
            self.compressor.reset();
        }
        Ok(out)
    }

    fn decompress_message(&mut self, compressed: &[u8]) -> Result<Vec<u8>, String> {
        let mut input = Vec::with_capacity(compressed.len() + 4);
        input.extend_from_slice(compressed);
        input.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
        let mut out = Vec::with_capacity(compressed.len().saturating_mul(2).max(256));
        let mut in_pos = 0;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let before_in = self.decompressor.total_in();
            let before_out = self.decompressor.total_out();
            let status = self
                .decompressor
                .decompress(&input[in_pos..], &mut chunk, flate2::FlushDecompress::Sync)
                .map_err(|e| format!("WS deflate 解压失败：{e}"))?;
            let consumed = (self.decompressor.total_in() - before_in) as usize;
            let produced = (self.decompressor.total_out() - before_out) as usize;
            in_pos += consumed;
            if out.len() + produced > MAX_INBOUND_MESSAGE_BYTES {
                return Err("WS deflate 解压后消息超出 16 MiB 上限".into());
            }
            out.extend_from_slice(&chunk[..produced]);
            if matches!(status, flate2::Status::StreamEnd)
                || (in_pos >= input.len() && produced == 0)
                || (consumed == 0 && produced == 0)
            {
                break;
            }
        }
        if self.server_no_context_takeover {
            self.decompressor.reset(false);
        }
        Ok(out)
    }
}

/// WebSocket 建连结果：要么成功握手进入帧流，要么指示应回退 HTTP，要么直接带回上游 HTTP 错误。
pub enum WsConnectOutcome {
    Connected(Box<CodexWsSession>),
    FallbackToHttp {
        reason: String,
    },
    HttpRejected {
        status: u16,
        headers: reqwest::header::HeaderMap,
        body: String,
    },
}

pub struct CodexWsSession {
    stream: WsStream,
    prebuffer: Vec<u8>,
    deflate: Option<WsDeflate>,
    pub upgrade_headers: reqwest::header::HeaderMap,
}

/// 跨轮持久化的温热 WebSocket 会话条目。
pub struct PooledWsSession {
    pub session: Box<CodexWsSession>,
    pub created_at: Instant,
    pub last_used: Instant,
    pub last_response_id: String,
    pub committed_items: Vec<Value>,
    pub params_fingerprint: String,
}

type WsPoolKey = (String, String);

/// 按 `(namespace, session_id)` 严格隔离的 WebSocket 会话池。
#[derive(Default)]
pub struct WsSessionPool {
    entries: Mutex<VecDeque<(WsPoolKey, PooledWsSession)>>,
}

impl WsSessionPool {
    /// 取出一条未超时且底层 TCP/TLS 未关闭的温热连接。
    pub async fn checkout(&self, namespace: &str, session_id: &str) -> Option<PooledWsSession> {
        let mut candidate = {
            let mut guard = self.entries.lock().expect("ws session pool");
            let now = Instant::now();
            guard.retain(|(_, e)| {
                now.saturating_duration_since(e.created_at) < MAX_WS_SESSION_LIFETIME
                    && now.saturating_duration_since(e.last_used) < MAX_WS_SESSION_IDLE
            });
            let pos = guard
                .iter()
                .position(|((ns, sid), _)| ns == namespace && sid == session_id)?;
            guard.remove(pos).map(|(_, entry)| entry)?
        };
        if candidate.session.probe_alive().await {
            Some(candidate)
        } else {
            None
        }
    }

    /// 归还一条健康完成本轮推理的 WebSocket 连接。
    pub fn checkin(&self, namespace: &str, session_id: &str, mut entry: PooledWsSession) {
        let now = Instant::now();
        if now.saturating_duration_since(entry.created_at) >= MAX_WS_SESSION_LIFETIME {
            return;
        }
        entry.last_used = now;
        let mut guard = self.entries.lock().expect("ws session pool");
        guard.retain(|((ns, sid), e)| {
            !(ns == namespace && sid == session_id)
                && now.saturating_duration_since(e.created_at) < MAX_WS_SESSION_LIFETIME
                && now.saturating_duration_since(e.last_used) < MAX_WS_SESSION_IDLE
        });
        while guard.len() >= MAX_POOLED_WS_SESSIONS {
            guard.pop_front();
        }
        guard.push_back(((namespace.to_string(), session_id.to_string()), entry));
    }
}

#[derive(Debug, Clone)]
struct ParsedWsUrl {
    tls: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

/// 将 `backend_url` 转为 `/codex/responses` 的 WebSocket 目标地址。
pub fn responses_ws_url(backend_url: &str) -> Option<String> {
    let trimmed = backend_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        Some(format!("wss://{rest}/codex/responses"))
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        Some(format!("wss://{rest}/codex/responses"))
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        Some(format!("ws://{rest}/codex/responses"))
    } else {
        trimmed
            .strip_prefix("http://")
            .map(|rest| format!("ws://{rest}/codex/responses"))
    }
}

fn parse_ws_url(url: &str) -> Result<ParsedWsUrl, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err(format!("不支持的 WebSocket URL：{url}"));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, tail) = v6
            .split_once(']')
            .ok_or_else(|| format!("IPv6 地址格式错误：{url}"))?;
        let p = match tail.strip_prefix(':') {
            Some(ps) => ps.parse::<u16>().map_err(|_| format!("端口无效：{ps}"))?,
            None => default_port,
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| format!("端口无效：{ps}"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err("WebSocket URL 缺少主机名".into());
    }
    Ok(ParsedWsUrl {
        tls,
        host,
        port,
        path_and_query,
    })
}

fn ws_boring_connector() -> Option<&'static SslConnector> {
    static BORING: OnceLock<Option<SslConnector>> = OnceLock::new();
    BORING
        .get_or_init(|| {
            let mut builder = SslConnector::builder(SslMethod::tls_client()).ok()?;
            builder
                .set_min_proto_version(Some(SslVersion::TLS1_2))
                .ok()?;
            builder
                .set_max_proto_version(Some(SslVersion::TLS1_3))
                .ok()?;
            // 严禁浏览器风格 GREASE 扩展与乱序，且不设置任何 ALPN（RFC 6455 HTTP/1.1 Upgrade）。
            builder.set_grease_enabled(false);
            builder.set_permute_extensions(false);
            if builder
                .set_curves_list("X25519MLKEM768:X25519:P-256:P-384")
                .is_err()
            {
                builder.set_curves_list("X25519:P-256:P-384").ok()?;
            }
            if let Ok(mut store) = X509StoreBuilder::new() {
                let _ = store.set_default_paths();
                for cert in rustls_native_certs::load_native_certs().certs {
                    if let Ok(x509) = X509::from_der(cert.as_ref()) {
                        let _ = store.add_cert(x509);
                    }
                }
                builder.set_cert_store(store.build());
            }
            Some(builder.build())
        })
        .as_ref()
}

pub(crate) fn configure_boring_ws() -> Result<ConnectConfiguration, String> {
    let connector = ws_boring_connector().ok_or_else(|| "BoringSSL WS 上下文不可用".to_string())?;
    let mut conf = connector
        .configure()
        .map_err(|e| format!("配置 BoringSSL WS 失败：{e}"))?;
    conf.set_enable_ech_grease(false);
    Ok(conf)
}

fn ws_tls_config() -> &'static Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut root_store = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = root_store.add(cert);
        }
        let mut cfg = ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        // RFC 6455 Upgrade 基于 HTTP/1.1，严禁宣告 h2 ALPN。
        cfg.alpn_protocols.clear();
        Arc::new(cfg)
    })
}

fn is_loopback_or_private_bypass(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

async fn connect_tcp_maybe_proxied(
    host: &str,
    port: u16,
    namespace: &str,
) -> Result<TcpStream, String> {
    let proxy_opt = outbound::resolve_proxy_for_scope(namespace);
    match proxy_opt {
        Some(proxy_raw) if !is_loopback_or_private_bypass(host) => {
            connect_via_proxy(&proxy_raw, host, port).await
        }
        _ => {
            let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
                .await
                .map_err(|_| format!("连接 {host}:{port} 超时"))?
                .map_err(|e| format!("连接 {host}:{port} 失败：{e}"))?;
            let _ = tcp.set_nodelay(true);
            Ok(tcp)
        }
    }
}

fn percent_decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (h1, h2) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

type ParsedProxyUrl = (bool, Option<(String, String)>, String, u16);

fn parse_proxy_url(proxy_raw: &str) -> Result<ParsedProxyUrl, String> {
    let normalized = outbound::normalize_proxy_url(Some(proxy_raw))?
        .ok_or_else(|| "代理地址为空".to_string())?;
    let lower = normalized.to_ascii_lowercase();
    let (socks5, rest) = if let Some(r) = normalized
        .strip_prefix("socks5h://")
        .or_else(|| normalized.strip_prefix("socks5://"))
        .or_else(|| {
            if lower.starts_with("socks5") {
                normalized.split_once("://").map(|(_, r)| r)
            } else {
                None
            }
        }) {
        (true, r)
    } else if let Some((_, r)) = normalized.split_once("://") {
        (false, r)
    } else {
        return Err(format!("不支持的代理地址：{normalized}"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (auth, hostport) = match authority.rsplit_once('@') {
        Some((u, hp)) => {
            let (user, pass) = u.split_once(':').unwrap_or((u, ""));
            (
                Some((
                    percent_decode_component(user),
                    percent_decode_component(pass),
                )),
                hp,
            )
        }
        None => (None, authority),
    };
    let (p_host, p_port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, tail) = v6.split_once(']').ok_or("代理 IPv6 格式错误")?;
        let p: u16 = tail
            .strip_prefix(':')
            .ok_or("代理缺少端口")?
            .parse()
            .map_err(|_| "代理端口无效")?;
        (h.to_string(), p)
    } else {
        let (h, ps) = hostport.rsplit_once(':').ok_or("代理缺少端口")?;
        let p: u16 = ps.parse().map_err(|_| "代理端口无效")?;
        (h.to_string(), p)
    };
    Ok((socks5, auth, p_host, p_port))
}

async fn connect_via_proxy(
    proxy_raw: &str,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let (socks5, auth, p_host, p_port) = parse_proxy_url(proxy_raw)?;

    let mut tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((p_host.as_str(), p_port)),
    )
    .await
    .map_err(|_| format!("连接出站代理 {p_host}:{p_port} 超时"))?
    .map_err(|e| format!("连接出站代理 {p_host}:{p_port} 失败：{e}"))?;
    let _ = tcp.set_nodelay(true);

    if socks5 {
        socks5_handshake(&mut tcp, auth.as_ref(), target_host, target_port).await?;
    } else {
        http_connect_handshake(&mut tcp, auth.as_ref(), target_host, target_port).await?;
    }
    Ok(tcp)
}

async fn http_connect_handshake(
    tcp: &mut TcpStream,
    auth: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((u, p)) = auth {
        let tok = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {tok}\r\n"));
    }
    req.push_str("\r\n");

    tokio::time::timeout(CONNECT_TIMEOUT, async {
        tcp.write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut hdr = Vec::with_capacity(256);
        let mut b = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            if hdr.len() >= 16 * 1024 {
                return Err("代理 CONNECT 响应头过大".to_string());
            }
            let n = tcp.read(&mut b).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("代理在 CONNECT 完成前关闭连接".to_string());
            }
            hdr.push(b[0]);
        }
        let line = String::from_utf8_lossy(&hdr);
        let first = line.lines().next().unwrap_or("");
        let code = first
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if !(200..300).contains(&code) {
            return Err(format!("代理拒绝 CONNECT：{first}"));
        }
        Ok(())
    })
    .await
    .map_err(|_| "代理 CONNECT 握手超时".to_string())?
}

async fn socks5_handshake(
    tcp: &mut TcpStream,
    auth: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        if let Some((u, p)) = auth {
            tcp.write_all(&[0x05, 0x02, 0x00, 0x02])
                .await
                .map_err(|e| e.to_string())?;
            let mut m = [0u8; 2];
            tcp.read_exact(&mut m).await.map_err(|e| e.to_string())?;
            if m[0] != 0x05 {
                return Err("SOCKS5 协议版本错误".to_string());
            }
            if m[1] == 0x02 {
                let ub = u.as_bytes();
                let pb = p.as_bytes();
                if ub.len() > 255 || pb.len() > 255 {
                    return Err("SOCKS5 凭据过长".to_string());
                }
                let mut pkt = Vec::with_capacity(3 + ub.len() + pb.len());
                pkt.push(0x01);
                pkt.push(ub.len() as u8);
                pkt.extend_from_slice(ub);
                pkt.push(pb.len() as u8);
                pkt.extend_from_slice(pb);
                tcp.write_all(&pkt).await.map_err(|e| e.to_string())?;
                let mut res = [0u8; 2];
                tcp.read_exact(&mut res).await.map_err(|e| e.to_string())?;
                if res[1] != 0x00 {
                    return Err("SOCKS5 认证失败".to_string());
                }
            } else if m[1] != 0x00 {
                return Err("SOCKS5 认证方式不支持".to_string());
            }
        } else {
            tcp.write_all(&[0x05, 0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
            let mut m = [0u8; 2];
            tcp.read_exact(&mut m).await.map_err(|e| e.to_string())?;
            if m != [0x05, 0x00] {
                return Err("SOCKS5 代理要求认证".to_string());
            }
        }

        let clean = target_host.trim_start_matches('[').trim_end_matches(']');
        let mut req = Vec::with_capacity(7 + clean.len());
        req.extend_from_slice(&[0x05, 0x01, 0x00]);
        if let Ok(ip) = clean.parse::<std::net::IpAddr>() {
            match ip {
                std::net::IpAddr::V4(v4) => {
                    req.push(0x01);
                    req.extend_from_slice(&v4.octets());
                }
                std::net::IpAddr::V6(v6) => {
                    req.push(0x04);
                    req.extend_from_slice(&v6.octets());
                }
            }
        } else {
            let hb = clean.as_bytes();
            if hb.len() > 255 {
                return Err("目标主机名过长".to_string());
            }
            req.push(0x03);
            req.push(hb.len() as u8);
            req.extend_from_slice(hb);
        }
        req.extend_from_slice(&target_port.to_be_bytes());
        tcp.write_all(&req).await.map_err(|e| e.to_string())?;

        let mut head = [0u8; 4];
        tcp.read_exact(&mut head).await.map_err(|e| e.to_string())?;
        if head[0] != 0x05 || head[1] != 0x00 {
            return Err(format!("SOCKS5 连接目标失败（code={}）", head[1]));
        }
        match head[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x03 => {
                let mut len = [0u8; 1];
                tcp.read_exact(&mut len).await.map_err(|e| e.to_string())?;
                let mut skip = vec![0u8; len[0] as usize + 2];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            other => return Err(format!("SOCKS5 未知地址类型：{other}")),
        }
        Ok(())
    })
    .await
    .map_err(|_| "SOCKS5 握手超时".to_string())?
}

fn ws_accept_for(key: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(key.as_bytes());
    ctx.update(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(ctx.finish().as_ref())
}

fn parse_permessage_deflate(headers: &reqwest::header::HeaderMap) -> Option<WsDeflate> {
    for val in headers.get_all("sec-websocket-extensions") {
        let Ok(raw) = val.to_str() else { continue };
        for ext in raw.split(',') {
            let mut parts = ext.split(';').map(str::trim).filter(|s| !s.is_empty());
            let Some(name) = parts.next() else { continue };
            if !name.eq_ignore_ascii_case("permessage-deflate") {
                continue;
            }
            let mut client_no_context_takeover = false;
            let mut server_no_context_takeover = false;
            for param in parts {
                let key = param.split('=').next().unwrap_or(param).trim();
                if key.eq_ignore_ascii_case("client_no_context_takeover") {
                    client_no_context_takeover = true;
                } else if key.eq_ignore_ascii_case("server_no_context_takeover") {
                    server_no_context_takeover = true;
                }
            }
            return Some(WsDeflate::new(
                client_no_context_takeover,
                server_no_context_takeover,
            ));
        }
    }
    None
}

/// 发起 Codex Responses WSv2 握手。
pub async fn connect_responses_ws(
    ws_url: &str,
    namespace: &str,
    codex_headers: &[(String, String)],
) -> WsConnectOutcome {
    let parsed = match parse_ws_url(ws_url) {
        Ok(p) => p,
        Err(reason) => return WsConnectOutcome::FallbackToHttp { reason },
    };
    let tcp = match connect_tcp_maybe_proxied(&parsed.host, parsed.port, namespace).await {
        Ok(s) => s,
        Err(reason) => return WsConnectOutcome::FallbackToHttp { reason },
    };
    let mut stream = if parsed.tls {
        match configure_boring_ws() {
            Ok(conf) => {
                match tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    tokio_boring2::connect(conf, &parsed.host, tcp),
                )
                .await
                {
                    Ok(Ok(tls_stream)) => WsStream::Boring(Box::new(tls_stream)),
                    Ok(Err(e)) => {
                        return WsConnectOutcome::FallbackToHttp {
                            reason: format!("WS BoringSSL 握手失败：{e}"),
                        }
                    }
                    Err(_) => {
                        return WsConnectOutcome::FallbackToHttp {
                            reason: "WS BoringSSL 握手超时".into(),
                        }
                    }
                }
            }
            Err(_) => {
                let server_name = match ServerName::try_from(parsed.host.clone()) {
                    Ok(sn) => sn,
                    Err(e) => {
                        return WsConnectOutcome::FallbackToHttp {
                            reason: format!("TLS 主机名无效：{e}"),
                        }
                    }
                };
                let connector = tokio_rustls::TlsConnector::from(ws_tls_config().clone());
                match tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
                    .await
                {
                    Ok(Ok(tls_stream)) => WsStream::Rustls(Box::new(tls_stream)),
                    Ok(Err(e)) => {
                        return WsConnectOutcome::FallbackToHttp {
                            reason: format!("WS TLS 握手失败：{e}"),
                        }
                    }
                    Err(_) => {
                        return WsConnectOutcome::FallbackToHttp {
                            reason: "WS TLS 握手超时".into(),
                        }
                    }
                }
            }
        }
    } else {
        WsStream::Plain(tcp)
    };

    let mut nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce);
    let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce);
    let expected_accept = ws_accept_for(&ws_key);

    let host_hdr = if (parsed.tls && parsed.port == 443) || (!parsed.tls && parsed.port == 80) {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };

    let mut req = format!(
        "GET {} HTTP/1.1\r\n\
         Host: {host_hdr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\
         OpenAI-Beta: {WS_BETA_HEADER_VALUE}\r\n",
        parsed.path_and_query
    );

    let mut has_cookie = false;
    for (k, v) in codex_headers {
        let lower = k.to_ascii_lowercase();
        // WS 握手不带 HTTP 专属的 content-type / accept / content-encoding / openai-beta
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "upgrade"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "content-type"
                | "content-length"
                | "content-encoding"
                | "accept"
                | "openai-beta"
        ) {
            continue;
        }
        if lower == "cookie" {
            has_cookie = true;
        }
        if !v.bytes().any(|b| b == b'\r' || b == b'\n') {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    if !has_cookie {
        if let Some(cookie) = outbound::infra_cookie_header(namespace) {
            req.push_str(&format!("Cookie: {cookie}\r\n"));
        }
    }
    req.push_str("\r\n");

    let handshake_res = tokio::time::timeout(CONNECT_TIMEOUT, async {
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("写出 WS Upgrade 失败：{e}"))?;
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 2048];
        loop {
            if let Some(idx) = find_header_end(&buf) {
                return Ok((buf[..idx].to_vec(), buf[idx + 4..].to_vec()));
            }
            if buf.len() > 64 * 1024 {
                return Err("WS Upgrade 响应头超过 64KB".into());
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| format!("读取 WS Upgrade 响应失败：{e}"))?;
            if n == 0 {
                return Err("对端在 WS Upgrade 完成前关闭连接".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    })
    .await;

    let (raw_head, leftover) = match handshake_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(reason)) => return WsConnectOutcome::FallbackToHttp { reason },
        Err(_) => {
            return WsConnectOutcome::FallbackToHttp {
                reason: "等待 WS 101 响应超时".into(),
            }
        }
    };

    let head_str = String::from_utf8_lossy(&raw_head);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut header_map = reqwest::header::HeaderMap::new();
    let mut set_cookies: Vec<String> = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim().to_ascii_lowercase();
            let v = val.trim();
            if k == "set-cookie" {
                set_cookies.push(v.to_string());
            }
            if let (Ok(hn), Ok(hv)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                header_map.append(hn, hv);
            }
        }
    }
    if !set_cookies.is_empty() {
        outbound::absorb_infra_set_cookies(namespace, set_cookies.iter().map(String::as_str));
    }

    if status == 101 {
        let accept_ok = header_map
            .get("sec-websocket-accept")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == expected_accept);
        if !accept_ok {
            return WsConnectOutcome::FallbackToHttp {
                reason: "WS 101 Sec-WebSocket-Accept 校验不匹配".into(),
            };
        }
        let deflate = parse_permessage_deflate(&header_map);
        return WsConnectOutcome::Connected(Box::new(CodexWsSession {
            stream,
            prebuffer: leftover,
            deflate,
            upgrade_headers: header_map,
        }));
    }

    // 426 Upgrade Required / 404 / 405 / 501：上游要求或仅支持 HTTP SSE，无损回退。
    if matches!(status, 404 | 405 | 426 | 501) {
        return WsConnectOutcome::FallbackToHttp {
            reason: format!("WS Upgrade 返回 HTTP {status}"),
        };
    }

    // 401 / 402 / 403 / 429：读取错误正文，如果是 Cloudflare HTML 挑战可试 HTTP 或按统一分类器处理。
    let content_len = header_map
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body_bytes = leftover;
    while body_bytes.len() < content_len {
        let mut tmp = [0u8; 2048];
        match tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => body_bytes.extend_from_slice(&tmp[..n]),
        }
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    WsConnectOutcome::HttpRejected {
        status: if status == 0 { 502 } else { status },
        headers: header_map,
        body,
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// 构造 `response.create` 上行帧负载：路由字段 (`type`, `model`, `stream`, `service_tier`) 严格置顶。
pub fn build_response_create_frame(body: &Map<String, Value>) -> Result<Vec<u8>, UpstreamError> {
    let mut frame = Map::with_capacity(body.len() + 2);
    frame.insert("type".into(), Value::String("response.create".into()));
    for priority_key in ["model", "stream", "service_tier", "previous_response_id"] {
        if let Some(v) = body.get(priority_key) {
            frame.insert(priority_key.to_string(), v.clone());
        }
    }
    for (k, v) in body {
        if !frame.contains_key(k) {
            frame.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(meta)) = frame.get_mut("client_metadata") {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        meta.entry("x-codex-ws-stream-request-start-ms".to_string())
            .or_insert_with(|| Value::String(now_ms.to_string()));
    }
    serde_json::to_vec(&Value::Object(frame)).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化 WebSocket response.create 失败：{e}"),
        )
    })
}

/// 计算除 `input` / `previous_response_id` / `client_metadata` 外的参数指纹，用于判断是否允许增量续传。
pub fn ws_turn_params_fingerprint(body: &Map<String, Value>) -> String {
    let mut canonical: BTreeMap<&str, &Value> = BTreeMap::new();
    for (k, v) in body {
        if matches!(
            k.as_str(),
            "input" | "previous_response_id" | "client_metadata"
        ) {
            continue;
        }
        canonical.insert(k.as_str(), v);
    }
    serde_json::to_string(&canonical).unwrap_or_default()
}

fn canonical_history_item(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    let mut clean = Map::with_capacity(obj.len());
    for (k, v) in obj {
        // 忽略上游输出偶发的 id / status 装饰字段，保证 passthrough 与 bridge 多轮前缀都能精准对齐。
        if matches!(k.as_str(), "id" | "status") {
            continue;
        }
        clean.insert(k.clone(), v.clone());
    }
    // 统一 message content 的简写字符串与 `[{"type": "input_text"|"output_text", "text": ...}]` 单段形态
    if clean.get("type").and_then(Value::as_str) == Some("message") {
        if let Some(Value::Array(parts)) = clean.get("content") {
            if parts.len() == 1 {
                if let Some(txt) = parts[0].get("text").and_then(Value::as_str) {
                    let pt = parts[0].get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(pt, "input_text" | "output_text" | "text") {
                        clean.insert("content".into(), Value::String(txt.to_string()));
                    }
                }
            }
        }
    }
    Value::Object(clean)
}

/// 若当前完整请求与温热连接上一轮已提交历史严格前缀对齐，则生成仅含增量 `input` + `previous_response_id` 的请求体。
pub fn build_incremental_turn_body(
    full_body: &Map<String, Value>,
    pooled: &PooledWsSession,
) -> Option<Map<String, Value>> {
    if pooled.last_response_id.trim().is_empty()
        || pooled.committed_items.is_empty()
        || full_body.contains_key("previous_response_id")
    {
        return None;
    }
    if ws_turn_params_fingerprint(full_body) != pooled.params_fingerprint {
        return None;
    }
    let full_input = full_body.get("input")?.as_array()?;
    let prev_len = pooled.committed_items.len();
    if full_input.len() <= prev_len {
        return None;
    }
    for (lhs, rhs) in full_input[..prev_len]
        .iter()
        .zip(pooled.committed_items.iter())
    {
        if canonical_history_item(lhs) != canonical_history_item(rhs) {
            return None;
        }
    }
    let delta_items = full_input[prev_len..].to_vec();
    if delta_items.is_empty() {
        return None;
    }
    let mut delta = full_body.clone();
    delta.insert(
        "previous_response_id".into(),
        Value::String(pooled.last_response_id.clone()),
    );
    delta.insert("input".into(), Value::Array(delta_items));
    Some(delta)
}

/// 根据本轮完整输入与上游 `response.completed` 的 `response` 快照，生成下一轮可增量比对的历史基线。
pub fn compute_committed_items(
    sent_full_input: Option<&Value>,
    raw_response: Option<&Value>,
) -> Option<(String, Vec<Value>)> {
    let resp = raw_response?;
    let resp_id = resp.get("id")?.as_str()?.trim();
    if resp_id.is_empty() {
        return None;
    }
    let mut committed = sent_full_input
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let out_items = super::protocol::sanitize_input_items(resp.get("output"));
    committed.extend(out_items);
    Some((resp_id.to_string(), committed))
}

fn encode_masked_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    encode_masked_frame_with_rsv1(fin, false, opcode, payload)
}

fn encode_masked_frame_with_rsv1(fin: bool, rsv1: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut mask = [0u8; 4];
    rand::rng().fill_bytes(&mut mask);
    let len = payload.len();
    let head_cap =
        2 + if len < 126 {
            0
        } else if len <= 65535 {
            2
        } else {
            8
        } + 4;
    let mut out = Vec::with_capacity(head_cap + len);
    let b0 = (if fin { 0x80 } else { 0x00 }) | (if rsv1 { 0x40 } else { 0x00 }) | (opcode & 0x0f);
    out.push(b0);
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= 65535 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &byte) in payload.iter().enumerate() {
        out.push(byte ^ mask[i & 3]);
    }
    out
}

impl CodexWsSession {
    /// 非阻塞探测底层连接是否仍然存活（不产生半帧截断，任何已到达字节全部安全推入 `prebuffer`）。
    pub async fn probe_alive(&mut self) -> bool {
        let mut tmp = [0u8; 1024];
        let poll_res = std::future::poll_fn(|cx| {
            let mut rb = ReadBuf::new(&mut tmp);
            match Pin::new(&mut self.stream).poll_read(cx, &mut rb) {
                Poll::Pending => Poll::Ready(Ok(None)),
                Poll::Ready(Ok(())) => Poll::Ready(Ok(Some(rb.filled().len()))),
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            }
        })
        .await;
        match poll_res {
            Ok(None) => {}
            Ok(Some(0)) | Err(_) => return false,
            Ok(Some(n)) => self.prebuffer.extend_from_slice(&tmp[..n]),
        }
        // 若 prebuffer 首帧已经是 Close (0x08)，直接判定失活丢弃。
        if let Some(&first) = self.prebuffer.first() {
            if (first & 0x0f) == 0x08 {
                return false;
            }
        }
        true
    }

    /// 发送一条 Text JSON 消息；协商了 `permessage-deflate` 时自动压缩并在首帧打 `RSV1`；
    /// 超过 `1 MiB` 自动按 `Text(FIN=0)` + `Continue` 分片写出。
    pub async fn send_text(&mut self, payload: &[u8]) -> Result<(), UpstreamError> {
        let compressed_buf;
        let (wire_payload, compressed) = if let Some(deflate) = self.deflate.as_mut() {
            compressed_buf = deflate
                .compress_message(payload)
                .map_err(|msg| UpstreamError::new(UpstreamKind::Upstream, 502, msg))?;
            (compressed_buf.as_slice(), true)
        } else {
            (payload, false)
        };

        if wire_payload.len() <= FRAGMENT_SIZE {
            let wire = encode_masked_frame_with_rsv1(true, compressed, 0x01, wire_payload);
            self.stream.write_all(&wire).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("写出 WebSocket 请求帧失败：{e}"),
                )
            })?;
            return self.stream.flush().await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("刷新 WebSocket 请求流失败：{e}"),
                )
            });
        }

        let chunks: Vec<&[u8]> = wire_payload.chunks(FRAGMENT_SIZE).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let fin = idx + 1 == chunks.len();
            let opcode = if idx == 0 { 0x01 } else { 0x00 };
            // RFC 7692 §6.1：Per-Message Compressed 位 RSV1 只能置在首帧，续帧必须为 0。
            let rsv1 = compressed && idx == 0;
            let wire = encode_masked_frame_with_rsv1(fin, rsv1, opcode, chunk);
            self.stream.write_all(&wire).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("写出 WebSocket 分片帧失败：{e}"),
                )
            })?;
        }
        self.stream.flush().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("刷新 WebSocket 分片流失败：{e}"),
            )
        })
    }

    async fn read_exact_buffered(&mut self, out: &mut [u8]) -> Result<(), std::io::Error> {
        let mut filled = 0;
        if !self.prebuffer.is_empty() {
            let take = out.len().min(self.prebuffer.len());
            out[..take].copy_from_slice(&self.prebuffer[..take]);
            self.prebuffer.drain(..take);
            filled += take;
        }
        if filled < out.len() {
            self.stream.read_exact(&mut out[filled..]).await?;
        }
        Ok(())
    }

    async fn read_raw_frame(&mut self) -> Result<Option<(bool, bool, u8, Vec<u8>)>, UpstreamError> {
        let mut hdr = [0u8; 2];
        match self.read_exact_buffered(&mut hdr).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("读取 WebSocket 帧头失败：{e}"),
                ))
            }
        }
        let fin = (hdr[0] & 0x80) != 0;
        let rsv1 = (hdr[0] & 0x40) != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            self.read_exact_buffered(&mut ext).await.map_err(|e| {
                UpstreamError::new(UpstreamKind::Upstream, 502, format!("WS 长度扩展中断：{e}"))
            })?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            self.read_exact_buffered(&mut ext).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("WS 64位长度扩展中断：{e}"),
                )
            })?;
            let len64 = u64::from_be_bytes(ext);
            if len64 > MAX_INBOUND_MESSAGE_BYTES as u64 {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("上游 WebSocket 单帧过大：{len64} bytes"),
                ));
            }
            len = len64 as usize;
        }
        if len > MAX_INBOUND_MESSAGE_BYTES {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("上游 WebSocket 帧超过上限：{len} bytes"),
            ));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.read_exact_buffered(&mut mask).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("WS mask 读取中断：{e}"),
                )
            })?;
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.read_exact_buffered(&mut payload).await.map_err(|e| {
                UpstreamError::new(UpstreamKind::Upstream, 502, format!("WS 负载读取中断：{e}"))
            })?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }
        }
        Ok(Some((fin, rsv1, opcode, payload)))
    }

    fn decode_inbound_message(
        &mut self,
        compressed: bool,
        raw: Vec<u8>,
    ) -> Result<SseEvent, UpstreamError> {
        let bytes = if compressed {
            let deflate = self.deflate.as_mut().ok_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "上游发送了未协商 permessage-deflate 的 RSV1 压缩帧",
                )
            })?;
            deflate
                .decompress_message(&raw)
                .map_err(|msg| UpstreamError::new(UpstreamKind::Upstream, 502, msg))?
        } else {
            raw
        };
        let text = String::from_utf8(bytes).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("WebSocket Text 帧不是合法 UTF-8：{e}"),
            )
        })?;
        Ok(sse_event_from_ws_json(text))
    }

    /// 读取下一条完整业务 JSON 文本消息。
    ///
    /// **CPA #8514 关键保证**：收到 `Ping (0x09)` 时立即回写 `Pong (0x8A)` **并重置 `idle_timeout`
    /// 计时器**，收到 `Pong (0x0A)` 同样重置计时器，确保长思考期间只要连接活着就绝不误报 504。
    pub async fn next_text_event(
        &mut self,
        idle_timeout: Duration,
        overall_deadline: Instant,
    ) -> Result<Option<SseEvent>, UpstreamError> {
        let mut assembling: Option<(bool, Vec<u8>)> = None;
        loop {
            let now = Instant::now();
            if now >= overall_deadline {
                return Err(UpstreamError::new(
                    UpstreamKind::Timeout,
                    504,
                    "Codex WebSocket 整轮推理超时",
                ));
            }
            let wait = idle_timeout.min(overall_deadline.saturating_duration_since(now));
            let frame = match tokio::time::timeout(wait, self.read_raw_frame()).await {
                Ok(Ok(Some(f))) => f,
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!(
                            "上游 WebSocket {} 秒无心跳或事件响应",
                            idle_timeout.as_secs()
                        ),
                    ))
                }
            };

            let (fin, rsv1, opcode, payload) = frame;
            match opcode {
                // Ping：立即回 Pong，下一轮循环重新赋予完整 idle_timeout。
                0x09 => {
                    let pong = encode_masked_frame(true, 0x0A, &payload);
                    let _ = self.stream.write_all(&pong).await;
                    let _ = self.stream.flush().await;
                }
                // Pong：保活确认，重置 idle_timeout。
                0x0A => {}
                // Close：回一个空 Close 后正常结束流。
                0x08 => {
                    let close = encode_masked_frame(true, 0x08, &[]);
                    let _ = self.stream.write_all(&close).await;
                    return Ok(None);
                }
                // Binary：官方 `codex-rs` 严禁二进制事件帧。
                0x02 => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "unexpected binary websocket event from Codex upstream",
                    ));
                }
                // Text 首帧或单帧
                0x01 => {
                    if fin {
                        return self.decode_inbound_message(rsv1, payload).map(Some);
                    }
                    assembling = Some((rsv1, payload));
                }
                // Continuation 分片续帧
                0x00 => {
                    let Some((_, buf)) = assembling.as_mut() else {
                        return Err(UpstreamError::new(
                            UpstreamKind::Upstream,
                            502,
                            "收到无首帧的孤立 WebSocket Continuation 帧",
                        ));
                    };
                    if buf.len() + payload.len() > MAX_INBOUND_MESSAGE_BYTES {
                        return Err(UpstreamError::new(
                            UpstreamKind::Upstream,
                            502,
                            "上游分片组装消息超出 16 MiB 上限",
                        ));
                    }
                    buf.extend_from_slice(&payload);
                    if fin {
                        let (msg_compressed, full) = assembling.take().unwrap_or_default();
                        return self.decode_inbound_message(msg_compressed, full).map(Some);
                    }
                }
                _ => {}
            }
        }
    }
}

fn sse_event_from_ws_json(data: String) -> SseEvent {
    let event = serde_json::from_str::<Value>(&data)
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    SseEvent { event, data }
}

/// 从 `codex.rate_limits` 控制事件提取实时额度快照（WS 模式下额度不通过每轮 HTTP 头下发，而走此帧）。
pub fn usage_from_ws_rate_limits(
    data: &Value,
    now: time::OffsetDateTime,
) -> Option<aetherhub_chatgpt::CodexUsage> {
    let payload = data.get("rate_limits").unwrap_or(data);
    if payload.get("rate_limit").is_some() {
        return Some(aetherhub_chatgpt::CodexUsage::from_wham(payload, now));
    }
    if payload.get("primary_window").is_some() || payload.get("secondary_window").is_some() {
        let wrapped = json!({
            "plan_type": payload.get("plan_type").cloned().unwrap_or(Value::Null),
            "rate_limit": payload,
            "credits": payload.get("credits").cloned().unwrap_or(Value::Null),
        });
        return Some(aetherhub_chatgpt::CodexUsage::from_wham(&wrapped, now));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![(if fin { 0x80 } else { 0x00 }) | opcode];
        if payload.len() < 126 {
            out.push(payload.len() as u8);
        } else {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    async fn read_client_masked_frame(sock: &mut TcpStream) -> (bool, u8, Vec<u8>) {
        let mut h = [0u8; 2];
        sock.read_exact(&mut h).await.unwrap();
        let fin = (h[0] & 0x80) != 0;
        let opcode = h[0] & 0x0f;
        assert_ne!(h[1] & 0x80, 0, "RFC 6455 客户端上行帧必须带掩码");
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            sock.read_exact(&mut ext).await.unwrap();
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            sock.read_exact(&mut ext).await.unwrap();
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        sock.read_exact(&mut mask).await.unwrap();
        let mut data = vec![0u8; len];
        sock.read_exact(&mut data).await.unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        (fin, opcode, data)
    }

    #[tokio::test]
    async fn ws_v2_handshake_ping_pong_idle_renewal_and_cookie_capture() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ns = "chatgpt:acct_ws_test";

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req_buf.push(b[0]);
            }
            let req_str = String::from_utf8_lossy(&req_buf);
            assert!(
                req_str.contains("OpenAI-Beta: responses_websockets=2026-02-06\r\n"),
                "{req_str}"
            );
            assert!(!req_str.to_ascii_lowercase().contains("content-type:"));
            let key = req_str
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim();
            let accept = ws_accept_for(key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\
                 Set-Cookie: __oailb=ws-node-7; Path=/; HttpOnly\r\n\
                 x-codex-turn-state: ts-ws-1\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();

            // 读客户端发来的 response.create 帧
            let (fin, op, payload) = read_client_masked_frame(&mut sock).await;
            assert!(fin && op == 0x01);
            let parsed: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(parsed["type"], "response.create");
            assert_eq!(parsed["model"], "gpt-6-astra");

            // 模拟长思考：idle_timeout 只有 120ms，每 70ms 发两次 Ping 共耗时 160ms > 120ms！
            // 若客户端不在 Ping 时续期读超时就会报 504（复现 CPA #8514）。
            tokio::time::sleep(Duration::from_millis(70)).await;
            sock.write_all(&server_frame(true, 0x09, b"hb1"))
                .await
                .unwrap();
            let (_, pong_op, pong_body) = read_client_masked_frame(&mut sock).await;
            assert_eq!(pong_op, 0x0A);
            assert_eq!(pong_body, b"hb1");

            tokio::time::sleep(Duration::from_millis(70)).await;
            sock.write_all(&server_frame(true, 0x09, b"hb2"))
                .await
                .unwrap();
            let (_, pong_op2, _) = read_client_masked_frame(&mut sock).await;
            assert_eq!(pong_op2, 0x0A);

            // 分两片发送最终 completed 事件
            let msg = br#"{"type":"response.completed","response":{"id":"resp_1","model":"gpt-6-astra","output":[]}}"#;
            sock.write_all(&server_frame(false, 0x01, &msg[..25]))
                .await
                .unwrap();
            sock.write_all(&server_frame(true, 0x00, &msg[25..]))
                .await
                .unwrap();
        });

        let ws_url = format!("ws://127.0.0.1:{port}/codex/responses");
        let headers = vec![
            ("authorization".into(), "Bearer tok".into()),
            ("content-type".into(), "application/json".into()),
        ];
        let mut sess = match connect_responses_ws(&ws_url, ns, &headers).await {
            WsConnectOutcome::Connected(s) => s,
            _ => panic!("expected Connected"),
        };
        assert_eq!(
            outbound::infra_cookie_header(ns).as_deref(),
            Some("__oailb=ws-node-7")
        );
        assert_eq!(
            sess.upgrade_headers
                .get("x-codex-turn-state")
                .unwrap()
                .to_str()
                .unwrap(),
            "ts-ws-1"
        );

        let mut body = Map::new();
        body.insert("input".into(), json!([]));
        body.insert("model".into(), json!("gpt-6-astra"));
        body.insert("stream".into(), json!(true));
        let frame = build_response_create_frame(&body).unwrap();
        // 验证 model 字段排在 input 之前
        let frame_str = std::str::from_utf8(&frame).unwrap();
        assert!(frame_str.find("\"model\"").unwrap() < frame_str.find("\"input\"").unwrap());
        sess.send_text(&frame).await.unwrap();

        let ev = sess
            .next_text_event(
                Duration::from_millis(120),
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event, "response.completed");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ws_426_upgrade_required_triggers_clean_http_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n")
                .await;
        });
        let outcome =
            connect_responses_ws(&format!("ws://127.0.0.1:{port}/codex/responses"), "ns", &[])
                .await;
        assert!(matches!(outcome, WsConnectOutcome::FallbackToHttp { .. }));
    }

    #[tokio::test]
    async fn boring_ws_client_hello_advertises_pq_mlkem_without_grease_or_alpn() {
        fn is_grease_u16(v: u16) -> bool {
            (v & 0x0f0f) == 0x0a0a && (v >> 8) == (v & 0xff)
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut rec_hdr = [0u8; 5];
            sock.read_exact(&mut rec_hdr).await.unwrap();
            assert_eq!(rec_hdr[0], 0x16, "TLS Handshake record");
            let rec_len = u16::from_be_bytes([rec_hdr[3], rec_hdr[4]]) as usize;
            let mut body = vec![0u8; rec_len];
            sock.read_exact(&mut body).await.unwrap();
            body
        });

        let client_tcp = TcpStream::connect(addr).await.unwrap();
        let conf = configure_boring_ws().expect("boring ws config");
        let _ = tokio_boring2::connect(conf, "chatgpt.com", client_tcp).await;
        let ch = server.await.unwrap();

        // Handshake Header (4B) + ClientVersion (2B) + Random (32B) = offset 38
        assert_eq!(ch[0], 0x01, "ClientHello");
        let mut pos = 38;
        let sid_len = ch[pos] as usize;
        pos += 1 + sid_len;
        let cs_len = u16::from_be_bytes([ch[pos], ch[pos + 1]]) as usize;
        pos += 2;
        for chunk in ch[pos..pos + cs_len].chunks_exact(2) {
            let suite = u16::from_be_bytes([chunk[0], chunk[1]]);
            assert!(
                !is_grease_u16(suite),
                "cipher suite 含 GREASE: 0x{suite:04x}"
            );
        }
        pos += cs_len;
        let comp_len = ch[pos] as usize;
        pos += 1 + comp_len;
        let ext_total = u16::from_be_bytes([ch[pos], ch[pos + 1]]) as usize;
        pos += 2;
        let end = pos + ext_total;

        let mut has_alpn = false;
        let mut groups = Vec::new();
        while pos + 4 <= end {
            let ext_type = u16::from_be_bytes([ch[pos], ch[pos + 1]]);
            let ext_len = u16::from_be_bytes([ch[pos + 2], ch[pos + 3]]) as usize;
            pos += 4;
            assert!(
                !is_grease_u16(ext_type),
                "TLS extension 含浏览器 GREASE: 0x{ext_type:04x}"
            );
            if ext_type == 0x0010 {
                has_alpn = true;
            }
            if ext_type == 0x000a && ext_len >= 2 {
                let list_len = u16::from_be_bytes([ch[pos], ch[pos + 1]]) as usize;
                for g in ch[pos + 2..pos + 2 + list_len].chunks_exact(2) {
                    let gid = u16::from_be_bytes([g[0], g[1]]);
                    assert!(
                        !is_grease_u16(gid),
                        "supported_groups 含 GREASE: 0x{gid:04x}"
                    );
                    groups.push(gid);
                }
            }
            pos += ext_len;
        }
        assert!(!has_alpn, "RFC 6455 WS Upgrade TLS 严禁携带 ALPN 扩展");
        assert!(
            groups.contains(&0x11ec),
            "ClientHello 必须宣告后量子混合组 X25519MLKEM768 (0x11ec)，实际={groups:04x?}"
        );
    }

    #[tokio::test]
    async fn ws_permessage_deflate_roundtrips_compressed_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req_buf.push(b[0]);
            }
            let req_str = String::from_utf8_lossy(&req_buf);
            assert!(
                req_str
                    .to_ascii_lowercase()
                    .contains("sec-websocket-extensions: permessage-deflate"),
                "{req_str}"
            );
            let key = req_str
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim();
            let accept = ws_accept_for(key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\
                 Sec-WebSocket-Extensions: permessage-deflate; server_no_context_takeover; client_no_context_takeover\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();

            // 读取客户端发来的带 RSV1 + 掩码压缩帧
            let mut h = [0u8; 2];
            sock.read_exact(&mut h).await.unwrap();
            assert_ne!(h[0] & 0x40, 0, "客户端启用 deflate 后首帧必须置 RSV1");
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                sock.read_exact(&mut ext).await.unwrap();
                len = u16::from_be_bytes(ext) as usize;
            }
            let mut mask = [0u8; 4];
            sock.read_exact(&mut mask).await.unwrap();
            let mut data = vec![0u8; len];
            sock.read_exact(&mut data).await.unwrap();
            for (i, byte) in data.iter_mut().enumerate() {
                *byte ^= mask[i & 3];
            }
            let mut dec = WsDeflate::new(true, true);
            let plain = dec.decompress_message(&data).unwrap();
            let parsed: Value = serde_json::from_slice(&plain).unwrap();
            assert_eq!(parsed["type"], "response.create");

            // 服务端回传压缩的 response.completed 帧（置 RSV1 = 0x40）
            let reply_plain = br#"{"type":"response.completed","response":{"id":"resp_def","model":"gpt-5.4","output":[]}}"#;
            let reply_comp = dec.compress_message(reply_plain).unwrap();
            let mut out = vec![0x80 | 0x40 | 0x01, reply_comp.len() as u8];
            out.extend_from_slice(&reply_comp);
            sock.write_all(&out).await.unwrap();
        });

        let mut sess = match connect_responses_ws(
            &format!("ws://127.0.0.1:{port}/codex/responses"),
            "chatgpt:deflate",
            &[],
        )
        .await
        {
            WsConnectOutcome::Connected(s) => s,
            _ => panic!("expected Connected"),
        };
        let mut body = Map::new();
        body.insert("model".into(), json!("gpt-5.4"));
        body.insert("stream".into(), json!(true));
        body.insert(
            "input".into(),
            json!([{ "type": "message", "role": "user", "content": "repeat ".repeat(120) }]),
        );
        let frame = build_response_create_frame(&body).unwrap();
        sess.send_text(&frame).await.unwrap();
        let ev = sess
            .next_text_event(
                Duration::from_secs(2),
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event, "response.completed");
        server.await.unwrap();
    }

    #[test]
    fn parse_proxy_url_percent_decodes_http_and_socks5_credentials() {
        let (socks5, auth, host, port) =
            parse_proxy_url("http://user%40corp:p%40ss%3Aw%2F%25%23+1@127.0.0.1:7890").unwrap();
        assert!(!socks5);
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 7890);
        assert_eq!(
            auth,
            Some(("user@corp".to_string(), "p@ss:w/%#+1".to_string()))
        );

        let (socks5_2, auth_2, host_2, port_2) =
            parse_proxy_url("socks5h://u%3A1:s%23e%2Fc%40r%25et@[::1]:1080").unwrap();
        assert!(socks5_2);
        assert_eq!(host_2, "::1");
        assert_eq!(port_2, 1080);
        assert_eq!(auth_2, Some(("u:1".to_string(), "s#e/c@r%et".to_string())));
    }
}
