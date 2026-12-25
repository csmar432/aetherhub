//! 零二进制补丁的 Cursor 原生协议接管（`--test-backend-url` 模式）。
//!
//! 原理：
//! - 不碰 `Cursor.app` 里的任何 JS bundle，因此 Cursor 无论怎么升级都不会失配，也不需要 macOS App 管理权限；
//! - 启动 Cursor 时传入官方原生支持的 `--test-backend-url=http://localhost:<port>`；
//! - 启动前自动检查并纠正三项前提：
//!   1. 确保 `User/settings.json` 里没有开启 `cursor.general.disableHttp2` / `cursor.general.useHttp1`；
//!   2. 在 `state.vscdb` 的 `cursorai/serverConfig` 缓存里预先钉入 `HTTP2_CONFIG_FORCE_BIDI_ENABLED` 与本地 `agentUrlConfig`；
//!   3. 在 `~/.cursor/extensions` 下同步一个极简守护扩展 `nexus.nexus-remote-route`，
//!      让 Remote-SSH / WSL / DevContainer 远程窗口自动把 `cursorAgentHost.remoteInferenceRoute` 设为 `"always"`，
//!      无需在远程主机打任何补丁即可把远程对话流引回本机网关。

use crate::app::{CursorControl, SystemCursor};
use crate::locate::CursorPaths;
use crate::state_db::StateDb;
use aetherhub_core::{AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const SERVER_CONFIG_DB_KEY: &str = "cursorai/serverConfig";
const TAKEOVER_AUTH_BACKUP_DB_KEY: &str = "nexus/directTakeoverAuthBackup";
const REMOTE_EXT_FOLDER: &str = "nexus.nexus-remote-route-1.0.0";
const MACOS_LAUNCHER_APP_NAME: &str = "Cursor (AetherHub).app";
const LEGACY_MACOS_LAUNCHER_APP_NAME: &str = "Cursor (Nexus).app";

/// 当前本机正在运行的 Cursor 处于哪种接管状态。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirectTakeoverStatus {
    /// Cursor 此刻是否在运行。
    pub cursor_running: bool,
    /// 若正在运行且带了 `--test-backend-url=...`，这里返回它实际指向的 URL。
    pub active_backend_url: Option<String>,
    /// 是否正指向给定的期望网关地址（如 `http://localhost:8787` 或云端池 `https://pool.example.com`）。
    pub attached_to_gateway: bool,
    /// `User/settings.json` 里是否把 HTTP/2 关掉了（关掉会导致双向流降级失败）。
    pub http2_disabled_in_settings: bool,
    /// Remote-SSH 守护扩展是否已就位。
    pub remote_extension_installed: bool,
    /// 冷启动持久化启动垫片路径（如 `~/.nexus/bin/cursor`），存在时退出重开仍保留 `--test-backend-url`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim_path: Option<String>,
}

/// 独立配置多开窗口的启动结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedProfileLaunch {
    /// 该账号专属的 `--user-data-dir` 目录。
    pub profile_dir: String,
    /// 该独立配置绑定的固定机器码前 8 位。
    pub machine_short: String,
    /// 是否复用了主扩展目录（`~/.cursor/extensions`，避免重复占盘）。
    pub extensions_shared: bool,
}

/// 用独立配置目录（`--user-data-dir`）新开一个 Cursor / Grok Build 窗口，**不关闭也不改动**
/// 当前正在运行的主窗口。
///
/// - 首次启动时初始化该目录的 `state.vscdb`、写入登录态，并为其绑定一套固定的专属机器码；
/// - 若存在 `main_settings`（主目录的 `User/settings.json`）且独立目录还没有，只读复制一份以保留主题和键位；
/// - 若存在 `extensions_dir`（如 `~/.cursor/extensions`），通过 `--extensions-dir` 共享扩展，磁盘增量约 15–30MB。
pub fn launch_isolated_profile(
    app_dir: Option<&Path>,
    profile_dir: &Path,
    extensions_dir: Option<&Path>,
    main_settings: Option<&Path>,
    bundle: &crate::state_db::AuthBundle,
) -> Result<IsolatedProfileLaunch> {
    std::fs::create_dir_all(profile_dir)?;
    let isolated = crate::Cursor::at(profile_dir);
    isolated.state.ensure_initialized()?;
    isolated.state.write_auth(bundle, true)?;

    // 首次创建独立配置时固定一套专属机器码；后续复用，不再漂移。
    let existing_machine = isolated.machine.read();
    let machine_short = if existing_machine.is_empty() {
        let fresh = aetherhub_core::MachineProfile::generate();
        isolated.machine.write(&fresh)?;
        fresh.short()
    } else {
        existing_machine.short()
    };

    // 首次把主配置的 settings.json 只读拷贝过来，保留字体、主题和快捷键。
    if let Some(src) = main_settings.filter(|p| p.is_file()) {
        let dst = profile_dir.join("User/settings.json");
        if !dst.exists() {
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(src, dst);
        }
    }

    let ext = extensions_dir.filter(|p| p.is_dir());
    spawn_cursor_isolated(app_dir, profile_dir, ext)?;

    Ok(IsolatedProfileLaunch {
        profile_dir: profile_dir.display().to_string(),
        machine_short,
        extensions_shared: ext.is_some(),
    })
}

