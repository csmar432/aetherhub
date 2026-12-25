//! Qwen Code：`~/.qwen/settings.json` + `~/.qwen/.env`。
//!
//! 非破坏性地设置 `security.auth.selectedType = "openai"`、`model.name`，并在
//! `modelProviders.openai` 数组里新增或更新对应条目（`envKey = "OPENAI_API_KEY"`、
//! `baseUrl = target.v1_url()`）；同时在 `.env` 里更新 `OPENAI_API_KEY`、
//! `OPENAI_BASE_URL` 与 `OPENAI_MODEL`。绝不触碰 `~/.qwen/oauth_creds.json`。

use crate::{env, Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::{json, Map, Value};

const SETTINGS_PATH: &str = "~/.qwen/settings.json";
const AUTH_TYPE: &str = "openai";
const ENV_KEY_NAME: &str = "OPENAI_API_KEY";

pub const ENV_KEYS: &[&str] = &["OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL"];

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

fn is_gateway_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("/client/qwencode")
}

/// 合并 `~/.qwen/settings.json`：写入 `security.auth.selectedType`、`model.name` 与
/// `modelProviders.openai` 条目，保留其他供应商与无关字段，绝不碰 `oauth_creds.json`。
pub fn merge_settings(existing: Option<&str>, t: &Target) -> Result<String> {
    let model_id = t.model.trim();
    let v1_url = t.v1_url();
    let mut root = parse(existing)?;

    let security = object(&mut root, "security");
    let auth = object(security, "auth");
    auth.insert("selectedType".into(), json!(AUTH_TYPE));

    let model = object(&mut root, "model");
    model.insert("name".into(), json!(model_id));

    let providers = object(&mut root, "modelProviders");
    let openai_slot = providers.entry("openai").or_insert_with(|| json!([]));
    if !openai_slot.is_array() {
        *openai_slot = json!([]);
    }
    let list = openai_slot.as_array_mut().expect("刚确认过是数组");
    if let Some(entry) = list.iter_mut().find_map(|item| {
        let obj = item.as_object_mut()?;
        (obj.get("id").and_then(Value::as_str).map(str::trim) == Some(model_id)).then_some(obj)
    }) {
        entry.insert("id".into(), json!(model_id));
        entry.entry("name").or_insert_with(|| json!(model_id));
        entry.insert("baseUrl".into(), json!(v1_url));
        entry.insert("envKey".into(), json!(ENV_KEY_NAME));
    } else {
        list.push(json!({
            "id": model_id,
            "name": model_id,
            "baseUrl": v1_url,
            "envKey": ENV_KEY_NAME,
        }));
    }

    Ok(pretty(root))
}

/// 合并 `~/.qwen/.env`：更新 `OPENAI_API_KEY`、`OPENAI_BASE_URL`（带 `/v1`）与 `OPENAI_MODEL`。
pub fn merge_env(existing: Option<&str>, t: &Target) -> Result<String> {
    let v1_url = t.v1_url();
    let model = t.model.trim();
    env::upsert_dotenv(
        existing,
        &[
            ("OPENAI_API_KEY", &t.api_key),
            ("OPENAI_BASE_URL", &v1_url),
            ("OPENAI_MODEL", model),
        ],
    )
}

