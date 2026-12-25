//! 出借方与使用方之间的端到端加密全双工 RPC 字节流（如 Cursor `agent.v1.AgentService/Run`）。
//!
//! - Broker 只转发 `TunnelFrame::SealedStream`（或升级流上的 `[kind][len][ciphertext]`），
//!   看不到路径、请求头、Protobuf 帧与任何账号 Token；
//! - 出借方在收到首段 `BidiRequestHeader` 后完成 Noise_X 公钥认证、通道与模型白名单校验、
//!   重放检查与每通道并发上限守卫，然后调用上层注册的 [`MeshBidiHook`]；
//! - 上下行数据块各自独立流式加密/解密，支持借用方 IDE 在收到服务端工具调用后继续沿原流上行回传工具结果。

use super::sealed::ProviderHost;
use crate::e2e::{
    self, BidiDownItem, BidiDownOpener, BidiRequestHeader, BidiResponseHeader, BidiUpItem,
    BidiUpOpener, BidiUpSealer, Identity, ReplayCache,
};
use crate::policy::ConcurrencyLimiter;
use crate::protocol::{StreamId, TunnelFrame};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::{info, warn};

const BIDI_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const BIDI_IDLE_TIMEOUT: Duration = Duration::from_secs(240);
const MAX_BIDI_WIRE_FRAME: usize = 4 * 1024 * 1024;

async fn read_wire_payload_timed<R: AsyncRead + Unpin>(
    reader: &mut R,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut scratch = [0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(scratch.len());
        let n = tokio::time::timeout(BIDI_IDLE_TIMEOUT, reader.read(&mut scratch[..want]))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "bidi wire read timeout")
            })??;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "bidi wire unexpected eof",
            ));
        }
        out.extend_from_slice(&scratch[..n]);
        remaining -= n;
    }
    Ok(out)
}

/// 出借方上层执行器返回的全双工上游响应句柄。
pub struct BidiUpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body_rx: mpsc::Receiver<Result<Bytes, String>>,
}

/// 出借方注册的全双工原生 RPC 执行钩子（例如 Cursor 原生 Connect-RPC 中继）。
pub type MeshBidiHook = Arc<
    dyn Fn(
            String,                // channel_id (e.g. "cursor")
            String,                // model (or "*")
            String,                // rpc path_and_query
            Vec<(String, String)>, // client headers (filtered)
            mpsc::Receiver<Bytes>, // streaming request body chunks
        ) -> BoxFuture<'static, Result<BidiUpstreamResponse, String>>
        + Send
        + Sync,
>;

/// 使用方调用 `MeshService::open_bidi_remote` 拿到的全双工明文句柄（底层全程 E2EE）。
pub struct ConsumerBidiStream {
    pub req_tx: mpsc::Sender<Bytes>,
    pub resp_rx: mpsc::Receiver<ConsumerBidiEvent>,
}

