//! 会让接入失效的环境变量。
//!
//! 配置文件写得再对，shell 里一行 `export` 就能把它架空：`CLAUDE_CONFIG_DIR` 让 Claude Code 去读
//! 另一份 settings.json，`CODEX_HOME` 让 Codex 读另一个目录，终端里残留的 `ANTHROPIC_API_KEY`
//! 和配置里的口令撞在一起……这些是「明明接入了却不生效」时最难查的原因，所以接入页把它们摆出来。
//!
//! 看两处：这个进程继承到的环境（从终端启动 Nexus 时就是终端的环境），和常见 shell 启动文件里的
//! `export`（从 Dock / 开始菜单启动时进程里看不到它们，但用户在终端里跑客户端时会生效）。
//! 只报、不改：删用户的 shell 配置不是一个接入工具该做的事。

use crate::Tool;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnvConflict {
    pub name: String,
    /// 值（像钥匙的只留开头几位）。
    pub value: String,
    /// `环境变量` 或 `~/.zshrc:12`。
    pub source: String,
    /// 它会怎么影响这个客户端。
    pub effect: String,
}

enum Rule {
    Exact(&'static str, &'static str),
    Prefix(&'static str, &'static str),
}

impl Rule {
    fn matches(&self, name: &str) -> Option<&'static str> {
        match self {
            Rule::Exact(n, effect) => (name == *n).then_some(*effect),
            Rule::Prefix(p, effect) => name.starts_with(p).then_some(*effect),
        }
    }
}

