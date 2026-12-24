//! 生产环境的真实形状：真的 `aetherhub-broker` 二进制只听本机 HTTP，前面站着一个终结 TLS 的反向代理
//! （线上是 Caddy），出借方只通过 `https://域名:443` 这一个入口建立隧道。
//!
//! 这里用一个很小的 TLS 前置代理代替 Caddy。它像 Caddy 一样在 ALPN 里先提供 `h2`、再提供
//! `http/1.1`；协商到 `h2` 的客户端会被晾在那里，所以只有隧道客户端老老实实只讲 HTTP/1.1，
//! 这个测试才过得去。

use aetherhub_mesh::broker::client::{open_tunnel, tunnel_http_client_with};
use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::{HostChannel, MeshConfig, MeshService};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const BIN: &str = env!("CARGO_BIN_EXE_aetherhub-broker");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("nexus-front-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Broker {
    child: Child,
    http: u16,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// 默认部署形态的 Broker：只有本机 HTTP，没有证书，没有独立隧道端口。
async fn spawn_broker() -> Broker {
    let http = free_port();
    let mut cmd = Command::new(BIN);
    for var in [
        "AETHERHUB_PORT_TUNNEL",
        "NEXUS_TLS_CERT",
        "NEXUS_TLS_KEY",
        "NEXUS_ALLOW_PLAINTEXT_TUNNEL",
        "NEXUS_BROKER_SECRET",
        "NEXUS_TRUST_PROXY",
        "AETHERHUB_BIND_ADDR",
    ] {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .env("AETHERHUB_PORT_HTTP", http.to_string())
        .env("NEXUS_HTTP_BIND", "127.0.0.1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 aetherhub-broker 失败");
    // 读掉启动横幅，之后它不再输出。
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for _ in 0..3 {
        let _ = lines.next();
    }
    let broker = Broker { child, http };
    for _ in 0..100 {
        if reqwest::get(format!("http://127.0.0.1:{http}/v2/mesh/health"))
            .await
            .is_ok()
        {
            return broker;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Broker 没有在 10 秒内就绪");
}

/// 前置代理：终结 TLS，再把明文字节原样转给 Broker 的 HTTP 端口。
struct Front {
    addr: SocketAddr,
    /// 协商到 HTTP/1.1 的连接数。
    h1: Arc<AtomicUsize>,
    /// 协商到 h2 的连接数。
    h2: Arc<AtomicUsize>,
}

async fn tls_front(backend: SocketAddr, cert: &rcgen::CertifiedKey) -> Front {
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key)
    .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (h1, h2) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (h1c, h2c) = (Arc::clone(&h1), Arc::clone(&h2));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, h1, h2) = (acceptor.clone(), Arc::clone(&h1c), Arc::clone(&h2c));
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                if tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice()) {
                    h2.fetch_add(1, Ordering::SeqCst);
                    return; // 这个前置不会讲 h2：连接就此丢掉
                }
                h1.fetch_add(1, Ordering::SeqCst);
                let Ok(mut upstream) = TcpStream::connect(backend).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut upstream).await;
            });
        }
    });
    Front { addr, h1, h2 }
}

fn host_channel(id: &str) -> HostChannel {
    HostChannel {
        channel_id: id.to_string(),
        label: id.to_string(),
        tier: "tier1_local".to_string(),
        enabled: true,
        max_concurrency: 2,
        allowed_models: vec!["claude-sonnet-5".to_string()],
    }
}

fn echo_hook() -> aetherhub_mesh::tunnel::client::MeshInvokeHook {
    Arc::new(|_c, model, _p, tx, stream_id| {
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
                    total_tokens: None,
                    finish_reason: Some("stop".into()),
                    tool_calls: None,
                    thinking_signature: None,
                })
                .await;
            Ok(())
        })
    })
}

/// 这个文件里只有这一个测试会设置 `NEXUS_EXTRA_CA_FILE`，所以不会和别的测试抢环境变量。
#[tokio::test]
async fn the_lenders_tunnel_comes_up_through_a_tls_front_over_http_1_1() {
    let dir = TempDir::new();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let ca_file = dir.0.join("front-ca.pem");
    std::fs::write(&ca_file, cert.cert.pem()).unwrap();

    let broker = spawn_broker().await;
    let front = tls_front(format!("127.0.0.1:{}", broker.http).parse().unwrap(), &cert).await;
    let front_url = format!("https://localhost:{}", front.addr.port());

    // 不认这张证书的客户端被挡在门外，而且原因说得清楚（不是一句干巴巴的 "error sending request"）。
    let distrustful = tunnel_http_client_with(Vec::new()).unwrap();
    let err = open_tunnel(&distrustful, &front_url)
        .await
        .expect_err("证书不受信任，必须连不上");
    assert!(err.contains("连不上协调服务器"), "{err}");
    assert!(
        err.to_ascii_lowercase().contains("certificate"),
        "错误里要带上真正的原因（证书问题），而不只是最外层: {err}"
    );

    // 信任这张证书的方式与线上自建 Broker 用私有 CA 时一样：NEXUS_EXTRA_CA_FILE。
    std::env::set_var("NEXUS_EXTRA_CA_FILE", &ca_file);

    let provider = MeshService::new(MeshConfig {
        broker_url: front_url.clone(),
        device_name: "经 TLS 前置的出借方".into(),
        ..MeshConfig::default()
    });
    provider.update_host_channel(host_channel("claude")).await;
    provider.set_invoke_hook(Some(echo_hook()));
    let mut connected = false;
    for _ in 0..200 {
        if provider.get_status().await.connected {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let st = provider.get_status().await;
    assert!(connected, "隧道没有经 TLS 前置连上: {:?}", st.tunnel_error);
    assert!(
        st.tunnel_encrypted,
        "https 入口上的隧道应当如实标为加密: {st:?}"
    );

    // 整条链路：使用方直连 Broker 的本机 HTTP，经 Broker 把请求中继给经前置上线的出借方。
    let consumer = MeshService::new(MeshConfig {
        broker_url: format!("http://127.0.0.1:{}", broker.http),
        device_name: "笔记本".into(),
        ..MeshConfig::default()
    });
    let code = provider.generate_pairing_code().await.unwrap().code;
    let peer = consumer.pair_device(&code, None).await.unwrap();
    let mut rx = consumer
        .invoke_remote(
            &peer.node_id,
            "claude",
            "claude-sonnet-5",
            serde_json::json!({"messages":[{"role":"user","content":"hi"}]}).to_string(),
        )
        .await
        .unwrap();
    let mut text = String::new();
    let mut finished = false;
    while let Some(f) = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("等回复超时")
    {
        match f {
            TunnelFrame::Delta { text: t, .. } => text.push_str(&t),
            TunnelFrame::Finish { .. } => finished = true,
            other => panic!("{other:?}"),
        }
    }
    assert!(finished);
    assert_eq!(text, "来自 claude-sonnet-5");

    assert_eq!(
        front.h2.load(Ordering::SeqCst),
        0,
        "隧道客户端不能协商 h2：HTTP/2 里没有 Upgrade"
    );
    assert!(front.h1.load(Ordering::SeqCst) >= 1);
}
