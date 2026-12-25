//! Block Goose CLI：`config.yaml` + `.env`
//! （Unix 默认 `~/.config/goose/`；Windows 经 [`crate::Layout::discover`] 使用
//! `%APPDATA%\Block\goose\config\`）。
//!
//! 在 `config.yaml` 中非破坏性地更新 `GOOSE_PROVIDER: openai`、`GOOSE_MODEL`、
//! `OPENAI_HOST`（不带 `/v1`）与 `OPENAI_BASE_PATH: v1/chat/completions`，在 `.env` 中
//! 更新 `OPENAI_API_KEY`。其余注释、扩展配置与环境变量全部原样保留。

use crate::yamlx::{self, Y};
use crate::{env, Seen, Target};
use aetherhub_core::{AppError, Result};

const CONFIG_PATH: &str = "~/.config/goose/config.yaml";
const PROVIDER: &str = "openai";
const BASE_PATH: &str = "v1/chat/completions";

pub const ENV_KEYS: &[&str] = &["OPENAI_API_KEY"];

fn refused(why: String) -> AppError {
    AppError::invalid(format!("{CONFIG_PATH} 没法安全地改（{why}），没有改动它。"))
        .with_hint("手动修好这份 YAML 文件，或先备份后删掉它再接入。")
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

/// 合并 Goose `config.yaml`：写入 `GOOSE_PROVIDER`、`GOOSE_MODEL`、`OPENAI_HOST`（无 `/v1`）
/// 与 `OPENAI_BASE_PATH`。
pub fn merge_config(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut text = existing.unwrap_or("").to_string();
    let provider = Y::str(PROVIDER);
    let model = Y::str(t.model.trim());
    let host = Y::str(t.root_url());
    let base_path = Y::str(BASE_PATH);
    for (key, value) in [
        ("GOOSE_PROVIDER", &provider),
        ("GOOSE_MODEL", &model),
        ("OPENAI_HOST", &host),
        ("OPENAI_BASE_PATH", &base_path),
    ] {
        text = upsert_key(&text, key, value).map_err(refused)?;
    }
    Ok(text)
}

/// 合并 Goose `.env`：更新 `OPENAI_API_KEY`，保留注释与其余环境变量。
pub fn merge_env(existing: Option<&str>, t: &Target) -> Result<String> {
    env::upsert_dotenv(existing, &[("OPENAI_API_KEY", &t.api_key)])
}

/// 读取当前 Goose 配置；若 `GOOSE_PROVIDER` 已切离 `openai` 则返回空。
pub fn inspect(config: Option<&str>, env_text: Option<&str>) -> Seen {
    let Some(root) = config.and_then(|s| yamlx::parse(s).ok().flatten()) else {
        return Seen::default();
    };
    if !matches!(root.kind, yamlx::Kind::Map(_)) {
        return Seen::default();
    }
    if root
        .str_of("GOOSE_PROVIDER")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|p| p != PROVIDER)
    {
        return Seen::default();
    }
    let clean = |key: &str| {
        root.str_of(key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Seen {
        base_url: clean("OPENAI_HOST"),
        model: clean("GOOSE_MODEL"),
        api_key: env::read_dotenv_key(env_text, "OPENAI_API_KEY"),
    }
}

/// 无清单回退剔除：仅当 `GOOSE_PROVIDER` 为 `openai` 或未设置时移除我们写入的四个键；
/// 若移除后已无任何键且无注释行，返回 `None`。
pub fn strip_config(existing: &str) -> Result<Option<String>> {
    let run = || -> std::result::Result<Option<String>, String> {
        let root = yamlx::parse(existing)?;
        let Some(map) = root.as_ref() else {
            return Ok(Some(existing.to_string()));
        };
        if !map.is_block_map() {
            return Err("顶层不是块格式的映射".into());
        }
        let provider = map
            .get("GOOSE_PROVIDER")?
            .and_then(|(_, v)| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if provider.is_some_and(|p| p != PROVIDER) {
            return Ok(Some(existing.to_string()));
        }
        let mut text = existing.to_string();
        for key in [
            "GOOSE_PROVIDER",
            "GOOSE_MODEL",
            "OPENAI_HOST",
            "OPENAI_BASE_PATH",
        ] {
            text = remove_key(&text, key)?.0;
        }
        let remaining = yamlx::parse(&text)?;
        if remaining.is_none() {
            let has_comments = text.lines().any(|l| l.trim_start().starts_with('#'));
            return Ok(has_comments.then_some(text));
        }
        Ok(Some(text))
    };
    run().map_err(refused)
}

/// 无清单回退剔除：`.env` 中仅移除 `OPENAI_API_KEY`。
pub fn strip_env(existing: &str) -> Result<Option<String>> {
    Ok(env::strip_dotenv(existing, ENV_KEYS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply, inspect as crate_inspect, revert, Layout, Tool};

    fn target(url: &str, model: &str) -> Target {
        Target::simple(url, "oc_test_1", model)
    }

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        (dir, l)
    }

    #[test]
    fn merge_config_uses_root_url_without_v1_and_preserves_comments_and_extensions() {
        let existing = "# Goose config\nextensions:\n  developer:\n    enabled: true\n";
        let out = merge_config(
            Some(existing),
            &target("http://127.0.0.1:8787/client/goose/v1/", "claude-sonnet-5"),
        )
        .unwrap();
        assert!(out.starts_with("# Goose config\n"));
        assert!(out.contains("extensions:\n  developer:\n    enabled: true\n"));
        assert!(out.contains("GOOSE_PROVIDER: openai\n"));
        assert!(out.contains("GOOSE_MODEL: claude-sonnet-5\n"));
        assert!(out.contains("OPENAI_HOST: \"http://127.0.0.1:8787/client/goose\"\n"));
        assert!(!out.contains("/client/goose/v1"));
        assert!(out.contains("OPENAI_BASE_PATH: v1/chat/completions\n"));

        let env_out = merge_env(
            Some("# Goose env\nKEEP_FLAG=1\nOPENAI_API_KEY=old\n"),
            &target("http://127.0.0.1:8787/client/goose", "claude-sonnet-5"),
        )
        .unwrap();
        assert!(env_out.starts_with("# Goose env\n"));
        assert!(env_out.contains("KEEP_FLAG=1\n"));
        assert!(env_out.contains("OPENAI_API_KEY=oc_test_1\n"));

        let seen = inspect(Some(&out), Some(&env_out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/goose")
        );
        assert_eq!(seen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(seen.api_key.as_deref(), Some("oc_test_1"));

        let stripped_cfg = strip_config(&out).unwrap().expect("应保留注释与扩展");
        assert!(stripped_cfg.contains("# Goose config\n"));
        assert!(stripped_cfg.contains("enabled: true\n"));
        assert!(!stripped_cfg.contains("GOOSE_PROVIDER:"));
        assert!(!stripped_cfg.contains("OPENAI_HOST:"));

        let stripped_env = strip_env(&env_out).unwrap().expect("应保留注释与无关变量");
        assert!(stripped_env.contains("KEEP_FLAG=1\n"));
        assert!(!stripped_env.contains("OPENAI_API_KEY="));
    }

    #[test]
    fn inspect_and_strip_leave_non_openai_provider_alone() {
        let other = "GOOSE_PROVIDER: anthropic\nGOOSE_MODEL: claude-sonnet-4\n";
        assert_eq!(
            inspect(Some(other), Some("OPENAI_API_KEY=oc_test_1\n")),
            Seen::default()
        );
        assert_eq!(strip_config(other).unwrap().as_deref(), Some(other));
    }

    #[test]
    fn merge_refuses_corrupt_yaml_and_apply_revert_round_trip() {
        let (_d, l) = layout();
        let dir = l.home.join(".config").join("goose");
        let cfg_path = dir.join("config.yaml");
        let env_path = dir.join(".env");
        std::fs::create_dir_all(&dir).unwrap();
        let orig_cfg = "# user\nGOOSE_TEMPERATURE: 0.2\n";
        let orig_env = "# user env\nFOO=bar\n";
        std::fs::write(&cfg_path, orig_cfg).unwrap();
        std::fs::write(&env_path, orig_env).unwrap();

        let applied = apply(
            &l,
            Tool::Goose,
            &target("http://127.0.0.1:8787/client/goose/v1", "claude-sonnet-5"),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 2);
        assert!(applied
            .files
            .iter()
            .all(|f| !f.created && f.backup.is_some()));

        let insp = crate_inspect(&l, Tool::Goose).unwrap();
        assert!(insp.exists);
        assert!(insp.revertible);
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/goose")
        );
        assert_eq!(insp.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(insp.api_key.as_deref(), Some("oc_test_1"));

        let rev = revert(&l, Tool::Goose).unwrap();
        assert_eq!(rev.restored.len(), 2);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), orig_cfg);
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), orig_env);

        // 损坏 YAML 时拒绝写入且不留清单。
        std::fs::write(&cfg_path, "GOOSE_PROVIDER:\n\tbad: true\n").unwrap();
        assert!(apply(
            &l,
            Tool::Goose,
            &target("http://127.0.0.1:8787/client/goose", "claude-sonnet-5"),
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), orig_env);
        assert!(!l.backups.join("goose.json").exists());
    }

    #[test]
    fn layout_discover_uses_windows_appdata_folder_when_present() {
        let (_d, l) = layout();
        let win_dir = l
            .home
            .join("AppData")
            .join("Roaming")
            .join("Block")
            .join("goose")
            .join("config");
        std::fs::create_dir_all(&win_dir).unwrap();

        let new_files = l.files(Tool::Goose);
        assert_eq!(
            new_files[0],
            l.home.join(".config").join("goose").join("config.yaml")
        );

        let discovered = Layout::discover(&l.home, &l.backups);
        let disc_files = discovered.files(Tool::Goose);
        if cfg!(windows) {
            assert!(disc_files[0].ends_with(
                std::path::Path::new("Block")
                    .join("goose")
                    .join("config")
                    .join("config.yaml")
            ));
        } else {
            assert_eq!(disc_files[0], win_dir.join("config.yaml"));
            assert_eq!(disc_files[1], win_dir.join(".env"));
        }
    }
}
