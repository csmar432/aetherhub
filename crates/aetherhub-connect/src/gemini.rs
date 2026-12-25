//! Gemini CLI：`~/.gemini/settings.json` + `~/.gemini/.env`。
//!
//! 非破坏性地把 `security.auth.selectedType` 设为 `"gemini-api-key"`，并在 `.env` 里更新
//! `GOOGLE_GEMINI_BASE_URL`（不带 `/v1`，Gemini CLI 会自己拼 `/v1beta/models/...`）、
//! `GEMINI_API_KEY` 与 `GEMINI_MODEL`。其余 JSON 键、`.env` 注释与无关变量全部原样保留；
//! 文件原本就是损坏 JSON 时拒绝写入，避免破坏用户现有配置。

use crate::{env, Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::{json, Map, Value};

const SETTINGS_PATH: &str = "~/.gemini/settings.json";
const AUTH_TYPE: &str = "gemini-api-key";

pub const ENV_KEYS: &[&str] = &["GOOGLE_GEMINI_BASE_URL", "GEMINI_API_KEY", "GEMINI_MODEL"];

fn parse(existing: Option<&str>) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(
            AppError::invalid(format!("{SETTINGS_PATH} 顶层不是一个对象，没有改动它。"))
                .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。"),
        ),
        Err(e) => Err(AppError::invalid(format!(
            "{SETTINGS_PATH} 不是合法的 JSON（{e}），没有改动它。"
        ))
        .with_hint("手动修好这份文件，或先备份后删掉它再接入。")),
    }
}

fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = map.entry(key).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("刚确认过是对象")
}

fn pretty(m: Map<String, Value>) -> String {
    let mut s = serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

/// 合并 `~/.gemini/settings.json`：仅设置 `security.auth.selectedType = "gemini-api-key"`。
pub fn merge_settings(existing: Option<&str>, _t: &Target) -> Result<String> {
    let mut root = parse(existing)?;
    let security = object(&mut root, "security");
    let auth = object(security, "auth");
    auth.insert("selectedType".into(), json!(AUTH_TYPE));
    Ok(pretty(root))
}

/// 合并 `~/.gemini/.env`：更新网关根地址（无 `/v1`）、API Key 与模型名，保留注释与无关变量。
pub fn merge_env(existing: Option<&str>, t: &Target) -> Result<String> {
    let root_url = t.root_url();
    let model = t.model.trim();
    env::upsert_dotenv(
        existing,
        &[
            ("GOOGLE_GEMINI_BASE_URL", &root_url),
            ("GEMINI_API_KEY", &t.api_key),
            ("GEMINI_MODEL", model),
        ],
    )
}

/// 读取当前 Gemini CLI 配置；若 `settings.json` 已切走认证方式则返回空。
pub fn inspect(settings: Option<&str>, env_text: Option<&str>) -> Seen {
    if let Some(raw) = settings.map(str::trim).filter(|s| !s.is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Seen::default();
        };
        if let Some(selected) = v
            .pointer("/security/auth/selectedType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if selected != AUTH_TYPE {
                return Seen::default();
            }
        }
    }
    Seen {
        base_url: env::read_dotenv_key(env_text, "GOOGLE_GEMINI_BASE_URL"),
        model: env::read_dotenv_key(env_text, "GEMINI_MODEL"),
        api_key: env::read_dotenv_key(env_text, "GEMINI_API_KEY"),
    }
}

/// 无清单回退剔除：`settings.json` 中仅移除我们写入的 `selectedType = "gemini-api-key"`。
pub fn strip_settings(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing))?;
    let mut drop_security = false;
    if let Some(security) = root.get_mut("security").and_then(Value::as_object_mut) {
        let mut drop_auth = false;
        if let Some(auth) = security.get_mut("auth").and_then(Value::as_object_mut) {
            if auth
                .get("selectedType")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(AUTH_TYPE)
            {
                auth.remove("selectedType");
            }
            drop_auth = auth.is_empty();
        }
        if drop_auth {
            security.remove("auth");
        }
        drop_security = security.is_empty();
    }
    if drop_security {
        root.remove("security");
    }
    if root.is_empty() {
        return Ok(None);
    }
    Ok(Some(pretty(root)))
}

