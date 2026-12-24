//! 找到这台机器上的 Cursor / Grok Build：用户目录、状态库、机器码文件、应用本体、版本。
//!
//! 2026-11-30 起 Cursor 桌面端正式更名为 **Grok Build**（Build 3.32+）：
//! - 原地升级的用户通常仍沿用旧版 `Cursor` 数据目录与 `Cursor.app`（或升级为 `Grok Build.app`）；
//! - 全新安装的用户则会落到 `Grok Build.app` / `Grok Build.exe` 与 `Grok Build` 数据目录。
//!
//! 全部路径集中在这一个结构里，别处不许再拼路径。理由很实际：测试要能把整套指到
//! 临时目录，用户探测失败时要能手工指定一个目录，两件事都只需要换一次 `CursorPaths`。

use aetherhub_core::{AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Windows 可执行文件名候选（新品牌优先，旧品牌兜底）。
pub const WINDOWS_EXE_NAMES: [&str; 4] = [
    "Grok Build.exe",
    "grok-build.exe",
    "GrokBuild.exe",
    "Cursor.exe",
];

/// Linux 可执行文件名候选。
pub const LINUX_BIN_NAMES: [&str; 5] =
    ["grok-build", "Grok Build", "grokbuild", "cursor", "Cursor"];

/// Cursor / Grok Build 在本机的一整套路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorPaths {
    /// `~/Library/Application Support/Cursor` 或 `Grok Build`（macOS）。下面几项都由它派生。
    pub user_dir: PathBuf,
    /// 登录态库。
    pub state_db: PathBuf,
    /// 机器码所在的 JSON。
    pub storage_json: PathBuf,
    /// `<user_dir>/machineid`，单独一个文件，内容是 UUID。
    pub machine_id_file: PathBuf,
    /// 应用本体（macOS 是 .app 目录）。找不到时为 `None`——不影响读写登录态，
    /// 只影响「启动编辑器」。
    pub app: Option<PathBuf>,
}

impl CursorPaths {
    /// 按平台默认位置探测。`CURSOR_USER_DIR` 环境变量可覆盖（测试与排障用）。
    pub fn detect() -> Result<Self> {
        let app = find_app();
        let user_dir = match std::env::var_os("CURSOR_USER_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => default_user_dir(app.as_deref())?,
        };
        let mut paths = Self::from_user_dir_with_app(user_dir, app);
        if std::env::var_os("CURSOR_USER_DIR").is_some() {
            paths.user_dir = normalize_user_dir(&paths.user_dir);
        }
        Ok(paths)
    }

    /// 用户手工指定目录时走这条。
    pub fn from_user_dir(user_dir: impl Into<PathBuf>) -> Self {
        Self::from_user_dir_with_app(user_dir, find_app())
    }

    fn from_user_dir_with_app(user_dir: impl Into<PathBuf>, app: Option<PathBuf>) -> Self {
        let user_dir = normalize_user_dir(user_dir.into());
        let state_db = match std::env::var_os("CURSOR_STATE_DB") {
            Some(p) => PathBuf::from(p),
            None => user_dir.join("User/globalStorage/state.vscdb"),
        };
        Self {
            storage_json: user_dir.join("User/globalStorage/storage.json"),
            machine_id_file: user_dir.join("machineid"),
            state_db,
            user_dir,
            app,
        }
    }

