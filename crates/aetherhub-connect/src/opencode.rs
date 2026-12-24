//! OpenCode：`~/.config/opencode/opencode.json`。
//!
//! 注册独立的自定义供应商 `provider.nexus`（`@ai-sdk/openai-compatible`），顶层 `model` 写成
//! `nexus/{id}`，并补齐工具调用、推理、附件与上下文预算声明。绝不劫持内置 `provider.openai`——
//! 否则会破坏 `~/.local/share/opencode/auth.json` 里的原生 OpenAI OAuth，也会让非 OpenAI 模型名
//! 在内置表里报 `ModelNotFoundError` 或丢失工具能力。
//!
//! **写进去的键与前端 `relay/snippets.ts::opencodeJson` 一致。**

use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::{json, Map, Value};

pub const PROVIDER: &str = "nexus";
const SCHEMA_URL: &str = "https://opencode.ai/config.json";
const NPM_PKG: &str = "@ai-sdk/openai-compatible";
const DEFAULT_CONTEXT: u64 = 200_000;
const DEFAULT_OUTPUT: u64 = 32_000;

fn parse(existing: Option<&str>) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(AppError::invalid(
            "~/.config/opencode/opencode.json 顶层不是对象，没有改动它。",
        )
        .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。")),
        Err(e) => Err(AppError::invalid(format!(
            "~/.config/opencode/opencode.json 不是合法 JSON（{e}），没有改动它。"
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

fn is_legacy_nexus_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("/client/opencode")
}

/// 清理旧版误写进 `provider.openai.options` 的本地 Nexus 地址与口令，保留用户自己的其余字段。
fn clean_legacy_openai(provider: &mut Map<String, Value>) -> bool {
    let is_legacy = provider
        .get("openai")
        .and_then(|o| o.pointer("/options/baseURL"))
        .and_then(Value::as_str)
        .is_some_and(is_legacy_nexus_url);
    if !is_legacy {
        return false;
    }
    if let Some(openai) = provider.get_mut("openai").and_then(Value::as_object_mut) {
        if let Some(options) = openai.get_mut("options").and_then(Value::as_object_mut) {
            options.remove("baseURL");
            options.remove("apiKey");
            if options.is_empty() {
                openai.remove("options");
            }
        }
        if openai.is_empty() {
            provider.remove("openai");
        }
    }
    true
}

pub fn merge(existing: Option<&str>, t: &Target) -> Result<String> {
    let model_id = t.model.trim();
    let mut root = parse(existing)?;
    root.entry("$schema").or_insert_with(|| json!(SCHEMA_URL));

    let provider = object(&mut root, "provider");
    clean_legacy_openai(provider);

    let nexus = object(provider, PROVIDER);
    let mut kept_model = nexus
        .get("models")
        .and_then(Value::as_object)
        .and_then(|m| m.get(model_id))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    kept_model.entry("name").or_insert_with(|| json!(model_id));
    kept_model.entry("tool_call").or_insert_with(|| json!(true));
    kept_model.entry("reasoning").or_insert_with(|| json!(true));
    kept_model
        .entry("attachment")
        .or_insert_with(|| json!(true));
    let limit = object(&mut kept_model, "limit");
    limit
        .entry("context")
        .or_insert_with(|| json!(DEFAULT_CONTEXT));
    limit
        .entry("output")
        .or_insert_with(|| json!(DEFAULT_OUTPUT));

    nexus.insert("npm".into(), json!(NPM_PKG));
    nexus.entry("name").or_insert_with(|| json!("AetherHub"));
    let options = object(nexus, "options");
    options.insert("baseURL".into(), json!(t.v1_url()));
    options.insert("apiKey".into(), json!(t.api_key));

    let mut models = Map::new();
    models.insert(model_id.to_string(), Value::Object(kept_model));
    nexus.insert("models".into(), Value::Object(models));

    root.insert("model".into(), json!(format!("{PROVIDER}/{model_id}")));
    Ok(pretty(root))
}

pub fn inspect(existing: Option<&str>) -> Seen {
    let Some(text) = existing else {
        return Seen::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Seen::default();
    };
    let raw_model = v
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let option = |prov: &str, k: &str| {
        v.pointer(&format!("/provider/{prov}/options/{k}"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(m) = raw_model.and_then(|s| s.strip_prefix("nexus/")) {
        let base_url = option(PROVIDER, "baseURL");
        if base_url.is_none() {
            return Seen::default();
        }
        return Seen {
            base_url,
            model: Some(m.trim().to_string()).filter(|s| !s.is_empty()),
            api_key: option(PROVIDER, "apiKey"),
        };
    }
    if let Some(m) = raw_model.and_then(|s| s.strip_prefix("openai/")) {
        let base_url = option("openai", "baseURL");
        if base_url.is_none() {
            return Seen::default();
        }
        return Seen {
            base_url,
            model: Some(m.trim().to_string()).filter(|s| !s.is_empty()),
            api_key: option("openai", "apiKey"),
        };
    }
    Seen::default()
}

pub fn strip(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing))?;
    let cleaned_legacy =
        if let Some(provider) = root.get_mut("provider").and_then(Value::as_object_mut) {
            provider.remove(PROVIDER);
            let legacy = clean_legacy_openai(provider);
            if provider.is_empty() {
                root.remove("provider");
            }
            legacy
        } else {
            false
        };
    let remove_model = root
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|m| m.starts_with("nexus/") || (cleaned_legacy && m.starts_with("openai/")));
    if remove_model {
        root.remove("model");
    }
    let leftover = root.keys().any(|k| k != "$schema");
    if !leftover {
        return Ok(None);
    }
    Ok(Some(pretty(root)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Target {
        Target::simple(
            "http://127.0.0.1:8787/client/opencode",
            "nx-x",
            "claude-sonnet-5",
        )
    }

    #[test]
    fn merge_registers_dedicated_nexus_provider_and_schema() {
        let out = merge(None, &t()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["$schema"], "https://opencode.ai/config.json");
        assert_eq!(v["model"], "nexus/claude-sonnet-5");
        assert!(v["provider"].get("openai").is_none());

        let nexus = &v["provider"]["nexus"];
        assert_eq!(nexus["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(nexus["name"], "AetherHub");
        assert_eq!(
            nexus["options"]["baseURL"],
            "http://127.0.0.1:8787/client/opencode/v1"
        );
        assert_eq!(nexus["options"]["apiKey"], "nx-x");

        let m = &nexus["models"]["claude-sonnet-5"];
        assert_eq!(m["name"], "claude-sonnet-5");
        assert_eq!(m["tool_call"], true);
        assert_eq!(m["reasoning"], true);
        assert_eq!(m["attachment"], true);
        assert_eq!(m["limit"]["context"], 200_000);
        assert_eq!(m["limit"]["output"], 32_000);

        let seen = inspect(Some(&out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/opencode/v1")
        );
        assert_eq!(seen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(seen.api_key.as_deref(), Some("nx-x"));

        assert!(strip(&out).unwrap().is_none());
    }

    #[test]
    fn merge_cleans_up_legacy_local_openai_override_while_keeping_custom_fields() {
        let legacy = r#"{
  "$schema": "https://custom.example/schema.json",
  "provider": {
    "openai": {
      "options": {
        "baseURL": "http://127.0.0.1:8787/v1",
        "apiKey": "nx-old",
        "timeout": 30
      }
    },
    "anthropic": {
      "options": { "timeout": 60 }
    }
  },
  "model": "openai/grok-4.5"
}"#;
        let legacy_seen = inspect(Some(legacy));
        assert_eq!(
            legacy_seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/v1")
        );
        assert_eq!(legacy_seen.model.as_deref(), Some("grok-4.5"));

        let out = merge(Some(legacy), &t()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["$schema"], "https://custom.example/schema.json");
        assert!(v["provider"]["openai"]["options"].get("baseURL").is_none());
        assert!(v["provider"]["openai"]["options"].get("apiKey").is_none());
        assert_eq!(v["provider"]["openai"]["options"]["timeout"], 30);
        assert_eq!(v["provider"]["anthropic"]["options"]["timeout"], 60);
        assert_eq!(v["model"], "nexus/claude-sonnet-5");
    }

    #[test]
    fn merge_removes_empty_legacy_openai_block_completely() {
        let legacy = r#"{
  "provider": {
    "openai": {
      "options": {
        "baseURL": "http://localhost:8787/v1",
        "apiKey": "nx-old"
      }
    }
  },
  "model": "openai/grok-4.5"
}"#;
        let out = merge(Some(legacy), &t()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["provider"].get("openai").is_none());
        assert!(v["provider"].get("nexus").is_some());
    }

    #[test]
    fn strip_and_inspect_preserve_non_nexus_model() {
        let with_anthropic = r#"{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "nexus": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Nexus",
      "options": {
        "baseURL": "http://127.0.0.1:8787/client/opencode/v1",
        "apiKey": "nx-x"
      },
      "models": {
        "claude-sonnet-5": { "name": "claude-sonnet-5" }
      }
    }
  },
  "model": "anthropic/claude-sonnet-4-5"
}"#;
        assert_eq!(inspect(Some(with_anthropic)), Seen::default());

        let stripped = strip(with_anthropic).unwrap().expect("应保留用户的 model");
        let v: Value = serde_json::from_str(&stripped).unwrap();
        assert!(v.get("provider").is_none());
        assert_eq!(v["model"], "anthropic/claude-sonnet-4-5");
    }
}
