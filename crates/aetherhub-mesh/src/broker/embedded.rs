//! 嵌入式 Broker 协调引擎 (Embedded Broker Engine)。
//!
//! Broker 是**盲中继**：
//! 1. 接住出借方的反向隧道（握手与持有证明由 [`super::server`] 在入口完成）；
//! 2. 保管出借方登记的配对码（只认由配对码派生的 `lookup_id`，看不到码本身）；
//! 3. 把使用方发来的密文原样转给目标出借方，把出借方回的密文原样转回去。
//!
//! 它不解密、不改写、也不替任何一方执行请求。请求与回复的内容、授权判断，
//! 全部发生在两个端点上。

use crate::protocol::{StreamId, TunnelFrame};
use crate::types::{
    clamp_pairing_max_uses, clamp_pairing_ttl_secs, NodeId, DEFAULT_PAIRING_MAX_USES,
    DEFAULT_PAIRING_TTL_SECS,
};
use bytes::Bytes;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::{debug, info, warn};

/// 一帧 `Sealed` 最多带多少密文字节（Base64 之后约 256 KiB）。
const SEALED_FRAME_BYTES: usize = 192 * 1024;
/// 同一个出借节点同时最多中继多少路（默认上限，可通过环境变量 `NEXUS_MAX_INFLIGHT_PER_NODE` 覆盖）。
pub const MAX_INFLIGHT_PER_NODE: usize = 128;
/// 配对码默认登记有效期（秒）。
pub const PAIRING_TTL_SECS: i64 = 600;
/// 每个出借节点同时保留几个有效配对码（与客户端 `MAX_PENDING_PAIRINGS` 对齐）。
const MAX_PAIRINGS_PER_NODE: usize = 10;
/// 等出借方确认配对的最长时间。
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
/// 使用方读得太慢、缓冲区一直满，超过这么久就放弃这一路，免得拖住整条隧道。
const CONSUMER_STALL: Duration = Duration::from_secs(10);
/// 隧道上这么久没收到任何帧（客户端每 15 秒发一次 Ping）就判定链路已死。
const TUNNEL_IDLE: Duration = Duration::from_secs(45);

/// 获取单节点最大在途并发流上限（支持通过 `NEXUS_MAX_INFLIGHT_PER_NODE` 环境变量配置，默认 128）。
pub fn max_inflight_per_node() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("NEXUS_MAX_INFLIGHT_PER_NODE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(MAX_INFLIGHT_PER_NODE)
    })
}

fn consumer_node_id_of(consumer_pubkey: &str) -> String {
    match crate::e2e::key_from_hex(consumer_pubkey) {
        Ok(pk) => crate::e2e::node_id_of(&pk),
        Err(_) => consumer_pubkey.trim().to_ascii_lowercase(),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 出借方回来的一段密文，或这一路的终止信号。
#[derive(Debug)]
pub enum SealedOut {
    Data(Bytes),
    /// 出借方声明回复结束。
    End,
    /// 出借方（或 Broker）报告这一路失败。不含用户内容。
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    Offline,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    NotFound,
    Offline,
    Rejected(String),
    Timeout,
}

/// Broker 里登记的一个配对码。字段都是出借方给的，`reg_mac` 让使用方能验证没被改过。
#[derive(Debug, Clone)]
pub struct PairingRecord {
    pub lookup_id: String,
    pub node_id: String,
    pub conn_id: u64,
    pub pubkey: String,
    pub device_name: String,
    pub channels: Vec<String>,
    pub models: Vec<String>,
    pub expires_at: i64,
    pub reg_mac: String,
    pub max_uses: u32,
    pub uses_remaining: u32,
    pub ttl_secs: u64,
    pub confirmed_consumers: HashSet<String>,
}

type SealedTxs = Arc<RwLock<HashMap<StreamId, mpsc::Sender<SealedOut>>>>;
type PendingConfirms = Arc<RwLock<HashMap<u64, oneshot::Sender<Result<String, String>>>>>;

struct ProviderSession {
    /// 这条连接自己的编号。同一个节点重连时新旧两条连接会短暂并存，
    /// 旧连接收尾只许清掉**自己**，不能把已经接替它的新连接一起删了。
    conn_id: u64,
    #[allow(dead_code)] // 目前只用于排障；保留以便后续展示在线设备名。
    device_name: Option<String>,
    outbound_tx: mpsc::Sender<TunnelFrame>,
    sealed_txs: SealedTxs,
    pending_confirms: PendingConfirms,
    inflight: Arc<AtomicUsize>,
}

pub struct EmbeddedBroker {
    providers: Arc<RwLock<HashMap<NodeId, ProviderSession>>>,
    online_count: AtomicUsize,
    pairings: Arc<RwLock<HashMap<String, PairingRecord>>>,
    next_stream_id: AtomicU64,
    next_conn_id: AtomicU64,
    next_req_id: AtomicU64,
}

impl Default for EmbeddedBroker {
    fn default() -> Self {
        Self::new()
    }
}

/// 一路正在进行的全双工密文中继（使用方一侧的双向句柄）。
pub struct BidiRelayHandle {
    pub stream_id: StreamId,
    outbound: mpsc::Sender<TunnelFrame>,
    rx: mpsc::Receiver<SealedOut>,
    guard: StreamGuard,
}

impl BidiRelayHandle {
    pub(crate) fn outbound_cloner(&self) -> mpsc::Sender<TunnelFrame> {
        self.outbound.clone()
    }

    pub async fn send_chunk(&self, data: Bytes, fin: bool) -> Result<(), RelayError> {
        let mut offset = 0;
        if data.is_empty() {
            return self
                .outbound
                .send(TunnelFrame::SealedStream {
                    stream_id: self.stream_id,
                    data: Bytes::new(),
                    fin,
                })
                .await
                .map_err(|_| RelayError::Offline);
        }
        while offset < data.len() {
            let end = (offset + SEALED_FRAME_BYTES).min(data.len());
            let is_last = fin && end == data.len();
            self.outbound
                .send(TunnelFrame::SealedStream {
                    stream_id: self.stream_id,
                    data: data.slice(offset..end),
                    fin: is_last,
                })
                .await
                .map_err(|_| RelayError::Offline)?;
            offset = end;
        }
        Ok(())
    }

    pub async fn recv(&mut self) -> Option<SealedOut> {
        let _ = &self.guard;
        self.rx.recv().await
    }
}

/// 一路正在进行的密文中继。丢掉它 = 使用方走了：登记被清掉，并通知出借方别再产出。
pub struct SealedStream {
    pub stream_id: StreamId,
    rx: mpsc::Receiver<SealedOut>,
    guard: StreamGuard,
}

impl SealedStream {
    pub async fn recv(&mut self) -> Option<SealedOut> {
        let _ = &self.guard;
        self.rx.recv().await
    }
}

struct StreamGuard {
    stream_id: StreamId,
    inflight: Arc<AtomicUsize>,
    txs: SealedTxs,
    outbound: mpsc::Sender<TunnelFrame>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        let txs = Arc::clone(&self.txs);
        let outbound = self.outbound.clone();
        let stream_id = self.stream_id;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                // 登记还在 = 这一路没正常结束，使用方半路走了：让出借方停手。
                let was_open = txs.write().await.remove(&stream_id).is_some();
                if was_open {
                    let _ = outbound
                        .send(TunnelFrame::Close {
                            stream_id,
                            reason: Some("consumer_gone".to_string()),
                        })
                        .await;
                }
            });
        }
    }
}