    /// 用用户在设置里指定的安装目录覆盖自动探测的结果。
    ///
    /// 数据目录和安装目录是两件事：Windows 上前者恒在 `%APPDATA%\Cursor`（或 `Grok Build`），
    /// 后者却可能被装到任意盘符。探不到安装目录只影响「启动」和 Sand，不影响读写登录态，
    /// 所以这里是可选覆盖而不是必填项。空字符串 = 回到自动探测。
    ///
    /// **填错了不算填了。** 以前这里照单全收，于是随手写个盘符也能让界面上那枚
    /// 「未检测到」熄灭 —— 用户以为指对了，启动和 Sand 到用的时候才失败，
    /// 而且失败的地方离设置页很远。现在只认里面真有 Cursor / Grok Build 的目录，
    /// 填错就退回自动探测的结果（通常是 `None`），界面照旧说没找到。
    pub fn with_app_override(mut self, app: Option<&str>) -> Self {
        let explicit = app.map(str::trim).filter(|s| !s.is_empty());
        if let Some(dir) = explicit {
            let dir = normalize_app_dir(dir);
            if is_cursor_install(&dir) {
                self.app = Some(dir);
            }
        }
        self
    }

    /// 状态库在不在。不在 = Cursor / Grok Build 没装或从没登录过。
    pub fn state_db_exists(&self) -> bool {
        self.state_db.is_file()
    }

    pub fn require_state_db(&self) -> Result<&Path> {
        if self.state_db_exists() {
            Ok(&self.state_db)
        } else {
            Err(AppError::new(
                ErrorCode::CursorNotFound,
                format!(
                    "没找到 Cursor / Grok Build 状态库：{}",
                    self.state_db.display()
                ),
            )
            .with_hint(
                "确认 Cursor（或 Grok Build）已安装并至少登录过一次，或在设置里手动指定数据目录。",
            ))
        }
    }

    /// 从 `product.json` 读版本号。读不到返回 `None`——版本只用于「未在此版本验证过」
    /// 这类提示，缺了不该挡住任何操作。
    pub fn version(&self) -> Option<String> {
        version_in(self.app.as_deref()?)
    }

    /// 从 `product.json` 读注册的自定义深链协议名（如 `"cursor"` 或 `"grok-build"`）。
    ///
    /// 热切发 `://cursorAuth?route=login` 用它：新装 Grok Build 的 `urlProtocol` 可能已改为
    /// `grok-build`，硬写 `cursor://` 会打不开或落进旧残留客户端。
    pub fn url_protocol(&self) -> Option<String> {
        url_protocol_in(self.app.as_deref()?)
    }

    /// bundle 里的 `product.json`。读版本用它；权限预检也拿它当「能不能改本体」的探针——
    /// 每个版本都有、又不是被 Sand 改写的那几个文件。
    pub fn product_json(&self) -> Option<PathBuf> {
        product_json_in(self.app.as_ref()?)
    }
}

/// `product.json` 在这个安装目录里的位置。macOS 是 bundle 布局，Windows / Linux 是安装目录布局。
pub(crate) fn product_json_in(app: &Path) -> Option<PathBuf> {
    [
        app.join("Contents/Resources/app/product.json"), // macOS bundle
        app.join("resources/app/product.json"),          // Windows / Linux 安装目录
    ]
    .into_iter()
    .find(|p| p.is_file())
}

