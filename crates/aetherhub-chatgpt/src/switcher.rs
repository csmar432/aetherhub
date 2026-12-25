//! Codex CLI / Codex Desktop 本机切号器（对抗审计加固版）：
//!
//! - **进程内互斥锁 + CLI 锁文件避让**：同一时刻只允许一个切号 / 还原事务，杜绝并发交错与临时文件碰撞；
//! - **严格账号状态与续期闸门**：拒绝 `dead` / `needs_login` 账号；强制刷新遇致命鉴权失败绝不回落旧票；
//! - **一号一固定三元组机器码**：`installation_id` + Codex Desktop `executor_installation_id` + `.profile` 持久化绑定；
//! - **全事务多文件回滚（零裂脑）**：写入 `auth.json` 与 3 个机器码文件前捕获原始字节，任一步失败立即回滚；
//! - **安全原子写**：符号链接穿透解析、`O_CREAT|O_EXCL` + `0o600`（无权限窗口）、随机 nonce 临时文件、失败自动清理、备份目录 `0o700`、Windows 重命名重试；
//! - **出厂原始快照永久保护 & 精确还原**：记录各文件是否原本存在并保留原始字节，若原快照文件丢失则显式报错，绝不产生裂脑状态。

use crate::model::ChatGptStatus;
use crate::service::ChatGptService;
use aetherhub_core::{AppError, ChatGptAccountId, ErrorCode, Result};
use aetherhub_store::keys::ChatGptSecret;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

const SETTING_ORIGINAL_SNAPSHOT: &str = "codex_switch/original_snapshot";
const SETTING_DEVICE_PREFIX: &str = "codex_switch/device/";
const MAX_BACKUPS: usize = 20;
const CODEX_OAUTH_ISSUER: &str = "https://auth.openai.com";
const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

fn default_true() -> bool {
    true
}

/// 绑定到单个 ChatGPT 账号的固定机器码三元组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexDeviceIds {
    pub installation_id: String,
    pub executor_installation_id: String,
    pub executor_profile_id: String,
    pub created_at: String,
}

impl CodexDeviceIds {
    pub fn generate() -> Self {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into());
        Self {
            installation_id: Uuid::new_v4().to_string(),
            executor_installation_id: Uuid::new_v4().to_string(),
            executor_profile_id: Uuid::new_v4().to_string(),
            created_at: now,
        }
    }
}