fn spawn_cursor_isolated(
    app_dir: Option<&Path>,
    profile_dir: &Path,
    extensions_dir: Option<&Path>,
) -> Result<()> {
    let mut args = vec![format!("--user-data-dir={}", profile_dir.display())];
    if let Some(ext) = extensions_dir {
        args.push(format!("--extensions-dir={}", ext.display()));
    }

    if cfg!(target_os = "macos") {
        let app_bundle = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app)
            .unwrap_or_else(|| PathBuf::from("/Applications/Cursor.app"));
        // `-n`（new instance）确保不影响已运行的原 Grok Build / Cursor 主窗口。
        let status = Command::new("open")
            .arg("-na")
            .arg(&app_bundle)
            .arg("--args")
            .args(&args)
            .status()
            .map_err(|e| {
                AppError::new(ErrorCode::CursorControl, format!("启动独立窗口失败：{e}"))
            })?;
        if !status.success() {
            return Err(AppError::new(
                ErrorCode::CursorControl,
                format!("启动独立窗口返回非零状态：{status}"),
            ));
        }
        Ok(())
    } else if cfg!(target_os = "windows") {
        let resolved_dir = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app);
        let exe = resolved_dir
            .as_deref()
            .and_then(crate::locate::windows_exe_in)
            .or_else(|| app_dir.map(|d| d.join("Cursor.exe")))
            .unwrap_or_else(|| PathBuf::from("Cursor.exe"));
        let mut cmd = Command::new(&exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.args(&args).spawn().map_err(|e| {
            AppError::new(
                ErrorCode::CursorControl,
                format!("启动 {} 独立窗口失败：{e}", exe.display()),
            )
        })?;
        Ok(())
    } else {
        let resolved_dir = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app);
        let bin = resolved_dir
            .as_deref()
            .and_then(crate::locate::linux_bin_in)
            .or_else(|| app_dir.map(|d| d.join("cursor")))
            .unwrap_or_else(|| PathBuf::from("cursor"));
        Command::new(&bin).args(&args).spawn().map_err(|e| {
            AppError::new(
                ErrorCode::CursorControl,
                format!("启动 {} 独立窗口失败：{e}", bin.display()),
            )
        })?;
        Ok(())
    }
}

/// 从一行进程命令行提取 `--test-backend-url`（纯函数，兼顾 Cursor 与 Grok Build）。
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn extract_backend_url_from_ps_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.contains("--type=") {
        return None;
    }
    let is_editor_main = trimmed.contains("Cursor.app/Contents/MacOS/")
        || trimmed.contains("Grok Build.app/Contents/MacOS/")
        || trimmed.ends_with("/cursor")
        || trimmed.contains("/cursor ")
        || trimmed.ends_with("/Cursor")
        || trimmed.contains("/Cursor ")
        || trimmed.ends_with("/grok-build")
        || trimmed.contains("/grok-build ")
        || trimmed.ends_with("/Grok Build")
        || trimmed.contains("/Grok Build ")
        || trimmed.contains("/Grok Build\" ");
    if !is_editor_main {
        return None;
    }
    let rest = trimmed.split("--test-backend-url=").nth(1)?;
    let url = rest
        .trim_start_matches('"')
        .trim_start_matches('\'')
        .split(['"', '\'', ' '])
        .next()
        .unwrap_or("")
        .trim();
    (!url.is_empty()).then(|| url.to_string())
}

/// 检测本机正在运行的 Cursor / Grok Build 进程命令行里是否带了 `--test-backend-url=...`。
pub fn detect_running_backend_url() -> Option<String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let out = Command::new("ps")
            .args(["-axo", "command="])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines().find_map(extract_backend_url_from_ps_line)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='Cursor.exe' OR Name='Grok Build.exe' OR Name='grok-build.exe' OR Name='GrokBuild.exe'\" | Select-Object -ExpandProperty CommandLine",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if line.contains("--type=") {
                continue;
            }
            if let Some(rest) = line.split("--test-backend-url=").nth(1) {
                let url = rest
                    .trim_start_matches('"')
                    .split(['"', ' '])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !url.is_empty() {
                    return Some(url.to_string());
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

fn urls_match_takeover(actual: &str, expected: &str) -> bool {
    let clean_actual = actual.trim().trim_end_matches('/');
    let clean_expected = expected.trim().trim_end_matches('/');
    if clean_actual.eq_ignore_ascii_case(clean_expected) {
        return true;
    }
    if let Some(port) = clean_expected
        .strip_prefix("http://localhost:")
        .or_else(|| clean_expected.strip_prefix("http://127.0.0.1:"))
    {
        let expected_localhost = format!("http://localhost:{port}");
        let expected_v4 = format!("http://127.0.0.1:{port}");
        return clean_actual.eq_ignore_ascii_case(&expected_localhost)
            || clean_actual.eq_ignore_ascii_case(&expected_v4);
    }
    false
}

/// 按给定期望 `backend_url` 检查 Cursor 零补丁接管与冷启动垫片状态。
pub fn inspect_backend_url_takeover(
    paths: &CursorPaths,
    expected_backend_url: &str,
) -> DirectTakeoverStatus {
    let ctrl = SystemCursor::new(paths.app.clone());
    let cursor_running = ctrl.is_running().unwrap_or(false);
    let active_backend_url = if cursor_running {
        detect_running_backend_url()
    } else {
        None
    };
    let persisted_shim_url = read_persisted_shim_backend_url();
    let attached_to_gateway = active_backend_url.as_deref().is_some_and(|u| {
        urls_match_takeover(u, expected_backend_url)
            || persisted_shim_url
                .as_deref()
                .is_some_and(|pu| urls_match_takeover(u, pu))
    });
    let settings_path = paths.user_dir.join("User/settings.json");
    let http2_disabled_in_settings = check_http2_disabled(&settings_path);
    let remote_extension_installed = extensions_root()
        .map(|r| r.join(REMOTE_EXT_FOLDER).join("extension.js").is_file())
        .unwrap_or(false);
    let shim_path = existing_launcher_shim_path().map(|p| p.to_string_lossy().into_owned());

    DirectTakeoverStatus {
        cursor_running,
        active_backend_url,
        attached_to_gateway,
        http2_disabled_in_settings,
        remote_extension_installed,
        shim_path,
    }
}

pub fn inspect_direct_takeover(paths: &CursorPaths, gateway_port: u16) -> DirectTakeoverStatus {
    inspect_backend_url_takeover(paths, &format!("http://localhost:{gateway_port}"))
}

fn is_valid_backend_url(url: &str) -> bool {
    let rest = match url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_part.is_empty() {
        return false;
    }
    !url.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '`'
                    | '$'
                    | ';'
                    | '|'
                    | '&'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '\\'
                    | '%'
                    | '^'
                    | '!'
            )
    })
}