impl EmbeddedBroker {
    pub fn new() -> Self {
        Self {
            providers: Arc::new(RwLock::new(HashMap::new())),
            online_count: AtomicUsize::new(0),
            pairings: Arc::new(RwLock::new(HashMap::new())),
            next_stream_id: AtomicU64::new(1),
            next_conn_id: AtomicU64::new(1),
            next_req_id: AtomicU64::new(1),
        }
    }

    /// 检查特定 Provider 节点是否在线。
    pub async fn is_provider_online(&self, node_id: &NodeId) -> bool {
        self.providers.read().await.contains_key(node_id)
    }

    /// O(1) 无克隆获取当前在线 Provider 节点总数（供 `/v2/mesh/health` 高频探测使用）。
    pub fn online_provider_count(&self) -> usize {
        self.online_count.load(Ordering::Relaxed)
    }

    /// 获取当前所有在线 Provider 列表。
    pub async fn online_providers(&self) -> Vec<NodeId> {
        self.providers.read().await.keys().cloned().collect()
    }

    /// 有效的（未过期、仍有剩余次数、且出借方仍在线的那条连接上登记的）配对码。
    pub async fn resolve_pairing(&self, lookup_id: &str) -> Option<PairingRecord> {
        let rec = self.pairings.read().await.get(lookup_id).cloned()?;
        if rec.expires_at < now_secs() || rec.uses_remaining == 0 {
            return None;
        }
        let providers = self.providers.read().await;
        providers
            .get(&NodeId(rec.node_id.clone()))
            .filter(|s| s.conn_id == rec.conn_id)?;
        Some(rec)
    }

    /// 把使用方的确认转给出借方，等它的回执。成功返回出借方签的 `ack_mac`，
    /// 并扣减剩余可用次数（同一 `consumer_node_id` 重试幂等不重复扣减，用尽时移除）。
    pub async fn confirm_pairing(
        &self,
        lookup_id: &str,
        consumer_pubkey: &str,
        consumer_name: &str,
        confirm_mac: &str,
    ) -> Result<String, PairError> {
        let rec = self
            .resolve_pairing(lookup_id)
            .await
            .ok_or(PairError::NotFound)?;
        let (outbound_tx, pending) = {
            let providers = self.providers.read().await;
            let s = providers
                .get(&NodeId(rec.node_id.clone()))
                .filter(|s| s.conn_id == rec.conn_id)
                .ok_or(PairError::Offline)?;
            (s.outbound_tx.clone(), Arc::clone(&s.pending_confirms))
        };
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        pending.write().await.insert(req_id, tx);
        let sent = outbound_tx
            .send(TunnelFrame::PairConfirm {
                req_id,
                lookup_id: lookup_id.to_string(),
                consumer_pubkey: consumer_pubkey.to_string(),
                consumer_name: consumer_name.chars().take(64).collect(),
                confirm_mac: confirm_mac.to_string(),
            })
            .await;
        if sent.is_err() {
            pending.write().await.remove(&req_id);
            return Err(PairError::Offline);
        }
        let outcome = tokio::time::timeout(CONFIRM_TIMEOUT, rx).await;
        pending.write().await.remove(&req_id);
        match outcome {
            Ok(Ok(Ok(ack_mac))) => {
                let consumer_id = consumer_node_id_of(consumer_pubkey);
                let mut reg = self.pairings.write().await;
                if let Some(entry) = reg.get_mut(lookup_id) {
                    if !entry.confirmed_consumers.contains(&consumer_id) {
                        if entry.uses_remaining > 1 {
                            entry.uses_remaining -= 1;
                            entry.confirmed_consumers.insert(consumer_id);
                        } else {
                            reg.remove(lookup_id);
                        }
                    }
                }
                Ok(ack_mac)
            }
            Ok(Ok(Err(msg))) => Err(PairError::Rejected(msg)),
            _ => Err(PairError::Timeout),
        }
    }

