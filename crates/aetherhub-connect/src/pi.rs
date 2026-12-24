//! Pi（pi coding agent）：`~/.pi/agent/models.json` + `~/.pi/agent/settings.json`。
//!
//! models.json 里加一个自定义供应商 `nexus`：OpenAI Chat 协议，地址是网关上 Pi 自己的口；
//! settings.json 里把启动默认的供应商 / 模型指过去。Pi 内置的供应商（anthropic、openai…）一个
//! 都不动：它们各有自己的登录态，改它们的 `baseUrl` 等于把用户的订阅也劫到网关上。
//!
//! 走 OpenAI Chat 而不是 Anthropic / Responses：Pi 对认不出的地址按 OpenAI 本家的写法发
//! （`max_completion_tokens`、`developer` 角色、`stream_options`），这些网关都认；思考内容网关回的
//! 是 `reasoning_content`，Pi 也读它。哪条通道的模型都走得通，和 OpenCode 一样。
//!
//! Pi 读 models.json 时允许注释（JSONC），可重新序列化会把注释弄丢，所以带注释的文件拒绝改。
//! 钥匙按字面量写：Pi 把 `$NAME` 当环境变量、开头的 `!` 当命令，所以这两个字符要转义。
//!
//! **写进去的键与前端 `relay/snippets.ts::piModelsJson` / `piSettingsJson` 一致。**

use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};
use serde_json::{json, Map, Value};

pub const PROVIDER: &str = "nexus";
const API: &str = "openai-completions";
const MODELS: &str = "~/.pi/agent/models.json";
const SETTINGS: &str = "~/.pi/agent/settings.json";

fn parse(existing: Option<&str>, what: &str) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(AppError::invalid(format!("{what} 顶层不是一个对象，没有改动它。"))
            .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。")),
        Err(e) => Err(AppError::invalid(format!(
            "{what} 不是合法的 JSON（{e}），没有改动它。"
        ))
        .with_hint(
            "Pi 允许在这份文件里写注释，但改写会把注释弄丢，所以 AetherHub 不碰带注释的文件。删掉注释，或先备份后删掉它再接入。",
        )),
    }
}

/// `map[key]` 当对象用；不是对象（或没有）就换成空对象。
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

/// 写进 `apiKey` 的字面量：`$` → `$$`，开头的 `!` → `$!`。
fn literal(key: &str) -> String {
    let escaped = key.replace('$', "$$");
    match escaped.strip_prefix('!') {
        Some(rest) => format!("$!{rest}"),
        None => escaped,
    }
}

/// [`literal`] 的反向：比对网关口令时用。
fn unliteral(value: &str) -> String {
    let head = match value.strip_prefix("$!") {
        Some(rest) => format!("!{rest}"),
        None => value.to_string(),
    };
    head.replace("$$", "$")
}

/// models.json：只动 `providers.nexus` 里我们那几个键（显示名只在没有时补上）。
///
/// 模型列表只放路由写进来的那一个；用户给这个 id 的条目手调过的字段（`reasoning`、
/// `contextWindow`…）原样留着。
pub fn merge_models(existing: Option<&str>, t: &Target) -> Result<String> {
    let model = t.model.trim();
    let mut root = parse(existing, MODELS)?;
    let ours = object(object(&mut root, "providers"), PROVIDER);
    let mut kept = ours
        .get("models")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(model))
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default();
    kept.insert("id".into(), json!(model));
    kept.entry("reasoning").or_insert_with(|| json!(true));
    kept.entry("input")
        .or_insert_with(|| json!(["text", "image"]));
    kept.entry("contextWindow")
        .or_insert_with(|| json!(200_000));
    kept.entry("maxTokens").or_insert_with(|| json!(32_000));

    ours.entry("name").or_insert_with(|| json!("AetherHub"));
    ours.insert("baseUrl".into(), json!(t.v1_url()));
    ours.insert("api".into(), json!(API));
    ours.insert("apiKey".into(), json!(literal(&t.api_key)));
    ours.insert("models".into(), json!([Value::Object(kept)]));
    Ok(pretty(root))
}

