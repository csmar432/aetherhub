//! `aetherhub-connect` —— 一键接入：把客户端（Claude Code / Codex / OpenCode / Grok CLI / Pi /
//! DeepSeek Harness / Gemini CLI / Qwen Code / Factory Droid / Aider / Goose）的配置文件直接改到中转 API 上。
//!
//! 接入页原来只给「复制」：用户抄一段 JSON / TOML 回自己的配置文件里。桌面应用明明就在这台
//! 机器上、拿得到那些文件，让人手抄是把最容易错的一步留给了人。这个 crate 替他改：
//!
//! - **只动我们那几个键**，其余一字不改（`claude.rs` / `codex.rs`；YAML 见 `yamlx.rs`）；文件
//!   本来就坏的（不是合法 JSON / TOML / YAML）**拒绝改**，让人自己看；
//! - **动之前先备份**到 `~/.aetherhub/backups/clients/<tool>/`，并记一份清单；
//! - **可撤销**：按清单把备份拷回去；文件是我们建的就删掉；清单丢了就退回「只删我们的键」。
//!   客户端自己的凭证库（`strip_only`，里面有别家的钥匙）例外：撤销时只删我们那一把。
//!
//! 它只认三个字串 —— 地址、钥匙、模型 —— 从哪个号源来、钥匙怎么取，是 Tauri 层的事；
//! 这里不依赖 gateway / shop。写进去的键与前端 `relay/snippets.ts` 里「复制」给出的一致。

mod aider;
mod claude;
mod codex;
mod droid;
mod dsh;
pub mod env;
mod fsx;
mod gemini;
mod goose;
mod grok;
mod opencode;
mod pi;
mod qwencode;
mod yamlx;

pub use claude::{ensure_onboarded as ensure_claude_onboarded, ClaudeModels, ClaudeSlot};
pub use env::{env_conflicts, EnvConflict};

use aetherhub_core::{AppError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 一份配置里读出来的三样。各工具的 `inspect` 都交这个。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// 配置里的钥匙。只给 Tauri 层比对「是不是网关现在的口令」，不序列化出去。
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    /// `~/.claude/settings.json`
    ClaudeCode,
    /// `~/.codex/config.toml` + `~/.codex/auth.json`
    Codex,
    /// `~/.config/opencode/opencode.json`
    OpenCode,
    /// `~/.grok/config.toml`
    Grok,
    /// `~/.pi/agent/models.json` + `~/.pi/agent/settings.json`
    Pi,
    /// `~/.dsh/profiles/web/cordis.patch.yml` + `~/.dsh/.credentials.yaml`
    Dsh,
    /// `~/.gemini/settings.json` + `~/.gemini/.env`
    Gemini,
    /// `~/.qwen/settings.json` + `~/.qwen/.env`（绝不碰 `oauth_creds.json`）
    QwenCode,
    /// `~/.factory/settings.json`
    Droid,
    /// `~/.aider.conf.yml`
    Aider,
    /// `~/.config/goose/config.yaml` + `~/.config/goose/.env`（Windows 经 `Layout::discover`）
    Goose,
}

impl Tool {
    pub fn id(self) -> &'static str {
        match self {
            Tool::ClaudeCode => "claude",
            Tool::Codex => "codex",
            Tool::OpenCode => "opencode",
            Tool::Grok => "grok",
            Tool::Pi => "pi",
            Tool::Dsh => "dsh",
            Tool::Gemini => "gemini",
            Tool::QwenCode => "qwencode",
            Tool::Droid => "droid",
            Tool::Aider => "aider",
            Tool::Goose => "goose",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::ClaudeCode => "Claude Code",
            Tool::Codex => "Codex CLI",
            Tool::OpenCode => "OpenCode",
            Tool::Grok => "Grok CLI",
            Tool::Pi => "Pi",
            Tool::Dsh => "DeepSeek Harness",
            Tool::Gemini => "Gemini CLI",
            Tool::QwenCode => "Qwen Code",
            Tool::Droid => "Factory Droid",
            Tool::Aider => "Aider",
            Tool::Goose => "Goose",
        }
    }

    /// 前端用的 id（`relay/snippets.ts` 的 `Tool`）。
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Tool::ClaudeCode),
            "codex" => Some(Tool::Codex),
            "opencode" => Some(Tool::OpenCode),
            "grok" => Some(Tool::Grok),
            "pi" => Some(Tool::Pi),
            "dsh" => Some(Tool::Dsh),
            "gemini" => Some(Tool::Gemini),
            "qwencode" => Some(Tool::QwenCode),
            "droid" => Some(Tool::Droid),
            "aider" => Some(Tool::Aider),
            "goose" => Some(Tool::Goose),
            _ => None,
        }
    }
}

