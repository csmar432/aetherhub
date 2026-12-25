//! Broker 的网络入口：HTTP（配对 / 密文中继 / 出借隧道升级），以及可选的独立隧道端口。
//!
//! 这是一个**盲中继**：它转发密文、保管配对登记，但看不到提示词和回复，
//! 也无权替任何人调用出借方的通道。见 [`crate::e2e`] 的信任模型。
//!
//! 部署形态：HTTP 默认只绑 `127.0.0.1`，由 Caddy 终结 HTTPS 后反代进来。
//!
//! 出借方的反向长连接默认也走这个 HTTP 入口：向 `GET /v2/mesh/tunnel` 发
//! `Connection: Upgrade` / `Upgrade: nexus-tunnel/2`，Broker 回 `101` 之后，这条连接就变成裸的双向
//! 字节流，上面跑隧道帧。这样整个服务只需要 443 一个对外端口，出借方能穿过 HTTP 代理和只放行
//! 80/443 的网络，也不用把证书私钥再交给 Broker。
//!
//! 独立的隧道端口（[`BrokerConfig::tunnel_addr`]）是可选的：Broker 自己终结 TLS（证书文件由
//! Caddy / certbot 续期，运行中热加载），出借方在配置里填了 `tunnel_port` 才会去连它。

use super::embedded::{EmbeddedBroker, PairError, RelayError, SealedOut};
use super::tls::{self, CertFiles};
use crate::e2e::{self, PopChallenge};
use crate::protocol::{
    read_frame, write_frame, TunnelFrame, RPC_UPGRADE_PROTOCOL, TUNNEL_UPGRADE_PATH,
    TUNNEL_UPGRADE_PROTOCOL,
};
use crate::types::NodeId;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::{Bytes, BytesMut};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, info, warn};

/// 出借节点这么久没有任何数据回传就判超时。
const IDLE_TIMEOUT: Duration = Duration::from_secs(240);
/// SSE 心跳间隔：穿过各种代理的空闲超时。
const HEARTBEAT: Duration = Duration::from_secs(20);
/// 隧道握手各步的时限。
const HANDSHAKE_STEP: Duration = Duration::from_secs(5);
const TLS_ACCEPT: Duration = Duration::from_secs(10);
/// 单次请求体上限（密文）。比明文上限多留一点记录开销。
const MAX_RELAY_BODY: usize = e2e::MAX_BODY + 4 * 1024 * 1024;
/// 每个来源 IP 每分钟最多发起多少次中继 / 配对请求。
const RATE_PER_MIN: u32 = 600;

const UPGRADE_MSG: &str =
    "协调服务器已升级到端到端加密协议（v2），旧版 AetherHub 客户端不能再使用，请升级 AetherHub 后重新配对";

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub http_addr: SocketAddr,
    /// 可选：额外开一个独立的隧道端口（裸 TCP，自己终结 TLS）。
    /// `None` 时出借隧道只有 HTTP 升级（`/v2/mesh/tunnel`）这一个入口，这也是推荐的部署方式。
    pub tunnel_addr: Option<SocketAddr>,
    /// 独立隧道端口的 TLS 证书。只在 `tunnel_addr` 有值时有意义；
    /// 那时 `None` 必须显式允许明文隧道，否则拒绝启动。
    pub tls: Option<CertFiles>,
    pub allow_plaintext_tunnel: bool,
    /// 部署口令（可选）：设了就要求出借方握手时带上它（两种入口都要）。
    pub shared_secret: Option<String>,
    /// 无条件信任 `X-Forwarded-For`。默认只在直连方是本机回环（Caddy 同机）时才信。
    /// Caddy 在另一个容器里时必须打开，否则所有用户在限流里被当成同一个来源。
    pub trust_proxy: bool,
    /// 证书文件检查间隔。
    pub cert_reload: Duration,
}

pub struct RunningBroker {
    pub http_addr: SocketAddr,
    /// 独立隧道端口的实际地址；没开时为 `None`。
    pub tunnel_addr: Option<SocketAddr>,
    pub broker: Arc<EmbeddedBroker>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningBroker {
    pub fn shutdown(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Drop for RunningBroker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ───────────────────────── 限流 ─────────────────────────

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 防爆破：某个 IP 在 60 秒内失败 5 次就锁 60 秒。
#[derive(Default)]
struct FailLimiter {
    table: Mutex<HashMap<String, (u32, i64)>>,
}

impl FailLimiter {
    fn blocked(&self, ip: &str, now: i64) -> bool {
        let mut t = self.table.lock().unwrap_or_else(|p| p.into_inner());
        match t.get(ip) {
            Some(&(_, until)) if until > now => true,
            Some(&(_, until)) if until != 0 => {
                t.remove(ip);
                false
            }
            _ => false,
        }
    }

    fn record_fail(&self, ip: &str, now: i64) {
        let mut t = self.table.lock().unwrap_or_else(|p| p.into_inner());
        if t.len() > 10_000 {
            t.retain(|_, (_, until)| *until > now);
        }
        let e = t.entry(ip.to_string()).or_insert((0, 0));
        e.0 += 1;
        if e.0 >= 5 {
            e.1 = now + 60;
        }
    }

    fn clear(&self, ip: &str) {
        self.table
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(ip);
    }
}

/// 固定窗口计数：每个 IP 每分钟最多 `limit` 次。
#[derive(Default)]
struct RateLimiter {
    table: Mutex<HashMap<String, (u32, i64)>>,
}

impl RateLimiter {
    fn allow(&self, ip: &str, now: i64, limit: u32) -> bool {
        let mut t = self.table.lock().unwrap_or_else(|p| p.into_inner());
        if t.len() > 10_000 {
            t.retain(|_, (_, reset)| *reset > now);
        }
        let e = t.entry(ip.to_string()).or_insert((0, now + 60));
        if e.1 <= now {
            *e = (0, now + 60);
        }
        e.0 += 1;
        e.0 <= limit
    }
}

struct AppState {
    broker: Arc<EmbeddedBroker>,
    fails: FailLimiter,
    rate: RateLimiter,
    /// 独立隧道端口是否走 TLS（没开独立端口时为 false）。
    tunnel_tls: bool,
    trust_proxy: bool,
    shared_secret: Option<Arc<String>>,
}

fn client_ip(state: &AppState, peer: SocketAddr, headers: &HeaderMap) -> String {
    if state.trust_proxy || peer.ip().is_loopback() {
        // 信任前置反代时，必须取最右侧（`rsplit(',')`）由可信反向代理最后追加的真实来源 IP，
        // 绝不能取客户端可随意伪造的最左侧项，否则攻击者每发一包换一个假 X-Forwarded-For 就能绕过限流。
        if let Some(xff) = headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.rsplit(','))
            .map(str::trim)
            .find(|s| !s.is_empty())
        {
            return xff.to_string();
        }
    }
    peer.ip().to_string()
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_node_id(s: &str) -> bool {
    s.strip_prefix("node_").is_some_and(|h| is_lower_hex(h, 32))
}

// ───────────────────────── HTTP ─────────────────────────

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/mesh/health", get(health_handler))
        .route("/v2/mesh/health", get(health_handler))
        .route("/v2/mesh/pair/resolve", post(resolve_handler))
        .route("/v2/mesh/pair/confirm", post(confirm_handler))
        .route(
            "/v2/mesh/relay/{node_id}",
            post(relay_handler).layer(DefaultBodyLimit::max(MAX_RELAY_BODY)),
        )
        .route("/v2/mesh/rpc/{node_id}", get(rpc_upgrade_handler))
        .route(TUNNEL_UPGRADE_PATH, get(tunnel_upgrade_handler))
        // 旧版（明文）接口：给旧客户端一个看得懂的说明，而不是 404。
        .route("/v1/mesh/pair/register", post(upgrade_pair))
        .route("/v1/mesh/pair/resolve", post(upgrade_pair))
        .route("/v1/chat/completions", post(upgrade_chat))
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let online = state.broker.online_provider_count();
    Json(json!({
        "status": "ok",
        "service": "aetherhub-broker",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": 2,
        // 出借隧道可以经本服务的 HTTP(S) 端口升级建立。新版客户端靠它判断 Broker 够不够新。
        "tunnel_upgrade": true,
        // 独立的隧道端口是否走 TLS；没开独立端口时恒为 false。
        "tunnel_tls": state.tunnel_tls,
        "timestamp": now_secs(),
        "online_providers": online
    }))
}

async fn upgrade_pair() -> impl IntoResponse {
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(json!({ "success": false, "error": UPGRADE_MSG })),
    )
}

async fn upgrade_chat() -> impl IntoResponse {
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(json!({ "error": { "message": UPGRADE_MSG, "type": "upgrade_required" } })),
    )
}