pub(crate) fn version_in(app: &Path) -> Option<String> {
    let product = product_json_in(app)?;
    let raw = std::fs::read_to_string(product).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    json.get("version")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 从指定安装目录的 `product.json` 读取并校验 RFC 3986 URL scheme。
pub(crate) fn url_protocol_in(app: &Path) -> Option<String> {
    let product = product_json_in(app)?;
    let raw = std::fs::read_to_string(product).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let proto = json.get("urlProtocol")?.as_str()?.trim();
    is_valid_url_scheme(proto).then(|| proto.to_string())
}

pub(crate) fn is_valid_url_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// 在安装目录里定位 Windows 可执行文件。
pub(crate) fn windows_exe_in(dir: &Path) -> Option<PathBuf> {
    WINDOWS_EXE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

/// 在安装目录里定位 Linux 可执行文件。
pub(crate) fn linux_bin_in(dir: &Path) -> Option<PathBuf> {
    LINUX_BIN_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

/// 这个目录里是不是一个 Cursor / Grok Build 安装。
///
/// 两个标志物任一命中就算：`product.json`（版本号和 Sand 补丁读它）或平台的可执行本体
/// （Windows 的 `Grok Build.exe` / `Cursor.exe`、macOS bundle 里的 `Contents/MacOS`）。
/// 两个都找是因为它们各自对应一件事 —— 打补丁要前者，启动要后者，便携版少一个也还有用。
///
/// **不能只看目录存不存在。** 卸载后 `%LOCALAPPDATA%\Programs\cursor` 常留一个空壳，
/// 那时「探到了」比「没探到」更坏：界面说一切正常，启动却静静地失败。
pub fn is_cursor_install(dir: &Path) -> bool {
    product_json_in(dir).is_some()
        || windows_exe_in(dir).is_some()
        || dir.join("Contents/MacOS").is_dir()
}

/// 把用户填的安装路径收成真正的安装目录。
///
/// Windows 上常见两种填法：指到 `Cursor.exe` / `Grok Build.exe` 本身，或指到它底下某一层
/// （`resources`、`D:\cursor\_`）。这两种目录本身都过不了 [`is_cursor_install`]，但往上走一两级就是。
/// 收进来再判，比让人自己猜该填哪一层完整。
pub fn normalize_app_dir(raw: impl AsRef<Path>) -> PathBuf {
    let p = raw.as_ref().to_path_buf();
    let start = if p.is_file() {
        p.parent().map(Path::to_path_buf).unwrap_or(p)
    } else {
        p
    };
    let mut cur = start.clone();
    for _ in 0..5 {
        if is_cursor_install(&cur) {
            return cur;
        }
        match cur.parent() {
            Some(parent) if parent != cur.as_path() => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    start
}

/// 把用户填的数据目录收成用户根目录（里面有 `User/globalStorage/state.vscdb` 的那一层）。
///
/// 设置页的文件夹选择器很容易点进 `User` 或 `globalStorage`。那两层都有文件，看起来像对的，
/// 但切号读写的是再往上一层。能认出就收上去，认不出原样留下——假路径（测试）不能被「纠正」。
pub fn normalize_user_dir(raw: impl AsRef<Path>) -> PathBuf {
    let p = raw.as_ref().to_path_buf();
    if looks_like_user_dir(&p) {
        return p;
    }
    if looks_like_user_dir(p.parent().unwrap_or(&p)) {
        return p.parent().unwrap().to_path_buf();
    }
    if p.join("state.vscdb").is_file() {
        if let Some(root) = p.parent().and_then(|u| u.parent()) {
            if looks_like_user_dir(root) {
                return root.to_path_buf();
            }
        }
    }
    p
}

fn looks_like_user_dir(dir: &Path) -> bool {
    dir.join("User/globalStorage/state.vscdb").is_file()
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            AppError::new(ErrorCode::CursorNotFound, "读不到当前用户的主目录。")
                .with_hint("在设置里手动指定 Cursor 数据目录。")
        })
}

/// 状态库最近活跃时间：同时看 `state.vscdb` 与 `state.vscdb-wal` 的 mtime。
///
/// SQLite WAL 模式下日常写入先落 `-wal`，主库文件的 mtime 可能停在上次 checkpoint；
/// 只看主库会把正在活跃使用的那个目录判成旧的。
fn state_db_activity_time(user_dir: &Path) -> Option<SystemTime> {
    let db = user_dir.join("User/globalStorage/state.vscdb");
    if !db.is_file() {
        return None;
    }
    let db_mtime = std::fs::metadata(&db).and_then(|m| m.modified()).ok();
    let wal = user_dir.join("User/globalStorage/state.vscdb-wal");
    let wal_mtime = std::fs::metadata(&wal).and_then(|m| m.modified()).ok();
    match (db_mtime, wal_mtime) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => Some(SystemTime::UNIX_EPOCH),
    }
}

/// 在多个候选数据目录中挑出当前真正生效的那一个。
///
/// 规则：
/// 1. 有 `state.vscdb` 的目录优先；若新旧目录都有状态库（例如旧版残留 + 新装 Grok Build），
///    选最近写入（含 `-wal`）的那一份；
/// 2. 都没有状态库（刚装好还没登录过）：若已探到的安装本体是 Grok Build，或磁盘上已建好
///    `Grok Build` 目录而没有 `Cursor` 目录，选 `Grok Build`；其余兜底回 `Cursor`。
fn select_best_user_dir(candidates: &[PathBuf], detected_app: Option<&Path>) -> PathBuf {
    let best_with_db = candidates
        .iter()
        .filter_map(|dir| state_db_activity_time(dir).map(|t| (t, dir)))
        .max_by(|(ta, _), (tb, _)| ta.cmp(tb))
        .map(|(_, dir)| dir.clone());

    if let Some(active) = best_with_db {
        return active;
    }

    let app_is_grok_build = detected_app
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains("grok"));

    if app_is_grok_build {
        if let Some(grok_dir) = candidates.iter().find(|d| {
            d.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().contains("grok"))
        }) {
            return grok_dir.clone();
        }
    }

    if let Some(existing_dir) = candidates.iter().find(|d| d.is_dir()) {
        return existing_dir.clone();
    }

    candidates
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("Cursor"))
}

