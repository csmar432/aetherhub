//! 本地备份：一个目录（默认 `~/.aetherhub/backups`）下的整库快照与加密迁移包。
//!
//! 一份明文快照就是一个完整的 `nexus.db` 副本 —— 账号、凭证、切号本、登录态备份、设置、游乐场
//! —— 拷到另一台机器上还原就是搬家。**它是凭证文件**：目录 0700、文件 0600，界面上也要把
//! 这句话说给用户听。
//!
//! 跨机迁移推荐用加密迁移包（`AEHV1` / `.aetherhub-vault`）：PBKDF2-HMAC-SHA256（210,000 次）
//! 派生密钥 + AES-256-GCM 认证加密（AAD 覆盖 magic + 迭代次数 + salt）。
//!
//! 快照与还原的机制在 [`Db::snapshot_to`] / [`Db::restore_from`]；这里只管目录、命名、清单与加解密。
//! 命名 `nexus-<UTC 时间戳>[-pre-restore].db` 或 `aetherhub-<UTC 时间戳>.aetherhub-vault`：
//! 按文件名排序就是按时间排序，`pre-restore` 是还原之前自动留的那份 —— 撤销操作本身也得能撤销。

use crate::Db;
use aetherhub_core::{
    file_stamp, iso_from_system_time, AppError, Clock, ErrorCode, Result, SystemClock,
};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use zeroize::{Zeroize, Zeroizing};

const PREFIX: &str = "nexus-";
const SUFFIX: &str = ".db";
const VAULT_PREFIX: &str = "aetherhub-";
const VAULT_SUFFIX: &str = ".aetherhub-vault";
const MANUAL: &str = "manual";
const PRE_RESTORE: &str = "pre-restore";
const ENCRYPTED_VAULT: &str = "encrypted-vault";

const VAULT_MAGIC: &[u8; 5] = b"AEHV1";
const VAULT_DEFAULT_ITERATIONS: u32 = 210_000;
const VAULT_MIN_ITERATIONS: u32 = 10_000;
const VAULT_MAX_ITERATIONS: u32 = 2_000_000;
const VAULT_SALT_LEN: usize = 16;
const VAULT_NONCE_LEN: usize = 12;
const VAULT_AAD_LEN: usize = VAULT_MAGIC.len() + 4 + VAULT_SALT_LEN;
const VAULT_HEADER_LEN: usize = VAULT_AAD_LEN + VAULT_NONCE_LEN;
const VAULT_TAG_LEN: usize = 16;
const VAULT_MIN_PASSWORD_CHARS: usize = 6;
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// 清单里的一份备份。给前端的，不含任何内容 —— 只是文件的元信息。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFile {
    pub file_name: String,
    pub path: String,
    /// `manual`、`pre-restore`（还原前自动留的），或 `encrypted-vault`（加密迁移包）。
    pub reason: String,
    pub created_at: String,
    pub size_bytes: u64,
}

/// 一次还原的结果：还原了哪份，以及还原前的状态被存成了哪份。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    pub restored: String,
    pub safety: BackupFile,
}

pub struct Backups {
    dir: PathBuf,
    /// 文件名里的时间戳从这里取。注入是为了测试能把「同一秒」钉死。
    clock: Arc<dyn Clock>,
}