fn err_json(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "success": false, "error": msg }))).into_response()
}

#[derive(Debug, Deserialize)]
struct ResolveReq {
    lookup_id: String,
}

async fn resolve_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ResolveReq>,
) -> Response {
    let now = now_secs();
    let ip = client_ip(&state, peer, &headers);
    if state.fails.blocked(&ip, now) || !state.rate.allow(&ip, now, RATE_PER_MIN) {
        warn!(%ip, "配对解析被限流");
        return err_json(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试");
    }
    if !is_lower_hex(&req.lookup_id, 32) {
        return err_json(StatusCode::BAD_REQUEST, "lookup_id 格式不对");
    }
    match state.broker.resolve_pairing(&req.lookup_id).await {
        Some(rec) => {
            state.fails.clear(&ip);
            info!(node_id = %rec.node_id, "配对码解析成功");
            Json(json!({
                "lookup_id": rec.lookup_id,
                "node_id": rec.node_id,
                "pubkey": rec.pubkey,
                "device_name": rec.device_name,
                "channels": rec.channels,
                "models": rec.models,
                "expires_at": rec.expires_at,
                "reg_mac": rec.reg_mac,
                "max_uses": rec.max_uses,
                "uses_remaining": rec.uses_remaining,
                "ttl_secs": rec.ttl_secs,
            }))
            .into_response()
        }
        None => {
            state.fails.record_fail(&ip, now);
            err_json(StatusCode::NOT_FOUND, "not_found")
        }
    }
}

#[derive(Debug, Deserialize)]
struct ConfirmReq {
    lookup_id: String,
    consumer_pubkey: String,
    consumer_name: String,
    confirm_mac: String,
}

async fn confirm_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ConfirmReq>,
) -> Response {
    let now = now_secs();
    let ip = client_ip(&state, peer, &headers);
    if state.fails.blocked(&ip, now) || !state.rate.allow(&ip, now, RATE_PER_MIN) {
        return err_json(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试");
    }
    if !is_lower_hex(&req.lookup_id, 32)
        || !is_lower_hex(&req.consumer_pubkey, 64)
        || !is_lower_hex(&req.confirm_mac, 64)
        || req.consumer_name.chars().count() > 64
    {
        return err_json(StatusCode::BAD_REQUEST, "确认请求格式不对");
    }
    match state
        .broker
        .confirm_pairing(
            &req.lookup_id,
            &req.consumer_pubkey,
            &req.consumer_name,
            &req.confirm_mac,
        )
        .await
    {
        Ok(ack_mac) => {
            state.fails.clear(&ip);
            Json(json!({ "success": true, "ack_mac": ack_mac })).into_response()
        }
        Err(PairError::NotFound) => {
            state.fails.record_fail(&ip, now);
            err_json(StatusCode::NOT_FOUND, "not_found")
        }
        Err(PairError::Offline) => err_json(StatusCode::SERVICE_UNAVAILABLE, "出借方不在线"),
        Err(PairError::Timeout) => err_json(StatusCode::GATEWAY_TIMEOUT, "出借方没有及时确认"),
        Err(PairError::Rejected(msg)) => err_json(StatusCode::CONFLICT, &msg),
    }
}

/// 密文中继：请求体是使用方加密好的整份请求，响应是出借方密文的 SSE。
/// Broker 不解析、不记录其中任何内容。
async fn relay_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let now = now_secs();
    let ip = client_ip(&state, peer, &headers);
    if !state.rate.allow(&ip, now, RATE_PER_MIN) {
        return err_json(StatusCode::TOO_MANY_REQUESTS, "请求太频繁");
    }
    if !valid_node_id(&node_id) {
        return err_json(StatusCode::BAD_REQUEST, "node_id 格式不对");
    }
    let mut stream = match state.broker.relay_sealed(&NodeId(node_id), body).await {
        Ok(s) => s,
        Err(RelayError::Offline) => {
            return err_json(StatusCode::SERVICE_UNAVAILABLE, "出借节点当前离线")
        }
        Err(RelayError::Busy) => return err_json(StatusCode::TOO_MANY_REQUESTS, "出借方正忙"),
    };

    let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(64);
    tokio::spawn(async move {
        let emit = |text: String| {
            let tx = out_tx.clone();
            async move { tx.send(Ok(Bytes::from(text))).await.is_ok() }
        };
        let fail = |code: &str, message: &str| {
            format!(
                "event: error\ndata: {}\n\n",
                json!({ "code": code, "message": message })
            )
        };
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.tick().await; // 第一下立刻返回，跳过
        let mut last = tokio::time::Instant::now();
        loop {
            tokio::select! {
                out = stream.recv() => {
                    last = tokio::time::Instant::now();
                    let keep_going = match out {
                        Some(SealedOut::Data(d)) => emit(format!("data: {}\n\n", BASE64.encode(&d))).await,
                        Some(SealedOut::End) => {
                            emit("event: end\ndata: {}\n\n".to_string()).await;
                            false
                        }
                        Some(SealedOut::Error { code, message }) => {
                            emit(fail(&code, &message)).await;
                            false
                        }
                        None => {
                            emit(fail("PROVIDER_DISCONNECTED", "出借方的连接中断了")).await;
                            false
                        }
                    };
                    if !keep_going {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if last.elapsed() > IDLE_TIMEOUT {
                        emit(fail("TIMEOUT", "出借方长时间没有数据回传，已超时")).await;
                        break;
                    }
                    // 注释行：保活，并让我们尽早发现使用方已经走了（发送失败）。
                    if !emit(": ping\n\n".to_string()).await {
                        break;
                    }
                }
            }
        }
        // stream 在这里被丢掉：使用方半路走了的话，出借方会收到 Close。
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(ReceiverStream::new(out_rx)))
        .unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "构建响应流失败"))
}