/// 无清单回退剔除：`.env` 中仅移除我们写入的三条变量。
pub fn strip_env(existing: &str) -> Result<Option<String>> {
    Ok(env::strip_dotenv(existing, ENV_KEYS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply, inspect as crate_inspect, revert, Layout, Tool};

    fn target(url: &str) -> Target {
        Target::simple(url, "sk_test_123", "gemini-2.5-pro")
    }

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        (dir, l)
    }

    #[test]
    fn merge_settings_preserves_unrelated_fields_and_refuses_corrupt_json() {
        let existing = r#"{
  "theme": "Default",
  "security": {
    "folderTrust": { "enabled": true },
    "auth": { "enforcedType": "gemini-api-key" }
  }
}"#;
        let out = merge_settings(Some(existing), &target("http://127.0.0.1:8787/v1")).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["theme"], "Default");
        assert_eq!(v["security"]["folderTrust"]["enabled"], true);
        assert_eq!(v["security"]["auth"]["enforcedType"], "gemini-api-key");
        assert_eq!(v["security"]["auth"]["selectedType"], "gemini-api-key");

        let err = merge_settings(Some("{ broken"), &target("http://127.0.0.1:8787")).unwrap_err();
        assert!(err.message.contains("不是合法的 JSON"));

        let stripped = strip_settings(&out).unwrap().expect("应保留其余配置");
        let sv: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(sv["theme"], "Default");
        assert_eq!(sv["security"]["folderTrust"]["enabled"], true);
        assert!(sv["security"]["auth"].get("selectedType").is_none());
    }

    #[test]
    fn merge_env_uses_root_url_without_v1_and_preserves_comments_and_other_vars() {
        let existing = "# Gemini CLI env\nKEEP_ME=hello world\nGEMINI_API_KEY=old_key\nGEMINI_API_KEY=dup_key\n";
        let out = merge_env(
            Some(existing),
            &target("http://127.0.0.1:8787/client/gemini/v1/"),
        )
        .unwrap();
        assert!(out.starts_with("# Gemini CLI env\n"));
        assert!(out.contains("KEEP_ME=hello world\n"));
        assert!(out.contains("GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/client/gemini\n"));
        assert!(!out.contains("/client/gemini/v1"));
        assert!(out.contains("GEMINI_API_KEY=sk_test_123\n"));
        assert!(out.contains("GEMINI_MODEL=gemini-2.5-pro\n"));
        assert_eq!(out.matches("GEMINI_API_KEY=").count(), 1);

        let seen = inspect(None, Some(&out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/gemini")
        );
        assert_eq!(seen.api_key.as_deref(), Some("sk_test_123"));
        assert_eq!(seen.model.as_deref(), Some("gemini-2.5-pro"));

        let stripped = strip_env(&out).unwrap().expect("应保留注释与无关变量");
        assert!(stripped.contains("# Gemini CLI env"));
        assert!(stripped.contains("KEEP_ME=hello world"));
        assert!(!stripped.contains("GOOGLE_GEMINI_BASE_URL="));
        assert!(!stripped.contains("GEMINI_API_KEY="));
        assert!(!stripped.contains("GEMINI_MODEL="));
    }

    #[test]
    fn merge_env_rejects_newlines_in_values() {
        let bad = Target::simple(
            "http://127.0.0.1:8787",
            "sk_test_123\nEVIL=1",
            "gemini-2.5-pro",
        );
        assert!(merge_env(None, &bad).is_err());
    }

    #[test]
    fn inspect_ignores_env_when_auth_selected_type_switched_away() {
        let settings = r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#;
        let env_text =
            "GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/client/gemini\nGEMINI_API_KEY=sk_test_123\nGEMINI_MODEL=gemini-2.5-pro\n";
        assert_eq!(inspect(Some(settings), Some(env_text)), Seen::default());
    }

    #[test]
    fn full_apply_backup_inspect_revert_and_corrupt_refusal() {
        let (_d, l) = layout();
        let dir = l.home.join(".gemini");
        let settings_path = dir.join("settings.json");
        let env_path = dir.join(".env");

        // 全新环境接入 -> inspect -> revert 删掉两份文件
        let applied = apply(
            &l,
            Tool::Gemini,
            &target("http://127.0.0.1:8787/client/gemini/v1"),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 2);
        assert!(applied.files.iter().all(|f| f.created));

        let insp = crate_inspect(&l, Tool::Gemini).unwrap();
        assert!(insp.exists);
        assert!(insp.revertible);
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/gemini")
        );
        assert_eq!(insp.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(insp.api_key.as_deref(), Some("sk_test_123"));

        let rev = revert(&l, Tool::Gemini).unwrap();
        assert_eq!(rev.removed.len(), 2);
        assert!(!settings_path.exists());
        assert!(!env_path.exists());

        // 已有文件备份 -> 再次接入不覆盖备份 -> revert 字节级还原
        std::fs::create_dir_all(&dir).unwrap();
        let orig_settings = "{\n  \"theme\": \"GitHub\"\n}\n";
        let orig_env = "# user comment\nFOO=bar\n";
        std::fs::write(&settings_path, orig_settings).unwrap();
        std::fs::write(&env_path, orig_env).unwrap();

        let first = apply(
            &l,
            Tool::Gemini,
            &target("http://127.0.0.1:8787/client/gemini"),
        )
        .unwrap();
        assert!(first.files.iter().all(|f| !f.created && f.backup.is_some()));
        let second = apply(
            &l,
            Tool::Gemini,
            &target("https://relay.example.com/client/gemini"),
        )
        .unwrap();
        assert!(second.files.iter().all(|f| f.backup.is_none()));

        let rev2 = revert(&l, Tool::Gemini).unwrap();
        assert_eq!(rev2.restored.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&settings_path).unwrap(),
            orig_settings
        );
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), orig_env);

        // 损坏 JSON 时绝不写 .env 且不留清单
        std::fs::write(&settings_path, "{ not json").unwrap();
        let err = apply(&l, Tool::Gemini, &target("http://127.0.0.1:8787")).unwrap_err();
        assert!(err.message.contains("不是合法的 JSON"));
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), orig_env);
        assert!(!l.backups.join("gemini.json").exists());
    }
}
