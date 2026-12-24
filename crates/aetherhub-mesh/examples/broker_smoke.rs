//! 对着一个真实的 Broker 跑一遍完整链路（出借方和使用方都在本进程里），用来部署后验收：
//!
//! ```text
//! cargo run -p aetherhub-mesh --example broker_smoke -- https://nexus.roviix.com
//! cargo run -p aetherhub-mesh --example broker_smoke -- http://127.0.0.1:18790          # 本机 Broker
//! cargo run -p aetherhub-mesh --example broker_smoke -- http://127.0.0.1:18790 18791    # 第二个参数：改连独立的隧道端口
//! ```
//!
//! 步骤：健康检查 → 出借方上线（默认经 HTTP(S) 入口升级建立隧道，https 时校验证书）→ 生成配对码 →
//! 使用方配对 → 调用并核对流式回复 → 错码被拒 → 旧版明文接口回 426 → 撤销授权 → 再调用被拒。
//!
//! 环境变量 `NEXUS_SMOKE_HOLD_SECS=N`：出借方上线后先让隧道空闲挂着 N 秒，期间每秒确认它没断
//! （用来验证前面的代理 / 负载均衡没有空闲超时；Broker 自己 45 秒收不到心跳就会断开，所以 N 取 75 左右最有意义）。
//! 全部通过才以 0 退出。不读写任何本地数据（身份是临时生成的），不会碰真实账号：
//! 出借方执行的是一个本地回显钩子，不会调用任何上游。

use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::tunnel::client::MeshInvokeHook;
use aetherhub_mesh::{HostChannel, MeshConfig, MeshService};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PROMPT: &str = "smoke-prompt-4f7a1c";

struct Report {
    failed: u32,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Display) {
        if ok {
            println!("  ✓ {name}");
        } else {
            self.failed += 1;
            println!("  ✗ {name}：{detail}");
        }
    }
}

fn echo_hook() -> MeshInvokeHook {
    Arc::new(|_channel, model, payload, tx, stream_id| {
        Box::pin(async move {
            let v: serde_json::Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
            let prompt = v["messages"][0]["content"].as_str().unwrap_or("");
            let _ = tx
                .send(TunnelFrame::Delta {
                    stream_id,
                    text: format!("echo[{model}]:{prompt}"),
                    is_thinking: false,
                })
                .await;
            let _ = tx
                .send(TunnelFrame::Finish {
                    stream_id,
                    total_tokens: Some(1),
                    finish_reason: Some("stop".into()),
                    tool_calls: None,
                    thinking_signature: None,
                })
                .await;
            Ok(())
        })
    })
}

async fn call(consumer: &MeshService, node: &str) -> Result<Vec<TunnelFrame>, String> {
    let payload = serde_json::json!({
        "model": "smoke-model",
        "messages": [{ "role": "user", "content": PROMPT }]
    })
    .to_string();
    let mut rx = consumer
        .invoke_remote(node, "claude", "smoke-model", payload)
        .await?;
    let mut out = Vec::new();
    while let Some(f) = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .map_err(|_| "等回复超时".to_string())?
    {
        out.push(f);
    }
    Ok(out)
}

