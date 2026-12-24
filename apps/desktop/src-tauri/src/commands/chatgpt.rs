//! ChatGPT 订阅号命令：授权登录、导入、启停、额度。
//!
//! 这些号只有一个用途——给本地网关出 Codex 流量——所以命令都挂在网关页的「ChatGPT 账号」
//! 卡片上。状态整份返回（账号列表 / `GatewayStatus`），前端不用自己拼。**凭证从不经过 IPC。**

use crate::commands::events;
use crate::state::AppState;
use aetherhub_chatgpt::{
    ChatGptAccount, ChatGptBilling, ChatGptService, CodexDeviceIds, CodexPaths, CodexSwitchOptions,
    CodexSwitchOutcome, CodexSwitchStatus, CodexUsage, ImportOutcome, LocalTraffic, LoginHandle,
    LoginState, ManifestModel,
};
use aetherhub_core::{AppError, ChatGptAccountId, ErrorCode, Result};
use aetherhub_store::activity;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

#[tauri::command(async)]
pub fn chatgpt_list(state: State<'_, AppState>) -> Result<Vec<ChatGptAccount>> {
    let mut list = state.chatgpt.list()?;
    attach_local_traffic(&state, &mut list);
    Ok(list)
}

/// 账本按邮箱记。对不上（还没走过网关、或导入时没邮箱）就空着，别编 0。
fn attach_local_traffic(state: &AppState, list: &mut [ChatGptAccount]) {
    let Ok(rows) = state.gateway.platform_account_totals("chatgpt", 90) else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    let by_name: std::collections::HashMap<String, _> =
        rows.into_iter().map(|r| (r.name.clone(), r)).collect();
    for account in list {
        let key = account.label().to_ascii_lowercase();
        if let Some(row) = by_name.get(&key) {
            account.traffic = Some(LocalTraffic {
                requests: row.calls,
                tokens: row.tokens,
                errors: row.errors,
                days: 90,
            });
        }
    }
}

/// 上次从上游拉到的模型目录（按当时那个号的套餐筛过）。空 = 还没拉过，网关用静态清单。
#[tauri::command(async)]
pub fn chatgpt_models(state: State<'_, AppState>) -> Vec<ManifestModel> {
    state.chatgpt.models()
}

/// 现在拉一次目录。新模型上线、换了套餐时点它；加号和开网关时也会自动拉一次。
#[tauri::command]
pub async fn chatgpt_refresh_models(state: State<'_, AppState>) -> Result<Vec<ManifestModel>> {
    let models = state.chatgpt.refresh_models_any().await?;
    activity::info(
        &state.db,
        "chatgpt",
        None,
        format!("拉到 Codex 模型目录：{} 个", models.len()),
    );
    Ok(models)
}

/// 号刚进来：顺手用它拉一次目录，失败只记日志——目录是锦上添花，不是进池的条件。
fn refresh_models_soon(chatgpt: Arc<ChatGptService>, id: ChatGptAccountId) {
    tauri::async_runtime::spawn(async move {
        if let Err(err) = chatgpt.refresh_models(&id).await {
            tracing::info!(%err, "刚加的号拉模型目录失败，沿用现有清单");
        }
    });
}

/// 发起授权：拼好授权链接、在本机 1455 上把回调监听绑起来、用系统浏览器打开。
///
/// 用**默认**浏览器而不是隐私窗口（Cursor 授权那边是隐私窗口）：用户平时登着 ChatGPT 的
/// 就是默认配置文件，隐私窗口只会逼他再登一遍。监听绑成功时后台等回调、完成后经
/// `chatgpt://login` 事件通知；绑不成功（多半是 `codex login` 正在跑）前端退回「贴回调地址」。
#[tauri::command]
pub async fn chatgpt_login_start(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    open_browser: Option<bool>,
) -> Result<LoginHandle> {
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 ChatGPT 授权")?;
    let handle = state
        .chatgpt
        .start_login_with_proxy(note, proxy_url)
        .await?;
    if open_browser.unwrap_or(true) {
        open_default_browser(&app, &handle.authorize_url)?;
    }
    activity::info(&state.db, "chatgpt", None, "发起 ChatGPT 授权");

    if handle.callback_listening {
        let chatgpt = state.chatgpt.clone();
        let gateway = state.gateway.clone();
        let db = state.db.clone();
        let emitter = app.clone();
        let session_id = handle.session_id.clone();
        tauri::async_runtime::spawn(async move {
            let result = chatgpt
                .wait_login(&session_id, &|st: LoginState| {
                    let _ = emitter.emit(events::CHATGPT_LOGIN, st);
                })
                .await;
            match result {
                Ok(up) => {
                    if resolved_node_id.is_some() {
                        let _ = gateway.apply_account_isolation(
                            "chatgpt",
                            up.account.id.as_str(),
                            &up.account.label(),
                            resolved_node_id.as_deref(),
                            true,
                        );
                    }
                    activity::info(
                        &db,
                        "chatgpt",
                        Some(&up.account.label()),
                        if up.created {
                            "已通过授权添加 ChatGPT 账号"
                        } else {
                            "已重新授权 ChatGPT 账号"
                        },
                    );
                    refresh_models_soon(chatgpt.clone(), up.account.id.clone());
                }
                Err(err) if err.code != ErrorCode::Cancelled => activity::warn(
                    &db,
                    "chatgpt",
                    None,
                    format!("ChatGPT 授权未完成：{}", err.message),
                ),
                Err(_) => {}
            }
        });
    }
    Ok(handle)
}