impl Backups {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_clock(dir, Arc::new(SystemClock))
    }

    pub fn with_clock(dir: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Self {
        Self {
            dir: dir.into(),
            clock,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 目录里所有的备份，最新的在前。目录还没建时是空表，不是错误。
    pub fn list(&self) -> Result<Vec<BackupFile>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if parse_reason(&name).is_none() || !entry.path().is_file() {
                continue;
            }
            out.push(describe(&entry.path(), &name)?);
        }
        out.sort_by(|a, b| b.file_name.cmp(&a.file_name));
        Ok(out)
    }

    /// 现在备份一份。
    pub fn create(&self, db: &Db) -> Result<BackupFile> {
        self.create_with_reason(db, MANUAL)
    }

    fn create_with_reason(&self, db: &Db, reason: &str) -> Result<BackupFile> {
        let stamp = file_stamp(self.clock.now());
        let name = if reason == MANUAL {
            format!("{PREFIX}{stamp}{SUFFIX}")
        } else {
            format!("{PREFIX}{stamp}-{reason}{SUFFIX}")
        };
        let path = self.dir.join(&name);
        // 文件名精确到秒；SQLite 又要求目标不存在。与其在名字后面挂序号把清单弄乱，
        // 不如把这一秒说清楚。
        if path.exists() {
            return Err(AppError::new(ErrorCode::Busy, "这一秒刚刚备份过一次了。")
                .with_hint("等一秒再点。"));
        }
        db.snapshot_to(&path)?;
        describe(&path, &name)
    }

    /// 删一份备份。只认这个目录里、我们命名的文件。
    pub fn remove(&self, file_name: &str) -> Result<()> {
        let path = self.resolve(file_name)?;
        std::fs::remove_file(path)?;
        Ok(())
    }

    /// 用某份明文备份覆盖当前库。**先**把当前状态另存一份（`pre-restore`），再还原 ——
    /// 还原错了份也能回到还原之前。加密迁移包请改用 [`Self::import_encrypted_vault`]。
    pub fn restore(&self, db: &Db, file_name: &str) -> Result<RestoreOutcome> {
        let path = self.resolve(file_name)?;
        if parse_reason(file_name) == Some(ENCRYPTED_VAULT) {
            return Err(AppError::invalid(
                "这是加密迁移包（.aetherhub-vault），不能直接按明文备份还原。",
            )
            .with_hint("请使用「导入加密迁移包」并输入导出时设置的口令。"));
        }
        let safety = self.create_with_reason(db, PRE_RESTORE)?;
        db.restore_from(&path)?;
        Ok(RestoreOutcome {
            restored: file_name.to_string(),
            safety,
        })
    }

    /// 导出 AES-256-GCM 加密的跨机迁移包（`AEHV1` / `.aetherhub-vault`）。
    ///
    /// 口令去首尾空白后至少 6 个字符。快照先写入私有临时目录（退出时自动清理），
    /// 加密后以 `0600` 权限原子落盘。`dest_path` 为 `None` 时写入备份目录
    /// `aetherhub-<stamp>.aetherhub-vault`。
    pub fn export_encrypted_vault(
        &self,
        db: &Db,
        password: &str,
        dest_path: Option<&Path>,
    ) -> Result<BackupFile> {
        if password.trim().chars().count() < VAULT_MIN_PASSWORD_CHARS {
            return Err(AppError::invalid("加密迁移包口令至少需要 6 个字符。")
                .with_hint("请设置更长的口令后再导出。"));
        }

        let (target, file_name, restrict_parent) = match dest_path {
            Some(path) => {
                let name = validate_absolute_vault_path(path)?;
                if path.is_dir() {
                    return Err(AppError::invalid("加密迁移包导出路径不能是目录。"));
                }
                (path.to_path_buf(), name, false)
            }
            None => {
                let stamp = file_stamp(self.clock.now());
                let name = format!("{VAULT_PREFIX}{stamp}{VAULT_SUFFIX}");
                let path = self.dir.join(&name);
                if path.exists() {
                    return Err(AppError::new(
                        ErrorCode::Busy,
                        "这一秒刚刚导出过一次加密迁移包了。",
                    )
                    .with_hint("等一秒再试。"));
                }
                (path, name, true)
            }
        };

        let temp_dir = PrivateTempDir::create("aetherhub-vault-export")?;
        let snapshot_path = temp_dir.path().join("snapshot.db");
        db.snapshot_to(&snapshot_path)?;
        let snapshot_bytes = std::fs::read(&snapshot_path)?;
        let sealed = seal_vault(snapshot_bytes, password)?;
        write_private_atomic(&target, &sealed, restrict_parent)?;
        describe_with_reason(&target, &file_name, ENCRYPTED_VAULT)
    }

    /// 从加密迁移包（`.aetherhub-vault`）解密并还原当前库。
    ///
    /// `source_path` 可为备份目录内的裸文件名（拒绝任何路径穿越成分），
    /// 或文件选择器返回的绝对 `.aetherhub-vault` 路径。解密后先校验 `SQLite format 3` 头
    /// 与 `PRAGMA integrity_check == "ok"`，再留存 `pre-restore` 安全备份并覆盖当前库。
    pub fn import_encrypted_vault(
        &self,
        db: &Db,
        source_path: &Path,
        password: &str,
    ) -> Result<RestoreOutcome> {
        if password.trim().is_empty() {
            return Err(AppError::invalid("请输入加密迁移包的口令。"));
        }
        let (path, restored_name) = self.resolve_vault_source(source_path)?;
        let raw = std::fs::read(&path)?;
        let plaintext = open_vault(&raw, password)?;
        if !plaintext.starts_with(SQLITE_HEADER) {
            return Err(AppError::invalid("解密后的内容不是有效的 SQLite 数据库。")
                .with_hint("请确认该迁移包是由 AetherHub 导出的。"));
        }

        let temp_dir = PrivateTempDir::create("aetherhub-vault-import")?;
        let temp_sqlite = temp_dir.path().join("decrypted.db");
        write_private_new(&temp_sqlite, &plaintext)?;
        drop(plaintext);
        verify_sqlite_file(&temp_sqlite)?;

        let safety = self.create_with_reason(db, PRE_RESTORE)?;
        db.restore_from(&temp_sqlite)?;
        Ok(RestoreOutcome {
            restored: restored_name,
            safety,
        })
    }

    fn resolve_vault_source(&self, source_path: &Path) -> Result<(PathBuf, String)> {
        if source_path.is_absolute() {
            let name = validate_absolute_vault_path(source_path)?;
            if !source_path.is_file() {
                return Err(AppError::new(
                    ErrorCode::BackupNotFound,
                    format!("没有这份加密迁移包（{}）。", source_path.display()),
                )
                .with_hint("请确认文件未被移动或删除。"));
            }
            return Ok((source_path.to_path_buf(), name));
        }

        let name = source_path
            .to_str()
            .ok_or_else(|| AppError::invalid("加密迁移包文件名不是有效的 UTF-8。"))?;
        let single_normal = {
            let mut comps = source_path.components();
            matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
        };
        let bad = name.is_empty()
            || !single_normal
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name.len() <= VAULT_SUFFIX.len()
            || !name.ends_with(VAULT_SUFFIX);
        if bad {
            return Err(AppError::invalid(format!(
                "不是有效的加密迁移包文件名：{name}"
            )));
        }
        let path = self.dir.join(name);
        if !path.is_file() {
            return Err(AppError::new(
                ErrorCode::BackupNotFound,
                format!("没有这份加密迁移包（{name}）。"),
            )
            .with_hint("它可能已被删除；刷新清单看看。"));
        }
        Ok((path, name.to_string()))
    }

    /// 文件名 → 目录里的路径。拒绝一切带路径成分的输入：这个接口从 IPC 进来，
    /// 「删掉 `../../nexus.db`」不该是一个可能的请求。
    fn resolve(&self, file_name: &str) -> Result<PathBuf> {
        let bad = file_name.is_empty()
            || file_name.contains('/')
            || file_name.contains('\\')
            || file_name.contains("..")
            || parse_reason(file_name).is_none();
        if bad {
            return Err(AppError::invalid(format!(
                "不是一个备份文件名：{file_name}"
            )));
        }
        let path = self.dir.join(file_name);
        if !path.is_file() {
            return Err(AppError::new(
                ErrorCode::BackupNotFound,
                format!("没有这份备份（{file_name}）。"),
            )
            .with_hint("它可能已被删除；刷新清单看看。"));
        }
        Ok(path)
    }
}