/// 读取当前 Qwen Code 配置；若 `settings.json` 已切走认证方式则返回空。
pub fn inspect(settings: Option<&str>, env_text: Option<&str>) -> Seen {
    let mut settings_model = None;
    let mut settings_base_url = None;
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
        settings_model = v
            .pointer("/model/name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(list) = v
            .pointer("/modelProviders/openai")
            .and_then(Value::as_array)
        {
            let matched = settings_model.as_deref().and_then(|m| {
                list.iter()
                    .find(|item| item.get("id").and_then(Value::as_str).map(str::trim) == Some(m))
            });
            let chosen = matched.or_else(|| list.first());
            settings_base_url = chosen
                .and_then(|item| item.get("baseUrl"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }
    Seen {
        base_url: settings_base_url.or_else(|| env::read_dotenv_key(env_text, "OPENAI_BASE_URL")),
        model: settings_model.or_else(|| env::read_dotenv_key(env_text, "OPENAI_MODEL")),
        api_key: env::read_dotenv_key(env_text, "OPENAI_API_KEY"),
    }
}

/// 无清单回退剔除：仅移除我们写入的 `selectedType`、`model.name` 与对应 `modelProviders.openai` 条目。
pub fn strip_settings(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing))?;
    let selected_openai = root
        .get("security")
        .and_then(|s| s.get("auth"))
        .and_then(|a| a.get("selectedType"))
        .and_then(Value::as_str)
        .map(str::trim)
        == Some(AUTH_TYPE);
    let active_model = root
        .get("model")
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut removed_active_entry = false;
    let mut drop_providers = false;
    if let Some(providers) = root
        .get_mut("modelProviders")
        .and_then(Value::as_object_mut)
    {
        let mut drop_openai = false;
        if let Some(list) = providers.get_mut("openai").and_then(Value::as_array_mut) {
            list.retain(|item| {
                let Some(obj) = item.as_object() else {
                    return true;
                };
                let env_key_ours =
                    obj.get("envKey").and_then(Value::as_str).map(str::trim) == Some(ENV_KEY_NAME);
                if !env_key_ours {
                    return true;
                }
                let id_matches = active_model.as_deref().is_some_and(|m| {
                    obj.get("id").and_then(Value::as_str).map(str::trim) == Some(m)
                });
                let url_ours = obj
                    .get("baseUrl")
                    .and_then(Value::as_str)
                    .is_some_and(is_gateway_url);
                if id_matches || url_ours {
                    if id_matches {
                        removed_active_entry = true;
                    }
                    return false;
                }
                true
            });
            drop_openai = list.is_empty();
        }
        if drop_openai {
            providers.remove("openai");
        }
        drop_providers = providers.is_empty();
    }
    if drop_providers {
        root.remove("modelProviders");
    }

    if selected_openai {
        let mut drop_security = false;
        if let Some(security) = root.get_mut("security").and_then(Value::as_object_mut) {
            let mut drop_auth = false;
            if let Some(auth) = security.get_mut("auth").and_then(Value::as_object_mut) {
                auth.remove("selectedType");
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
    }

    if selected_openai && removed_active_entry {
        let mut drop_model = false;
        if let Some(model) = root.get_mut("model").and_then(Value::as_object_mut) {
            model.remove("name");
            drop_model = model.is_empty();
        }
        if drop_model {
            root.remove("model");
        }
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

    fn target(url: &str, model: &str) -> Target {
        Target::simple(url, "sk_test_123", model)
    }

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        (dir, l)
    }

    #[test]
    fn merge_settings_upserts_provider_entry_and_preserves_other_providers() {
        let existing = r#"{
  "theme": "Default",
  "security": { "folderTrust": true },
  "modelProviders": {
    "anthropic": [{ "id": "claude-sonnet-4", "baseUrl": "https://api.anthropic.com" }],
    "openai": [
      { "id": "custom-oai", "name": "Custom", "baseUrl": "https://other.example/v1", "envKey": "CUSTOM_KEY" }
    ]
  }
}"#;
        let out = merge_settings(
            Some(existing),
            &target("http://127.0.0.1:8787/client/qwencode", "qwen3-coder-plus"),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["theme"], "Default");
        assert_eq!(v["security"]["folderTrust"], true);
        assert_eq!(v["security"]["auth"]["selectedType"], "openai");
        assert_eq!(v["model"]["name"], "qwen3-coder-plus");
        assert_eq!(
            v["modelProviders"]["anthropic"].as_array().unwrap().len(),
            1
        );
        let openai = v["modelProviders"]["openai"].as_array().unwrap();
        assert_eq!(openai.len(), 2);
        assert_eq!(openai[1]["id"], "qwen3-coder-plus");
        assert_eq!(openai[1]["name"], "qwen3-coder-plus");
        assert_eq!(
            openai[1]["baseUrl"],
            "http://127.0.0.1:8787/client/qwencode/v1"
        );
        assert_eq!(openai[1]["envKey"], "OPENAI_API_KEY");

        // 同模型再次合并时原地更新，不产生重复条目。
        let updated = merge_settings(
            Some(&out),
            &target(
                "https://relay.example.com/client/qwencode/v1",
                "qwen3-coder-plus",
            ),
        )
        .unwrap();
        let uv: Value = serde_json::from_str(&updated).unwrap();
        let ulist = uv["modelProviders"]["openai"].as_array().unwrap();
        assert_eq!(ulist.len(), 2);
        assert_eq!(
            ulist[1]["baseUrl"],
            "https://relay.example.com/client/qwencode/v1"
        );

        let stripped = strip_settings(&out)
            .unwrap()
            .expect("应保留其它供应商与主题");
        let sv: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(sv["theme"], "Default");
        assert!(sv["security"].get("auth").is_none());
        assert!(sv.get("model").is_none());
        assert_eq!(sv["modelProviders"]["openai"].as_array().unwrap().len(), 1);
        assert_eq!(sv["modelProviders"]["openai"][0]["id"], "custom-oai");
    }

    #[test]
    fn merge_settings_refuses_corrupt_json_and_env_preserves_comments() {
        let err = merge_settings(
            Some(r#"["not an object"]"#),
            &target("http://127.0.0.1:8787", "qwen3-coder-plus"),
        )
        .unwrap_err();
        assert!(err.message.contains("顶层不是一个对象"));

        let bad_err = merge_settings(
            Some("{ broken"),
            &target("http://127.0.0.1:8787", "qwen3-coder-plus"),
        )
        .unwrap_err();
        assert!(bad_err.message.contains("不是合法的 JSON"));

        let existing = "# Qwen Code env\nOTHER_FLAG=1\nOPENAI_BASE_URL=https://old.example/v1\n";
        let out = merge_env(
            Some(existing),
            &target("http://127.0.0.1:8787/client/qwencode", "qwen3-coder-plus"),
        )
        .unwrap();
        assert!(out.starts_with("# Qwen Code env\n"));
        assert!(out.contains("OTHER_FLAG=1\n"));
        assert!(out.contains("OPENAI_API_KEY=sk_test_123\n"));
        assert!(out.contains("OPENAI_BASE_URL=http://127.0.0.1:8787/client/qwencode/v1\n"));
        assert!(out.contains("OPENAI_MODEL=qwen3-coder-plus\n"));

        let stripped = strip_env(&out).unwrap().expect("应保留无关变量");
        assert!(stripped.contains("OTHER_FLAG=1"));
        assert!(!stripped.contains("OPENAI_API_KEY="));
        assert!(!stripped.contains("OPENAI_BASE_URL="));
        assert!(!stripped.contains("OPENAI_MODEL="));
    }

    #[test]
    fn apply_and_revert_never_touch_oauth_creds_json() {
        let (_d, l) = layout();
        let dir = l.home.join(".qwen");
        std::fs::create_dir_all(&dir).unwrap();
        let oauth_path = dir.join("oauth_creds.json");
        let oauth_original =
            r#"{"access_token":"tok_test_1","refresh_token":"rt-qwen-0123456789abcdef"}"#;
        std::fs::write(&oauth_path, oauth_original).unwrap();

        let applied = apply(
            &l,
            Tool::QwenCode,
            &target("http://127.0.0.1:8787/client/qwencode", "qwen3-coder-plus"),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&oauth_path).unwrap(),
            oauth_original,
            "绝不能改动 ~/.qwen/oauth_creds.json"
        );

        let insp = crate_inspect(&l, Tool::QwenCode).unwrap();
        assert!(insp.exists);
        assert!(insp.revertible);
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/qwencode/v1")
        );
        assert_eq!(insp.model.as_deref(), Some("qwen3-coder-plus"));
        assert_eq!(insp.api_key.as_deref(), Some("sk_test_123"));

        let rev = revert(&l, Tool::QwenCode).unwrap();
        assert_eq!(rev.removed.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&oauth_path).unwrap(),
            oauth_original,
            "revert 也绝不能改动 ~/.qwen/oauth_creds.json"
        );
    }

    #[test]
    fn inspect_returns_empty_when_auth_switched_back_to_qwen_oauth() {
        let settings =
            r#"{"security":{"auth":{"selectedType":"qwen-oauth"}},"model":{"name":"coder-model"}}"#;
        let env_text =
            "OPENAI_API_KEY=sk_test_123\nOPENAI_BASE_URL=http://127.0.0.1:8787/client/qwencode/v1\n";
        assert_eq!(inspect(Some(settings), Some(env_text)), Seen::default());
    }

    #[test]
    fn strip_settings_preserves_local_ollama_entry_with_openai_api_key() {
        let existing = r#"{
  "security": { "auth": { "selectedType": "openai" } },
  "model": { "name": "qwen3-coder-plus" },
  "modelProviders": {
    "openai": [
      {
        "id": "ollama-local",
        "name": "Local Ollama",
        "baseUrl": "http://127.0.0.1:11434/v1",
        "envKey": "OPENAI_API_KEY"
      },
      {
        "id": "vllm-local",
        "name": "Local vLLM",
        "baseUrl": "http://localhost:8000/v1",
        "envKey": "OPENAI_API_KEY"
      },
      {
        "id": "qwen3-coder-plus",
        "name": "qwen3-coder-plus",
        "baseUrl": "http://127.0.0.1:8787/client/qwencode/v1",
        "envKey": "OPENAI_API_KEY"
      }
    ]
  }
}"#;
        let stripped = strip_settings(existing)
            .unwrap()
            .expect("应保留本地 Ollama / vLLM 条目");
        let sv: Value = serde_json::from_str(&stripped).unwrap();
        let list = sv["modelProviders"]["openai"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], "ollama-local");
        assert_eq!(list[1]["id"], "vllm-local");
    }
}
