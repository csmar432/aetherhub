//! Claude 订阅号。token 不经过 IPC。
//!
//! 授权是 PKCE：在本机 54545 上听 `http://localhost:54545/callback`，和 Claude Code /
//! CLIProxyAPI 同一条路。端口被占时退回「把地址栏贴回来」。也可以直接导入
//! `~/.claude/.credentials.json`、macOS 钥匙串里的 Claude Code 凭证、setup-token 或 Console API Key。

use crate::commands::events;
use crate::state::AppState;
use aetherhub_claude::{ClaudeAccount, ClientProbe, ImportReport, LoginStart, LoginState};
use aetherhub_core::{AppError, ClaudeAccountId, ErrorCode, Result};
use aetherhub_store::activity;
use tauri::{AppHandle, Emitter, State};

#[tauri::command(async)]
pub fn claude_list(state: State<'_, AppState>) -> Result<Vec<ClaudeAccount>> {
    state.claude.list()
}

#[tauri::command]
pub async fn claude_login_start(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
) -> Result<LoginStart> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Claude 授权")?;
    let started = state.claude.start_login_with_proxy(note, proxy_url).await?;
    activity::info(&state.db, "claude", None, "发起 Claude 授权");
    if started.callback_listening {
        let claude = state.claude.clone();
        let gateway = state.gateway.clone();
        let db = state.db.clone();
        let emitter = app.clone();
        let session_id = started.login_id.clone();
        tauri::async_runtime::spawn(async move {
            let result = claude
                .wait_login(&session_id, &|st: LoginState| {
                    let _ = emitter.emit(events::CLAUDE_LOGIN, st);
                })
                .await;
            match result {
                Ok(account) => {
                    if resolved_node_id.is_some() {
                        let _ = gateway.apply_account_isolation(
                            "claude",
                            account.id.as_str(),
                            &account.label,
                            resolved_node_id.as_deref(),
                            true,
                        );
                    }
                    activity::info(
                        &db,
                        "claude",
                        Some(&account.label),
                        "已通过授权添加 Claude 账号",
                    );
                }
                Err(err) if err.code != ErrorCode::Cancelled => activity::warn(
                    &db,
                    "claude",
                    None,
                    format!("Claude 授权未完成：{}", err.message),
                ),
                Err(_) => {}
            }
        });
    }
    Ok(started)
}

#[tauri::command(async)]
pub fn claude_login_cancel(state: State<'_, AppState>) -> Result<()> {
    state.claude.cancel_login();
    Ok(())
}

/// 将多条目批量文本（JSON 数组、容器对象 `{accounts|items|contents|data:[...]}`、NDJSON 或多行文本）
/// 拆分为独立条目字符串，便于 `"__auto__"` 逐条分配不同出口节点并立即绑定。
fn split_multi_items(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed) {
            if arr.len() > 1 {
                let items: Vec<String> = arr
                    .into_iter()
                    .filter_map(|v| serde_json::to_string(&v).ok())
                    .collect();
                if items.len() > 1 {
                    return Some(items);
                }
            }
        }
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(serde_json::Value::Object(ref map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
        {
            for key in ["accounts", "items", "contents", "data"] {
                if let Some(serde_json::Value::Array(arr)) = map.get(key) {
                    if arr.len() > 1 {
                        let items: Vec<String> = arr
                            .iter()
                            .filter_map(|v| serde_json::to_string(v).ok())
                            .collect();
                        if items.len() > 1 {
                            return Some(items);
                        }
                    }
                }
            }
            return None;
        }
        let values: Vec<serde_json::Value> = serde_json::Deserializer::from_str(trimmed)
            .into_iter::<serde_json::Value>()
            .filter_map(|r| r.ok())
            .collect();
        if values.len() > 1 {
            let items: Vec<String> = values
                .into_iter()
                .filter_map(|v| serde_json::to_string(&v).ok())
                .collect();
            if items.len() > 1 {
                return Some(items);
            }
        }
        return None;
    }
    let lines: Vec<String> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    (lines.len() > 1).then_some(lines)
}