/// Claude Code 把钥匙写进哪个环境变量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthEnv {
    /// `ANTHROPIC_AUTH_TOKEN`，第三方中转的默认。
    #[default]
    AuthToken,
    /// `ANTHROPIC_API_KEY`，官方 API。
    ApiKey,
}

impl AuthEnv {
    pub fn as_env(self) -> &'static str {
        match self {
            AuthEnv::AuthToken => "ANTHROPIC_AUTH_TOKEN",
            AuthEnv::ApiKey => "ANTHROPIC_API_KEY",
        }
    }
}

/// Codex 的 `wire_api`。本地网关和云端走 Responses；OpenAI Chat 供应商走 `chat`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WireApi {
    #[default]
    Responses,
    Chat,
}

impl WireApi {
    pub fn as_str(self) -> &'static str {
        match self {
            WireApi::Responses => "responses",
            WireApi::Chat => "chat",
        }
    }
}

/// 要接到哪：地址（带不带 `/v1` 都行，这里会归一）、钥匙、模型。
///
/// `claude` 给了就按它写四档（接本地网关：稳定档名 + 显示名）；没给时四档都钉成 `model`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub claude: Option<ClaudeModels>,
    pub auth_env: AuthEnv,
    pub wire_api: WireApi,
}

impl Target {
    /// 一把钥匙、一个模型，四档都钉成它，认证走 `ANTHROPIC_AUTH_TOKEN`。
    pub fn simple(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            claude: None,
            auth_env: AuthEnv::AuthToken,
            wire_api: WireApi::Responses,
        }
    }

    /// 不带 `/v1` 的根地址：Anthropic 协议填这个。
    pub fn root_url(&self) -> String {
        self.base_url
            .trim()
            .trim_end_matches('/')
            .trim_end_matches("/v1")
            .trim_end_matches('/')
            .to_string()
    }

    /// 带 `/v1`：OpenAI / Responses 协议填这个。
    pub fn v1_url(&self) -> String {
        format!("{}/v1", self.root_url())
    }
}

/// 文件都在哪。`home` 是用户目录；`backups` 是 `~/.aetherhub/backups/clients`。
#[derive(Debug, Clone)]
pub struct Layout {
    pub home: PathBuf,
    pub backups: PathBuf,
    goose_dir: Option<PathBuf>,
}

fn discover_goose_dir(home: &Path) -> Option<PathBuf> {
    let win_fallback = home
        .join("AppData")
        .join("Roaming")
        .join("Block")
        .join("goose")
        .join("config");
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return Some(
                PathBuf::from(appdata)
                    .join("Block")
                    .join("goose")
                    .join("config"),
            );
        }
        return Some(win_fallback);
    }
    win_fallback.is_dir().then_some(win_fallback)
}

