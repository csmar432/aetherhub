//! Grok Bot 客户端注入与登录桥命令。
//!
//! Cursor 账号统一由 `aetherhub-accounts` 托管；这里只负责本机 Grok Bot 桌面端
//! （`Grok Bot.app` / `Grok Bot.exe`）的装态探测、识别当前登录号、将库中 Cursor 账号
//! 直接注入登录到 Grok Bot 客户端，以及把 Grok Bot 当前登录号反向收进账号库。

use crate::commands::switcher::run_blocking;
use crate::state::AppState;
use aetherhub_accounts::{Account, NewAccount};
use aetherhub_core::{AccountId, AppError, ErrorCode, Result};
use aetherhub_grokbot::{app, install_active_login, ClientLogin, GrokBotIdentity, GrokBotStatus};
use aetherhub_store::activity;
use serde::Serialize;
use tauri::State;

/// 界面用的客户端切号结果（不含 token）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSwitched {
    pub email: String,
    pub slot: String,
}

/// 只读、不碰钥匙串：检测本机 Grok Bot 是否已安装、是否在运行、当前登录槽位。
#[tauri::command(async)]
pub fn grokbot_status(state: State<'_, AppState>) -> Result<GrokBotStatus> {
    Ok(state.grokbot.status())
}

/// 打开（或前置）本机 Grok Bot 客户端。
#[tauri::command(async)]
pub fn grokbot_launch(state: State<'_, AppState>) -> Result<()> {
    activity::info(&state.db, "grokbot", None, "打开 Grok Bot 客户端");
    state.grokbot.launch()
}

/// 读取本机 Grok Bot 当前登着哪个账号（解钥匙串 / DPAPI，首次可能弹系统授权）。
#[tauri::command]
pub async fn grokbot_identify(state: State<'_, AppState>) -> Result<GrokBotIdentity> {
    let gb = state.grokbot.clone();
    run_blocking(move || gb.identify()).await
}

/// 把本机 Grok Bot 当前登着的账号收进 Cursor 账号库（已存在则补全 refresh_token）。
#[tauri::command]
pub async fn grokbot_import_active_account(state: State<'_, AppState>) -> Result<Account> {
    let gb = state.grokbot.clone();
    let exported = run_blocking(move || gb.export_active_account()).await?;
    let account = state.accounts.repo.upsert(NewAccount {
        email: exported.email,
        refresh_token: Some(exported.refresh_token),
        note: Some("来自 Grok Bot 客户端".into()),
        ..NewAccount::default()
    })?;
    activity::info(
        &state.db,
        "accounts",
        Some(&account.email),
        "从 Grok Bot 客户端导入账号",
    );
    Ok(account)
}

/// 把账号库里这个 Cursor 号直接注入写入本机 Grok Bot 客户端并重启登录。
///
/// 要求与切进 Cursor IDE 相同：拥有 `refresh_token`，或一把尚未过期的桌面 `type=session`。
/// `type=web` 网站会话一续期会被踢下线，因此提前拦下并提示先转桌面会话或授权。
#[tauri::command]
pub async fn grokbot_switch_client(
    state: State<'_, AppState>,
    id: AccountId,
) -> Result<ClientSwitched> {
    let account = state.accounts.repo.get(&id)?;
    if !account.can_write_cursor_login() {
        let err = AppError::new(
            ErrorCode::ProfileIncomplete,
            format!("{} 不能登录到 Grok Bot 客户端。", account.email),
        );
        return Err(if account.web_session_only() {
            err.with_hint(
                "这是网站会话（type=web），Grok Bot 一续期就会被踢下线。请先在 Cursor 切号里转为桌面会话，或重新授权拿到 refresh_token。",
            )
        } else {
            err.with_hint("需要 refresh_token，或一把还没过期的桌面 session（type=session）。")
        });
    }
    let session = state.accounts.session(&id).await?;
    let access = session.access_token.expose().to_string();
    let refresh = session
        .refresh_token
        .as_ref()
        .map(|t| t.expose().to_string())
        .unwrap_or_else(|| access.clone());
    let email = account.email.clone();
    let gb = state.grokbot.clone();
    let slot = run_blocking(move || {
        app::quit_if_running()?;
        let slot = install_active_login(&ClientLogin {
            access_token: access,
            refresh_token: refresh,
            email,
        })?;
        gb.forget_secrets();
        app::launch()?;
        Ok(slot)
    })
    .await?;
    activity::info(
        &state.db,
        "grokbot",
        Some(&account.email),
        "已注入并切换 Grok Bot 客户端登录",
    );
    Ok(ClientSwitched {
        email: account.email,
        slot,
    })
}

/// 清空内存中缓存的 Grok Bot 钥匙串解秘态（客户端手动换号或重装后使用）。
#[tauri::command(async)]
pub fn grokbot_forget(state: State<'_, AppState>) -> Result<()> {
    state.grokbot.forget_secrets();
    Ok(())
}
