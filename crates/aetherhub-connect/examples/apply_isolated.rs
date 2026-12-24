//! 把「一键接入」写出来的客户端配置落到一个隔离的 HOME 里，供端到端测试用。
//!
//! 和桌面应用里点「接入」走同一段代码（`aetherhub_connect::apply`），区别只有两处：
//! - 写到 `--home`，备份也放在 `--home` 下面，不碰真实的 `~/.claude`、`~/.codex`……；
//! - 钥匙从文件读，不进命令行参数（进程列表里别的进程看得见）。
//!
//! ```text
//! cargo run -p aetherhub-connect --example apply_isolated -- \
//!   --home /tmp/x --tool claude --base-url http://127.0.0.1:8695 \
//!   --key-file /tmp/k --model kiro/kiro-claude-sonnet-5 [--opus M] [--haiku M] [--fable M]
//! ```
//!
//! `--tool` 是 claude / codex / opencode / grok / pi / dsh。写进去的地址是
//! `<base-url>/client/<tool>`，和桌面应用一样。Claude Code 的四档别名沿用应用的写法：
//! 配置里是稳定档名，`--model` / `--opus` / `--haiku` / `--fable` 只是菜单里的显示名。

use aetherhub_connect::{
    apply, ensure_claude_onboarded, AuthEnv, ClaudeModels, Layout, Target, Tool, WireApi,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("apply_isolated: {why}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args: HashMap<String, String> = HashMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let Some(name) = flag.strip_prefix("--") else {
            return Err(format!("不认识的参数：{flag}"));
        };
        let value = it.next().ok_or_else(|| format!("--{name} 缺少取值"))?;
        args.insert(name.to_string(), value);
    }
    let need = |k: &str| args.get(k).cloned().ok_or_else(|| format!("缺少 --{k}"));

    let home = PathBuf::from(need("home")?);
    let tool_id = need("tool")?;
    let tool = Tool::parse(&tool_id).ok_or_else(|| {
        format!("--tool 只能是 claude / codex / opencode / grok / pi / dsh，收到 {tool_id}")
    })?;
    let root = need("base-url")?;
    let model = need("model")?;
    let key = std::fs::read_to_string(need("key-file")?)
        .map_err(|e| format!("读不了钥匙文件：{e}"))?
        .trim()
        .to_string();
    if key.is_empty() {
        return Err("钥匙文件是空的".into());
    }
    std::fs::create_dir_all(&home).map_err(|e| format!("建不了 {}：{e}", home.display()))?;

    let layout = Layout::new(home.clone(), home.join(".roviix/backups/clients"));
    let base_url = format!("{}/client/{}", root.trim_end_matches('/'), tool.id());

    let target = match tool {
        Tool::ClaudeCode => {
            let slot = |k: &str| args.get(k).cloned().unwrap_or_else(|| model.clone());
            Target {
                base_url,
                api_key: key,
                model: String::new(),
                claude: Some(ClaudeModels::gateway(
                    &model,
                    &slot("opus"),
                    &slot("haiku"),
                    &slot("fable"),
                    false,
                )),
                auth_env: AuthEnv::AuthToken,
                wire_api: WireApi::Responses,
            }
        }
        _ => Target::simple(base_url, key, model),
    };

    let applied = apply(&layout, tool, &target).map_err(|e| e.message)?;
    if tool == Tool::ClaudeCode {
        ensure_claude_onboarded(&home).map_err(|e| e.message)?;
    }
    for f in &applied.files {
        println!("{} {}", if f.created { "新建" } else { "改写" }, f.path);
    }
    Ok(())
}