fn rules(tool: Tool) -> &'static [Rule] {
    match tool {
        Tool::ClaudeCode => &[
            Rule::Exact(
                "CLAUDE_CONFIG_DIR",
                "Claude Code 会去读这个目录里的 settings.json，接入写的那份不生效。",
            ),
            Rule::Exact(
                "CLAUDE_CODE_USE_BEDROCK",
                "Claude Code 会改走 AWS Bedrock，不经过接入配的地址。",
            ),
            Rule::Exact(
                "CLAUDE_CODE_USE_VERTEX",
                "Claude Code 会改走 Google Vertex，不经过接入配的地址。",
            ),
            Rule::Exact(
                "ANTHROPIC_API_KEY",
                "和配置里的口令同时在时，Claude Code 可能拿它认证，或者弹窗问用哪一把。",
            ),
            Rule::Exact(
                "ANTHROPIC_MODEL",
                "Claude Code 的默认模型会变成它；网关仍按档名认，但名字里没有档位时走主模型。",
            ),
            Rule::Prefix(
                "ANTHROPIC_",
                "终端里也设了这个变量，和配置里的值不一样时容易查不清到底用了哪个。",
            ),
        ],
        Tool::Codex => &[
            Rule::Exact(
                "CODEX_HOME",
                "Codex 会去读这个目录里的 config.toml，接入写的那份不生效。",
            ),
            Rule::Exact(
                "OPENAI_BASE_URL",
                "Codex 可能优先走这个环境变量指定的地址，覆盖 config.toml 里配的中转地址。",
            ),
        ],
        Tool::OpenCode => &[
            Rule::Exact(
                "OPENCODE_CONFIG",
                "OpenCode 会先读这个文件，接入写的 opencode.json 可能被它盖掉。",
            ),
            Rule::Exact(
                "OPENCODE_CONFIG_DIR",
                "OpenCode 会去读这个目录里的配置，接入写的那份可能不生效。",
            ),
        ],
        Tool::Grok => &[
            Rule::Exact(
                "GROK_HOME",
                "Grok CLI / Grok Build 终端会去读这个目录里的 config.toml，接入写的那份不生效。",
            ),
            Rule::Exact(
                "XAI_API_KEY",
                "Grok Build 终端在环境变量模式下可能优先拿这把密钥认证，覆盖 config.toml 里的网关口令。",
            ),
            Rule::Exact(
                "GROK_CODE_XAI_API_KEY",
                "Grok Build 终端会识别这把专用环境变量密钥，可能覆盖 config.toml 里的网关口令。",
            ),
            Rule::Exact(
                "GROK_OIDC_ISSUER",
                "Grok Build 终端会按这个企业 OIDC 地址发起认证。",
            ),
        ],
        Tool::Pi => &[Rule::Exact(
            "PI_CODING_AGENT_DIR",
            "Pi 会去读这个目录里的 models.json / settings.json，接入写的那份不生效。",
        )],
        Tool::Dsh => &[Rule::Exact(
            "DSH_HOME",
            "DeepSeek Harness 会去读这个目录里的配置和凭证，接入写在 ~/.dsh 的那份不生效。",
        )],
        Tool::Gemini => &[
            Rule::Exact(
                "GOOGLE_API_KEY",
                "Gemini CLI 可能优先拿 GOOGLE_API_KEY 认证，与 ~/.gemini/.env 里的 GEMINI_API_KEY 冲突。",
            ),
            Rule::Exact(
                "GEMINI_API_KEY",
                "终端环境变量里的 GEMINI_API_KEY 会覆盖 ~/.gemini/.env 里接入写入的网关口令。",
            ),
            Rule::Exact(
                "GOOGLE_GEMINI_BASE_URL",
                "终端环境变量里的 GOOGLE_GEMINI_BASE_URL 会覆盖 ~/.gemini/.env 里接入写入的网关地址。",
            ),
            Rule::Exact(
                "GEMINI_MODEL",
                "终端环境变量里的 GEMINI_MODEL 会覆盖 ~/.gemini/.env 里接入写入的默认模型。",
            ),
        ],
        Tool::QwenCode => &[
            Rule::Exact(
                "OPENAI_API_KEY",
                "终端环境变量里的 OPENAI_API_KEY 会覆盖 ~/.qwen/.env 里接入写入的网关口令。",
            ),
            Rule::Exact(
                "OPENAI_BASE_URL",
                "终端环境变量里的 OPENAI_BASE_URL 会覆盖 ~/.qwen/.env 里接入写入的网关地址。",
            ),
            Rule::Exact(
                "OPENAI_MODEL",
                "终端环境变量里的 OPENAI_MODEL 会覆盖 ~/.qwen/.env 里接入写入的默认模型。",
            ),
        ],
        Tool::Droid => &[
            Rule::Exact(
                "FACTORY_API_KEY",
                "Factory Droid 会优先尝试使用 FACTORY_API_KEY 登录官方服务，若未走网关请确认已在 /model 中选择 AetherHub 自定义模型。",
            ),
            Rule::Exact(
                "ANTHROPIC_API_KEY",
                "终端环境变量里的 ANTHROPIC_API_KEY 可能干扰自定义模型鉴权，与 ~/.factory/settings.json 里的网关口令冲突。",
            ),
            Rule::Exact(
                "ANTHROPIC_BASE_URL",
                "终端环境变量里的 ANTHROPIC_BASE_URL 可能覆盖 ~/.factory/settings.json 里的网关地址。",
            ),
        ],
        Tool::Aider => &[
            Rule::Exact(
                "OPENAI_API_BASE",
                "终端环境变量里的 OPENAI_API_BASE 可能与 ~/.aider.conf.yml 里的 openai-api-base 冲突。",
            ),
            Rule::Exact(
                "OPENAI_API_KEY",
                "终端环境变量里的 OPENAI_API_KEY 可能覆盖 ~/.aider.conf.yml 里接入写入的网关口令。",
            ),
            Rule::Exact(
                "AIDER_MODEL",
                "终端环境变量里的 AIDER_MODEL 会覆盖 ~/.aider.conf.yml 里接入写入的 model。",
            ),
        ],
        Tool::Goose => &[
            Rule::Exact(
                "GOOSE_PROVIDER",
                "终端环境变量里的 GOOSE_PROVIDER 会覆盖 ~/.config/goose/config.yaml 里的 provider 设置。",
            ),
            Rule::Exact(
                "GOOSE_MODEL",
                "终端环境变量里的 GOOSE_MODEL 会覆盖 ~/.config/goose/config.yaml 里的默认模型。",
            ),
            Rule::Exact(
                "OPENAI_HOST",
                "终端环境变量里的 OPENAI_HOST 会覆盖 ~/.config/goose/config.yaml 里接入写入的网关根地址。",
            ),
            Rule::Exact(
                "OPENAI_API_KEY",
                "终端环境变量里的 OPENAI_API_KEY 会覆盖 ~/.config/goose/.env 里接入写入的网关口令。",
            ),
        ],
    }
}

