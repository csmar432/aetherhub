//! Aider CLI：`~/.aider.conf.yml`。
//!
//! 基于 [`crate::yamlx`] 在原文上非破坏性地增删/替换 `model`（自动归一化为 `openai/<model>`）、
//! `openai-api-base`（带 `/v1`）与 `openai-api-key`，完整保留用户注释与其他配置项
//! （如 `auto-commits`、`dark-mode`）。若原文件不是合法的 YAML 块映射或存在重复键则拒绝写入。

use crate::yamlx::{self, Y};
use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};

const CONFIG_PATH: &str = "~/.aider.conf.yml";
const MODEL_PREFIX: &str = "openai/";

fn refused(why: String) -> AppError {
    AppError::invalid(format!("{CONFIG_PATH} 没法安全地改（{why}），没有改动它。"))
        .with_hint("手动修好这份 YAML 文件，或先备份后删掉它再接入。")
}

fn aider_model(raw: &str) -> String {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix(MODEL_PREFIX).unwrap_or(trimmed);
    format!("{MODEL_PREFIX}{bare}")
}

fn upsert_key(text: &str, key: &str, value: &Y) -> std::result::Result<String, String> {
    let root = yamlx::parse(text)?;
    let (next, expected) = match &root {
        None => {
            let mut v = yamlx::V::Map(Vec::new());
            yamlx::v_set_in(&mut v, &[], key, value.to_v());
            (yamlx::append_top(text, &yamlx::render_entry(key, value)), v)
        }
        Some(map) if map.is_block_map() => {
            let next = yamlx::set_in(text, map, &[], key, value)?;
            let mut expected = map.value();
            yamlx::v_set_in(&mut expected, &[], key, value.to_v());
            (next, expected)
        }
        Some(_) => return Err("顶层不是块格式的映射".into()),
    };
    yamlx::verify(&next, Some(&expected))?;
    Ok(next)
}

fn remove_key(text: &str, key: &str) -> std::result::Result<(String, bool), String> {
    let root = yamlx::parse(text)?;
    let Some(map) = root.as_ref().filter(|n| n.is_block_map()) else {
        return Ok((text.to_string(), false));
    };
    let Some((k, v)) = map.get(key)? else {
        return Ok((text.to_string(), false));
    };
    let next = yamlx::remove_entry(text, k, v)?;
    let mut expected = map.value();
    expected.remove(key);
    let expected_opt = match &expected {
        yamlx::V::Map(m) if m.is_empty() => None,
        other => Some(other),
    };
    yamlx::verify(&next, expected_opt)?;
    Ok((next, true))
}

/// 合并 `~/.aider.conf.yml`：写入 `model`、`openai-api-base` 与 `openai-api-key`，保留注释与其余键。
pub fn merge(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut text = existing.unwrap_or("").to_string();
    let model = Y::str(aider_model(&t.model));
    let base_url = Y::str(t.v1_url());
    let api_key = Y::str(t.api_key.as_str());
    for (key, value) in [
        ("model", &model),
        ("openai-api-base", &base_url),
        ("openai-api-key", &api_key),
    ] {
        text = upsert_key(&text, key, value).map_err(refused)?;
    }
    Ok(text)
}

