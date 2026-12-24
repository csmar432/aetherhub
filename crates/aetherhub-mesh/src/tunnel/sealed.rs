//! 出借方处理密文请求：解密、鉴权、执行、加密回复。
//!
//! 隧道对面的 Broker 是不可信的，所以这里只相信密码学：
//! 请求是否来自某个已授权的使用方，由 Noise 握手里的发送方静态公钥决定，不看 Broker 说了什么。

use super::client::MeshInvokeHook;
use crate::e2e::{self, Identity, ReplayCache, ResponseSealer};
use crate::policy::ConcurrencyLimiter;
use crate::protocol::{StreamId, TunnelFrame};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{info, warn};

/// 使用方请求配对确认（已经过 Broker 转交）。
pub struct PairConfirmRequest {
    pub lookup_id: String,
    pub consumer_pubkey: String,
    pub consumer_name: String,
    pub confirm_mac: String,
}

/// `(开放给该设备的通道 id 列表, 开放的模型裸名列表)`。
pub type PeerCatalogResult = Result<(Vec<String>, Vec<String>), (String, String)>;

/// 隧道层需要向出借方本机查询 / 通知的事情。由 `MeshService` 实现。
pub trait ProviderHost: Send + Sync + 'static {
    /// 本机身份。
    fn identity(&self) -> Arc<Identity>;

    /// 一个**已经由握手认证过公钥**的使用方想调用 `channel` / `model`。
    /// 放行返回 `Ok`；拒绝返回 `(错误码, 说明)`，说明会加密后回给对方。
    fn authorize(
        &self,
        sender_pubkey: String,
        channel: String,
        model: String,
    ) -> BoxFuture<'static, Result<(), (String, String)>>;

    /// 使用方确认配对：验证、记入授权名单。成功返回要回给对方的 `ack_mac`。
    fn confirm_pairing(
        &self,
        req: PairConfirmRequest,
    ) -> BoxFuture<'static, Result<String, String>>;

    /// 已认证的使用方同步它当前被授权的通道与模型清单（E2EE 返回 JSON，Broker 看不到）。
    fn peer_catalog(&self, _sender_pubkey: String) -> BoxFuture<'static, PeerCatalogResult> {
        Box::pin(async {
            Err((
                "UNSUPPORTED".to_string(),
                "出借方暂不支持目录同步".to_string(),
            ))
        })
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 一路回复的加密发送端。
struct Emitter {
    sealer: ResponseSealer,
    outbound: mpsc::Sender<TunnelFrame>,
    stream_id: StreamId,
}

impl Emitter {
    async fn start(
        identity: &Identity,
        consumer_pk: &[u8; 32],
        binding: &[u8; 32],
        rid: &str,
        outbound: mpsc::Sender<TunnelFrame>,
        stream_id: StreamId,
    ) -> Result<Self, String> {
        let (sealer, first) =
            e2e::start_response(identity, consumer_pk, binding, rid).map_err(|e| e.to_string())?;
        let me = Self {
            sealer,
            outbound,
            stream_id,
        };
        me.send(first, false).await?;
        Ok(me)
    }

    async fn send(&self, data: Vec<u8>, fin: bool) -> Result<(), String> {
        self.outbound
            .send(TunnelFrame::Sealed {
                stream_id: self.stream_id,
                data: Bytes::from(data),
                fin,
            })
            .await
            .map_err(|_| "隧道已断开".to_string())
    }

    async fn event(&mut self, frame: &TunnelFrame) -> Result<(), String> {
        let json = serde_json::to_vec(frame).map_err(|e| e.to_string())?;
        let sealed = self.sealer.seal_event(&json).map_err(|e| e.to_string())?;
        self.send(sealed, false).await
    }

    async fn finish(mut self) -> Result<(), String> {
        let end = self.sealer.seal_end().map_err(|e| e.to_string())?;
        self.send(end, true).await
    }

    /// 拒绝：把原因加密回给对方，然后收尾。
    async fn refuse(mut self, code: &str, message: String) {
        let stream_id = self.stream_id;
        let err = TunnelFrame::Error {
            stream_id,
            code: code.to_string(),
            message,
        };
        if self.event(&err).await.is_ok() {
            let _ = self.finish().await;
        }
    }
}

/// 在 Broker 面前能说的话：只有错误码和一句不含用户内容的说明。
async fn plain_error(
    outbound: &mpsc::Sender<TunnelFrame>,
    stream_id: StreamId,
    code: &str,
    msg: String,
) {
    let _ = outbound
        .send(TunnelFrame::Error {
            stream_id,
            code: code.to_string(),
            message: msg,
        })
        .await;
}

/// 钩子任务随回复任务一起结束：使用方走了 / 隧道断了，就别再替他烧上游的额度。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct ServeCtx {
    pub host: Arc<dyn ProviderHost>,
    pub limiter: Arc<ConcurrencyLimiter>,
    pub replay: Arc<Mutex<ReplayCache>>,
    pub hook: Option<MeshInvokeHook>,
}

