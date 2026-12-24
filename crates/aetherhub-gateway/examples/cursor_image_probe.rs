//! Cursor 出图到底哪种号出得了：拿本机库里的号逐个真打一次 `AiService/RunGenerateImage`。
//!
//! 代码层面出图一直是通的，但服务端有一道账号级门禁（`ERROR_NOT_HIGH_ENOUGH_PERMISSIONS`
//! 「Developer, Sand, training, or local agent loop access required」）。那道门到底挡的是谁，
//! 只有真打一次才知道——这决定我们该不该把 Cursor 的出图模型摆在界面上。
//!
//! 这个 example 回答一个问题：**「有 Bot（sand）权限」是不是出图的充分条件？**
//! 它按库里的用量快照把号分成「sand 放行」和「sand 被拦」两组，每组各打几个，打成一张表。
//!
//! ```bash
//! AETHERHUB_GATEWAY_PROBE=1 cargo run -p aetherhub-gateway --example cursor_image_probe
//! # 每组最多打几个号（默认 2）；0 = 不限
//! AETHERHUB_GATEWAY_PROBE=1 IMAGE_PROBE_PER_GROUP=3 cargo run -p aetherhub-gateway --example cursor_image_probe
//! ```
//!
//! **会花号的额度**：每成功一张就是一次真实出图。所以默认每组只打 2 个。
//! 和别的 probe 一样只读本机库、不打印任何凭证；用的是号池自己的 refresh（网关平时就这么做），
//! 不碰 Cursor IDE 手里那把 token。
use aetherhub_accounts::AccountsService;
use aetherhub_gateway::images::{self, ImageRequest};
use aetherhub_gateway::{DeviceIdentity, StreamConfig};
use aetherhub_store::{Db, SqliteSecrets};
use std::sync::Arc;

/// 库里这个号的 sand（Bot）通道是什么状态。出图门禁认的就是这个权限。
#[derive(Debug, PartialEq)]
enum Sand {
    Granted,
    Blocked,
    Unknown,
}

fn sand_of(usage: Option<&aetherhub_accounts::AccountUsage>) -> Sand {
    match usage.and_then(|u| u.bot.as_ref()) {
        None => Sand::Unknown,
        Some(bot) => match bot.access.as_deref() {
            Some("granted") => Sand::Granted,
            Some(_) => Sand::Blocked,
            None => Sand::Unknown,
        },
    }
}