// ───────────────────────── 全双工密文 RPC 中继 ─────────────────────────

const RPC_FRAME_CHUNK: u8 = 0x01;
const RPC_FRAME_EOF: u8 = 0x02;
const RPC_FRAME_ERR: u8 = 0x03;

/// 全双工密文流升级入口：`GET /v2/mesh/rpc/{node_id}`，带 `Connection: Upgrade` 与
/// `Upgrade: nexus-rpc/2`。101 升级后的字节流帧格式：`[kind: u8][len: u32 BE][payload]`：
/// - `0x01`：一段 Noise 密文记录（Broker 完全看不懂明文）；
/// - `0x02`：本方向密文流结束；
/// - `0x03`：传输层错误 JSON（仅用于对端掉线/解不开首包等握手外错误）。
async fn rpc_upgrade_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node_id): Path<String>,
    mut req: Request,
) -> Response {
    let ip = client_ip(&state, peer, req.headers());
    if !state.rate.allow(&ip, now_secs(), RATE_PER_MIN) {
        return err_json(StatusCode::TOO_MANY_REQUESTS, "请求太频繁");
    }
    if !valid_node_id(&node_id) {
        return err_json(StatusCode::BAD_REQUEST, "node_id 格式不对");
    }
    let wants_rpc = header_has_token(req.headers(), header::CONNECTION, "upgrade")
        && header_has_token(req.headers(), header::UPGRADE, RPC_UPGRADE_PROTOCOL);
    if !wants_rpc {
        return (
            StatusCode::UPGRADE_REQUIRED,
            [
                (header::UPGRADE, RPC_UPGRADE_PROTOCOL),
                (header::CONNECTION, "Upgrade"),
            ],
            Json(json!({
                "success": false,
                "error": format!("这个地址只接受 {RPC_UPGRADE_PROTOCOL} 协议的升级请求")
            })),
        )
            .into_response();
    }

    let handle = match state.broker.open_bidi_sealed(&NodeId(node_id)).await {
        Ok(h) => h,
        Err(RelayError::Offline) => {
            return err_json(StatusCode::SERVICE_UNAVAILABLE, "出借节点当前离线")
        }
        Err(RelayError::Busy) => return err_json(StatusCode::TOO_MANY_REQUESTS, "出借方正忙"),
    };

    let on_upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        pump_rpc_upgraded(TokioIo::new(upgraded), handle).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, RPC_UPGRADE_PROTOCOL)
        .body(Body::empty())
        .unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "构建升级响应失败"))
}

async fn write_rpc_wire<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&head).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    w.flush().await
}

const MAX_RPC_WIRE_FRAME: usize = 4 * 1024 * 1024;

async fn read_rpc_payload_timed<R: AsyncRead + Unpin>(
    reader: &mut R,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut scratch = [0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(scratch.len());
        let n = tokio::time::timeout(IDLE_TIMEOUT, reader.read(&mut scratch[..want]))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "rpc wire payload read timeout",
                )
            })??;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "rpc wire payload eof",
            ));
        }
        out.extend_from_slice(&scratch[..n]);
        remaining -= n;
    }
    Ok(out)
}