fn default_user_dir(detected_app: Option<&Path>) -> Result<PathBuf> {
    let candidates = if cfg!(target_os = "macos") {
        let base = home_dir()?.join("Library/Application Support");
        vec![base.join("Cursor"), base.join("Grok Build")]
    } else if cfg!(target_os = "windows") {
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or(home_dir()?.join("AppData/Roaming"));
        vec![appdata.join("Cursor"), appdata.join("Grok Build")]
    } else {
        let cfg = home_dir()?.join(".config");
        vec![
            cfg.join("Cursor"),
            cfg.join("Grok Build"),
            cfg.join("grok-build"),
        ]
    };
    Ok(select_best_user_dir(&candidates, detected_app))
}

fn parse_version_tuple(raw: &str) -> (u32, u32, u32) {
    let core = raw.split('-').next().unwrap_or(raw);
    let mut parts = core.split('.').map(|s| s.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// 找应用本体。兼顾 `Grok Build` 与 `Cursor` 两种包名。
///
/// 若机器上同时残留旧版 `Cursor.app` 与新版 `Grok Build.app`，按 `product.json` 的版本号选更新的；
/// 版本相同或读不到版本时，候选列表里排在前面的 `Grok Build` 优先。
pub(crate) fn find_app() -> Option<PathBuf> {
    // 排障用的后门，照单全收（只要路径在）：设置页那一格要挡住填错的，这里不挡 ——
    // 会去设这个环境变量的人正是想强行指一个不合常规布局的目录。
    if let Some(explicit) = std::env::var_os("CURSOR_APP_PATH") {
        let p = PathBuf::from(explicit);
        return p.exists().then_some(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/Applications/Grok Build.app"));
        candidates.push(PathBuf::from("/Applications/Cursor.app"));
        if let Some(h) = &home {
            candidates.push(h.join("Applications/Grok Build.app"));
            candidates.push(h.join("Applications/Cursor.app"));
        }
    } else if cfg!(target_os = "windows") {
        // 目录名大小写在这里无所谓（NTFS 不区分），但盘符和 Program Files 的位置
        // 必须问环境变量：中文系统、非 C 盘安装、32/64 位两个 Program Files 都存在，
        // 写死 `C:\Program Files` 会漏掉一大片。
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            candidates.push(local.join("Programs/Grok Build"));
            candidates.push(local.join("Programs/grok-build"));
            candidates.push(local.join("Programs/cursor"));
        }
        for key in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(key) {
                let dir = PathBuf::from(dir);
                candidates.push(dir.join("Grok Build"));
                candidates.push(dir.join("grok-build"));
                candidates.push(dir.join("cursor"));
            }
        }
        // Scoop / 便携版的常见落点。探不到也不报错，用户还能在设置里手填。
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let profile = PathBuf::from(profile);
            candidates.push(profile.join("scoop/apps/grok-build/current"));
            candidates.push(profile.join("scoop/apps/cursor/current"));
            candidates.push(profile.join("AppData/Local/Grok Build"));
            candidates.push(profile.join("AppData/Local/grok-build"));
            candidates.push(profile.join("AppData/Local/cursor"));
        }
    } else {
        candidates.push(PathBuf::from("/usr/share/grok-build"));
        candidates.push(PathBuf::from("/opt/grok-build"));
        candidates.push(PathBuf::from("/opt/Grok Build"));
        candidates.push(PathBuf::from("/usr/share/cursor"));
        candidates.push(PathBuf::from("/opt/cursor"));
    }

    pick_best_app_install(candidates)
}