    /// 把使用方的整段密文请求转给出借方，返回接收回复的句柄。
    pub async fn relay_sealed(
        &self,
        node_id: &NodeId,
        body: Bytes,
    ) -> Result<SealedStream, RelayError> {
        let (outbound_tx, sealed_txs, inflight) = {
            let providers = self.providers.read().await;
            let s = providers.get(node_id).ok_or(RelayError::Offline)?;
            (
                s.outbound_tx.clone(),
                Arc::clone(&s.sealed_txs),
                Arc::clone(&s.inflight),
            )
        };
        if inflight.fetch_add(1, Ordering::SeqCst) >= max_inflight_per_node() {
            inflight.fetch_sub(1, Ordering::SeqCst);
            return Err(RelayError::Busy);
        }
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel(64);
        sealed_txs.write().await.insert(stream_id, tx);
        // 从这里起，任何提前返回都由 guard 的 Drop 清理登记并归还名额。
        let guard = StreamGuard {
            stream_id,
            inflight,
            txs: sealed_txs,
            outbound: outbound_tx.clone(),
        };

        let mut offset = 0;
        loop {
            let end = (offset + SEALED_FRAME_BYTES).min(body.len());
            let fin = end == body.len();
            outbound_tx
                .send(TunnelFrame::Sealed {
                    stream_id,
                    data: body.slice(offset..end),
                    fin,
                })
                .await
                .map_err(|_| RelayError::Offline)?;
            if fin {
                break;
            }
            offset = end;
        }
        Ok(SealedStream {
            stream_id,
            rx,
            guard,
        })
    }

    /// 打开一条到出借方的全双工密文中继流（用于双向流式 RPC，如 Cursor `AgentService/Run`）。
    pub async fn open_bidi_sealed(&self, node_id: &NodeId) -> Result<BidiRelayHandle, RelayError> {
        let (outbound_tx, sealed_txs, inflight) = {
            let providers = self.providers.read().await;
            let s = providers.get(node_id).ok_or(RelayError::Offline)?;
            (
                s.outbound_tx.clone(),
                Arc::clone(&s.sealed_txs),
                Arc::clone(&s.inflight),
            )
        };
        if inflight.fetch_add(1, Ordering::SeqCst) >= max_inflight_per_node() {
            inflight.fetch_sub(1, Ordering::SeqCst);
            return Err(RelayError::Busy);
        }
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel(128);
        sealed_txs.write().await.insert(stream_id, tx);
        let guard = StreamGuard {
            stream_id,
            inflight,
            txs: sealed_txs,
            outbound: outbound_tx.clone(),
        };
        Ok(BidiRelayHandle {
            stream_id,
            outbound: outbound_tx,
            rx,
            guard,
        })
    }

    /// 登记出借方的配对码。校验过了才收：公钥必须就是这条隧道握手时证明过的那把。
    async fn register_pairing(
        &self,
        node_id: &NodeId,
        conn_id: u64,
        session_pubkey: &str,
        frame: TunnelFrame,
    ) -> TunnelFrame {
        let TunnelFrame::PairRegister {
            lookup_id,
            pubkey,
            device_name,
            channels,
            models,
            expires_at,
            reg_mac,
            max_uses,
            ttl_secs,
        } = frame
        else {
            unreachable!("register_pairing 只处理 PairRegister");
        };
        let now = now_secs();
        let nack = |reason: &str| TunnelFrame::PairRegisterAck {
            lookup_id: lookup_id.clone(),
            ok: false,
            error: Some(reason.to_string()),
        };
        let is_hex = |s: &str, len: usize| {
            s.len() == len
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        };
        if !is_hex(&lookup_id, 32) || !is_hex(&reg_mac, 64) {
            return nack("配对码登记格式不对");
        }
        if !pubkey.eq_ignore_ascii_case(session_pubkey) {
            return nack("登记的公钥与隧道握手时的不一致");
        }
        let effective_max_uses = max_uses
            .map(clamp_pairing_max_uses)
            .unwrap_or(DEFAULT_PAIRING_MAX_USES);
        let effective_ttl = ttl_secs
            .map(clamp_pairing_ttl_secs)
            .unwrap_or(DEFAULT_PAIRING_TTL_SECS);
        if expires_at <= now || expires_at > now + (effective_ttl as i64) + 60 {
            return nack("配对码有效期不合法");
        }
        if channels.len() > 32 || models.len() > 512 {
            return nack("通道或模型数量超限");
        }

        let rec = PairingRecord {
            lookup_id: lookup_id.clone(),
            node_id: node_id.0.clone(),
            conn_id,
            pubkey: session_pubkey.to_string(),
            device_name: device_name.chars().take(64).collect(),
            channels,
            models,
            expires_at,
            reg_mac,
            max_uses: effective_max_uses,
            uses_remaining: effective_max_uses,
            ttl_secs: effective_ttl,
            confirmed_consumers: HashSet::new(),
        };
        let mut reg = self.pairings.write().await;
        reg.retain(|_, r| r.expires_at >= now);
        // 同一节点只留最近几个，登记表不会被一个节点撑大。
        let mut mine: Vec<(i64, String)> = reg
            .values()
            .filter(|r| r.node_id == node_id.0)
            .map(|r| (r.expires_at, r.lookup_id.clone()))
            .collect();
        if mine.len() >= MAX_PAIRINGS_PER_NODE {
            mine.sort();
            for (_, id) in mine.iter().take(mine.len() + 1 - MAX_PAIRINGS_PER_NODE) {
                reg.remove(id);
            }
        }
        reg.insert(lookup_id.clone(), rec);
        info!(%node_id, max_uses = effective_max_uses, ttl_secs = effective_ttl, "出借方登记了配对码");
        TunnelFrame::PairRegisterAck {
            lookup_id,
            ok: true,
            error: None,
        }
    }