fn validate_absolute_vault_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(AppError::invalid(format!(
            "加密迁移包路径必须是绝对路径：{}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir) || c.as_os_str() == "..")
    {
        return Err(AppError::invalid(format!(
            "非法的加密迁移包路径：{}",
            path.display()
        )));
    }
    if path
        .as_os_str()
        .to_str()
        .is_some_and(|s| s.ends_with('/') || s.ends_with('\\'))
    {
        return Err(AppError::invalid(format!(
            "加密迁移包路径不能是目录：{}",
            path.display()
        )));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| AppError::invalid("加密迁移包文件名无效。"))?;
    if name.len() <= VAULT_SUFFIX.len() || !name.ends_with(VAULT_SUFFIX) {
        return Err(AppError::invalid(format!(
            "加密迁移包文件名必须以 {VAULT_SUFFIX} 结尾：{name}"
        )));
    }
    Ok(name.to_string())
}

/// `nexus-<stamp>.db` → `manual`；`nexus-<stamp>-pre-restore.db` → `pre-restore`；
/// `aetherhub-<stamp>.aetherhub-vault` → `encrypted-vault`；
/// 别的形状 → `None`（不是我们的文件，清单里不显示、也不许删）。
fn parse_reason(file_name: &str) -> Option<&'static str> {
    if let Some(stamp) = file_name
        .strip_prefix(VAULT_PREFIX)
        .and_then(|s| s.strip_suffix(VAULT_SUFFIX))
    {
        let stamp_ok = !stamp.is_empty() && stamp.chars().all(|c| c.is_ascii_alphanumeric());
        return stamp_ok.then_some(ENCRYPTED_VAULT);
    }
    let body = file_name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    let (stamp, reason) = match body.split_once('-') {
        Some((stamp, reason)) => (stamp, Some(reason)),
        None => (body, None),
    };
    let stamp_ok = !stamp.is_empty() && stamp.chars().all(|c| c.is_ascii_alphanumeric());
    if !stamp_ok {
        return None;
    }
    match reason {
        None => Some(MANUAL),
        Some(PRE_RESTORE) => Some(PRE_RESTORE),
        Some(_) => None,
    }
}

fn describe(path: &Path, name: &str) -> Result<BackupFile> {
    let reason = parse_reason(name).unwrap_or(MANUAL);
    describe_with_reason(path, name, reason)
}

fn describe_with_reason(path: &Path, name: &str, reason: &str) -> Result<BackupFile> {
    let meta = std::fs::metadata(path)?;
    let created_at = meta
        .modified()
        .ok()
        .and_then(iso_from_system_time)
        .unwrap_or_default();
    Ok(BackupFile {
        file_name: name.to_string(),
        path: path.display().to_string(),
        reason: reason.to_string(),
        created_at,
        size_bytes: meta.len(),
    })
}

struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn create(prefix: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        create_private_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

#[cfg(unix)]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        tracing::warn!(path = %path.display(), %err, "收紧权限失败");
    }
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) {}