/// settings.json：启动默认的供应商和模型。
pub fn merge_settings(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut root = parse(existing, SETTINGS)?;
    root.insert("defaultProvider".into(), json!(PROVIDER));
    root.insert("defaultModel".into(), json!(t.model.trim()));
    Ok(pretty(root))
}

/// 撤销兜底：删掉我们的供应商。`providers` 是 models.json 的必填项，删空了也留着；整份只剩
/// 它（和 `$schema`）就返回 `None`，文件可以删了。
pub fn strip_models(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing), MODELS)?;
    if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
        providers.remove(PROVIDER);
    }
    let leftover = root.iter().any(|(k, v)| match k.as_str() {
        "$schema" => false,
        "providers" => v.as_object().is_none_or(|o| !o.is_empty()),
        _ => true,
    });
    Ok(leftover.then(|| pretty(root)))
}

/// 撤销兜底：默认供应商正指着我们时，把默认的供应商和模型一起删掉（交还给 Pi 自己选）。
pub fn strip_settings(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing), SETTINGS)?;
    if root.get("defaultProvider").and_then(Value::as_str) == Some(PROVIDER) {
        root.remove("defaultProvider");
        root.remove("defaultModel");
    }
    Ok((!root.is_empty()).then(|| pretty(root)))
}

/// 现在指向哪。模型取启动默认（指着我们时），否则取我们那条供应商里的第一个。
pub fn inspect(models: Option<&str>, settings: Option<&str>) -> Seen {
    let models = models.and_then(|t| serde_json::from_str::<Value>(t).ok());
    let ours = models.as_ref().and_then(|v| v.pointer("/providers/nexus"));
    let text = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let settings = settings.and_then(|t| serde_json::from_str::<Value>(t).ok());
    let default = settings
        .as_ref()
        .filter(|s| s.get("defaultProvider").and_then(Value::as_str) == Some(PROVIDER))
        .and_then(|s| text(s.get("defaultModel")));
    Seen {
        base_url: text(ours.and_then(|o| o.get("baseUrl"))),
        model: default.or_else(|| text(ours.and_then(|o| o.pointer("/models/0/id")))),
        api_key: text(ours.and_then(|o| o.get("apiKey"))).map(|k| unliteral(&k)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target::simple(
            "http://127.0.0.1:8787/client/pi",
            "!nx-$key",
            "claude-sonnet-5",
        )
    }

    #[test]
    fn merge_enriches_model_capabilities_and_preserves_user_overrides() {
        let out = merge_models(None, &target()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let m = &v["providers"]["nexus"]["models"][0];
        assert_eq!(m["id"], "claude-sonnet-5");
        assert_eq!(m["reasoning"], true);
        assert_eq!(m["input"], json!(["text", "image"]));
        assert_eq!(m["contextWindow"], 200_000);
        assert_eq!(m["maxTokens"], 32_000);

        let settings = merge_settings(None, &target()).unwrap();
        let seen = inspect(Some(&out), Some(&settings));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/pi/v1")
        );
        assert_eq!(seen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(seen.api_key.as_deref(), Some("!nx-$key"));

        // 用户已手调过的 contextWindow 不会被覆盖。
        let customized = r#"{"providers":{"nexus":{"models":[{"id":"claude-sonnet-5","contextWindow":1000000}]}}}"#;
        let out2 = merge_models(Some(customized), &target()).unwrap();
        let v2: Value = serde_json::from_str(&out2).unwrap();
        assert_eq!(
            v2["providers"]["nexus"]["models"][0]["contextWindow"],
            1_000_000
        );
        assert_eq!(v2["providers"]["nexus"]["models"][0]["reasoning"], true);
    }
}
