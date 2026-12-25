//! Factory Droid CLI：`~/.factory/settings.json`。
//!
//! 非破坏性地在顶层 `customModels` 数组里新增或更新一条 AetherHub 自定义模型记录
//! （`provider: "anthropic"`、`baseUrl: target.root_url()`、`maxOutputTokens: 65536`），
//! 其余 `customModels` 条目与所有顶层键原样保留。文件原本就是非法 JSON 或顶层不是对象时
//! 拒绝写入。

use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::{json, Map, Value};

const SETTINGS_PATH: &str = "~/.factory/settings.json";
const DISPLAY_PREFIX: &str = "AetherHub";
const PROVIDER: &str = "anthropic";
const MAX_OUTPUT_TOKENS: u64 = 65_536;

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

fn pretty(m: Map<String, Value>) -> String {
    let mut s = serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

fn is_droid_gateway_url(url: &str) -> bool {
    url.trim().to_ascii_lowercase().contains("/client/droid")
}

fn is_ours(obj: &Map<String, Value>) -> bool {
    let url_match = obj
        .get("baseUrl")
        .and_then(Value::as_str)
        .is_some_and(is_droid_gateway_url);
    let name_match = obj
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| s.starts_with(DISPLAY_PREFIX));
    url_match || name_match
}

fn clean_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn fill_entry(entry: &mut Map<String, Value>, t: &Target) {
    let model = t.model.trim();
    entry.insert(
        "displayName".into(),
        json!(format!("{DISPLAY_PREFIX} ({model})")),
    );
    entry.insert("model".into(), json!(model));
    entry.insert("baseUrl".into(), json!(t.root_url()));
    entry.insert("apiKey".into(), json!(t.api_key));
    entry.insert("provider".into(), json!(PROVIDER));
    entry.insert("maxOutputTokens".into(), json!(MAX_OUTPUT_TOKENS));
}

/// 合并 `~/.factory/settings.json`：向 `customModels` 新增或原位更新 AetherHub 条目，
/// 保留其他自定义模型与所有顶层字段。
pub fn merge(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut root = parse(existing)?;
    let slot = root.entry("customModels").or_insert_with(|| json!([]));
    if slot.is_null() {
        *slot = json!([]);
    }
    let Some(list) = slot.as_array_mut() else {
        return Err(AppError::invalid(format!(
            "{SETTINGS_PATH} 的 `customModels` 不是数组，没有改动它。"
        ))
        .with_hint("手动修好 `customModels` 字段（应为 `[ ... ]`），或先备份后删掉它再接入。"));
    };

    let mut updated = false;
    list.retain_mut(|item| {
        let Some(obj) = item.as_object_mut() else {
            return true;
        };
        if !is_ours(obj) {
            return true;
        }
        if !updated {
            fill_entry(obj, t);
            updated = true;
            true
        } else {
            false
        }
    });

    if !updated {
        let mut entry = Map::new();
        fill_entry(&mut entry, t);
        list.push(Value::Object(entry));
    }

    Ok(pretty(root))
}

/// 读取当前 Factory Droid 配置：优先匹配 `/client/droid`，其次 AetherHub 条目，最后取首条。
pub fn inspect(existing: Option<&str>) -> Seen {
    let Some(raw) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Seen::default();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(raw) else {
        return Seen::default();
    };
    let Some(list) = root.get("customModels").and_then(Value::as_array) else {
        return Seen::default();
    };
    let chosen = list
        .iter()
        .find_map(|item| {
            let obj = item.as_object()?;
            obj.get("baseUrl")
                .and_then(Value::as_str)
                .is_some_and(is_droid_gateway_url)
                .then_some(obj)
        })
        .or_else(|| {
            list.iter()
                .find_map(|item| item.as_object().filter(|obj| is_ours(obj)))
        })
        .or_else(|| list.iter().find_map(Value::as_object));

    let Some(obj) = chosen else {
        return Seen::default();
    };
    Seen {
        base_url: clean_str(obj, "baseUrl"),
        model: clean_str(obj, "model"),
        api_key: clean_str(obj, "apiKey"),
    }
}

