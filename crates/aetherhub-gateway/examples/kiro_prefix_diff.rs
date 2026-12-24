//! 离线看缓存友好度：把录下来的客户端请求逐个走一遍网关自己的解析和 Kiro 请求构造，
//! 再逐条比较相邻两次请求「发给 Kiro 的消息序列」，看它们在哪一条分叉。
//!
//! Kiro 的提示词缓存按消息整条对（实测：同一条消息里改一行，这条和它之后的全部缓存都失效；
//! 只改当前这条消息，前面的缓存照常命中）。所以相邻两次请求的 history 越长地一致，缓存命中越高。
//!
//! ```text
//! cargo run -p aetherhub-gateway --example kiro_prefix_diff -- <录制目录> [模型，默认 kiro-claude-haiku-4.5]
//! ```
//! 录制目录里是 `req-*.json`：`{ "url": …, "body": "<请求体原文>" }`（见 /tmp 里的 rec-proxy 做法，
//! 或任何能存下客户端请求体的代理）。不联网，不需要任何账号。
use aetherhub_gateway::inbound::{parse::parse_request, Dialect};
use serde_json::Value;
use std::path::PathBuf;

fn dialect_of(url: &str) -> Dialect {
    if url.contains("/chat/completions") {
        Dialect::OpenAiChat
    } else if url.contains("/responses") {
        Dialect::OpenAiResponses
    } else {
        Dialect::AnthropicMessages
    }
}

/// 一次请求里「按顺序发给 Kiro 的消息」：history 里每条，再加当前这条。
fn sequence(body: &Value) -> Vec<String> {
    let state = &body["conversationState"];
    let mut out: Vec<String> = state["history"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|m| m.to_string())
        .collect();
    out.push(state["currentMessage"].to_string());
    out
}