/// 通用零补丁接管入口：支持本机网关（`http://localhost:<port>`）与云端直连池（`https://pool.example.com`），
/// 可选注入签发的 Nexus Cursor JWT 并生成持久化冷启动垫片 `~/.nexus/bin/cursor`。
pub fn launch_with_backend_url(
    cursor: &crate::Cursor,
    backend_url: &str,
    access_jwt: Option<&str>,
) -> Result<DirectTakeoverStatus> {
    let clean_url = backend_url.trim().trim_end_matches('/');
    if !is_valid_backend_url(clean_url) {
        return Err(AppError::new(
            ErrorCode::CursorControl,
            "无效的 Cursor 后端接管地址。",
        ));
    }

    let paths = &cursor.paths;
    let ctrl = SystemCursor::new(paths.app.clone());

    // 1. 修正 User/settings.json 中的 disableHttp2 / useHttp1（保留原有键和格式）
    let settings_path = paths.user_dir.join("User/settings.json");
    let _ = ensure_http2_enabled_in_settings(&settings_path);

    // 2. 安装 Remote-SSH 路由守护扩展（让远程窗口对话自动回本机/指定网关）
    let _ = install_remote_route_extension();

    // 3. 安装冷启动持久化启动垫片（`~/.nexus/bin/cursor` / macOS 轻量包装器）
    let _ = install_launcher_shim(paths.app.as_deref(), clean_url);

    // 4. 若提供了 access_jwt 但库里当前 token 不一致，也需先退出 Cursor 再安全落盘
    let clean_jwt = access_jwt.map(str::trim).filter(|s| !s.is_empty());
    let jwt_needs_write = if let Some(jwt) = clean_jwt {
        cursor.state.exists()
            && cursor
                .state
                .read_auth()
                .ok()
                .and_then(|a| a.access_token().map(str::to_string))
                .as_deref()
                != Some(jwt)
    } else {
        false
    };

    let current_url = detect_running_backend_url();
    let already_attached = !jwt_needs_write
        && current_url
            .as_deref()
            .is_some_and(|u| urls_match_takeover(u, clean_url));

    if !already_attached && ctrl.is_running()? {
        ctrl.quit(Duration::from_secs(10))?;
    }

    // 5. 在 Cursor 退出状态下钉住 state.vscdb 里的 serverConfig 与（可选）JWT 凭证或占位登录态
    if !already_attached {
        if cursor.state.exists() {
            let _ = pin_server_config_in_db(&cursor.state, clean_url);
            if let Some(jwt) = clean_jwt {
                let _ = apply_takeover_jwt_in_db(&cursor.state, jwt);
            } else {
                let _ = ensure_placeholder_login_if_logged_out(&cursor.state);
            }
        }
        spawn_cursor_with_backend_url(paths.app.as_deref(), clean_url)?;
        // 给进程一点时间出现在进程表里，使紧接着的状态查询准确反映「已接管」。
        for _ in 0..15 {
            if detect_running_backend_url().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    Ok(inspect_backend_url_takeover(paths, clean_url))
}

/// 零补丁一键接管并启动（或重启）Cursor，使其原生流量指向 `http://localhost:<gateway_port>`。
pub fn launch_with_direct_takeover(
    paths: &CursorPaths,
    gateway_port: u16,
) -> Result<DirectTakeoverStatus> {
    let cursor = crate::Cursor::from_paths(paths.clone());
    launch_with_backend_url(&cursor, &format!("http://localhost:{gateway_port}"), None)
}

/// 断开零补丁接管：卸载守护扩展与冷启动垫片，还原备份凭证，若当前 Cursor 以 `--test-backend-url` 运行则重启回官方直连。
pub fn detach_direct_takeover(
    paths: &CursorPaths,
    gateway_port: u16,
    relaunch: bool,
) -> Result<DirectTakeoverStatus> {
    let st = inspect_direct_takeover(paths, gateway_port);
    let _ = uninstall_remote_route_extension();
    let _ = uninstall_launcher_shim();

    let db = StateDb::new(&paths.state_db);
    let has_backup = db.exists() && has_takeover_auth_backup(&db);
    let should_restart_or_restore =
        st.attached_to_gateway || st.active_backend_url.is_some() || has_backup;

    if should_restart_or_restore {
        let ctrl = SystemCursor::new(paths.app.clone());
        let was_running = ctrl.is_running().unwrap_or(false);
        if was_running {
            ctrl.quit(Duration::from_secs(10))?;
        }
        if db.exists() {
            let _ = restore_takeover_db_state(&db);
        }
        if relaunch && (was_running || st.attached_to_gateway) {
            ctrl.launch()?;
        }
    }
    Ok(inspect_direct_takeover(paths, gateway_port))
}

fn spawn_cursor_with_backend_url(app_dir: Option<&Path>, backend_url: &str) -> Result<()> {
    let arg = format!("--test-backend-url={backend_url}");
    if cfg!(target_os = "macos") {
        let app_bundle = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app)
            .unwrap_or_else(|| PathBuf::from("/Applications/Cursor.app"));
        // 用 `open -a <bundle> --args --test-backend-url=...`：
        // 已退出时交由 LaunchServices 正常拉起单实例并传递命令行参数（兼容 Cursor.app 与 Grok Build.app）。
        let status = Command::new("open")
            .arg("-a")
            .arg(&app_bundle)
            .arg("--args")
            .arg(&arg)
            .status()
            .map_err(|e| {
                AppError::new(
                    ErrorCode::CursorControl,
                    format!("启动 Cursor / Grok Build 失败：{e}"),
                )
            })?;
        if !status.success() {
            return Err(AppError::new(
                ErrorCode::CursorControl,
                format!("启动 Cursor / Grok Build 返回非零状态：{status}"),
            ));
        }
        Ok(())
    } else if cfg!(target_os = "windows") {
        let resolved_dir = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app);
        let exe = resolved_dir
            .as_deref()
            .and_then(crate::locate::windows_exe_in)
            .or_else(|| app_dir.map(|d| d.join("Cursor.exe")))
            .unwrap_or_else(|| PathBuf::from("Cursor.exe"));
        let mut cmd = Command::new(&exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg(&arg).spawn().map_err(|e| {
            AppError::new(
                ErrorCode::CursorControl,
                format!("启动 {} 失败：{e}", exe.display()),
            )
        })?;
        Ok(())
    } else {
        let resolved_dir = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app);
        let bin = resolved_dir
            .as_deref()
            .and_then(crate::locate::linux_bin_in)
            .or_else(|| app_dir.map(|d| d.join("cursor")))
            .unwrap_or_else(|| PathBuf::from("cursor"));
        Command::new(&bin).arg(&arg).spawn().map_err(|e| {
            AppError::new(
                ErrorCode::CursorControl,
                format!("启动 {} 失败：{e}", bin.display()),
            )
        })?;
        Ok(())
    }
}