    /// 注册一个已完成握手与持有证明的 Provider 反向隧道，并启动帧调度循环。
    pub async fn accept_provider_with_meta<S>(
        &self,
        node_id: NodeId,
        device_name: Option<String>,
        pubkey: String,
        stream: S,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        info!(%node_id, ?device_name, "接收到 Provider 节点的反向隧道连接");
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::SeqCst);

        let (mut reader, mut writer) = tokio::io::split(stream);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<TunnelFrame>(1024);
        let sealed_txs: SealedTxs = Arc::new(RwLock::new(HashMap::new()));
        let pending_confirms: PendingConfirms = Arc::new(RwLock::new(HashMap::new()));

        let session = ProviderSession {
            conn_id,
            device_name,
            outbound_tx: outbound_tx.clone(),
            sealed_txs: Arc::clone(&sealed_txs),
            pending_confirms: Arc::clone(&pending_confirms),
            inflight: Arc::new(AtomicUsize::new(0)),
        };
        {
            let mut providers = self.providers.write().await;
            let replaced = providers.insert(node_id.clone(), session).is_some();
            if !replaced {
                self.online_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        // 写任务
        let writer_task = async move {
            while let Some(frame) = outbound_rx.recv().await {
                if let Ok(encoded) = frame.encode() {
                    if writer.write_all(&encoded).await.is_err() {
                        break;
                    }
                }
            }
        };

        // 读任务
        let reader_node = node_id.clone();
        let reader_pubkey = pubkey;
        let reader_out = outbound_tx.clone();
        let reader_txs = Arc::clone(&sealed_txs);
        let reader_pending = Arc::clone(&pending_confirms);
        let reader_task = async move {
            let mut read_buf = bytes::BytesMut::with_capacity(16 * 1024);
            let mut temp_buf = [0u8; 8192];
            loop {
                loop {
                    let frame = match crate::protocol::TunnelFrame::decode(&mut read_buf) {
                        Ok(Some(f)) => f,
                        Ok(None) => break,
                        Err(e) => {
                            warn!(node_id = %reader_node, "隧道帧格式错误，断开: {e}");
                            return;
                        }
                    };
                    match frame {
                        TunnelFrame::Ping { timestamp } => {
                            let _ = reader_out.send(TunnelFrame::Pong { timestamp }).await;
                        }
                        f @ TunnelFrame::PairRegister { .. } => {
                            let ack = self
                                .register_pairing(&reader_node, conn_id, &reader_pubkey, f)
                                .await;
                            let _ = reader_out.send(ack).await;
                        }
                        TunnelFrame::PairConfirmAck {
                            req_id,
                            ok,
                            error,
                            ack_mac,
                        } => {
                            if let Some(tx) = reader_pending.write().await.remove(&req_id) {
                                let res = if ok {
                                    ack_mac.ok_or_else(|| "出借方没有回执签名".to_string())
                                } else {
                                    Err(error.unwrap_or_else(|| "出借方拒绝了这次配对".into()))
                                };
                                let _ = tx.send(res);
                            }
                        }
                        TunnelFrame::Sealed {
                            stream_id,
                            data,
                            fin,
                        }
                        | TunnelFrame::SealedStream {
                            stream_id,
                            data,
                            fin,
                        } => {
                            let tx = reader_txs.read().await.get(&stream_id).cloned();
                            let Some(tx) = tx else { continue };
                            let alive = tx
                                .send_timeout(SealedOut::Data(data), CONSUMER_STALL)
                                .await
                                .is_ok();
                            if alive && fin {
                                let _ = tx.send_timeout(SealedOut::End, CONSUMER_STALL).await;
                                reader_txs.write().await.remove(&stream_id);
                            } else if !alive {
                                // 使用方读不动或已经走了：放弃这一路，别拖住整条隧道。
                                reader_txs.write().await.remove(&stream_id);
                                let _ = reader_out
                                    .send(TunnelFrame::Close {
                                        stream_id,
                                        reason: Some("consumer_stalled".to_string()),
                                    })
                                    .await;
                            }
                        }
                        TunnelFrame::Error {
                            stream_id,
                            code,
                            message,
                        } => {
                            // 出借方在密文通道建立之前就拒绝了请求（比如解不开、时间戳不对）。
                            let tx = reader_txs.write().await.remove(&stream_id);
                            if let Some(tx) = tx {
                                let _ = tx
                                    .send_timeout(
                                        SealedOut::Error { code, message },
                                        CONSUMER_STALL,
                                    )
                                    .await;
                            }
                        }
                        TunnelFrame::Close { stream_id, .. } => {
                            reader_txs.write().await.remove(&stream_id);
                        }
                        other => {
                            debug!(node_id = %reader_node, kind = frame_kind(&other), "忽略出借方发来的帧")
                        }
                    }
                }

                match tokio::time::timeout(TUNNEL_IDLE, reader.read(&mut temp_buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                    Ok(Ok(n)) => read_buf.extend_from_slice(&temp_buf[..n]),
                }
            }
        };

        tokio::select! {
            _ = writer_task => {},
            _ = reader_task => {},
        }

        // 清理注销：只删**自己**这条连接。笔记本休眠唤醒后常见"新连接先建好、旧连接 45 秒后才超时"，
        // 旧连接收尾时若按节点 id 无条件删除，会把已经接替它的新连接一起删掉，出借方就此永久"离线"。
        let removed = {
            let mut providers = self.providers.write().await;
            if providers
                .get(&node_id)
                .is_some_and(|s| s.conn_id == conn_id)
            {
                providers.remove(&node_id);
                self.online_count.fetch_sub(1, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        // 这条连接上还没结束的中继：丢掉发送端，使用方会看到“出借方断开”。
        sealed_txs.write().await.clear();
        self.pairings
            .write()
            .await
            .retain(|_, r| !(r.node_id == node_id.0 && r.conn_id == conn_id));
        if removed {
            info!(%node_id, "Provider 反向隧道连接已断开");
        } else {
            info!(%node_id, "旧的 Provider 隧道连接已结束（节点已被新连接接替，保留新连接）");
        }
    }
}

/// 日志里只记帧的种类，绝不记内容。
fn frame_kind(f: &TunnelFrame) -> &'static str {
    match f {
        TunnelFrame::Handshake { .. } => "handshake",
        TunnelFrame::HandshakeChallenge { .. } => "handshake_challenge",
        TunnelFrame::HandshakeProof { .. } => "handshake_proof",
        TunnelFrame::HandshakeAck { .. } => "handshake_ack",
        TunnelFrame::PairRegisterAck { .. } => "pair_register_ack",
        TunnelFrame::PairConfirm { .. } => "pair_confirm",
        TunnelFrame::Connect { .. } => "connect",
        TunnelFrame::Connected { .. } => "connected",
        TunnelFrame::Data { .. } => "data",
        TunnelFrame::Invoke { .. } => "invoke",
        TunnelFrame::Delta { .. } => "delta",
        TunnelFrame::Finish { .. } => "finish",
        TunnelFrame::Pong { .. } => "pong",
        TunnelFrame::Unknown => "unknown",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, write_frame};
    use tokio::io::DuplexStream;

    const NODE: &str = "node_x";

    async fn wait_until<F, Fut>(mut cond: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..300 {
            if cond().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("等条件成立超时");
    }

    fn spawn_provider(
        broker: &Arc<EmbeddedBroker>,
        node: &str,
        pubkey: &str,
    ) -> (DuplexStream, tokio::task::JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let b = Arc::clone(broker);
        let (n, p) = (NodeId(node.to_string()), pubkey.to_string());
        let h = tokio::spawn(async move { b.accept_provider_with_meta(n, None, p, server).await });
        (client, h)
    }

    fn hex(c: char, n: usize) -> String {
        std::iter::repeat_n(c, n).collect()
    }

    fn register_frame(lookup: &str, pubkey: &str) -> TunnelFrame {
        TunnelFrame::PairRegister {
            lookup_id: lookup.to_string(),
            pubkey: pubkey.to_string(),
            device_name: "d".into(),
            channels: vec!["claude".into()],
            models: vec!["m".into()],
            expires_at: now_secs() + PAIRING_TTL_SECS,
            reg_mac: hex('a', 64),
            max_uses: None,
            ttl_secs: None,
        }
    }

    async fn next(client: &mut DuplexStream, buf: &mut bytes::BytesMut) -> TunnelFrame {
        tokio::time::timeout(Duration::from_secs(3), read_frame(client, buf))
            .await
            .expect("等帧超时")
            .unwrap()
            .expect("对端提前关闭")
    }

    /// 回归：旧连接超时收尾，不能把已经接替它的新连接一起删掉。
    #[tokio::test]
    async fn a_stale_connection_ending_does_not_evict_its_replacement() {
        let broker = Arc::new(EmbeddedBroker::new());
        let node = NodeId(NODE.into());
        let (old_client, old) = spawn_provider(&broker, NODE, &hex('1', 64));
        wait_until(|| async { broker.is_provider_online(&node).await }).await;

        let (new_client, new) = spawn_provider(&broker, NODE, &hex('1', 64));
        tokio::time::sleep(Duration::from_millis(50)).await;

        drop(old_client);
        tokio::time::timeout(Duration::from_secs(3), old)
            .await
            .expect("旧连接应当结束")
            .unwrap();
        assert!(
            broker.is_provider_online(&node).await,
            "旧连接收尾不能把接替它的新连接删掉"
        );

        drop(new_client);
        tokio::time::timeout(Duration::from_secs(3), new)
            .await
            .expect("新连接应当结束")
            .unwrap();
        assert!(!broker.is_provider_online(&node).await);
    }

    #[tokio::test]
    async fn pairing_registration_is_validated_and_scoped_to_the_connection() {
        let broker = Arc::new(EmbeddedBroker::new());
        let pk = hex('1', 64);
        let (mut client, handle) = spawn_provider(&broker, NODE, &pk);
        let mut buf = bytes::BytesMut::new();
        let lookup = hex('b', 32);

        // 公钥与握手时证明的不一致:拒绝。
        write_frame(&mut client, &register_frame(&lookup, &hex('2', 64)))
            .await
            .unwrap();
        match next(&mut client, &mut buf).await {
            TunnelFrame::PairRegisterAck { ok, error, .. } => {
                assert!(!ok);
                assert!(error.unwrap().contains("公钥"));
            }
            other => panic!("{other:?}"),
        }
        assert!(broker.resolve_pairing(&lookup).await.is_none());

        // 格式不对(lookup_id 太短):拒绝。
        write_frame(&mut client, &register_frame("abc", &pk))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut client, &mut buf).await,
            TunnelFrame::PairRegisterAck { ok: false, .. }
        ));

        // 过期时间离谱:拒绝。
        let mut far = register_frame(&lookup, &pk);
        if let TunnelFrame::PairRegister { expires_at, .. } = &mut far {
            *expires_at += 86_400;
        }
        write_frame(&mut client, &far).await.unwrap();
        assert!(matches!(
            next(&mut client, &mut buf).await,
            TunnelFrame::PairRegisterAck { ok: false, .. }
        ));

        // 合法登记:收下,能解析到。
        write_frame(&mut client, &register_frame(&lookup, &pk))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut client, &mut buf).await,
            TunnelFrame::PairRegisterAck { ok: true, .. }
        ));
        let rec = broker.resolve_pairing(&lookup).await.expect("应当能解析");
        assert_eq!(rec.node_id, NODE);
        assert_eq!(rec.pubkey, pk);

