//! 整条链路的集成测试：真的 Broker、真的出借方与使用方 `MeshService`、真的 HTTP 与 TCP。
//!
//! 重点验证 Mesh 的安全承诺：Broker 看不到内容、换不掉公钥、不能代替任何人调用通道；
//! 配对码只能用一次；撤销立即生效。

use aetherhub_mesh::broker::server::{start, BrokerConfig, RunningBroker};
use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::tunnel::client::MeshInvokeHook;
use aetherhub_mesh::{HostChannel, MeshConfig, MeshService};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const SECRET_PROMPT: &str = "绝密提示词-7f3a91c2";
const SECRET_REPLY: &str = "绝密回复-b84e0d55";

struct Net {
    broker: RunningBroker,
}

impl Net {
    /// 默认的部署形态：只有 HTTP 一个入口，出借隧道经 HTTP 升级建立。
    async fn new() -> Self {
        Self::start(false).await
    }

    /// 额外开着独立的裸 TCP 隧道端口（可选的老路）。
    async fn with_standalone_port() -> Self {
        Self::start(true).await
    }

    async fn start(standalone: bool) -> Self {
        let broker = start(BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            tunnel_addr: standalone.then(|| "127.0.0.1:0".parse().unwrap()),
            tls: None,
            // 只有开了独立端口，“明文隧道”才有意义。
            allow_plaintext_tunnel: standalone,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: Duration::from_secs(60),
        })
        .await
        .unwrap();
        Self { broker }
    }

    /// 指向 `http` 这个地址（可以是 Broker 本身，也可以是中间的代理）。
    fn config_via(&self, name: &str, http: SocketAddr) -> MeshConfig {
        MeshConfig {
            broker_url: format!("http://{http}"),
            tunnel_port: None,
            device_name: name.to_string(),
            ..MeshConfig::default()
        }
    }

    fn config(&self, name: &str) -> MeshConfig {
        self.config_via(name, self.broker.http_addr)
    }

    /// 出借方改连独立的隧道端口。
    fn config_standalone(&self, name: &str) -> MeshConfig {
        let mut cfg = self.config(name);
        cfg.tunnel_port = Some(
            self.broker
                .tunnel_addr
                .expect("这个 Net 没有开独立端口")
                .port(),
        );
        cfg
    }
}

fn host_channel(id: &str, enabled: bool, limit: usize, models: &[&str]) -> HostChannel {
    HostChannel {
        channel_id: id.to_string(),
        label: id.to_string(),
        tier: "tier1_local".to_string(),
        enabled,
        max_concurrency: limit,
        allowed_models: models.iter().map(|m| m.to_string()).collect(),
    }
}