#[tauri::command(async)]
pub async fn claude_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ImportReport> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    if raw_proxy_node.as_deref() == Some("__auto__") {
        if let Some(items) = split_multi_items(&text) {
            let mut combined = ImportReport {
                accounts: Vec::new(),
                skipped: Vec::new(),
            };
            for item in &items {
                // 逐账号解析 `"__auto__"` 代理并在入库后立即绑定，确保批量粘贴均匀分散到不同出口节点。
                let (resolved_node_id, proxy_url) = super::accounts::resolve_login_proxy(
                    &state,
                    raw_proxy_node.clone(),
                    "导入 Claude 凭证",
                )?;
                match state
                    .claude
                    .import_text_with_proxy(item, note.as_deref(), proxy_url.as_deref())
                    .await
                {
                    Ok(part) => {
                        for a in part.accounts {
                            if should_isolate || resolved_node_id.is_some() {
                                let _ = state.gateway.apply_account_isolation(
                                    "claude",
                                    a.id.as_str(),
                                    &a.label,
                                    resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
                                    auto_pin,
                                );
                            }
                            activity::info(
                                &state.db,
                                "claude",
                                Some(&a.label),
                                "已添加 Claude 账号",
                            );
                            combined.accounts.push(a);
                        }
                        combined.skipped.extend(part.skipped);
                    }
                    Err(err) => {
                        combined.skipped.push(err.message);
                    }
                }
            }
            if combined.accounts.is_empty() {
                let detail = combined.skipped.first().cloned().unwrap_or_default();
                return Err(AppError::invalid(format!("Claude 凭证导入失败：{detail}")));
            }
            return Ok(combined);
        }
    }

    let (resolved_node_id, proxy_url) = if wants_proxy {
        super::accounts::resolve_login_proxy(&state, raw_proxy_node.clone(), "导入 Claude 凭证")?
    } else {
        (None, None)
    };
    let report = state
        .claude
        .import_text_with_proxy(&text, note.as_deref(), proxy_url.as_deref())
        .await?;
    let node_for_isolation =
        if raw_proxy_node.as_deref() == Some("__auto__") && report.accounts.len() > 1 {
            Some("__auto__")
        } else {
            resolved_node_id.as_deref()
        };
    for a in &report.accounts {
        if should_isolate {
            let _ = state.gateway.apply_account_isolation(
                "claude",
                a.id.as_str(),
                &a.label,
                node_for_isolation,
                auto_pin,
            );
        }
        activity::info(&state.db, "claude", Some(&a.label), "已添加 Claude 账号");
    }
    Ok(report)
}

#[tauri::command(async)]
pub fn claude_probe_local(state: State<'_, AppState>) -> Result<ClientProbe> {
    Ok(state.claude.probe_local())
}

#[tauri::command(async)]
pub async fn claude_import_local(
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ImportReport> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let (resolved_node_id, proxy_url) = if wants_proxy {
        super::accounts::resolve_login_proxy(
            &state,
            raw_proxy_node.clone(),
            "从本机导入 Claude 账号",
        )?
    } else {
        (None, None)
    };
    let report = state
        .claude
        .import_local_with_proxy(note.as_deref(), proxy_url.as_deref())
        .await?;
    let node_for_isolation =
        if raw_proxy_node.as_deref() == Some("__auto__") && report.accounts.len() > 1 {
            Some("__auto__")
        } else {
            resolved_node_id.as_deref().or(raw_proxy_node.as_deref())
        };
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);
    for a in &report.accounts {
        if should_isolate {
            let _ = state.gateway.apply_account_isolation(
                "claude",
                a.id.as_str(),
                &a.label,
                node_for_isolation,
                auto_pin,
            );
        }
        activity::info(
            &state.db,
            "claude",
            Some(&a.label),
            "已从本机 Claude Code 导入账号",
        );
    }
    Ok(report)
}

#[tauri::command(async)]
pub async fn claude_refresh_quota(state: State<'_, AppState>, id: String) -> Result<ClaudeAccount> {
    state
        .claude
        .refresh_quota(&ClaudeAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn claude_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let id = ClaudeAccountId::from_raw(id);
    let label = state
        .claude
        .list()?
        .into_iter()
        .find(|a| a.id == id)
        .map(|a| a.label);
    state.claude.remove(&id)?;
    state
        .gateway
        .forget_account("claude", id.as_str(), label.as_deref().unwrap_or(""));
    activity::info(&state.db, "claude", label.as_deref(), "已删除 Claude 账号");
    Ok(())
}

#[tauri::command(async)]
pub fn claude_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<ClaudeAccount> {
    let account = state
        .claude
        .set_enabled(&ClaudeAccountId::from_raw(id), enabled)?;
    if !enabled {
        state.gateway.platform_forget("claude", &account.label);
    }
    Ok(account)
}

#[tauri::command(async)]
pub fn claude_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<ClaudeAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    state
        .claude
        .set_note(&ClaudeAccountId::from_raw(id), note.as_deref())
}