        // 隧道一断,这个节点登记的码立刻失效——没人能再拿它去找一个已经离线的出借方。
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        assert!(broker.resolve_pairing(&lookup).await.is_none());
    }

    #[tokio::test]
    async fn a_node_keeps_only_its_most_recent_pairing_codes() {
        let broker = Arc::new(EmbeddedBroker::new());
        let pk = hex('1', 64);
        let (mut client, _h) = spawn_provider(&broker, NODE, &pk);
        let mut buf = bytes::BytesMut::new();
        let ids: Vec<String> = (0..MAX_PAIRINGS_PER_NODE + 2)
            .map(|i| format!("{:032x}", i + 1))
            .collect();
        for (i, id) in ids.iter().enumerate() {
            let mut f = register_frame(id, &pk);
            if let TunnelFrame::PairRegister { expires_at, .. } = &mut f {
                *expires_at += i as i64; // 后登记的过期得更晚
            }
            write_frame(&mut client, &f).await.unwrap();
            assert!(matches!(
                next(&mut client, &mut buf).await,
                TunnelFrame::PairRegisterAck { ok: true, .. }
            ));
        }
        assert!(
            broker.resolve_pairing(&ids[0]).await.is_none(),
            "最旧的被挤掉"
        );
        assert!(broker.resolve_pairing(&ids[1]).await.is_none());
        assert!(broker.resolve_pairing(ids.last().unwrap()).await.is_some());
    }

    #[tokio::test]
    async fn confirming_forwards_to_the_provider_consumes_the_code_and_relays_the_ack() {
        let broker = Arc::new(EmbeddedBroker::new());
        let pk = hex('1', 64);
        let (mut client, _h) = spawn_provider(&broker, NODE, &pk);
        let mut buf = bytes::BytesMut::new();
        let lookup = hex('b', 32);
        write_frame(&mut client, &register_frame(&lookup, &pk))
            .await
            .unwrap();
        next(&mut client, &mut buf).await; // ack

        let b = Arc::clone(&broker);
        let l = lookup.clone();
        let confirm = tokio::spawn(async move {
            b.confirm_pairing(&l, &hex('c', 64), "笔记本", &hex('d', 64))
                .await
        });
        let req_id = match next(&mut client, &mut buf).await {
            TunnelFrame::PairConfirm {
                req_id,
                consumer_pubkey,
                consumer_name,
                confirm_mac,
                ..
            } => {
                assert_eq!(consumer_pubkey, hex('c', 64));
                assert_eq!(consumer_name, "笔记本");
                assert_eq!(confirm_mac, hex('d', 64));
                req_id
            }
            other => panic!("{other:?}"),
        };
        write_frame(
            &mut client,
            &TunnelFrame::PairConfirmAck {
                req_id,
                ok: true,
                error: None,
                ack_mac: Some(hex('e', 64)),
            },
        )
        .await
        .unwrap();
        assert_eq!(confirm.await.unwrap(), Ok(hex('e', 64)));
        assert!(
            broker.resolve_pairing(&lookup).await.is_none(),
            "确认成功后这个码就作废了"
        );
        assert_eq!(
            broker
                .confirm_pairing(&lookup, &hex('c', 64), "x", &hex('d', 64))
                .await,
            Err(PairError::NotFound)
        );
    }

    #[tokio::test]
    async fn a_provider_rejection_is_reported_and_keeps_the_code_alive() {
        let broker = Arc::new(EmbeddedBroker::new());
        let pk = hex('1', 64);
        let (mut client, _h) = spawn_provider(&broker, NODE, &pk);
        let mut buf = bytes::BytesMut::new();
        let lookup = hex('b', 32);
        write_frame(&mut client, &register_frame(&lookup, &pk))
            .await
            .unwrap();
        next(&mut client, &mut buf).await;

        let b = Arc::clone(&broker);
        let l = lookup.clone();
        let confirm = tokio::spawn(async move {
            b.confirm_pairing(&l, &hex('c', 64), "x", &hex('d', 64))
                .await
        });
        let TunnelFrame::PairConfirm { req_id, .. } = next(&mut client, &mut buf).await else {
            panic!("应当收到确认")
        };
        write_frame(
            &mut client,
            &TunnelFrame::PairConfirmAck {
                req_id,
                ok: false,
                error: Some("配对码签名不对".into()),
                ack_mac: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            confirm.await.unwrap(),
            Err(PairError::Rejected("配对码签名不对".into()))
        );
        assert!(
            broker.resolve_pairing(&lookup).await.is_some(),
            "被拒绝不该烧掉码，真正的使用方还要用"
        );
    }

    /// 出借方的 `Sealed` 回复原样到达使用方；请求体按大小切帧、末帧带 fin。
    #[tokio::test]
    async fn sealed_bytes_are_relayed_untouched_in_both_directions() {
        let broker = Arc::new(EmbeddedBroker::new());
        let (mut client, _h) = spawn_provider(&broker, NODE, &hex('1', 64));
        let node = NodeId(NODE.into());
        wait_until(|| async { broker.is_provider_online(&node).await }).await;
        let mut buf = bytes::BytesMut::new();

        let body: Vec<u8> = (0..(SEALED_FRAME_BYTES * 2 + 10))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut stream = broker
            .relay_sealed(&node, Bytes::from(body.clone()))
            .await
            .unwrap();

        let mut got = Vec::new();
        let mut frames = 0;
        let stream_id = loop {
            match next(&mut client, &mut buf).await {
                TunnelFrame::Sealed {
                    stream_id,
                    data,
                    fin,
                } => {
                    frames += 1;
                    got.extend_from_slice(&data);
                    if fin {
                        break stream_id;
                    }
                }
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(frames, 3);
        assert_eq!(got, body, "Broker 不能改动一个字节");

        for (data, fin) in [(&b"reply-1"[..], false), (b"reply-2", true)] {
            write_frame(
                &mut client,
                &TunnelFrame::Sealed {
                    stream_id,
                    data: Bytes::copy_from_slice(data),
                    fin,
                },
            )
            .await
            .unwrap();
        }
        assert!(matches!(stream.recv().await, Some(SealedOut::Data(d)) if &d[..] == b"reply-1"));
        assert!(matches!(stream.recv().await, Some(SealedOut::Data(d)) if &d[..] == b"reply-2"));
        assert!(matches!(stream.recv().await, Some(SealedOut::End)));
    }

    #[tokio::test]
    async fn a_pre_encryption_refusal_from_the_provider_reaches_the_consumer() {
        let broker = Arc::new(EmbeddedBroker::new());
        let (mut client, _h) = spawn_provider(&broker, NODE, &hex('1', 64));
        let node = NodeId(NODE.into());
        wait_until(|| async { broker.is_provider_online(&node).await }).await;
        let mut buf = bytes::BytesMut::new();
        let mut stream = broker
            .relay_sealed(&node, Bytes::from_static(b"x"))
            .await
            .unwrap();
        let TunnelFrame::Sealed { stream_id, .. } = next(&mut client, &mut buf).await else {
            panic!()
        };
        write_frame(
            &mut client,
            &TunnelFrame::Error {
                stream_id,
                code: "BAD_REQUEST".into(),
                message: "解不开".into(),
            },
        )
        .await
        .unwrap();
        match stream.recv().await {
            Some(SealedOut::Error { code, message }) => {
                assert_eq!(code, "BAD_REQUEST");
                assert_eq!(message, "解不开");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn dropping_the_stream_tells_the_provider_to_stop_and_frees_the_slot() {
        let broker = Arc::new(EmbeddedBroker::new());
        let (mut client, _h) = spawn_provider(&broker, NODE, &hex('1', 64));
        let node = NodeId(NODE.into());
        wait_until(|| async { broker.is_provider_online(&node).await }).await;
        let mut buf = bytes::BytesMut::new();

        let stream = broker
            .relay_sealed(&node, Bytes::from_static(b"x"))
            .await
            .unwrap();
        let TunnelFrame::Sealed { stream_id, .. } = next(&mut client, &mut buf).await else {
            panic!()
        };
        drop(stream); // 使用方半路断开
        match next(&mut client, &mut buf).await {
            TunnelFrame::Close { stream_id: id, .. } => assert_eq!(id, stream_id),
            other => panic!("期望 Close,实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn one_node_cannot_be_flooded_beyond_its_inflight_cap() {
        let broker = Arc::new(EmbeddedBroker::new());
        let (_client, _h) = spawn_provider(&broker, NODE, &hex('1', 64));
        let node = NodeId(NODE.into());
        wait_until(|| async { broker.is_provider_online(&node).await }).await;

        let mut held = Vec::new();
        for _ in 0..MAX_INFLIGHT_PER_NODE {
            held.push(
                broker
                    .relay_sealed(&node, Bytes::from_static(b"x"))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(
            broker
                .relay_sealed(&node, Bytes::from_static(b"x"))
                .await
                .err(),
            Some(RelayError::Busy)
        );
        // 放掉一路,名额立刻回来。
        held.pop();
        wait_until(|| async {
            broker
                .relay_sealed(&node, Bytes::from_static(b"x"))
                .await
                .is_ok()
        })
        .await;
        assert_eq!(
            broker
                .relay_sealed(&NodeId("node_nobody".into()), Bytes::new())
                .await
                .err(),
            Some(RelayError::Offline)
        );
    }

    #[tokio::test]
    async fn a_provider_that_drops_mid_stream_ends_the_consumers_stream() {
        let broker = Arc::new(EmbeddedBroker::new());
        let (client, handle) = spawn_provider(&broker, NODE, &hex('1', 64));
        let node = NodeId(NODE.into());
        wait_until(|| async { broker.is_provider_online(&node).await }).await;
        let mut stream = broker
            .relay_sealed(&node, Bytes::from_static(b"x"))
            .await
            .unwrap();
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        // 没有 End 就关闭 = 异常中断，由 HTTP 层转成错误事件。
        assert!(stream.recv().await.is_none());
    }

    #[tokio::test]
    async fn multi_use_pairing_code_decrements_remaining_uses_and_is_idempotent_per_consumer() {
        let broker = Arc::new(EmbeddedBroker::new());
        let pk = hex('1', 64);
        let (mut client, _h) = spawn_provider(&broker, NODE, &pk);
        let mut buf = bytes::BytesMut::new();
        let lookup = hex('f', 32);

        // 注册一个可使用 3 次、7 天有效期的团队配对码。
        let seven_days: u64 = 7 * 86_400;
        write_frame(
            &mut client,
            &TunnelFrame::PairRegister {
                lookup_id: lookup.clone(),
                pubkey: pk.clone(),
                device_name: "团队主机".into(),
                channels: vec!["claude".into()],
                models: vec![],
                expires_at: now_secs() + seven_days as i64,
                reg_mac: hex('a', 64),
                max_uses: Some(3),
                ttl_secs: Some(seven_days),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            next(&mut client, &mut buf).await,
            TunnelFrame::PairRegisterAck { ok: true, .. }
        ));

        let rec = broker.resolve_pairing(&lookup).await.unwrap();
        assert_eq!(rec.max_uses, 3);
        assert_eq!(rec.uses_remaining, 3);
        assert_eq!(rec.ttl_secs, seven_days);

        // 模拟 Provider 自动签发回执的辅助任务。
        let provider_responder = tokio::spawn(async move {
            for _ in 0..4 {
                if let TunnelFrame::PairConfirm { req_id, .. } = next(&mut client, &mut buf).await {
                    write_frame(
                        &mut client,
                        &TunnelFrame::PairConfirmAck {
                            req_id,
                            ok: true,
                            error: None,
                            ack_mac: Some(hex('e', 64)),
                        },
                    )
                    .await
                    .unwrap();
                }
            }
            client
        });

        let c1 = hex('a', 64);
        let c2 = hex('b', 64);
        let c3 = hex('c', 64);

        // 第 1 位成员兑换：剩余次数 3 -> 2。
        assert!(broker
            .confirm_pairing(&lookup, &c1, "成员1", &hex('d', 64))
            .await
            .is_ok());
        assert_eq!(
            broker
                .resolve_pairing(&lookup)
                .await
                .unwrap()
                .uses_remaining,
            2
        );

        // 第 1 位成员网络抖动重试同一配对码：幂等成功，不重复扣减，仍为 2！
        assert!(broker
            .confirm_pairing(&lookup, &c1, "成员1", &hex('d', 64))
            .await
            .is_ok());
        assert_eq!(
            broker
                .resolve_pairing(&lookup)
                .await
                .unwrap()
                .uses_remaining,
            2,
            "同一消费方重试不得重复扣减次数"
        );

        // 第 2 位成员兑换：剩余次数 2 -> 1。
        assert!(broker
            .confirm_pairing(&lookup, &c2, "成员2", &hex('d', 64))
            .await
            .is_ok());
        assert_eq!(
            broker
                .resolve_pairing(&lookup)
                .await
                .unwrap()
                .uses_remaining,
            1
        );

        // 第 3 位成员兑换：耗尽最后一次，配对码下架。
        assert!(broker
            .confirm_pairing(&lookup, &c3, "成员3", &hex('d', 64))
            .await
            .is_ok());
        assert!(broker.resolve_pairing(&lookup).await.is_none());

        // 第 4 位成员尝试兑换：返回 NotFound。
        assert_eq!(
            broker
                .confirm_pairing(&lookup, &hex('9', 64), "成员4", &hex('d', 64))
                .await,
            Err(PairError::NotFound)
        );
        let _keep = provider_responder.await.unwrap();
    }

    #[tokio::test]
    async fn online_provider_count_tracks_live_sessions_in_o1() {
        let broker = Arc::new(EmbeddedBroker::new());
        assert_eq!(broker.online_provider_count(), 0);

        let n1 = NodeId("node_1".into());
        let n2 = NodeId("node_2".into());
        let (c1_old, h1_old) = spawn_provider(&broker, "node_1", &hex('1', 64));
        let (c2, h2) = spawn_provider(&broker, "node_2", &hex('2', 64));
        wait_until(|| async {
            broker.is_provider_online(&n1).await && broker.is_provider_online(&n2).await
        })
        .await;
        assert_eq!(broker.online_provider_count(), 2);

        // 同一节点重连顶替旧连接：总数保持 2，旧连接退出也不误减。
        let (c1_new, h1_new) = spawn_provider(&broker, "node_1", &hex('1', 64));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(broker.online_provider_count(), 2);
        drop(c1_old);
        let _ = tokio::time::timeout(Duration::from_secs(3), h1_old).await;
        assert_eq!(broker.online_provider_count(), 2);

        drop(c1_new);
        drop(c2);
        let _ = tokio::time::timeout(Duration::from_secs(3), h1_new).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), h2).await;
        assert_eq!(broker.online_provider_count(), 0);
    }
}