/// 回显钩子：把收到的提示词原样带进回复，证明出借方真的拿到了明文。
fn echo_hook() -> MeshInvokeHook {
    Arc::new(|channel, model, payload, tx, stream_id| {
        Box::pin(async move {
            let v: serde_json::Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
            let prompt = v["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let _ = tx
                .send(TunnelFrame::Delta {
                    stream_id,
                    text: format!("[{channel}/{model}] {prompt} → {SECRET_REPLY}"),
                    is_thinking: false,
                })
                .await;
            let _ = tx
                .send(TunnelFrame::Finish {
                    stream_id,
                    total_tokens: Some(7),
                    finish_reason: Some("stop".into()),
                    tool_calls: None,
                    thinking_signature: None,
                })
                .await;
            Ok(())
        })
    })
}

async fn wait_connected(svc: &MeshService) {
    for _ in 0..300 {
        if svc.get_status().await.connected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "出借隧道没有连上: {:?}",
        svc.get_status().await.tunnel_error
    );
}

async fn provider_with(cfg: MeshConfig, channels: &[(&str, usize, &[&str])]) -> MeshService {
    let svc = MeshService::new(cfg);
    for (id, limit, models) in channels {
        svc.update_host_channel(host_channel(id, true, *limit, models))
            .await;
    }
    svc.set_invoke_hook(Some(echo_hook()));
    wait_connected(&svc).await;
    svc
}

async fn provider(net: &Net, name: &str) -> MeshService {
    provider_with(net.config(name), &[("claude", 4, &["claude-sonnet-5"])]).await
}

fn payload(prompt: &str) -> String {
    serde_json::json!({ "model": "x", "messages": [{ "role": "user", "content": prompt }] })
        .to_string()
}

async fn collect(mut rx: mpsc::Receiver<TunnelFrame>) -> Vec<TunnelFrame> {
    let mut out = Vec::new();
    while let Some(f) = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("等回复超时")
    {
        out.push(f);
    }
    out
}

async fn call(
    consumer: &MeshService,
    provider_node: &str,
    channel: &str,
    model: &str,
    prompt: &str,
) -> Result<Vec<TunnelFrame>, String> {
    let rx = consumer
        .invoke_remote(provider_node, channel, model, payload(prompt))
        .await?;
    Ok(collect(rx).await)
}

fn error_code(frames: &[TunnelFrame]) -> Option<String> {
    frames.iter().find_map(|f| match f {
        TunnelFrame::Error { code, .. } => Some(code.clone()),
        _ => None,
    })
}

fn text_of(frames: &[TunnelFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match f {
            TunnelFrame::Delta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// 配对并返回使用方这边记下的出借方节点 id。
async fn pair(provider: &MeshService, consumer: &MeshService) -> String {
    let code = provider.generate_pairing_code().await.unwrap().code;
    consumer.pair_device(&code, None).await.unwrap().node_id
}

// ───────────────────────── 正常流程 ─────────────────────────

#[tokio::test]
async fn pairing_then_chatting_works_end_to_end() {
    let net = Net::new().await;
    let p = provider(&net, "家里的台式机").await;
    let c = MeshService::new(net.config("笔记本"));

    let code = p.generate_pairing_code().await.unwrap();
    assert!(code.code.starts_with("NX-") && code.code.len() == "NX-XXXX-XXXX-XXXX-XXXX".len());
    assert!(p.get_status().await.pairing_code.is_some());

    let peer = c.pair_device(&code.code, None).await.unwrap();
    assert_eq!(peer.node_id, p.get_status().await.node_id);
    assert_eq!(peer.device_name, "家里的台式机");
    assert_eq!(peer.shared_channels, vec!["claude".to_string()]);
    assert_eq!(peer.remote_models, vec!["claude-sonnet-5".to_string()]);
    assert!(!peer.is_self);
    assert_eq!(peer.latency_ms, 0, "没量过就不编延迟");
    assert_eq!(
        peer.fingerprint,
        p.fingerprint(),
        "使用方记下的指纹就是出借方的"
    );

    // 出借方的授权名单里出现了使用方，指纹对得上。
    let status = p.get_status().await;
    assert_eq!(status.authorized_peers.len(), 1);
    assert_eq!(status.authorized_peers[0].device_name, "笔记本");
    assert_eq!(status.authorized_peers[0].fingerprint, c.fingerprint());
    assert_eq!(
        status.authorized_peers[0].channels,
        vec!["claude".to_string()]
    );
    assert!(status.pairing_code.is_none(), "码用过一次就从界面上消失");
    assert!(
        !status.tunnel_encrypted,
        "测试里的隧道是本机明文的，状态要如实说"
    );

    let frames = call(&c, &peer.node_id, "claude", "claude-sonnet-5", "你好")
        .await
        .unwrap();
    assert_eq!(
        text_of(&frames),
        format!("[claude/claude-sonnet-5] 你好 → {SECRET_REPLY}")
    );
    assert!(matches!(
        frames.last(),
        Some(TunnelFrame::Finish {
            total_tokens: Some(7),
            ..
        })
    ));
    assert_eq!(error_code(&frames), None);
}

#[tokio::test]
async fn the_optional_standalone_tunnel_port_still_carries_the_whole_flow() {
    let net = Net::with_standalone_port().await;
    let p = provider_with(
        net.config_standalone("独立端口的出借方"),
        &[("claude", 4, &["claude-sonnet-5"])],
    )
    .await;
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;
    let frames = call(&c, &node, "claude", "claude-sonnet-5", "你好")
        .await
        .unwrap();
    assert_eq!(
        text_of(&frames),
        format!("[claude/claude-sonnet-5] 你好 → {SECRET_REPLY}")
    );
    assert_eq!(error_code(&frames), None);
}

#[tokio::test]
async fn a_large_prompt_and_a_long_streamed_reply_cross_intact() {
    let net = Net::new().await;
    let p = provider_with(net.config("p"), &[("claude", 4, &["claude-sonnet-5"])]).await;
    // 钩子：回显提示词的哈希与长度，并分 400 段流式回复。
    p.set_invoke_hook(Some(Arc::new(|_c, _m, payload, tx, stream_id| {
        Box::pin(async move {
            let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
            let prompt = v["messages"][0]["content"].as_str().unwrap().to_string();
            let sum: u64 = prompt.bytes().map(u64::from).sum();
            for i in 0..400 {
                let _ = tx
                    .send(TunnelFrame::Delta {
                        stream_id,
                        text: format!("{i},"),
                        is_thinking: false,
                    })
                    .await;
            }
            let _ = tx
                .send(TunnelFrame::Delta {
                    stream_id,
                    text: format!("len={} sum={sum}", prompt.len()),
                    is_thinking: false,
                })
                .await;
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
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;

    let prompt: String = (0..1_500_000)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect();
    let sum: u64 = prompt.bytes().map(u64::from).sum();
    let frames = call(&c, &node, "claude", "claude-sonnet-5", &prompt)
        .await
        .unwrap();
    let text = text_of(&frames);
    assert!(text.starts_with("0,1,2,3,"));
    assert!(
        text.ends_with(&format!("len={} sum={sum}", prompt.len())),
        "出借方收到的提示词必须一字不差"
    );
    assert!(matches!(frames.last(), Some(TunnelFrame::Finish { .. })));
}

#[tokio::test]
async fn tool_calls_and_thinking_survive_the_sealed_hop() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    p.set_invoke_hook(Some(Arc::new(|_c, _m, _p, tx, stream_id| {
        Box::pin(async move {
            let _ = tx
                .send(TunnelFrame::Delta {
                    stream_id,
                    text: "想一想".into(),
                    is_thinking: true,
                })
                .await;
            let _ = tx
                .send(TunnelFrame::Finish {
                    stream_id,
                    total_tokens: Some(42),
                    finish_reason: Some("tool_use".into()),
                    tool_calls: Some(vec![aetherhub_mesh::protocol::ToolCallWire {
                        id: "call_1".into(),
                        name: "bash".into(),
                        arguments: "x".repeat(200_000), // 大参数：会被分片
                    }]),
                    thinking_signature: Some("sig_abc".into()),
                })
                .await;
            Ok(())
        })
    })));
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;
    let frames = call(&c, &node, "claude", "claude-sonnet-5", "跑一下")
        .await
        .unwrap();
    match &frames[..] {
        [TunnelFrame::Delta {
            is_thinking: true,
            text,
            ..
        }, TunnelFrame::Finish {
            tool_calls: Some(tc),
            thinking_signature,
            finish_reason,
            ..
        }] => {
            assert_eq!(text, "想一想");
            assert_eq!(tc[0].name, "bash");
            assert_eq!(tc[0].arguments.len(), 200_000);
            assert_eq!(thinking_signature.as_deref(), Some("sig_abc"));
            assert_eq!(finish_reason.as_deref(), Some("tool_use"));
        }
        other => panic!("{other:?}"),
    }
}

// ───────────────────────── Broker 看不到什么 ─────────────────────────

/// 一个转发并记录全部字节的 TCP 代理——相当于站在 Broker 的位置上看线路。
async fn tap(target: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    async fn pump(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        rec: Arc<Mutex<Vec<u8>>>,
    ) {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match from.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    rec.lock().unwrap().extend_from_slice(&buf[..n]);
                    if to.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to.shutdown().await;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let rec = Arc::new(Mutex::new(Vec::new()));
    let r = Arc::clone(&rec);
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let rec = Arc::clone(&r);
            tokio::spawn(async move {
                let Ok(outbound) = TcpStream::connect(target).await else {
                    return;
                };
                let (ri, wi) = inbound.into_split();
                let (ro, wo) = outbound.into_split();
                tokio::spawn(pump(ri, wo, Arc::clone(&rec)));
                tokio::spawn(pump(ro, wi, rec));
            });
        }
    });
    (addr, rec)
}

#[tokio::test]
async fn the_broker_sees_only_ciphertext_never_the_prompt_the_reply_or_the_pairing_code() {
    let net = Net::new().await;
    // 出借方和使用方各经一个嗅探器连 Broker 的 HTTP 端口：一个录隧道（升级后的长连接），一个录中继。
    let (tunnel_tap, tunnel_wire) = tap(net.broker.http_addr).await;
    let (http_tap, http_wire) = tap(net.broker.http_addr).await;

    let p = provider_with(
        net.config_via("p", tunnel_tap),
        &[("claude", 4, &["claude-sonnet-5"])],
    )
    .await;
    let c = MeshService::new(net.config_via("c", http_tap));
    let code = p.generate_pairing_code().await.unwrap().code;
    let node = c.pair_device(&code, None).await.unwrap().node_id;

    let frames = call(&c, &node, "claude", "claude-sonnet-5", SECRET_PROMPT)
        .await
        .unwrap();
    assert!(
        text_of(&frames).contains(SECRET_PROMPT),
        "出借方必须拿到了明文提示词，否则下面的断言没有意义"
    );
    assert!(text_of(&frames).contains(SECRET_REPLY));

    let tunnel = String::from_utf8_lossy(&tunnel_wire.lock().unwrap()).into_owned();
    let http = String::from_utf8_lossy(&http_wire.lock().unwrap()).into_owned();
    // 配对码去掉前缀与连字符后的 16 位秘密。
    let secret = code.replace('-', "");
    let secret = secret.strip_prefix("NX").unwrap();
    assert_eq!(secret.len(), 16);

    for (name, wire) in [("出借隧道", &tunnel), ("HTTP", &http)] {
        assert!(wire.len() > 1000, "{name} 上应当有流量");
        for hidden in [
            SECRET_PROMPT,
            SECRET_REPLY,
            "messages",    // 请求体的结构
            "is_thinking", // 回复事件的结构
            "total_tokens",
            secret, // 配对码本身
            code.as_str(),
        ] {
            assert!(!wire.contains(hidden), "{name} 的线上不该出现 {hidden:?}");
        }
    }
    // 对照：Broker 本来就要知道的元数据确实在线上（说明嗅探器是有效的）。
    assert!(
        tunnel.contains("GET /v2/mesh/tunnel"),
        "隧道是经 HTTP 升级建立的"
    );
    assert!(tunnel.contains("pair_register"));
    assert!(http.contains("/v2/mesh/relay/"));
}

/// 恶意 Broker：转发一切，但把解析配对码的响应里的出借方公钥换成攻击者自己的。
async fn key_swapping_proxy(real_http: SocketAddr, attacker_pk: String) -> SocketAddr {
    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};

    #[derive(Clone)]
    struct St {
        real: SocketAddr,
        pk: String,
    }
    async fn resolve(
        State(st): State<St>,
        Json(body): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let mut v: serde_json::Value = reqwest::Client::new()
            .post(format!("http://{}/v2/mesh/pair/resolve", st.real))
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // 连 node_id 一起换成攻击者公钥对应的，让“id 是公钥哈希”这一条检查也过得去。
        let pk = e2e_hex(&st.pk);
        v["node_id"] = aetherhub_mesh::e2e::node_id_of(&pk).into();
        v["pubkey"] = st.pk.clone().into();
        Json(v)
    }
    fn e2e_hex(s: &str) -> Vec<u8> {
        aetherhub_mesh::e2e::from_hex(s).unwrap()
    }
    let app = Router::new()
        .route("/v2/mesh/pair/resolve", post(resolve))
        .with_state(St {
            real: real_http,
            pk: attacker_pk,
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[tokio::test]
async fn a_broker_that_swaps_the_providers_key_is_caught_during_pairing() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let attacker = aetherhub_mesh::e2e::Identity::generate().unwrap();
    let evil = key_swapping_proxy(net.broker.http_addr, attacker.public_hex()).await;
    let c = MeshService::new(net.config_via("c", evil));

    let code = p.generate_pairing_code().await.unwrap().code;
    let err = c.pair_device(&code, None).await.unwrap_err();
    assert!(err.contains("签名对不上"), "{err}");
    assert!(
        c.get_status().await.peers.is_empty(),
        "换了钥匙的配对不能被保存"
    );
    assert!(
        p.get_status().await.authorized_peers.is_empty(),
        "使用方没有走到确认那一步，出借方不该授权任何人"
    );
    // 而同一个码经由诚实的 Broker 仍然能配对成功——码没被烧掉。
    let honest = MeshService::new(net.config("c2"));
    assert!(honest.pair_device(&code, None).await.is_ok());
}

/// 恶意 Broker：配对原样放行，但把中继回复截断（只留前两个事件，丢掉其余包括结束标记）。
async fn truncating_proxy(real_http: SocketAddr) -> SocketAddr {
    use axum::body::Bytes;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;

    async fn pass(
        State(real): State<SocketAddr>,
        Path(op): Path<String>,
        body: Bytes,
    ) -> impl IntoResponse {
        let r = reqwest::Client::new()
            .post(format!("http://{real}/v2/mesh/pair/{op}"))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = StatusCode::from_u16(r.status().as_u16()).unwrap();
        (
            status,
            [("content-type", "application/json")],
            r.text().await.unwrap(),
        )
    }
    async fn relay(
        State(real): State<SocketAddr>,
        Path(node): Path<String>,
        body: Bytes,
    ) -> impl IntoResponse {
        let text = reqwest::Client::new()
            .post(format!("http://{real}/v2/mesh/relay/{node}"))
            .body(body)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let cut: String = text.split("\n\n").take(2).collect::<Vec<_>>().join("\n\n") + "\n\n";
        (StatusCode::OK, [("content-type", "text/event-stream")], cut)
    }
    let app = Router::new()
        .route("/v2/mesh/pair/{op}", post(pass))
        .route("/v2/mesh/relay/{node}", post(relay))
        .with_state(real_http);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[tokio::test]
async fn a_reply_cut_short_by_the_broker_is_an_error_not_a_success() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let evil = truncating_proxy(net.broker.http_addr).await;
    let c = MeshService::new(net.config_via("c", evil));
    let node = pair(&p, &c).await;

    let frames = call(&c, &node, "claude", "claude-sonnet-5", "你好")
        .await
        .unwrap();
    assert!(
        matches!(frames.first(), Some(TunnelFrame::Delta { .. })),
        "{frames:?}"
    );
    assert_eq!(
        error_code(&frames).as_deref(),
        Some("TRUNCATED"),
        "被截断的回复必须以错误收尾，不能当成完整的成功"
    );
}

// ───────────────────────── 配对 ─────────────────────────

#[tokio::test]
async fn wrong_garbled_and_reused_codes_never_pair() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let c1 = MeshService::new(net.config("c1"));
    let c2 = MeshService::new(net.config("c2"));

    // 格式不对 / 旧版短码。
    for bad in ["", "NX-8839", "NX-ABCD-EFGH", "hello world"] {
        let err = c1.pair_device(bad, None).await.unwrap_err();
        assert!(err.contains("格式不对"), "{bad:?}: {err}");
    }
    // 格式对、但根本没人登记过。
    let err = c1
        .pair_device("NX-2222-3333-4444-5555", None)
        .await
        .unwrap_err();
    assert!(err.contains("不存在或已过期"), "{err}");
    assert!(p.get_status().await.authorized_peers.is_empty());

    // 真码只能用一次。
    let code = p.generate_pairing_code().await.unwrap().code;
    assert!(c1.pair_device(&code, None).await.is_ok());
    let err = c2.pair_device(&code, None).await.unwrap_err();
    assert!(
        err.contains("不存在或已过期") || err.contains("失效"),
        "{err}"
    );
    assert_eq!(p.get_status().await.authorized_peers.len(), 1);
    assert!(c2.get_status().await.peers.is_empty());

    // 输错一位的码也不行（不会“差不多就配上”）。
    let code = p.generate_pairing_code().await.unwrap().code;
    let mut typo: Vec<char> = code.chars().collect();
    let last = typo.len() - 1;
    typo[last] = if typo[last] == 'Z' { 'Y' } else { 'Z' };
    let typo: String = typo.into_iter().collect();
    assert!(c2.pair_device(&typo, None).await.is_err());
    // 输对的人照样能配。
    assert!(c2.pair_device(&code, None).await.is_ok());
}

#[tokio::test]
async fn pairing_requires_an_open_channel_and_a_connected_tunnel() {
    let net = Net::new().await;
    let idle = MeshService::new(net.config("idle"));
    let err = idle.generate_pairing_code().await.unwrap_err();
    assert!(err.contains("出借"), "{err}");

    // Broker 连不上：不给用户展示一个没登记的码，并说清楚为什么。
    let mut cfg = net.config("lonely");
    cfg.broker_url = "http://127.0.0.1:1".to_string();
    let lonely = MeshService::new(cfg);
    lonely
        .update_host_channel(host_channel("claude", true, 1, &["m"]))
        .await;
    let started = std::time::Instant::now();
    let err = lonely.generate_pairing_code().await.unwrap_err();
    assert!(err.contains("隧道"), "{err}");
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(lonely.get_status().await.pairing_code.is_none());
    let st = lonely.get_status().await;
    assert!(!st.connected);
    assert!(st.tunnel_error.is_some(), "界面要能显示为什么连不上");
}

#[tokio::test]
async fn pairing_with_yourself_is_a_loopback_that_needs_no_broker_round_trip() {
    let net = Net::new().await;
    let p = provider(&net, "我的电脑").await;
    let code = p.generate_pairing_code().await.unwrap().code;
    let peer = p.pair_device(&code, None).await.unwrap();
    assert!(peer.is_self);
    assert_eq!(peer.node_id, p.get_status().await.node_id);
    assert_eq!(peer.remote_models, vec!["claude-sonnet-5".to_string()]);
    assert!(
        p.get_status().await.authorized_peers.is_empty(),
        "自己不需要授权自己"
    );
    // 自配之后码立刻作废，别人拿不到。
    let other = MeshService::new(net.config("other"));
    assert!(other.pair_device(&code, None).await.is_err());
}

// ───────────────────────── 授权 ─────────────────────────

#[tokio::test]
async fn revoking_a_device_cuts_it_off_on_its_very_next_request() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;
    assert!(error_code(
        &call(&c, &node, "claude", "claude-sonnet-5", "hi")
            .await
            .unwrap()
    )
    .is_none());

    let pubkey = p.get_status().await.authorized_peers[0].pubkey.clone();
    assert!(p.revoke_authorized_peer(&pubkey).await);
    assert!(
        !p.revoke_authorized_peer(&pubkey).await,
        "再撤销一次是 no-op"
    );

    let frames = call(&c, &node, "claude", "claude-sonnet-5", "hi")
        .await
        .unwrap();
    assert_eq!(error_code(&frames).as_deref(), Some("UNAUTHORIZED"));
    assert!(!text_of(&frames).contains(SECRET_REPLY));

    // 重新配对（新码）之后恢复。
    let code = p.generate_pairing_code().await.unwrap().code;
    c.pair_device(&code, None).await.unwrap();
    assert!(error_code(
        &call(&c, &node, "claude", "claude-sonnet-5", "hi")
            .await
            .unwrap()
    )
    .is_none());
}

#[tokio::test]
async fn only_the_channels_and_models_the_lender_opened_are_reachable() {
    let net = Net::new().await;
    let p = provider_with(
        net.config("p"),
        &[
            ("claude", 4, &["claude-sonnet-5"]),
            ("chatgpt", 4, &["gpt-6.1-sol"]),
        ],
    )
    .await;
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;

    // 通道 + 模型都开放：通。
    assert!(error_code(
        &call(&c, &node, "chatgpt", "gpt-6.1-sol", "hi")
            .await
            .unwrap()
    )
    .is_none());
    // 模型没开放（后缀碰巧相同也不行）。
    for m in ["gpt-6", "my-gpt-6.1-sol", "claude-opus-5"] {
        let f = call(&c, &node, "chatgpt", m, "hi").await.unwrap();
        assert_eq!(error_code(&f).as_deref(), Some("FORBIDDEN"), "{m}");
    }
    // 没开放过的通道。
    let f = call(&c, &node, "grok", "grok-4.7", "hi").await.unwrap();
    assert_eq!(error_code(&f).as_deref(), Some("CHANNEL_DENIED"));

    // 出借方事后关掉一条通道：马上生效。
    p.update_host_channel(host_channel("chatgpt", false, 4, &["gpt-6.1-sol"]))
        .await;
    let f = call(&c, &node, "chatgpt", "gpt-6.1-sol", "hi")
        .await
        .unwrap();
    assert_eq!(error_code(&f).as_deref(), Some("FORBIDDEN"));

    // 配对之后才新开的通道，对已配对的设备不自动放开（需要重新配对）。
    p.update_host_channel(host_channel("grok", true, 4, &["grok-4.7"]))
        .await;
    let f = call(&c, &node, "grok", "grok-4.7", "hi").await.unwrap();
    assert_eq!(error_code(&f).as_deref(), Some("CHANNEL_DENIED"));
}

#[tokio::test]
async fn a_device_that_was_never_paired_cannot_use_a_known_node_id() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let paired = MeshService::new(net.config("paired"));
    let node = pair(&p, &paired).await;

    // 陌生设备知道出借方的 node_id 与公钥（都不是秘密），手工塞进自己的配对表。
    let mut cfg = net.config("stranger");
    cfg.peers = paired.get_status().await.peers;
    let stranger = MeshService::new(cfg);
    let f = call(&stranger, &node, "claude", "claude-sonnet-5", SECRET_PROMPT)
        .await
        .unwrap();
    assert_eq!(error_code(&f).as_deref(), Some("UNAUTHORIZED"));
    assert!(!text_of(&f).contains(SECRET_REPLY));
}

#[tokio::test]
async fn the_per_channel_concurrency_limit_protects_the_lenders_account() {
    let net = Net::new().await;
    let p = provider_with(net.config("p"), &[("claude", 1, &["claude-sonnet-5"])]).await;
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    p.set_invoke_hook(Some(Arc::new(move |_c, _m, _p, tx, stream_id| {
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
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;

    let first = c
        .invoke_remote(&node, "claude", "claude-sonnet-5", payload("a"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = call(&c, &node, "claude", "claude-sonnet-5", "b")
        .await
        .unwrap();
    assert_eq!(error_code(&second).as_deref(), Some("CONCURRENCY_LIMIT"));

    let _ = release_tx.send(true);
    let done = collect(first).await;
    assert!(matches!(done.last(), Some(TunnelFrame::Finish { .. })));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(p.get_status().await.metrics.active_connections, 0);
}

#[tokio::test]
async fn an_offline_lender_is_reported_clearly() {
    let net = Net::new().await;
    let p = provider(&net, "p").await;
    let c = MeshService::new(net.config("c"));
    let node = pair(&p, &c).await;

    // 出借方下线。
    p.set_sharing_enabled(false).await;
    for _ in 0..100 {
        if !net
            .broker
            .broker
            .is_provider_online(&aetherhub_mesh::NodeId(node.clone()))
            .await
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let err = c
        .invoke_remote(&node, "claude", "claude-sonnet-5", payload("hi"))
        .await
        .expect_err("出借方离线必须是明确的错误");
    assert!(err.contains("离线"), "{err}");
}

// ───────────────────────── 版本兼容 ─────────────────────────

#[tokio::test]
async fn a_new_client_against_an_old_broker_says_the_broker_is_outdated() {
    use axum::routing::get;
    use axum::Router;
    // 旧版 Broker：只有 v1 的健康检查与明文接口，没有 /v2。
    let app = Router::new().route(
        "/v1/mesh/health",
        get(|| async { axum::Json(serde_json::json!({"status":"ok","version":"1.0.0"})) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let c = MeshService::new(MeshConfig {
        broker_url: format!("http://{addr}"),
        ..MeshConfig::default()
    });
    let err = c
        .pair_device("NX-2222-3333-4444-5555", None)
        .await
        .unwrap_err();
    assert!(
        err.contains("版本过旧"),
        "不能把它说成“配对码不存在”：{err}"
    );
}

/// 一个对隧道升级请求固定回某个状态码（和头）的假 Broker。
async fn stub_tunnel_endpoint(
    status: u16,
    headers: &'static [(&'static str, &'static str)],
) -> SocketAddr {
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;
    let app = Router::new().route(
        aetherhub_mesh::protocol::TUNNEL_UPGRADE_PATH,
        get(move || async move {
            let mut r = axum::response::Response::new(axum::body::Body::empty());
            *r.status_mut() = StatusCode::from_u16(status).unwrap();
            for (k, v) in headers {
                r.headers_mut().insert(
                    axum::http::HeaderName::from_static(k),
                    axum::http::HeaderValue::from_static(v),
                );
            }
            r
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[tokio::test]
async fn a_tunnel_upgrade_that_goes_wrong_is_explained_in_plain_language() {
    use aetherhub_mesh::broker::client::{open_tunnel, tunnel_http_client};
    let client = tunnel_http_client().unwrap();
    let cases: [(u16, &str); 6] = [
        (404, "版本过旧"), // 旧版 Broker 根本没有这条路由
        (426, "Upgrade"),  // 中间的代理把升级头吞了
        (429, "频繁"),
        (502, "暂时不可用"),
        (504, "暂时不可用"),
        (200, "拒绝"), // 别的东西在冒充 Broker
    ];
    for (status, expect) in cases {
        let addr = stub_tunnel_endpoint(status, &[]).await;
        let err = open_tunnel(&client, &format!("http://{addr}"))
            .await
            .expect_err("不是 101 就不能算连上");
        assert!(err.contains(expect), "HTTP {status}：{err}");
    }
    // 同意升级，但协议不是我们的（比如误连了一个 WebSocket 服务）。
    let addr =
        stub_tunnel_endpoint(101, &[("connection", "upgrade"), ("upgrade", "websocket")]).await;
    let err = open_tunnel(&client, &format!("http://{addr}"))
        .await
        .expect_err("协议名对不上必须拒绝");
    assert!(err.contains("不像是 AetherHub"), "{err}");
}

#[tokio::test]
async fn a_provider_against_a_broker_without_the_upgrade_route_is_told_it_is_outdated() {
    use axum::routing::get;
    use axum::Router;
    // 上一版 Broker：有 v2 的健康检查，出借隧道只有独立端口，没有 /v2/mesh/tunnel。
    let app = Router::new().route(
        "/v2/mesh/health",
        get(|| async { axum::Json(serde_json::json!({"status":"ok","protocol":2})) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let p = MeshService::new(MeshConfig {
        broker_url: format!("http://{addr}"),
        device_name: "p".into(),
        ..MeshConfig::default()
    });
    p.update_host_channel(host_channel("claude", true, 1, &["m"]))
        .await;
    for _ in 0..200 {
        if p.get_status().await.tunnel_error.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let st = p.get_status().await;
    assert!(!st.connected);
    let why = st.tunnel_error.unwrap_or_default();
    assert!(
        why.contains("版本过旧"),
        "要让出借方知道是 Broker 太旧：{why}"
    );
}

#[tokio::test]
async fn plain_http_to_a_remote_broker_is_refused() {
    let cfg = MeshConfig {
        broker_url: "http://broker.example.com".to_string(),
        ..MeshConfig::default()
    };
    let c = MeshService::new(cfg);
    let err = c
        .pair_device("NX-2222-3333-4444-5555", None)
        .await
        .unwrap_err();
    assert!(err.contains("https"), "{err}");
}

#[tokio::test]
async fn full_duplex_encrypted_bidi_rpc_streams_tool_results_mid_turn_and_syncs_catalog() {
    use aetherhub_mesh::tunnel::{BidiUpstreamResponse, ConsumerBidiEvent};
    use bytes::Bytes;

    let net = Net::start(false).await;
    let lender = provider_with(
        net.config("home-studio"),
        &[
            ("cursor", 4, &["claude-sonnet-4-6", "gpt-5.4"]),
            ("claude", 2, &["claude-sonnet-5"]),
        ],
    )
    .await;

    // 出借方挂一个真实的全双工回声/交互钩子：收到客户端第 1 帧 → 回服务端工具请求帧 → 等客户端第 2 帧 → 回完成帧。
    let bidi_hook: aetherhub_mesh::tunnel::MeshBidiHook =
        Arc::new(|channel, _model, path, headers, mut req_rx| {
            Box::pin(async move {
                assert_eq!(channel, "cursor");
                assert_eq!(path, "/agent.v1.AgentService/Run");
                assert!(headers
                    .iter()
                    .any(|(k, v)| k == "connect-protocol-version" && v == "1"));

                let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, String>>(16);
                tokio::spawn(async move {
                    // 第 1 步：等客户端推上来的首包 RunRequest
                    let first = req_rx.recv().await.expect("首帧 RunRequest");
                    assert_eq!(&first[..], b"client:run_request");
                    // 第 2 步：服务端推回一个工具调用（客户端此时并未关闭上行流！）
                    body_tx
                        .send(Ok(Bytes::from_static(b"server:tool_call_read_file")))
                        .await
                        .unwrap();
                    // 第 3 步：客户端本地读完文件，沿同一条上行流回传工具结果
                    let second = req_rx.recv().await.expect("第二帧 tool_result");
                    assert_eq!(&second[..], b"client:tool_result_contents");
                    // 第 4 步：服务端吐出最终回复并结束流
                    body_tx
                        .send(Ok(Bytes::from_static(b"server:final_assistant_answer")))
                        .await
                        .unwrap();
                });

                Ok(BidiUpstreamResponse {
                    status: 200,
                    headers: vec![(
                        "content-type".to_string(),
                        "application/connect+proto".to_string(),
                    )],
                    body_rx,
                })
            })
        });
    lender.set_bidi_hook(Some(bidi_hook));

    // 多人并发发码并配对两台不同的消费方设备
    let code_a = lender.generate_pairing_code().await.unwrap().code;
    let code_b = lender.generate_pairing_code().await.unwrap().code;

    let borrower_a = MeshService::new(net.config("macbook-air"));
    let borrower_b = MeshService::new(net.config("thinkpad"));

    let peer_b = borrower_b
        .pair_device(&code_b, Some("home-studio".into()))
        .await
        .unwrap();
    let peer_a = borrower_a
        .pair_device(&code_a, Some("home-studio".into()))
        .await
        .unwrap();
    assert_eq!(lender.get_status().await.authorized_peers.len(), 2);

    // 验证全双工加密流交互
    let mut stream = borrower_a
        .open_bidi_remote(
            &peer_a.node_id,
            "cursor",
            "claude-sonnet-4-6",
            "/agent.v1.AgentService/Run",
            vec![("connect-protocol-version".into(), "1".into())],
        )
        .await
        .unwrap();

    stream
        .req_tx
        .send(Bytes::from_static(b"client:run_request"))
        .await
        .unwrap();

    match stream.resp_rx.recv().await.unwrap() {
        ConsumerBidiEvent::ResponseHead { status, headers } => {
            assert_eq!(status, 200);
            assert!(headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "application/connect+proto"));
        }
        other => panic!("期望先收到响应头, 实际: {other:?}"),
    }

    match stream.resp_rx.recv().await.unwrap() {
        ConsumerBidiEvent::Chunk(b) => assert_eq!(&b[..], b"server:tool_call_read_file"),
        other => panic!("期望工具调用块, 实际: {other:?}"),
    }

    // 收到服务端帧后，继续向同一条流发送第二帧上行数据！
    stream
        .req_tx
        .send(Bytes::from_static(b"client:tool_result_contents"))
        .await
        .unwrap();
    drop(stream.req_tx);

    match stream.resp_rx.recv().await.unwrap() {
        ConsumerBidiEvent::Chunk(b) => assert_eq!(&b[..], b"server:final_assistant_answer"),
        other => panic!("期望最终回复块, 实际: {other:?}"),
    }
    assert!(matches!(
        stream.resp_rx.recv().await.unwrap(),
        ConsumerBidiEvent::Eof
    ));

    // 验证出借方新开一条通道并动态勾选给老设备后，老设备无需重新配对即可通过 sync_peer_catalog 拉到新目录
    lender
        .update_host_channel(host_channel("kiro", true, 2, &["kiro-claude-sonnet-5"]))
        .await;
    let b_pubkey = lender
        .get_status()
        .await
        .authorized_peers
        .into_iter()
        .find(|p| p.device_name == "thinkpad")
        .unwrap()
        .pubkey;
    lender
        .update_authorized_peer_channels(&b_pubkey, vec!["cursor".into(), "kiro".into()])
        .await;

    let synced = borrower_b.sync_peer_catalog(&peer_b.node_id).await.unwrap();
    assert_eq!(synced.shared_channels, vec!["cursor", "kiro"]);
    assert!(synced
        .remote_models
        .contains(&"kiro-claude-sonnet-5".to_string()));
}