async fn pump_rpc_upgraded<S>(stream: S, mut handle: super::embedded::BidiRelayHandle)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let handle_up_tx = handle.outbound_cloner();
    let stream_id = handle.stream_id;

    let up_task = async move {
        let mut head = [0u8; 5];
        let mut total_up_bytes: usize = 0;
        loop {
            match tokio::time::timeout(IDLE_TIMEOUT, reader.read_exact(&mut head)).await {
                Ok(Ok(_)) => {}
                _ => {
                    let _ = handle_up_tx
                        .send(TunnelFrame::Close {
                            stream_id,
                            reason: Some("consumer_closed".into()),
                        })
                        .await;
                    break;
                }
            }
            let kind = head[0];
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > MAX_RPC_WIRE_FRAME || total_up_bytes.saturating_add(len) > MAX_RELAY_BODY {
                let _ = handle_up_tx
                    .send(TunnelFrame::Close {
                        stream_id,
                        reason: Some("stream_limit_exceeded".into()),
                    })
                    .await;
                break;
            }
            let payload = if len > 0 {
                match read_rpc_payload_timed(&mut reader, len).await {
                    Ok(buf) => buf,
                    Err(_) => {
                        let _ = handle_up_tx
                            .send(TunnelFrame::Close {
                                stream_id,
                                reason: Some("consumer_closed".into()),
                            })
                            .await;
                        break;
                    }
                }
            } else {
                Vec::new()
            };
            total_up_bytes = total_up_bytes.saturating_add(payload.len());
            match kind {
                RPC_FRAME_CHUNK => {
                    if send_sealed_stream_slices(
                        &handle_up_tx,
                        stream_id,
                        Bytes::from(payload),
                        false,
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                RPC_FRAME_EOF => {
                    let _ = send_sealed_stream_slices(&handle_up_tx, stream_id, Bytes::new(), true)
                        .await;
                    break;
                }
                _ => break,
            }
        }
    };

    let down_task = async move {
        loop {
            let out = match tokio::time::timeout(IDLE_TIMEOUT, handle.recv()).await {
                Ok(Some(out)) => out,
                Ok(None) => break,
                Err(_) => {
                    let err_bytes =
                        json!({ "code": "TIMEOUT", "message": "等待出借方响应超时" }).to_string();
                    let _ = tokio::time::timeout(
                        IDLE_TIMEOUT,
                        write_rpc_wire(&mut writer, RPC_FRAME_ERR, err_bytes.as_bytes()),
                    )
                    .await;
                    break;
                }
            };
            match out {
                SealedOut::Data(d) => {
                    if !matches!(
                        tokio::time::timeout(
                            IDLE_TIMEOUT,
                            write_rpc_wire(&mut writer, RPC_FRAME_CHUNK, &d),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                SealedOut::End => {
                    let _ = tokio::time::timeout(
                        IDLE_TIMEOUT,
                        write_rpc_wire(&mut writer, RPC_FRAME_EOF, &[]),
                    )
                    .await;
                    break;
                }
                SealedOut::Error { code, message } => {
                    let err_bytes = json!({ "code": code, "message": message }).to_string();
                    let _ = tokio::time::timeout(
                        IDLE_TIMEOUT,
                        write_rpc_wire(&mut writer, RPC_FRAME_ERR, err_bytes.as_bytes()),
                    )
                    .await;
                    break;
                }
            }
        }
    };

    // 注意：双向流里上行先发完 EOF 是常态（客户端发完请求体等回复），只有下行结束才关闭整条连接！
    tokio::pin!(up_task);
    tokio::pin!(down_task);
    let mut up_done = false;
    loop {
        tokio::select! {
            _ = &mut up_task, if !up_done => {
                up_done = true;
            }
            _ = &mut down_task => {
                break;
            }
        }
    }
}

async fn send_sealed_stream_slices(
    tx: &mpsc::Sender<TunnelFrame>,
    stream_id: u64,
    data: Bytes,
    fin: bool,
) -> Result<(), ()> {
    const SLICE: usize = 192 * 1024;
    if data.is_empty() {
        return tx
            .send(TunnelFrame::SealedStream {
                stream_id,
                data: Bytes::new(),
                fin,
            })
            .await
            .map_err(|_| ());
    }
    let mut off = 0;
    while off < data.len() {
        let end = (off + SLICE).min(data.len());
        let is_last = fin && end == data.len();
        tx.send(TunnelFrame::SealedStream {
            stream_id,
            data: data.slice(off..end),
            fin: is_last,
        })
        .await
        .map_err(|_| ())?;
        off = end;
    }
    Ok(())
}

// ───────────────────────── 出借隧道 ─────────────────────────

/// 常量时间比较，口令比对不因前缀相同的长度泄露差异。
fn secrets_match(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

async fn nack<S>(stream: &mut S, node_id: String, error: &str)
where
    S: AsyncWrite + Unpin,
{
    let _ = write_frame(
        stream,
        &TunnelFrame::HandshakeAck {
            success: false,
            node_id,
            error: Some(error.to_string()),
        },
    )
    .await;
}

/// `Connection` / `Upgrade` 这类逗号分隔的头里是否带有某个 token（不区分大小写）。
fn header_has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case(token))
}

/// 出借隧道的 HTTP 升级入口：`GET /v2/mesh/tunnel`，带 `Connection: Upgrade` 与
/// `Upgrade: nexus-tunnel/2`。回 101 之后这条连接就是裸字节流，后面的握手、持有证明、
/// 帧调度与独立隧道端口完全一样。
async fn tunnel_upgrade_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
) -> Response {
    let ip = client_ip(&state, peer, req.headers());
    if !state.rate.allow(&ip, now_secs(), RATE_PER_MIN) {
        return err_json(StatusCode::TOO_MANY_REQUESTS, "连接太频繁，请稍后再试");
    }
    let wants_tunnel = header_has_token(req.headers(), header::CONNECTION, "upgrade")
        && header_has_token(req.headers(), header::UPGRADE, TUNNEL_UPGRADE_PROTOCOL);
    if !wants_tunnel {
        return (
            StatusCode::UPGRADE_REQUIRED,
            [
                (header::UPGRADE, TUNNEL_UPGRADE_PROTOCOL),
                (header::CONNECTION, "Upgrade"),
            ],
            Json(json!({
                "success": false,
                "error": format!("这个地址只接受 {TUNNEL_UPGRADE_PROTOCOL} 协议的升级请求")
            })),
        )
            .into_response();
    }

    // 升级在 101 发出之后才会完成，所以放到后台等；这个 handler 先把 101 回出去。
    let on_upgrade = hyper::upgrade::on(&mut req);
    let broker = Arc::clone(&state.broker);
    let secret = state.shared_secret.clone();
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => serve_tunnel(broker, TokioIo::new(upgraded), ip, secret).await,
            Err(e) => debug!(%ip, "隧道协议升级失败: {e}"),
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, TUNNEL_UPGRADE_PROTOCOL)
        .body(Body::empty())
        .unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "构建响应失败"))
}

/// 处理一条刚接入的隧道连接：握手 → 持有证明 → 交给引擎。
/// `peer` 只用于日志（独立端口是对端地址，HTTP 升级是转发头里的真实来源）。
async fn serve_tunnel<S>(
    broker: Arc<EmbeddedBroker>,
    mut stream: S,
    peer: String,
    shared_secret: Option<Arc<String>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut buf = BytesMut::with_capacity(1024);

    let first = tokio::time::timeout(HANDSHAKE_STEP, read_frame(&mut stream, &mut buf)).await;
    let Ok(Ok(Some(TunnelFrame::Handshake {
        node_id,
        token,
        role,
        device_name,
        pubkey,
        ..
    }))) = first
    else {
        warn!(%peer, "首帧不是合法的握手帧，关闭连接");
        return;
    };

    if let Some(expected) = shared_secret.as_deref() {
        if !token.as_deref().is_some_and(|t| secrets_match(t, expected)) {
            warn!(%node_id, %peer, "握手口令不对，拒绝连接");
            nack(&mut stream, node_id, "鉴权口令无效或不匹配").await;
            return;
        }
    }
    if role != "provider" {
        nack(&mut stream, node_id, "只接受出借方的隧道连接").await;
        return;
    }
    let Some(pubkey_hex) = pubkey.map(|p| p.to_ascii_lowercase()) else {
        warn!(%node_id, %peer, "握手没有带设备公钥（旧版客户端）");
        nack(
            &mut stream,
            node_id,
            "客户端版本过旧：这个协调服务器要求端到端加密，请升级 AetherHub 后重试",
        )
        .await;
        return;
    };
    let Ok(pk) = e2e::key_from_hex(&pubkey_hex) else {
        nack(&mut stream, node_id, "设备公钥格式不对").await;
        return;
    };
    if e2e::node_id_of(&pk) != node_id {
        warn!(%node_id, %peer, "node_id 与公钥对不上");
        nack(&mut stream, node_id, "node_id 必须是设备公钥的哈希").await;
        return;
    }

    // 持有证明：确认对面真的握着这把私钥，而不是照抄了别人的 node_id。
    let Ok(challenge) = PopChallenge::new() else {
        return;
    };
    if write_frame(
        &mut stream,
        &TunnelFrame::HandshakeChallenge {
            nonce: challenge.nonce_hex(),
            broker_key: challenge.public_hex(),
        },
    )
    .await
    .is_err()
    {
        return;
    }
    let proof = tokio::time::timeout(HANDSHAKE_STEP, read_frame(&mut stream, &mut buf)).await;
    let Ok(Ok(Some(TunnelFrame::HandshakeProof { proof }))) = proof else {
        warn!(%node_id, %peer, "没有收到持有证明");
        return;
    };
    let verified = e2e::from_hex(&proof)
        .ok_or(e2e::E2eError::BadKey)
        .and_then(|p| challenge.verify(&node_id, &pk, &p));
    if let Err(e) = verified {
        warn!(%node_id, %peer, "持有证明未通过: {e}");
        nack(&mut stream, node_id, "持有证明未通过：你没有这个节点的私钥").await;
        return;
    }

    let ack = TunnelFrame::HandshakeAck {
        success: true,
        node_id: node_id.clone(),
        error: None,
    };
    if write_frame(&mut stream, &ack).await.is_err() {
        return;
    }
    let device_name = device_name.map(|d| d.chars().take(64).collect::<String>());
    info!(%node_id, ?device_name, %peer, "对等节点握手成功");
    broker
        .accept_provider_with_meta(NodeId(node_id), device_name, pubkey_hex, stream)
        .await;
}

