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
    }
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
}