/// 手贴路径：用户把浏览器地址栏的回调地址贴回来。
#[tauri::command]
pub async fn chatgpt_login_complete(
    state: State<'_, AppState>,
    session_id: String,
    callback: String,
    proxy_node_id: Option<String>,
) -> Result<ChatGptAccount> {
    let (resolved_node_id, proxy_url) = if proxy_node_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "完成 ChatGPT 授权")?
    } else {
        (None, None)
    };
    let up = state
        .chatgpt
        .complete_login_with_proxy(&session_id, &callback, proxy_url.as_deref())
        .await?;
    if resolved_node_id.is_some() {
        let _ = state.gateway.apply_account_isolation(
            "chatgpt",
            up.account.id.as_str(),
            &up.account.label(),
            resolved_node_id.as_deref(),
            true,
        );
    }
    activity::info(
        &state.db,
        "chatgpt",
        Some(&up.account.label()),
        if up.created {
            "已通过授权添加 ChatGPT 账号"
        } else {
            "已重新授权 ChatGPT 账号"
        },
    );
    refresh_models_soon(state.chatgpt.clone(), up.account.id.clone());
    Ok(up.account)
}

#[tauri::command(async)]
pub fn chatgpt_login_cancel(state: State<'_, AppState>, session_id: String) -> Result<()> {
    state.chatgpt.cancel_login(&session_id);
    Ok(())
}

/// 将多条目批量文本（JSON 数组、容器对象 `{accounts|items|contents|data:[...]}`、NDJSON 或多行文本）
/// 拆分为独立条目字符串，便于 `"__auto__"` 逐条分配不同代理节点并立即绑定。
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

/// 从本机 Codex CLI 的登录态导入（`$CODEX_HOME/auth.json`，默认 `~/.codex/auth.json`）。
#[tauri::command]
pub async fn chatgpt_import_codex_cli(
    state: State<'_, AppState>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ChatGptAccount> {
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let (resolved_node_id, proxy_url) = if wants_proxy {
        super::accounts::resolve_login_proxy(&state, raw_proxy_node.clone(), "导入 Codex CLI 账号")?
    } else {
        (None, None)
    };
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| state.home_dir.join(".codex"));
    let up = state
        .chatgpt
        .import_codex_cli_with_proxy(&home, proxy_url.as_deref())
        .await?;
    if resolved_node_id.is_some() || wants_proxy || auto_pin_machine_id == Some(true) {
        let _ = state.gateway.apply_account_isolation(
            "chatgpt",
            up.account.id.as_str(),
            &up.account.label(),
            resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
            auto_pin_machine_id.unwrap_or(true),
        );
    }
    activity::info(
        &state.db,
        "chatgpt",
        Some(&up.account.label()),
        "从本机 Codex CLI 导入了 ChatGPT 账号",
    );
    refresh_models_soon(state.chatgpt.clone(), up.account.id.clone());
    Ok(up.account)
}