impl Layout {
    pub fn new(home: impl Into<PathBuf>, backups: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            backups: backups.into(),
            goose_dir: None,
        }
    }

    /// 按平台与本地目录探测客户端配置路径（例如 Windows 上 Block Goose 的 `%APPDATA%\Block\goose\config`）。
    pub fn discover(home: impl Into<PathBuf>, backups: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let backups = backups.into();
        let goose_dir = discover_goose_dir(&home);
        Self {
            home,
            backups,
            goose_dir,
        }
    }

    pub fn files(&self, tool: Tool) -> Vec<PathBuf> {
        match tool {
            Tool::ClaudeCode => vec![self.home.join(".claude").join("settings.json")],
            Tool::Codex => vec![self.home.join(".codex").join("config.toml")],
            Tool::OpenCode => vec![self
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json")],
            Tool::Grok => vec![self.home.join(".grok").join("config.toml")],
            Tool::Pi => {
                let agent = self.home.join(".pi").join("agent");
                vec![agent.join("models.json"), agent.join("settings.json")]
            }
            Tool::Dsh => {
                let home = self.home.join(".dsh");
                vec![
                    home.join("profiles").join("web").join("cordis.patch.yml"),
                    home.join(".credentials.yaml"),
                ]
            }
            Tool::Gemini => {
                let dir = self.home.join(".gemini");
                vec![dir.join("settings.json"), dir.join(".env")]
            }
            Tool::QwenCode => {
                let dir = self.home.join(".qwen");
                vec![dir.join("settings.json"), dir.join(".env")]
            }
            Tool::Droid => vec![self.home.join(".factory").join("settings.json")],
            Tool::Aider => vec![self.home.join(".aider.conf.yml")],
            Tool::Goose => {
                let dir = self
                    .goose_dir
                    .clone()
                    .unwrap_or_else(|| self.home.join(".config").join("goose"));
                vec![dir.join("config.yaml"), dir.join(".env")]
            }
        }
    }

    fn backup_dir(&self, tool: Tool) -> PathBuf {
        self.backups.join(tool.id())
    }

    fn manifest_path(&self, tool: Tool) -> PathBuf {
        self.backups.join(format!("{}.json", tool.id()))
    }
}

/// 某个工具此刻的配置指向哪。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    /// 主配置文件（Claude 的 settings.json / Codex 的 config.toml）。
    pub path: String,
    pub exists: bool,
    /// 文件里配的中转地址；没配、或配的不是我们能认的形状时为 `None`。
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// 有我们留下的接入清单 —— 也就是「可以撤销」。
    pub revertible: bool,
    /// 上次一键接入的时刻（清单里的）。
    pub applied_at: Option<String>,
    /// 配置里的钥匙。Tauri 层拿它和网关口令比对，**不出 IPC**。
    #[serde(skip)]
    pub api_key: Option<String>,
}

/// 一次接入写了哪些文件。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub files: Vec<AppliedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppliedFile {
    pub path: String,
    /// 之前没有这个文件，是我们建的。
    pub created: bool,
    /// 改之前拷的那份。
    pub backup: Option<String>,
}

/// 撤销的结果：哪些文件还原了、哪些删了。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reverted {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    /// 只删掉了我们的键：没有清单 / 备份，或是客户端自己也在写的文件。
    pub stripped: Vec<String>,
}

/// 落在备份目录里的接入清单：撤销靠它。**只在第一次接入时写**——连续接入两次，第二次的
/// 「改之前」已经是我们的东西了，拿它当备份撤销等于撤了个寂寞。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    at: String,
    files: Vec<AppliedFile>,
}