fn write_private_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = open_private_new(path)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

fn replace_file(tmp: &Path, target: &Path) -> Result<()> {
    #[cfg(windows)]
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
    if let Err(err) = std::fs::rename(tmp, target) {
        let _ = std::fs::remove_file(tmp);
        return Err(err.into());
    }
    Ok(())
}

fn write_private_atomic(target: &Path, bytes: &[u8], restrict_parent: bool) -> Result<()> {
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if restrict_parent {
        std::fs::create_dir_all(parent)?;
        restrict(parent, 0o700);
    } else if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(".aetherhub-vault.{}.tmp", uuid::Uuid::new_v4().simple());
    let tmp = parent.join(tmp_name);
    write_private_new(&tmp, bytes)?;
    replace_file(&tmp, target)
}

fn derive_vault_key(password: &str, salt: &[u8], iterations: u32) -> Result<Zeroizing<[u8; 32]>> {
    let iters = NonZeroU32::new(iterations)
        .ok_or_else(|| AppError::invalid("加密迁移包的迭代次数无效。"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        salt,
        password.as_bytes(),
        &mut key[..],
    );
    Ok(key)
}

fn seal_vault(mut plaintext: Vec<u8>, password: &str) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut salt = [0u8; VAULT_SALT_LEN];
    let mut nonce_bytes = [0u8; VAULT_NONCE_LEN];
    if rng.fill(&mut salt).is_err() || rng.fill(&mut nonce_bytes).is_err() {
        plaintext.zeroize();
        return Err(AppError::internal("生成加密随机数失败。"));
    }

    let mut header = [0u8; VAULT_HEADER_LEN];
    header[..VAULT_MAGIC.len()].copy_from_slice(VAULT_MAGIC);
    header[VAULT_MAGIC.len()..VAULT_MAGIC.len() + 4]
        .copy_from_slice(&VAULT_DEFAULT_ITERATIONS.to_be_bytes());
    header[VAULT_MAGIC.len() + 4..VAULT_AAD_LEN].copy_from_slice(&salt);
    header[VAULT_AAD_LEN..VAULT_HEADER_LEN].copy_from_slice(&nonce_bytes);

    let key = match derive_vault_key(password, &salt, VAULT_DEFAULT_ITERATIONS) {
        Ok(k) => k,
        Err(err) => {
            plaintext.zeroize();
            return Err(err);
        }
    };
    let unbound = match UnboundKey::new(&AES_256_GCM, &key[..]) {
        Ok(k) => k,
        Err(_) => {
            plaintext.zeroize();
            return Err(AppError::internal("初始化加密密钥失败。"));
        }
    };
    let cipher = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    if cipher
        .seal_in_place_append_tag(nonce, Aad::from(&header[..VAULT_AAD_LEN]), &mut plaintext)
        .is_err()
    {
        plaintext.zeroize();
        return Err(AppError::internal("加密迁移包失败。"));
    }

    let mut out = Vec::with_capacity(VAULT_HEADER_LEN + plaintext.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&plaintext);
    Ok(out)
}

