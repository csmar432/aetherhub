//! AetherHub 桌面端的 Tauri 壳。
//!
//! 这一层只做三件事：装配状态、注册命令、把长任务的进度变成事件。业务逻辑一行都不在
//! 这里 —— 全在 `crates/nexus-*` 里，那样它们才能被单独测到。

mod commands;
#[path = "commands/providers.rs"]
mod providers_commands;
mod state;

use aetherhub_store::activity;
use state::AppState;
use tauri::{Emitter, Manager, State};

/// 活动日志保留条数。启动时裁一次，日志不会无限长。
const ACTIVITY_KEEP: u32 = 2000;

/// 把 URL 路径里的 `%XX` 还原。图片 id 是 uuid，本不需要；留着是因为前端用
/// `encodeURIComponent` 拼地址，形态上就该按编码过的来读。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            if hex.iter().all(u8::is_ascii_hexdigit) {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or("zz"), 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// panic 的最后一道防线：**把现场写下来，然后确保进程真的死掉**。
///
/// 两个理由，都来自 2026-09-04 一次「应用卡死、200% CPU」的现场：
///
/// 1. **不写下来就查不出来。** release 是 `strip = true` + `panic = "abort"`，Finder 启动的应用 stderr
///    进 `/dev/null`，`tauri_plugin_log` 只桥接 `log` 宏——panic 消息哪儿都不落。那次卡死采样只看到
///    两条线程停在同一个匿名地址，什么都对不出来。这里把消息 + 线程名 + 回溯追加到日志目录的
///    `panic.log`（和 `nexus.log` 同一目录），下次一眼能看到是哪一行。
/// 2. **`abort()` 在这个进程里不一定能杀死自己。** 那次的形态——两条不相干的线程停在同一条指令上
///    烧 CPU、进程不退——正是 `abort()` 发出的 SIGABRT 被进程内的 WebKit 异常处理接管、线程回到
///    abort 之后的 `brk` 陷阱上反复重执行。`std::process::exit` 走 `_exit` 系统调用，不经信号，吞不掉。
///    只在 `panic = "abort"` 的构建里这么做：debug 是 unwind，tokio 任务里的 panic 本来就会被兜住，
///    不该因为这个 hook 变成整个应用退出。
fn install_panic_hook(log_dir: std::path::PathBuf) {
    use std::io::Write as _;
    let _ = std::fs::create_dir_all(&log_dir);
    let path = log_dir.join("panic.log");
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // 先让默认 hook 打到 stderr（`cargo tauri dev` 时终端里能看见）。
        previous(info);
        let thread = std::thread::current();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backtrace = std::backtrace::Backtrace::force_capture();
        let record = format!(
            "==== panic @{stamp} thread={:?} ====\n{info}\n{backtrace}\n\n",
            thread.name().unwrap_or("<unnamed>")
        );
        log::error!("{}", record.lines().nth(1).unwrap_or("panic"));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(record.as_bytes());
            let _ = f.flush();
        }
        if cfg!(panic = "abort") {
            std::process::exit(101);
        }
    }));
}