fn read_manifest(layout: &Layout, tool: Tool) -> Option<Manifest> {
    let text = std::fs::read_to_string(layout.manifest_path(tool)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_manifest(layout: &Layout, tool: Tool, m: &Manifest) -> Result<()> {
    let text = serde_json::to_string_pretty(m)
        .map_err(|e| AppError::internal(format!("接入清单序列化失败：{e}")))?;
    fsx::write_atomic(&layout.manifest_path(tool), &text)
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name().and_then(|s| s.to_str())
}

/// dsh 的凭证文件与 Codex 的 `auth.json`：里面有别家的钥匙或原生 OAuth `tokens`，客户端运行中也会写它。
/// 撤销时只删我们那一把，不拿接入前的备份覆盖、也不盲删整份文件。
fn strip_only(tool: Tool, path: &Path) -> bool {
    (tool == Tool::Dsh && file_name(path) == Some(".credentials.yaml"))
        || (tool == Tool::Codex && file_name(path) == Some("auth.json"))
}

pub fn inspect(layout: &Layout, tool: Tool) -> Result<Inspection> {
    let files = layout.files(tool);
    let main = &files[0];
    let text = fsx::read_opt(main)?;
    // 第二份文件（Pi 的 settings.json、dsh 的凭证）只用来补模型和钥匙：读不出来就当没有，
    // 不让整页状态跟着报错。
    let second = || files.get(1).and_then(|p| fsx::read_opt(p).ok().flatten());
    let seen = match tool {
        Tool::ClaudeCode => claude::inspect(text.as_deref()),
        Tool::Codex => codex::inspect_config(text.as_deref()),
        Tool::OpenCode => opencode::inspect(text.as_deref()),
        Tool::Grok => grok::inspect(text.as_deref()),
        Tool::Pi => pi::inspect(text.as_deref(), second().as_deref()),
        Tool::Dsh => dsh::inspect(text.as_deref(), second().as_deref()),
        Tool::Gemini => gemini::inspect(text.as_deref(), second().as_deref()),
        Tool::QwenCode => qwencode::inspect(text.as_deref(), second().as_deref()),
        Tool::Droid => droid::inspect(text.as_deref()),
        Tool::Aider => aider::inspect(text.as_deref()),
        Tool::Goose => goose::inspect(text.as_deref(), second().as_deref()),
    };
    let manifest = read_manifest(layout, tool);
    Ok(Inspection {
        path: display(main),
        exists: text.is_some(),
        base_url: seen.base_url,
        model: seen.model,
        revertible: manifest.is_some(),
        applied_at: manifest.map(|m| m.at),
        api_key: seen.api_key,
    })
}

/// 接入：合并 → 备份 → 原子写。所有文件先合并好再动盘：哪一份看不懂（坏文件、没法安全地改），
/// 一份都不写。写的时候某一份失败就停在那儿（已写的文件留着——它们各自完整，撤销能收回来）。
pub fn apply(layout: &Layout, tool: Tool, target: &Target) -> Result<Applied> {
    let mut written = Vec::new();
    // 已经有清单 = 之前接过：备份沿用第一次的，不再拿「我们自己写的」当备份。
    let first_time = read_manifest(layout, tool).is_none();
    let mut manifest_files = Vec::new();

    let mut planned = Vec::new();
    for path in layout.files(tool) {
        let existing = fsx::read_opt(&path)?;
        let merged = match (tool, file_name(&path)) {
            (Tool::ClaudeCode, _) => claude::merge(existing.as_deref(), target)?,
            (Tool::Codex, _) => codex::merge_config(existing.as_deref(), target)?,
            (Tool::OpenCode, _) => opencode::merge(existing.as_deref(), target)?,
            (Tool::Grok, _) => grok::merge(existing.as_deref(), target)?,
            (Tool::Pi, Some("settings.json")) => pi::merge_settings(existing.as_deref(), target)?,
            (Tool::Pi, _) => pi::merge_models(existing.as_deref(), target)?,
            (Tool::Dsh, Some(".credentials.yaml")) => {
                dsh::merge_credentials(existing.as_deref(), target)?
            }
            (Tool::Dsh, _) => dsh::merge_patch(existing.as_deref(), target)?,
            (Tool::Gemini, Some(".env")) => gemini::merge_env(existing.as_deref(), target)?,
            (Tool::Gemini, _) => gemini::merge_settings(existing.as_deref(), target)?,
            (Tool::QwenCode, Some(".env")) => qwencode::merge_env(existing.as_deref(), target)?,
            (Tool::QwenCode, _) => qwencode::merge_settings(existing.as_deref(), target)?,
            (Tool::Droid, _) => droid::merge(existing.as_deref(), target)?,
            (Tool::Aider, _) => aider::merge(existing.as_deref(), target)?,
            (Tool::Goose, Some(".env")) => goose::merge_env(existing.as_deref(), target)?,
            (Tool::Goose, _) => goose::merge_config(existing.as_deref(), target)?,
        };
        planned.push((path, existing, merged));
    }

    let manifest_at = aetherhub_core::now_iso();
    for (path, existing, merged) in planned {
        let backup = if first_time && !strip_only(tool, &path) {
            fsx::backup(&path, &layout.backup_dir(tool))?
        } else {
            None
        };
        fsx::write_atomic(&path, &merged)?;
        let file = AppliedFile {
            path: display(&path),
            created: existing.is_none(),
            backup: backup.as_deref().map(display),
        };
        manifest_files.push(file.clone());
        written.push(file);
        if first_time {
            write_manifest(
                layout,
                tool,
                &Manifest {
                    at: manifest_at.clone(),
                    files: manifest_files.clone(),
                },
            )?;
        }
    }
    Ok(Applied { files: written })
}

/// 撤销接入。有清单：按清单还原 / 删除；没清单：把我们的键从文件里剔掉。
pub fn revert(layout: &Layout, tool: Tool) -> Result<Reverted> {
    let mut out = Reverted {
        restored: vec![],
        removed: vec![],
        stripped: vec![],
    };
    match read_manifest(layout, tool) {
        Some(m) => {
            for f in &m.files {
                let path = PathBuf::from(&f.path);
                if strip_only(tool, &path) {
                    strip_file(tool, &path, &mut out)?;
                    continue;
                }
                match &f.backup {
                    Some(b) if Path::new(b).is_file() => {
                        fsx::restore(Path::new(b), &path)?;
                        out.restored.push(f.path.clone());
                    }
                    _ if f.created => {
                        fsx::remove_if_exists(&path)?;
                        out.removed.push(f.path.clone());
                    }
                    _ => {
                        // 有过原文件、备份却不在了：退回剔键。
                        strip_file(tool, &path, &mut out)?;
                    }
                }
            }
            if tool == Tool::Codex
                && !m
                    .files
                    .iter()
                    .any(|f| file_name(Path::new(&f.path)) == Some("auth.json"))
            {
                strip_file(
                    Tool::Codex,
                    &layout.home.join(".codex").join("auth.json"),
                    &mut out,
                )?;
            }
            fsx::remove_if_exists(&layout.manifest_path(tool))?;
        }
        None => {
            for path in layout.files(tool) {
                strip_file(tool, &path, &mut out)?;
            }
            if tool == Tool::Codex {
                strip_file(
                    Tool::Codex,
                    &layout.home.join(".codex").join("auth.json"),
                    &mut out,
                )?;
            }
        }
    }
    Ok(out)
}

fn strip_file(tool: Tool, path: &Path, out: &mut Reverted) -> Result<()> {
    let Some(existing) = fsx::read_opt(path)? else {
        return Ok(());
    };
    let stripped = match (tool, file_name(path)) {
        (Tool::ClaudeCode, _) => claude::strip(&existing)?,
        (Tool::Codex, Some("auth.json")) => codex::strip_auth(&existing)?,
        (Tool::Codex, _) => codex::strip_config(&existing)?,
        (Tool::OpenCode, _) => opencode::strip(&existing)?,
        (Tool::Grok, _) => grok::strip(&existing)?,
        (Tool::Pi, Some("settings.json")) => pi::strip_settings(&existing)?,
        (Tool::Pi, _) => pi::strip_models(&existing)?,
        (Tool::Dsh, Some(".credentials.yaml")) => dsh::strip_credentials(&existing)?,
        (Tool::Dsh, _) => dsh::strip_patch(&existing)?,
        (Tool::Gemini, Some(".env")) => gemini::strip_env(&existing)?,
        (Tool::Gemini, _) => gemini::strip_settings(&existing)?,
        (Tool::QwenCode, Some(".env")) => qwencode::strip_env(&existing)?,
        (Tool::QwenCode, _) => qwencode::strip_settings(&existing)?,
        (Tool::Droid, _) => droid::strip_settings(&existing)?,
        (Tool::Aider, _) => aider::strip(&existing)?,
        (Tool::Goose, Some(".env")) => goose::strip_env(&existing)?,
        (Tool::Goose, _) => goose::strip_config(&existing)?,
    };
    match stripped {
        Some(text) if text == existing => {}
        Some(text) => {
            fsx::write_atomic(path, &text)?;
            out.stripped.push(display(path));
        }
        None => {
            fsx::remove_if_exists(path)?;
            out.removed.push(display(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        (dir, l)
    }

    fn target(url: &str) -> Target {
        Target::simple(url, "nx-secret", "claude-sonnet-5")
    }

    #[test]
    fn target_urls_are_normalised() {
        let t = target("http://127.0.0.1:8787/v1/");
        assert_eq!(t.root_url(), "http://127.0.0.1:8787");
        assert_eq!(t.v1_url(), "http://127.0.0.1:8787/v1");
        assert_eq!(
            target("https://relay.example.com").v1_url(),
            "https://relay.example.com/v1"
        );
    }

    #[test]
    fn apply_on_a_fresh_machine_creates_files_and_revert_removes_them() {
        let (_d, l) = layout();
        let before = inspect(&l, Tool::ClaudeCode).unwrap();
        assert!(!before.exists);
        assert!(!before.revertible);

        let applied = apply(&l, Tool::ClaudeCode, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(applied.files.len(), 1);
        assert!(applied.files[0].created);
        assert!(applied.files[0].backup.is_none());

        let after = inspect(&l, Tool::ClaudeCode).unwrap();
        assert!(after.exists);
        assert_eq!(after.base_url.as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(after.model.as_deref(), Some("claude-sonnet-5"));
        assert!(after.revertible);
        assert!(after.applied_at.is_some());

        let r = revert(&l, Tool::ClaudeCode).unwrap();
        assert_eq!(r.removed.len(), 1);
        assert!(!l.home.join(".claude/settings.json").exists());
        assert!(!inspect(&l, Tool::ClaudeCode).unwrap().revertible);
    }

    #[test]
    fn apply_backs_up_an_existing_file_and_revert_restores_it_byte_for_byte() {
        let (_d, l) = layout();
        // 和 lib 里一样分段 join：Windows 上 `join(".codex/config.toml")` 会保留正斜杠，
        // 与 revert 回报的 `\` 路径字面不等。
        let path = l.home.join(".codex").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# mine\nmodel_provider = \"openai\"\nmodel = \"gpt-4.1\"\n";
        std::fs::write(&path, original).unwrap();

        let applied = apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(applied.files.len(), 1);
        let cfg = &applied.files[0];
        assert!(!cfg.created);
        let backup = cfg.backup.as_ref().expect("原文件要有备份");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
        assert!(
            !l.home.join(".codex/auth.json").exists(),
            "接入不该创建或污染 auth.json"
        );

        let now = std::fs::read_to_string(&path).unwrap();
        assert!(now.starts_with("# mine"));
        assert!(now.contains("[model_providers.nexus]"));
        let insp = inspect(&l, Tool::Codex).unwrap();
        assert_eq!(insp.base_url.as_deref(), Some("http://127.0.0.1:8787/v1"));

        // 再接一次（换云端）：不再备份，清单仍是第一次的。
        let again = apply(&l, Tool::Codex, &target("https://relay.example.com")).unwrap();
        assert!(again.files.iter().all(|f| f.backup.is_none()));
        assert_eq!(
            inspect(&l, Tool::Codex).unwrap().base_url.as_deref(),
            Some("https://relay.example.com/v1")
        );

        let r = revert(&l, Tool::Codex).unwrap();
        assert_eq!(r.restored, vec![path.display().to_string()]);
        assert!(r.removed.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!l.home.join(".codex/auth.json").exists());
    }

    #[test]
    fn codex_apply_keeps_oauth_tokens_and_revert_cleans_legacy_nexus_key() {
        let (_d, l) = layout();
        let auth_path = l.home.join(".codex").join("auth.json");
        std::fs::create_dir_all(auth_path.parent().unwrap()).unwrap();
        let oauth_only = r#"{"tokens":{"access_token":"chatgpt-jwt"}}"#;
        std::fs::write(&auth_path, oauth_only).unwrap();

        apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            oauth_only,
            "apply 不能往 auth.json 塞 OPENAI_API_KEY"
        );

        // 模拟旧版留下的 nx- 钥匙与 OAuth tokens 共存：revert 时只剔 nx- 钥匙，保留 tokens。
        std::fs::write(
            &auth_path,
            r#"{"OPENAI_API_KEY":"nx-legacy","tokens":{"access_token":"chatgpt-jwt"}}"#,
        )
        .unwrap();
        let r = revert(&l, Tool::Codex).unwrap();
        assert_eq!(r.stripped, vec![auth_path.display().to_string()]);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert!(v.get("OPENAI_API_KEY").is_none());
        assert_eq!(v["tokens"]["access_token"], "chatgpt-jwt");
    }

    #[test]
    fn revert_without_a_manifest_only_strips_our_keys() {
        let (_d, l) = layout();
        let path = l.home.join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 像是用户照「复制」手抄进去的：没有我们的清单。
        std::fs::write(
            &path,
            r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8787","ANTHROPIC_MODEL":"m","KEEP":"1"}}"#,
        )
        .unwrap();
        let r = revert(&l, Tool::ClaudeCode).unwrap();
        assert_eq!(r.stripped.len(), 1);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["env"]["KEEP"], "1");
        assert!(v["env"].get("ANTHROPIC_BASE_URL").is_none());
    }

    #[test]
    fn a_broken_config_is_left_untouched() {
        let (_d, l) = layout();
        let path = l.home.join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ definitely not json").unwrap();
        let err = apply(&l, Tool::ClaudeCode, &target("http://x")).unwrap_err();
        assert!(err.message.contains("不是合法的 JSON"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ definitely not json"
        );
        assert!(!l.backups.join("claude.json").exists(), "没写就不该留清单");
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, l) = layout();
        apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        for f in l.files(Tool::Codex) {
            let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", f.display());
        }
    }

    #[test]
    fn gemini_and_qwencode_connect_lifecycle_and_env_checks() {
        assert_eq!(Tool::parse("gemini"), Some(Tool::Gemini));
        assert_eq!(Tool::parse("qwencode"), Some(Tool::QwenCode));
        assert_eq!(Tool::Gemini.id(), "gemini");
        assert_eq!(Tool::QwenCode.id(), "qwencode");

        let (_d, l) = layout();
        let gemini_target = Target::simple(
            "http://127.0.0.1:8787/client/gemini/v1",
            "sk_test_1",
            "gemini-2.5-pro",
        );
        let applied_g = apply(&l, Tool::Gemini, &gemini_target).unwrap();
        assert_eq!(applied_g.files.len(), 2);
        let insp_g = inspect(&l, Tool::Gemini).unwrap();
        assert_eq!(
            insp_g.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/gemini")
        );
        assert_eq!(insp_g.api_key.as_deref(), Some("sk_test_1"));
        assert_eq!(insp_g.model.as_deref(), Some("gemini-2.5-pro"));
        let rev_g = revert(&l, Tool::Gemini).unwrap();
        assert_eq!(rev_g.removed.len(), 2);

        let qwen_dir = l.home.join(".qwen");
        std::fs::create_dir_all(&qwen_dir).unwrap();
        let oauth_path = qwen_dir.join("oauth_creds.json");
        let oauth_raw =
            r#"{"access_token":"tok_test_1","refresh_token":"rt-qwen-0123456789abcdef"}"#;
        std::fs::write(&oauth_path, oauth_raw).unwrap();

        let qwen_target = Target::simple(
            "http://127.0.0.1:8787/client/qwencode",
            "sk_test_2",
            "qwen3-coder-plus",
        );
        let applied_q = apply(&l, Tool::QwenCode, &qwen_target).unwrap();
        assert_eq!(applied_q.files.len(), 2);
        assert_eq!(std::fs::read_to_string(&oauth_path).unwrap(), oauth_raw);
        let insp_q = inspect(&l, Tool::QwenCode).unwrap();
        assert_eq!(
            insp_q.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/qwencode/v1")
        );
        assert_eq!(insp_q.api_key.as_deref(), Some("sk_test_2"));
        assert_eq!(insp_q.model.as_deref(), Some("qwen3-coder-plus"));
        let rev_q = revert(&l, Tool::QwenCode).unwrap();
        assert_eq!(rev_q.removed.len(), 2);
        assert_eq!(std::fs::read_to_string(&oauth_path).unwrap(), oauth_raw);
    }

    #[test]
    fn droid_aider_and_goose_connect_lifecycle() {
        assert_eq!(Tool::parse("droid"), Some(Tool::Droid));
        assert_eq!(Tool::parse("aider"), Some(Tool::Aider));
        assert_eq!(Tool::parse("goose"), Some(Tool::Goose));
        assert_eq!(Tool::Droid.id(), "droid");
        assert_eq!(Tool::Droid.label(), "Factory Droid");
        assert_eq!(Tool::Aider.id(), "aider");
        assert_eq!(Tool::Aider.label(), "Aider");
        assert_eq!(Tool::Goose.id(), "goose");
        assert_eq!(Tool::Goose.label(), "Goose");

        let (_d, l) = layout();

        let droid_target = Target::simple(
            "http://127.0.0.1:8787/client/droid/v1",
            "tok_test_1",
            "claude-sonnet-5",
        );
        assert_eq!(
            apply(&l, Tool::Droid, &droid_target).unwrap().files.len(),
            1
        );
        let insp_d = inspect(&l, Tool::Droid).unwrap();
        assert_eq!(
            insp_d.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/droid")
        );
        assert_eq!(insp_d.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(insp_d.api_key.as_deref(), Some("tok_test_1"));
        assert_eq!(revert(&l, Tool::Droid).unwrap().removed.len(), 1);

        let aider_target = Target::simple(
            "http://127.0.0.1:8787/client/aider",
            "sk-sp-test1",
            "openai/gpt-4.1",
        );
        assert_eq!(
            apply(&l, Tool::Aider, &aider_target).unwrap().files.len(),
            1
        );
        let insp_a = inspect(&l, Tool::Aider).unwrap();
        assert_eq!(
            insp_a.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/aider/v1")
        );
        assert_eq!(insp_a.model.as_deref(), Some("gpt-4.1"));
        assert_eq!(insp_a.api_key.as_deref(), Some("sk-sp-test1"));
        assert_eq!(revert(&l, Tool::Aider).unwrap().removed.len(), 1);

        let goose_target = Target::simple(
            "http://127.0.0.1:8787/client/goose/v1",
            "oc_test_1",
            "claude-sonnet-5",
        );
        assert_eq!(
            apply(&l, Tool::Goose, &goose_target).unwrap().files.len(),
            2
        );
        let insp_g = inspect(&l, Tool::Goose).unwrap();
        assert_eq!(
            insp_g.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/goose")
        );
        assert_eq!(insp_g.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(insp_g.api_key.as_deref(), Some("oc_test_1"));
        assert_eq!(revert(&l, Tool::Goose).unwrap().removed.len(), 2);
    }
}
