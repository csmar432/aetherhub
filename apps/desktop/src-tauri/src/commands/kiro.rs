//! Kiro 订阅号命令。凭证从不经过 IPC。

use crate::commands::events;
use crate::state::AppState;
use aetherhub_core::{AppError, ErrorCode, KiroAccountId, Result};
use aetherhub_kiro::{KiroAccount, LoginHandle, LoginState, SocialLoginStart};
use aetherhub_store::activity;
use tauri::{AppHandle, Emitter, State};

#[tauri::command]
pub async fn kiro_social_start(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: Option<String>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    open_browser: Option<bool>,
) -> Result<SocialLoginStart> {
    let prov = provider.unwrap_or_else(|| "Google".to_string());
    let (_resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Kiro 社交授权")?;
    let handle = state
        .kiro
        .start_social_login_with_proxy(&prov, note, proxy_url)?;
    if open_browser.unwrap_or(true) {
        open_default_browser(&app, &handle.authorize_url)?;
    }
    activity::info(
        &state.db,
        "kiro",
        None,
        format!("发起 Kiro {} 授权登录", handle.provider),
    );
    Ok(handle)
}

#[tauri::command]
pub async fn kiro_social_complete(
    state: State<'_, AppState>,
    session_id: String,
    callback: String,
    proxy_node_id: Option<String>,
) -> Result<KiroAccount> {
    let (resolved_node_id, proxy_url) = if proxy_node_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "完成 Kiro 社交授权")?
    } else {
        (None, None)
    };
    let up = state
        .kiro
        .complete_social_login_with_proxy(&session_id, &callback, proxy_url.as_deref())
        .await?;
    if resolved_node_id.is_some() {
        let _ = state.gateway.apply_account_isolation(
            "kiro",
            up.account.id.as_str(),
            &up.account.label(),
            resolved_node_id.as_deref(),
            true,
        );
    }
    activity::info(
        &state.db,
        "kiro",
        Some(&up.account.label()),
        if up.created {
            "已通过社交登录添加 Kiro 账号"
        } else {
            "已重新授权 Kiro 账号"
        },
    );
    Ok(up.account)
}

#[tauri::command(async)]
pub fn kiro_social_cancel(state: State<'_, AppState>, session_id: String) -> Result<()> {
    state.kiro.cancel_social_login(&session_id);
    Ok(())
}

#[tauri::command(async)]
pub fn kiro_list(state: State<'_, AppState>) -> Result<Vec<KiroAccount>> {
    state.kiro.list()
}

#[tauri::command]
pub async fn kiro_login_start(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    open_browser: Option<bool>,
) -> Result<LoginHandle> {
    let (resolved_node_id, proxy_url) =
        super::accounts::resolve_login_proxy(&state, proxy_node_id, "发起 Kiro 授权")?;
    let handle = state.kiro.start_login_with_proxy(note, proxy_url).await?;
    if open_browser.unwrap_or(true) {
        open_default_browser(&app, &handle.authorize_url)?;
    }
    activity::info(&state.db, "kiro", None, "发起 Kiro 授权");
    let kiro = state.kiro.clone();
    let gateway = state.gateway.clone();
    let db = state.db.clone();
    let emitter = app.clone();
    let session_id = handle.session_id.clone();
    tauri::async_runtime::spawn(async move {
        let result = kiro
            .wait_login(&session_id, &|st: LoginState| {
                let _ = emitter.emit(events::KIRO_LOGIN, st);
            })
            .await;
        match result {
            Ok(up) => {
                if resolved_node_id.is_some() {
                    let _ = gateway.apply_account_isolation(
                        "kiro",
                        up.account.id.as_str(),
                        &up.account.label(),
                        resolved_node_id.as_deref(),
                        true,
                    );
                }
                activity::info(
                    &db,
                    "kiro",
                    Some(&up.account.label()),
                    if up.created {
                        "已通过授权添加 Kiro 账号"
                    } else {
                        "已重新授权 Kiro 账号"
                    },
                );
            }
            Err(err) if err.code != ErrorCode::Cancelled => {
                activity::warn(
                    &db,
                    "kiro",
                    None,
                    format!("Kiro 授权未完成：{}", err.message),
                );
            }
            Err(_) => {}
        }
    });
    Ok(handle)
}

#[tauri::command(async)]
pub fn kiro_login_cancel(state: State<'_, AppState>, session_id: String) -> Result<()> {
    state.kiro.cancel_login(&session_id);
    Ok(())
}

#[tauri::command]
pub async fn kiro_import_cli(
    state: State<'_, AppState>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<KiroAccount> {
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
            "从本机导入 Kiro 账号",
        )?
    } else {
        (None, None)
    };
    let path = state
        .home_dir
        .join(".aws")
        .join("sso")
        .join("cache")
        .join("kiro-auth-token.json");
    let up = state
        .kiro
        .import_kiro_cli_with_proxy(&path, proxy_url.as_deref())
        .await?;
    if resolved_node_id.is_some() || wants_proxy || auto_pin_machine_id == Some(true) {
        let _ = state.gateway.apply_account_isolation(
            "kiro",
            up.account.id.as_str(),
            &up.account.label(),
            resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
            auto_pin_machine_id.unwrap_or(true),
        );
    }
    activity::info(
        &state.db,
        "kiro",
        Some(&up.account.label()),
        "从本机 Kiro 导入了账号",
    );
    Ok(up.account)
}