/// 校验 `.env` 写入值不含换行符，防止注入额外的环境变量行。
fn ensure_single_line(key: &str, value: &str) -> aetherhub_core::Result<String> {
    let trimmed = value.trim();
    if trimmed.contains(['\r', '\n']) {
        return Err(aetherhub_core::AppError::invalid(format!(
            "环境变量 `{key}` 的值不能包含换行符。"
        )));
    }
    Ok(trimmed.to_string())
}

fn format_dotenv_value(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '#' | '"' | '\'' | '\\' | '$'));
    if !needs_quote {
        return value.to_string();
    }
    if value.contains('$') && !value.contains('\'') {
        return format!("'{value}'");
    }
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

fn unquote_dotenv_value(raw: &str) -> String {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                } else {
                    out.push('\\');
                }
            } else if c == '"' {
                let tail = chars.as_str().trim_start();
                if tail.is_empty() || tail.starts_with('#') {
                    return out;
                }
                break;
            } else {
                out.push(c);
            }
        }
    } else if let Some(rest) = s.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            let tail = rest[end + 1..].trim_start();
            if tail.is_empty() || tail.starts_with('#') {
                return rest[..end].to_string();
            }
        }
    }
    s.split(" #").next().unwrap_or(s).trim().to_string()
}

fn split_dotenv_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let rest = trimmed
        .strip_prefix("export ")
        .unwrap_or(trimmed)
        .trim_start();
    let (name, val) = rest.split_once('=')?;
    let name = name.trim();
    valid_name(name).then_some((name, val))
}

/// 读取 `.env` 中指定键的值（按最后一次出现为准，兼容 `export KEY=VAL` 与引号）。
pub(crate) fn read_dotenv_key(existing: Option<&str>, target_key: &str) -> Option<String> {
    let text = existing?;
    let mut found = None;
    for line in text.lines() {
        let Some((name, raw_val)) = split_dotenv_line(line) else {
            continue;
        };
        if name == target_key {
            let v = unquote_dotenv_value(raw_val);
            found = (!v.is_empty()).then_some(v);
        }
    }
    found
}