async fn accept_loop(
    listener: TcpListener,
    broker: Arc<EmbeddedBroker>,
    tls: Option<tokio_rustls::TlsAcceptor>,
    secret: Option<Arc<String>>,
) {
    loop {
        let (sock, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                warn!("接受隧道连接失败: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = sock.set_nodelay(true);
        let (broker, secret, tls) = (Arc::clone(&broker), secret.clone(), tls.clone());
        tokio::spawn(async move {
            match tls {
                Some(acceptor) => {
                    match tokio::time::timeout(TLS_ACCEPT, acceptor.accept(sock)).await {
                        Ok(Ok(s)) => serve_tunnel(broker, s, peer.to_string(), secret).await,
                        Ok(Err(e)) => debug!(%peer, "TLS 握手失败: {e}"),
                        Err(_) => debug!(%peer, "TLS 握手超时"),
                    }
                }
                None => serve_tunnel(broker, sock, peer.to_string(), secret).await,
            }
        });
    }
}

/// 绑定端口并启动 HTTP（以及可选的独立隧道端口）。端口填 0 会自动分配（测试用）。
pub async fn start(cfg: BrokerConfig) -> Result<RunningBroker, String> {
    let mut tasks = Vec::new();

    // 证书与明文开关只属于独立隧道端口。没开那个端口却配了证书，说明部署者以为隧道在走
    // 这张证书——宁可拒绝启动，也不要悄悄忽略。
    if cfg.tunnel_addr.is_none() && cfg.tls.is_some() {
        return Err(
            "配置了 NEXUS_TLS_CERT / NEXUS_TLS_KEY，却没有设置 AETHERHUB_PORT_TUNNEL：这张证书只用于独立的\
             隧道端口。出借隧道现在默认经 HTTPS 入口升级建立，不需要证书。要开独立端口就设 \
             AETHERHUB_PORT_TUNNEL，否则请去掉证书配置"
                .to_string(),
        );
    }

    let mut tls_acceptor = None;
    if cfg.tunnel_addr.is_some() {
        match &cfg.tls {
            Some(files) => {
                let (acceptor, watcher) = tls::server_acceptor(files.clone(), cfg.cert_reload)?;
                tasks.push(watcher);
                tls_acceptor = Some(acceptor);
            }
            None if cfg.allow_plaintext_tunnel => {
                warn!(
                    "独立隧道端口以【明文】运行（NEXUS_ALLOW_PLAINTEXT_TUNNEL=1）：只应该用于本机调试"
                );
            }
            None => {
                return Err(
                    "独立隧道端口没有配置 TLS 证书（NEXUS_TLS_CERT / NEXUS_TLS_KEY），不能以明文运行。\
                     本机调试可以设 NEXUS_ALLOW_PLAINTEXT_TUNNEL=1；不需要独立端口就不要设 AETHERHUB_PORT_TUNNEL"
                        .to_string(),
                )
            }
        }
    }

    let tunnel_listener = match cfg.tunnel_addr {
        Some(addr) => Some(
            TcpListener::bind(addr)
                .await
                .map_err(|e| format!("绑定隧道端口 {addr} 失败：{e}"))?,
        ),
        None => None,
    };
    let http_listener = TcpListener::bind(cfg.http_addr)
        .await
        .map_err(|e| format!("绑定 HTTP 端口 {} 失败：{e}", cfg.http_addr))?;
    let tunnel_addr = match &tunnel_listener {
        Some(l) => Some(l.local_addr().map_err(|e| e.to_string())?),
        None => None,
    };
    let http_addr = http_listener.local_addr().map_err(|e| e.to_string())?;

    let broker = Arc::new(EmbeddedBroker::new());
    let secret = cfg.shared_secret.clone().map(Arc::new);
    if let Some(listener) = tunnel_listener {
        tasks.push(tokio::spawn(accept_loop(
            listener,
            Arc::clone(&broker),
            tls_acceptor.clone(),
            secret.clone(),
        )));
    }

    let state = Arc::new(AppState {
        broker: Arc::clone(&broker),
        fails: FailLimiter::default(),
        rate: RateLimiter::default(),
        tunnel_tls: tls_acceptor.is_some(),
        trust_proxy: cfg.trust_proxy,
        shared_secret: secret,
    });
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    tasks.push(tokio::spawn(async move {
        if let Err(e) = axum::serve(http_listener, app).await {
            warn!("HTTP 服务退出: {e}");
        }
    }));

    Ok(RunningBroker {
        http_addr,
        tunnel_addr,
        broker,
        tasks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::client::{open_tunnel, open_tunnel_within, tunnel_http_client};
    use crate::e2e::Identity;
    use crate::protocol::Duplex;
    use tokio::net::TcpStream;

    /// 出借隧道的两个入口：HTTP 升级（默认），以及可选的独立裸 TCP 端口。
    /// 握手与鉴权的测试两条路都要走一遍，保证它们的行为完全一样。
    #[derive(Clone, Copy, Debug)]
    enum Via {
        Upgrade,
        Raw,
    }
    const BOTH: [Via; 2] = [Via::Upgrade, Via::Raw];

    type Conn = Box<dyn Duplex>;

    /// 两个入口都开着的明文配置（测试专用）。
    fn plain_cfg() -> BrokerConfig {
        BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            tunnel_addr: Some("127.0.0.1:0".parse().unwrap()),
            tls: None,
            allow_plaintext_tunnel: true,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: Duration::from_secs(60),
        }
    }

    async fn broker() -> RunningBroker {
        start(plain_cfg()).await.unwrap()
    }

    fn url(b: &RunningBroker, path: &str) -> String {
        format!("http://{}{}", b.http_addr, path)
    }

    fn handshake(id: &Identity, pubkey: Option<String>, token: Option<&str>) -> TunnelFrame {
        TunnelFrame::Handshake {
            node_id: id.node_id(),
            token: token.map(str::to_string),
            role: "provider".into(),
            client_version: "test".into(),
            device_name: Some("测试机".into()),
            pubkey,
        }
    }

    async fn dial(b: &RunningBroker, via: Via) -> (Conn, BytesMut) {
        let conn: Conn = match via {
            Via::Raw => Box::new(TcpStream::connect(b.tunnel_addr.unwrap()).await.unwrap()),
            Via::Upgrade => {
                let http = tunnel_http_client().unwrap();
                Box::new(
                    open_tunnel(&http, &format!("http://{}", b.http_addr))
                        .await
                        .unwrap(),
                )
            }
        };
        (conn, BytesMut::new())
    }

    async fn next(s: &mut Conn, buf: &mut BytesMut) -> Option<TunnelFrame> {
        tokio::time::timeout(Duration::from_secs(5), read_frame(s, buf))
            .await
            .expect("等帧超时")
            .unwrap_or(None)
    }

    /// 在已经建好的连接上走完整个握手。
    async fn handshake_on(s: &mut Conn, buf: &mut BytesMut, id: &Identity) {
        write_frame(s, &handshake(id, Some(id.public_hex()), None))
            .await
            .unwrap();
        let Some(TunnelFrame::HandshakeChallenge { nonce, broker_key }) = next(s, buf).await else {
            panic!("应当收到持有证明的题")
        };
        let proof = e2e::pop_prove(id, &broker_key, &nonce).unwrap();
        write_frame(
            s,
            &TunnelFrame::HandshakeProof {
                proof: e2e::to_hex(&proof),
            },
        )
        .await
        .unwrap();
        match next(s, buf).await {
            Some(TunnelFrame::HandshakeAck { success: true, .. }) => {}
            other => panic!("握手应当成功: {other:?}"),
        }
    }

    /// 走完整个握手，返回已在线的连接。
    async fn connect_provider(b: &RunningBroker, via: Via, id: &Identity) -> (Conn, BytesMut) {
        let (mut s, mut buf) = dial(b, via).await;
        handshake_on(&mut s, &mut buf, id).await;
        (s, buf)
    }

    async fn rejected_with(
        b: &RunningBroker,
        via: Via,
        first: TunnelFrame,
        answer_with: Option<&Identity>,
    ) -> String {
        let (mut s, mut buf) = dial(b, via).await;
        write_frame(&mut s, &first).await.unwrap();
        loop {
            match next(&mut s, &mut buf).await {
                Some(TunnelFrame::HandshakeChallenge { nonce, broker_key }) => {
                    let id = answer_with.expect("这个用例不该走到出题这一步");
                    let proof = e2e::pop_prove(id, &broker_key, &nonce).unwrap();
                    write_frame(
                        &mut s,
                        &TunnelFrame::HandshakeProof {
                            proof: e2e::to_hex(&proof),
                        },
                    )
                    .await
                    .unwrap();
                }
                Some(TunnelFrame::HandshakeAck {
                    success: false,
                    error,
                    ..
                }) => return error.unwrap_or_default(),
                other => panic!("{via:?}：期望被拒绝，实际 {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_provider_that_proves_it_owns_its_key_comes_online() {
        let b = broker().await;
        for via in BOTH {
            let id = Identity::generate().unwrap();
            let (_s, _buf) = connect_provider(&b, via, &id).await;
            let mut online = false;
            for _ in 0..100 {
                if b.broker.is_provider_online(&NodeId(id.node_id())).await {
                    online = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(online, "{via:?}：握手成功后节点应当在线");
        }
    }

    #[tokio::test]
    async fn an_old_client_without_a_key_is_told_to_upgrade() {
        let b = broker().await;
        for via in BOTH {
            let id = Identity::generate().unwrap();
            let why = rejected_with(&b, via, handshake(&id, None, None), None).await;
            assert!(why.contains("升级"), "{via:?}: {why}");
            assert!(!b.broker.is_provider_online(&NodeId(id.node_id())).await);
        }
    }

    #[tokio::test]
    async fn a_node_id_that_is_not_the_hash_of_the_key_is_refused() {
        let b = broker().await;
        for via in BOTH {
            let (victim, attacker) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            // 攻击者报受害者的 node_id,却带自己的公钥。
            let first = TunnelFrame::Handshake {
                node_id: victim.node_id(),
                token: None,
                role: "provider".into(),
                client_version: "t".into(),
                device_name: None,
                pubkey: Some(attacker.public_hex()),
            };
            let why = rejected_with(&b, via, first, None).await;
            assert!(why.contains("哈希"), "{via:?}: {why}");
        }
    }

    #[tokio::test]
    async fn copying_someone_elses_node_id_and_public_key_does_not_get_you_in() {
        let b = broker().await;
        for via in BOTH {
            let victim = Identity::generate().unwrap();
            let attacker = Identity::generate().unwrap();
            // 受害者先正常上线。
            let (_vs, _vb) = connect_provider(&b, via, &victim).await;
            tokio::time::sleep(Duration::from_millis(100)).await;

            // 攻击者照抄受害者的 node_id 与公钥(这些都是公开信息),但只能用自己的私钥答题。
            let why = rejected_with(
                &b,
                via,
                handshake(&victim, Some(victim.public_hex()), None),
                Some(&attacker),
            )
            .await;
            assert!(why.contains("私钥"), "{via:?}: {why}");
            // 受害者的连接没被顶掉。
            assert!(b.broker.is_provider_online(&NodeId(victim.node_id())).await);
        }
    }

    #[tokio::test]
    async fn the_deployment_secret_is_enforced_when_configured() {
        let mut cfg = plain_cfg();
        cfg.shared_secret = Some("s3cret".into());
        let b = start(cfg).await.unwrap();
        for via in BOTH {
            let id = Identity::generate().unwrap();
            for token in [None, Some("wrong"), Some("s3cre")] {
                let why =
                    rejected_with(&b, via, handshake(&id, Some(id.public_hex()), token), None)
                        .await;
                assert!(why.contains("口令"), "{via:?}: {why}");
            }
            // 口令对了才进得去出题这一步。
            let (mut s, mut buf) = dial(&b, via).await;
            write_frame(
                &mut s,
                &handshake(&id, Some(id.public_hex()), Some("s3cret")),
            )
            .await
            .unwrap();
            assert!(
                matches!(
                    next(&mut s, &mut buf).await,
                    Some(TunnelFrame::HandshakeChallenge { .. })
                ),
                "{via:?}"
            );
        }
    }

    #[tokio::test]
    async fn garbage_and_non_handshake_first_frames_just_close_the_connection() {
        let b = broker().await;
        for via in BOTH {
            let (mut s, mut buf) = dial(&b, via).await;
            write_frame(&mut s, &TunnelFrame::Ping { timestamp: 1 })
                .await
                .unwrap();
            assert!(next(&mut s, &mut buf).await.is_none(), "{via:?}");
            let (mut s, mut buf) = dial(&b, via).await;
            tokio::io::AsyncWriteExt::write_all(&mut s, b"GET / HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            assert!(next(&mut s, &mut buf).await.is_none(), "{via:?}");
        }
    }

    #[tokio::test]
    async fn refuses_to_start_a_plaintext_standalone_port_unless_explicitly_allowed() {
        let mut cfg = plain_cfg();
        cfg.allow_plaintext_tunnel = false;
        let err = start(cfg)
            .await
            .err()
            .expect("开了独立端口却没有证书又不允许明文,必须拒绝启动");
        assert!(err.contains("NEXUS_TLS_CERT"), "{err}");
    }

    #[tokio::test]
    async fn without_a_standalone_port_the_http_upgrade_is_the_only_entrance_and_needs_no_certificate(
    ) {
        let mut cfg = plain_cfg();
        cfg.tunnel_addr = None;
        cfg.allow_plaintext_tunnel = false; // 没有独立端口，就没有“明文隧道”可言
        let b = start(cfg).await.expect("不开独立端口时不需要证书");
        assert!(b.tunnel_addr.is_none());

        let id = Identity::generate().unwrap();
        let (_s, _buf) = connect_provider(&b, Via::Upgrade, &id).await;
        assert!(b.broker.is_provider_online(&NodeId(id.node_id())).await);

        let v: serde_json::Value = reqwest::get(url(&b, "/v2/mesh/health"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["tunnel_upgrade"], true);
        assert_eq!(v["tunnel_tls"], false, "没开独立端口，它就谈不上 TLS");
        assert_eq!(v["online_providers"], 1);
    }

    #[tokio::test]
    async fn a_certificate_without_a_standalone_port_is_a_configuration_error() {
        let mut cfg = plain_cfg();
        cfg.tunnel_addr = None;
        cfg.tls = Some(CertFiles {
            cert: "/nowhere/x.crt".into(),
            key: "/nowhere/x.key".into(),
        });
        let err = start(cfg)
            .await
            .err()
            .expect("配了证书却没有独立端口,说明部署者以为隧道在用这张证书,必须拒绝");
        assert!(err.contains("AETHERHUB_PORT_TUNNEL"), "{err}");
    }

    /// 发一个带指定升级头的 GET 到隧道升级地址，返回响应。
    async fn upgrade_probe(
        b: &RunningBroker,
        connection: Option<&str>,
        upgrade: Option<&str>,
    ) -> reqwest::Response {
        let mut req = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap()
            .get(url(b, TUNNEL_UPGRADE_PATH));
        if let Some(c) = connection {
            req = req.header("connection", c);
        }
        if let Some(u) = upgrade {
            req = req.header("upgrade", u);
        }
        req.send().await.unwrap()
    }

    #[tokio::test]
    async fn the_upgrade_endpoint_insists_on_a_proper_upgrade_request() {
        let b = broker().await;

        // 普通 GET、只有一半的升级头、协议名不对：426，并告诉对方要升级成什么。
        for (connection, upgrade) in [
            (None, None),
            (Some("Upgrade"), None),
            (None, Some(TUNNEL_UPGRADE_PROTOCOL)),
            (Some("Upgrade"), Some("websocket")),
            (Some("keep-alive"), Some(TUNNEL_UPGRADE_PROTOCOL)),
        ] {
            let r = upgrade_probe(&b, connection, upgrade).await;
            assert_eq!(r.status(), 426, "{connection:?} {upgrade:?}");
            assert_eq!(
                r.headers()["upgrade"].to_str().unwrap(),
                TUNNEL_UPGRADE_PROTOCOL
            );
        }

        // 头里的 token 不区分大小写，可以和别的 token 并列（代理常常改写 Connection）。
        let r = upgrade_probe(&b, Some("keep-alive, Upgrade"), Some("NEXUS-TUNNEL/2")).await;
        assert_eq!(r.status(), 101);
        assert_eq!(
            r.headers()["upgrade"].to_str().unwrap(),
            TUNNEL_UPGRADE_PROTOCOL
        );
        assert!(r.headers()["connection"]
            .to_str()
            .unwrap()
            .eq_ignore_ascii_case("upgrade"));

        // 只开放 GET。
        let post = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url(&b, TUNNEL_UPGRADE_PATH))
            .send()
            .await
            .unwrap();
        assert_eq!(post.status(), 405);
    }

    #[tokio::test]
    async fn the_request_timeout_only_covers_setting_up_the_tunnel_not_its_whole_life() {
        let b = broker().await;
        let http = tunnel_http_client().unwrap();
        let mut s: Conn = Box::new(
            open_tunnel_within(
                &http,
                &format!("http://{}", b.http_addr),
                Duration::from_millis(300),
            )
            .await
            .unwrap(),
        );
        let mut buf = BytesMut::new();
        let id = Identity::generate().unwrap();
        handshake_on(&mut s, &mut buf, &id).await;

        // 请求时限（300ms）早就过了，隧道必须照常可用：Ping 得到 Pong，节点仍然在线。
        tokio::time::sleep(Duration::from_millis(1200)).await;
        write_frame(&mut s, &TunnelFrame::Ping { timestamp: 7 })
            .await
            .unwrap();
        assert!(
            matches!(
                next(&mut s, &mut buf).await,
                Some(TunnelFrame::Pong { timestamp: 7 })
            ),
            "请求级的超时不该把已经建好的隧道掐断"
        );
        assert!(b.broker.is_provider_online(&NodeId(id.node_id())).await);
    }

    #[tokio::test]
    async fn upgrade_attempts_are_rate_limited_per_source() {
        let b = broker().await;
        let client = reqwest::Client::new();
        let mut last = 0;
        for _ in 0..=RATE_PER_MIN {
            last = client
                .get(url(&b, TUNNEL_UPGRADE_PATH))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16();
        }
        assert_eq!(last, 429, "同一来源每分钟的升级尝试有上限");
    }

    #[tokio::test]
    async fn the_old_plaintext_api_answers_426_with_a_readable_reason() {
        let b = broker().await;
        let c = reqwest::Client::new();
        for path in ["/v1/mesh/pair/register", "/v1/mesh/pair/resolve"] {
            let r = c.post(url(&b, path)).json(&json!({})).send().await.unwrap();
            assert_eq!(r.status(), 426, "{path}");
            let v: serde_json::Value = r.json().await.unwrap();
            assert!(
                v["error"].as_str().unwrap().contains("升级"),
                "旧客户端读的是字符串 error"
            );
        }
        let r = c
            .post(url(&b, "/v1/chat/completions"))
            .json(&json!({"model":"x","messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 426);
        let v: serde_json::Value = r.json().await.unwrap();
        assert!(v["error"]["message"].as_str().unwrap().contains("升级"));
    }

    #[tokio::test]
    async fn health_reports_the_protocol_without_leaking_anything_sensitive() {
        let b = broker().await;
        let v: serde_json::Value = reqwest::get(url(&b, "/v1/mesh/health"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["protocol"], 2);
        assert_eq!(v["tunnel_upgrade"], true);
        assert_eq!(v["tunnel_tls"], false);
        assert_eq!(v["online_providers"], 0);
    }

    #[tokio::test]
    async fn bad_input_is_rejected_before_it_touches_the_registry() {
        let b = broker().await;
        let c = reqwest::Client::new();
        let post = |path: &str, body: serde_json::Value| {
            let c = c.clone();
            let u = url(&b, path);
            async move { c.post(u).json(&body).send().await.unwrap() }
        };
        assert_eq!(
            post("/v2/mesh/pair/resolve", json!({"lookup_id": "NX-1234"}))
                .await
                .status(),
            400
        );
        assert_eq!(
            post(
                "/v2/mesh/pair/resolve",
                json!({"lookup_id": "A".repeat(32)})
            )
            .await
            .status(),
            400,
            "只收小写十六进制"
        );
        let missing = post(
            "/v2/mesh/pair/resolve",
            json!({"lookup_id": "0".repeat(32)}),
        )
        .await;
        assert_eq!(missing.status(), 404);
        let v: serde_json::Value = missing.json().await.unwrap();
        assert_eq!(
            v["error"], "not_found",
            "我们自己的 404 带说明,客户端靠它区分旧版 Broker"
        );
        assert_eq!(
            post(
                "/v2/mesh/pair/confirm",
                json!({"lookup_id": "0".repeat(32), "consumer_pubkey": "zz", "consumer_name": "x", "confirm_mac": "0".repeat(64)})
            )
            .await
            .status(),
            400
        );
        // 中继:node_id 格式不对 / 节点不在线。
        let r = c
            .post(url(&b, "/v2/mesh/relay/not-a-node"))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        let r = c
            .post(url(&b, &format!("/v2/mesh/relay/node_{}", "0".repeat(32))))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 503);
    }

    #[tokio::test]
    async fn repeated_wrong_guesses_lock_the_source_out() {
        let b = broker().await;
        let c = reqwest::Client::new();
        let guess = || async {
            c.post(url(&b, "/v2/mesh/pair/resolve"))
                .json(&json!({"lookup_id": "0".repeat(32)}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        for _ in 0..5 {
            assert_eq!(guess().await, 404);
        }
        assert_eq!(guess().await, 429, "连错 5 次就该被锁");
    }

    #[test]
    fn forwarded_for_is_only_trusted_from_a_local_proxy_and_takes_rightmost_ip() {
        let st = |trust| AppState {
            broker: Arc::new(EmbeddedBroker::new()),
            fails: FailLimiter::default(),
            rate: RateLimiter::default(),
            tunnel_tls: false,
            trust_proxy: trust,
            shared_secret: None,
        };
        let mut h = HeaderMap::new();
        // 客户端伪造最左侧 1.1.1.1，可信反代在最右侧追加真实客户端 IP 203.0.113.9。
        h.insert(
            "x-forwarded-for",
            "1.1.1.1, 10.0.0.5, 203.0.113.9".parse().unwrap(),
        );
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "198.51.100.7:5000".parse().unwrap();
        assert_eq!(
            client_ip(&st(false), local, &h),
            "203.0.113.9",
            "本机反代：取最右侧由反代追加的真实 IP，忽略左侧伪造项"
        );
        assert_eq!(
            client_ip(&st(false), remote, &h),
            "198.51.100.7",
            "外部直连伪造的 XFF 不能信,否则谁都能逃过限流"
        );
        assert_eq!(
            client_ip(&st(true), remote, &h),
            "203.0.113.9",
            "显式声明在代理后面时同样取最右侧条目"
        );

        // 单一条目、末尾多余逗号/空白、以及多条 X-Forwarded-For 头均能正确提取最右侧有效 IP。
        let mut single = HeaderMap::new();
        single.insert("x-forwarded-for", "  203.0.113.42  ".parse().unwrap());
        assert_eq!(client_ip(&st(true), remote, &single), "203.0.113.42");

        let mut multi_hdr = HeaderMap::new();
        multi_hdr.append("x-forwarded-for", "8.8.8.8".parse().unwrap());
        multi_hdr.append("x-forwarded-for", "9.9.9.9, 192.0.2.88, ".parse().unwrap());
        assert_eq!(client_ip(&st(true), remote, &multi_hdr), "192.0.2.88");
    }

    #[test]
    fn rate_and_fail_limiters_reset_after_their_window() {
        let r = RateLimiter::default();
        for _ in 0..3 {
            assert!(r.allow("ip", 100, 3));
        }
        assert!(!r.allow("ip", 100, 3));
        assert!(r.allow("ip", 161, 3), "窗口过了重新计数");

        let f = FailLimiter::default();
        for _ in 0..5 {
            f.record_fail("ip", 100);
        }
        assert!(f.blocked("ip", 150));
        assert!(!f.blocked("ip", 161), "锁定期过了自动解开");
        assert!(!f.blocked("ip", 162));
    }
}
