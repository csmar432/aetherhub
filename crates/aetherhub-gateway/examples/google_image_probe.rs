//! 两条 Google 出图链路真打一次：Antigravity（`v1internal:generateContent`，`image_gen`）
//! 与 Gemini 网页（网页版的「生成图片」工具 + 带登录态拉原图）。
//!
//! 单元测试只能证明我们发出去的报文是我们以为的样子，证明不了上游认不认。这个 example
//! 用本机库里的号各打一发，把结果打成一张表：出图成功就报尺寸和体积，失败就报归类和上游原话。
//!
//! ```bash
//! AETHERHUB_GATEWAY_PROBE=1 cargo run -p aetherhub-gateway --example google_image_probe
//! # 只打一条链路；打几个号（默认 2）；换画幅
//! AETHERHUB_GATEWAY_PROBE=1 IMAGE_PROBE_WHICH=agy IMAGE_PROBE_N=1 IMAGE_PROBE_SIZE=1024x1536 \
//!   cargo run -p aetherhub-gateway --example google_image_probe
//! ```
//!
//! **会花号的额度**：每成功一张就是一次真实出图。只读本机库，不打印凭证。
use aetherhub_antigravity::AntigravityService;
use aetherhub_gateway::antigravity::AntigravityUpstream;
use aetherhub_gateway::gemini_web::GeminiWebUpstream;
use aetherhub_gateway::images::ImageRequest;
use aetherhub_gateway::{Credential, DeviceIdentity, Upstream};
use aetherhub_gemini_web::GeminiWebService;
use aetherhub_store::{Db, SqliteSecrets};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    if std::env::var("AETHERHUB_GATEWAY_PROBE").ok().as_deref() != Some("1") {
        eprintln!(
            "这会用本机库里的号真的出几张图（花额度）。确认的话设 AETHERHUB_GATEWAY_PROBE=1 再跑。"
        );
        std::process::exit(2);
    }
    let which = std::env::var("IMAGE_PROBE_WHICH").unwrap_or_else(|_| "all".into());
    let want: usize = std::env::var("IMAGE_PROBE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let size = std::env::var("IMAGE_PROBE_SIZE").unwrap_or_else(|_| "1536x1024".into());
    let prompt = std::env::var("IMAGE_PROBE_PROMPT")
        .unwrap_or_else(|_| "a small red circle on a white background".into());

    let home = std::env::var("HOME").expect("没有 HOME");
    let dir = std::path::Path::new(&home).join("Library/Application Support/com.roviix.nexus");
    let db = Arc::new(Db::open(dir.join("nexus.db")).expect("打不开本机库"));
    let secrets = Arc::new(SqliteSecrets::new(db.clone()));

    let request = |model: &str| ImageRequest {
        model: model.to_string(),
        prompt: prompt.clone(),
        size: Some(size.clone()),
        ..ImageRequest::default()
    };

    if which == "all" || which == "agy" {
        println!("── Antigravity（size={size} → 画幅 + 清晰度）──");
        let accounts = Arc::new(AntigravityService::new(db.clone(), secrets.clone()));
        let upstream = AntigravityUpstream::new(accounts.clone());
        let list = accounts.list().unwrap_or_default();
        let usable: Vec<_> = list
            .iter()
            .filter(|a| a.enabled && a.status == aetherhub_antigravity::AntigravityStatus::Active)
            .take(want)
            .collect();
        if usable.is_empty() {
            println!("  （没有可用的 Antigravity 号）");
        }
        for account in usable {
            let label = account.label();
            let tier = account.tier.clone().unwrap_or_else(|| "-".into());
            let token = match accounts.access_token(account.id.as_str()).await {
                Ok(t) => t.expose().to_string(),
                Err(err) => {
                    println!("  {:<24} {tier:<6} 换 token 失败：{err}", mask(&label));
                    continue;
                }
            };
            let credential = Credential {
                label: label.clone(),
                access_token: token.clone(),
                identity: DeviceIdentity::derived(&token),
            };
            let outcome = upstream
                .image(&credential, &request("gemini-3.1-flash-image"))
                .await;
            println!("  {:<24} {tier:<6} → {}", mask(&label), say(outcome));
        }
    }

    if which == "all" || which == "web" {
        println!("\n── Gemini 网页（尺寸由上游定）──");
        let accounts = Arc::new(GeminiWebService::new(db.clone(), secrets.clone()));
        let upstream = GeminiWebUpstream::new(accounts.clone());
        let list = accounts.list().unwrap_or_default();
        let usable: Vec<_> = list
            .iter()
            .filter(|a| a.enabled && a.status == aetherhub_gemini_web::GeminiWebStatus::Active)
            .take(want)
            .collect();
        if usable.is_empty() {
            println!("  （没有可用的 Gemini 网页号 —— 这条链路这次没验到）");
        }
        for account in usable {
            let cookie = match accounts.cookie(account.id.as_str()) {
                Ok(c) => c.expose().to_string(),
                Err(err) => {
                    println!("  {:<24} 读 Cookie 失败：{err}", mask(&account.label));
                    continue;
                }
            };
            let credential = Credential {
                label: account.label.clone(),
                access_token: cookie,
                identity: DeviceIdentity::derived(&account.label),
            };
            let outcome = upstream.image(&credential, &request("gemini-image")).await;
            println!("  {:<24} → {}", mask(&account.label), say(outcome));
        }
    }
}

fn say(
    outcome: Result<aetherhub_gateway::GeneratedImage, aetherhub_gateway::UpstreamError>,
) -> String {
    match outcome {
        Ok(img) => format!(
            "✅ 出图 {} {} ({} KB)",
            img.size
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or_else(|| "尺寸未知".into()),
            img.mime,
            img.b64.len() * 3 / 4 / 1024
        ),
        Err(err) => format!(
            "[{}] {}",
            err.kind.as_str(),
            err.message
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(90)
                .collect::<String>()
        ),
    }
}

fn mask(label: &str) -> String {
    match label.split_once('@') {
        Some((user, domain)) => format!("{}***@{domain}", user.chars().take(2).collect::<String>()),
        None => "***".into(),
    }
}