#[tokio::main]
async fn main() {
    if std::env::var("AETHERHUB_GATEWAY_PROBE").ok().as_deref() != Some("1") {
        eprintln!(
            "这会用本机库里的 Cursor 号真的出几张图（花额度）。确认的话设 AETHERHUB_GATEWAY_PROBE=1 再跑。"
        );
        std::process::exit(2);
    }
    let per_group: usize = std::env::var("IMAGE_PROBE_PER_GROUP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    // 第二种用法：拿一个 sand 放行的号，把一串候选模型名逐个试一遍，找出服务端认哪个。
    // `-` 代表空串（让上游自己挑）。
    let sweep: Vec<String> = std::env::var("IMAGE_PROBE_MODELS")
        .ok()
        .map(|v| v.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();

    // 桌面端的库（Tauri 的 app_data_dir）。只读它，不动 Cursor 自己的登录态。
    let home = std::env::var("HOME").expect("没有 HOME");
    let dir = std::path::Path::new(&home).join("Library/Application Support/com.roviix.nexus");
    let db = Arc::new(Db::open(dir.join("nexus.db")).expect("打不开本机库"));
    let secrets = Arc::new(SqliteSecrets::new(db.clone()));
    let accounts = Arc::new(AccountsService::new(db.clone(), secrets));

    let all = accounts.repo.list().expect("读不到账号列表");
    println!("库里 {} 个 Cursor 号\n", all.len());

    // 分组：sand 放行的在前（最可能出得了图），被拦的各打几个做对照。
    let mut picked: Vec<(Sand, _)> = Vec::new();
    for want in [Sand::Granted, Sand::Blocked, Sand::Unknown] {
        let mut n = 0;
        for a in &all {
            if sand_of(a.usage.as_ref()) != want || !a.has_usable_session() {
                continue;
            }
            picked.push((
                match want {
                    Sand::Granted => Sand::Granted,
                    Sand::Blocked => Sand::Blocked,
                    Sand::Unknown => Sand::Unknown,
                },
                a.clone(),
            ));
            n += 1;
            if per_group > 0 && n >= per_group {
                break;
            }
        }
    }
    if picked.is_empty() {
        eprintln!("没有可用的号（要有活着的会话）。");
        std::process::exit(1);
    }

    let client = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap_or_default();
    let cfg = StreamConfig::default();

    if !sweep.is_empty() {
        let Some((_, account)) = picked.into_iter().find(|(s, _)| *s == Sand::Granted) else {
            eprintln!("没有 sand 放行的号，试模型名没有意义。");
            std::process::exit(1);
        };
        let session = accounts.session(&account.id).await.expect("换 token 失败");
        let token = session.access_token.expose().to_string();
        let identity = DeviceIdentity::derived(&token);
        println!("用 {} 逐个试模型名：\n", mask(&account.email));
        for name in &sweep {
            let model = if name == "-" { "" } else { name.as_str() };
            let request = ImageRequest {
                model: model.to_string(),
                prompt: "a small red circle on a white background".into(),
                ..ImageRequest::default()
            };
            let outcome = match images::generate(&client, &cfg, &token, &identity, &request).await {
                Ok(img) => format!(
                    "✅ 出图 {} {} ({} KB)",
                    img.size
                        .map(|(w, h)| format!("{w}x{h}"))
                        .unwrap_or_else(|| "尺寸未知".into()),
                    img.mime,
                    img.b64.len() * 3 / 4 / 1024
                ),
                Err(err) => format!("[{}] {}", err.kind.as_str(), first_line(&err.message)),
            };
            println!(
                "  {:<28} → {outcome}",
                if model.is_empty() { "(空)" } else { model }
            );
        }
        return;
    }

    let mut rows: Vec<(String, String, String, String)> = Vec::new();

    for (sand, account) in picked {
        let plan = account
            .usage
            .as_ref()
            .and_then(|u| u.plan.clone())
            .unwrap_or_else(|| "(无快照)".into());
        // 邮箱打码：这张表会贴进报告里。
        let who = mask(&account.email);
        let session = match accounts.session(&account.id).await {
            Ok(s) => s,
            Err(err) => {
                rows.push((
                    who,
                    plan,
                    format!("{sand:?}"),
                    format!("换 token 失败：{err}"),
                ));
                continue;
            }
        };
        let token = session.access_token.expose().to_string();
        let identity = DeviceIdentity::derived(&token);
        let request = ImageRequest {
            model: "nano-banana-2".into(),
            prompt: "a small red circle on a white background".into(),
            ..ImageRequest::default()
        };
        let outcome = match images::generate(&client, &cfg, &token, &identity, &request).await {
            Ok(img) => format!(
                "出图成功 {} {}",
                img.size
                    .map(|(w, h)| format!("{w}x{h}"))
                    .unwrap_or_else(|| "尺寸未知".into()),
                img.mime
            ),
            Err(err) => format!("[{}] {}", err.kind.as_str(), first_line(&err.message)),
        };
        println!("  {who:<22} {plan:<6} sand={sand:?}  →  {outcome}");
        rows.push((who, plan, format!("{sand:?}"), outcome));
    }

    let rule = "-".repeat(110);
    println!("\n{rule}");
    println!("{:<22} {:<8} {:<10} 出图结果", "号", "档位", "sand");
    println!("{rule}");
    for (who, plan, sand, outcome) in &rows {
        println!("{who:<22} {plan:<8} {sand:<10} {outcome}");
    }
    let ok = rows.iter().filter(|r| r.3.starts_with("出图成功")).count();
    println!("\n{ok}/{} 出图成功", rows.len());
}

fn mask(email: &str) -> String {
    match email.split_once('@') {
        Some((user, domain)) => {
            let head: String = user.chars().take(2).collect();
            format!("{head}***@{domain}")
        }
        None => "***".into(),
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(70).collect()
}
