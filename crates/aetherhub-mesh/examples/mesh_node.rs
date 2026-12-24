//! 一台只当「使用方」的 Mesh 节点：配对一个出借方，然后借它的通道发请求。
//!
//! 用来在另一台机器（比如服务器）上，对着真实的出借方（桌面应用）做端到端验证——
//! 经协调服务器、端到端加密、出借方真去调它的 Kiro / Claude / ChatGPT 通道。
//! 状态（本机身份、已配对的出借方）存在 `--state` 指的 JSON 文件里（权限 600），多次运行之间保持。
//!
//! ```text
//! mesh_node --state ./node.json pair NX-ABCD-EFGH-JKMN-PQRT      # 出借方在应用里点「生成配对码」
//! mesh_node --state ./node.json peers
//! mesh_node --state ./node.json models                           # 每个出借方一行 JSON：通道、模型
//! mesh_node --state ./node.json call --model M < request.json    # 机器可读，见 scripts/e2e/mesh.mjs
//! mesh_node --state ./node.json ask --model kiro-claude-haiku-4.5 --channel kiro "只回答两个字：你好"
//! mesh_node --state ./node.json ask --tools --model kiro-claude-sonnet-4.5 "北京天气？调用工具"
//! mesh_node --state ./node.json soak --n 12 --concurrency 3 --model kiro-claude-haiku-4.5
//! mesh_node --state ./node.json unpair
//! ```
//!
//! 环境变量 `NEXUS_BROKER_URL` 指定协调服务器（默认 https://nexus.roviix.com）。
//! 不读写别的任何本地数据。

use aetherhub_mesh::protocol::TunnelFrame;
use aetherhub_mesh::{MeshConfig, MeshService};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_BROKER: &str = "https://nexus.roviix.com";

struct Args {
    state: PathBuf,
    cmd: String,
    rest: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut state = None;
    let mut rest = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--state" {
            state = Some(PathBuf::from(it.next().ok_or("--state 缺少取值")?));
        } else {
            rest.push(a);
        }
    }
    let state = state.ok_or("缺少 --state <文件>")?;
    if rest.is_empty() {
        return Err(
            "缺少子命令：pair | peers | models | ask | call | soak | fingerprint | unpair".into(),
        );
    }
    let cmd = rest.remove(0);
    Ok(Args { state, cmd, rest })
}

/// 取 `--flag value`，并把它从列表里拿掉。
fn take(rest: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = rest.iter().position(|a| a == flag)?;
    rest.remove(i);
    (i < rest.len()).then(|| rest.remove(i))
}

fn take_switch(rest: &mut Vec<String>, flag: &str) -> bool {
    match rest.iter().position(|a| a == flag) {
        Some(i) => {
            rest.remove(i);
            true
        }
        None => false,
    }
}

fn load(state: &Path) -> MeshConfig {
    let mut cfg = std::fs::read_to_string(state)
        .ok()
        .and_then(|t| serde_json::from_str::<MeshConfig>(&t).ok())
        .unwrap_or_default();
    cfg.broker_url =
        std::env::var("NEXUS_BROKER_URL").unwrap_or_else(|_| DEFAULT_BROKER.to_string());
    cfg
}

fn service(state: &Path) -> MeshService {
    let path = state.to_path_buf();
    // 每次配置变动都落盘；写临时文件再改名，权限 600（里面有本机的设备私钥）。
    let save: aetherhub_mesh::MeshSaveHook = Arc::new(move |cfg: &MeshConfig| {
        let Ok(text) = serde_json::to_string_pretty(cfg) else {
            return;
        };
        let tmp = path.with_extension("tmp");
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
            {
                let _ = f.write_all(text.as_bytes());
            }
        }
        #[cfg(not(unix))]
        let _ = std::fs::write(&tmp, text);
        let _ = std::fs::rename(&tmp, &path);
    });
    let cfg = load(state);
    // `MeshConfig::default()` 已经带着一份刚生成的身份，`with_persistence` 看到身份有效就不会触发保存。
    // 状态文件还不存在时先落一次盘，否则配对前每次运行都是一个新的本机身份。
    if !state.exists() {
        save(&cfg);
    }
    MeshService::with_persistence(cfg, Some(save.clone()))
}

#[derive(Default, Clone)]
struct Outcome {
    text: String,
    thinking: String,
    tool_calls: Vec<(String, String, String)>,
    finish: Option<String>,
    tokens: Option<u32>,
    error: Option<(String, String)>,
    first_ms: Option<u128>,
    total_ms: u128,
    /// 收到的文本 / 思考增量帧数。长回复只有 1 帧，说明出借方是攒完才发的。
    deltas: u32,
}

