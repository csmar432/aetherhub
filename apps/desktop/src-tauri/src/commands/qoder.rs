//! Qoder 账号命令。PAT 和 job token 都不经过 IPC。
//!
//! 没有设备码登录：聊天要的是 Personal Access Token 换成的 job token。
//! 用户在 Qoder 的集成页创建一把 PAT，贴进来。国际版和国内版是两条号。

use crate::state::AppState;
use aetherhub_core::{AppError, QoderAccountId, Result};
use aetherhub_qoder::service::ImportReport;
use aetherhub_qoder::{QoderAccount, QoderBackend};
use aetherhub_store::activity;
use tauri::State;

#[tauri::command(async)]
pub fn qoder_list(state: State<'_, AppState>) -> Result<Vec<QoderAccount>> {
    state.qoder.list()
}

#[tauri::command(async)]
pub async fn qoder_import_text(
    state: State<'_, AppState>,
    text: String,
    backend: Option<String>,
    note: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ImportReport> {
    let backend = backend
        .as_deref()
        .map(QoderBackend::parse)
        .unwrap_or(QoderBackend::Global);
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return state
            .qoder
            .import_text_with_proxy(&text, backend, note.as_deref(), None)
            .await;
    }

    let mut combined = ImportReport {
        accounts: Vec::new(),
        created: 0,
        updated: 0,
        skipped: Vec::new(),
    };
    for line in &lines {
        // 逐账号解析代理（特别是 "__auto__"）：结合每条入库后的立即绑定，确保多行批量粘贴均匀分散到不同节点。
        let (resolved_node_id, proxy_url) = if wants_proxy {
            super::accounts::resolve_login_proxy(&state, raw_proxy_node.clone(), "导入 Qoder PAT")?
        } else {
            (None, None)
        };
        match state
            .qoder
            .import_text_with_proxy(line, backend, note.as_deref(), proxy_url.as_deref())
            .await
        {
            Ok(part) => {
                combined.created += part.created;
                combined.updated += part.updated;
                for a in part.accounts {
                    if should_isolate || resolved_node_id.is_some() {
                        let _ = state.gateway.apply_account_isolation(
                            "qoder",
                            a.id.as_str(),
                            &a.label(),
                            resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
                            auto_pin,
                        );
                    }
                    activity::info(&state.db, "qoder", Some(&a.label()), "已导入 Qoder 账号");
                    combined.accounts.push(a);
                }
                for why in part.skipped {
                    activity::warn(&state.db, "qoder", None, format!("有一条没导进来：{why}"));
                    combined.skipped.push(why);
                }
            }
            Err(err) => {
                if lines.len() == 1 {
                    return Err(err);
                }
                activity::warn(
                    &state.db,
                    "qoder",
                    None,
                    format!("有一条没导进来：{}", err.message),
                );
                combined.skipped.push(err.message);
            }
        }
    }

    if combined.accounts.is_empty() {
        let why = combined.skipped.join("；");
        return Err(AppError::invalid(if why.is_empty() {
            "没有导入到任何 Qoder 账号。".to_string()
        } else {
            format!("没有导入到任何 Qoder 账号：{why}")
        })
        .with_hint(
            "到 qoder.com/account/integrations（国内版是 qoder.com.cn）创建一把 Personal Access Token，整行贴进来。",
        ));
    }
    Ok(combined)
}

#[tauri::command(async)]
pub fn qoder_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let id = QoderAccountId::from_raw(id);
    let account = state.qoder.get(&id)?;
    // 先从每条 qoder 通道里拿掉它、忘掉接力状态，再删——顺序反了的话接力队会拿着一条已经没有凭证的 label 去发请求。
    state
        .gateway
        .forget_account("qoder", id.as_str(), &account.label());
    state.qoder.remove(&id)?;
    activity::info(
        &state.db,
        "qoder",
        Some(&account.label()),
        "已删除 Qoder 账号",
    );
    Ok(())
}

#[tauri::command(async)]
pub fn qoder_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<QoderAccount> {
    let id = QoderAccountId::from_raw(id);
    let account = state.qoder.set_enabled(&id, enabled)?;
    if !enabled {
        state.gateway.platform_forget("qoder", &account.label());
    }
    activity::info(
        &state.db,
        "qoder",
        Some(&account.label()),
        if enabled {
            "Qoder 账号已启用"
        } else {
            "Qoder 账号已暂停"
        },
    );
    Ok(account)
}

#[tauri::command(async)]
pub async fn qoder_refresh_usage(state: State<'_, AppState>, id: String) -> Result<QoderAccount> {
    state
        .qoder
        .refresh_usage(&QoderAccountId::from_raw(id))
        .await
}

#[tauri::command(async)]
pub fn qoder_set_note(
    state: State<'_, AppState>,
    id: String,
    note: Option<String>,
) -> Result<QoderAccount> {
    let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    state
        .qoder
        .set_note(&QoderAccountId::from_raw(id), note.as_deref())
}
