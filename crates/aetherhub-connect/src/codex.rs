//! Codex CLI：`~/.codex/config.toml`。
//!
//! 密钥内联进 config.toml（`experimental_bearer_token`）：这是 Codex 三条取钥匙的路里唯一不依赖
//! 终端环境、也不会误发 ChatGPT 登录态的一条（`requires_openai_auth = false` 就是为了后者）。
//! 接入时不再往 `~/.codex/auth.json` 写 `OPENAI_API_KEY`，免得用户切回官方 ChatGPT OAuth 时
//! 登录态被污染；撤销时若发现旧版留下的 `nx-` / `nxk-` 钥匙则顺手清掉。
//!
//! 用 `toml_edit` 而不是重新序列化：用户自己的 config.toml 里有注释、有他调好的别的
//! provider，重排一遍等于替他改了一份他没让改的文件。
//!
//! **写进去的键与前端 `relay/snippets.ts::codexToml` 一致。**

use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::Value;
use toml_edit::{value, DocumentMut, Item, Table};

pub const PROVIDER: &str = "nexus";

fn parse(existing: Option<&str>) -> Result<DocumentMut> {
    let Some(text) = existing else {
        return Ok(DocumentMut::new());
    };
    text.parse::<DocumentMut>().map_err(|e| {
        AppError::invalid(format!(
            "~/.codex/config.toml 不是合法的 TOML（{e}），没有改动它。"
        ))
        .with_hint("手动修好这份文件，或先备份后删掉它再接入。")
    })
}

/// 合进 `model_provider` / `model` / `[model_providers.nexus]`，其余原样保留。
pub fn merge_config(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut doc = parse(existing)?;
    doc["model_provider"] = value(PROVIDER);
    doc["model"] = value(t.model.as_str());

    let providers = doc
        .entry("model_providers")
        .or_insert(Item::Table(Table::new()));
    if !providers.is_table() {
        *providers = Item::Table(Table::new());
    }
    let providers = providers.as_table_mut().expect("刚确认过是表");
    // 隐式：不单独打一行空的 `[model_providers]` 头，只出 `[model_providers.nexus]`。
    providers.set_implicit(true);
    let ours = providers
        .entry(PROVIDER)
        .or_insert(Item::Table(Table::new()));
    if !ours.is_table() {
        *ours = Item::Table(Table::new());
    }
    let ours = ours.as_table_mut().expect("刚确认过是表");
    ours["name"] = value(PROVIDER);
    ours["base_url"] = value(t.v1_url());
    ours["wire_api"] = value(t.wire_api.as_str());
    ours["requires_openai_auth"] = value(false);
    ours["experimental_bearer_token"] = value(t.api_key.as_str());
    Ok(doc.to_string())
}

/// 撤销的兜底：删掉我们的 provider；`model_provider` 若正指着它也删。`None` = 文件可以删了。
pub fn strip_config(existing: &str) -> Result<Option<String>> {
    let mut doc = parse(Some(existing))?;
    let pointing_at_us = doc
        .get("model_provider")
        .and_then(Item::as_str)
        .map(|s| s == PROVIDER)
        .unwrap_or(false);
    if pointing_at_us {
        doc.remove("model_provider");
        doc.remove("model");
    }
    let mut drop_providers = false;
    if let Some(t) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        t.remove(PROVIDER);
        drop_providers = t.is_empty();
    }
    if drop_providers {
        doc.remove("model_providers");
    }
    let text = doc.to_string();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// 现在指向哪：只在 `model_provider = "nexus"` 时给出地址和模型；用别的 provider 算「没接」。
pub fn inspect_config(existing: Option<&str>) -> Seen {
    inspect_config_with_env(existing, |k| std::env::var(k).ok())
}