#[tauri::command]
pub async fn kiro_import_text(
    state: State<'_, AppState>,
    text: String,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<KiroAccount> {
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let (resolved_node_id, proxy_url) = if wants_proxy {
        super::accounts::resolve_login_proxy(&state, raw_proxy_node.clone(), "导入 Kiro 凭证")?
    } else {
        (None, None)
    };
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    let trimmed = text.trim();
    if proxy_url.is_some() && (trimmed.starts_with("kiro://") || trimmed.contains("code=")) {
        if let Ok(up) = state
            .kiro
            .complete_social_login_with_proxy("", trimmed, proxy_url.as_deref())
            .await
        {
            if should_isolate {
                let _ = state.gateway.apply_account_isolation(
                    "kiro",
                    up.account.id.as_str(),
                    &up.account.label(),
                    resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
                    auto_pin,
                );
            }
            activity::info(
                &state.db,
                "kiro",
                Some(&up.account.label()),
                "已导入 Kiro 账号",
            );
            return Ok(up.account);
        }
    }

    let before: std::collections::HashMap<String, String> = if should_isolate {
        state
            .kiro
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.as_str().to_string(), a.updated_at))
            .collect()
    } else {
        std::collections::HashMap::new()
    };

    let report = state
        .kiro
        .import_dump_with_proxy(&text, note.as_deref(), proxy_url.as_deref())
        .await?;
    let node_for_isolation = if raw_proxy_node.as_deref() == Some("__auto__") && report.accepted > 1
    {
        Some("__auto__")
    } else {
        resolved_node_id.as_deref()
    };
    if should_isolate {
        let mut isolated_report_acct = false;
        if let Ok(after) = state.kiro.list() {
            for acct in after {
                let id_str = acct.id.as_str();
                let is_touched = match before.get(id_str) {
                    None => true,
                    Some(prev_updated) => prev_updated != &acct.updated_at,
                };
                if is_touched {
                    if id_str == report.account.id.as_str() {
                        isolated_report_acct = true;
                    }
                    let _ = state.gateway.apply_account_isolation(
                        "kiro",
                        id_str,
                        &acct.label(),
                        node_for_isolation,
                        auto_pin,
                    );
                }
            }
        }
        if !isolated_report_acct {
            let _ = state.gateway.apply_account_isolation(
                "kiro",
                report.account.id.as_str(),
                &report.account.label(),
                node_for_isolation,
                auto_pin,
            );
        }
    }
    let message = match (report.accepted, report.failed) {
        (n, 0) if n > 1 => format!("已导入 {n} 个 Kiro 账号"),
        (n, f) if n > 1 => format!("已导入 {n} 个 Kiro 账号，{f} 个没进去"),
        _ => "已导入 Kiro 账号".to_string(),
    };
    activity::info(&state.db, "kiro", Some(&report.account.label()), message);
    Ok(report.account)
}

#[tauri::command(async)]
pub fn kiro_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let id = KiroAccountId::from_raw(id);
    let account = state.kiro.get(&id)?;
    // 先从每条 kiro 通道里拿掉它、忘掉接力状态，再删——顺序反了的话接力队会拿着一条已经没有凭证的 label 去发请求。
    state
        .gateway
        .forget_account("kiro", id.as_str(), &account.label());
    state.kiro.remove(&id)?;
    activity::info(
        &state.db,
        "kiro",
        Some(&account.label()),
        "已删除 Kiro 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn kiro_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<KiroAccount> {
    let id = KiroAccountId::from_raw(id);
    let account = state.kiro.set_enabled(&id, enabled)?;
    if !enabled {
        state.gateway.platform_forget("kiro", &account.label());
    }
    activity::info(
        &state.db,
        "kiro",
        Some(&account.label()),
        if enabled {
            "Kiro 账号已启用"
        } else {
            "Kiro 账号已暂停"
        },
    );
    Ok(account)
}

#[tauri::command]
pub async fn kiro_refresh_usage(state: State<'_, AppState>, id: String) -> Result<KiroAccount> {
    let id = KiroAccountId::from_raw(id);
    state.kiro.refresh_usage(&id).await
}

#[tauri::command(async)]
pub fn kiro_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<KiroAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    state
        .kiro
        .set_note(&KiroAccountId::from_raw(id), note.as_deref())
}

#[tauri::command]
pub async fn kiro_switch_to_client(
    state: State<'_, AppState>,
    id: String,
) -> Result<aetherhub_kiro::KiroSwitchOutcome> {
    let account_id = KiroAccountId::from_raw(id);
    let outcome = state
        .kiro
        .switch_to_client(&account_id, &state.home_dir)
        .await?;
    activity::info(
        &state.db,
        "kiro",
        Some(&outcome.label),
        "已切号至 Kiro 客户端",
    );
    Ok(outcome)
}

#[tauri::command(async)]
pub fn kiro_active_client(
    state: State<'_, AppState>,
) -> Result<Option<aetherhub_kiro::KiroActiveInfo>> {
    state.kiro.active_client(&state.home_dir)
}

fn open_default_browser(app: &AppHandle, url: &str) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_url(url, None::<&str>).map_err(|err| {
        AppError::internal(format!("打不开系统浏览器：{err}"))
            .with_hint("手动复制授权链接到浏览器里打开也可以。")
    })
}