/// 导入一段文本：`auth.json`、sub2api 的 Codex session JSON（数组 / 多行）、
/// `access----refresh`，或单独一个 refresh token。可以一次贴多个。只有 refresh
/// token 的条目会先刷一次，所以可能联网。明文只进 Rust，不落日志。
#[tauri::command]
pub async fn chatgpt_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ImportOutcome> {
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    let out = if raw_proxy_node.as_deref() == Some("__auto__") {
        if let Some(items) = split_multi_items(&text) {
            let mut combined = ImportOutcome::default();
            for item in &items {
                // 逐条解析 `"__auto__"` 代理并在入库后立即绑定，确保批量粘贴均匀分散到不同出口节点。
                let (resolved_node_id, proxy_url) = super::accounts::resolve_login_proxy(
                    &state,
                    raw_proxy_node.clone(),
                    "导入 ChatGPT 凭证",
                )?;
                match state
                    .chatgpt
                    .import_text_with_proxy(item, note.as_deref(), proxy_url.as_deref())
                    .await
                {
                    Ok(up) => {
                        if up.created {
                            combined.created += 1;
                        } else {
                            combined.updated += 1;
                        }
                        if should_isolate || resolved_node_id.is_some() {
                            let _ = state.gateway.apply_account_isolation(
                                "chatgpt",
                                up.account.id.as_str(),
                                &up.account.label(),
                                resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
                                auto_pin,
                            );
                        }
                    }
                    Err(err) => {
                        combined.failed += 1;
                        combined.errors.push(err.message);
                    }
                }
            }
            if combined.accepted() == 0 {
                let detail = combined
                    .errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "没有可用的凭证。".into());
                return Err(AppError::invalid(format!("一个都没导进去。{detail}")).with_hint(
                    "检查是不是 OAuth 的 auth.json / refresh token；Agent Identity 和 session cookie 进不来。",
                ));
            }
            combined
        } else {
            let (resolved_node_id, proxy_url) = super::accounts::resolve_login_proxy(
                &state,
                raw_proxy_node.clone(),
                "导入 ChatGPT 凭证",
            )?;
            let before: std::collections::HashMap<String, String> = state
                .chatgpt
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.as_str().to_string(), a.updated_at))
                .collect();
            let out = state
                .chatgpt
                .import_dump_with_proxy(&text, note.as_deref(), proxy_url.as_deref())
                .await?;
            if should_isolate && out.accepted() > 0 {
                let node_for_isolation = if out.accepted() > 1 {
                    Some("__auto__")
                } else {
                    resolved_node_id.as_deref()
                };
                if let Ok(after) = state.chatgpt.list() {
                    for acct in after {
                        let id_str = acct.id.as_str();
                        let is_touched = match before.get(id_str) {
                            None => true,
                            Some(prev_updated) => prev_updated != &acct.updated_at,
                        };
                        if is_touched {
                            let _ = state.gateway.apply_account_isolation(
                                "chatgpt",
                                id_str,
                                &acct.label(),
                                node_for_isolation,
                                auto_pin,
                            );
                        }
                    }
                }
            }
            out
        }
    } else {
        let (resolved_node_id, proxy_url) = if wants_proxy {
            super::accounts::resolve_login_proxy(
                &state,
                raw_proxy_node.clone(),
                "导入 ChatGPT 凭证",
            )?
        } else {
            (None, None)
        };
        let before: std::collections::HashMap<String, String> = if should_isolate {
            state
                .chatgpt
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.as_str().to_string(), a.updated_at))
                .collect()
        } else {
            std::collections::HashMap::new()
        };
        let out = state
            .chatgpt
            .import_dump_with_proxy(&text, note.as_deref(), proxy_url.as_deref())
            .await?;
        if should_isolate && out.accepted() > 0 {
            if let Ok(after) = state.chatgpt.list() {
                for acct in after {
                    let id_str = acct.id.as_str();
                    let is_touched = match before.get(id_str) {
                        None => true,
                        Some(prev_updated) => prev_updated != &acct.updated_at,
                    };
                    if is_touched {
                        let _ = state.gateway.apply_account_isolation(
                            "chatgpt",
                            id_str,
                            &acct.label(),
                            resolved_node_id.as_deref(),
                            auto_pin,
                        );
                    }
                }
            }
        }
        out
    };
    activity::info(
        &state.db,
        "chatgpt",
        None,
        format!(
            "导入 ChatGPT 账号：新建 {}，更新 {}{}",
            out.created,
            out.updated,
            if out.failed > 0 {
                format!("，{} 个没进去", out.failed)
            } else {
                String::new()
            }
        ),
    );
    if out.accepted() > 0 {
        let chatgpt = state.chatgpt.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(err) = chatgpt.refresh_models_any().await {
                tracing::info!(%err, "导入后拉模型目录失败，沿用现有清单");
            }
        });
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn chatgpt_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let id = ChatGptAccountId::from_raw(id);
    let label = state.chatgpt.get(&id)?.label();
    state.chatgpt.remove(&id)?;
    // 从每条 ChatGPT 通道里拿掉它，接力状态一起忘。
    state.gateway.forget_account("chatgpt", id.as_str(), &label);
    activity::info(&state.db, "chatgpt", Some(&label), "已删除 ChatGPT 账号");
    Ok(())
}

