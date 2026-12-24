//! Nexus Mesh 独立协调中继服务 (Nexus Broker Server)。
//!
//! 一个**盲中继**：只搬运端到端加密的密文，看不到提示词和回复（见 `aetherhub_mesh::e2e`）。
//! 部署在公网 VPS / AWS EC2 上（例如绑定子域名 nexus.roviix.com）：
//!
//! - HTTP（默认只绑 127.0.0.1:8790）：配对解析 / 确认、密文中继，以及出借方的反向长连接
//!   （`GET /v2/mesh/tunnel` 做协议升级）。前面放 Caddy 终结 HTTPS，对外只需要 443。
//! - 独立隧道端口（可选，默认不开）：设了 `AETHERHUB_PORT_TUNNEL` 才监听，**自己终结 TLS**。
//!   只有想让出借方绕开 HTTP 代理直连时才需要。
//!
//! 环境变量：
//!
//! | 变量 | 默认 | 说明 |
//! | --- | --- | --- |
//! | `AETHERHUB_PORT_HTTP` | 8790 | HTTP 端口 |
//! | `NEXUS_HTTP_BIND` | 127.0.0.1 | HTTP 绑定地址（容器里要改成 0.0.0.0，并只把端口映射给本机） |
//! | `AETHERHUB_PORT_TUNNEL` | 无 | 独立隧道端口；不设就不开 |
//! | `AETHERHUB_BIND_ADDR` | 0.0.0.0 | 独立隧道端口的绑定地址 |
//! | `NEXUS_TLS_CERT` / `NEXUS_TLS_KEY` | 无 | 独立隧道端口的 TLS 证书与私钥（PEM），文件更新后自动热加载 |
//! | `NEXUS_ALLOW_PLAINTEXT_TUNNEL` | 否 | 设为 1 才允许独立隧道端口不配证书、以明文运行。只用于本机调试 |
//! | `NEXUS_BROKER_SECRET` | 无 | 部署口令：设了就要求出借方握手时带上 |
//! | `NEXUS_TRUST_PROXY` | 否 | 设为 1 则无条件信任 `X-Forwarded-For`（Caddy 在另一个容器里时必须开） |

use aetherhub_mesh::broker::server::{start, BrokerConfig};
use aetherhub_mesh::broker::tls::{CertFiles, RELOAD_INTERVAL};
use std::net::SocketAddr;

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn flag(name: &str) -> bool {
    env(name).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn port(name: &str, default: u16) -> u16 {
    env(name).and_then(|p| p.parse().ok()).unwrap_or(default)
}

/// 可选端口：没设就是 `None`；设了但不是合法端口则报错（不悄悄当成没设）。
fn optional_port(name: &str) -> Result<Option<u16>, String> {
    match env(name) {
        None => Ok(None),
        Some(p) => p
            .parse()
            .map(Some)
            .map_err(|_| format!("{name}={p} 不是合法的端口号")),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nexus_broker=info,aetherhub_mesh=info".into()),
        )
        .try_init();

    let http_bind = env("NEXUS_HTTP_BIND").unwrap_or_else(|| "127.0.0.1".to_string());
    let tunnel_bind = env("AETHERHUB_BIND_ADDR").unwrap_or_else(|| "0.0.0.0".to_string());
    let http_addr: SocketAddr =
        format!("{http_bind}:{}", port("AETHERHUB_PORT_HTTP", 8790)).parse()?;
    let tunnel_addr: Option<SocketAddr> = match optional_port("AETHERHUB_PORT_TUNNEL")? {
        Some(p) => Some(format!("{tunnel_bind}:{p}").parse()?),
        None => None,
    };

    let tls = match (env("NEXUS_TLS_CERT"), env("NEXUS_TLS_KEY")) {
        (Some(cert), Some(key)) => Some(CertFiles {
            cert: cert.into(),
            key: key.into(),
        }),
        (None, None) => None,
        _ => return Err("NEXUS_TLS_CERT 与 NEXUS_TLS_KEY 必须同时设置".into()),
    };

    let running = start(BrokerConfig {
        http_addr,
        tunnel_addr,
        tls: tls.clone(),
        allow_plaintext_tunnel: flag("NEXUS_ALLOW_PLAINTEXT_TUNNEL"),
        shared_secret: env("NEXUS_BROKER_SECRET"),
        trust_proxy: flag("NEXUS_TRUST_PROXY"),
        cert_reload: RELOAD_INTERVAL,
    })
    .await?;

    println!("AetherHub Mesh Broker (protocol v2, 端到端加密 · 盲中继)");
    println!(
        "  HTTP   : http://{}（出借隧道经 {} 升级建立）",
        running.http_addr,
        aetherhub_mesh::protocol::TUNNEL_UPGRADE_PATH
    );
    match running.tunnel_addr {
        Some(addr) => println!(
            "  隧道   : {addr} {}",
            if tls.is_some() {
                "(独立端口，TLS)"
            } else {
                "(独立端口，明文，仅调试)"
            }
        ),
        None => println!("  隧道   : 只经 HTTP 升级（没有独立端口）"),
    }

    // 常驻直到被 systemd / docker 终止。
    std::future::pending::<()>().await;
    Ok(())
}