fn detect_env_proxy() -> Option<String> {
    for key in [
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "http_proxy",
        "HTTP_PROXY",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_scutil_proxy(s: &str) -> Option<String> {
    let extract = |k: &str| -> Option<String> {
        for line in s.lines() {
            if let Some((key, val)) = line.trim().split_once(':') {
                if key.trim() == k {
                    let v = val.trim();
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
        None
    };
    let format_host = |h: String| -> String {
        if h.contains(':') && !h.starts_with('[') {
            format!("[{h}]")
        } else {
            h
        }
    };
    if extract("HTTPSEnable").as_deref() == Some("1") {
        if let Some((h, p)) = extract("HTTPSProxy").zip(extract("HTTPSPort")) {
            return Some(format!("http://{}:{p}", format_host(h)));
        }
    }
    if extract("HTTPEnable").as_deref() == Some("1") {
        if let Some((h, p)) = extract("HTTPProxy").zip(extract("HTTPPort")) {
            return Some(format!("http://{}:{p}", format_host(h)));
        }
    }
    if extract("SOCKSEnable").as_deref() == Some("1") {
        if let Some((h, p)) = extract("SOCKSProxy").zip(extract("SOCKSPort")) {
            return Some(format!("socks5://{}:{p}", format_host(h)));
        }
    }
    None
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn parse_windows_reg_proxy(s: &str) -> Option<String> {
    let mut enabled = false;
    let mut server: Option<String> = None;

    for line in s.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(kind) = parts.next() else {
            continue;
        };
        if !kind.to_ascii_uppercase().starts_with("REG_") {
            continue;
        }
        if name.eq_ignore_ascii_case("ProxyEnable") {
            if let Some(raw_val) = parts.next() {
                let parsed = if let Some(hex) = raw_val
                    .strip_prefix("0x")
                    .or_else(|| raw_val.strip_prefix("0X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    raw_val.parse::<u32>().ok()
                };
                enabled = parsed.is_some_and(|v| v != 0);
            }
        } else if name.eq_ignore_ascii_case("ProxyServer") {
            if let Some(pos) = trimmed.find(kind) {
                let val = trimmed[pos + kind.len()..].trim();
                if !val.is_empty() {
                    server = Some(val.to_string());
                }
            }
        }
    }

    if !enabled {
        return None;
    }
    let raw = server?;
    if raw.contains('=') {
        let mut https_val: Option<String> = None;
        let mut http_val: Option<String> = None;
        let mut socks_val: Option<String> = None;
        for entry in raw.split(';') {
            let Some((k, v)) = entry.trim().split_once('=') else {
                continue;
            };
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            match k.trim().to_ascii_lowercase().as_str() {
                "https" => https_val = Some(v.to_string()),
                "http" => http_val = Some(v.to_string()),
                "socks" | "socks5" => socks_val = Some(v.to_string()),
                _ => {}
            }
        }
        if let Some(v) = https_val.or(http_val) {
            return Some(if v.contains("://") {
                v
            } else {
                format!("http://{v}")
            });
        }
        if let Some(v) = socks_val {
            return Some(if v.contains("://") {
                v
            } else {
                format!("socks5://{v}")
            });
        }
        return None;
    }

    Some(if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    })
}

#[cfg(target_os = "macos")]
fn detect_macos_scutil_proxy() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    parse_scutil_proxy(&s)
}

#[cfg(target_os = "windows")]
fn detect_windows_reg_proxy() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    parse_windows_reg_proxy(&s)
}

/// 实时探测当前操作系统代理设置（macOS `scutil --proxy`、Windows `Internet Settings`），
/// 并在未启用系统代理时回退读取进程代理环境变量。
pub(crate) fn detect_os_proxy() -> Option<String> {
    #[cfg(target_os = "macos")]
    if let Some(p) = detect_macos_scutil_proxy() {
        return Some(p);
    }
    #[cfg(target_os = "windows")]
    if let Some(p) = detect_windows_reg_proxy() {
        return Some(p);
    }
    detect_env_proxy()
}

#[cfg(target_os = "macos")]
fn init_macos_proxy() {
    if detect_env_proxy().is_some() {
        return;
    }
    if let Some(url) = detect_macos_scutil_proxy() {
        std::env::set_var("https_proxy", &url);
        std::env::set_var("http_proxy", &url);
        std::env::set_var("all_proxy", &url);
        if std::env::var_os("NO_PROXY").is_none() {
            std::env::set_var("NO_PROXY", "127.0.0.1,localhost,::1");
        }
        if std::env::var_os("no_proxy").is_none() {
            std::env::set_var("no_proxy", "127.0.0.1,localhost,::1");
        }
    }
}

#[cfg(target_os = "macos")]
fn register_macos_kiro_scheme() {
    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        fn LSSetDefaultHandlerForURLScheme(
            scheme: core_foundation::string::CFStringRef,
            bundle_id: core_foundation::string::CFStringRef,
        ) -> i32;
    }
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;
    let scheme = CFString::new("kiro");
    let bundle_id = CFString::new("com.aetherhub.app");
    unsafe {
        let res = LSSetDefaultHandlerForURLScheme(
            scheme.as_concrete_TypeRef(),
            bundle_id.as_concrete_TypeRef(),
        );
        if res == 0 {
            tracing::info!("已将 com.aetherhub.app 注册为 kiro:// 默认处理程序");
        } else {
            tracing::warn!(res, "注册 kiro:// 默认处理程序返回非零");
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "macos")]
    init_macos_proxy();

    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                // 遥测默认关闭；日志只落本地，用户可手动导出（§9）。
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: Some("aetherhub".into()),
                    }),
                ])
                .build(),
        );

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init());
    }

    builder
        .setup(|app| {
            // 越早越好，但要等到知道日志目录在哪。setup 之前的 panic 只剩系统崩溃报告可查。
            if let Ok(log_dir) = app.path().app_log_dir() {
                install_panic_hook(log_dir);
            }
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            migrate_legacy_data(&data_dir);
            // 备份与导出住在用户目录下的 `~/.aetherhub`，不在应用数据目录里：卸载应用、
            // 换机器搬家时它得还在（同时无损兼容继承旧版 `~/.roviix`）。
            let home_dir = app.path().home_dir()?;
            let user_data_dir = home_dir.join(".aetherhub");
            let legacy_roviix_dir = home_dir.join(".roviix");
            if !user_data_dir.exists() && legacy_roviix_dir.exists() {
                copy_dir_missing(&legacy_roviix_dir, &user_data_dir);
            }

            let state = AppState::build(&data_dir, &user_data_dir).map_err(|err| {
                // 走到这里说明连本地库都开不起来，应用没法工作。把原因说清楚再退出，
                // 比给一个空白窗口强。
                tracing::error!(%err, "初始化失败");
                std::io::Error::other(err.to_string())
            })?;

            let _ = activity::prune(&state.db, ACTIVITY_KEEP);
            activity::info(&state.db, "app", None, "应用已启动");

            let initial_proxy = state.gateway.settings().proxy_url;
            aetherhub_playground::set_outbound_proxy(initial_proxy);

            // 网关默认关着；只有用户在设置里开了「随应用启动」才自动起。
            let gateway = state.gateway.clone();
            let gateway_keepalive = state.gateway.clone();
            let autostart = gateway.settings().autostart;
            let mesh = state.mesh.clone();
            app.manage(state);
            // 启动全渠道后台保活守护（即使尚未开启 HTTP 网关也会守护已启用账号，临期才静默续期）
            tauri::async_runtime::spawn(async move {
                gateway_keepalive.start_keepalive_daemon();
            });
            if autostart {
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = gateway.start().await {
                        tracing::error!(%err, "网关自动启动失败");
                    }
                });
            }
            tauri::async_runtime::spawn(async move {
                mesh.ensure_worker_started().await;
            });
            tauri::async_runtime::spawn_blocking(commands::webview_login::sweep_stale_temp_dirs);

            #[cfg(target_os = "macos")]
            register_macos_kiro_scheme();

            let app_handle = app.handle().clone();
            use tauri_plugin_deep_link::DeepLinkExt;
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    let raw = url.as_str();
                    let safe_log = raw.split('?').next().unwrap_or(raw);
                    tracing::info!(url = %safe_log, "收到 DeepLink 回调");
                    if raw.starts_with("kiro://")
                        && (raw.contains("code=") || raw.contains("authenticate-success"))
                    {
                        let handle = app_handle.clone();
                        let raw_url = raw.to_string();
                        tauri::async_runtime::spawn(async move {
                            let state: State<'_, AppState> = handle.state();
                            match state.kiro.complete_social_login("", &raw_url).await {
                                Ok(up) => {
                                    activity::info(
                                        &state.db,
                                        "kiro",
                                        Some(&up.account.label()),
                                        if up.created {
                                            "已通过深度链接自动完成 Kiro 授权"
                                        } else {
                                            "已重新授权 Kiro 账号"
                                        },
                                    );
                                    let _ = handle.emit(
                                        commands::events::KIRO_LOGIN,
                                        aetherhub_kiro::LoginState::Succeeded {
                                            session_id: String::new(),
                                            account: Box::new(up.account.clone()),
                                            created: up.created,
                                        },
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "Kiro 深度链接换票失败");
                                    let _ = handle.emit(
                                        commands::events::KIRO_LOGIN,
                                        aetherhub_kiro::LoginState::Failed {
                                            session_id: String::new(),
                                            message: err.message,
                                            hint: err.hint,
                                        },
                                    );
                                }
                            }
                        });
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // app
            commands::app::app_status,
            commands::app::app_activity,
            commands::app::app_update_settings,
            commands::app::app_pick_dir,
            commands::app::app_check_latest_release,
            // 切号
            commands::switcher::switcher_overview,
            commands::switcher::switcher_list,
            commands::switcher::switcher_capture_current,
            commands::switcher::switcher_set_note,
            commands::switcher::switcher_remove,
            commands::switcher::switcher_switch_to,
            commands::switcher::switcher_backups,
            commands::switcher::switcher_backup_now,
            commands::switcher::switcher_remove_backup,
            commands::switcher::switcher_restore_backup,
            commands::switcher::switcher_restore_machine,
            // 我的账号
            commands::accounts::accounts_list,
            commands::accounts::accounts_add,
            commands::accounts::accounts_parse_dump,
            commands::accounts::accounts_import_dump,
            commands::accounts::accounts_patch,
            commands::accounts::accounts_remove,
            commands::accounts::accounts_refresh_usage,
            commands::accounts::accounts_refresh_billing,
            commands::accounts::accounts_list_usage_events,
            commands::accounts::accounts_set_on_demand,
            commands::accounts::accounts_refresh_all,
            commands::accounts::accounts_provision,
            commands::accounts::accounts_provision_all,
            commands::accounts::accounts_convert_web_to_session,
            commands::accounts::accounts_start_oauth,
            commands::accounts::accounts_cancel_oauth,
            commands::accounts::accounts_list_sessions,
            commands::accounts::accounts_kick_sessions,
            commands::accounts::accounts_reveal_secret,
            commands::accounts::accounts_reveal_session,
            commands::accounts::accounts_mint_api_key,
            commands::accounts::accounts_set_secret,
            commands::accounts::accounts_set_archived,
            commands::accounts::accounts_copy_selected,
            commands::accounts::accounts_add_to_switch_book,
            commands::accounts::accounts_open_url_incognito,
            commands::accounts::accounts_launch_isolated,
            commands::accounts::accounts_probe_health,
            commands::accounts::accounts_export_dump,
            // 本地备份（~/.aetherhub）
            commands::backup::backup_list,
            commands::backup::backup_create,
            commands::backup::backup_restore,
            commands::backup::backup_remove,
            commands::backup::backup_reveal,
            commands::backup::backup_export_vault,
            commands::backup::backup_import_vault,
            commands::backup::backup_pick_vault_file,
            commands::backup::backup_pick_vault_open,
            commands::backup::backup_pick_vault_save,
            // CRSR 补丁（原生 Agent 面板走 crsr_ API Key）
            commands::crsr::crsr_status,
            commands::crsr::crsr_install,
            commands::crsr::crsr_uninstall,
            commands::crsr::crsr_backups,
            commands::crsr::crsr_remove_backup,
            commands::crsr::crsr_restore_backup,
            commands::crsr::crsr_mint_for_account,
            commands::crsr::crsr_clear_credential,
            commands::crsr::crsr_set_gateway_url,
            commands::crsr::crsr_sync_custom_model,
            commands::crsr::crsr_get_custom_models,
            commands::crsr::cursor_direct_status,
            commands::crsr::cursor_direct_launch,
            commands::crsr::cursor_direct_launch_remote,
            commands::crsr::cursor_direct_detach,
            // Grok Bot 客户端登录注入
            commands::grokbot::grokbot_status,
            commands::grokbot::grokbot_launch,
            commands::grokbot::grokbot_identify,
            commands::grokbot::grokbot_import_active_account,
            commands::grokbot::grokbot_switch_client,
            commands::grokbot::grokbot_forget,
            // 本地网关
            commands::gateway::gateway_status,
            commands::gateway::gateway_usage,
            commands::gateway::gateway_recent_usage,
            commands::gateway::gateway_models,
            commands::gateway::gateway_refresh_all_catalogs,
            commands::gateway::gateway_try,
            commands::gateway::gateway_start,
            commands::gateway::gateway_stop,
            commands::gateway::gateway_update_settings,
            commands::gateway::gateway_test_proxy,
            commands::gateway::gateway_set_route,
            commands::gateway::gateway_get_routing_policy,
            commands::gateway::gateway_set_routing_policy,
            commands::gateway::gateway_model_routing_matrix,
            commands::gateway::pool_workbuddy_batch_import,
            commands::gateway::pool_doubao_batch_import,
            commands::gateway::doubao_probe_local,
            commands::gateway::doubao_qr_start,
            commands::gateway::doubao_qr_poll,
            commands::gateway::doubao_qr_cancel,
            commands::gateway::doubao_sms_send,
            commands::gateway::doubao_sms_login,
            commands::gateway::gateway_account_auto_pin_machine_ids,
            commands::gateway::gateway_apply_account_isolation,
            commands::gateway::pool_builtin_batch_import,
            commands::gateway::local_clients_scan,
            commands::gateway::local_client_import,
            commands::gateway::pool_preset_batch_import,
            commands::gateway::gateway_pool_overview,
            commands::gateway::gateway_pool_set_members,
            commands::gateway::gateway_pool_toggle_account,
            commands::gateway::gateway_probe_exit_ip,
            commands::gateway::gateway_enroll,
            commands::gateway::gateway_unenroll,
            commands::gateway::gateway_set_current,
            commands::gateway::gateway_reset_lane,
            commands::gateway::gateway_channel_set_current,
            commands::gateway::gateway_channel_reset_lane,
            commands::gateway::gateway_channel_accounts,
            commands::gateway::gateway_channel_create,
            commands::gateway::gateway_channel_update,
            commands::gateway::gateway_channel_delete,
            commands::gateway::gateway_account_channels,
            commands::gateway::gateway_platform_set_current,
            commands::gateway::gateway_platform_reset_lane,
            commands::gateway::gateway_media_jobs,
            commands::gateway::gateway_requests,
            commands::gateway::gateway_clear_requests,
            commands::gateway::gateway_reveal_key,
            commands::gateway::gateway_rotate_key,
            commands::gateway::gateway_sub_keys_list,
            commands::gateway::gateway_sub_key_create,
            commands::gateway::gateway_sub_key_update,
            commands::gateway::gateway_sub_key_delete,
            commands::gateway::gateway_sub_key_reveal,
            commands::gateway::gateway_sub_key_settle_reset,
            commands::gateway::gateway_sub_key_statement,
            commands::gateway::gateway_mint_cursor_jwt,
            commands::gateway::gateway_local_ips,
            commands::gateway::bundle_inspect,
            commands::gateway::bundle_import,
            commands::gateway::bundle_export,
            commands::gateway::keepalive_status,
            commands::gateway::keepalive_set_config,
            commands::gateway::keepalive_set_channel_config,
            commands::gateway::keepalive_reset_circuit,
            commands::gateway::keepalive_run_now,
            commands::daily_tasks::keepalive_run_daily_now,
            commands::daily_tasks::keepalive_daily_ledger,
            commands::daily_tasks::keepalive_set_daily_config,
            commands::gateway::gateway_proxy_nodes_list,
            commands::gateway::gateway_proxy_node_upsert,
            commands::gateway::gateway_proxy_node_delete,
            commands::gateway::gateway_account_proxy_bindings_list,
            commands::gateway::gateway_account_proxy_bind,
            commands::gateway::gateway_account_proxy_auto_assign,
            commands::clash_nodes::gateway_clash_verge_detect,
            commands::clash_nodes::gateway_clash_verge_import_nodes,
            commands::clash_nodes::gateway_clash_verge_apply_listeners,
            commands::clash_nodes::gateway_clash_verge_rollback_listeners,
            commands::clash_nodes::gateway_proxy_nodes_evaluate,
            commands::clash_nodes::gateway_account_proxy_smart_assign,
            commands::clash_nodes::gateway_account_priority_profiles,
            commands::webview_login::webview_login_start,
            commands::webview_login::webview_login_status,
            commands::webview_login::webview_login_cancel,
            commands::webview_login::kimicode_oauth_start,
            commands::webview_login::kimicode_oauth_poll,
            commands::webview_login::kimicode_oauth_cancel,
            commands::webview_login::qwencode_oauth_start,
            commands::webview_login::qwencode_oauth_poll,
            commands::webview_login::qwencode_oauth_cancel,
            // 订阅通道的账号（ChatGPT / Kiro）：号在各自的表，接力队在网关里按通道分
            commands::chatgpt::chatgpt_list,
            commands::chatgpt::chatgpt_models,
            commands::chatgpt::chatgpt_refresh_models,
            commands::chatgpt::chatgpt_login_start,
            commands::chatgpt::chatgpt_login_complete,
            commands::chatgpt::chatgpt_login_cancel,
            commands::chatgpt::chatgpt_import_codex_cli,
            commands::chatgpt::chatgpt_import_text,
            commands::chatgpt::chatgpt_remove,
            commands::chatgpt::chatgpt_set_enabled,
            commands::chatgpt::chatgpt_set_note,
            commands::chatgpt::chatgpt_refresh_usage,
            commands::chatgpt::chatgpt_refresh_billing,
            commands::chatgpt::chatgpt_codex_status,
            commands::chatgpt::chatgpt_codex_device_ids,
            commands::chatgpt::chatgpt_codex_switch,
            commands::chatgpt::chatgpt_codex_restore,
            commands::kiro::kiro_list,
            commands::kiro::kiro_login_start,
            commands::kiro::kiro_login_cancel,
            commands::kiro::kiro_social_start,
            commands::kiro::kiro_social_complete,
            commands::kiro::kiro_social_cancel,
            commands::kiro::kiro_import_cli,
            commands::kiro::kiro_import_text,
            commands::kiro::kiro_remove,
            commands::kiro::kiro_set_enabled,
            commands::kiro::kiro_set_note,
            commands::kiro::kiro_refresh_usage,
            commands::kiro::kiro_switch_to_client,
            commands::kiro::kiro_active_client,
            commands::zcode::zcode_list,
            commands::zcode::zcode_probe_client,
            commands::zcode::zcode_import_client,
            commands::zcode::zcode_import_text,
            commands::zcode::zcode_remove,
            commands::zcode::zcode_set_enabled,
            commands::zcode::zcode_set_note,
            commands::zcode::zcode_refresh_quota,
            commands::qoder::qoder_list,
            commands::qoder::qoder_import_text,
            commands::qoder::qoder_remove,
            commands::qoder::qoder_set_enabled,
            commands::qoder::qoder_set_note,
            commands::qoder::qoder_refresh_usage,
            commands::claude::claude_list,
            commands::claude::claude_login_start,
            commands::claude::claude_login_cancel,
            commands::claude::claude_import_text,
            commands::claude::claude_probe_local,
            commands::claude::claude_import_local,
            commands::claude::claude_refresh_quota,
            commands::claude::claude_remove,
            commands::claude::claude_set_enabled,
            commands::claude::claude_set_note,
            commands::antigravity::antigravity_list,
            commands::antigravity::antigravity_login_start,
            commands::antigravity::antigravity_login_cancel,
            commands::antigravity::antigravity_import_text,
            commands::antigravity::antigravity_probe_local,
            commands::antigravity::antigravity_import_local,
            commands::antigravity::antigravity_refresh_quota,
            commands::antigravity::antigravity_remove,
            commands::antigravity::antigravity_set_enabled,
            commands::antigravity::antigravity_set_note,
            commands::antigravity::antigravity_active_client,
            commands::antigravity::antigravity_switch_to_client,
            // 一键接入（改客户端配置文件）
            commands::connect::connect_inspect,
            commands::connect::connect_inspect_all,
            commands::connect::connect_apply,
            commands::connect::connect_revert,
            commands::connect::connect_test,
            commands::key_providers::key_providers_list,
            commands::key_providers::key_providers_save,
            commands::key_providers::key_providers_set_enabled,
            commands::key_providers::key_providers_delete,
            commands::key_providers::key_providers_reveal,
            commands::key_providers::key_providers_models,
            commands::key_providers::key_providers_sync_models,
            commands::key_providers::key_providers_ping,
            // 供应商出口形态切换与内置号池原生登录（WorkBuddy/Trae + Loomy + 商汤小浣熊）
            providers_commands::provider_set_client_surface,
            providers_commands::provider_client_surfaces,
            providers_commands::provider_opencode_zen_enable_free,
            providers_commands::loomy_sms_send,
            providers_commands::loomy_sms_verify,
            providers_commands::loomy_wechat_qr_start,
            providers_commands::loomy_wechat_qr_poll,
            providers_commands::loomy_wechat_bind_send,
            providers_commands::loomy_wechat_bind_verify,
            providers_commands::raccoon_qr_start,
            providers_commands::raccoon_qr_poll,
            // 权限预检
            commands::perms::perms_check,
            commands::perms::perms_request,
            commands::perms::perms_mark_preflight,
            commands::perms::perms_open_settings,
            // 游乐场
            commands::playground::playground_threads,
            commands::playground::playground_thread,
            commands::playground::playground_thread_create,
            commands::playground::playground_thread_seed,
            commands::playground::playground_thread_rename,
            commands::playground::playground_thread_set_target,
            commands::playground::playground_thread_delete,
            commands::playground::playground_message_delete,
            commands::playground::playground_active,
            commands::playground::playground_chat_send,
            commands::playground::playground_stop,
            commands::playground::playground_image_generate,
            commands::playground::playground_video_generate,
            commands::playground::playground_image_reveal,
            commands::playground::playground_assets,
            commands::playground::playground_image_delete,
            // AetherHub Mesh (去中心化共享网络)
            commands::mesh::mesh_get_status,
            commands::mesh::mesh_set_sharing,
            commands::mesh::mesh_update_config,
            commands::mesh::mesh_generate_pairing_code,
            commands::mesh::mesh_pair_device,
            commands::mesh::mesh_unpair_device,
            commands::mesh::mesh_revoke_authorized_peer,
            commands::mesh::mesh_update_peer_channels,
            commands::mesh::mesh_update_authorized_peer_channels,
            commands::mesh::mesh_sync_peer,
            commands::mesh::mesh_update_host_channel,
            commands::mesh::mesh_update_device_name,
        ])
        // 游乐场生成的图片按 id 经这个协议给 WebView：`aetherhub-image://localhost/<id>`
        // （Windows 上是 `http://aetherhub-image.localhost/<id>`，前端用 `convertFileSrc(id, "aetherhub-image")`
        // 拼，两种形态路径都是 `/<id>`）。只认库里登记过的 id，不接受任何路径——前端从头到尾
        // 不知道文件在哪，也就没有「让 WebView 读任意文件」这条口子。
        //
        // 用 asynchronous 版本而不是 `register_uri_scheme_protocol`：WebKit 在**主线程**上回调
        // 协议处理器（`webView:startURLSchemeTask:`），同步版本就地跑闭包，等于让每张图的
        // 查库 + 整文件读盘都发生在 UI 线程上；碰上别的线程正握着库锁，界面会跟着一起等。
        // 这里只在主线程上收请求，活儿交给阻塞线程池，读完再 respond（ARCHITECTURE §3.3）。
        .register_asynchronous_uri_scheme_protocol("aetherhub-image", |ctx, request, responder| {
            let id = percent_decode(request.uri().path().trim_start_matches('/'));
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let response = match app
                    .state::<AppState>()
                    .playground
                    .image_path(&id)
                    .ok()
                    .flatten()
                    .and_then(|(path, mime)| std::fs::read(path).ok().map(|bytes| (bytes, mime)))
                {
                    Some((bytes, mime)) => tauri::http::Response::builder()
                        .status(200)
                        .header("content-type", mime)
                        // id 是 uuid、文件只写一次：可以放心地让 WebView 永久缓存。
                        .header("cache-control", "public, max-age=31536000, immutable")
                        .body(bytes)
                        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new())),
                    None => tauri::http::Response::builder()
                        .status(404)
                        .header("content-type", "text/plain; charset=utf-8")
                        .body(b"no such image".to_vec())
                        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new())),
                };
                responder.respond(response);
            });
        })
        .run(tauri::generate_context!())
        .expect("启动 AetherHub 失败");
}

