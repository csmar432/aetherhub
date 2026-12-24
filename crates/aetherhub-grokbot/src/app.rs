//! Grok Bot 客户端本体：装在哪、登没登录、拉起、优雅退出（macOS + Windows）。

use aetherhub_core::{AppError, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const GROK_BOT_APP: &str = "Grok Bot";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub installed: bool,
    /// `desktop-status.json` 里的 `signedIn`；文件不存在（从没启动过）为 `None`。
    pub signed_in: Option<bool>,
    pub app_version: Option<String>,
    /// 进程是否在跑（按 status 文件里的 pid 探一下）。
    pub running: bool,
}

pub fn home_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(p);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Grok Bot 的用户数据目录（Electron `userData`）。
pub fn user_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .join("Library/Application Support")
            .join(GROK_BOT_APP)
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
        let candidates = [
            appdata.join(GROK_BOT_APP),
            appdata.join("grok-bot"),
            appdata.join("GrokBot"),
        ];
        if let Some(found) = candidates
            .iter()
            .find(|d| d.join("sand-secrets.json").is_file() || d.join("Local State").is_file())
        {
            return found.clone();
        }
        if let Some(found) = candidates.iter().find(|d| d.is_dir()) {
            return found.clone();
        }
        appdata.join(GROK_BOT_APP)
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        home_dir().join(".config").join(GROK_BOT_APP)
    }
}

pub fn app_bundle_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let candidates = [
            PathBuf::from("/Applications/Grok Bot.app"),
            home_dir().join("Applications/Grok Bot.app"),
        ];
        return candidates.into_iter().find(|p| p.is_dir());
    }
    #[cfg(target_os = "windows")]
    {
        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"));
        let mut candidates = vec![
            local_app
                .join("Programs")
                .join(GROK_BOT_APP)
                .join("Grok Bot.exe"),
            local_app
                .join("Programs")
                .join("grok-bot")
                .join("Grok Bot.exe"),
            local_app
                .join("Programs")
                .join("grok-bot")
                .join("grok-bot.exe"),
            local_app
                .join("Programs")
                .join("GrokBot")
                .join("GrokBot.exe"),
            local_app.join(GROK_BOT_APP).join("Grok Bot.exe"),
            local_app.join("grok-bot").join("Grok Bot.exe"),
            local_app.join("grok-bot").join("grok-bot.exe"),
            local_app.join("GrokBot").join("GrokBot.exe"),
        ];
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            candidates.push(PathBuf::from(pf).join(GROK_BOT_APP).join("Grok Bot.exe"));
        }
        if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
            candidates.push(PathBuf::from(pf86).join(GROK_BOT_APP).join("Grok Bot.exe"));
        }
        return candidates.into_iter().find(|p| p.is_file());
    }
    #[allow(unreachable_code)]
    None
}

#[derive(Deserialize)]
struct DesktopStatusFile {
    pid: Option<u32>,
    #[serde(rename = "appVersion")]
    app_version: Option<String>,
    #[serde(rename = "signedIn")]
    signed_in: Option<bool>,
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                text.contains(&format!(",\"{pid}\","))
            }
            _ => false,
        }
    }
    #[cfg(all(not(unix), not(target_os = "windows")))]
    {
        let _ = pid;
        false
    }
}

#[cfg(target_os = "windows")]
fn grok_bot_image_running_win() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for image in ["Grok Bot.exe", "GrokBot.exe", "grok-bot.exe"] {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(o) = out {
            if o.status.success() {
                let text = String::from_utf8_lossy(&o.stdout);
                if text
                    .to_ascii_lowercase()
                    .contains(&format!("\"{}\"", image.to_ascii_lowercase()))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn status() -> AppStatus {
    let installed = app_bundle_path().is_some();
    let raw = std::fs::read_to_string(user_data_dir().join("desktop-status.json")).ok();
    let parsed: Option<DesktopStatusFile> = raw.and_then(|r| serde_json::from_str(&r).ok());
    let running = parsed
        .as_ref()
        .and_then(|p| p.pid)
        .map(pid_alive)
        .unwrap_or(false);
    #[cfg(target_os = "windows")]
    let running = running || grok_bot_image_running_win();
    AppStatus {
        installed,
        signed_in: parsed.as_ref().and_then(|p| p.signed_in),
        app_version: parsed.and_then(|p| p.app_version),
        running,
    }
}

/// 退出 Grok Bot，并等到主进程结束。没在跑就是成功。
///
/// 写 `sand-secrets.json` 必须等它退出之后：进程退出前会把内存里的旧账号表写回磁盘。
pub fn quit_if_running() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if !status().running {
            return Ok(());
        }
        let out = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", r#"tell application "Grok Bot" to quit"#])
            .output()?;
        if !out.status.success() && status().running {
            return Err(AppError::new(
                aetherhub_core::ErrorCode::CursorNotFound,
                "没能退出 Grok Bot。",
            )
            .with_hint("先手动退出 Grok Bot，再切一次。"));
        }
        for _ in 0..40 {
            if !status().running {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        return Err(AppError::new(
            aetherhub_core::ErrorCode::CursorNotFound,
            "Grok Bot 还没退出。",
        )
        .with_hint("先手动退出 Grok Bot，再切一次。"));
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if !status().running {
            return Ok(());
        }
        for image in ["Grok Bot.exe", "GrokBot.exe", "grok-bot.exe"] {
            let _ = std::process::Command::new("taskkill")
                .args(["/IM", image, "/T"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        for _ in 0..25 {
            if !status().running {
                std::thread::sleep(std::time::Duration::from_millis(250));
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // Electron 托盘常驻时普通 WM_CLOSE 可能只隐藏窗口，兜底强制结束进程树。
        for image in ["Grok Bot.exe", "GrokBot.exe", "grok-bot.exe"] {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/IM", image, "/T"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        for _ in 0..15 {
            if !status().running {
                std::thread::sleep(std::time::Duration::from_millis(250));
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        return Err(AppError::new(
            aetherhub_core::ErrorCode::CursorNotFound,
            "Grok Bot 还没退出。",
        )
        .with_hint("先在任务管理器或系统托盘手动退出 Grok Bot，再切一次。"));
    }
    #[allow(unreachable_code)]
    {
        let _ = status();
        Err(AppError::unsupported_platform("退出 Grok Bot"))
    }
}

/// 拉起 Grok Bot（已在跑就只是前置窗口）。
pub fn launch() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/open")
            .args(["-a", GROK_BOT_APP])
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        return Err(AppError::new(
            aetherhub_core::ErrorCode::CursorNotFound,
            "没找到 Grok Bot 应用。",
        )
        .with_hint("到 x.ai/bot 下载并登录一个有额度的账号。"));
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let Some(exe) = app_bundle_path() else {
            return Err(AppError::new(
                aetherhub_core::ErrorCode::CursorNotFound,
                "没找到 Grok Bot 应用。",
            )
            .with_hint("到 x.ai/bot 下载安装 Windows 版 Grok Bot 并登录一个有额度的账号。"));
        };
        std::process::Command::new(&exe)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| {
                AppError::new(
                    aetherhub_core::ErrorCode::CursorNotFound,
                    format!("拉起 Grok Bot 失败：{e}"),
                )
            })?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err(AppError::unsupported_platform("拉起 Grok Bot"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_never_panics_without_the_app() {
        let s = status();
        // 只要求形状合法；有没有装看机器。
        let _ = s.installed;
    }
}