fn pick_best_app_install(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    let valid: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|p| is_cursor_install(p))
        .collect();
    if valid.len() <= 1 {
        return valid.into_iter().next();
    }
    // 多个安装同时存在时，选 product.json 版本号最高的；版本相同时保留候选先后次序（Grok Build 在前）。
    let mut best_idx = 0usize;
    let mut best_ver = version_in(&valid[0]).map(|v| parse_version_tuple(&v));
    for (idx, path) in valid.iter().enumerate().skip(1) {
        let ver = version_in(path).map(|v| parse_version_tuple(&v));
        if ver > best_ver {
            best_idx = idx;
            best_ver = ver;
        }
    }
    valid.into_iter().nth(best_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_every_path_from_the_user_dir() {
        let p = CursorPaths::from_user_dir("/tmp/fake-cursor");
        assert!(p.state_db.ends_with("User/globalStorage/state.vscdb"));
        assert!(p.storage_json.ends_with("User/globalStorage/storage.json"));
        assert!(p.machine_id_file.ends_with("machineid"));
        assert!(p.state_db.starts_with("/tmp/fake-cursor"));
    }

    #[test]
    fn missing_state_db_reports_cursor_not_found_with_a_next_step() {
        let p = CursorPaths::from_user_dir("/tmp/definitely-not-here-9f3a");
        assert!(!p.state_db_exists());
        let err = p.require_state_db().unwrap_err();
        assert_eq!(err.code, ErrorCode::CursorNotFound);
        assert!(err.hint.unwrap().contains("手动指定"));
    }

    #[test]
    fn existing_state_db_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let p = CursorPaths::from_user_dir(dir.path());
        std::fs::create_dir_all(p.state_db.parent().unwrap()).unwrap();
        std::fs::write(&p.state_db, b"").unwrap();
        assert!(p.state_db_exists());
        assert!(p.require_state_db().is_ok());
    }

    #[test]
    fn version_is_none_when_product_json_is_absent() {
        let mut p = CursorPaths::from_user_dir("/tmp/fake-cursor");
        p.app = Some(PathBuf::from("/tmp/definitely-not-here-9f3a"));
        assert!(p.version().is_none());
    }

    /// 造一个 Windows 布局的安装目录：`Cursor.exe` + `resources/app/product.json`。
    fn windows_install(root: &Path, version: &str) -> PathBuf {
        let app = root.join("cursor");
        let res = app.join("resources/app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(
            res.join("product.json"),
            format!(r#"{{"version":"{version}"}}"#),
        )
        .unwrap();
        std::fs::write(app.join("Cursor.exe"), b"MZ").unwrap();
        app
    }

    #[test]
    fn an_explicit_app_override_wins_over_detection() {
        let dir = tempfile::tempdir().unwrap();
        let app = windows_install(dir.path(), "3.19.13");
        let p = CursorPaths::from_user_dir("/tmp/fake-cursor")
            .with_app_override(Some(app.to_str().unwrap()));
        assert_eq!(p.app.as_deref(), Some(app.as_path()));
    }

    /// Windows 实测：用户把装在别处的 Cursor 填进设置里，填错一级也照单全收，
    /// 界面上那枚「未检测到」就熄了 —— 直到启动 Cursor 或打 Sand 补丁时才失败。
    #[test]
    fn an_app_override_that_holds_no_cursor_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("not-cursor");
        std::fs::create_dir_all(&empty).unwrap();
        let detected = CursorPaths::from_user_dir("/tmp/fake-cursor").app;
        for bad in [empty.to_str().unwrap(), "/tmp/definitely-not-here-9f3a"] {
            let p = CursorPaths::from_user_dir("/tmp/fake-cursor").with_app_override(Some(bad));
            assert_eq!(p.app, detected, "目录里没有 Cursor，不该当成指对了：{bad}");
        }
    }

    #[test]
    fn an_install_is_recognised_by_product_json_or_the_executable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_cursor_install(&windows_install(dir.path(), "3.19.13")));

        // 只有可执行本体的便携版也算：启动得了，只是打不了补丁。
        let portable = dir.path().join("portable");
        std::fs::create_dir_all(&portable).unwrap();
        std::fs::write(portable.join("Cursor.exe"), b"MZ").unwrap();
        assert!(is_cursor_install(&portable));

        // 卸载后留下的空壳不算 —— 这正是「只看目录在不在」会误判的那一种。
        let shell = dir.path().join("leftover");
        std::fs::create_dir_all(shell.join("resources")).unwrap();
        assert!(!is_cursor_install(&shell));
    }

    #[test]
    fn a_blank_app_override_falls_back_to_detection() {
        let detected = CursorPaths::from_user_dir("/tmp/fake-cursor").app;
        for blank in [None, Some(""), Some("   ")] {
            let p = CursorPaths::from_user_dir("/tmp/fake-cursor").with_app_override(blank);
            assert_eq!(p.app, detected, "空值不该把探测结果抹掉：{blank:?}");
        }
    }

    #[test]
    fn version_reads_from_a_windows_style_install() {
        // Windows / Linux 的安装目录里是 `resources/app`，没有 `Contents/`。
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("cursor");
        let res = app.join("resources/app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(res.join("product.json"), r#"{"version":"3.18.25"}"#).unwrap();
        let mut p = CursorPaths::from_user_dir(dir.path());
        p.app = Some(app);
        assert_eq!(p.version().as_deref(), Some("3.18.25"));
    }

    #[test]
    fn version_reads_from_a_macos_style_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Cursor.app");
        let res = app.join("Contents/Resources/app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(res.join("product.json"), r#"{"version":"3.18.9"}"#).unwrap();
        let mut p = CursorPaths::from_user_dir(dir.path());
        p.app = Some(app);
        assert_eq!(p.version().as_deref(), Some("3.18.9"));
    }

    #[test]
    fn normalize_app_dir_walks_up_from_an_inner_folder_or_the_exe() {
        let dir = tempfile::tempdir().unwrap();
        let app = windows_install(dir.path(), "3.19.13");
        assert_eq!(normalize_app_dir(app.join("Cursor.exe")), app);
        assert_eq!(normalize_app_dir(app.join("resources")), app);
        assert_eq!(normalize_app_dir(&app), app);
        // 对不上的路径原样留下，别「纠正」成某个碰巧存在的祖先。
        let elsewhere = dir.path().join("other");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(normalize_app_dir(&elsewhere), elsewhere);
    }

    #[test]
    fn normalize_user_dir_walks_up_from_user_or_globalstorage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Cursor");
        let db = root.join("User/globalStorage/state.vscdb");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, b"").unwrap();
        assert_eq!(normalize_user_dir(&root), root);
        assert_eq!(normalize_user_dir(root.join("User")), root);
        assert_eq!(normalize_user_dir(root.join("User/globalStorage")), root);
        assert_eq!(CursorPaths::from_user_dir(root.join("User")).user_dir, root);
    }

    #[test]
    fn grok_build_executables_and_url_protocol_are_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let gb_win = dir.path().join("Grok Build");
        let res = gb_win.join("resources/app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(
            res.join("product.json"),
            r#"{"version":"3.32.0","urlProtocol":"grok-build"}"#,
        )
        .unwrap();
        std::fs::write(gb_win.join("Grok Build.exe"), b"MZ").unwrap();

        assert!(is_cursor_install(&gb_win));
        assert_eq!(normalize_app_dir(gb_win.join("Grok Build.exe")), gb_win);

        let mut p = CursorPaths::from_user_dir(dir.path());
        p.app = Some(gb_win.clone());
        assert_eq!(p.version().as_deref(), Some("3.32.0"));
        assert_eq!(p.url_protocol().as_deref(), Some("grok-build"));

        // 非法 scheme 字符一律拒收，防止命令注入或坏深链。
        std::fs::write(
            res.join("product.json"),
            r#"{"version":"3.32.0","urlProtocol":"grok build;rm"}"#,
        )
        .unwrap();
        assert!(p.url_protocol().is_none());
    }

    #[test]
    fn pick_best_app_install_prefers_newer_grok_build_over_stale_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let old_cursor = windows_install(dir.path(), "3.27.22");
        let new_grok = dir.path().join("Grok Build");
        let res = new_grok.join("resources/app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(res.join("product.json"), r#"{"version":"3.32.1"}"#).unwrap();
        std::fs::write(new_grok.join("Grok Build.exe"), b"MZ").unwrap();

        assert_eq!(
            pick_best_app_install(vec![old_cursor.clone(), new_grok.clone()]),
            Some(new_grok.clone())
        );
        assert_eq!(
            pick_best_app_install(vec![new_grok.clone(), old_cursor]),
            Some(new_grok)
        );
    }

    #[test]
    fn select_best_user_dir_prefers_most_recently_updated_state_db_or_wal() {
        let dir = tempfile::tempdir().unwrap();
        let cursor_user = dir.path().join("Cursor");
        let grok_user = dir.path().join("Grok Build");

        // 只有 Grok Build 安装且两边都没登录过时，优先选 Grok Build 数据目录
        let fake_grok_app = PathBuf::from("/Applications/Grok Build.app");
        assert_eq!(
            select_best_user_dir(
                &[cursor_user.clone(), grok_user.clone()],
                Some(&fake_grok_app)
            ),
            grok_user
        );

        // 原地升级：Cursor 目录里有 state.vscdb，Grok Build 目录为空 → 必须保住旧状态库
        let cursor_db = cursor_user.join("User/globalStorage/state.vscdb");
        std::fs::create_dir_all(cursor_db.parent().unwrap()).unwrap();
        std::fs::write(&cursor_db, b"sqlite").unwrap();
        std::fs::create_dir_all(&grok_user).unwrap();
        assert_eq!(
            select_best_user_dir(
                &[cursor_user.clone(), grok_user.clone()],
                Some(&fake_grok_app)
            ),
            cursor_user
        );

        // 两边都有 state.vscdb，且 Grok Build 的 -wal 更新 → 选更活跃的那边
        std::thread::sleep(std::time::Duration::from_millis(20));
        let grok_db = grok_user.join("User/globalStorage/state.vscdb");
        let grok_wal = grok_user.join("User/globalStorage/state.vscdb-wal");
        std::fs::create_dir_all(grok_db.parent().unwrap()).unwrap();
        std::fs::write(&grok_db, b"sqlite").unwrap();
        std::fs::write(&grok_wal, b"wal").unwrap();
        assert_eq!(
            select_best_user_dir(&[cursor_user, grok_user.clone()], Some(&fake_grok_app)),
            grok_user
        );
    }
}