/// 无损复制目录树中尚不存在的文件（用于旧目录平滑继承）。
fn copy_dir_missing(src: &std::path::Path, dst: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(src) else {
        return;
    };
    let _ = std::fs::create_dir_all(dst);
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_missing(&from, &to);
        } else if from.is_file() && !to.exists() {
            let _ = std::fs::copy(&from, &to);
        }
    }
}

/// 从旧版（`com.roviix.nexus/nexus.db` 或当前目录旧名 `nexus.db`）无损迁移账号库至 `aetherhub.db`。
///
/// 仅在目标目录尚无 `aetherhub.db` 时执行只读复制，旧库原封不动留存作安全备份，100% 零丢失。
fn migrate_legacy_data(target_dir: &std::path::Path) {
    let target_db = target_dir.join("aetherhub.db");
    if target_db.exists() {
        return;
    }
    // 1. 当前 com.aetherhub.app 目录已有旧名 nexus.db -> 平滑复制为 aetherhub.db（含 -wal/-shm）
    let local_legacy = target_dir.join("nexus.db");
    if local_legacy.exists() {
        tracing::info!(
            from = %local_legacy.display(),
            to = %target_db.display(),
            "检测到旧名 nexus.db，正在无损迁移为 aetherhub.db"
        );
        let _ = std::fs::copy(&local_legacy, &target_db);
        for suffix in ["-wal", "-shm"] {
            let src_side = target_dir.join(format!("nexus.db{suffix}"));
            let dst_side = target_dir.join(format!("aetherhub.db{suffix}"));
            if src_side.exists() && !dst_side.exists() {
                let _ = std::fs::copy(&src_side, &dst_side);
            }
        }
        return;
    }
    // 2. 否则回退检查旧包名 com.roviix.nexus
    let Some(parent) = target_dir.parent() else {
        return;
    };
    let legacy_dir = parent.join("com.roviix.nexus");
    if legacy_dir == target_dir || !legacy_dir.join("nexus.db").exists() {
        return;
    }
    tracing::info!(
        from = %legacy_dir.display(),
        to = %target_dir.display(),
        "检测到旧版数据目录，正在无损继承账号库与网关配置至 AetherHub"
    );
    copy_dir_missing(&legacy_dir, target_dir);
    let copied_legacy = target_dir.join("nexus.db");
    if copied_legacy.exists() && !target_db.exists() {
        let _ = std::fs::copy(&copied_legacy, &target_db);
        for suffix in ["-wal", "-shm"] {
            let src_side = target_dir.join(format!("nexus.db{suffix}"));
            let dst_side = target_dir.join(format!("aetherhub.db{suffix}"));
            if src_side.exists() && !dst_side.exists() {
                let _ = std::fs::copy(&src_side, &dst_side);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试二进制是 unwind，hook 里不会 exit，正好能验「现场写下来了」这一半。
    /// `exit(101)` 那一半只在 `panic = "abort"` 的构建里生效，靠 `cfg!` 分支保证。
    #[test]
    fn panic_hook_records_message_thread_and_backtrace() {
        let dir = tempfile::tempdir().unwrap();
        install_panic_hook(dir.path().to_path_buf());
        let joined = std::thread::Builder::new()
            .name("boom-thread".into())
            .spawn(|| panic!("deliberate: {}", 42))
            .unwrap()
            .join();
        assert!(joined.is_err(), "线程应该 panic");
        // 装回默认 hook，别影响同一进程里别的测试的输出。
        let _ = std::panic::take_hook();

        let log = std::fs::read_to_string(dir.path().join("panic.log")).unwrap();
        assert!(log.contains("==== panic @"), "{log}");
        assert!(log.contains("thread=\"boom-thread\""), "{log}");
        assert!(log.contains("deliberate: 42"), "{log}");
        assert!(log.contains("lib.rs"), "应带上 panic 位置：{log}");
    }

    #[test]
    fn parse_scutil_proxy_handles_https_http_socks_and_disabled() {
        let https = "\
<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
}";
        assert_eq!(
            parse_scutil_proxy(https).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        let http_only = "\
<dictionary> {
  HTTPEnable : 1
  HTTPPort : 8080
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 0
  HTTPSPort : 7890
  HTTPSProxy : 10.0.0.1
}";
        assert_eq!(
            parse_scutil_proxy(http_only).as_deref(),
            Some("http://127.0.0.1:8080")
        );

        let socks = "\
<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 7891
  SOCKSProxy : 127.0.0.1
}";
        assert_eq!(
            parse_scutil_proxy(socks).as_deref(),
            Some("socks5://127.0.0.1:7891")
        );

        let disabled = "\
<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 0
  SOCKSEnable : 0
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
}";
        assert_eq!(parse_scutil_proxy(disabled), None);
    }

    #[test]
    fn parse_windows_reg_proxy_handles_bare_scheme_and_disabled() {
        let bare = "\
HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings
    ProxyEnable    REG_DWORD    0x1
    ProxyServer    REG_SZ    127.0.0.1:7890
";
        assert_eq!(
            parse_windows_reg_proxy(bare).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        let per_scheme = "\
    ProxyEnable    REG_DWORD    0x1
    ProxyServer    REG_SZ    http=127.0.0.1:7890;https=127.0.0.1:7899;socks=127.0.0.1:7891
";
        assert_eq!(
            parse_windows_reg_proxy(per_scheme).as_deref(),
            Some("http://127.0.0.1:7899")
        );

        let socks_only = "\
    ProxyEnable    REG_DWORD    0x1
    ProxyServer    REG_SZ    socks=127.0.0.1:1080
";
        assert_eq!(
            parse_windows_reg_proxy(socks_only).as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        let disabled = "\
    ProxyEnable    REG_DWORD    0x0
    ProxyServer    REG_SZ    127.0.0.1:7890
";
        assert_eq!(parse_windows_reg_proxy(disabled), None);
    }
}