fn inspect_config_with_env(
    existing: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Seen {
    let Ok(doc) = parse(existing) else {
        return Seen::default();
    };
    let provider = doc.get("model_provider").and_then(Item::as_str);
    if provider != Some(PROVIDER) {
        return Seen::default();
    }
    let ours = doc.get("model_providers").and_then(|p| p.get(PROVIDER));
    let field = |k: &str| {
        ours.and_then(|p| p.get(k))
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let api_key = field("experimental_bearer_token").or_else(|| {
        let env_name = field("env_key")?;
        lookup(&env_name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    });
    Seen {
        base_url: field("base_url"),
        model: doc
            .get("model")
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        api_key,
    }
}

fn is_nexus_key(val: &str) -> bool {
    let s = val.trim();
    s.starts_with("nx-") || s.starts_with("nxk-")
}

/// 撤销时顺手清理旧版写入 `auth.json` 的 `nx-` / `nxk-` 钥匙；用户自己的 OpenAI 密钥与 OAuth
/// `tokens` 一字不碰。
pub fn strip_auth(existing: &str) -> Result<Option<String>> {
    let mut root = match serde_json::from_str::<Value>(existing) {
        Ok(Value::Object(m)) => m,
        _ => return Ok(Some(existing.to_string())), // 看不懂的就别碰
    };
    let remove_key = root
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(is_nexus_key);
    if !remove_key {
        return Ok(Some(existing.to_string()));
    }
    root.remove("OPENAI_API_KEY");
    if root.is_empty() {
        return Ok(None);
    }
    let mut s = serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    Ok(Some(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target::simple("http://127.0.0.1:8787", "nx-key", "gpt-5.6-sol")
    }

    #[test]
    fn merge_preserves_comments_and_other_providers() {
        let existing = r#"# my codex config
model_provider = "openai"
model = "gpt-4.1"
approval_policy = "never"

[model_providers.work]
name = "work"
base_url = "https://work.example/v1"
"#;
        let out = merge_config(Some(existing), &target()).unwrap();
        assert!(out.starts_with("# my codex config"), "注释要留着：{out}");
        assert!(out.contains(r#"approval_policy = "never""#));
        assert!(out.contains("[model_providers.work]"));
        assert!(out.contains(r#"model_provider = "nexus""#));
        assert!(out.contains(r#"model = "gpt-5.6-sol""#));
        assert!(out.contains("[model_providers.nexus]"));
        assert!(out.contains(r#"base_url = "http://127.0.0.1:8787/v1""#));
        assert!(out.contains("requires_openai_auth = false"));
        assert!(out.contains(r#"experimental_bearer_token = "nx-key""#));
        assert!(
            !out.contains("\n[model_providers]\n"),
            "不该打空表头：{out}"
        );

        let seen = inspect_config(Some(&out));
        assert_eq!(seen.base_url.as_deref(), Some("http://127.0.0.1:8787/v1"));
        assert_eq!(seen.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(seen.api_key.as_deref(), Some("nx-key"));
    }

    #[test]
    fn merge_from_nothing_and_strip_back_to_nothing() {
        let out = merge_config(None, &target()).unwrap();
        assert!(out.contains("[model_providers.nexus]"));
        assert!(
            strip_config(&out).unwrap().is_none(),
            "只有我们的东西 → 文件该消失"
        );
    }

    #[test]
    fn strip_leaves_the_users_other_provider_alone() {
        let existing = r#"model_provider = "openai"
model = "gpt-4.1"

[model_providers.work]
name = "work"
"#;
        let merged = merge_config(Some(existing), &target()).unwrap();
        let back = strip_config(&merged).unwrap().unwrap();
        assert!(back.contains("[model_providers.work]"));
        assert!(!back.contains("nexus"));
        // 用户原来的 model_provider 已被我们覆盖过，撤销时只能删掉我们的值，不能凭空造回 "openai"。
        assert!(!back.contains("model_provider ="));
        assert!(!back.contains("model ="));
    }

    #[test]
    fn inspect_falls_back_to_env_key_when_bearer_token_is_absent() {
        let cfg = r#"model_provider = "nexus"
model = "gpt-5.6-sol"

[model_providers.nexus]
name = "nexus"
base_url = "http://127.0.0.1:8787/client/codex/v1"
env_key = "MY_AETHERHUB_KEY"
"#;
        let seen = inspect_config_with_env(Some(cfg), |k| {
            (k == "MY_AETHERHUB_KEY").then(|| "nxk-from-env".to_string())
        });
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/codex/v1")
        );
        assert_eq!(seen.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(seen.api_key.as_deref(), Some("nxk-from-env"));
    }

    #[test]
    fn inspect_ignores_other_providers_and_broken_files() {
        assert_eq!(
            inspect_config(Some(r#"model_provider = "openai""#)),
            Seen::default()
        );
        assert_eq!(inspect_config(Some("= broken")), Seen::default());
        assert_eq!(inspect_config(None), Seen::default());
    }

    #[test]
    fn strip_auth_only_removes_nexus_prefixed_keys() {
        let legacy_with_oauth = r#"{"OPENAI_API_KEY": "nx-key", "tokens": {"a": 1}}"#;
        let back = strip_auth(legacy_with_oauth).unwrap().unwrap();
        let v: Value = serde_json::from_str(&back).unwrap();
        assert!(v.get("OPENAI_API_KEY").is_none());
        assert_eq!(v["tokens"]["a"], 1);

        let legacy_nxk_only = r#"{"OPENAI_API_KEY": "nxk-cloud-1"}"#;
        assert!(strip_auth(legacy_nxk_only).unwrap().is_none());

        let user_own_key = r#"{"OPENAI_API_KEY":"sk-proj-user-key"}"#;
        assert_eq!(
            strip_auth(user_own_key).unwrap().as_deref(),
            Some(user_own_key)
        );
    }
}