fn open_vault(raw: &[u8], password: &str) -> Result<Zeroizing<Vec<u8>>> {
    if raw.len() < VAULT_HEADER_LEN + VAULT_TAG_LEN || &raw[..VAULT_MAGIC.len()] != VAULT_MAGIC {
        return Err(
            AppError::invalid("这不是有效的 AetherHub 加密迁移包（.aetherhub-vault）。")
                .with_hint("请确认选择的是本应用导出的 AEHV1 加密文件。"),
        );
    }
    let iter_bytes: [u8; 4] = raw[VAULT_MAGIC.len()..VAULT_MAGIC.len() + 4]
        .try_into()
        .map_err(|_| AppError::invalid("加密迁移包文件头已损坏。"))?;
    let iterations = u32::from_be_bytes(iter_bytes);
    if !(VAULT_MIN_ITERATIONS..=VAULT_MAX_ITERATIONS).contains(&iterations) {
        return Err(AppError::invalid("加密迁移包的迭代次数超出安全范围。")
            .with_hint("文件可能已损坏或不是由受支持的 AetherHub 版本导出。"));
    }
    let salt = &raw[VAULT_MAGIC.len() + 4..VAULT_AAD_LEN];
    let nonce_bytes: [u8; VAULT_NONCE_LEN] = raw[VAULT_AAD_LEN..VAULT_HEADER_LEN]
        .try_into()
        .map_err(|_| AppError::invalid("加密迁移包文件头已损坏。"))?;

    let key = derive_vault_key(password, salt, iterations)?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key[..])
        .map_err(|_| AppError::internal("初始化解密密钥失败。"))?;
    let cipher = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut buf = Zeroizing::new(raw[VAULT_HEADER_LEN..].to_vec());
    let plain_len = cipher
        .open_in_place(nonce, Aad::from(&raw[..VAULT_AAD_LEN]), &mut buf[..])
        .map_err(|_| {
            AppError::invalid("加密迁移包口令错误或文件已损坏。")
                .with_hint("请核对导出时设置的口令，并确认文件未被修改或截断。")
        })?
        .len();
    buf.truncate(plain_len);
    Ok(buf)
}

