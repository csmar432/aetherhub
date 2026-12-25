//! 供给方反向隧道长连接客户端 (Provider Tunnel Client)。
//!
//! 出借方主动连到 Broker，把自己「挂」在那里；使用方的请求以密文形式从这条隧道进来，
//! 在 [`super::sealed`] 里解密、鉴权、执行，回复同样以密文形式送回。

use super::bidi::{self, BidiServeCtx, MeshBidiHook};
use super::sealed::{self, PairConfirmRequest, ProviderHost, ServeCtx};
use crate::e2e::{self, ReplayCache};
use crate::policy::ConcurrencyLimiter;
use crate::protocol::{read_frame, StreamId, TunnelFrame};
use futures_util::future::BoxFuture;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::{debug, error, info, warn};

pub type MeshInvokeHook = Arc<
    dyn Fn(
            String,                    // channel_id
            String,                    // model
            String,                    // payload_json
            mpsc::Sender<TunnelFrame>, // frame_tx
            StreamId,
        ) -> BoxFuture<'static, Result<(), String>>
        + Send
        + Sync,
>;

/// 同时在途（含还在接收中）的密文请求上限。再多就是被刷。
pub const MAX_INBOUND_STREAMS: usize = 128;
/// 单个密文请求的接收上限：请求体上限再加记录开销。
const MAX_INBOUND_BYTES: usize = e2e::MAX_BODY + 4 * 1024 * 1024;
/// 等 Broker 确认配对码登记的最长时间。
const REGISTER_TIMEOUT: Duration = Duration::from_secs(8);
/// 隧道上这么久没收到 Broker 的任何帧，就判定链路已死、结束会话让上层重连。
///
/// Broker 对每个 Ping 都回 Pong，客户端每 15 秒发一次，所以健康的链路至少每 15 秒有一帧。
/// 链路常常不是「断」而是「悄悄没了」（代理换了出口、路由器丢了连接状态）：这时往 socket 里写照样成功，
/// 要等操作系统几分钟甚至二十几分钟才报错。期间界面一直显示「已连接」，Broker 却早在 45 秒后把这个节点
/// 当离线了，别人就调不到它。所以客户端也要自己判。
const LINK_IDLE: Duration = Duration::from_secs(60);
/// 休眠唤醒检测采样周期：每 5 秒检查一次系统墙钟（`SystemTime::now()`）。
const WAKE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 墙钟跳变阈值：5 秒采样间隔内系统时间前进超过 30 秒，判定设备刚从睡眠/合盖唤醒。
const WAKE_JUMP_THRESHOLD: Duration = Duration::from_secs(30);
/// 唤醒后立刻发 Ping 探测死 NAT 连接的短超时（3 秒无回音立即重连，无需苦等 60 秒）。
const WAKE_PING_TIMEOUT: Duration = Duration::from_secs(3);

/// 为重连指数退避增加 ±25% 随机抖动，消除 Broker 重启时的重连惊群效应。
pub fn jittered_backoff(base_secs: u64) -> Duration {
    use ring::rand::{SecureRandom, SystemRandom};
    let base_ms = base_secs.saturating_mul(1000);
    if base_ms == 0 {
        return Duration::ZERO;
    }
    let quarter = base_ms / 4;
    if quarter == 0 {
        return Duration::from_millis(base_ms);
    }
    let mut rnd = [0u8; 8];
    let offset = if SystemRandom::new().fill(&mut rnd).is_ok() {
        u64::from_le_bytes(rnd) % (quarter * 2 + 1)
    } else {
        quarter
    };
    Duration::from_millis(base_ms - quarter + offset)
}

pub(crate) fn wall_clock_jumped(
    prev: std::time::SystemTime,
    curr: std::time::SystemTime,
    threshold: Duration,
) -> bool {
    curr.duration_since(prev).is_ok_and(|d| d > threshold)
}

const INBOUND_TTL: Duration = Duration::from_secs(60);
type PendingRegister = Arc<Mutex<HashMap<String, oneshot::Sender<Result<(), String>>>>>;
type Inbound = Arc<Mutex<HashMap<StreamId, (Vec<u8>, std::time::Instant)>>>;
type BidiInbound = Arc<Mutex<HashMap<StreamId, mpsc::Sender<(bytes::Bytes, bool)>>>>;
type Tasks = Arc<Mutex<HashMap<StreamId, tokio::task::AbortHandle>>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // 持锁期间没有会 panic 的代码；万一中毒也照用。
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// 一次隧道会话里，帧处理要用到的共享状态。
struct SessionCtx {
    host: Arc<dyn ProviderHost>,
    limiter: Arc<ConcurrencyLimiter>,
    replay: Arc<Mutex<ReplayCache>>,
    invoke_hook: Arc<std::sync::RwLock<Option<MeshInvokeHook>>>,
    bidi_hook: Arc<std::sync::RwLock<Option<MeshBidiHook>>>,
    registered: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    pending_register: PendingRegister,
    inbound: Inbound,
    bidi_inbound: BidiInbound,
    tasks: Tasks,
}

pub struct TunnelClient {
    host: Arc<dyn ProviderHost>,
    limiter: Arc<ConcurrencyLimiter>,
    replay: Arc<Mutex<ReplayCache>>,
    session_outbound: Arc<RwLock<Option<mpsc::Sender<TunnelFrame>>>>,
    invoke_hook: Arc<std::sync::RwLock<Option<MeshInvokeHook>>>,
    bidi_hook: Arc<std::sync::RwLock<Option<MeshBidiHook>>>,
    /// 握手被 Broker 接受之后为 `true`。界面上的「已连接」就是它，不是「打算连」。
    registered: Arc<AtomicBool>,
    /// 当前这条隧道是不是走 TLS。
    secure: Arc<AtomicBool>,
    /// 最近一次连不上 / 被拒绝的原因，界面上展示。
    last_error: Arc<Mutex<Option<String>>>,
    pending_register: PendingRegister,
    is_running: Arc<AtomicBool>,
    /// 链路静默多久判死（毫秒）。默认 [`LINK_IDLE`]，测试里调小。
    link_idle_ms: Arc<AtomicU64>,
    /// 墙钟休眠唤醒采样间隔（毫秒）。默认 [`WAKE_CHECK_INTERVAL`]。
    wake_check_ms: Arc<AtomicU64>,
    /// 唤醒后 Ping 探测超时（毫秒）。默认 [`WAKE_PING_TIMEOUT`]。
    wake_ping_timeout_ms: Arc<AtomicU64>,
    /// 测试用模拟墙钟向前跳变偏移（秒）。线上恒为 0。
    simulated_wall_jump_secs: Arc<AtomicU64>,
}