/// 开 / 关这个号进网关接力队。关掉的号立刻不再是当前号。
#[tauri::command(async)]
pub fn chatgpt_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<ChatGptAccount> {
    let id = ChatGptAccountId::from_raw(id);
    let account = state.chatgpt.set_enabled(&id, enabled)?;
    if !enabled {
        state.gateway.platform_forget("chatgpt", &account.label());
    }
    activity::info(
        &state.db,
        "chatgpt",
        Some(&account.label()),
        if enabled {
            "ChatGPT 账号已启用"
        } else {
            "ChatGPT 账号已暂停"
        },
    );
    Ok(account)
}

#[tauri::command(async)]
pub fn chatgpt_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<ChatGptAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    state
        .chatgpt
        .set_note(&ChatGptAccountId::from_raw(id), note.as_deref())
}

/// 主动问一次额度（`/wham/usage`）。平时不用点：每次经网关的请求都会把额度头写回来。
/// 用量到手后会顺带读一次订阅账单；账单失败不影响额度快照。
#[tauri::command]
pub async fn chatgpt_refresh_usage(state: State<'_, AppState>, id: String) -> Result<CodexUsage> {
    state
        .chatgpt
        .refresh_usage(&ChatGptAccountId::from_raw(id))
        .await
}

/// 主动问一次订阅（`accounts/check`，必要时再问 `subscriptions`）。
/// 没有标价和发票——Codex OAuth 打不开 ChatGPT 的 Stripe 门户。
#[tauri::command]
pub async fn chatgpt_refresh_billing(
    state: State<'_, AppState>,
    id: String,
) -> Result<ChatGptBilling> {
    state
        .chatgpt
        .refresh_billing(&ChatGptAccountId::from_raw(id))
        .await
}

fn codex_paths(state: &AppState) -> Result<CodexPaths> {
    CodexPaths::detect(state.client_backups_dir.join("codex-switch"))
}

/// 读取本机 Codex CLI / Desktop 当前激活账号与固定机器码状态。
#[tauri::command(async)]
pub fn chatgpt_codex_status(state: State<'_, AppState>) -> Result<CodexSwitchStatus> {
    let paths = codex_paths(&state)?;
    state.chatgpt.codex_switch_status(&paths)
}

/// 查询某个 ChatGPT 账号当前绑定的固定机器码三元组。
#[tauri::command(async)]
pub fn chatgpt_codex_device_ids(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<CodexDeviceIds>> {
    state
        .chatgpt
        .codex_device_ids(&ChatGptAccountId::from_raw(id))
}

/// 完备且谨慎地将本机 Codex CLI / Desktop 切换到指定 ChatGPT 账号（自动刷新 Token + 固定机器码 + 原子备份）。
#[tauri::command]
pub async fn chatgpt_codex_switch(
    state: State<'_, AppState>,
    id: String,
    options: Option<CodexSwitchOptions>,
) -> Result<CodexSwitchOutcome> {
    let paths = codex_paths(&state)?;
    let out = state
        .chatgpt
        .switch_codex_account(
            &ChatGptAccountId::from_raw(id),
            &paths,
            options.unwrap_or_default(),
        )
        .await?;
    activity::info(
        &state.db,
        "chatgpt",
        out.email.as_deref(),
        format!(
            "已切换本机 Codex 账号（机器码 {}…{}）",
            &out.device_ids.installation_id[..8.min(out.device_ids.installation_id.len())],
            if out.refreshed_token {
                "，已刷新 Token"
            } else {
                ""
            }
        ),
    );
    Ok(out)
}

/// 一键还原首次切号前的原始 Codex `auth.json` 与出厂机器码。
#[tauri::command]
pub async fn chatgpt_codex_restore(state: State<'_, AppState>) -> Result<CodexSwitchStatus> {
    let paths = codex_paths(&state)?;
    let st = state.chatgpt.restore_codex_original(&paths).await?;
    activity::info(
        &state.db,
        "chatgpt",
        None,
        "已还原切号前的原始 Codex 登录态与机器码",
    );
    Ok(st)
}

fn open_default_browser(app: &AppHandle, url: &str) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_url(url, None::<&str>).map_err(|err| {
        AppError::internal(format!("打不开系统浏览器：{err}"))
            .with_hint("手动复制授权链接到浏览器里打开也可以。")
    })
}