#[derive(Debug)]
pub enum ConsumerBidiEvent {
    ResponseHead {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Chunk(Bytes),
    Error {
        code: String,
        message: String,
    },
    Eof,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) struct BidiServeCtx {
    pub host: Arc<dyn ProviderHost>,
    pub limiter: Arc<ConcurrencyLimiter>,
    pub replay: Arc<Mutex<ReplayCache>>,
    pub hook: Option<MeshBidiHook>,
}

async fn send_sealed_stream(
    outbound: &mpsc::Sender<TunnelFrame>,
    stream_id: StreamId,
    data: Vec<u8>,
    fin: bool,
) -> Result<(), String> {
    const SLICE: usize = 192 * 1024;
    if data.is_empty() {
        return outbound
            .send(TunnelFrame::SealedStream {
                stream_id,
                data: Bytes::new(),
                fin,
            })
            .await
            .map_err(|_| "隧道已断开".to_string());
    }
    let bytes = Bytes::from(data);
    let mut off = 0;
    while off < bytes.len() {
        let end = (off + SLICE).min(bytes.len());
        let is_last = fin && end == bytes.len();
        outbound
            .send(TunnelFrame::SealedStream {
                stream_id,
                data: bytes.slice(off..end),
                fin: is_last,
            })
            .await
            .map_err(|_| "隧道已断开".to_string())?;
        off = end;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn refuse_bidi(
    identity: &Identity,
    consumer_pk: &[u8; 32],
    binding: &[u8; 32],
    rid: &str,
    outbound: &mpsc::Sender<TunnelFrame>,
    stream_id: StreamId,
    code: &str,
    message: String,
) {
    let hdr = BidiResponseHeader {
        v: e2e::PROTOCOL_V,
        rid: rid.to_string(),
        status: 502,
        headers: Vec::new(),
    };
    if let Ok((mut sealer, first)) = e2e::start_bidi_down(identity, consumer_pk, binding, &hdr) {
        if send_sealed_stream(outbound, stream_id, first, false)
            .await
            .is_ok()
        {
            if let Ok(err_rec) = sealer.seal_error(code, &message) {
                let _ = send_sealed_stream(outbound, stream_id, err_rec, true).await;
            }
        }
    }
}

/// 出借方处理一条持续到达的 `SealedStream` 全双工流。
pub(crate) async fn serve_bidi(
    ctx: BidiServeCtx,
    stream_id: StreamId,
    mut wire_rx: mpsc::Receiver<(Bytes, bool)>,
    outbound: mpsc::Sender<TunnelFrame>,
) {
    let identity = ctx.host.identity();
    let now = now_secs();
    let mut up_opener = BidiUpOpener::new(&identity, now);

    // 1. 先读到首帧握手并解出 BidiRequestHeader（可能同一个帧里还紧跟着首块 body 和 fin）。
    let mut opened_meta: Option<([u8; 32], BidiRequestHeader, [u8; 32])> = None;
    let mut initial_chunks: Vec<Vec<u8>> = Vec::new();
    let mut initial_eof = false;

    while opened_meta.is_none() {
        let (data, fin) = match tokio::time::timeout(BIDI_HANDSHAKE_TIMEOUT, wire_rx.recv()).await {
            Ok(Some(item)) => item,
            Ok(None) => return,
            Err(_) => {
                let _ = outbound
                    .send(TunnelFrame::Error {
                        stream_id,
                        code: "TIMEOUT".to_string(),
                        message: "全双工请求握手超时".to_string(),
                    })
                    .await;
                return;
            }
        };
        match up_opener.push(&data) {
            Ok(items) => {
                for item in items {
                    match item {
                        BidiUpItem::Header {
                            sender,
                            header,
                            binding,
                        } => {
                            opened_meta = Some((sender, header, binding));
                        }
                        BidiUpItem::Chunk(c) => initial_chunks.push(c),
                        BidiUpItem::Eof => initial_eof = true,
                    }
                }
            }
            Err(e) => {
                warn!(stream_id, "全双工密文流无法解开首包: {e}");
                let code = match e {
                    e2e::E2eError::ClockSkew => "CLOCK_SKEW",
                    _ => "BAD_REQUEST",
                };
                let _ = outbound
                    .send(TunnelFrame::Error {
                        stream_id,
                        code: code.to_string(),
                        message: e.to_string(),
                    })
                    .await;
                return;
            }
        }
        if fin && opened_meta.is_none() {
            let _ = outbound
                .send(TunnelFrame::Error {
                    stream_id,
                    code: "TRUNCATED".to_string(),
                    message: "全双工请求在握手完成前结束".to_string(),
                })
                .await;
            return;
        }
    }

    let (sender_pk, req_hdr, binding) = opened_meta.expect("meta checked");
    let sender_hex = e2e::to_hex(&sender_pk);
    let channel = req_hdr.channel.clone();
    let model = req_hdr.model.clone();

    // 2. 公钥授权与通道模型校验。
    if let Err((code, message)) = ctx
        .host
        .authorize(sender_hex, channel.clone(), model.clone())
        .await
    {
        info!(stream_id, %channel, "拒绝一个全双工外部请求: {code}");
        refuse_bidi(
            &identity,
            &sender_pk,
            &binding,
            &req_hdr.rid,
            &outbound,
            stream_id,
            &code,
            message,
        )
        .await;
        return;
    }

    // 3. 防重放。
    let fresh = ctx
        .replay
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .check_and_insert(&binding, now);
    if !fresh {
        refuse_bidi(
            &identity,
            &sender_pk,
            &binding,
            &req_hdr.rid,
            &outbound,
            stream_id,
            "REPLAY",
            "这个请求已经处理过了".to_string(),
        )
        .await;
        return;
    }

    // 4. 每通道并发门禁。
    let _guard = match ctx.limiter.try_acquire(&channel) {
        Ok(g) => g,
        Err(reason) => {
            refuse_bidi(
                &identity,
                &sender_pk,
                &binding,
                &req_hdr.rid,
                &outbound,
                stream_id,
                "CONCURRENCY_LIMIT",
                reason.to_string(),
            )
            .await;
            return;
        }
    };

    let Some(hook) = ctx.hook else {
        refuse_bidi(
            &identity,
            &sender_pk,
            &binding,
            &req_hdr.rid,
            &outbound,
            stream_id,
            "NOT_READY",
            "出借方的原生 RPC 中继尚未就绪".to_string(),
        )
        .await;
        return;
    };

    // 5. 启动后台解密上行流 → 喂给 body_tx；Drop 守卫确保任意退出或取消路径都终止该任务。
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let (body_tx, body_rx) = mpsc::channel::<Bytes>(128);
    let _pump_up = AbortOnDrop(tokio::spawn(async move {
        for c in initial_chunks {
            if !c.is_empty() && body_tx.send(Bytes::from(c)).await.is_err() {
                return;
            }
        }
        if initial_eof {
            return;
        }
        while let Ok(Some((data, fin))) =
            tokio::time::timeout(BIDI_IDLE_TIMEOUT, wire_rx.recv()).await
        {
            if !data.is_empty() {
                match up_opener.push(&data) {
                    Ok(items) => {
                        for item in items {
                            match item {
                                BidiUpItem::Chunk(c) => {
                                    if !c.is_empty() && body_tx.send(Bytes::from(c)).await.is_err()
                                    {
                                        return;
                                    }
                                }
                                BidiUpItem::Eof => return,
                                BidiUpItem::Header { .. } => return,
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
            if fin {
                break;
            }
        }
    }));

    // 6. 调用上层钩子（如向 Cursor 官方 api2 / api5 发起双向流），把响应头与流式分片加密发回。
    let upstream_res = hook(channel, model, req_hdr.path, req_hdr.headers, body_rx).await;
    let mut upstream = match upstream_res {
        Ok(u) => u,
        Err(err_msg) => {
            refuse_bidi(
                &identity,
                &sender_pk,
                &binding,
                &req_hdr.rid,
                &outbound,
                stream_id,
                "UPSTREAM_ERROR",
                err_msg,
            )
            .await;
            return;
        }
    };

    let resp_hdr = BidiResponseHeader {
        v: e2e::PROTOCOL_V,
        rid: req_hdr.rid,
        status: upstream.status,
        headers: upstream.headers,
    };
    let (mut down_sealer, first_down) =
        match e2e::start_bidi_down(&identity, &sender_pk, &binding, &resp_hdr) {
            Ok(pair) => pair,
            Err(_) => {
                return;
            }
        };
    if send_sealed_stream(&outbound, stream_id, first_down, false)
        .await
        .is_err()
    {
        return;
    }

    while let Some(item) = upstream.body_rx.recv().await {
        match item {
            Ok(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                let Ok(sealed) = down_sealer.seal_chunk(&bytes) else {
                    break;
                };
                if send_sealed_stream(&outbound, stream_id, sealed, false)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(err_msg) => {
                if let Ok(err_rec) = down_sealer.seal_error("STREAM_ERROR", &err_msg) {
                    let _ = send_sealed_stream(&outbound, stream_id, err_rec, true).await;
                }
                return;
            }
        }
    }

    if let Ok(eof_rec) = down_sealer.seal_eof() {
        let _ = send_sealed_stream(&outbound, stream_id, eof_rec, true).await;
    }
}

const WIRE_CHUNK: u8 = 0x01;
const WIRE_EOF: u8 = 0x02;
const WIRE_ERR: u8 = 0x03;

async fn write_wire<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&head).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    w.flush().await
}

/// 使用方驱动一条经 `Upgrade: nexus-rpc/2` 建立的全双工流。
pub(crate) fn drive_consumer_bidi<S>(
    upgraded: S,
    mut up_sealer: BidiUpSealer,
    first_up_record: Vec<u8>,
    down_opener: BidiDownOpener,
) -> ConsumerBidiStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (req_tx, mut req_rx) = mpsc::channel::<Bytes>(128);
    let (resp_tx, resp_rx) = mpsc::channel::<ConsumerBidiEvent>(128);

    tokio::spawn(async move {
        let (mut reader, mut writer) = tokio::io::split(upgraded);

        let up_task = async move {
            if write_wire(&mut writer, WIRE_CHUNK, &first_up_record)
                .await
                .is_err()
            {
                return;
            }
            while let Some(chunk) = req_rx.recv().await {
                if chunk.is_empty() {
                    continue;
                }
                let Ok(sealed) = up_sealer.seal_chunk(&chunk) else {
                    break;
                };
                if write_wire(&mut writer, WIRE_CHUNK, &sealed).await.is_err() {
                    return;
                }
            }
            if let Ok(eof_rec) = up_sealer.seal_eof() {
                let _ = write_wire(&mut writer, WIRE_CHUNK, &eof_rec).await;
            }
            let _ = write_wire(&mut writer, WIRE_EOF, &[]).await;
        };

        let down_task = async move {
            let mut opener = down_opener;
            let mut head = [0u8; 5];
            loop {
                match tokio::time::timeout(BIDI_IDLE_TIMEOUT, reader.read_exact(&mut head)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => {
                        if !opener.is_ended() {
                            let _ = resp_tx
                                .send(ConsumerBidiEvent::Error {
                                    code: "TRUNCATED".into(),
                                    message: "远端连接在响应完整结束前断开".into(),
                                })
                                .await;
                        }
                        break;
                    }
                    Err(_) => {
                        let _ = resp_tx
                            .send(ConsumerBidiEvent::Error {
                                code: "TIMEOUT".into(),
                                message: "等待远端响应超时".into(),
                            })
                            .await;
                        break;
                    }
                }
                let kind = head[0];
                let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
                if len > MAX_BIDI_WIRE_FRAME {
                    let _ = resp_tx
                        .send(ConsumerBidiEvent::Error {
                            code: "TOO_LARGE".into(),
                            message: "远端响应单帧超过安全上限".into(),
                        })
                        .await;
                    break;
                }
                let payload = if len > 0 {
                    match read_wire_payload_timed(&mut reader, len).await {
                        Ok(buf) => buf,
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                            let _ = resp_tx
                                .send(ConsumerBidiEvent::Error {
                                    code: "TIMEOUT".into(),
                                    message: "读取远端响应帧超时".into(),
                                })
                                .await;
                            break;
                        }
                        Err(_) => {
                            let _ = resp_tx
                                .send(ConsumerBidiEvent::Error {
                                    code: "TRUNCATED".into(),
                                    message: "读取远端响应帧中断".into(),
                                })
                                .await;
                            break;
                        }
                    }
                } else {
                    Vec::new()
                };
                match kind {
                    WIRE_CHUNK => match opener.push(&payload) {
                        Ok(items) => {
                            for item in items {
                                match item {
                                    BidiDownItem::Header(h) => {
                                        if resp_tx
                                            .send(ConsumerBidiEvent::ResponseHead {
                                                status: h.status,
                                                headers: h.headers,
                                            })
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    BidiDownItem::Chunk(c) => {
                                        if resp_tx
                                            .send(ConsumerBidiEvent::Chunk(Bytes::from(c)))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    BidiDownItem::Error { code, message } => {
                                        let _ = resp_tx
                                            .send(ConsumerBidiEvent::Error { code, message })
                                            .await;
                                        return;
                                    }
                                    BidiDownItem::Eof => {
                                        let _ = resp_tx.send(ConsumerBidiEvent::Eof).await;
                                        return;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            let _ = resp_tx
                                .send(ConsumerBidiEvent::Error {
                                    code: "E2E_FAILED".into(),
                                    message: format!("解密远端响应失败：{e}"),
                                })
                                .await;
                            return;
                        }
                    },
                    WIRE_EOF => {
                        if !opener.is_ended() {
                            let _ = resp_tx
                                .send(ConsumerBidiEvent::Error {
                                    code: "INCOMPLETE".into(),
                                    message: "远端响应缺少加密收尾标记".into(),
                                })
                                .await;
                        }
                        break;
                    }
                    WIRE_ERR => {
                        #[derive(serde::Deserialize)]
                        struct PlainErr {
                            code: String,
                            message: String,
                        }
                        let parsed: PlainErr =
                            serde_json::from_slice(&payload).unwrap_or(PlainErr {
                                code: "BROKER_ERROR".into(),
                                message: "协调服务器中止了连接".into(),
                            });
                        let _ = resp_tx
                            .send(ConsumerBidiEvent::Error {
                                code: parsed.code,
                                message: parsed.message,
                            })
                            .await;
                        break;
                    }
                    _ => break,
                }
            }
        };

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
    });

    ConsumerBidiStream { req_tx, resp_rx }
}
