//! Google 反重力 (Antigravity) 账号管理与 IPC 命令。
//!
//! 遵循 AetherHub 架构：
//! - 秘密永不通过 IPC 暴露；
//! - 授权采用 Google OAuth 2.0 PKCE 流程（监听 51121 端口或支持手动粘贴回跳）；
//! - 支持本机 CLI 探测与导入；
//! - 支持单个账号的状态启停、备注设置与删除。

use crate::commands::events;
use crate::state::AppState;
use aetherhub_antigravity::{
    AntigravityAccount, AntigravityActiveInfo, AntigravitySwitchOutcome, ClientProbe, LoginStart,
    LoginState,
};
use aetherhub_core::{ErrorCode, Result};
use aetherhub_store::activity;
use tauri::{AppHandle, Emitter, State};

#[tauri::command(async)]
pub fn antigravity_list(state: State<'_, AppState>) -> Result<Vec<AntigravityAccount>> {
    state.antigravity.list()
}

#[tauri::command]
pub async fn antigravity_login_start(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
) -> Result<LoginStart> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Antigravity 授权")?;
    let started = state
        .antigravity
        .start_login_with_proxy(note, proxy_url)
        .await?;
    activity::info(
        &state.db,
        "antigravity",
        None,
        "发起 Google Antigravity 授权",
    );
    if started.callback_listening {
        let antigravity = state.antigravity.clone();
        let gateway = state.gateway.clone();
        let db = state.db.clone();
        let emitter = app.clone();
        let session_id = started.login_id.clone();
        tauri::async_runtime::spawn(async move {
            let result = antigravity
                .wait_login(&session_id, &|st: LoginState| {
                    let _ = emitter.emit(events::ANTIGRAVITY_LOGIN, st);
                })
                .await;
            match result {
                Ok(account) => {
                    if resolved_node_id.is_some() {
                        let _ = gateway.apply_account_isolation(
                            "antigravity",
                            account.id.as_str(),
                            &account.label,
                            resolved_node_id.as_deref(),
                            true,
                        );
                    }
                    activity::info(
                        &db,
                        "antigravity",
                        Some(&account.label),
                        "已通过授权添加 Google Antigravity 账号",
                    );
                }
                Err(err) if err.code != ErrorCode::Cancelled => activity::warn(
                    &db,
                    "antigravity",
                    None,
                    format!("Google Antigravity 授权未完成：{}", err.message),
                ),
                Err(_) => {}
            }
        });
    }
    Ok(started)
}

#[tauri::command(async)]
pub fn antigravity_login_cancel(state: State<'_, AppState>) -> Result<()> {
    state.antigravity.cancel_login();
    Ok(())
}

#[tauri::command(async)]
pub async fn antigravity_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<AntigravityAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    let accounts = state
        .antigravity
        .import_text_batch_with_proxy(
            &text,
            note,
            || {
                if wants_proxy {
                    super::accounts::resolve_login_proxy(
                        &state,
                        raw_proxy_node.clone(),
                        "导入 Antigravity 凭证",
                    )
                } else {
                    Ok((None, None))
                }
            },
            |account, resolved_node_id| {
                if should_isolate || resolved_node_id.is_some() {
                    let _ = state.gateway.apply_account_isolation(
                        "antigravity",
                        account.id.as_str(),
                        &account.label,
                        resolved_node_id.or(raw_proxy_node.as_deref()),
                        auto_pin,
                    );
                }
                activity::info(
                    &state.db,
                    "antigravity",
                    Some(&account.label),
                    "已添加 Google Antigravity 账号",
                );
            },
        )
        .await?;

    accounts.into_iter().last().ok_or_else(|| {
        aetherhub_core::AppError::new(
            ErrorCode::InvalidInput,
            "未导入到任何 Google Antigravity 账号",
        )
    })
}

#[tauri::command(async)]
pub async fn antigravity_probe_local(state: State<'_, AppState>) -> Result<ClientProbe> {
    state.antigravity.probe_local().await
}

#[tauri::command(async)]
pub async fn antigravity_import_local(
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<AntigravityAccount> {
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
            "从本机导入 Antigravity 账号",
        )?
    } else {
        (None, None)
    };
    let account = state
        .antigravity
        .import_local_with_proxy(note, proxy_url.as_deref())
        .await?;
    if resolved_node_id.is_some() || wants_proxy || auto_pin_machine_id == Some(true) {
        let _ = state.gateway.apply_account_isolation(
            "antigravity",
            account.id.as_str(),
            &account.label,
            resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
            auto_pin_machine_id.unwrap_or(true),
        );
    }
    activity::info(
        &state.db,
        "antigravity",
        Some(&account.label),
        "已从本机导入 Google Antigravity 账号",
    );
    Ok(account)
}

#[tauri::command(async)]
pub fn antigravity_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let label = state
        .antigravity
        .list()?
        .into_iter()
        .find(|a| a.id.as_str() == id)
        .map(|a| a.label);
    state.antigravity.remove(&id)?;
    state
        .gateway
        .forget_account("antigravity", &id, label.as_deref().unwrap_or(""));
    activity::info(
        &state.db,
        "antigravity",
        label.as_deref(),
        "已删除 Google Antigravity 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn antigravity_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<AntigravityAccount> {
    let account = state.antigravity.set_enabled(&id, enabled)?;
    if !enabled {
        state
            .gateway
            .platform_forget("antigravity", &account.label());
    }
    Ok(account)
}

#[tauri::command(async)]
pub fn antigravity_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<AntigravityAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    state.antigravity.set_note(&id, note)
}

#[tauri::command(async)]
pub async fn antigravity_refresh_quota(
    state: State<'_, AppState>,
    id: String,
) -> Result<AntigravityAccount> {
    let account = state.antigravity.refresh_quota(&id).await?;
    activity::info(
        &state.db,
        "antigravity",
        Some(&account.label),
        "已刷新 Google Antigravity 账号状态与配额",
    );
    Ok(account)
}

#[tauri::command(async)]
pub fn antigravity_active_client(
    state: State<'_, AppState>,
) -> Result<Option<AntigravityActiveInfo>> {
    state.antigravity.active_client()
}

#[tauri::command(async)]
pub async fn antigravity_switch_to_client(
    state: State<'_, AppState>,
    id: String,
) -> Result<AntigravitySwitchOutcome> {
    let outcome = state.antigravity.switch_to_client(&id).await?;
    activity::info(
        &state.db,
        "antigravity",
        Some(&outcome.label),
        format!(
            "已切换反重力客户端登录：{}（{}）",
            outcome.label, outcome.message
        ),
    );
    Ok(outcome)
}