fn check_http2_disabled(settings_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(settings_path) else {
        return false;
    };
    let stripped = strip_jsonc_comments(&raw);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&stripped) {
        return v
            .get("cursor.general.disableHttp2")
            .and_then(|b| b.as_bool())
            == Some(true)
            || v.get("cursor.general.useHttp1").and_then(|b| b.as_bool()) == Some(true);
    }
    raw.contains("\"cursor.general.disableHttp2\": true")
        || raw.contains("\"cursor.general.useHttp1\": true")
}

/// 若 `settings.json` 中显式把 `disableHttp2` 或 `useHttp1` 设成了 `true`，定点改成 `false`（不动注释和其它行）。
pub fn ensure_http2_enabled_in_settings(settings_path: &Path) -> Result<bool> {
    let Ok(raw) = std::fs::read_to_string(settings_path) else {
        return Ok(false);
    };
    let mut updated = raw.clone();
    for key in ["cursor.general.disableHttp2", "cursor.general.useHttp1"] {
        for pat in [format!("\"{key}\": true"), format!("\"{key}\":true")] {
            if updated.contains(&pat) {
                updated = updated.replace(&pat, &format!("\"{key}\": false"));
            }
        }
    }
    if updated != raw {
        std::fs::write(settings_path, updated)?;
        return Ok(true);
    }
    Ok(false)
}

fn strip_jsonc_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            out.push(bytes[i] as char);
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

/// 在 `state.vscdb` 的 `cursorai/serverConfig` JSON 缓存里预先写入 `HTTP2_CONFIG_FORCE_BIDI_ENABLED` 与本地 URL。
fn pin_server_config_in_db(db: &StateDb, backend_url: &str) -> Result<()> {
    let conn = rusqlite::Connection::open(db.path())
        .map_err(|e| AppError::new(ErrorCode::Database, format!("打开状态库失败：{e}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(2));
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [SERVER_CONFIG_DB_KEY],
            |r| r.get(0),
        )
        .ok();
    let mut obj = existing
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));

    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "http2Config".to_string(),
            serde_json::Value::String("HTTP2_CONFIG_FORCE_BIDI_ENABLED".to_string()),
        );
        map.insert(
            "agentUrlConfig".to_string(),
            serde_json::json!({
                "agentUrl": backend_url,
                "agentnUrl": backend_url,
                "localLoopInferenceUrl": backend_url,
            }),
        );
    }
    let serialized = serde_json::to_string(&obj)
        .map_err(|e| AppError::new(ErrorCode::Database, e.to_string()))?;
    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
        rusqlite::params![SERVER_CONFIG_DB_KEY, serialized],
    )
    .map_err(|e| AppError::new(ErrorCode::Database, e.to_string()))?;
    Ok(())
}

/// 远端云池接管时注入签发的 Nexus Cursor JWT，并在首次接管时备份原有的真实账号凭证。
fn apply_takeover_jwt_in_db(db: &StateDb, jwt: &str) -> Result<()> {
    let existing = db.read_auth()?;
    if let Some(existing_tok) = existing.access_token() {
        let is_placeholder = existing_tok.ends_with(".nexus_local_relay_placeholder")
            || existing.email().as_deref() == Some("relay@nexus.local")
            || existing.email().as_deref() == Some("pool@nexus.remote");
        if existing_tok != jwt && !is_placeholder && !has_takeover_auth_backup(db) {
            if let Ok(backup_json) = serde_json::to_string(&existing) {
                if let Ok(conn) = rusqlite::Connection::open(db.path()) {
                    let _ = conn.busy_timeout(Duration::from_secs(2));
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
                        rusqlite::params![TAKEOVER_AUTH_BACKUP_DB_KEY, backup_json],
                    );
                }
            }
        }
    }

    let mut bundle = crate::state_db::AuthBundle::new();
    bundle.insert("cursorAuth/accessToken", jwt);
    bundle.insert("cursorAuth/refreshToken", jwt);
    let email = existing
        .email()
        .filter(|e| e != "relay@nexus.local")
        .unwrap_or_else(|| "pool@nexus.remote".to_string());
    bundle.insert("cursorAuth/cachedEmail", email);
    bundle.insert("cursorAuth/cachedSignUpType", "Auth_0");
    bundle.insert("cursorAuth/stripeMembershipType", "pro");
    bundle.insert("cursorAuth/stripeSubscriptionStatus", "active");
    db.write_auth(&bundle, false)?;
    Ok(())
}

fn has_takeover_auth_backup(db: &StateDb) -> bool {
    let Ok(conn) = rusqlite::Connection::open(db.path()) else {
        return false;
    };
    let _ = conn.busy_timeout(Duration::from_secs(2));
    conn.query_row(
        "SELECT 1 FROM ItemTable WHERE key = ?1",
        [TAKEOVER_AUTH_BACKUP_DB_KEY],
        |_| Ok(()),
    )
    .is_ok()
}