/// 首次切号前永久保存的出厂原始快照（记录每个文件原本是否存在 + 原始备份目录）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OriginalSnapshot {
    #[serde(default)]
    auth_existed: bool,
    #[serde(default)]
    installation_id_existed: bool,
    #[serde(default)]
    executor_id_existed: bool,
    #[serde(default)]
    executor_profile_existed: bool,
    installation_id: Option<String>,
    executor_installation_id: Option<String>,
    executor_profile_id: Option<String>,
    #[serde(default)]
    global_state_installation_id: Option<String>,
    auth_backup_path: Option<String>,
    #[serde(default)]
    backup_dir: Option<String>,
    captured_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSwitchStatus {
    pub codex_home: String,
    pub active_account_ref: Option<String>,
    pub active_email: Option<String>,
    pub current_installation_id: Option<String>,
    pub has_original_backup: bool,
    pub backup_count: usize,
    pub codex_desktop_running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSwitchOptions {
    /// 强制刷新一次 OAuth Token（默认 false：剩余不足 24h 时自动刷新）。
    #[serde(default)]
    pub force_refresh: bool,
    /// 为当前账号重新生成并固定一套全新机器码（默认 false：复用本号已固定的机器码）。
    #[serde(default)]
    pub rotate_device_id: bool,
    /// 切号后清理 `~/.codex/models_cache.json`，防止 Plus / Pro 套餐模型缓存串用。
    #[serde(default = "default_true")]
    pub clear_models_cache: bool,
    /// 冷切模式（默认开启，与 Cursor 切号一致）：切号前优雅关闭运行中的 Codex / ChatGPT 桌面端，写入完成后自动重启。
    #[serde(default = "default_true")]
    pub auto_restart_desktop: bool,
}

impl Default for CodexSwitchOptions {
    fn default() -> Self {
        Self {
            force_refresh: false,
            rotate_device_id: false,
            clear_models_cache: true,
            auto_restart_desktop: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSwitchOutcome {
    pub account_id: String,
    pub email: Option<String>,
    pub account_ref: String,
    pub refreshed_token: bool,
    pub device_ids: CodexDeviceIds,
    pub device_rotated: bool,
    pub backup_path: Option<String>,
    pub models_cache_cleared: bool,
    pub codex_desktop_running: bool,
    pub desktop_restarted: bool,
    pub warning: Option<String>,
}

/// Codex 切号涉及的本机目录布局（支持单测注入临时目录）。
#[derive(Debug, Clone)]
pub struct CodexPaths {
    pub codex_home: PathBuf,
    pub app_support_dir: Option<PathBuf>,
    pub backup_root: PathBuf,
}

impl CodexPaths {
    pub fn detect(backup_root: PathBuf) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| AppError::invalid("找不到用户主目录（HOME / USERPROFILE）。"))?;

        let codex_home = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));

        let app_support_dir = detect_codex_app_support(&home);

        Ok(Self {
            codex_home,
            app_support_dir,
            backup_root,
        })
    }

    fn auth_json(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    fn auth_lock(&self) -> PathBuf {
        self.codex_home.join("auth.json.lock")
    }

    fn installation_id_file(&self) -> PathBuf {
        self.codex_home.join("installation_id")
    }

    fn models_cache_file(&self) -> PathBuf {
        self.codex_home.join("models_cache.json")
    }

    fn global_state_file(&self) -> PathBuf {
        self.codex_home.join(".codex-global-state.json")
    }

    fn executor_id_file(&self) -> Option<PathBuf> {
        self.app_support_dir
            .as_ref()
            .map(|d| d.join(".codex-tpp-local-executor-installation-id"))
    }

    fn executor_profile_file(&self) -> Option<PathBuf> {
        self.app_support_dir
            .as_ref()
            .map(|d| d.join(".codex-tpp-local-executor-installation-id.profile"))
    }
}

fn detect_codex_app_support(home: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let dir = home.join("Library/Application Support/Codex");
        dir.is_dir().then_some(dir)
    }
    #[cfg(target_os = "windows")]
    {
        let dir = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
            .join("Codex");
        dir.is_dir().then_some(dir)
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let dir = base.join("Codex");
        dir.is_dir().then_some(dir)
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 若目标是符号链接，则解析真实目标路径，避免 `rename` 覆盖并破坏用户的符号链接。
fn resolve_write_target(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(fs::canonicalize(path)?),
        _ => Ok(path.to_path_buf()),
    }
}

/// 安全原子写：
/// - 若 `path` 为符号链接，写向其指向的真实目标；
/// - 使用随机 UUID 后缀 + `create_new(true)` + Unix `mode(0o600)`（零权限 TOCTOU 窗口）；
/// - 任何错误自动清理 `.tmp`，绝不遗留明文凭证；
/// - Windows 遇短暂文件共享锁自动退避重试。
fn atomic_write_secret(path: &Path, content: &[u8]) -> Result<()> {
    let target = resolve_write_target(path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let nonce = Uuid::new_v4().simple().to_string();
    let tmp_name = format!(
        ".{}.nexus.{}.{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        std::process::id(),
        &nonce[..12]
    );
    let tmp = target.with_file_name(tmp_name);

    let write_res: std::io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    let mut last_err = None;
    for attempt in 0..3 {
        match fs::rename(&tmp, &target) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap().into())
}

/// 事务化多文件写入：任一步失败时将已修改的文件回滚至写入前精确字节（原本不存在则删除）。
struct TransactionalWrites {
    originals: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl TransactionalWrites {
    fn new() -> Self {
        Self {
            originals: Vec::new(),
        }
    }

    fn write(&mut self, path: &Path, content: &[u8]) -> Result<()> {
        let prev = fs::read(path).ok();
        let res = atomic_write_secret(path, content);
        if res.is_ok() {
            self.originals.push((path.to_path_buf(), prev));
        }
        res
    }

    fn remove_if_exists(&mut self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let prev = fs::read(path).ok();
        fs::remove_file(path)?;
        self.originals.push((path.to_path_buf(), prev));
        Ok(())
    }

    fn rollback(self) {
        for (path, prev) in self.originals.into_iter().rev() {
            match prev {
                Some(bytes) => {
                    let _ = atomic_write_secret(&path, &bytes);
                }
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

fn decode_jwt_email(token: &str) -> Option<String> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            v.pointer("/https:~1~1api.openai.com~1profile/email")
                .and_then(Value::as_str)
        })
        .map(str::to_string)
}

fn read_active_auth_meta(auth_path: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = fs::read_to_string(auth_path) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return (None, None);
    };
    let tokens = v.get("tokens").unwrap_or(&v);
    let account_ref = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let email = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_email)
        .or_else(|| {
            tokens
                .get("access_token")
                .and_then(Value::as_str)
                .and_then(decode_jwt_email)
        });
    (account_ref, email)
}

fn read_existing_auth_extras(auth_path: &Path) -> (Value, Option<String>) {
    let Ok(raw) = fs::read_to_string(auth_path) else {
        return (Value::Null, None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return (Value::Null, None);
    };
    let api_key = v.get("OPENAI_API_KEY").cloned().unwrap_or(Value::Null);
    let last_refresh = v
        .get("last_refresh")
        .and_then(Value::as_str)
        .map(str::to_string);
    (api_key, last_refresh)
}

fn sanitize_path_tag(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or("empty")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    if cleaned.is_empty() {
        "empty".into()
    } else {
        cleaned
    }
}

fn is_codex_desktop_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        let aperitif = std::process::Command::new("/usr/bin/pgrep")
            .args(["-x", "Codex (Aperitif)"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let chatgpt = std::process::Command::new("/usr/bin/pgrep")
            .args(["-x", "ChatGPT"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        aperitif || chatgpt
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("tasklist")
            .args(["/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).lines().any(|line| {
                line.split(',')
                    .next()
                    .map(|c| {
                        let name = c.trim().trim_matches('"');
                        name.eq_ignore_ascii_case("codex.exe")
                            || name.eq_ignore_ascii_case("chatgpt.exe")
                    })
                    .unwrap_or(false)
            }),
            _ => false,
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        std::process::Command::new("pgrep")
            .args(["-x", "codex"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// 优雅关闭运行中的 Codex / ChatGPT 桌面端（冷切前必须等进程完全落盘退出，防止覆盖新凭证）。
async fn quit_codex_desktop_graceful() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        for bundle_id in ["com.openai.codex", "com.openai.chat"] {
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args([
                    "-e",
                    &format!("tell application id \"{bundle_id}\" to quit"),
                ])
                .output();
        }
        // 等待优雅退出（最多 8 秒）
        for _ in 0..40 {
            if !is_codex_desktop_running() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        // 仍未退出则发 SIGTERM
        let _ = std::process::Command::new("/usr/bin/pkill")
            .args(["-TERM", "-x", "ChatGPT"])
            .output();
        let _ = std::process::Command::new("/usr/bin/pkill")
            .args(["-TERM", "-x", "Codex (Aperitif)"])
            .output();
        for _ in 0..15 {
            if !is_codex_desktop_running() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(
            AppError::invalid("ChatGPT / Codex 桌面端未能优雅退出，为防止并发覆盖凭证已中止冷切。")
                .with_hint("请先手动按 ⌘Q 退出 ChatGPT / Codex 桌面端后再重试。"),
        )
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for exe in ["Codex.exe", "ChatGPT.exe"] {
            let _ = std::process::Command::new("taskkill")
                .args(["/IM", exe])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        for _ in 0..40 {
            if !is_codex_desktop_running() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(
            AppError::invalid("Codex / ChatGPT 桌面端未能优雅退出，已中止冷切。")
                .with_hint("请先手动关闭 Codex / ChatGPT 窗口后再重试。"),
        )
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = std::process::Command::new("pkill")
            .args(["-TERM", "-x", "codex"])
            .output();
        for _ in 0..20 {
            if !is_codex_desktop_running() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Ok(())
    }
}

/// 重新拉起 Codex / ChatGPT 桌面端（冷切完成后自动恢复窗口）。
fn launch_codex_desktop() -> bool {
    #[cfg(target_os = "macos")]
    {
        for bundle_id in ["com.openai.codex", "com.openai.chat"] {
            if std::process::Command::new("/usr/bin/open")
                .args(["-b", bundle_id])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
            {
                return true;
            }
        }
        for app in ["/Applications/ChatGPT.app", "/Applications/Codex.app"] {
            if Path::new(app).is_dir()
                && std::process::Command::new("/usr/bin/open")
                    .args(["-a", app])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default();
        for cand in [
            local.join("Programs").join("Codex").join("Codex.exe"),
            local.join("Programs").join("ChatGPT").join("ChatGPT.exe"),
        ] {
            if cand.is_file()
                && std::process::Command::new(&cand)
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
                    .is_ok()
            {
                return true;
            }
        }
        false
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        false
    }
}

/// 读取 `.codex-global-state.json` 当前的 `electron-local-remote-control-installation-id`。
fn read_global_state_installation_id(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("electron-local-remote-control-installation-id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 更新或移除 `.codex-global-state.json` 中的 `electron-local-remote-control-installation-id`（不动其他字段）。
fn patch_global_state_installation_id_opt(
    path: &Path,
    installation_id: Option<&str>,
) -> Result<Option<Vec<u8>>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object_mut() else {
        return Ok(None);
    };
    match installation_id {
        Some(id) => {
            obj.insert(
                "electron-local-remote-control-installation-id".into(),
                json!(id),
            );
        }
        None => {
            if obj
                .remove("electron-local-remote-control-installation-id")
                .is_none()
            {
                return Ok(None);
            }
        }
    }
    Ok(Some(serde_json::to_vec(&val)?))
}

/// 更新 `.codex-global-state.json` 中的 `electron-local-remote-control-installation-id`（不动其他字段）。
fn patch_global_state_installation_id(
    path: &Path,
    installation_id: &str,
) -> Result<Option<Vec<u8>>> {
    patch_global_state_installation_id_opt(path, Some(installation_id))
}

/// 若 `~/.codex/auth.json.lock` 刚在 1 秒内被 Codex CLI 触碰，短暂退让避免与 CLI 续期碰撞。
async fn wait_if_cli_lock_hot(lock_path: &Path) {
    for _ in 0..6 {
        let hot = fs::metadata(lock_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|e| e < std::time::Duration::from_millis(800));
        if !hot {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

fn device_setting_key(id: &ChatGptAccountId) -> String {
    format!("{SETTING_DEVICE_PREFIX}{}", id.as_str())
}

fn prune_old_backups(root: &Path) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() || p.file_name().and_then(|n| n.to_str()) == Some("original") {
                return None;
            }
            let m = e.metadata().ok()?.modified().ok()?;
            Some((m, p))
        })
        .collect();
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old) in dirs.into_iter().skip(MAX_BACKUPS) {
        let _ = fs::remove_dir_all(old);
    }
}

fn count_backups(root: &Path) -> usize {
    let Ok(rd) = fs::read_dir(root) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let p = e.path();
            p.is_dir() && p.file_name().and_then(|n| n.to_str()) != Some("original")
        })
        .count()
}

fn snapshot_current_files(paths: &CodexPaths, target_dir: &Path) -> Result<Option<PathBuf>> {
    let auth = paths.auth_json();
    let inst = paths.installation_id_file();
    let exec = paths.executor_id_file().filter(|p| p.exists());
    let prof = paths.executor_profile_file().filter(|p| p.exists());
    if !auth.exists() && !inst.exists() && exec.is_none() && prof.is_none() {
        return Ok(None);
    }
    ensure_private_dir(&paths.backup_root)?;
    ensure_private_dir(target_dir)?;
    if auth.exists() {
        let bytes = fs::read(&auth)?;
        atomic_write_secret(&target_dir.join("auth.json"), &bytes)?;
    }
    if inst.exists() {
        let bytes = fs::read(&inst)?;
        atomic_write_secret(&target_dir.join("installation_id"), &bytes)?;
    }
    if let Some(p) = exec {
        let bytes = fs::read(&p)?;
        atomic_write_secret(&target_dir.join("executor_installation_id"), &bytes)?;
    }
    if let Some(p) = prof {
        let bytes = fs::read(&p)?;
        atomic_write_secret(&target_dir.join("executor_profile_id"), &bytes)?;
    }
    Ok(Some(target_dir.to_path_buf()))
}

fn is_fatal_auth_error(err: &AppError) -> bool {
    matches!(
        err.code,
        ErrorCode::Unauthorized | ErrorCode::SecretMissing | ErrorCode::InvalidInput
    )
}

impl ChatGptService {
    /// 读取本机 Codex CLI / Desktop 当前激活账号与机器码状态。
    pub fn codex_switch_status(&self, paths: &CodexPaths) -> Result<CodexSwitchStatus> {
        let (active_account_ref, active_email) = read_active_auth_meta(&paths.auth_json());
        let current_installation_id = read_trimmed(&paths.installation_id_file());
        let snap = aetherhub_store::settings::get_or::<Option<OriginalSnapshot>>(
            &self.repo_db(),
            SETTING_ORIGINAL_SNAPSHOT,
            None,
        );
        let has_original_backup = match snap {
            Some(ref s) if s.auth_existed => s
                .auth_backup_path
                .as_deref()
                .map(|p| Path::new(p).exists())
                .unwrap_or(false),
            Some(_) => true,
            None => false,
        };
        Ok(CodexSwitchStatus {
            codex_home: paths.codex_home.display().to_string(),
            active_account_ref,
            active_email,
            current_installation_id,
            has_original_backup,
            backup_count: count_backups(&paths.backup_root),
            codex_desktop_running: is_codex_desktop_running(),
        })
    }

    /// 查看某个账号当前绑定的固定机器码三元组（若尚未分配则返回 `None`）。
    pub fn codex_device_ids(&self, id: &ChatGptAccountId) -> Result<Option<CodexDeviceIds>> {
        Ok(aetherhub_store::settings::get_or::<Option<CodexDeviceIds>>(
            &self.repo_db(),
            &device_setting_key(id),
            None,
        ))
    }

    /// 确保首次切号前已留存原始出厂快照（在进程互斥锁内调用，永不覆盖）。
    fn ensure_original_snapshot(&self, paths: &CodexPaths) -> Result<()> {
        let db = self.repo_db();
        if aetherhub_store::settings::get_or::<Option<OriginalSnapshot>>(
            &db,
            SETTING_ORIGINAL_SNAPSHOT,
            None,
        )
        .is_some()
        {
            return Ok(());
        }
        let orig_dir = paths.backup_root.join("original");
        let auth_existed = paths.auth_json().exists();
        let installation_id_existed = paths.installation_id_file().exists();
        let executor_id_existed = paths.executor_id_file().is_some_and(|p| p.exists());
        let executor_profile_existed = paths.executor_profile_file().is_some_and(|p| p.exists());
        let saved = snapshot_current_files(paths, &orig_dir)?;
        let snap = OriginalSnapshot {
            auth_existed,
            installation_id_existed,
            executor_id_existed,
            executor_profile_existed,
            installation_id: read_trimmed(&paths.installation_id_file()),
            executor_installation_id: paths.executor_id_file().and_then(|p| read_trimmed(&p)),
            executor_profile_id: paths.executor_profile_file().and_then(|p| read_trimmed(&p)),
            global_state_installation_id: read_global_state_installation_id(
                &paths.global_state_file(),
            ),
            auth_backup_path: saved
                .as_ref()
                .map(|d| d.join("auth.json"))
                .filter(|p| p.exists())
                .map(|p| p.display().to_string()),
            backup_dir: saved.map(|d| d.display().to_string()),
            captured_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into()),
        };
        aetherhub_store::settings::set(&db, SETTING_ORIGINAL_SNAPSHOT, &snap)?;
        Ok(())
    }

    /// 读取或预生成该账号专属的固定机器码（不提前落库，等事务写盘成功后再持久化，防止回滚后 DB 漂移）。
    fn prepare_account_device_ids(
        &self,
        id: &ChatGptAccountId,
        rotate: bool,
    ) -> (CodexDeviceIds, bool) {
        let db = self.repo_db();
        let key = device_setting_key(id);
        if !rotate {
            if let Some(existing) =
                aetherhub_store::settings::get_or::<Option<CodexDeviceIds>>(&db, &key, None)
            {
                return (existing, false);
            }
        }
        (CodexDeviceIds::generate(), true)
    }

    fn persist_account_device_ids(
        &self,
        id: &ChatGptAccountId,
        device_ids: &CodexDeviceIds,
    ) -> Result<()> {
        let db = self.repo_db();
        let key = device_setting_key(id);
        aetherhub_store::settings::set(&db, &key, device_ids)
    }

    /// 完备且谨慎地将本机 Codex CLI / Desktop 切换到指定 ChatGPT 账号。
    pub async fn switch_codex_account(
        &self,
        id: &ChatGptAccountId,
        paths: &CodexPaths,
        opts: CodexSwitchOptions,
    ) -> Result<CodexSwitchOutcome> {
        // 0. 进程内互斥锁 + 短暂避让 CLI auth.json.lock
        let switch_lock = self.codex_switch_lock();
        let _guard = switch_lock.lock().await;
        wait_if_cli_lock_hot(&paths.auth_lock()).await;

        let account = self.get(id)?;
        if account.status != ChatGptStatus::Active {
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "该 ChatGPT 账号当前处于失效或待重新授权状态，禁止切到本机 Codex。",
            )
            .with_hint("请先重新授权或刷新该账号。"));
        }
        if !account.enabled {
            return Err(AppError::invalid(
                "该账号已暂停，请先在页脚启用后再切到本机 Codex。",
            ));
        }

        let mut warnings: Vec<String> = Vec::new();

        // 1. 切前刷新 Token：致命失败直接中止；仅暂时网络错误且旧票仍有效时才告警回落
        let before_access = self
            .repo_secret(id, ChatGptSecret::Access)?
            .map(|s| s.expose().to_string());
        let access_secret = if opts.force_refresh {
            match self.force_refresh_token(id).await {
                Ok(t) => t,
                Err(err) if is_fatal_auth_error(&err) => return Err(err),
                Err(err) => match self.fresh_access_cached(id)? {
                    Some(fallback) => {
                        warnings.push(format!(
                            "强制刷新暂时失败（{err}），已使用当前仍有效的缓存 Token 完成切号"
                        ));
                        fallback
                    }
                    None => return Err(err),
                },
            }
        } else {
            self.access_token(id).await?
        };
        let refreshed_token = before_access.as_deref() != Some(access_secret.expose());

        let refresh_secret = self.repo_secret(id, ChatGptSecret::Refresh)?;
        let id_token_secret = self.repo_secret(id, ChatGptSecret::IdToken)?;

        // 1.5 冷切核心：先确认 Token 可用后，再优雅关闭正在运行的 ChatGPT / Codex 桌面端（防止写入后被旧进程覆盖）
        let was_desktop_running = is_codex_desktop_running();
        if was_desktop_running && opts.auto_restart_desktop {
            quit_codex_desktop_graceful().await?;
            // 进程退出后再多给 300ms 让文件系统锁完全释放
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            wait_if_cli_lock_hot(&paths.auth_lock()).await;
        }

        // 2. 留存出厂原始快照 + 本次切号前滚动备份（0o700 + 消毒路径 + 随机 nonce）
        self.ensure_original_snapshot(paths)?;
        let (prev_ref, _) = read_active_auth_meta(&paths.auth_json());
        let (existing_api_key, existing_last_refresh) =
            read_existing_auth_extras(&paths.auth_json());
        let ts = OffsetDateTime::now_utc().unix_timestamp();
        let nonce = &Uuid::new_v4().simple().to_string()[..6];
        let tag = sanitize_path_tag(prev_ref.as_deref());
        let backup_dir = paths.backup_root.join(format!("{ts}-{nonce}-{tag}"));
        let backup_path =
            snapshot_current_files(paths, &backup_dir)?.map(|p| p.display().to_string());
        prune_old_backups(&paths.backup_root);

        // 3. 准备该账号专属的固定机器码三元组（事务写盘成功后才落库）
        let (device_ids, device_rotated) =
            self.prepare_account_device_ids(id, opts.rotate_device_id);

        // 4. 构造官方 Codex CLI / Desktop 完整 auth.json（含 oauth_provenance，保留已有 OPENAI_API_KEY）
        let now_rfc3339 = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into());
        let same_account = prev_ref
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(&account.account_ref));
        let last_refresh_val = if refreshed_token {
            now_rfc3339
        } else if same_account {
            existing_last_refresh.unwrap_or_else(|| account.updated_at.clone())
        } else {
            account.updated_at.clone()
        };
        let mut tokens_obj = serde_json::Map::new();
        tokens_obj.insert(
            "id_token".into(),
            json!(id_token_secret.as_ref().map(|s| s.expose()).unwrap_or("")),
        );
        tokens_obj.insert("access_token".into(), json!(access_secret.expose()));
        if let Some(ref rt) = refresh_secret {
            tokens_obj.insert("refresh_token".into(), json!(rt.expose()));
        }
        tokens_obj.insert(
            "oauth_provenance".into(),
            json!({
                "issuer": CODEX_OAUTH_ISSUER,
                "client_id": CODEX_OAUTH_CLIENT_ID,
            }),
        );
        tokens_obj.insert("account_id".into(), json!(account.account_ref));

        let auth_payload = json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": existing_api_key,
            "tokens": Value::Object(tokens_obj),
            "last_refresh": last_refresh_val,
        });
        let auth_bytes = serde_json::to_vec_pretty(&auth_payload)?;
        let patched_global_state = patch_global_state_installation_id(
            &paths.global_state_file(),
            &device_ids.installation_id,
        )?;

        // 5. 事务化写入 5 个目标：任一步失败立即回滚，杜绝串码/裂脑
        let mut tx = TransactionalWrites::new();
        let write_all_res = (|| -> Result<()> {
            tx.write(&paths.auth_json(), &auth_bytes)?;
            tx.write(
                &paths.installation_id_file(),
                device_ids.installation_id.as_bytes(),
            )?;
            if let Some(exec_file) = paths.executor_id_file() {
                tx.write(
                    &exec_file,
                    format!("{}\n", device_ids.executor_installation_id).as_bytes(),
                )?;
            }
            if let Some(prof_file) = paths.executor_profile_file() {
                tx.write(
                    &prof_file,
                    format!("{}\n", device_ids.executor_profile_id).as_bytes(),
                )?;
            }
            if let Some(ref gs_bytes) = patched_global_state {
                tx.write(&paths.global_state_file(), gs_bytes)?;
            }
            Ok(())
        })();
        if let Err(err) = write_all_res {
            tx.rollback();
            // 若刚刚关闭了桌面端但写入失败，尽量把桌面端拉起恢复现场
            if was_desktop_running && opts.auto_restart_desktop {
                let _ = launch_codex_desktop();
            }
            return Err(err);
        }

        // 5.5 事务写盘成功后才把新生成的机器码持久化到数据库，杜绝回滚时 DB 与磁盘裂脑
        if device_rotated {
            self.persist_account_device_ids(id, &device_ids)?;
        }

        // 6. 清理过期套餐模型缓存（绝不动 config.toml / sessions / sqlite）
        let mut models_cache_cleared = false;
        if opts.clear_models_cache {
            let cache = paths.models_cache_file();
            if cache.exists() && fs::remove_file(&cache).is_ok() {
                models_cache_cleared = true;
            }
        }

        // 7. 冷切收尾：自动重新拉起 ChatGPT / Codex 桌面端
        let mut desktop_restarted = false;
        if was_desktop_running && opts.auto_restart_desktop {
            desktop_restarted = launch_codex_desktop();
            if !desktop_restarted {
                warnings.push(
                    "已切号并关闭旧进程，但未能自动拉起桌面端，请手动打开 ChatGPT / Codex。".into(),
                );
            }
        } else if was_desktop_running {
            warnings.push(
                "检测到 Codex 桌面端正在运行：请按 ⌘Q 重启 ChatGPT / Codex 桌面端使新号生效。"
                    .into(),
            );
        }

        Ok(CodexSwitchOutcome {
            account_id: account.id.as_str().to_string(),
            email: account.email,
            account_ref: account.account_ref,
            refreshed_token,
            device_ids,
            device_rotated,
            backup_path,
            models_cache_cleared,
            codex_desktop_running: was_desktop_running,
            desktop_restarted,
            warning: (!warnings.is_empty()).then(|| warnings.join("；")),
        })
    }

    /// 一键还原首次切号前的原始 `auth.json` 与原始机器码（冷切停桌面端 + 全事务 + 还原 global_state 键）。
    pub async fn restore_codex_original(&self, paths: &CodexPaths) -> Result<CodexSwitchStatus> {
        let switch_lock = self.codex_switch_lock();
        let _guard = switch_lock.lock().await;
        wait_if_cli_lock_hot(&paths.auth_lock()).await;

        let db = self.repo_db();
        let snap = aetherhub_store::settings::get_or::<Option<OriginalSnapshot>>(
            &db,
            SETTING_ORIGINAL_SNAPSHOT,
            None,
        )
        .ok_or_else(|| AppError::invalid("尚未找到切号前的原始快照，无需还原。"))?;

        let orig_dir = snap
            .backup_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.backup_root.join("original"));

        // 预检：如果原文件存在但原始备份已被删除，直接报错，绝不半还原造成裂脑
        let auth_bytes = if snap.auth_existed {
            let src = snap
                .auth_backup_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| orig_dir.join("auth.json"));
            if !src.exists() {
                return Err(AppError::invalid(format!(
                    "原始 auth.json 备份文件已丢失（{}），为避免凭证与机器码错配已中止还原。",
                    src.display()
                )));
            }
            Some(fs::read(&src)?)
        } else {
            None
        };

        let inst_bytes = if snap.installation_id_existed {
            let raw_file = orig_dir.join("installation_id");
            if raw_file.exists() {
                Some(fs::read(&raw_file)?)
            } else {
                snap.installation_id.as_ref().map(|s| s.as_bytes().to_vec())
            }
        } else {
            None
        };

        let exec_bytes = if snap.executor_id_existed {
            let raw_file = orig_dir.join("executor_installation_id");
            if raw_file.exists() {
                Some(fs::read(&raw_file)?)
            } else {
                snap.executor_installation_id
                    .as_ref()
                    .map(|s| format!("{s}\n").into_bytes())
            }
        } else {
            None
        };

        let prof_bytes = if snap.executor_profile_existed {
            let raw_file = orig_dir.join("executor_profile_id");
            if raw_file.exists() {
                Some(fs::read(&raw_file)?)
            } else {
                snap.executor_profile_id
                    .as_ref()
                    .map(|s| format!("{s}\n").into_bytes())
            }
        } else {
            None
        };

        // 冷切保护：还原前先优雅退出正在运行的 Codex / ChatGPT 桌面端，防止旧进程写回覆盖还原结果
        let was_desktop_running = is_codex_desktop_running();
        if was_desktop_running {
            quit_codex_desktop_graceful().await?;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            wait_if_cli_lock_hot(&paths.auth_lock()).await;
        }

        let restore_gs_id: Option<String> =
            snap.global_state_installation_id.clone().or_else(|| {
                inst_bytes
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });

        let mut tx = TransactionalWrites::new();
        let res = (|| -> Result<()> {
            match auth_bytes {
                Some(ref b) => tx.write(&paths.auth_json(), b)?,
                None => tx.remove_if_exists(&paths.auth_json())?,
            }
            match inst_bytes {
                Some(ref b) => tx.write(&paths.installation_id_file(), b)?,
                None => tx.remove_if_exists(&paths.installation_id_file())?,
            }
            if let Some(gs_bytes) = patch_global_state_installation_id_opt(
                &paths.global_state_file(),
                restore_gs_id.as_deref(),
            )? {
                tx.write(&paths.global_state_file(), &gs_bytes)?;
            }
            if let Some(exec_file) = paths.executor_id_file() {
                match exec_bytes {
                    Some(ref b) => tx.write(&exec_file, b)?,
                    None => tx.remove_if_exists(&exec_file)?,
                }
            }
            if let Some(prof_file) = paths.executor_profile_file() {
                match prof_bytes {
                    Some(ref b) => tx.write(&prof_file, b)?,
                    None => tx.remove_if_exists(&prof_file)?,
                }
            }
            Ok(())
        })();
        if let Err(err) = res {
            tx.rollback();
            if was_desktop_running {
                let _ = launch_codex_desktop();
            }
            return Err(err);
        }

        let cache = paths.models_cache_file();
        if cache.exists() {
            let _ = fs::remove_file(&cache);
        }
        if was_desktop_running {
            let _ = launch_codex_desktop();
        }
        self.codex_switch_status(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::TokenSet;
    use aetherhub_core::Secret;
    use aetherhub_store::{Db, MemorySecrets};
    use std::sync::Arc;
    use tempfile::tempdir;

    fn make_jwt(email: &str, account_id: &str, exp: i64) -> String {
        use base64::Engine;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = json!({
            "email": email,
            "exp": exp,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": "pro",
                "chatgpt_user_id": "user-test-1"
            }
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&body).unwrap());
        format!("{header}.{payload}.sig")
    }

    #[tokio::test]
    async fn switch_pins_unique_device_id_per_account_and_restores_original() {
        let tmp = tempdir().unwrap();
        let codex_home = tmp.path().join("codex");
        let app_support = tmp.path().join("app_support");
        let backup_root = tmp.path().join("backups");
        fs::create_dir_all(&codex_home).unwrap();
        fs::create_dir_all(&app_support).unwrap();

        fs::write(codex_home.join("installation_id"), "orig-cli-id").unwrap();
        fs::write(
            app_support.join(".codex-tpp-local-executor-installation-id"),
            "orig-exec-id\n",
        )
        .unwrap();
        fs::write(
            app_support.join(".codex-tpp-local-executor-installation-id.profile"),
            "orig-prof-id\n",
        )
        .unwrap();
        fs::write(
            codex_home.join("auth.json"),
            r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":"sk-keep-me","tokens":{"account_id":"../../evil"}}"#,
        )
        .unwrap();
        fs::write(codex_home.join("models_cache.json"), r#"{"stale":true}"#).unwrap();

        let paths = CodexPaths {
            codex_home: codex_home.clone(),
            app_support_dir: Some(app_support.clone()),
            backup_root: backup_root.clone(),
        };

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = ChatGptService::new(db, secrets);
        let far_exp = OffsetDateTime::now_utc().unix_timestamp() + 86400 * 10;
        let far_dt = OffsetDateTime::from_unix_timestamp(far_exp).unwrap();

        let a = svc
            .add_tokens(
                TokenSet {
                    access_token: Secret::new(make_jwt("a@example.com", "acct-a", far_exp)),
                    refresh_token: Some(Secret::new("rt-a")),
                    id_token: Some(Secret::new(make_jwt("a@example.com", "acct-a", far_exp))),
                    expires_at: far_dt,
                },
                None,
            )
            .unwrap()
            .account;
        let b = svc
            .add_tokens(
                TokenSet {
                    access_token: Secret::new(make_jwt("b@example.com", "acct-b", far_exp)),
                    refresh_token: Some(Secret::new("rt-b")),
                    id_token: Some(Secret::new(make_jwt("b@example.com", "acct-b", far_exp))),
                    expires_at: far_dt,
                },
                None,
            )
            .unwrap()
            .account;

        let test_opts = CodexSwitchOptions {
            auto_restart_desktop: false,
            ..CodexSwitchOptions::default()
        };

        // 1. Switch to A -> pins A's unique device IDs, preserves OPENAI_API_KEY, sanitizes "../../evil" backup path
        let out_a1 = svc
            .switch_codex_account(&a.id, &paths, test_opts.clone())
            .await
            .unwrap();
        assert_eq!(out_a1.account_ref, "acct-a");
        assert!(out_a1.device_rotated);
        assert!(out_a1.models_cache_cleared);
        assert!(out_a1
            .backup_path
            .as_deref()
            .unwrap()
            .starts_with(backup_root.to_str().unwrap()));
        let auth_val: Value =
            serde_json::from_str(&fs::read_to_string(codex_home.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth_val["OPENAI_API_KEY"], "sk-keep-me");
        assert_eq!(
            auth_val["tokens"]["oauth_provenance"]["issuer"],
            CODEX_OAUTH_ISSUER
        );

        // 2. Concurrent switches A & B -> serialized cleanly by codex_switch_lock (zero split-brain)
        let (r1, r2) = tokio::join!(
            svc.switch_codex_account(&b.id, &paths, test_opts.clone()),
            svc.switch_codex_account(&a.id, &paths, test_opts.clone()),
        );
        let out_b = r1.unwrap();
        let out_a2 = r2.unwrap();
        assert_ne!(
            out_b.device_ids.installation_id,
            out_a1.device_ids.installation_id
        );
        assert_eq!(
            out_a2.device_ids.installation_id,
            out_a1.device_ids.installation_id
        );
        let (active_ref, _) = read_active_auth_meta(&codex_home.join("auth.json"));
        let active_inst = read_trimmed(&codex_home.join("installation_id")).unwrap();
        if active_ref.as_deref() == Some("acct-a") {
            assert_eq!(active_inst, out_a1.device_ids.installation_id);
        } else {
            assert_eq!(active_inst, out_b.device_ids.installation_id);
        }

        // 3. Disabled / Dead accounts are rejected upfront
        svc.set_enabled(&b.id, false).unwrap();
        assert!(svc
            .switch_codex_account(&b.id, &paths, test_opts.clone())
            .await
            .is_err());

        // 4. Restore original -> brings back factory auth.json + original 3 IDs
        let restored = svc.restore_codex_original(&paths).await.unwrap();
        assert_eq!(restored.active_account_ref.as_deref(), Some("../../evil"));
        assert_eq!(
            restored.current_installation_id.as_deref(),
            Some("orig-cli-id")
        );
        assert_eq!(
            read_trimmed(&app_support.join(".codex-tpp-local-executor-installation-id")).as_deref(),
            Some("orig-exec-id")
        );
    }

    #[tokio::test]
    async fn restore_removes_files_when_factory_empty_and_errors_if_backup_deleted() {
        let tmp = tempdir().unwrap();
        let codex_home = tmp.path().join("codex");
        let backup_root = tmp.path().join("backups");
        fs::create_dir_all(&codex_home).unwrap();

        let paths = CodexPaths {
            codex_home: codex_home.clone(),
            app_support_dir: None,
            backup_root: backup_root.clone(),
        };

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = ChatGptService::new(db, secrets);
        let far_exp = OffsetDateTime::now_utc().unix_timestamp() + 86400 * 10;
        let far_dt = OffsetDateTime::from_unix_timestamp(far_exp).unwrap();

        let a = svc
            .add_tokens(
                TokenSet {
                    access_token: Secret::new(make_jwt("a@example.com", "acct-a", far_exp)),
                    refresh_token: Some(Secret::new("rt-a")),
                    id_token: None,
                    expires_at: far_dt,
                },
                None,
            )
            .unwrap()
            .account;

        // Factory state had NO auth.json and NO installation_id
        svc.switch_codex_account(
            &a.id,
            &paths,
            CodexSwitchOptions {
                auto_restart_desktop: false,
                ..CodexSwitchOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(codex_home.join("auth.json").exists());
        assert!(codex_home.join("installation_id").exists());

        // Restore removes both files cleanly
        let st = svc.restore_codex_original(&paths).await.unwrap();
        assert!(!codex_home.join("auth.json").exists());
        assert!(!codex_home.join("installation_id").exists());
        assert!(st.active_account_ref.is_none());
    }
}
