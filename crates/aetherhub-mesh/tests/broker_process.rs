//! 真的起 `aetherhub-broker` 二进制：验证环境变量、明文拒绝、HTTP 只绑本机，
//! 默认（不开独立隧道端口）不需要证书，以及独立隧道端口经 TLS 跑通整条链路。

use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::{HostChannel, MeshConfig, MeshService};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_aetherhub-broker");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p =
            std::env::temp_dir().join(format!("aetherhub-broker-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Proc {
    child: Child,
    http: u16,
    tunnel: u16,
    /// 启动横幅（stdout 前几行）。
    banner: String,
}

impl Drop for Proc {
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

/// `standalone` 为真时开独立隧道端口（`AETHERHUB_PORT_TUNNEL`）；否则只有 HTTP 一个入口（默认部署形态）。
fn command(standalone: bool, env: &[(&str, &str)]) -> (Command, u16, u16) {
    let (http, tunnel) = (free_port(), free_port());
    let mut cmd = Command::new(BIN);
    for var in [
        "AETHERHUB_PORT_HTTP",
        "AETHERHUB_PORT_TUNNEL",
        "NEXUS_HTTP_BIND",
        "AETHERHUB_BIND_ADDR",
        "NEXUS_TLS_CERT",
        "NEXUS_TLS_KEY",
        "NEXUS_ALLOW_PLAINTEXT_TUNNEL",
        "NEXUS_BROKER_SECRET",
        "NEXUS_TRUST_PROXY",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("AETHERHUB_PORT_HTTP", http.to_string())
        .env("AETHERHUB_BIND_ADDR", "127.0.0.1");
    if standalone {
        cmd.env("AETHERHUB_PORT_TUNNEL", tunnel.to_string());
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    (cmd, http, tunnel)
}

/// 起一个应当正常运行的 Broker，等它的健康检查可用。
async fn spawn_ok(standalone: bool, env: &[(&str, &str)]) -> Proc {
    let (mut cmd, http, tunnel) = command(standalone, env);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 aetherhub-broker 失败");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut banner = String::new();
    for _ in 0..3 {
        if let Some(Ok(l)) = lines.next() {
            banner.push_str(&l);
            banner.push('\n');
        }
    }
    // 横幅之后 stdout 没人读也不会阻塞(之后不再输出)。
    let p = Proc {
        child,
        http,
        tunnel,
        banner,
    };
    for _ in 0..100 {
        if reqwest::get(format!("http://127.0.0.1:{http}/v1/mesh/health"))
            .await
            .is_ok()
        {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Broker 没有在 10 秒内就绪");
}

/// 起一个应当立刻退出的 Broker，返回 (退出码是否成功, stderr)。
fn run_and_expect_exit(standalone: bool, env: &[(&str, &str)]) -> (bool, String) {
    let (mut cmd, _, _) = command(standalone, env);
    let out = cmd.output().expect("启动 aetherhub-broker 失败");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_standalone_port_refuses_to_run_in_plaintext_unless_explicitly_allowed() {
    let (ok, err) = run_and_expect_exit(true, &[]);
    assert!(!ok, "开了独立端口又没有证书、没有显式允许明文,必须拒绝启动");
    assert!(err.contains("NEXUS_TLS_CERT"), "要告诉部署者缺什么: {err}");
}

#[test]
fn half_configured_tls_is_an_error_not_a_silent_plaintext_fallback() {
    for env in [
        [("NEXUS_TLS_CERT", "/tmp/x.crt")],
        [("NEXUS_TLS_KEY", "/tmp/x.key")],
    ] {
        let (ok, err) = run_and_expect_exit(true, &env);
        assert!(!ok);
        assert!(err.contains("必须同时设置"), "{err}");
    }
    // 证书文件不存在:同样拒绝启动,而不是退回明文。
    let (ok, err) = run_and_expect_exit(
        true,
        &[
            ("NEXUS_TLS_CERT", "/definitely/not/here.crt"),
            ("NEXUS_TLS_KEY", "/definitely/not/here.key"),
        ],
    );
    assert!(!ok);
    assert!(
        err.contains("读取证书文件") || err.contains("证书"),
        "{err}"
    );
}

#[test]
fn a_certificate_without_a_standalone_port_or_a_bad_port_is_a_configuration_error() {
    // 配了证书却没设 AETHERHUB_PORT_TUNNEL:部署者多半以为隧道在用这张证书,不能悄悄忽略。
    let (ok, err) = run_and_expect_exit(
        false,
        &[
            ("NEXUS_TLS_CERT", "/tmp/x.crt"),
            ("NEXUS_TLS_KEY", "/tmp/x.key"),
        ],
    );
    assert!(!ok);
    assert!(err.contains("AETHERHUB_PORT_TUNNEL"), "{err}");
    // 端口写错:报错,而不是当成没设。
    let (ok, err) = run_and_expect_exit(false, &[("AETHERHUB_PORT_TUNNEL", "eighty")]);
    assert!(!ok);
    assert!(err.contains("AETHERHUB_PORT_TUNNEL"), "{err}");
}

#[tokio::test]
async fn by_default_the_broker_needs_no_certificate_and_serves_the_tunnel_over_http() {
    let p = spawn_ok(false, &[]).await;
    assert!(
        p.banner.contains("没有独立端口"),
        "横幅要如实说隧道只走 HTTP 升级: {}",
        p.banner
    );
    let v: serde_json::Value = reqwest::get(format!("http://127.0.0.1:{}/v2/mesh/health", p.http))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["protocol"], 2);
    assert_eq!(v["tunnel_upgrade"], true);
    assert_eq!(v["tunnel_tls"], false);

    // 出借方真的能经这个入口上线、配对、被调用(整条链路在 mesh_flow 里测过,这里只确认二进制本身可用)。
    let provider = MeshService::new(MeshConfig {
        broker_url: format!("http://127.0.0.1:{}", p.http),
        device_name: "默认部署".into(),
        ..MeshConfig::default()
    });
    provider.update_host_channel(host_channel("claude")).await;
    provider.set_invoke_hook(Some(echo_hook()));
    wait_for("经 HTTP 升级的隧道握手", || async {
        provider.get_status().await.connected
    })
    .await;
    let st = provider.get_status().await;
    assert!(
        !st.tunnel_encrypted,
        "本机回环上的 http 是明文的,状态要如实说: {st:?}"
    );
}

#[tokio::test]
async fn http_listens_on_loopback_only_unless_told_otherwise() {
    let p = spawn_ok(true, &[("NEXUS_ALLOW_PLAINTEXT_TUNNEL", "1")]).await;
    assert!(
        p.banner.contains(&format!("http://127.0.0.1:{}", p.http)),
        "HTTP 默认只绑本机: {}",
        p.banner
    );
    assert!(
        p.banner.contains("明文"),
        "横幅要如实说独立端口是明文: {}",
        p.banner
    );
    let v: serde_json::Value = reqwest::get(format!("http://127.0.0.1:{}/v1/mesh/health", p.http))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["protocol"], 2);
    assert_eq!(v["tunnel_tls"], false);
    let _ = p.tunnel;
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

fn self_signed(dir: &TempDir, name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert, key) = (
        dir.0.join(format!("{name}.crt")),
        dir.0.join(format!("{name}.key")),
    );
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.key_pair.serialize_pem()).unwrap();
    (cert.clone(), key, cert)
}

async fn wait_for<F, Fut>(what: &str, f: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("等待超时: {what}");
}

/// 独立隧道端口(自己终结 TLS)。
/// 这个文件里只有这一个测试会设置 `NEXUS_EXTRA_CA_FILE`,所以不会和别的测试抢环境变量。
#[tokio::test]
async fn the_standalone_port_runs_over_tls_and_only_to_a_broker_with_a_trusted_certificate() {
    let dir = TempDir::new();
    let (cert_a, key_a, _) = self_signed(&dir, "a");
    let (cert_b, key_b, _) = self_signed(&dir, "b");
    // 出借方只信任证书 A（相当于私有 CA / 受信任的 Let's Encrypt 链）。
    std::env::set_var("NEXUS_EXTRA_CA_FILE", &cert_a);

    let tls_env = |c: &PathBuf, k: &PathBuf| {
        vec![
            ("NEXUS_TLS_CERT", c.to_string_lossy().into_owned()),
            ("NEXUS_TLS_KEY", k.to_string_lossy().into_owned()),
        ]
    };

    // 持有受信任证书的 Broker：隧道走 TLS，整条链路跑通。
    let good_env = tls_env(&cert_a, &key_a);
    let good_refs: Vec<(&str, &str)> = good_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let good = spawn_ok(true, &good_refs).await;
    assert!(good.banner.contains("TLS"), "{}", good.banner);
    let health: serde_json::Value =
        reqwest::get(format!("http://127.0.0.1:{}/v1/mesh/health", good.http))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(health["tunnel_tls"], true);

    let provider_cfg = MeshConfig {
        broker_url: format!("https://localhost:{}", good.http),
        tunnel_port: Some(good.tunnel),
        device_name: "家里的台式机".into(),
        ..MeshConfig::default()
    };
    let provider = MeshService::new(provider_cfg);
    provider.update_host_channel(host_channel("claude")).await;
    provider.set_invoke_hook(Some(echo_hook()));
    wait_for("TLS 隧道握手", || async {
        provider.get_status().await.connected
    })
    .await;
    let st = provider.get_status().await;
    assert!(
        st.connected && st.tunnel_encrypted,
        "隧道应当走 TLS: {st:?}"
    );

    let consumer = MeshService::new(MeshConfig {
        broker_url: format!("http://127.0.0.1:{}", good.http),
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

    // 出示的是另一张证书(中间人 / 冒充的 Broker):出借方拒绝连接,并说清楚原因。
    let bad_env = tls_env(&cert_b, &key_b);
    let bad_refs: Vec<(&str, &str)> = bad_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let bad = spawn_ok(true, &bad_refs).await;
    let victim = MeshService::new(MeshConfig {
        broker_url: format!("https://localhost:{}", bad.http),
        tunnel_port: Some(bad.tunnel),
        ..MeshConfig::default()
    });
    victim.update_host_channel(host_channel("claude")).await;
    wait_for("TLS 失败原因出现", || async {
        victim.get_status().await.tunnel_error.is_some()
    })
    .await;
    let st = victim.get_status().await;
    assert!(!st.connected, "不受信任的证书不能连上");
    assert!(
        st.tunnel_error.as_deref().unwrap_or("").contains("TLS"),
        "{:?}",
        st.tunnel_error
    );
}