impl TunnelClient {
    pub fn new(limiter: Arc<ConcurrencyLimiter>, host: Arc<dyn ProviderHost>) -> Self {
        Self {
            host,
            limiter,
            replay: Arc::new(Mutex::new(ReplayCache::new())),
            session_outbound: Arc::new(RwLock::new(None)),
            invoke_hook: Arc::new(std::sync::RwLock::new(None)),
            bidi_hook: Arc::new(std::sync::RwLock::new(None)),
            registered: Arc::new(AtomicBool::new(false)),
            secure: Arc::new(AtomicBool::new(false)),
            last_error: Arc::new(Mutex::new(None)),
            pending_register: Arc::new(Mutex::new(HashMap::new())),
            is_running: Arc::new(AtomicBool::new(false)),
            link_idle_ms: Arc::new(AtomicU64::new(LINK_IDLE.as_millis() as u64)),
            wake_check_ms: Arc::new(AtomicU64::new(WAKE_CHECK_INTERVAL.as_millis() as u64)),
            wake_ping_timeout_ms: Arc::new(AtomicU64::new(WAKE_PING_TIMEOUT.as_millis() as u64)),
            simulated_wall_jump_secs: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 调整链路静默多久判死。只给测试用：线上就是 [`LINK_IDLE`]。
    #[doc(hidden)]
    pub fn set_link_idle(&self, idle: Duration) {
        self.link_idle_ms
            .store(idle.as_millis().max(1) as u64, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn configure_wake_detector(&self, check_interval: Duration, ping_timeout: Duration) {
        self.wake_check_ms
            .store(check_interval.as_millis().max(1) as u64, Ordering::Relaxed);
        self.wake_ping_timeout_ms
            .store(ping_timeout.as_millis().max(1) as u64, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn simulate_sleep_jump(&self, secs: u64) {
        self.simulated_wall_jump_secs
            .fetch_add(secs, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.is_running.store(false, Ordering::Relaxed);
    }

    /// 彻底复位运行态标记（供共享开关关闭并中止后台任务后调用，防止残留 registered=true）。
    pub fn reset(&self) {
        self.is_running.store(false, Ordering::SeqCst);
        self.registered.store(false, Ordering::SeqCst);
        *lock(&self.last_error) = None;
    }

    /// 隧道此刻是否已经握手成功。
    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::Relaxed)
    }

    pub fn set_secure(&self, secure: bool) {
        self.secure.store(secure, Ordering::Relaxed);
    }

    pub fn is_secure(&self) -> bool {
        self.secure.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    pub fn set_last_error(&self, err: Option<String>) {
        *lock(&self.last_error) = err;
    }

    pub fn set_invoke_hook(&self, hook: Option<MeshInvokeHook>) {
        if let Ok(mut guard) = self.invoke_hook.write() {
            *guard = hook;
        }
    }

    pub fn get_invoke_hook(&self) -> Option<MeshInvokeHook> {
        self.invoke_hook.read().ok().and_then(|g| g.clone())
    }

    pub fn set_bidi_hook(&self, hook: Option<MeshBidiHook>) {
        if let Ok(mut guard) = self.bidi_hook.write() {
            *guard = hook;
        }
    }

    pub fn get_bidi_hook(&self) -> Option<MeshBidiHook> {
        self.bidi_hook.read().ok().and_then(|g| g.clone())
    }

    pub async fn send_frame(&self, frame: TunnelFrame) -> Result<(), String> {
        let guard = self.session_outbound.read().await;
        if let Some(ref tx) = *guard {
            tx.send(frame).await.map_err(|e| format!("发送帧失败: {e}"))
        } else {
            Err("隧道会话未连接".to_string())
        }
    }

    /// 经隧道向 Broker 登记一个配对码，等它确认。
    pub async fn register_pairing(&self, frame: TunnelFrame) -> Result<(), String> {
        let TunnelFrame::PairRegister { lookup_id, .. } = &frame else {
            return Err("内部错误：不是配对登记帧".to_string());
        };
        let lookup_id = lookup_id.clone();
        let (tx, rx) = oneshot::channel();
        lock(&self.pending_register).insert(lookup_id.clone(), tx);
        if let Err(e) = self.send_frame(frame).await {
            lock(&self.pending_register).remove(&lookup_id);
            return Err(e);
        }
        let res = tokio::time::timeout(REGISTER_TIMEOUT, rx).await;
        lock(&self.pending_register).remove(&lookup_id);
        match res {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("隧道在等待确认时断开了".to_string()),
            Err(_) => Err("协调服务器没有回应配对码登记".to_string()),
        }
    }

    /// 在给定的已建立双向流上处理隧道数据帧。
    /// （可以是真实的 TCP/TLS 连接、或测试用 DuplexStream）。
    pub async fn run_session<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.run_session_with_handshake(stream, None).await;
    }

    /// 附带初始握手帧启动会话。
    pub async fn run_session_with_handshake<S>(
        &self,
        stream: S,
        initial_handshake: Option<TunnelFrame>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.is_running.store(true, Ordering::Relaxed);
        info!("Provider 反向隧道会话已启动");

        let (mut reader, mut writer) = tokio::io::split(stream);

        // 出站帧队列
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<TunnelFrame>(1024);
        {
            let mut guard = self.session_outbound.write().await;
            *guard = Some(outbound_tx.clone());
        }

        // 若有首帧握手需求，优先送入队列
        if let Some(hs) = initial_handshake {
            let _ = outbound_tx.send(hs).await;
        }

        // 写任务
        let writer_task = async move {
            while let Some(frame) = outbound_rx.recv().await {
                match frame.encode() {
                    Ok(bytes) => {
                        if let Err(e) = writer.write_all(&bytes).await {
                            debug!("向隧道写入数据帧失败: {e}");
                            break;
                        }
                    }
                    Err(e) => {
                        error!("编码帧失败: {e}");
                    }
                }
            }
        };

        // 读任务与帧调度
        let ctx = SessionCtx {
            host: Arc::clone(&self.host),
            limiter: Arc::clone(&self.limiter),
            replay: Arc::clone(&self.replay),
            invoke_hook: Arc::clone(&self.invoke_hook),
            bidi_hook: Arc::clone(&self.bidi_hook),
            registered: Arc::clone(&self.registered),
            last_error: Arc::clone(&self.last_error),
            pending_register: Arc::clone(&self.pending_register),
            inbound: Arc::new(Mutex::new(HashMap::new())),
            bidi_inbound: Arc::new(Mutex::new(HashMap::new())),
            tasks: Arc::new(Mutex::new(HashMap::new())),
        };
        let inbound = Arc::clone(&ctx.inbound);
        let bidi_inbound = Arc::clone(&ctx.bidi_inbound);
        let tasks = Arc::clone(&ctx.tasks);
        let is_running = Arc::clone(&self.is_running);
        let outbound_tx_clone = outbound_tx.clone();
        let link_idle = Duration::from_millis(self.link_idle_ms.load(Ordering::Relaxed));
        let inbound_seq = Arc::new(AtomicU64::new(0));
        let inbound_notify = Arc::new(tokio::sync::Notify::new());

        let reader_seq = Arc::clone(&inbound_seq);
        let reader_notify = Arc::clone(&inbound_notify);
        let reader_running = Arc::clone(&is_running);
        let last_error_wake = Arc::clone(&ctx.last_error);
        let reader_task = async move {
            let mut read_buf = bytes::BytesMut::with_capacity(16 * 1024);
            while reader_running.load(Ordering::Relaxed) {
                // read_frame 只在 read_buf 里攒字节、整帧到齐才返回，超时丢掉这次等待不会丢数据。
                match tokio::time::timeout(link_idle, read_frame(&mut reader, &mut read_buf)).await
                {
                    Ok(Ok(Some(frame))) => {
                        reader_seq.fetch_add(1, Ordering::Release);
                        reader_notify.notify_waiters();
                        Self::handle_incoming_frame(frame, &ctx, &outbound_tx_clone).await
                    }
                    Ok(Ok(None)) => {
                        info!("反向隧道远端已关闭连接");
                        break;
                    }
                    Ok(Err(e)) => {
                        warn!("反向隧道读取错误: {e}");
                        break;
                    }
                    Err(_) => {
                        let secs = link_idle.as_secs().max(1);
                        warn!("反向隧道 {secs} 秒没有收到 Broker 的任何帧，判定链路已死，结束会话以便重连");
                        *lock(&ctx.last_error) = Some(format!(
                            "与协调服务器的连接悄悄中断了（{secs} 秒没有收到任何回应），正在重连"
                        ));
                        break;
                    }
                }
            }
        };

        // 笔记本合盖休眠/唤醒墙钟跳变检测：每 5 秒采样一次 SystemTime::now()，
        // 若发现墙钟前进超过 30 秒（单调时钟在系统睡眠时暂停，而墙钟记录真实流逝时间），
        // 立刻发送探测 Ping 并在 3 秒短超时内等待回音，死连接瞬间重连而不必干等 60 秒。
        let wake_check = Duration::from_millis(self.wake_check_ms.load(Ordering::Relaxed));
        let wake_ping_timeout =
            Duration::from_millis(self.wake_ping_timeout_ms.load(Ordering::Relaxed));
        let sim_jump = Arc::clone(&self.simulated_wall_jump_secs);
        let wake_outbound = outbound_tx.clone();
        let wake_watchdog = async move {
            let sample_wall = || {
                std::time::SystemTime::now() + Duration::from_secs(sim_jump.load(Ordering::SeqCst))
            };
            let mut last_wall = sample_wall();
            while is_running.load(Ordering::Relaxed) {
                tokio::time::sleep(wake_check).await;
                if !is_running.load(Ordering::Relaxed) {
                    break;
                }
                let now_wall = sample_wall();
                let jumped = wall_clock_jumped(last_wall, now_wall, WAKE_JUMP_THRESHOLD);
                last_wall = now_wall;
                if !jumped {
                    continue;
                }

                let seq_before = inbound_seq.load(Ordering::Acquire);
                let notified = inbound_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let ts = now_wall
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                info!("检测到系统墙钟跳变 > 30s（设备休眠唤醒），立即发起 3s 快速心跳探测");
                if wake_outbound
                    .send(TunnelFrame::Ping { timestamp: ts })
                    .await
                    .is_err()
                {
                    break;
                }
                if inbound_seq.load(Ordering::Acquire) == seq_before
                    && tokio::time::timeout(wake_ping_timeout, &mut notified)
                        .await
                        .is_err()
                    && inbound_seq.load(Ordering::Acquire) == seq_before
                {
                    warn!(
                        "设备休眠唤醒后 {:?} 内未收到协调服务器心跳回应，判定旧 NAT 连接已失效，立即重连",
                        wake_ping_timeout
                    );
                    *lock(&last_error_wake) =
                        Some("检测到设备从休眠唤醒且旧连接已失效，正在立即重新连接".to_string());
                    break;
                }
            }
        };

        tokio::select! {
            _ = writer_task => {},
            _ = reader_task => {},
            _ = wake_watchdog => {},
        }

        self.is_running.store(false, Ordering::Relaxed);
        // 会话结束：握手状态随连接一起作废，界面不能再显示「已连接」。
        self.registered.store(false, Ordering::Relaxed);
        {
            let mut guard = self.session_outbound.write().await;
            *guard = None;
        }
        // 没人收得到回复了：中止所有正在执行的外部请求，别继续烧上游额度。
        for (_, h) in lock(&tasks).drain() {
            h.abort();
        }
        lock(&inbound).clear();
        lock(&bidi_inbound).clear();
        // 还在等登记确认的调用方立刻得到“隧道断开”，而不是干等到超时。
        lock(&self.pending_register).clear();
        info!("Provider 反向隧道会话已结束");
    }

    async fn handle_incoming_frame(
        frame: TunnelFrame,
        ctx: &SessionCtx,
        outbound_tx: &mpsc::Sender<TunnelFrame>,
    ) {
        match frame {
            TunnelFrame::HandshakeChallenge { nonce, broker_key } => {
                // Broker 要我证明自己真的持有这把私钥。
                let identity = ctx.host.identity();
                match e2e::pop_prove(&identity, &broker_key, &nonce) {
                    Ok(proof) => {
                        let _ = outbound_tx
                            .send(TunnelFrame::HandshakeProof {
                                proof: e2e::to_hex(&proof),
                            })
                            .await;
                    }
                    Err(e) => warn!("无法回答 Broker 的持有证明: {e}"),
                }
            }

            TunnelFrame::HandshakeAck {
                success,
                node_id,
                error,
            } => {
                if success {
                    info!(%node_id, "出借隧道握手成功");
                    *lock(&ctx.last_error) = None;
                    ctx.registered.store(true, Ordering::Relaxed);
                } else {
                    warn!(%node_id, ?error, "出借隧道握手被 Broker 拒绝");
                    *lock(&ctx.last_error) =
                        Some(error.unwrap_or_else(|| "协调服务器拒绝了这次连接".to_string()));
                    ctx.registered.store(false, Ordering::Relaxed);
                }
            }

            TunnelFrame::PairRegisterAck {
                lookup_id,
                ok,
                error,
            } => {
                if let Some(tx) = lock(&ctx.pending_register).remove(&lookup_id) {
                    let _ = tx.send(if ok {
                        Ok(())
                    } else {
                        Err(error.unwrap_or_else(|| "协调服务器拒绝了这个配对码".to_string()))
                    });
                }
            }

            TunnelFrame::PairConfirm {
                req_id,
                lookup_id,
                consumer_pubkey,
                consumer_name,
                confirm_mac,
            } => {
                let host = Arc::clone(&ctx.host);
                let out = outbound_tx.clone();
                tokio::spawn(async move {
                    let reply = host
                        .confirm_pairing(PairConfirmRequest {
                            lookup_id,
                            consumer_pubkey,
                            consumer_name,
                            confirm_mac,
                        })
                        .await;
                    let ack = match reply {
                        Ok(ack_mac) => TunnelFrame::PairConfirmAck {
                            req_id,
                            ok: true,
                            error: None,
                            ack_mac: Some(ack_mac),
                        },
                        Err(error) => TunnelFrame::PairConfirmAck {
                            req_id,
                            ok: false,
                            error: Some(error),
                            ack_mac: None,
                        },
                    };
                    let _ = out.send(ack).await;
                });
            }

            TunnelFrame::Sealed {
                stream_id,
                data,
                fin,
            } => {
                // 攒够一整份密文请求再处理：记录之间有顺序和完整性要求。
                // 持锁的部分单独放进同步块，保证锁不会跨 await。
                enum Collected {
                    Partial,
                    Complete(Vec<u8>),
                    Busy,
                    TooLarge,
                }
                let collected = {
                    let mut inbound = lock(&ctx.inbound);
                    let now = std::time::Instant::now();
                    inbound.retain(|_, (_, updated)| now.duration_since(*updated) <= INBOUND_TTL);
                    if !inbound.contains_key(&stream_id) && inbound.len() >= MAX_INBOUND_STREAMS {
                        Collected::Busy
                    } else {
                        let (buf, updated) = inbound
                            .entry(stream_id)
                            .or_insert_with(|| (Vec::new(), now));
                        *updated = now;
                        if buf.len() + data.len() > MAX_INBOUND_BYTES {
                            inbound.remove(&stream_id);
                            Collected::TooLarge
                        } else {
                            buf.extend_from_slice(&data);
                            if fin {
                                let finished = inbound
                                    .remove(&stream_id)
                                    .map(|(b, _)| b)
                                    .unwrap_or_default();
                                Collected::Complete(finished)
                            } else {
                                Collected::Partial
                            }
                        }
                    }
                };
                let bytes = match collected {
                    Collected::Partial => return,
                    Collected::Complete(b) => b,
                    Collected::Busy => {
                        warn!(stream_id, "同时在途的密文请求过多，拒绝新的一路");
                        let _ = outbound_tx
                            .send(TunnelFrame::Error {
                                stream_id,
                                code: "BUSY".to_string(),
                                message: "出借方正忙，请稍后再试".to_string(),
                            })
                            .await;
                        return;
                    }
                    Collected::TooLarge => {
                        let _ = outbound_tx
                            .send(TunnelFrame::Error {
                                stream_id,
                                code: "TOO_LARGE".to_string(),
                                message: "请求体超过上限".to_string(),
                            })
                            .await;
                        return;
                    }
                };

                let at_capacity = {
                    let mut t = lock(&ctx.tasks);
                    t.retain(|_, h| !h.is_finished());
                    !t.contains_key(&stream_id) && t.len() >= MAX_INBOUND_STREAMS
                };
                if at_capacity {
                    warn!(stream_id, "同时执行的密文任务已达上限，拒绝新的一路");
                    let _ = outbound_tx
                        .send(TunnelFrame::Error {
                            stream_id,
                            code: "BUSY".to_string(),
                            message: "出借方正忙，请稍后再试".to_string(),
                        })
                        .await;
                    return;
                }

                let serve_ctx = ServeCtx {
                    host: Arc::clone(&ctx.host),
                    limiter: Arc::clone(&ctx.limiter),
                    replay: Arc::clone(&ctx.replay),
                    hook: ctx.invoke_hook.read().ok().and_then(|g| g.clone()),
                };
                let out = outbound_tx.clone();
                let tasks = Arc::clone(&ctx.tasks);
                let handle = tokio::spawn(async move {
                    sealed::serve(serve_ctx, stream_id, bytes, out).await;
                });
                let mut t = lock(&tasks);
                t.retain(|_, h| !h.is_finished());
                if let Some(prev) = t.insert(stream_id, handle.abort_handle()) {
                    prev.abort();
                }
            }

            TunnelFrame::SealedStream {
                stream_id,
                data,
                fin,
            } => {
                // 全双工流式密文：第一帧到达即启动 serve_bidi，后续帧送进它的通道。
                let tx = {
                    let mut map = lock(&ctx.bidi_inbound);
                    if let Some(existing) = map.get(&stream_id).cloned() {
                        if fin {
                            map.remove(&stream_id);
                        }
                        Some(existing)
                    } else {
                        let mut t = lock(&ctx.tasks);
                        t.retain(|_, h| !h.is_finished());
                        if map.len() >= MAX_INBOUND_STREAMS
                            || (!t.contains_key(&stream_id) && t.len() >= MAX_INBOUND_STREAMS)
                        {
                            None
                        } else {
                            let (tx, rx) = mpsc::channel::<(bytes::Bytes, bool)>(128);
                            if !fin {
                                map.insert(stream_id, tx.clone());
                            }
                            let bidi_ctx = BidiServeCtx {
                                host: Arc::clone(&ctx.host),
                                limiter: Arc::clone(&ctx.limiter),
                                replay: Arc::clone(&ctx.replay),
                                hook: ctx.bidi_hook.read().ok().and_then(|g| g.clone()),
                            };
                            let out = outbound_tx.clone();
                            let bidi_map = Arc::clone(&ctx.bidi_inbound);
                            let handle = tokio::spawn(async move {
                                bidi::serve_bidi(bidi_ctx, stream_id, rx, out).await;
                                lock(&bidi_map).remove(&stream_id);
                            });
                            if let Some(prev) = t.insert(stream_id, handle.abort_handle()) {
                                prev.abort();
                            }
                            Some(tx)
                        }
                    }
                };
                let Some(tx) = tx else {
                    let _ = outbound_tx
                        .send(TunnelFrame::Error {
                            stream_id,
                            code: "BUSY".to_string(),
                            message: "出借方正忙，请稍后再试".to_string(),
                        })
                        .await;
                    return;
                };
                if tx.send((data, fin)).await.is_err() {
                    lock(&ctx.bidi_inbound).remove(&stream_id);
                }
            }

            TunnelFrame::Close { stream_id, .. } => {
                // 使用方走了：停掉这一路，别继续烧上游额度。
                lock(&ctx.inbound).remove(&stream_id);
                lock(&ctx.bidi_inbound).remove(&stream_id);
                if let Some(h) = lock(&ctx.tasks).remove(&stream_id) {
                    h.abort();
                }
            }

            TunnelFrame::Ping { timestamp } => {
                let _ = outbound_tx.send(TunnelFrame::Pong { timestamp }).await;
            }

            TunnelFrame::Pong { timestamp } => {
                debug!(timestamp, "收到对端 Pong 心跳回执");
            }

            // 明文的调用 / 出站请求一律不执行：Broker 不是可信方，它没有资格替任何人调用
            // 出借方的通道。真正的请求只会以 `Sealed` 到达，并经过公钥鉴权。
            TunnelFrame::Invoke { stream_id, .. } | TunnelFrame::Connect { stream_id, .. } => {
                warn!(
                    stream_id,
                    "拒绝了 Broker 发来的明文调用（只接受端到端加密的请求）"
                );
            }

            TunnelFrame::Handshake { .. }
            | TunnelFrame::HandshakeProof { .. }
            | TunnelFrame::PairRegister { .. }
            | TunnelFrame::PairConfirmAck { .. }
            | TunnelFrame::Connected { .. }
            | TunnelFrame::Data { .. }
            | TunnelFrame::Delta { .. }
            | TunnelFrame::Finish { .. }
            | TunnelFrame::Error { .. }
            | TunnelFrame::Unknown => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::e2e::{
        seal_request, Identity, PopChallenge, RequestHeader, ResponseItem, ResponseOpener,
    };
    use std::collections::HashSet;
    use tokio::io::DuplexStream;

    const NOW_SKEW_OK: i64 = 0; // 请求头里的时间戳取当前时间

    /// 测试用的出借方本机：授权名单与确认结果由测试控制。
    struct TestHost {
        identity: Arc<Identity>,
        allowed: Mutex<HashSet<String>>,
        /// 只放行这些通道（空 = 不限）。
        channels: Mutex<HashSet<String>>,
        confirm: Mutex<Result<String, String>>,
        confirmed: Mutex<Vec<String>>,
    }

    impl TestHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                identity: Arc::new(Identity::generate().unwrap()),
                allowed: Mutex::new(HashSet::new()),
                channels: Mutex::new(HashSet::new()),
                confirm: Mutex::new(Ok("ack-mac".to_string())),
                confirmed: Mutex::new(Vec::new()),
            })
        }
        fn allow(&self, consumer: &Identity) {
            lock(&self.allowed).insert(consumer.public_hex());
        }
    }

    impl ProviderHost for TestHost {
        fn identity(&self) -> Arc<Identity> {
            Arc::clone(&self.identity)
        }
        fn authorize(
            &self,
            sender_pubkey: String,
            channel: String,
            _model: String,
        ) -> BoxFuture<'static, Result<(), (String, String)>> {
            let known = lock(&self.allowed).contains(&sender_pubkey);
            let ch_ok = {
                let c = lock(&self.channels);
                c.is_empty() || c.contains(&channel)
            };
            Box::pin(async move {
                if !known {
                    Err(("UNAUTHORIZED".into(), "这台设备没有被授权".into()))
                } else if !ch_ok {
                    Err(("CHANNEL_DENIED".into(), format!("通道 {channel} 未开放")))
                } else {
                    Ok(())
                }
            })
        }
        fn confirm_pairing(
            &self,
            req: PairConfirmRequest,
        ) -> BoxFuture<'static, Result<String, String>> {
            lock(&self.confirmed).push(req.consumer_pubkey);
            let r = lock(&self.confirm).clone();
            Box::pin(async move { r })
        }
    }

    fn client(limit: usize, host: &Arc<TestHost>) -> Arc<TunnelClient> {
        Arc::new(TunnelClient::new(
            Arc::new(ConcurrencyLimiter::new(limit)),
            Arc::clone(host) as Arc<dyn ProviderHost>,
        ))
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + NOW_SKEW_OK
    }

    /// 把 `server` 当成 Broker 一端：读客户端发来的帧。
    async fn next_frame(
        server: &mut (impl AsyncRead + Unpin),
        buf: &mut bytes::BytesMut,
    ) -> TunnelFrame {
        tokio::time::timeout(Duration::from_secs(5), read_frame(server, buf))
            .await
            .expect("等帧超时")
            .unwrap()
            .expect("对端提前关闭")
    }

    async fn send(server: &mut DuplexStream, f: &TunnelFrame) {
        server.write_all(&f.encode().unwrap()).await.unwrap();
    }

    /// 一个已发出的密文请求：回复要用它的 stream_id 认领，用它的握手哈希解密。
    #[derive(Clone, Copy)]
    struct Req {
        stream_id: StreamId,
        binding: [u8; 32],
    }

    struct Rig {
        host: Arc<TestHost>,
        client: Arc<TunnelClient>,
        server: DuplexStream,
        buf: bytes::BytesMut,
        session: tokio::task::JoinHandle<()>,
        /// 先到的、属于别的请求的帧。多路并发时回复会交错到达。
        stash: Vec<TunnelFrame>,
    }

    impl Rig {
        fn new(limit: usize) -> Self {
            let host = TestHost::new();
            let c = client(limit, &host);
            let (client_end, server) = tokio::io::duplex(1 << 20);
            let c2 = Arc::clone(&c);
            let session = tokio::spawn(async move { c2.run_session(client_end).await });
            Self {
                host,
                client: c,
                server,
                buf: bytes::BytesMut::new(),
                session,
                stash: Vec::new(),
            }
        }

        async fn finish(self) {
            drop(self.server);
            let _ = tokio::time::timeout(Duration::from_secs(3), self.session).await;
        }

        /// 以 `consumer` 的身份发一份密文请求，返回 (stream_id, 响应握手绑定)。
        async fn request(
            &mut self,
            consumer: &Identity,
            stream_id: StreamId,
            channel: &str,
            model: &str,
        ) -> Req {
            let sealed = seal_request(
                consumer,
                &self.host.identity.public(),
                &RequestHeader::new(channel, model, now()).unwrap(),
                br#"{"messages":[]}"#,
            )
            .unwrap();
            self.send_sealed(stream_id, sealed.bytes.clone()).await;
            Req {
                stream_id,
                binding: sealed.binding,
            }
        }

        async fn send_sealed(&mut self, stream_id: StreamId, bytes: Vec<u8>) {
            send(
                &mut self.server,
                &TunnelFrame::Sealed {
                    stream_id,
                    data: bytes::Bytes::from(bytes),
                    fin: true,
                },
            )
            .await;
        }

        /// 收完 `req` 这一路回复，用使用方的身份解密，返回其中的事件。
        async fn read_reply(
            &mut self,
            consumer: &Identity,
            req: Req,
        ) -> Result<Vec<TunnelFrame>, String> {
            fn stream_of(f: &TunnelFrame) -> Option<StreamId> {
                match f {
                    TunnelFrame::Sealed { stream_id, .. }
                    | TunnelFrame::Error { stream_id, .. } => Some(*stream_id),
                    _ => None,
                }
            }
            let mut opener =
                ResponseOpener::new(consumer, self.host.identity.public(), req.binding);
            let mut events = Vec::new();
            loop {
                let frame = match self
                    .stash
                    .iter()
                    .position(|f| stream_of(f) == Some(req.stream_id))
                {
                    Some(i) => self.stash.remove(i),
                    None => {
                        let f = next_frame(&mut self.server, &mut self.buf).await;
                        if matches!(f, TunnelFrame::Pong { .. }) {
                            continue;
                        }
                        if stream_of(&f) != Some(req.stream_id) {
                            self.stash.push(f);
                            continue;
                        }
                        f
                    }
                };
                match frame {
                    TunnelFrame::Sealed { data, fin, .. } => {
                        for item in opener.push(&data).map_err(|e| e.to_string())? {
                            if let ResponseItem::Event(json) = item {
                                events.push(serde_json::from_slice(&json).unwrap());
                            }
                        }
                        if fin {
                            assert!(opener.is_ended(), "收尾必须带结束标记");
                            return Ok(events);
                        }
                    }
                    TunnelFrame::Error { code, message, .. } => {
                        return Err(format!("{code}: {message}"))
                    }
                    other => panic!("意外的帧 {other:?}"),
                }
            }
        }
    }

    fn echo_hook() -> MeshInvokeHook {
        Arc::new(move |_ch, model, _payload, tx, stream_id| {
            Box::pin(async move {
                let _ = tx
                    .send(TunnelFrame::Delta {
                        stream_id,
                        text: format!("来自 {model}"),
                        is_thinking: false,
                    })
                    .await;
                let _ = tx
                    .send(TunnelFrame::Finish {
                        stream_id,
                        total_tokens: Some(3),
                        finish_reason: Some("stop".into()),
                        tool_calls: None,
                        thinking_signature: None,
                    })
                    .await;
                Ok(())
            })
        })
    }

    #[tokio::test]
    async fn handshake_ack_marks_the_tunnel_registered_and_a_disconnect_clears_it() {
        let mut rig = Rig::new(2);
        assert!(!rig.client.is_registered());
        send(
            &mut rig.server,
            &TunnelFrame::HandshakeAck {
                success: true,
                node_id: "node_a".into(),
                error: None,
            },
        )
        .await;
        for _ in 0..200 {
            if rig.client.is_registered() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(rig.client.is_registered());
        assert!(rig.client.last_error().is_none());
        let client = Arc::clone(&rig.client);
        rig.finish().await;
        assert!(!client.is_registered(), "断线后不能再显示已连接");
    }

    #[tokio::test]
    async fn a_link_that_goes_silent_is_declared_dead_instead_of_showing_connected_forever() {
        let host = TestHost::new();
        let c = client(2, &host);
        c.set_link_idle(Duration::from_millis(300));
        let (client_end, mut server) = tokio::io::duplex(1 << 20);
        let c2 = Arc::clone(&c);
        let session = tokio::spawn(async move { c2.run_session(client_end).await });
        send(
            &mut server,
            &TunnelFrame::HandshakeAck {
                success: true,
                node_id: "node_a".into(),
                error: None,
            },
        )
        .await;
        for _ in 0..200 {
            if c.is_registered() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(c.is_registered(), "握手回执之后应当显示已连接");

        // Broker 之后一声不吭，连接本身却没断（server 端还握着）。会话必须自己结束，
        // 而不是干等操作系统几分钟以后才发现。
        let ended = tokio::time::timeout(Duration::from_secs(5), session).await;
        assert!(ended.is_ok(), "静默的链路必须被判死，会话得自己结束");
        assert!(!c.is_registered(), "判死以后不能再显示已连接");
        let why = c.last_error().unwrap_or_default();
        assert!(
            why.contains("没有收到任何回应"),
            "界面要能说清为什么重连：{why}"
        );
        drop(server);
    }

    #[tokio::test]
    async fn any_frame_from_the_broker_counts_as_the_link_being_alive() {
        let host = TestHost::new();
        let c = client(2, &host);
        c.set_link_idle(Duration::from_millis(400));
        let (client_end, mut server) = tokio::io::duplex(1 << 20);
        let c2 = Arc::clone(&c);
        let session = tokio::spawn(async move { c2.run_session(client_end).await });
        // 每 100ms 一个 Pong，持续 1.5 秒（是静默时限的近 4 倍）：会话一直都该在。
        for i in 0..15u64 {
            send(&mut server, &TunnelFrame::Pong { timestamp: i }).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!session.is_finished(), "第 {i} 个心跳之后会话不该结束");
        }
        // 对端干净地关掉，会话随之结束。
        drop(server);
        let ended = tokio::time::timeout(Duration::from_secs(3), session).await;
        assert!(ended.is_ok());
    }

    #[tokio::test]
    async fn a_rejected_handshake_leaves_the_reason_for_the_ui() {
        let mut rig = Rig::new(2);
        send(
            &mut rig.server,
            &TunnelFrame::HandshakeAck {
                success: false,
                node_id: "node_a".into(),
                error: Some("客户端版本过旧".into()),
            },
        )
        .await;
        for _ in 0..200 {
            if rig.client.last_error().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rig.client.last_error().as_deref(), Some("客户端版本过旧"));
        assert!(!rig.client.is_registered());
        rig.finish().await;
    }

    #[tokio::test]
    async fn the_client_answers_the_brokers_ownership_challenge() {
        let mut rig = Rig::new(2);
        let challenge = PopChallenge::new().unwrap();
        send(
            &mut rig.server,
            &TunnelFrame::HandshakeChallenge {
                nonce: challenge.nonce_hex(),
                broker_key: challenge.public_hex(),
            },
        )
        .await;
        let TunnelFrame::HandshakeProof { proof } = next_frame(&mut rig.server, &mut rig.buf).await
        else {
            panic!("应当回一个持有证明")
        };
        let id = rig.host.identity.clone();
        challenge
            .verify(&id.node_id(), &id.public(), &e2e::from_hex(&proof).unwrap())
            .expect("证明应当通过");
        rig.finish().await;
    }

    #[tokio::test]
    async fn an_authorised_request_runs_and_only_the_consumer_can_read_the_reply() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        rig.client.set_invoke_hook(Some(echo_hook()));

        let binding = rig.request(&consumer, 7, "claude", "claude-sonnet-5").await;
        let events = rig.read_reply(&consumer, binding).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], TunnelFrame::Delta { text, .. } if text == "来自 claude-sonnet-5")
        );
        assert!(matches!(&events[1], TunnelFrame::Finish { .. }));
        rig.finish().await;
    }

    #[tokio::test]
    async fn broker_visible_bytes_never_contain_the_conversation() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        rig.client
            .set_invoke_hook(Some(Arc::new(|_c, _m, _p, tx, stream_id| {
                Box::pin(async move {
                    let _ = tx
                        .send(TunnelFrame::Delta {
                            stream_id,
                            text: "绝密回复内容".into(),
                            is_thinking: false,
                        })
                        .await;
                    let _ = tx
                        .send(TunnelFrame::Finish {
                            stream_id,
                            total_tokens: None,
                            finish_reason: None,
                            tool_calls: None,
                            thinking_signature: None,
                        })
                        .await;
                    Ok(())
                })
            })));
        let req = rig.request(&consumer, 1, "claude", "m").await;
        // 直接看线上的原始字节（Broker 能看到的全部）。
        let mut wire = Vec::new();
        let mut opener = ResponseOpener::new(&consumer, rig.host.identity.public(), req.binding);
        loop {
            let f = next_frame(&mut rig.server, &mut rig.buf).await;
            wire.extend_from_slice(&f.encode().unwrap());
            if let TunnelFrame::Sealed { data, fin, .. } = f {
                opener.push(&data).unwrap();
                if fin {
                    break;
                }
            }
        }
        let seen = String::from_utf8_lossy(&wire);
        assert!(!seen.contains("绝密回复内容"), "回复明文不能出现在线上");
        assert!(!seen.contains("delta"), "连事件类型都不该暴露");
        assert!(opener.is_ended());
        rig.finish().await;
    }

    #[tokio::test]
    async fn an_unauthorised_key_is_refused_and_the_hook_never_runs() {
        let mut rig = Rig::new(2);
        let stranger = Identity::generate().unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ran2 = Arc::clone(&ran);
        rig.client
            .set_invoke_hook(Some(Arc::new(move |_c, _m, _p, _tx, _s| {
                let r = Arc::clone(&ran2);
                Box::pin(async move {
                    r.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })));
        let binding = rig.request(&stranger, 1, "claude", "m").await;
        let events = rig.read_reply(&stranger, binding).await.unwrap();
        match &events[..] {
            [TunnelFrame::Error { code, .. }] => assert_eq!(code, "UNAUTHORIZED"),
            other => panic!("{other:?}"),
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0, "没授权的请求绝不能执行");
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_channel_the_peer_was_not_granted_is_refused() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        lock(&rig.host.channels).insert("claude".into());
        rig.client.set_invoke_hook(Some(echo_hook()));

        let binding = rig.request(&consumer, 1, "chatgpt", "m").await;
        let events = rig.read_reply(&consumer, binding).await.unwrap();
        assert!(
            matches!(&events[..], [TunnelFrame::Error { code, .. }] if code == "CHANNEL_DENIED")
        );
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_request_for_someone_else_or_with_a_bad_clock_is_refused_in_the_clear() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        rig.client.set_invoke_hook(Some(echo_hook()));

        // 加密给了另一个人。
        let other = Identity::generate().unwrap();
        let wrong = seal_request(
            &consumer,
            &other.public(),
            &RequestHeader::new("claude", "m", now()).unwrap(),
            b"{}",
        )
        .unwrap();
        rig.send_sealed(1, wrong.bytes).await;
        match next_frame(&mut rig.server, &mut rig.buf).await {
            TunnelFrame::Error {
                stream_id, code, ..
            } => {
                assert_eq!(stream_id, 1);
                assert_eq!(code, "BAD_REQUEST");
            }
            other => panic!("{other:?}"),
        }

        // 时钟差太多。
        let mut h = RequestHeader::new("claude", "m", now()).unwrap();
        h.ts -= e2e::MAX_SKEW_SECS + 60;
        let stale = seal_request(&consumer, &rig.host.identity.public(), &h, b"{}").unwrap();
        rig.send_sealed(2, stale.bytes).await;
        match next_frame(&mut rig.server, &mut rig.buf).await {
            TunnelFrame::Error { code, message, .. } => {
                assert_eq!(code, "CLOCK_SKEW");
                assert!(message.contains("时间"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_captured_request_cannot_be_replayed() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        rig.client.set_invoke_hook(Some(echo_hook()));

        let sealed = seal_request(
            &consumer,
            &rig.host.identity.public(),
            &RequestHeader::new("claude", "m", now()).unwrap(),
            b"{}",
        )
        .unwrap();
        let first = Req {
            stream_id: 1,
            binding: sealed.binding,
        };
        rig.send_sealed(1, sealed.bytes.clone()).await;
        assert!(rig.read_reply(&consumer, first).await.is_ok());

        // Broker 把同一份密文再发一遍。
        let again = Req {
            stream_id: 2,
            binding: sealed.binding,
        };
        rig.send_sealed(2, sealed.bytes).await;
        let events = rig.read_reply(&consumer, again).await.unwrap();
        assert!(matches!(&events[..], [TunnelFrame::Error { code, .. }] if code == "REPLAY"));
        rig.finish().await;
    }

    #[tokio::test]
    async fn requests_are_limited_per_channel_and_the_slot_comes_back() {
        let mut rig = Rig::new(1);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);

        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        rig.client
            .set_invoke_hook(Some(Arc::new(move |_c, _m, _p, tx, stream_id| {
                let mut release = release_rx.clone();
                Box::pin(async move {
                    let _ = release.wait_for(|r| *r).await;
                    let _ = tx
                        .send(TunnelFrame::Finish {
                            stream_id,
                            total_tokens: None,
                            finish_reason: Some("stop".into()),
                            tool_calls: None,
                            thinking_signature: None,
                        })
                        .await;
                    Ok(())
                })
            })));

        let b1 = rig.request(&consumer, 1, "claude", "m").await; // 占住名额
        tokio::time::sleep(Duration::from_millis(100)).await;
        let b2 = rig.request(&consumer, 2, "claude", "m").await; // 同通道:被拒
                                                                 // 第二路的拒绝先到(第一路还在等放行)。
        let events = rig.read_reply(&consumer, b2).await.unwrap();
        assert!(
            matches!(&events[..], [TunnelFrame::Error { code, .. }] if code == "CONCURRENCY_LIMIT"),
            "{events:?}"
        );

        let _ = release_tx.send(true);
        assert!(rig.read_reply(&consumer, b1).await.is_ok());
        // 名额归还后又能进。
        tokio::time::sleep(Duration::from_millis(50)).await;
        let b3 = rig.request(&consumer, 3, "claude", "m").await;
        assert!(rig.read_reply(&consumer, b3).await.is_ok());
        rig.finish().await;
    }

    #[tokio::test]
    async fn without_a_hook_the_peer_gets_an_explicit_error_not_a_fake_success() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        let binding = rig.request(&consumer, 1, "claude", "m").await;
        let events = rig.read_reply(&consumer, binding).await.unwrap();
        assert!(matches!(&events[..], [TunnelFrame::Error { code, .. }] if code == "NOT_READY"));
        assert_eq!(
            rig.client.limiter.metrics().active_connections,
            0,
            "名额已归还"
        );
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_hook_that_fails_reports_one_error_and_one_that_stops_short_is_incomplete() {
        let mut rig = Rig::new(4);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);

        // 先发 Error 再返回 Err(真实网关钩子就是这么干的)：对方只应收到一个错误。
        rig.client
            .set_invoke_hook(Some(Arc::new(|_c, _m, _p, tx, stream_id| {
                Box::pin(async move {
                    let _ = tx
                        .send(TunnelFrame::Error {
                            stream_id,
                            code: "500".into(),
                            message: "上游挂了".into(),
                        })
                        .await;
                    Err("上游挂了".to_string())
                })
            })));
        let b = rig.request(&consumer, 1, "claude", "m").await;
        let events = rig.read_reply(&consumer, b).await.unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(&events[0], TunnelFrame::Error { message, .. } if message == "上游挂了"));

        // 只发了半截文本就返回 Ok:必须标成不完整。
        rig.client
            .set_invoke_hook(Some(Arc::new(|_c, _m, _p, tx, stream_id| {
                Box::pin(async move {
                    let _ = tx
                        .send(TunnelFrame::Delta {
                            stream_id,
                            text: "说到一半".into(),
                            is_thinking: false,
                        })
                        .await;
                    Ok(())
                })
            })));
        let b = rig.request(&consumer, 2, "claude", "m").await;
        let events = rig.read_reply(&consumer, b).await.unwrap();
        assert!(matches!(&events[0], TunnelFrame::Delta { .. }));
        assert!(matches!(&events[1], TunnelFrame::Error { code, .. } if code == "INCOMPLETE"));
        rig.finish().await;
    }

    #[tokio::test]
    async fn plaintext_invokes_from_the_broker_are_never_executed() {
        let mut rig = Rig::new(2);
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ran2 = Arc::clone(&ran);
        rig.client
            .set_invoke_hook(Some(Arc::new(move |_c, _m, _p, _tx, _s| {
                let r = Arc::clone(&ran2);
                Box::pin(async move {
                    r.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })));
        send(
            &mut rig.server,
            &TunnelFrame::Invoke {
                stream_id: 9,
                channel_id: "claude".into(),
                model: "m".into(),
                payload_json: "{}".into(),
            },
        )
        .await;
        send(
            &mut rig.server,
            &TunnelFrame::Connect {
                stream_id: 10,
                host: "api.anthropic.com".into(),
                port: 443,
            },
        )
        .await;
        // 之后的正常帧照常处理(会话没被带崩)。
        send(&mut rig.server, &TunnelFrame::Ping { timestamp: 5 }).await;
        assert!(matches!(
            next_frame(&mut rig.server, &mut rig.buf).await,
            TunnelFrame::Pong { timestamp: 5 }
        ));
        assert_eq!(ran.load(Ordering::SeqCst), 0, "明文调用绝不能触达通道");
        rig.finish().await;
    }

    #[tokio::test]
    async fn unknown_frames_do_not_break_the_session() {
        let mut rig = Rig::new(2);
        let mut raw = bytes::BytesMut::new();
        let json = br#"{"type":"from_the_future","payload":{}}"#;
        raw.extend_from_slice(&crate::protocol::MAGIC);
        raw.extend_from_slice(&[crate::protocol::PROTOCOL_VERSION]);
        raw.extend_from_slice(&(json.len() as u32).to_be_bytes());
        raw.extend_from_slice(json);
        rig.server.write_all(&raw).await.unwrap();
        send(&mut rig.server, &TunnelFrame::Ping { timestamp: 1 }).await;
        assert!(matches!(
            next_frame(&mut rig.server, &mut rig.buf).await,
            TunnelFrame::Pong { timestamp: 1 }
        ));
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_close_from_the_broker_stops_the_running_request() {
        let mut rig = Rig::new(2);
        let consumer = Identity::generate().unwrap();
        rig.host.allow(&consumer);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct Flag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let d = Arc::clone(&dropped);
        rig.client
            .set_invoke_hook(Some(Arc::new(move |_c, _m, _p, _tx, _s| {
                let flag = Flag(Arc::clone(&d));
                Box::pin(async move {
                    let _flag = flag; // 任务被中止时才会被丢掉
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(())
                })
            })));
        let _ = rig.request(&consumer, 4, "claude", "m").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(rig.client.limiter.metrics().active_connections, 1);

        send(
            &mut rig.server,
            &TunnelFrame::Close {
                stream_id: 4,
                reason: Some("consumer_gone".into()),
            },
        )
        .await;
        for _ in 0..200 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "使用方走了，上游调用必须被中止"
        );
        assert_eq!(
            rig.client.limiter.metrics().active_connections,
            0,
            "名额归还"
        );
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_pairing_confirmation_is_passed_to_the_host_and_answered() {
        let mut rig = Rig::new(2);
        send(
            &mut rig.server,
            &TunnelFrame::PairConfirm {
                req_id: 11,
                lookup_id: "l".into(),
                consumer_pubkey: "cc".repeat(32),
                consumer_name: "笔记本".into(),
                confirm_mac: "mm".into(),
            },
        )
        .await;
        match next_frame(&mut rig.server, &mut rig.buf).await {
            TunnelFrame::PairConfirmAck {
                req_id,
                ok,
                ack_mac,
                ..
            } => {
                assert_eq!(req_id, 11);
                assert!(ok);
                assert_eq!(ack_mac.as_deref(), Some("ack-mac"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(lock(&rig.host.confirmed).as_slice(), ["cc".repeat(32)]);

        *lock(&rig.host.confirm) = Err("配对码签名不对".into());
        send(
            &mut rig.server,
            &TunnelFrame::PairConfirm {
                req_id: 12,
                lookup_id: "l".into(),
                consumer_pubkey: "dd".repeat(32),
                consumer_name: "x".into(),
                confirm_mac: "bad".into(),
            },
        )
        .await;
        assert!(matches!(
            next_frame(&mut rig.server, &mut rig.buf).await,
            TunnelFrame::PairConfirmAck { req_id: 12, ok: false, error: Some(e), .. } if e.contains("签名")
        ));
        rig.finish().await;
    }

    #[tokio::test]
    async fn registering_a_pairing_code_waits_for_the_brokers_answer() {
        let mut rig = Rig::new(2);
        let frame = |id: &str| TunnelFrame::PairRegister {
            lookup_id: id.to_string(),
            pubkey: "aa".repeat(32),
            device_name: "d".into(),
            channels: vec![],
            models: vec![],
            expires_at: 1,
            reg_mac: "m".into(),
            max_uses: None,
            ttl_secs: None,
        };

        let c = Arc::clone(&rig.client);
        let ok = tokio::spawn(async move { c.register_pairing(frame("id-ok")).await });
        let TunnelFrame::PairRegister { lookup_id, .. } =
            next_frame(&mut rig.server, &mut rig.buf).await
        else {
            panic!("应当发出登记帧")
        };
        send(
            &mut rig.server,
            &TunnelFrame::PairRegisterAck {
                lookup_id,
                ok: true,
                error: None,
            },
        )
        .await;
        assert_eq!(ok.await.unwrap(), Ok(()));

        let c = Arc::clone(&rig.client);
        let rejected = tokio::spawn(async move { c.register_pairing(frame("id-bad")).await });
        let TunnelFrame::PairRegister { lookup_id, .. } =
            next_frame(&mut rig.server, &mut rig.buf).await
        else {
            panic!()
        };
        send(
            &mut rig.server,
            &TunnelFrame::PairRegisterAck {
                lookup_id,
                ok: false,
                error: Some("公钥不一致".into()),
            },
        )
        .await;
        assert_eq!(rejected.await.unwrap(), Err("公钥不一致".to_string()));

        // 隧道在等待中断开:立刻得到明确的错误,而不是干等到超时。
        let c = Arc::clone(&rig.client);
        let cut = tokio::spawn(async move { c.register_pairing(frame("id-cut")).await });
        next_frame(&mut rig.server, &mut rig.buf).await;
        let client = Arc::clone(&rig.client);
        rig.finish().await;
        let err = tokio::time::timeout(Duration::from_secs(3), cut)
            .await
            .expect("断线要立刻有结果")
            .unwrap()
            .unwrap_err();
        assert!(err.contains("断开"), "{err}");
        // 没有会话时调用也是明确的错误。
        assert!(client.register_pairing(frame("id-none")).await.is_err());
    }

    #[test]
    fn jittered_backoff_stays_within_plus_or_minus_25_percent() {
        assert_eq!(jittered_backoff(0), Duration::ZERO);
        for base in [1u64, 2, 4, 8, 16, 30] {
            let min_ms = base * 750;
            let max_ms = base * 1250;
            for _ in 0..64 {
                let d = jittered_backoff(base).as_millis() as u64;
                assert!(
                    (min_ms..=max_ms).contains(&d),
                    "base={base}s 抖动结果 {d}ms 超出 [{min_ms}, {max_ms}]"
                );
            }
        }
    }

    #[tokio::test]
    async fn sleep_wake_wall_clock_jump_triggers_fast_ping_and_instant_reconnect_on_dead_socket() {
        let host = TestHost::new();
        let c = client(2, &host);
        // 把正常链路静默设为 60s，唤醒检测采样设为 30ms、Ping 超时设为 100ms，验证不必等 60s。
        c.set_link_idle(Duration::from_secs(60));
        c.configure_wake_detector(Duration::from_millis(30), Duration::from_millis(100));
        let (client_end, mut server) = tokio::io::duplex(1 << 20);
        let c2 = Arc::clone(&c);
        let session = tokio::spawn(async move { c2.run_session(client_end).await });

        send(
            &mut server,
            &TunnelFrame::HandshakeAck {
                success: true,
                node_id: "node_a".into(),
                error: None,
            },
        )
        .await;
        for _ in 0..100 {
            if c.is_registered() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(c.is_registered());

        // 模拟笔记本合盖睡眠 120 秒后唤醒，且死 NAT 连接不再回复 Pong。
        c.simulate_sleep_jump(120);
        let mut buf = bytes::BytesMut::new();
        let probe = next_frame(&mut server, &mut buf).await;
        assert!(
            matches!(probe, TunnelFrame::Ping { .. }),
            "唤醒后应立即发出探测 Ping，实际收到: {probe:?}"
        );

        let ended = tokio::time::timeout(Duration::from_secs(2), session).await;
        assert!(ended.is_ok(), "死连接应在短超时内立即结束会话以触发重连");
        assert!(!c.is_registered());
        assert!(c.last_error().unwrap_or_default().contains("休眠唤醒"));
        drop(server);
    }
}