async fn call(
    svc: &MeshService,
    node: &str,
    channel: &str,
    model: &str,
    payload: serde_json::Value,
    limit: Duration,
) -> Outcome {
    let started = Instant::now();
    let mut out = Outcome::default();
    let mut rx = match svc
        .invoke_remote(node, channel, model, payload.to_string())
        .await
    {
        Ok(rx) => rx,
        Err(e) => {
            out.error = Some(("INVOKE".into(), e));
            out.total_ms = started.elapsed().as_millis();
            return out;
        }
    };
    loop {
        let next = tokio::time::timeout(limit.saturating_sub(started.elapsed()), rx.recv()).await;
        match next {
            Err(_) => {
                out.error = Some((
                    "CLIENT_TIMEOUT".into(),
                    format!("{}s 内没收完", limit.as_secs()),
                ));
                break;
            }
            Ok(None) => break,
            Ok(Some(TunnelFrame::Delta {
                text, is_thinking, ..
            })) => {
                out.first_ms.get_or_insert(started.elapsed().as_millis());
                out.deltas += 1;
                if is_thinking {
                    out.thinking.push_str(&text);
                } else {
                    out.text.push_str(&text);
                }
            }
            Ok(Some(TunnelFrame::Finish {
                total_tokens,
                finish_reason,
                tool_calls,
                ..
            })) => {
                out.finish = finish_reason;
                out.tokens = total_tokens;
                for t in tool_calls.unwrap_or_default() {
                    out.tool_calls.push((t.id, t.name, t.arguments));
                }
                break;
            }
            Ok(Some(TunnelFrame::Error { code, message, .. })) => {
                out.error = Some((code, message));
                break;
            }
            Ok(Some(_)) => {}
        }
    }
    out.total_ms = started.elapsed().as_millis();
    out
}

fn weather_tool() -> serde_json::Value {
    serde_json::json!([{
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "查询城市的天气",
            "parameters": {
                "type": "object",
                "properties": { "city": { "type": "string" } },
                "required": ["city"]
            }
        }
    }])
}

fn pick_peer(svc: &MeshService, which: Option<&str>) -> Result<(String, Vec<String>), String> {
    let peers: Vec<_> = svc
        .blocking_peers()
        .into_iter()
        .filter(|p| !p.is_self)
        .collect();
    let peer = match which {
        Some(w) => peers
            .iter()
            .find(|p| p.node_id == w || p.device_name.eq_ignore_ascii_case(w)),
        None => peers.first(),
    }
    .ok_or("没有已配对的出借方：先 pair")?;
    Ok((peer.node_id.clone(), peer.shared_channels.clone()))
}

fn report(label: &str, o: &Outcome) {
    match &o.error {
        Some((code, msg)) => println!(
            "  ✗ {label}  {code}: {}  ({} ms)",
            msg.chars().take(160).collect::<String>(),
            o.total_ms
        ),
        None => println!(
            "  ✓ {label}  首字 {} ms · 总 {} ms · finish={} · tokens={} · {} 字{}{}",
            o.first_ms.map_or("-".into(), |v| v.to_string()),
            o.total_ms,
            o.finish.as_deref().unwrap_or("-"),
            o.tokens.map_or("-".into(), |v| v.to_string()),
            o.text.chars().count(),
            if o.thinking.is_empty() {
                String::new()
            } else {
                format!(" · 思考 {} 字", o.thinking.chars().count())
            },
            if o.tool_calls.is_empty() {
                String::new()
            } else {
                format!(" · 工具调用 {}", o.tool_calls.len())
            },
        ),
    }
}