fn head(s: &str) -> String {
    let v: Value = serde_json::from_str(s).unwrap_or(Value::Null);
    let (role, text) = if let Some(u) = v.get("userInputMessage") {
        ("user", u["content"].as_str().unwrap_or(""))
    } else {
        (
            "assistant",
            v["assistantResponseMessage"]["content"]
                .as_str()
                .unwrap_or(""),
        )
    };
    let flat: String = text.chars().take(70).collect::<String>().replace('\n', "⏎");
    format!("{role}:{flat}")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(
        args.next()
            .expect("用法：kiro_prefix_diff <录制目录> [模型]"),
    );
    let model = args
        .next()
        .unwrap_or_else(|| "kiro-claude-haiku-4.5".into());
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("读录制目录")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("req-") && n.ends_with(".json"))
        })
        .collect();
    files.sort();

    // --rebuild-twice：同一个录下来的请求隔几秒构造两次，看「什么都没变」时发给 Kiro 的内容是否一样。
    if std::env::args().any(|a| a == "--rebuild-twice") {
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
        let url = raw["url"].as_str().unwrap_or("");
        let body: Value = serde_json::from_str(raw["body"].as_str().unwrap_or("{}")).unwrap();
        let build = || {
            let mut r = parse_request(dialect_of(url), &body, None).unwrap().request;
            r.model = model.clone();
            sequence(
                &aetherhub_gateway::kiro::build_body(
                    &r,
                    &aetherhub_kiro::upstream_model(&model),
                    None,
                )
                .0,
            )
        };
        let a = build();
        std::thread::sleep(std::time::Duration::from_secs(3));
        let b = build();
        let common = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
        println!(
            "同一个请求隔 3 秒构造两次：共 {} 条消息，共同前缀 {common} 条",
            a.len()
        );
        if common < a.len() {
            println!(
                "  第 {common} 条开头：\n    甲 {}\n    乙 {}",
                head(&a[common]),
                head(&b[common])
            );
        }
        return;
    }
    // 按 Claude 的规则预测（读缓存有尾部长度限制）；gpt 的是普通前缀缓存，不受限。
    let mut replay = aetherhub_gateway::kiro::cache::Replay::new(true);
    let mut prev: Option<Vec<String>> = None;
    let mut prev_chars = 0usize;
    for (i, f) in files.iter().enumerate() {
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
        let url = raw["url"].as_str().unwrap_or("");
        let body: Value = serde_json::from_str(raw["body"].as_str().unwrap_or("{}")).unwrap();
        let parsed = match parse_request(dialect_of(url), &body, None) {
            Ok(p) => p,
            Err(e) => {
                println!("#{i:02} 解析失败：{e:?}");
                continue;
            }
        };
        let mut request = parsed.request;
        request.model = model.clone();
        // 和网关真实路径一样：对外名（kiro-claude-…）先换成上游名再构造。
        let upstream_name = aetherhub_kiro::upstream_model(&model);
        let (kiro_body, _) = aetherhub_gateway::kiro::build_body(&request, &upstream_name, None);
        // --dump <目录>：把真正发给 Kiro 的请求体原样写出来，可以拿去对真上游重放、比较计费。
        if let Some(at) = std::env::args().position(|a| a == "--dump") {
            if let Some(out) = std::env::args().nth(at + 1) {
                let _ = std::fs::create_dir_all(&out);
                let _ = std::fs::write(format!("{out}/kiro-{i:03}.json"), kiro_body.to_string());
            }
        }
        if std::env::args().any(|a| a == "--predict") {
            let (prefix, total_chars) = replay.next(&kiro_body, 20);
            // 尾部 = 边界之后到请求末尾。字符数换成 token 只能粗估（中英文混排约 3 字符 1 个 token）；
            // 尾部超过约 1600 token 上游就读不到，约 250 token 以内读满，见 cache 模块。
            let tail_tokens = ((1.0 - prefix) * total_chars as f32 / 3.0) as u32;
            println!(
                "#{i:02} 前缀占 {:.0}%，尾部约 {tail_tokens} token（按每个请求隔 20 秒算）",
                prefix * 100.0
            );
        }
        let seq = sequence(&kiro_body);
        let chars: usize = seq.iter().map(|s| s.chars().count()).sum();
        match &prev {
            None => println!("#{i:02} 首个请求：{} 条消息，{} 字符", seq.len(), chars),
            Some(p) => {
                let common = seq.iter().zip(p.iter()).take_while(|(a, b)| a == b).count();
                // 缓存最多能复用到「上一次的最后一条之前」：上一次的当前消息进了这次的 history，内容可能变了。
                let reusable_chars: usize =
                    seq.iter().take(common).map(|s| s.chars().count()).sum();
                let pct = 100.0 * reusable_chars as f64 / chars.max(1) as f64;
                println!(
                    "#{i:02} {} 条消息，{} 字符；与上一次共同前缀 {common} 条（{pct:.0}% 的字符能命中缓存）",
                    seq.len(),
                    chars
                );
                if common < seq.len().min(p.len()).saturating_sub(1) || common <= 2 {
                    let a = seq.get(common).map(|s| head(s)).unwrap_or_default();
                    let b = p.get(common).map(|s| head(s)).unwrap_or_default();
                    println!("      分叉在第 {common} 条：\n        这次  {a}\n        上次  {b}");
                    if let (Some(x), Some(y)) = (seq.get(common), p.get(common)) {
                        let xs: Vec<char> = x.chars().collect();
                        let ys: Vec<char> = y.chars().collect();
                        let at = xs.iter().zip(ys.iter()).take_while(|(a, b)| a == b).count();
                        let ctx = |v: &[char]| -> String {
                            v[at.saturating_sub(30)..(at + 50).min(v.len())]
                                .iter()
                                .collect::<String>()
                                .replace('\n', "⏎")
                        };
                        println!("        首个差异（第 {at} 个字符附近）：\n          这次 …{}\n          上次 …{}", ctx(&xs), ctx(&ys));
                    }
                }
            }
        }
        prev_chars = chars;
        prev = Some(seq);
    }
    let _ = prev_chars;
}