/// 在 `.env` 中原位更新或追加指定键值对，完整保留注释、空行与无关变量，并消除重复键。
pub(crate) fn upsert_dotenv(
    existing: Option<&str>,
    updates: &[(&str, &str)],
) -> aetherhub_core::Result<String> {
    let mut validated: Vec<(&str, String)> = Vec::with_capacity(updates.len());
    for &(k, v) in updates {
        validated.push((k, ensure_single_line(k, v)?));
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();

    if let Some(text) = existing {
        for raw_line in text.lines() {
            if let Some((name, _)) = split_dotenv_line(raw_line) {
                if let Some(&(k, ref clean)) = validated.iter().find(|(k, _)| *k == name) {
                    if !seen.contains(&k) {
                        out_lines.push(format!("{k}={}", format_dotenv_value(clean)));
                        seen.push(k);
                    }
                    continue;
                }
            }
            out_lines.push(raw_line.to_string());
        }
    }

    for &(k, ref clean) in &validated {
        if !seen.contains(&k) {
            out_lines.push(format!("{k}={}", format_dotenv_value(clean)));
        }
    }

    let mut out = out_lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// 从 `.env` 中移除指定键，完整保留注释、空行与无关变量。
/// 若移除后仅剩空白行，返回 `None`。
pub(crate) fn strip_dotenv(existing: &str, keys: &[&str]) -> Option<String> {
    let mut kept: Vec<String> = Vec::new();
    let mut has_content = false;
    for raw_line in existing.lines() {
        if let Some((name, _)) = split_dotenv_line(raw_line) {
            if keys.contains(&name) {
                continue;
            }
        }
        if !raw_line.trim().is_empty() {
            has_content = true;
        }
        kept.push(raw_line.to_string());
    }
    if !has_content {
        return None;
    }
    let mut out = kept.join("\n");
    out.push('\n');
    Some(out)
}

/// 像钥匙的值只留开头几位。
fn mask(name: &str, value: &str) -> String {
    let v = value.trim();
    let secret = ["KEY", "TOKEN", "SECRET", "PASSWORD"]
        .iter()
        .any(|w| name.contains(w));
    if secret {
        let head: String = v.chars().take(6).collect();
        return if v.chars().count() > 6 {
            format!("{head}…")
        } else {
            "••••".into()
        };
    }
    if v.chars().count() > 80 {
        return v.chars().take(80).collect::<String>() + "…";
    }
    v.to_string()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// 一行 shell 里的变量赋值：`export A=b`、`A=b`、`setenv A b`、fish 的 `set -gx A b`。
fn parse_assignment(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let unquote = |v: &str| -> String {
        let v = v.trim();
        let v = v.split(" #").next().unwrap_or(v).trim();
        v.trim_matches('"').trim_matches('\'').to_string()
    };
    if let Some(rest) = line.strip_prefix("set ") {
        // fish：set -gx NAME value / set --export NAME value
        let mut parts = rest.split_whitespace().peekable();
        let mut exported = false;
        while let Some(p) = parts.peek() {
            if p.starts_with('-') {
                exported |= p.contains('x') || *p == "--export";
                parts.next();
            } else {
                break;
            }
        }
        let name = parts.next()?;
        if !exported || !valid_name(name) {
            return None;
        }
        let value = parts.collect::<Vec<_>>().join(" ");
        return Some((name.to_string(), unquote(&value)));
    }
    if let Some(rest) = line.strip_prefix("setenv ") {
        let (name, value) = rest.trim().split_once(char::is_whitespace)?;
        return valid_name(name).then(|| (name.to_string(), unquote(value)));
    }
    let rest = line.strip_prefix("export ").unwrap_or(line);
    let (name, value) = rest.split_once('=')?;
    let name = name.trim();
    valid_name(name).then(|| (name.to_string(), unquote(value)))
}

const SHELL_FILES: &[&str] = &[
    ".zshenv",
    ".zprofile",
    ".zshrc",
    ".bash_profile",
    ".bashrc",
    ".profile",
    ".config/fish/config.fish",
];

/// 这个客户端会被哪些环境变量影响。`home` 是用户目录（shell 启动文件在它下面）。
pub fn env_conflicts(tool: Tool, home: &Path) -> Vec<EnvConflict> {
    scan(tool, home, std::env::vars())
}

fn scan(tool: Tool, home: &Path, vars: impl Iterator<Item = (String, String)>) -> Vec<EnvConflict> {
    let rules = rules(tool);
    let effect_of = |name: &str| rules.iter().find_map(|r| r.matches(name));
    let mut out: Vec<EnvConflict> = Vec::new();
    let mut grok_home_env: Option<String> = None;
    for (name, value) in vars {
        if name == "GROK_HOME" && !value.trim().is_empty() {
            grok_home_env = Some(value.trim().to_string());
        }
        if let Some(effect) = effect_of(&name) {
            out.push(EnvConflict {
                value: mask(&name, &value),
                name,
                source: "环境变量".into(),
                effect: effect.into(),
            });
        }
    }
    for rel in SHELL_FILES {
        let path = home.join(rel);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            let Some((name, value)) = parse_assignment(line) else {
                continue;
            };
            if let Some(effect) = effect_of(&name) {
                out.push(EnvConflict {
                    value: mask(&name, &value),
                    name,
                    source: format!("~/{rel}:{}", i + 1),
                    effect: effect.into(),
                });
            }
        }
    }
    if tool == Tool::ClaudeCode {
        let settings = home.join(".claude").join("settings.json");
        if let Ok(text) = std::fs::read_to_string(&settings) {
            if let Ok(serde_json::Value::Object(root)) = serde_json::from_str(&text) {
                if let Some(helper) = root
                    .get("apiKeyHelper")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    out.push(EnvConflict {
                        name: "apiKeyHelper".into(),
                        value: mask("apiKeyHelper", helper),
                        source: "~/.claude/settings.json".into(),
                        effect: "Claude Code 会优先调用这个脚本获取密钥，覆盖接入写入的认证口令。"
                            .into(),
                    });
                }
            }
        }
    }
    if tool == Tool::Grok {
        let default_dir = home.join(".grok");
        let mut dirs: Vec<(std::path::PathBuf, &'static str)> = Vec::new();
        if let Some(custom) = grok_home_env.as_deref() {
            let expanded = if let Some(rest) = custom.strip_prefix("~/") {
                home.join(rest)
            } else if let Some(rest) = custom.strip_prefix("$HOME/") {
                home.join(rest)
            } else {
                std::path::PathBuf::from(custom)
            };
            if expanded != default_dir {
                dirs.push((expanded, "$GROK_HOME"));
            }
        }
        dirs.push((default_dir, "~/.grok"));

        for (grok_dir, prefix) in dirs {
            // Grok Build TUI（`grok login`）把交互会话落在 auth.json；存在有效令牌时会高优走官方订阅会话
            // 而非 config.toml 里的网关配置。只报状态词，绝不把令牌字节写进 value。
            let auth_file = grok_dir.join("auth.json");
            if let Ok(text) = std::fs::read_to_string(&auth_file) {
                if let Ok(serde_json::Value::Object(root)) = serde_json::from_str(&text) {
                    let has_session = [
                        "access_token",
                        "refresh_token",
                        "id_token",
                        "accessToken",
                        "refreshToken",
                    ]
                    .iter()
                    .any(|k| {
                        root.get(*k)
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty())
                    });
                    if has_session {
                        out.push(EnvConflict {
                            name: "auth.json".into(),
                            value: "已登录会话".into(),
                            source: format!("{prefix}/auth.json"),
                            effect: "检测到 grok login 留下的官方会话，Grok Build 终端会优先走订阅登录而非中转配置；若未走网关可执行 grok logout。"
                                .into(),
                        });
                    }
                }
            }

            // Grok Build 2.0 支持在 config.toml 顶层配 [endpoints].models_base_url 全局覆盖推理地址。
            let cfg_file = grok_dir.join("config.toml");
            if let Ok(text) = std::fs::read_to_string(&cfg_file) {
                if let Ok(doc) = text.parse::<toml_edit::DocumentMut>() {
                    if let Some(global_url) = doc
                        .get("endpoints")
                        .and_then(|e| e.get("models_base_url"))
                        .and_then(toml_edit::Item::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(EnvConflict {
                            name: "endpoints.models_base_url".into(),
                            value: mask("models_base_url", global_url),
                            source: format!("{prefix}/config.toml"),
                            effect: "config.toml 顶层设了全局推理地址，可能与单模型 base_url 冲突；若请求未走网关可检查 [endpoints] 段。"
                                .into(),
                        });
                    }
                }
            }
        }
    }
    out.truncate(20);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_assignments_in_several_dialects() {
        assert_eq!(
            parse_assignment("export CODEX_HOME=\"$HOME/.codex-work\""),
            Some(("CODEX_HOME".into(), "$HOME/.codex-work".into()))
        );
        assert_eq!(
            parse_assignment("ANTHROPIC_API_KEY='sk-ant-123' # work key"),
            Some(("ANTHROPIC_API_KEY".into(), "sk-ant-123".into()))
        );
        assert_eq!(
            parse_assignment("set -gx CLAUDE_CONFIG_DIR ~/.claude-alt"),
            Some(("CLAUDE_CONFIG_DIR".into(), "~/.claude-alt".into()))
        );
        assert_eq!(
            parse_assignment("setenv GROK_HOME /tmp/g"),
            Some(("GROK_HOME".into(), "/tmp/g".into()))
        );
        assert_eq!(parse_assignment("# export CODEX_HOME=x"), None);
        assert_eq!(parse_assignment("set -g NOT_EXPORTED x"), None);
        assert_eq!(parse_assignment("alias ll='ls -l'"), None);
    }

    #[test]
    fn process_env_and_shell_files_are_both_reported_and_keys_masked() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".zshrc"),
            "export PATH=$PATH:/x\nexport ANTHROPIC_API_KEY=sk-ant-abcdefgh\nexport MY_ANTHROPIC_THING=1\n",
        )
        .unwrap();
        let vars = vec![
            ("CLAUDE_CONFIG_DIR".to_string(), "/tmp/alt".to_string()),
            ("HOME".to_string(), "/Users/x".to_string()),
        ];
        let found = scan(Tool::ClaudeCode, home.path(), vars.into_iter());
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].name, "CLAUDE_CONFIG_DIR");
        assert_eq!(found[0].source, "环境变量");
        assert!(found[0].effect.contains("settings.json"));
        assert_eq!(found[1].name, "ANTHROPIC_API_KEY");
        assert_eq!(found[1].source, "~/.zshrc:2");
        assert_eq!(found[1].value, "sk-ant…");
        // Codex 不关心 ANTHROPIC_*，但会检测 OPENAI_BASE_URL 与 CODEX_HOME。
        assert!(scan(Tool::Codex, home.path(), std::iter::empty()).is_empty());
        let codex_conflicts = scan(
            Tool::Codex,
            home.path(),
            vec![(
                "OPENAI_BASE_URL".to_string(),
                "https://api.example.com/v1".to_string(),
            )]
            .into_iter(),
        );
        assert_eq!(codex_conflicts.len(), 1);
        assert_eq!(codex_conflicts[0].name, "OPENAI_BASE_URL");
    }

    #[test]
    fn claude_api_key_helper_in_settings_is_reported_as_conflict() {
        let home = tempfile::tempdir().unwrap();
        let claude_dir = home.path().join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"apiKeyHelper": "/usr/local/bin/get-claude-key.sh", "env": {}}"#,
        )
        .unwrap();
        let found = scan(Tool::ClaudeCode, home.path(), std::iter::empty());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "apiKeyHelper");
        assert_eq!(found[0].value, "/usr/local/bin/get-claude-key.sh");
        assert_eq!(found[0].source, "~/.claude/settings.json");
        assert!(found[0].effect.contains("密钥"));
    }

    #[test]
    fn grok_reports_xai_api_key_and_auth_json_without_leaking_tokens() {
        let home = tempfile::tempdir().unwrap();
        let grok_dir = home.path().join(".grok");
        std::fs::create_dir_all(&grok_dir).unwrap();
        // 空文件或已登出对象不应误报冲突。
        std::fs::write(grok_dir.join("auth.json"), r#"{"access_token": ""}"#).unwrap();
        assert!(scan(Tool::Grok, home.path(), std::iter::empty()).is_empty());

        std::fs::write(
            grok_dir.join("auth.json"),
            r#"{"access_token": "dummy-grok-tok-xyz", "refresh_token": "dummy-ref"}"#,
        )
        .unwrap();
        std::fs::write(
            grok_dir.join("config.toml"),
            "[endpoints]\nmodels_base_url = \"https://api.x.ai/v1\"\n",
        )
        .unwrap();

        let custom_home = home.path().join("custom-grok");
        std::fs::create_dir_all(&custom_home).unwrap();
        std::fs::write(
            custom_home.join("auth.json"),
            r#"{"id_token": "dummy-id-tok"}"#,
        )
        .unwrap();

        let vars = vec![
            (
                "GROK_HOME".to_string(),
                custom_home.to_string_lossy().to_string(),
            ),
            ("XAI_API_KEY".to_string(), "xai-abcdefgh".to_string()),
            (
                "GROK_CODE_XAI_API_KEY".to_string(),
                "xai-code-9999".to_string(),
            ),
            (
                "GROK_OIDC_ISSUER".to_string(),
                "https://accounts.spacexsi.com".to_string(),
            ),
        ];
        let found = scan(Tool::Grok, home.path(), vars.into_iter());
        assert_eq!(found.len(), 7, "{found:?}");
        assert_eq!(found[0].name, "GROK_HOME");
        assert_eq!(found[1].name, "XAI_API_KEY");
        assert_eq!(found[1].value, "xai-ab…");
        assert_eq!(found[2].name, "GROK_CODE_XAI_API_KEY");
        assert_eq!(found[2].value, "xai-co…");
        assert_eq!(found[3].name, "GROK_OIDC_ISSUER");
        assert_eq!(found[3].value, "https://accounts.spacexsi.com");
        assert_eq!(found[4].name, "auth.json");
        assert_eq!(found[4].source, "$GROK_HOME/auth.json");
        assert_eq!(found[5].name, "auth.json");
        assert_eq!(found[5].value, "已登录会话");
        assert_eq!(found[5].source, "~/.grok/auth.json");
        assert!(!found[5].value.contains("dummy"));
        assert_eq!(found[6].name, "endpoints.models_base_url");
        assert_eq!(found[6].value, "https://api.x.ai/v1");
        assert_eq!(found[6].source, "~/.grok/config.toml");
    }

    #[test]
    fn gemini_and_qwencode_report_expected_env_conflicts() {
        let home = tempfile::tempdir().unwrap();
        let gemini_found = scan(
            Tool::Gemini,
            home.path(),
            vec![
                ("GOOGLE_API_KEY".to_string(), "sk_test_123456".to_string()),
                ("GEMINI_API_KEY".to_string(), "sk_test_654321".to_string()),
                (
                    "GOOGLE_GEMINI_BASE_URL".to_string(),
                    "https://generativelanguage.googleapis.com".to_string(),
                ),
                ("GEMINI_MODEL".to_string(), "gemini-2.5-pro".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(gemini_found.len(), 4);
        assert_eq!(gemini_found[0].name, "GOOGLE_API_KEY");
        assert_eq!(gemini_found[1].name, "GEMINI_API_KEY");
        assert_eq!(gemini_found[2].name, "GOOGLE_GEMINI_BASE_URL");
        assert_eq!(gemini_found[3].name, "GEMINI_MODEL");

        let qwen_found = scan(
            Tool::QwenCode,
            home.path(),
            vec![
                ("OPENAI_API_KEY".to_string(), "sk_test_123456".to_string()),
                (
                    "OPENAI_BASE_URL".to_string(),
                    "https://api.openai.com/v1".to_string(),
                ),
                ("OPENAI_MODEL".to_string(), "gpt-4.1".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(qwen_found.len(), 3);
        assert_eq!(qwen_found[0].name, "OPENAI_API_KEY");
        assert_eq!(qwen_found[1].name, "OPENAI_BASE_URL");
        assert_eq!(qwen_found[2].name, "OPENAI_MODEL");
    }

    #[test]
    fn unquote_dotenv_value_handles_quoted_values_with_inline_comments() {
        assert_eq!(
            unquote_dotenv_value(r#""sk_test_123" # note"#),
            "sk_test_123"
        );
        assert_eq!(
            unquote_dotenv_value(r#""a # b \"c\"" # trailing"#),
            r#"a # b "c""#
        );
        assert_eq!(unquote_dotenv_value("'sk_test_123' # note"), "sk_test_123");
        assert_eq!(unquote_dotenv_value("'a # b' # note"), "a # b");
        assert_eq!(unquote_dotenv_value("plain_val # note"), "plain_val");
        let env_text =
            "GEMINI_API_KEY=\"sk_test_123\" # rotated\nOPENAI_MODEL='qwen3-coder' # def\n";
        assert_eq!(
            read_dotenv_key(Some(env_text), "GEMINI_API_KEY").as_deref(),
            Some("sk_test_123")
        );
        assert_eq!(
            read_dotenv_key(Some(env_text), "OPENAI_MODEL").as_deref(),
            Some("qwen3-coder")
        );
    }

    #[test]
    fn droid_aider_and_goose_report_expected_env_conflicts() {
        let home = tempfile::tempdir().unwrap();

        let droid_found = scan(
            Tool::Droid,
            home.path(),
            vec![
                ("FACTORY_API_KEY".to_string(), "tok_test_1".to_string()),
                ("ANTHROPIC_API_KEY".to_string(), "sk-sp-test1".to_string()),
                (
                    "ANTHROPIC_BASE_URL".to_string(),
                    "https://api.anthropic.com".to_string(),
                ),
            ]
            .into_iter(),
        );
        assert_eq!(droid_found.len(), 3);
        assert_eq!(droid_found[0].name, "FACTORY_API_KEY");
        assert_eq!(droid_found[1].name, "ANTHROPIC_API_KEY");
        assert_eq!(droid_found[2].name, "ANTHROPIC_BASE_URL");

        let aider_found = scan(
            Tool::Aider,
            home.path(),
            vec![
                (
                    "OPENAI_API_BASE".to_string(),
                    "https://api.openai.com/v1".to_string(),
                ),
                ("OPENAI_API_KEY".to_string(), "oc_test_1".to_string()),
                ("AIDER_MODEL".to_string(), "openai/gpt-4.1".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(aider_found.len(), 3);
        assert_eq!(aider_found[0].name, "OPENAI_API_BASE");
        assert_eq!(aider_found[1].name, "OPENAI_API_KEY");
        assert_eq!(aider_found[2].name, "AIDER_MODEL");

        let goose_found = scan(
            Tool::Goose,
            home.path(),
            vec![
                ("GOOSE_PROVIDER".to_string(), "anthropic".to_string()),
                ("GOOSE_MODEL".to_string(), "claude-sonnet-5".to_string()),
                (
                    "OPENAI_HOST".to_string(),
                    "https://api.openai.com".to_string(),
                ),
                ("OPENAI_API_KEY".to_string(), "tok_test_1".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(goose_found.len(), 4);
        assert_eq!(goose_found[0].name, "GOOSE_PROVIDER");
        assert_eq!(goose_found[1].name, "GOOSE_MODEL");
        assert_eq!(goose_found[2].name, "OPENAI_HOST");
        assert_eq!(goose_found[3].name, "OPENAI_API_KEY");
    }
}