/// 无清单回退剔除：仅移除 `customModels` 中的 AetherHub / `/client/droid` 条目；
/// 移除后数组为空则删掉 `customModels` 键，顶层对象为空则返回 `None`。
pub fn strip_settings(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing))?;
    let mut drop_key = false;
    if let Some(list) = root.get_mut("customModels").and_then(Value::as_array_mut) {
        let before = list.len();
        list.retain(|item| !item.as_object().is_some_and(is_ours));
        drop_key = list.len() != before && list.is_empty();
    }
    if drop_key {
        root.remove("customModels");
    }
    if root.is_empty() {
        return Ok(None);
    }
    Ok(Some(pretty(root)))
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
        (dir, l)
    }

    #[test]
    fn merge_upserts_entry_preserves_other_models_and_strips_cleanly() {
        let existing = r#"{
  "sound": false,
  "customModels": [
    {
      "displayName": "Personal Local",
      "model": "llama-local",
      "baseUrl": "http://127.0.0.1:11434",
      "apiKey": "oc_test_1",
      "provider": "generic-chat-completion-api"
    }
  ]
}"#;
        let out = merge(
            Some(existing),
            &target("http://127.0.0.1:8787/client/droid/v1", "claude-sonnet-5"),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["sound"], false);
        let list = v["customModels"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["displayName"], "Personal Local");
        assert_eq!(list[1]["displayName"], "AetherHub (claude-sonnet-5)");
        assert_eq!(list[1]["model"], "claude-sonnet-5");
        assert_eq!(list[1]["baseUrl"], "http://127.0.0.1:8787/client/droid");
        assert_eq!(list[1]["apiKey"], "tok_test_1");
        assert_eq!(list[1]["provider"], "anthropic");
        assert_eq!(list[1]["maxOutputTokens"], 65_536);

        let seen = inspect(Some(&out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/droid")
        );
        assert_eq!(seen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(seen.api_key.as_deref(), Some("tok_test_1"));

        // 再次合并应原地更新，不产生重复条目。
        let updated = merge(
            Some(&out),
            &target("https://relay.example.com/client/droid", "claude-opus-4-6"),
        )
        .unwrap();
        let uv: Value = serde_json::from_str(&updated).unwrap();
        let ulist = uv["customModels"].as_array().unwrap();
        assert_eq!(ulist.len(), 2);
        assert_eq!(ulist[1]["displayName"], "AetherHub (claude-opus-4-6)");
        assert_eq!(
            ulist[1]["baseUrl"],
            "https://relay.example.com/client/droid"
        );

        let stripped = strip_settings(&out)
            .unwrap()
            .expect("应保留其它 customModels 与顶层键");
        let sv: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(sv["sound"], false);
        let slist = sv["customModels"].as_array().unwrap();
        assert_eq!(slist.len(), 1);
        assert_eq!(slist[0]["displayName"], "Personal Local");
    }

    #[test]
    fn strip_removes_empty_custom_models_and_returns_none_when_root_empty() {
        let out = merge(
            None,
            &target("http://127.0.0.1:8787/client/droid", "claude-sonnet-5"),
        )
        .unwrap();
        assert!(strip_settings(&out).unwrap().is_none());

        let with_other_top = merge(
            Some(r#"{"theme":"dark"}"#),
            &target("http://127.0.0.1:8787/client/droid", "claude-sonnet-5"),
        )
        .unwrap();
        let stripped = strip_settings(&with_other_top).unwrap().unwrap();
        let sv: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(sv["theme"], "dark");
        assert!(sv.get("customModels").is_none());
    }

    #[test]
    fn merge_refuses_invalid_json_and_non_array_custom_models() {
        let t = target("http://127.0.0.1:8787/client/droid", "claude-sonnet-5");
        assert!(merge(Some("{ broken"), &t)
            .unwrap_err()
            .message
            .contains("不是合法的 JSON"));
        assert!(merge(Some(r#"["not-object"]"#), &t)
            .unwrap_err()
            .message
            .contains("顶层不是一个对象"));
        assert!(merge(Some(r#"{"customModels":{}}"#), &t)
            .unwrap_err()
            .message
            .contains("不是数组"));
    }

    #[test]
    fn apply_inspect_and_revert_lifecycle() {
        let (_d, l) = layout();
        let path = l.home.join(".factory").join("settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let orig = "{\n  \"theme\": \"light\"\n}\n";
        std::fs::write(&path, orig).unwrap();

        let applied = apply(
            &l,
            Tool::Droid,
            &target("http://127.0.0.1:8787/client/droid", "claude-sonnet-5"),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 1);
        assert!(!applied.files[0].created);
        assert!(applied.files[0].backup.is_some());

        let insp = crate_inspect(&l, Tool::Droid).unwrap();
        assert!(insp.exists);
        assert!(insp.revertible);
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/droid")
        );
        assert_eq!(insp.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(insp.api_key.as_deref(), Some("tok_test_1"));

        let rev = revert(&l, Tool::Droid).unwrap();
        assert_eq!(rev.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), orig);
    }
}