fn verify_sqlite_file(path: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|err| AppError::invalid(format!("迁移包内的数据库无法打开：{err}")))?;
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|err| AppError::invalid(format!("迁移包内的数据库完整性校验失败：{err}")))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(AppError::invalid(format!(
            "迁移包内的数据库完整性校验未通过：{check}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    /// 每问一次「现在」就往后走一秒：文件名精确到秒，连着两次备份才不会撞名。
    struct SteppingClock(AtomicI64);

    impl SteppingClock {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicI64::new(1_756_900_000)))
        }
    }

    impl Clock for SteppingClock {
        fn now(&self) -> time::OffsetDateTime {
            let secs = self.0.fetch_add(1, Ordering::SeqCst);
            time::OffsetDateTime::from_unix_timestamp(secs).unwrap()
        }
    }

    /// 时间不走的钟。
    struct FrozenClock;

    impl Clock for FrozenClock {
        fn now(&self) -> time::OffsetDateTime {
            time::OffsetDateTime::from_unix_timestamp(1_756_900_000).unwrap()
        }
    }

    fn backups_in(dir: &Path) -> Backups {
        Backups::with_clock(dir.join("backups"), SteppingClock::new())
    }

    fn setting(db: &Db, key: &str) -> Option<String> {
        db.with(|c| {
            c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .unwrap()
    }

    fn put_setting(db: &Db, key: &str, value: &str) {
        db.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                [key, value],
            )
        })
        .unwrap();
    }

    #[test]
    fn file_names_encode_the_reason() {
        assert_eq!(parse_reason("nexus-20260903T062233Z.db"), Some("manual"));
        assert_eq!(
            parse_reason("nexus-20260903T062233Z-pre-restore.db"),
            Some("pre-restore")
        );
        assert_eq!(parse_reason("nexus-20260903T062233Z-whatever.db"), None);
        assert_eq!(parse_reason("nexus.db"), None);
        assert_eq!(parse_reason("nexus-20260903T062233Z.db.restoring"), None);
        assert_eq!(
            parse_reason("aetherhub-20260903T062233Z.aetherhub-vault"),
            Some("encrypted-vault")
        );
        assert_eq!(
            parse_reason("aetherhub-20260903T062233Z-extra.aetherhub-vault"),
            None
        );
        assert_eq!(parse_reason("aetherhub.aetherhub-vault"), None);
        assert_eq!(parse_reason("notes.txt"), None);
    }

    #[test]
    fn an_empty_or_missing_directory_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let backups = Backups::new(dir.path().join("does-not-exist"));
        assert!(backups.list().unwrap().is_empty());
    }

    #[test]
    fn creating_a_backup_puts_a_readable_snapshot_in_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        put_setting(&db, "k", "v");
        let backups = backups_in(dir.path());

        let made = backups.create(&db).unwrap();
        // 1_756_900_000 = 2025-09-03T11:46:40Z。
        assert_eq!(made.file_name, "nexus-20250903T114640Z.db");
        assert_eq!(made.reason, "manual");
        assert!(made.size_bytes > 0);
        assert!(aetherhub_core::clock::parse_iso(&made.created_at).is_some());
        assert!(Path::new(&made.path).starts_with(backups.dir()));

        let listed = backups.list().unwrap();
        assert_eq!(listed, vec![made.clone()]);

        // 快照本身是一份能打开的库，里面有那条设置。
        let copy = Db::open(&made.path).unwrap();
        assert_eq!(setting(&copy, "k").as_deref(), Some("v"));
    }

    #[test]
    fn two_backups_in_the_same_second_are_refused_rather_than_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = Backups::with_clock(dir.path().join("backups"), Arc::new(FrozenClock));
        backups.create(&db).unwrap();
        let err = backups.create(&db).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert_eq!(backups.list().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn backups_are_only_readable_by_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());
        let made = backups.create(&db).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(Path::new(&made.path)), 0o600, "备份就是凭证文件");
        assert_eq!(mode(backups.dir()), 0o700);
    }

    #[test]
    fn restoring_keeps_a_pre_restore_copy_of_what_was_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());

        put_setting(&db, "k", "old");
        let old = backups.create(&db).unwrap();
        put_setting(&db, "k", "new");
        let outcome = backups.restore(&db, &old.file_name).unwrap();

        assert_eq!(outcome.restored, old.file_name);
        assert_eq!(outcome.safety.reason, "pre-restore");
        assert_eq!(setting(&db, "k").as_deref(), Some("old"));

        // 还原前的状态在 safety 里，能再回去。
        backups.restore(&db, &outcome.safety.file_name).unwrap();
        assert_eq!(setting(&db, "k").as_deref(), Some("new"));

        let names: Vec<String> = backups
            .list()
            .unwrap()
            .into_iter()
            .map(|b| b.file_name)
            .collect();
        assert!(names.contains(&old.file_name));
        assert!(names.contains(&outcome.safety.file_name));
    }

    #[test]
    fn removing_only_touches_our_own_files_inside_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());
        let made = backups.create(&db).unwrap();

        for bad in [
            "../nexus.db",
            "nexus.db",
            "",
            "sub/nexus-1.db",
            "nexus-1.db.restoring",
        ] {
            let err = backups.remove(bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidInput, "{bad:?} 不该被接受");
        }
        assert_eq!(
            backups
                .remove("nexus-19700101T000000Z.db")
                .unwrap_err()
                .code,
            ErrorCode::BackupNotFound
        );
        // 主库还在。
        assert!(dir.path().join("nexus.db").is_file());

        backups.remove(&made.file_name).unwrap();
        assert!(backups.list().unwrap().is_empty());
    }

    #[test]
    fn foreign_files_in_the_directory_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let backups = backups_in(dir.path());
        std::fs::create_dir_all(backups.dir()).unwrap();
        std::fs::write(backups.dir().join("README.txt"), "hi").unwrap();
        std::fs::write(backups.dir().join("nexus-x.db.restoring"), "half").unwrap();
        assert!(backups.list().unwrap().is_empty());
    }

    #[test]
    fn encrypted_vault_roundtrip_lists_and_restores_with_pre_restore_safety() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());
        put_setting(&db, "k", "vault-orig");
        db.with(|c| {
            c.execute(
                "INSERT INTO secrets (ref, value, updated_at) VALUES ('acct/1/key', 'tok_test_1', 't')",
                [],
            )
        })
        .unwrap();

        let vault = backups
            .export_encrypted_vault(&db, "pass-test-1", None)
            .unwrap();
        assert_eq!(
            vault.file_name,
            "aetherhub-20250903T114640Z.aetherhub-vault"
        );
        assert_eq!(vault.reason, "encrypted-vault");
        assert!(Path::new(&vault.path).starts_with(backups.dir()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&vault.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 文件头是 AEHV1 + 210_000 (big-endian)，且不直接泄露明文 SQLite 或秘密。
        let raw = std::fs::read(&vault.path).unwrap();
        assert_eq!(&raw[..5], b"AEHV1");
        assert_eq!(
            u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]),
            210_000
        );
        assert!(!raw.windows(15).any(|w| w == b"SQLite format 3"));
        assert!(!raw.windows(10).any(|w| w == b"tok_test_1"));

        // 清单能识别，直接走明文 restore 会被拒绝且不留 pre-restore。
        let listed = backups.list().unwrap();
        assert_eq!(listed, vec![vault.clone()]);
        let raw_restore_err = backups.restore(&db, &vault.file_name).unwrap_err();
        assert_eq!(raw_restore_err.code, ErrorCode::InvalidInput);
        assert_eq!(backups.list().unwrap().len(), 1);

        // 修改当前库后用口令导入（裸文件名和绝对路径都要工作）。
        put_setting(&db, "k", "after-export");
        db.with(|c| c.execute("UPDATE secrets SET value = 'tok_test_2'", []))
            .unwrap();
        let outcome = backups
            .import_encrypted_vault(&db, Path::new(&vault.file_name), "pass-test-1")
            .unwrap();
        assert_eq!(outcome.restored, vault.file_name);
        assert_eq!(outcome.safety.reason, "pre-restore");
        assert_eq!(setting(&db, "k").as_deref(), Some("vault-orig"));
        let secret: String = db
            .with(|c| c.query_row("SELECT value FROM secrets", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(secret, "tok_test_1");

        // 自定义绝对路径导出再导入。
        let custom = dir.path().join("portable/my-backup.aetherhub-vault");
        let exported = backups
            .export_encrypted_vault(&db, "pass-test-2", Some(&custom))
            .unwrap();
        assert_eq!(exported.reason, "encrypted-vault");
        assert_eq!(exported.file_name, "my-backup.aetherhub-vault");
        put_setting(&db, "k", "changed-again");
        let outcome2 = backups
            .import_encrypted_vault(&db, &custom, "pass-test-2")
            .unwrap();
        assert_eq!(outcome2.restored, "my-backup.aetherhub-vault");
        assert_eq!(setting(&db, "k").as_deref(), Some("vault-orig"));

        // 列表中可见加密包，并允许删除。
        backups.remove(&vault.file_name).unwrap();
        assert!(backups
            .list()
            .unwrap()
            .iter()
            .all(|b| b.file_name != vault.file_name));
    }

    #[test]
    fn encrypted_vault_rejects_short_password_wrong_password_and_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());
        put_setting(&db, "k", "live-state");

        // 口令过短被拒绝。
        let short_err = backups
            .export_encrypted_vault(&db, "  12345 ", None)
            .unwrap_err();
        assert_eq!(short_err.code, ErrorCode::InvalidInput);

        let vault = backups
            .export_encrypted_vault(&db, "good-pass-1", None)
            .unwrap();
        put_setting(&db, "k", "keep-untouched");

        // 错口令拒绝，且不改动当前库、不产生 pre-restore。
        let before_count = backups.list().unwrap().len();
        let wrong_err = backups
            .import_encrypted_vault(&db, Path::new(&vault.file_name), "wrong-pass")
            .unwrap_err();
        assert_eq!(wrong_err.code, ErrorCode::InvalidInput);
        assert_eq!(wrong_err.message, "加密迁移包口令错误或文件已损坏。");
        assert_eq!(setting(&db, "k").as_deref(), Some("keep-untouched"));
        assert_eq!(backups.list().unwrap().len(), before_count);

        // 篡改密文字节被 AES-GCM 拒绝。
        let tampered_ct = dir.path().join("tampered-ct.aetherhub-vault");
        let mut ct_bytes = std::fs::read(&vault.path).unwrap();
        let last = ct_bytes.len() - 1;
        ct_bytes[last] ^= 0x01;
        std::fs::write(&tampered_ct, &ct_bytes).unwrap();
        let ct_err = backups
            .import_encrypted_vault(&db, &tampered_ct, "good-pass-1")
            .unwrap_err();
        assert_eq!(ct_err.code, ErrorCode::InvalidInput);
        assert_eq!(ct_err.message, "加密迁移包口令错误或文件已损坏。");
        assert_eq!(setting(&db, "k").as_deref(), Some("keep-untouched"));

        // 篡改 AAD（salt）或迭代次数也被拒绝。
        let tampered_aad = dir.path().join("tampered-aad.aetherhub-vault");
        let mut aad_bytes = std::fs::read(&vault.path).unwrap();
        aad_bytes[10] ^= 0x80;
        std::fs::write(&tampered_aad, &aad_bytes).unwrap();
        assert_eq!(
            backups
                .import_encrypted_vault(&db, &tampered_aad, "good-pass-1")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );

        let bad_iter = dir.path().join("bad-iter.aetherhub-vault");
        let mut iter_bytes = std::fs::read(&vault.path).unwrap();
        iter_bytes[5..9].copy_from_slice(&100u32.to_be_bytes());
        std::fs::write(&bad_iter, &iter_bytes).unwrap();
        assert_eq!(
            backups
                .import_encrypted_vault(&db, &bad_iter, "good-pass-1")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );

        // 裸文件名拒绝路径穿越。
        for bad in [
            "../tampered-ct.aetherhub-vault",
            "sub/a.aetherhub-vault",
            "nexus-1.db",
        ] {
            assert_eq!(
                backups
                    .import_encrypted_vault(&db, Path::new(bad), "good-pass-1")
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidInput
            );
        }
    }

    #[test]
    fn encrypted_vault_rejects_valid_ciphertext_wrapping_corrupt_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());
        put_setting(&db, "k", "still-safe");

        // 合法 AEHV1 封装的非 SQLite 数据。
        let fake_bytes = seal_vault(b"not a sqlite db".to_vec(), "pass-test-1").unwrap();
        let fake_path = dir.path().join("fake.aetherhub-vault");
        std::fs::write(&fake_path, &fake_bytes).unwrap();
        assert_eq!(
            backups
                .import_encrypted_vault(&db, &fake_path, "pass-test-1")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
        assert_eq!(setting(&db, "k").as_deref(), Some("still-safe"));
        assert!(backups.list().unwrap().is_empty());

        // 合法 AEHV1 封装但带 SQLite 头却已损坏的文件。
        let mut corrupt = b"SQLite format 3\0".to_vec();
        corrupt.resize(4096, 0xAA);
        let corrupt_bytes = seal_vault(corrupt, "pass-test-1").unwrap();
        let corrupt_path = dir.path().join("corrupt.aetherhub-vault");
        std::fs::write(&corrupt_path, &corrupt_bytes).unwrap();
        assert_eq!(
            backups
                .import_encrypted_vault(&db, &corrupt_path, "pass-test-1")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
        assert_eq!(setting(&db, "k").as_deref(), Some("still-safe"));
        assert!(backups.list().unwrap().is_empty());
    }

    #[test]
    fn encrypted_vault_rejects_traversal_relative_and_non_vault_paths() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();
        let backups = backups_in(dir.path());

        let existing_dir = dir.path().join("folder.aetherhub-vault");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let trailing_slash = format!("{}/", dir.path().join("slash.aetherhub-vault").display());
        let parent_escape = dir.path().join("../escape.aetherhub-vault");
        let wrong_ext = dir.path().join("plain.db");
        let bare_suffix = dir.path().join(".aetherhub-vault");

        for bad in [
            Path::new(""),
            Path::new("relative.aetherhub-vault"),
            Path::new("../relative.aetherhub-vault"),
            parent_escape.as_path(),
            wrong_ext.as_path(),
            bare_suffix.as_path(),
            existing_dir.as_path(),
            Path::new(&trailing_slash),
        ] {
            assert_eq!(
                backups
                    .export_encrypted_vault(&db, "pass-test-1", Some(bad))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidInput,
                "export should reject {bad:?}"
            );
        }

        let abs_wrong_ext = dir.path().join("not-a-vault.db");
        std::fs::write(&abs_wrong_ext, b"fake").unwrap();
        for bad in [
            parent_escape.as_path(),
            abs_wrong_ext.as_path(),
            bare_suffix.as_path(),
            Path::new(".aetherhub-vault"),
        ] {
            assert_eq!(
                backups
                    .import_encrypted_vault(&db, bad, "pass-test-1")
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidInput,
                "import should reject {bad:?}"
            );
        }
    }
}