fn restore_takeover_db_state(db: &StateDb) -> Result<()> {
    let conn = rusqlite::Connection::open(db.path())
        .map_err(|e| AppError::new(ErrorCode::Database, format!("打开状态库失败：{e}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(2));

    // 1. 清理 serverConfig 里的本地/云池 agentUrlConfig 覆盖，恢复官方直连发现
    if let Ok(existing_cfg) = conn.query_row(
        "SELECT value FROM ItemTable WHERE key = ?1",
        [SERVER_CONFIG_DB_KEY],
        |r| r.get::<_, String>(0),
    ) {
        if let Ok(mut obj) = serde_json::from_str::<serde_json::Value>(&existing_cfg) {
            if let Some(map) = obj.as_object_mut() {
                map.remove("agentUrlConfig");
                map.remove("agent_url_config");
                if let Ok(serialized) = serde_json::to_string(&obj) {
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
                        rusqlite::params![SERVER_CONFIG_DB_KEY, serialized],
                    );
                }
            }
        }
    }

    // 2. 若曾备份过用户真实登录态，原样恢复并移除备份键
    let backup_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [TAKEOVER_AUTH_BACKUP_DB_KEY],
            |r| r.get(0),
        )
        .ok();
    drop(conn);

    if let Some(raw) = backup_raw {
        if let Ok(bundle) = serde_json::from_str::<crate::state_db::AuthBundle>(&raw) {
            if !bundle.is_empty() {
                db.write_auth(&bundle, true)?;
            }
        }
        if let Ok(conn) = rusqlite::Connection::open(db.path()) {
            let _ = conn.busy_timeout(Duration::from_secs(2));
            let _ = conn.execute(
                "DELETE FROM ItemTable WHERE key = ?1",
                [TAKEOVER_AUTH_BACKUP_DB_KEY],
            );
        }
    }
    Ok(())
}

fn nexus_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|h| h.join(".nexus"))
}

fn launcher_shim_path_in(nexus_dir: &Path) -> PathBuf {
    if cfg!(target_os = "windows") {
        nexus_dir.join("bin").join("cursor.cmd")
    } else {
        nexus_dir.join("bin").join("cursor")
    }
}

fn existing_launcher_shim_path() -> Option<PathBuf> {
    let p = launcher_shim_path_in(&nexus_home_dir()?);
    p.is_file().then_some(p)
}

fn read_persisted_shim_backend_url() -> Option<String> {
    let shim = existing_launcher_shim_path()?;
    let raw = std::fs::read_to_string(shim).ok()?;
    extract_backend_url_from_shim(&raw)
}