#[tokio::main]
async fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://nexus.roviix.com".to_string());
    let tunnel_port: Option<u16> = std::env::args().nth(2).and_then(|p| p.parse().ok());
    let https = url.starts_with("https://");
    println!("对 {url} 做端到端验收\n");
    let mut r = Report { failed: 0 };
    let started = Instant::now();

    // 1. 健康检查：版本协议对得上，隧道入口在不在。
    println!("1. Broker 健康检查");
    let http = reqwest::Client::new();
    match http.get(format!("{url}/v2/mesh/health")).send().await {
        Ok(resp) if resp.status().is_success() => {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            r.check("协议版本为 2", v["protocol"] == 2, &v);
            r.check(
                "支持经 HTTP(S) 升级建立隧道",
                v["tunnel_upgrade"] == true,
                &v,
            );
            if https && tunnel_port.is_some() {
                r.check("独立隧道端口启用了 TLS", v["tunnel_tls"] == true, &v);
            }
            println!(
                "    version={} online_providers={}",
                v["version"], v["online_providers"]
            );
        }
        Ok(resp) => r.check("健康检查", false, format!("HTTP {}", resp.status())),
        Err(e) => r.check("健康检查", false, e),
    }

    // 2. 出借方上线。
    println!("2. 出借方上线");
    let provider = MeshService::new(MeshConfig {
        broker_url: url.clone(),
        tunnel_port,
        device_name: "smoke-provider".to_string(),
        ..MeshConfig::default()
    });
    provider
        .update_host_channel(HostChannel {
            channel_id: "claude".to_string(),
            label: "smoke".to_string(),
            tier: "tier1_local".to_string(),
            enabled: true,
            max_concurrency: 2,
            allowed_models: vec!["smoke-model".to_string()],
        })
        .await;
    provider.set_invoke_hook(Some(echo_hook()));
    let mut connected = false;
    for _ in 0..200 {
        if provider.get_status().await.connected {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let st = provider.get_status().await;
    r.check("隧道握手成功", connected, format!("{:?}", st.tunnel_error));
    if https {
        r.check(
            "隧道走 TLS 且证书校验通过",
            st.tunnel_encrypted,
            "tunnel_encrypted=false",
        );
    }
    if !connected {
        println!("\n出借方没连上，后面的步骤无法进行。");
        std::process::exit(1);
    }
    let hold: u64 = std::env::var("NEXUS_SMOKE_HOLD_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if hold > 0 {
        println!("   让隧道空闲挂着 {hold} 秒，确认中间的代理没有掐断它……");
        let mut dropped_at = None;
        for sec in 1..=hold {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !provider.get_status().await.connected {
                dropped_at = Some(sec);
                break;
            }
        }
        r.check(
            &format!("隧道空闲 {hold} 秒仍然在线"),
            dropped_at.is_none(),
            format!(
                "第 {} 秒断开了：{:?}",
                dropped_at.unwrap_or(0),
                provider.get_status().await.tunnel_error
            ),
        );
        if dropped_at.is_some() {
            std::process::exit(1);
        }
    }

    // 3. 配对。
    println!("3. 配对");
    let consumer = MeshService::new(MeshConfig {
        broker_url: url.clone(),
        tunnel_port,
        device_name: "smoke-consumer".to_string(),
        ..MeshConfig::default()
    });
    let wrong = consumer.pair_device("NX-2222-3333-4444-5555", None).await;
    r.check(
        "随便填的码被拒",
        wrong
            .as_ref()
            .err()
            .is_some_and(|e| e.contains("不存在或已过期")),
        format!("{wrong:?}"),
    );
    let code = match provider.generate_pairing_code().await {
        Ok(c) => c.code,
        Err(e) => {
            r.check("生成配对码", false, e);
            std::process::exit(1);
        }
    };
    r.check("生成配对码", true, "");
    let peer = match consumer.pair_device(&code, None).await {
        Ok(p) => p,
        Err(e) => {
            r.check("使用方配对", false, e);
            std::process::exit(1);
        }
    };
    r.check("使用方配对成功", true, "");
    r.check(
        "使用方记下的指纹就是出借方的",
        peer.fingerprint == provider.fingerprint(),
        &peer.fingerprint,
    );
    r.check(
        "出借方的授权名单里有使用方",
        provider.get_status().await.authorized_peers.len() == 1,
        "",
    );
    let reuse = MeshService::new(MeshConfig {
        broker_url: url.clone(),
        tunnel_port,
        ..MeshConfig::default()
    })
    .pair_device(&code, None)
    .await;
    r.check(
        "同一个码第二次使用被拒",
        reuse.is_err(),
        "第二个设备居然配上了",
    );

    // 4. 调用。
    println!("4. 端到端调用");
    match call(&consumer, &peer.node_id).await {
        Ok(frames) => {
            let text: String = frames
                .iter()
                .filter_map(|f| match f {
                    TunnelFrame::Delta { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            r.check(
                "出借方收到了明文提示词并流式回复",
                text == format!("echo[smoke-model]:{PROMPT}"),
                &text,
            );
            r.check(
                "回复以 Finish 正常收尾",
                matches!(frames.last(), Some(TunnelFrame::Finish { .. })),
                format!("{frames:?}"),
            );
        }
        Err(e) => r.check("调用", false, e),
    }

    // 5. 旧版明文接口。
    println!("5. 旧版接口");
    match http
        .post(format!("{url}/v1/mesh/pair/register"))
        .json(&serde_json::json!({}))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            r.check(
                "旧版接口回 426 并说明要升级",
                status == 426 && body.contains("升级"),
                format!("HTTP {status} {body}"),
            );
        }
        Err(e) => r.check("旧版接口", false, e),
    }

    // 6. 撤销。
    println!("6. 撤销授权");
    let pubkey = provider.get_status().await.authorized_peers[0]
        .pubkey
        .clone();
    r.check(
        "撤销成功",
        provider.revoke_authorized_peer(&pubkey).await,
        "",
    );
    match call(&consumer, &peer.node_id).await {
        Ok(frames) => {
            let denied = frames
                .iter()
                .any(|f| matches!(f, TunnelFrame::Error { code, .. } if code == "UNAUTHORIZED"));
            r.check(
                "撤销后的下一个请求被拒（UNAUTHORIZED）",
                denied,
                format!("{frames:?}"),
            );
        }
        Err(e) => r.check("撤销后调用", false, e),
    }

    println!(
        "\n{}（耗时 {:.1}s）",
        if r.failed == 0 {
            "全部通过"
        } else {
            "有失败项"
        },
        started.elapsed().as_secs_f32()
    );
    std::process::exit(if r.failed == 0 { 0 } else { 1 });
}