/// 读取当前 Aider 配置；`model` 会剥掉前导 `openai/` 以便与网关模型 ID 比对。
pub fn inspect(existing: Option<&str>) -> Seen {
    let Some(root) = existing.and_then(|s| yamlx::parse(s).ok().flatten()) else {
        return Seen::default();
    };
    if !matches!(root.kind, yamlx::Kind::Map(_)) {
        return Seen::default();
    }
    let clean = |key: &str| {
        root.str_of(key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let model = root.str_of("model").and_then(|s| {
        let bare = s.trim();
        let bare = bare.strip_prefix(MODEL_PREFIX).unwrap_or(bare).trim();
        (!bare.is_empty()).then(|| bare.to_string())
    });
    Seen {
        base_url: clean("openai-api-base"),
        model,
        api_key: clean("openai-api-key"),
    }
}

/// 无清单回退剔除：仅移除 `openai-api-base`、`openai-api-key` 与以 `openai/` 开头的 `model`。
/// 若移除后已无任何键且无注释行，返回 `None`。
pub fn strip(existing: &str) -> Result<Option<String>> {
    let run = || -> std::result::Result<Option<String>, String> {
        let root = yamlx::parse(existing)?;
        let Some(map) = root.as_ref() else {
            return Ok(Some(existing.to_string()));
        };
        if !map.is_block_map() {
            return Err("顶层不是块格式的映射".into());
        }
        let mut text = existing.to_string();
        let remove_model = map
            .get("model")?
            .and_then(|(_, v)| v.as_str())
            .map(str::trim)
            .is_some_and(|s| s.starts_with(MODEL_PREFIX));
        if remove_model {
            text = remove_key(&text, "model")?.0;
        }
        text = remove_key(&text, "openai-api-base")?.0;
        text = remove_key(&text, "openai-api-key")?.0;

        let remaining = yamlx::parse(&text)?;
        if remaining.is_none() {
            let has_comments = text.lines().any(|l| l.trim_start().starts_with('#'));
            return Ok(has_comments.then_some(text));
        }
        Ok(Some(text))
    };
    run().map_err(refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply, inspect as crate_inspect, revert, Layout, Tool};

    fn target(url: &str, model: &str) -> Target {
        Target::simple(url, "tok_test_1", model)
    }

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        std::fs::create_dir_all(&l.home).unwrap();
        (dir, l)
    }

    #[test]
    fn merge_preserves_comments_and_other_keys_and_avoids_duplicate_openai_prefix() {
        let existing = "# My Aider config\nauto-commits: false\ndark-mode: true\n";
        let out = merge(
            Some(existing),
            &target("http://127.0.0.1:8787/client/aider", "claude-sonnet-5"),
        )
        .unwrap();
        assert!(out.starts_with("# My Aider config\n"));
        assert!(out.contains("auto-commits: false\n"));
        assert!(out.contains("dark-mode: true\n"));
        assert!(out.contains("model: openai/claude-sonnet-5\n"));
        assert!(out.contains("openai-api-base: \"http://127.0.0.1:8787/client/aider/v1\"\n"));
        assert!(out.contains("openai-api-key: tok_test_1\n"));

        let seen = inspect(Some(&out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/aider/v1")
        );
        assert_eq!(seen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(seen.api_key.as_deref(), Some("tok_test_1"));

        // 若传入模型已带 openai/ 前缀，不应重复拼出 openai/openai/。
        let twice = merge(
            Some(&out),
            &target(
                "https://relay.example.com/client/aider/v1",
                "openai/gpt-4.1",
            ),
        )
        .unwrap();
        assert!(twice.contains("model: openai/gpt-4.1\n"));
        assert!(!twice.contains("openai/openai/"));
        assert_eq!(inspect(Some(&twice)).model.as_deref(), Some("gpt-4.1"));

        let stripped = strip(&out).unwrap().expect("应保留注释与无关配置");
        assert!(stripped.contains("# My Aider config\n"));
        assert!(stripped.contains("auto-commits: false\n"));
        assert!(stripped.contains("dark-mode: true\n"));
        assert!(!stripped.contains("model:"));
        assert!(!stripped.contains("openai-api-base:"));
        assert!(!stripped.contains("openai-api-key:"));
    }

    #[test]
    fn strip_keeps_non_openai_model_and_returns_none_when_empty() {
        let fresh = merge(
            None,
            &target("http://127.0.0.1:8787/client/aider", "claude-sonnet-5"),
        )
        .unwrap();
        assert!(strip(&fresh).unwrap().is_none());

        let anthropic = "model: anthropic/claude-sonnet-4\nopenai-api-base: \"http://127.0.0.1:8787/client/aider/v1\"\nopenai-api-key: oc_test_1\n";
        let stripped = strip(anthropic).unwrap().unwrap();
        assert!(stripped.contains("model: anthropic/claude-sonnet-4\n"));
        assert!(!stripped.contains("openai-api-base:"));
        assert!(!stripped.contains("openai-api-key:"));
    }

    #[test]
    fn merge_refuses_malformed_or_tab_indented_yaml() {
        let t = target("http://127.0.0.1:8787/client/aider", "claude-sonnet-5");
        assert!(merge(Some("auto-commits:\n\tbad: true\n"), &t).is_err());
        assert!(merge(Some("- list-item\n"), &t)
            .unwrap_err()
            .message
            .contains("顶层不是块格式的映射"));
        assert!(merge(Some("model: openai/a\nmodel: openai/b\n"), &t)
            .unwrap_err()
            .message
            .contains("出现了不止一次"));
    }

    #[test]
    fn apply_inspect_and_revert_lifecycle() {
        let (_d, l) = layout();
        let path = l.home.join(".aider.conf.yml");
        let orig = "# keep me\nauto-commits: false\n";
        std::fs::write(&path, orig).unwrap();

        let applied = apply(
            &l,
            Tool::Aider,
            &target("http://127.0.0.1:8787/client/aider", "claude-sonnet-5"),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 1);
        assert!(!applied.files[0].created);
        assert!(applied.files[0].backup.is_some());

        let insp = crate_inspect(&l, Tool::Aider).unwrap();
        assert!(insp.exists);
        assert!(insp.revertible);
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/aider/v1")
        );
        assert_eq!(insp.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(insp.api_key.as_deref(), Some("tok_test_1"));

        let rev = revert(&l, Tool::Aider).unwrap();
        assert_eq!(rev.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), orig);
    }
}