/// 处理一份完整收到的密文请求。
pub(crate) async fn serve(
    ctx: ServeCtx,
    stream_id: StreamId,
    data: Vec<u8>,
    outbound: mpsc::Sender<TunnelFrame>,
) {
    let identity = ctx.host.identity();
    let now = now_secs();

    // 1. 解密。解不开 = 不是发给我的 / 被改过 / 时间不对：此时不知道对方是谁，只能明文报个错误码。
    let opened = match e2e::open_request(&identity, &data, now) {
        Ok(o) => o,
        Err(e) => {
            warn!(stream_id, "密文请求无法解开: {e}");
            let code = match e {
                e2e::E2eError::ClockSkew => "CLOCK_SKEW",
                _ => "BAD_REQUEST",
            };
            plain_error(&outbound, stream_id, code, e.to_string()).await;
            return;
        }
    };
    let sender_hex = e2e::to_hex(&opened.sender);
    let channel = opened.header.channel.clone();
    let model = opened.header.model.clone();

    // 2. 从这里起对方的公钥是认证过的，回复可以加密。
    let mut emitter = match Emitter::start(
        &identity,
        &opened.sender,
        &opened.binding,
        &opened.header.rid,
        outbound.clone(),
        stream_id,
    )
    .await
    {
        Ok(e) => e,
        Err(msg) => {
            warn!(stream_id, "无法开始加密回复: {msg}");
            return;
        }
    };

    // 3. 内置目录同步信道（`_mesh_catalog`）：只认使用方已授权公钥，回传它当前被授权的通道与模型 JSON。
    if channel == "_mesh_catalog" {
        match ctx.host.peer_catalog(sender_hex).await {
            Ok((channels, models)) => {
                let fresh = ctx
                    .replay
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .check_and_insert(&opened.binding, now);
                if !fresh {
                    emitter
                        .refuse("REPLAY", "这个请求已经处理过了".to_string())
                        .await;
                    return;
                }
                let catalog_json = serde_json::json!({
                    "channels": channels,
                    "models": models,
                })
                .to_string();
                let delta = TunnelFrame::Delta {
                    stream_id,
                    text: catalog_json,
                    is_thinking: false,
                };
                if emitter.event(&delta).await.is_ok() {
                    let finish = TunnelFrame::Finish {
                        stream_id,
                        total_tokens: None,
                        finish_reason: Some("stop".to_string()),
                        tool_calls: None,
                        thinking_signature: None,
                    };
                    let _ = emitter.event(&finish).await;
                    let _ = emitter.finish().await;
                }
            }
            Err((code, message)) => {
                emitter.refuse(&code, message).await;
            }
        }
        return;
    }

    // 4. 授权：这把公钥是不是我亲手授权过的设备，能不能用这个通道和模型。
    if let Err((code, message)) = ctx
        .host
        .authorize(sender_hex.clone(), channel.clone(), model.clone())
        .await
    {
        info!(stream_id, %channel, "拒绝一个外部请求: {code}");
        emitter.refuse(&code, message).await;
        return;
    }

    // 4. 防重放。放在授权之后：没授权的垃圾请求填不满缓存。
    let fresh = ctx
        .replay
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .check_and_insert(&opened.binding, now);
    if !fresh {
        warn!(stream_id, "拒绝一个重放的请求");
        emitter
            .refuse("REPLAY", "这个请求已经处理过了".to_string())
            .await;
        return;
    }

    // 5. 并发上限：保护出借方的号不被一次打满。
    let guard = match ctx.limiter.try_acquire(&channel) {
        Ok(g) => g,
        Err(reason) => {
            emitter
                .refuse("CONCURRENCY_LIMIT", reason.to_string())
                .await;
            return;
        }
    };

    let Some(hook) = ctx.hook else {
        emitter
            .refuse("NOT_READY", "出借方的网关尚未就绪，请稍后重试".to_string())
            .await;
        return;
    };
    let payload_json = match String::from_utf8(opened.body) {
        Ok(s) => s,
        Err(_) => {
            emitter
                .refuse("BAD_REQUEST", "请求体不是合法文本".to_string())
                .await;
            return;
        }
    };

    // 6. 执行，并把钩子产出的事件逐个加密回传。
    let (ev_tx, mut ev_rx) = mpsc::channel::<TunnelFrame>(4096);
    let hook_tx = ev_tx.clone();
    let hook_task = AbortOnDrop(tokio::spawn(async move {
        let _guard = guard; // 名额在执行结束（或被中止）时归还
        if let Err(e) = hook(channel, model, payload_json, hook_tx.clone(), stream_id).await {
            let _ = hook_tx
                .send(TunnelFrame::Error {
                    stream_id,
                    code: "INVOKE_FAILED".to_string(),
                    message: e,
                })
                .await;
        }
    }));
    drop(ev_tx);

    let mut terminal = false;
    while let Some(frame) = ev_rx.recv().await {
        // 终止帧之后的一切都丢掉：钩子失败时常常先发一个 Error 再返回 Err，别回给对方两遍。
        if terminal {
            continue;
        }
        let is_terminal = matches!(
            frame,
            TunnelFrame::Finish { .. } | TunnelFrame::Error { .. }
        );
        if matches!(
            frame,
            TunnelFrame::Delta { .. } | TunnelFrame::Finish { .. } | TunnelFrame::Error { .. }
        ) {
            if emitter.event(&frame).await.is_err() {
                return; // 隧道没了，hook_task 随之中止
            }
            terminal = is_terminal;
        }
    }
    drop(hook_task);

    if !terminal {
        // 钩子正常返回却没送出收尾帧：回复是不完整的，不能让对方当成成功。
        let _ = emitter
            .event(&TunnelFrame::Error {
                stream_id,
                code: "INCOMPLETE".to_string(),
                message: "出借方没有给出完整的回复".to_string(),
            })
            .await;
    }
    let _ = emitter.finish().await;
}