fn extract_backend_url_from_shim(script: &str) -> Option<String> {
    for line in script.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("BACKEND_URL=") {
            let unquoted = rest.trim_matches('\'').trim_matches('"').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("set \"BACKEND_URL=") {
            let unquoted = rest.trim_end_matches('"').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn posix_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn build_posix_macos_shim_script(app_bundle: &Path, backend_url: &str) -> String {
    let grok_cli = app_bundle.join("Contents/Resources/app/bin/grok-build");
    let cli_bin = app_bundle.join("Contents/Resources/app/bin/cursor");
    let grok_macos_bin = app_bundle.join("Contents/MacOS/Grok Build");
    let macos_bin = app_bundle.join("Contents/MacOS/Cursor");
    format!(
        "#!/bin/sh\n\
# Generated by AetherHub Direct Takeover — cold-start wrapper preserving --test-backend-url.\n\
BACKEND_URL={url}\n\
if [ -x {gcli} ]; then\n\
  exec {gcli} \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
elif [ -x {cli} ]; then\n\
  exec {cli} \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
elif [ -x {gbin} ]; then\n\
  exec {gbin} \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
elif [ -x {bin} ]; then\n\
  exec {bin} \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
else\n\
  exec open -a {bundle} --args \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
fi\n",
        url = posix_quote(backend_url),
        gcli = posix_quote(&grok_cli.to_string_lossy()),
        cli = posix_quote(&cli_bin.to_string_lossy()),
        gbin = posix_quote(&grok_macos_bin.to_string_lossy()),
        bin = posix_quote(&macos_bin.to_string_lossy()),
        bundle = posix_quote(&app_bundle.to_string_lossy()),
    )
}

fn build_posix_linux_shim_script(app_dir: Option<&Path>, backend_url: &str) -> String {
    let configured_grok_cli = app_dir
        .map(|d| d.join("bin/grok-build").to_string_lossy().into_owned())
        .unwrap_or_default();
    let configured_grok_bin = app_dir
        .map(|d| d.join("grok-build").to_string_lossy().into_owned())
        .unwrap_or_default();
    let configured_cli = app_dir
        .map(|d| d.join("bin/cursor").to_string_lossy().into_owned())
        .unwrap_or_default();
    let configured_bin = app_dir
        .map(|d| d.join("cursor").to_string_lossy().into_owned())
        .unwrap_or_default();
    let configured_upper = app_dir
        .map(|d| d.join("Cursor").to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(
        "#!/bin/sh\n\
# Generated by AetherHub Direct Takeover — cold-start wrapper preserving --test-backend-url.\n\
BACKEND_URL={url}\n\
SELF_DIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\n\
for candidate in {g_cli} {g_bin} {c_cli} {c_bin} {c_up} '/usr/share/grok-build/bin/grok-build' '/usr/share/grok-build/grok-build' '/opt/grok-build/grok-build' '/usr/share/cursor/bin/cursor' '/usr/share/cursor/cursor' '/opt/cursor/cursor' '/opt/Cursor/cursor'; do\n\
  if [ -n \"$candidate\" ] && [ -x \"$candidate\" ]; then\n\
    exec \"$candidate\" \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
  fi\n\
done\n\
OLD_IFS=$IFS\n\
IFS=:\n\
for dir in $PATH; do\n\
  if [ \"$dir\" != \"$SELF_DIR\" ]; then\n\
    for bin_name in grok-build cursor Cursor; do\n\
      if [ -x \"$dir/$bin_name\" ]; then\n\
        IFS=$OLD_IFS\n\
        exec \"$dir/$bin_name\" \"--test-backend-url=$BACKEND_URL\" \"$@\"\n\
      fi\n\
    done\n\
  fi\n\
done\n\
IFS=$OLD_IFS\n\
echo \"AetherHub cursor shim: could not locate Cursor / Grok Build executable\" >&2\n\
exit 127\n",
        url = posix_quote(backend_url),
        g_cli = posix_quote(&configured_grok_cli),
        g_bin = posix_quote(&configured_grok_bin),
        c_cli = posix_quote(&configured_cli),
        c_bin = posix_quote(&configured_bin),
        c_up = posix_quote(&configured_upper),
    )
}

fn build_windows_cmd_shim_script(app_dir: Option<&Path>, backend_url: &str) -> String {
    let mut lines = vec![
        "@echo off".to_string(),
        "setlocal".to_string(),
        format!("set \"BACKEND_URL={backend_url}\""),
    ];
    if let Some(dir) = app_dir {
        for cmd_rel in ["bin\\grok-build.cmd", "bin\\cursor.cmd"] {
            let cli_cmd = dir.join(cmd_rel);
            lines.push(format!(
                "if exist \"{}\" (\r\n  call \"{}\" \"--test-backend-url=%BACKEND_URL%\" %*\r\n  exit /b %ERRORLEVEL%\r\n)",
                cli_cmd.display(),
                cli_cmd.display()
            ));
        }
        for exe_name in crate::locate::WINDOWS_EXE_NAMES {
            let exe = dir.join(exe_name);
            lines.push(format!(
                "if exist \"{}\" (\r\n  start \"\" \"{}\" \"--test-backend-url=%BACKEND_URL%\" %*\r\n  exit /b 0\r\n)",
                exe.display(),
                exe.display()
            ));
        }
    }
    for cmd_fallback in [
        r"%LOCALAPPDATA%\Programs\Grok Build\bin\grok-build.cmd",
        r"%LOCALAPPDATA%\Programs\grok-build\bin\grok-build.cmd",
        r"%LOCALAPPDATA%\Programs\cursor\bin\cursor.cmd",
    ] {
        lines.push(format!(
            "if exist \"{cmd_fallback}\" (\r\n  call \"{cmd_fallback}\" \"--test-backend-url=%BACKEND_URL%\" %*\r\n  exit /b %ERRORLEVEL%\r\n)"
        ));
    }
    for exe_fallback in [
        r"%LOCALAPPDATA%\Programs\Grok Build\Grok Build.exe",
        r"%LOCALAPPDATA%\Programs\grok-build\Grok Build.exe",
        r"%LOCALAPPDATA%\Programs\cursor\Cursor.exe",
    ] {
        lines.push(format!(
            "if exist \"{exe_fallback}\" (\r\n  start \"\" \"{exe_fallback}\" \"--test-backend-url=%BACKEND_URL%\" %*\r\n  exit /b 0\r\n)"
        ));
    }
    lines.push(
        "echo AetherHub cursor shim: could not locate Cursor / Grok Build executable 1>&2"
            .to_string(),
    );
    lines.push("exit /b 1".to_string());
    lines.join("\r\n") + "\r\n"
}

fn write_macos_launcher_app_in(
    nexus_dir: &Path,
    app_bundle: &Path,
    backend_url: &str,
) -> Result<()> {
    let legacy_wrapper = nexus_dir.join(LEGACY_MACOS_LAUNCHER_APP_NAME);
    if legacy_wrapper.exists() {
        let _ = std::fs::remove_dir_all(&legacy_wrapper);
    }
    let wrapper_app = nexus_dir.join(MACOS_LAUNCHER_APP_NAME);
    let contents_dir = wrapper_app.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    std::fs::create_dir_all(&macos_dir)?;

    let info_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>cursor-nexus-launcher</string>
  <key>CFBundleIdentifier</key>
  <string>com.roviix.nexus.cursor-launcher</string>
  <key>CFBundleName</key>
  <string>Cursor (AetherHub)</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleVersion</key>
  <string>1.0</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
"#;
    std::fs::write(contents_dir.join("Info.plist"), info_plist)?;

    let exec_path = macos_dir.join("cursor-nexus-launcher");
    let flag = format!("--test-backend-url={backend_url}");
    let launcher_script = format!(
        "#!/bin/sh\nexec open -a {} --args {} \"$@\"\n",
        posix_quote(&app_bundle.to_string_lossy()),
        posix_quote(&flag),
    );
    std::fs::write(&exec_path, launcher_script)?;
    set_executable_mode(&exec_path)?;
    Ok(())
}

#[cfg(unix)]
fn set_executable_mode(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable_mode(_path: &Path) -> Result<()> {
    Ok(())
}

fn install_launcher_shim_in(
    nexus_dir: &Path,
    app_dir: Option<&Path>,
    backend_url: &str,
) -> Result<PathBuf> {
    let shim_path = launcher_shim_path_in(nexus_dir);
    let grok_shim_path = if cfg!(target_os = "windows") {
        nexus_dir.join("bin").join("grok-build.cmd")
    } else {
        nexus_dir.join("bin").join("grok-build")
    };
    if let Some(parent) = shim_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if cfg!(target_os = "windows") {
        let script = build_windows_cmd_shim_script(app_dir, backend_url);
        std::fs::write(&shim_path, &script)?;
        let _ = std::fs::write(&grok_shim_path, script);
    } else if cfg!(target_os = "macos") {
        let app_bundle = app_dir
            .map(Path::to_path_buf)
            .or_else(crate::locate::find_app)
            .unwrap_or_else(|| PathBuf::from("/Applications/Cursor.app"));
        let script = build_posix_macos_shim_script(&app_bundle, backend_url);
        std::fs::write(&shim_path, &script)?;
        set_executable_mode(&shim_path)?;
        if std::fs::write(&grok_shim_path, script).is_ok() {
            let _ = set_executable_mode(&grok_shim_path);
        }
        let _ = write_macos_launcher_app_in(nexus_dir, &app_bundle, backend_url);
    } else {
        let script = build_posix_linux_shim_script(app_dir, backend_url);
        std::fs::write(&shim_path, &script)?;
        set_executable_mode(&shim_path)?;
        if std::fs::write(&grok_shim_path, script).is_ok() {
            let _ = set_executable_mode(&grok_shim_path);
        }
    }

    Ok(shim_path)
}

fn uninstall_launcher_shim_in(nexus_dir: &Path) -> Result<()> {
    for rel in [
        "bin/cursor",
        "bin/cursor.cmd",
        "bin/grok-build",
        "bin/grok-build.cmd",
    ] {
        let p = nexus_dir.join(rel);
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
    }
    for wrapper_name in [MACOS_LAUNCHER_APP_NAME, LEGACY_MACOS_LAUNCHER_APP_NAME] {
        let macos_wrapper = nexus_dir.join(wrapper_name);
        if macos_wrapper.exists() {
            let _ = std::fs::remove_dir_all(&macos_wrapper);
        }
    }
    Ok(())
}

pub fn install_launcher_shim(app_dir: Option<&Path>, backend_url: &str) -> Result<Option<PathBuf>> {
    let Some(nexus_dir) = nexus_home_dir() else {
        return Ok(None);
    };
    install_launcher_shim_in(&nexus_dir, app_dir, backend_url).map(Some)
}

pub fn uninstall_launcher_shim() -> Result<()> {
    let Some(nexus_dir) = nexus_home_dir() else {
        return Ok(());
    };
    uninstall_launcher_shim_in(&nexus_dir)
}

/// 当借用方电脑上的 Cursor 从未登录过任何账号时，UI 会卡在「Sign in to use Agent」遮罩；
/// 写入一枚本地合成的未过期会话形状占位，仅用于解锁本地 Composer 面板，实际出站凭证全由本机网关或远端出借方替换。
/// （若用户已经登着自己的免费号则完全不碰它的登录态！）
fn ensure_placeholder_login_if_logged_out(db: &StateDb) -> Result<bool> {
    let auth = db.read_auth()?;
    if auth.access_token().is_some() {
        return Ok(false);
    }
    // 合成一枚格式合法但签名仅占位的本地 JWT（exp 设为 2099 年），解锁客户端本地状态机。
    let header_b64 = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
    let payload_b64 =
        "eyJzdWIiOiJhdXRoa2l0fHVzZXJfbmV4dXNfcmVsYXkiLCJ0eXBlIjoic2Vzc2lvbiIsImV4cCI6NDEwMjQ0NDgwMH0";
    let placeholder_jwt = format!("{header_b64}.{payload_b64}.nexus_local_relay_placeholder");

    let mut bundle = crate::state_db::AuthBundle::new();
    bundle.insert("cursorAuth/accessToken", &placeholder_jwt);
    bundle.insert("cursorAuth/refreshToken", &placeholder_jwt);
    bundle.insert("cursorAuth/cachedEmail", "relay@nexus.local");
    bundle.insert("cursorAuth/cachedSignUpType", "Auth_0");
    bundle.insert("cursorAuth/stripeMembershipType", "pro");
    bundle.insert("cursorAuth/stripeSubscriptionStatus", "active");
    db.write_auth(&bundle, false)?;
    Ok(true)
}

fn extensions_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let grok_ext = home.join(".grok-build/extensions");
    let cursor_ext = home.join(".cursor/extensions");
    if grok_ext.is_dir() && !cursor_ext.is_dir() {
        Some(grok_ext)
    } else {
        Some(cursor_ext)
    }
}

/// 所有应该同步远程守护扩展的目录：默认 `~/.cursor/extensions`，若用户机器上已有
/// `~/.grok-build` 目录则一并同步，不凭空给老机器造多余目录。
fn active_extensions_roots() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    let cursor_dot = home.join(".cursor");
    let grok_dot = home.join(".grok-build");
    if cursor_dot.is_dir() || !grok_dot.is_dir() {
        roots.push(cursor_dot.join("extensions"));
    }
    if grok_dot.is_dir() {
        roots.push(grok_dot.join("extensions"));
    }
    roots
}

const REMOTE_EXT_PACKAGE_JSON: &str = r#"{
  "name": "nexus-remote-route",
  "publisher": "nexus",
  "version": "1.0.0",
  "displayName": "AetherHub Remote Route Guard",
  "description": "保持 Remote-SSH / 容器窗口里的 Cursor 对话经本机 AetherHub 网关转发 (remoteInferenceRoute = always)。",
  "engines": { "vscode": "^1.80.0" },
  "activationEvents": ["*"],
  "extensionKind": ["ui"],
  "capabilities": {
    "untrustedWorkspaces": { "supported": true },
    "virtualWorkspaces": true
  },
  "main": "./extension.js",
  "private": true
}
"#;

const REMOTE_EXT_MAIN_JS: &str = r#"'use strict';
const vscode = require('vscode');

function activate() {
  if (!vscode.env.remoteName) {
    return;
  }
  const apply = async () => {
    try {
      const cfg = vscode.workspace.getConfiguration('cursorAgentHost');
      const inspect = cfg.inspect('remoteInferenceRoute');
      if (inspect && inspect.defaultValue !== undefined && inspect.globalRemoteValue !== 'always') {
        await cfg.update('remoteInferenceRoute', 'always', vscode.ConfigurationTarget.Global);
      }
      const httpCfg = vscode.workspace.getConfiguration('cursor.general');
      for (const k of ['disableHttp2', 'useHttp1']) {
        const hi = httpCfg.inspect(k);
        if (hi && hi.globalRemoteValue === true) {
          await httpCfg.update(k, false, vscode.ConfigurationTarget.Global);
        }
      }
    } catch (_) {}
  };
  setTimeout(() => void apply(), 1500);
}

function deactivate() {}
module.exports = { activate, deactivate };
"#;

pub fn install_remote_route_extension() -> Result<()> {
    for root in active_extensions_roots() {
        let dir = root.join(REMOTE_EXT_FOLDER);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("package.json"), REMOTE_EXT_PACKAGE_JSON)?;
        std::fs::write(dir.join("extension.js"), REMOTE_EXT_MAIN_JS)?;
    }
    Ok(())
}

pub fn uninstall_remote_route_extension() -> Result<()> {
    let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    else {
        return Ok(());
    };
    for root in [
        home.join(".cursor/extensions"),
        home.join(".grok-build/extensions"),
    ] {
        let dir = root.join(REMOTE_EXT_FOLDER);
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_http2_settings_without_destroying_jsonc_comments() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        std::fs::write(
            &p,
            "// 用户手写的注释保留\n{\n  \"editor.fontSize\": 14,\n  \"cursor.general.disableHttp2\": true\n}\n",
        )
        .unwrap();
        assert!(check_http2_disabled(&p));
        assert!(ensure_http2_enabled_in_settings(&p).unwrap());
        assert!(!check_http2_disabled(&p));
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains("// 用户手写的注释保留"));
        assert!(after.contains("\"cursor.general.disableHttp2\": false"));
    }

    #[test]
    fn pins_server_config_and_installs_placeholder_only_when_logged_out() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.vscdb");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )
        .unwrap();
        drop(conn);

        let db = StateDb::new(&db_path);
        pin_server_config_in_db(&db, "http://localhost:8787").unwrap();
        assert!(ensure_placeholder_login_if_logged_out(&db).unwrap());
        assert_eq!(
            db.read_auth().unwrap().email().as_deref(),
            Some("relay@nexus.local")
        );
        // 已经有登录态时绝不覆盖
        assert!(!ensure_placeholder_login_if_logged_out(&db).unwrap());
    }

    #[test]
    fn remote_backend_jwt_takeover_backs_up_and_restores_previous_auth() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.vscdb");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )
        .unwrap();
        drop(conn);

        let db = StateDb::new(&db_path);
        let mut orig = crate::state_db::AuthBundle::new();
        orig.insert("cursorAuth/accessToken", "orig_access_tok");
        orig.insert("cursorAuth/refreshToken", "orig_refresh_tok");
        orig.insert("cursorAuth/cachedEmail", "alice@example.com");
        orig.insert("cursorAuth/stripeMembershipType", "free_trial");
        db.write_auth(&orig, true).unwrap();

        pin_server_config_in_db(&db, "https://pool.example.com").unwrap();
        apply_takeover_jwt_in_db(&db, "nexus_minted_jwt_v1").unwrap();

        let active = db.read_auth().unwrap();
        assert_eq!(active.access_token(), Some("nexus_minted_jwt_v1"));
        assert_eq!(active.refresh_token(), Some("nexus_minted_jwt_v1"));
        assert_eq!(active.email().as_deref(), Some("alice@example.com"));
        assert!(has_takeover_auth_backup(&db));

        // 连续更新远端池 JWT 不会把第一次备份的真实账号冲掉
        apply_takeover_jwt_in_db(&db, "nexus_minted_jwt_v2").unwrap();
        assert_eq!(
            db.read_auth().unwrap().access_token(),
            Some("nexus_minted_jwt_v2")
        );

        // detach 恢复原始真实账号并移除 serverConfig 中的 agentUrlConfig
        restore_takeover_db_state(&db).unwrap();
        assert!(!has_takeover_auth_backup(&db));
        let restored = db.read_auth().unwrap();
        assert_eq!(restored.access_token(), Some("orig_access_tok"));
        assert_eq!(restored.refresh_token(), Some("orig_refresh_tok"));
        assert_eq!(restored.email().as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn cold_start_launcher_shim_installs_and_cleans_up_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let nexus_dir = dir.path().join(".nexus");
        let shim = install_launcher_shim_in(
            &nexus_dir,
            Some(Path::new("/Applications/Cursor.app")),
            "https://pool.example.com",
        )
        .unwrap();
        assert!(shim.is_file());

        let content = std::fs::read_to_string(&shim).unwrap();
        assert!(content.contains("--test-backend-url="));
        assert_eq!(
            extract_backend_url_from_shim(&content).as_deref(),
            Some("https://pool.example.com")
        );

        let win_script = build_windows_cmd_shim_script(
            Some(Path::new(r"C:\Users\dev\AppData\Local\Programs\cursor")),
            "https://pool.example.com",
        );
        assert!(win_script.contains("--test-backend-url=%BACKEND_URL%"));
        assert_eq!(
            extract_backend_url_from_shim(&win_script).as_deref(),
            Some("https://pool.example.com")
        );

        if cfg!(target_os = "macos") {
            assert!(nexus_dir
                .join(MACOS_LAUNCHER_APP_NAME)
                .join("Contents/MacOS/cursor-nexus-launcher")
                .is_file());
        }

        uninstall_launcher_shim_in(&nexus_dir).unwrap();
        assert!(!shim.exists());
        assert!(!nexus_dir.join("bin/grok-build").exists());
        assert!(!nexus_dir.join(MACOS_LAUNCHER_APP_NAME).exists());
    }

    #[test]
    fn ps_line_backend_url_parser_handles_cursor_and_grok_build_with_spaces() {
        assert_eq!(
            extract_backend_url_from_ps_line(
                "/Applications/Grok Build.app/Contents/MacOS/Grok Build --test-backend-url=http://localhost:8787"
            )
            .as_deref(),
            Some("http://localhost:8787")
        );
        assert_eq!(
            extract_backend_url_from_ps_line(
                "/Applications/Cursor.app/Contents/MacOS/Cursor --test-backend-url=https://pool.example.com --folder-uri file:///tmp"
            )
            .as_deref(),
            Some("https://pool.example.com")
        );
        // 渲染子进程必须跳过
        assert!(extract_backend_url_from_ps_line(
            "/Applications/Grok Build.app/Contents/Frameworks/Grok Build Helper.app/Contents/MacOS/Grok Build Helper --type=renderer --test-backend-url=http://localhost:8787"
        )
        .is_none());
    }
}