#[tokio::main]
async fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mesh_node: {e}");
            std::process::exit(2);
        }
    };
    let svc = service(&args.state);
    let mut rest = args.rest;

    match args.cmd.as_str() {
        "pair" => {
            let Some(code) = rest.first().cloned() else {
                eprintln!("用法：pair <配对码>");
                std::process::exit(2);
            };
            match svc.pair_device(&code, None).await {
                Ok(p) => {
                    println!("已配对：{}（{}）", p.device_name, p.node_id);
                    println!("  指纹   {}", p.fingerprint);
                    println!("  通道   {:?}", p.shared_channels);
                    println!("  模型   {} 个", p.remote_models.len());
                    println!(
                        "  本机   {}（指纹 {}）",
                        svc.get_status().await.node_id,
                        svc.fingerprint()
                    );
                }
                Err(e) => {
                    eprintln!("配对失败：{e}");
                    std::process::exit(1);
                }
            }
        }
        "peers" => {
            let st = svc.get_status().await;
            println!(
                "本机 {}  指纹 {}  协调服务器 {}",
                st.node_id, st.fingerprint, st.broker_url
            );
            for p in st.peers.iter().filter(|p| !p.is_self) {
                println!(
                    "  - {} ({})  通道 {:?}  模型 {} 个  指纹 {}",
                    p.device_name,
                    p.node_id,
                    p.shared_channels,
                    p.remote_models.len(),
                    p.fingerprint
                );
            }
        }
        "models" => {
            // 机器可读：每个出借方一行 JSON，列出对方向本机开放的通道和模型。
            // 驱动脚本用它决定要逐个测哪些模型，不在脚本里写死。
            let st = svc.get_status().await;
            for p in st.peers.iter().filter(|p| !p.is_self) {
                println!(
                    "{}",
                    serde_json::json!({
                        "node_id": p.node_id,
                        "device": p.device_name,
                        "status": p.status,
                        "channels": p.shared_channels,
                        "models": p.remote_models,
                        "fingerprint": p.fingerprint,
                    })
                );
            }
        }
        "fingerprint" => {
            // 纯本地计算：由对端的公钥（十六进制）算出指纹和节点 id，用来和出借方应用里显示的核对。
            // 配对时只信得过「出借方当面告诉你的指纹」，不能只信这条命令在对端机器上打印的东西。
            let Some(hex) = rest.first() else {
                eprintln!("用法：fingerprint <公钥十六进制>");
                std::process::exit(2);
            };
            match aetherhub_mesh::e2e::key_from_hex(hex) {
                Ok(pk) => {
                    println!("节点 id  {}", aetherhub_mesh::e2e::node_id_of(&pk));
                    println!("指纹     {}", aetherhub_mesh::e2e::fingerprint_of(&pk));
                }
                Err(e) => {
                    eprintln!("公钥格式不对：{e:?}");
                    std::process::exit(1);
                }
            }
        }
        "unpair" => {
            let (node, _) = pick_peer(&svc, rest.first().map(String::as_str)).unwrap_or_default();
            println!("解除配对 {node}: {}", svc.unpair_device(&node).await);
        }
        "ask" => {
            let model =
                take(&mut rest, "--model").unwrap_or_else(|| "kiro-claude-haiku-4.5".into());
            let channel_opt = take(&mut rest, "--channel");
            let peer_opt = take(&mut rest, "--peer");
            let secs: u64 = take(&mut rest, "--timeout")
                .and_then(|v| v.parse().ok())
                .unwrap_or(120);
            let with_tools = take_switch(&mut rest, "--tools");
            let system = take(&mut rest, "--system");
            let prompt = rest.join(" ");
            if prompt.trim().is_empty() {
                eprintln!("用法：ask [--model M] [--channel C] [--tools] [--system S] <提示词>");
                std::process::exit(2);
            }
            let (node, chans) = match pick_peer(&svc, peer_opt.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let channel =
                channel_opt.unwrap_or_else(|| aetherhub_mesh::guess_channel(&chans, &model));
            let mut messages = Vec::new();
            if let Some(s) = system {
                messages.push(serde_json::json!({ "role": "system", "content": s }));
            }
            messages.push(serde_json::json!({ "role": "user", "content": prompt }));
            let mut payload =
                serde_json::json!({ "model": model, "messages": messages, "stream": true });
            if with_tools {
                payload["tools"] = weather_tool();
            }
            let o = call(
                &svc,
                &node,
                &channel,
                &model,
                payload,
                Duration::from_secs(secs),
            )
            .await;
            report(&format!("{channel}/{model}"), &o);
            if !o.thinking.is_empty() {
                println!(
                    "  思考：{}",
                    o.thinking
                        .chars()
                        .take(200)
                        .collect::<String>()
                        .replace('\n', " ")
                );
            }
            if !o.text.is_empty() {
                println!(
                    "  回复：{}",
                    o.text
                        .chars()
                        .take(600)
                        .collect::<String>()
                        .replace('\n', " ")
                );
            }
            for (id, name, args) in &o.tool_calls {
                println!("  工具：{name}({args})  id={id}");
            }
            if o.error.is_some() {
                std::process::exit(1);
            }
        }
        "call" => {
            // 机器可读：从标准输入读一个完整的请求体（OpenAI Chat 形状的 JSON，含 messages / tools /
            // 图片等），发给出借方，把结果打印成**一行 JSON**。场景和断言放在驱动脚本里。
            // `--times N --concurrency C` 把同一个请求发 N 次，输出 N 行 JSON（用来测并发上限）。
            let model =
                take(&mut rest, "--model").unwrap_or_else(|| "kiro-claude-haiku-4.5".into());
            let channel_opt = take(&mut rest, "--channel");
            let peer_opt = take(&mut rest, "--peer");
            let secs: u64 = take(&mut rest, "--timeout")
                .and_then(|v| v.parse().ok())
                .unwrap_or(120);
            let times: usize = take(&mut rest, "--times")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let conc: usize = take(&mut rest, "--concurrency")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let mut raw = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw).ok();
            let payload: serde_json::Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("标准输入不是合法 JSON：{e}");
                    std::process::exit(2);
                }
            };
            let (node, chans) = match pick_peer(&svc, peer_opt.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    println!(
                        "{}",
                        serde_json::json!({ "ok": false, "error": { "code": "NO_PEER", "message": e } })
                    );
                    std::process::exit(1);
                }
            };
            let channel =
                channel_opt.unwrap_or_else(|| aetherhub_mesh::guess_channel(&chans, &model));
            let svc = Arc::new(svc);
            let sem = Arc::new(tokio::sync::Semaphore::new(conc.max(1)));
            let mut hs = Vec::new();
            for i in 0..times {
                let (svc, sem, payload) = (svc.clone(), sem.clone(), payload.clone());
                let (node, channel, model) = (node.clone(), channel.clone(), model.clone());
                hs.push(tokio::spawn(async move {
                    let _p = sem.acquire().await.unwrap();
                    let o = call(
                        &svc,
                        &node,
                        &channel,
                        &model,
                        payload,
                        Duration::from_secs(secs),
                    )
                    .await;
                    (i, o)
                }));
            }
            let mut any_err = false;
            for h in hs {
                let Ok((i, o)) = h.await else { continue };
                any_err |= o.error.is_some();
                println!(
                    "{}",
                    serde_json::json!({
                        "i": i,
                        "ok": o.error.is_none() && o.finish.is_some(),
                        "text": o.text,
                        "thinking": o.thinking,
                        "tool_calls": o.tool_calls.iter().map(|(id, name, args)| serde_json::json!({ "id": id, "name": name, "arguments": args })).collect::<Vec<_>>(),
                        "finish": o.finish,
                        "tokens": o.tokens,
                        "deltas": o.deltas,
                        "first_ms": o.first_ms,
                        "total_ms": o.total_ms,
                        "error": o.error.map(|(code, message)| serde_json::json!({ "code": code, "message": message })),
                    })
                );
            }
            if any_err {
                std::process::exit(1);
            }
        }
        "soak" => {
            let model =
                take(&mut rest, "--model").unwrap_or_else(|| "kiro-claude-haiku-4.5".into());
            let n: usize = take(&mut rest, "--n")
                .and_then(|v| v.parse().ok())
                .unwrap_or(12);
            let conc: usize = take(&mut rest, "--concurrency")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3);
            let peer_opt = take(&mut rest, "--peer");
            let (node, chans) = match pick_peer(&svc, peer_opt.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let channel = aetherhub_mesh::guess_channel(&chans, &model);
            let svc = Arc::new(svc);
            let results: Arc<Mutex<Vec<Outcome>>> = Arc::new(Mutex::new(Vec::new()));
            let sem = Arc::new(tokio::sync::Semaphore::new(conc));
            let started = Instant::now();
            let mut hs = Vec::new();
            for i in 0..n {
                let (svc, results, sem) = (svc.clone(), results.clone(), sem.clone());
                let (node, channel, model) = (node.clone(), channel.clone(), model.clone());
                hs.push(tokio::spawn(async move {
                    let _p = sem.acquire().await.unwrap();
                    let payload = serde_json::json!({
                        "model": model,
                        "messages": [{ "role": "user", "content": format!("第 {i} 次：用一句话说什么是递归") }],
                        "stream": true
                    });
                    let o = call(&svc, &node, &channel, &model, payload, Duration::from_secs(120)).await;
                    results.lock().unwrap().push(o);
                }));
            }
            for h in hs {
                let _ = h.await;
            }
            let rs = results.lock().unwrap().clone();
            let ok: Vec<_> = rs
                .iter()
                .filter(|o| o.error.is_none() && o.finish.is_some())
                .collect();
            let mut totals: Vec<u128> = ok.iter().map(|o| o.total_ms).collect();
            totals.sort_unstable();
            let pct = |q: f64| {
                totals
                    .get(((totals.len() as f64 * q) as usize).min(totals.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or(0)
            };
            println!(
                "{} 次，并发 {}，成功 {}，失败 {}，墙钟 {:.1}s · 总耗时 中位 {} ms / p90 {} ms / 最大 {} ms",
                n, conc, ok.len(), rs.len() - ok.len(), started.elapsed().as_secs_f32(), pct(0.5), pct(0.9), totals.last().copied().unwrap_or(0)
            );
            let mut errs: std::collections::BTreeMap<String, usize> = Default::default();
            for o in rs.iter().filter_map(|o| o.error.as_ref()) {
                *errs
                    .entry(format!(
                        "{}: {}",
                        o.0,
                        o.1.chars().take(90).collect::<String>()
                    ))
                    .or_default() += 1;
            }
            for (e, c) in errs {
                println!("  ✗ ×{c}  {e}");
            }
            if ok.len() != rs.len() {
                std::process::exit(1);
            }
        }
        other => {
            eprintln!("不认识的子命令：{other}");
            std::process::exit(2);
        }
    }
}
