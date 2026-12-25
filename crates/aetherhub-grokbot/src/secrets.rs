//! `sand-secrets.json`：Grok Bot 里的 Cursor 账号槽与设备 machineId。
//!
//! ```json
//! { "cursor-machine-id": "<enc>", "cursor-accounts": "<json: {active, accounts:{slot:{cursor-access-token, cursor-refresh-token, cursor-account-profile}}}>" }
//! ```
//! 只解**活跃**槽。其它槽可能是历史账号，口令换过就解不开，不要因此整体失败。

use crate::app::user_data_dir;
use crate::keychain;
use aetherhub_core::{AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveAccount {
    pub slot: String,
    pub email: Option<String>,
    pub name: Option<String>,
    /// WorkOS `sub`（`auth0|user_…`），从 access token 里解出来；不是秘密。
    pub subject: Option<String>,
}

/// 解出来的秘密。**含 token**，不进日志、不进事件。
pub struct GrokBotSecrets {
    pub machine_id: String,
    pub session_token: String,
    pub refresh_token: Option<String>,
    pub account: ActiveAccount,
}

impl std::fmt::Debug for GrokBotSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrokBotSecrets")
            .field(
                "machine_id",
                &format!("{}…", self.machine_id.chars().take(8).collect::<String>()),
            )
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct SecretsFile {
    #[serde(rename = "cursor-machine-id")]
    machine_id: Option<String>,
    #[serde(rename = "cursor-accounts")]
    accounts: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AccountsBlob {
    active: Option<String>,
    #[serde(default)]
    accounts: BTreeMap<String, AccountSlot>,
}

#[derive(Deserialize)]
struct AccountSlot {
    #[serde(rename = "cursor-access-token")]
    access_token: Option<String>,
    #[serde(rename = "cursor-refresh-token")]
    refresh_token: Option<String>,
    #[serde(rename = "cursor-account-profile")]
    profile: Option<String>,
}

#[derive(Deserialize)]
struct Profile {
    email: Option<String>,
    name: Option<String>,
}

pub fn secrets_path() -> std::path::PathBuf {
    user_data_dir().join("sand-secrets.json")
}

/// 读活跃账号 + machineId。需要钥匙串口令。
pub fn load() -> Result<GrokBotSecrets> {
    let path = secrets_path();
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        AppError::new(
            ErrorCode::CursorNotFound,
            "没找到 Grok Bot 的 sand-secrets.json。",
        )
        .with_hint("先打开 Grok Bot 并登录一个账号。")
    })?;
    let file: SecretsFile = serde_json::from_str(&raw)?;
    let key = keychain::load_key()?;

    let machine_id = file
        .machine_id
        .as_deref()
        .ok_or_else(|| AppError::internal("sand-secrets.json 里没有 cursor-machine-id。"))
        .and_then(|v| keychain::decrypt_with_key(v, &key))?;

    let accounts_raw = file
        .accounts
        .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "Grok Bot 还没登录任何账号。"))?;
    let blob: AccountsBlob = match accounts_raw {
        serde_json::Value::String(s) => serde_json::from_str(&s)?,
        other => serde_json::from_value(other)?,
    };
    let slot_id = blob
        .active
        .clone()
        .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "Grok Bot 没有活跃账号。"))?;
    let slot = blob
        .accounts
        .get(&slot_id)
        .ok_or_else(|| AppError::internal("Grok Bot 的活跃账号槽不在账号表里。"))?;
    let session_token = slot
        .access_token
        .as_deref()
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::NotLoggedIn,
                "Grok Bot 活跃账号没有 access token。",
            )
        })
        .and_then(|v| keychain::decrypt_with_key(v, &key))?;
    let refresh_token = slot
        .refresh_token
        .as_deref()
        .and_then(|v| keychain::decrypt_with_key(v, &key).ok());
    let profile: Option<Profile> = slot
        .profile
        .as_deref()
        .and_then(|v| keychain::decrypt_with_key(v, &key).ok())
        .and_then(|s| serde_json::from_str(&s).ok());

    Ok(GrokBotSecrets {
        machine_id: machine_id.trim().to_string(),
        account: ActiveAccount {
            slot: slot_id,
            email: profile.as_ref().and_then(|p| p.email.clone()),
            name: profile.and_then(|p| p.name),
            subject: jwt_subject(&session_token),
        },
        session_token,
        refresh_token,
    })
}

/// 账号作用域：descriptor 按 `sha256(sub 或整段 token)` 索引。
pub fn account_scope(session_token: &str) -> String {
    use sha2::{Digest, Sha256};
    let principal = jwt_subject(session_token).unwrap_or_else(|| session_token.to_string());
    let mut h = Sha256::new();
    h.update(principal.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn jwt_subject(token: &str) -> Option<String> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("sub")?.as_str().map(str::to_string)
}

/// JWT `exp`（秒）。
/// 要写进 Grok Bot 活跃槽的登录态。`refresh_token` 可以和 `access_token` 是同一把
/// 桌面 session JWT：客户端续期走 `/oauth/token`，和 Cursor 一样认这把当 refresh。
pub struct ClientLogin {
    pub access_token: String,
    pub refresh_token: String,
    pub email: String,
}

const ACCESS_FIELD: &str = "cursor-access-token";
const REFRESH_FIELD: &str = "cursor-refresh-token";
const PROFILE_FIELD: &str = "cursor-account-profile";
const ACCOUNTS_FIELD: &str = "cursor-accounts";
const MACHINE_FIELD: &str = "cursor-machine-id";

/// 把这个号写成 Grok Bot 的活跃登录，其它槽保留。文件必须已经存在（里面有 machine id）。
///
/// `cursor-accounts` 必须是**字符串**里的 JSON：客户端读盘时丢掉非字符串字段。
pub fn write_active_login(
    path: &std::path::Path,
    key: &keychain::SafeStorageKey,
    login: &ClientLogin,
) -> Result<String> {
    let mut root: serde_json::Map<String, serde_json::Value> = if path.exists() {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            AppError::internal(format!("读取 Grok Bot sand-secrets.json 失败：{e}"))
        })?;
        serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|_| AppError::internal("sand-secrets.json 不是 JSON。"))?
    } else {
        // 全新安装的 Windows/macOS Grok Bot 若尚未生成 sand-secrets.json，自动初始化设备号
        serde_json::Map::new()
    };
    let machine_missing = root
        .get(MACHINE_FIELD)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if machine_missing {
        let encrypted_machine_id =
            keychain::encrypt_with_key(&uuid::Uuid::new_v4().to_string(), key)?;
        root.insert(
            MACHINE_FIELD.into(),
            serde_json::Value::String(encrypted_machine_id),
        );
    }

    let mut record = match root.get(ACCOUNTS_FIELD) {
        Some(serde_json::Value::String(s)) => serde_json::from_str::<serde_json::Value>(s)
            .unwrap_or_else(|_| serde_json::json!({"active": null, "accounts": {}})),
        Some(other) => other.clone(),
        None => serde_json::json!({"active": null, "accounts": {}}),
    };
    let slot = account_scope(&login.access_token);
    let profile = serde_json::json!({ "email": login.email }).to_string();
    {
        let accounts = record
            .as_object_mut()
            .and_then(|o| o.get_mut("accounts"))
            .and_then(|a| a.as_object_mut())
            .ok_or_else(|| AppError::internal("Grok Bot 账号表损坏。"))?;
        let mut fields = accounts
            .get(&slot)
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        fields.insert(
            ACCESS_FIELD.into(),
            serde_json::Value::String(keychain::encrypt_with_key(&login.access_token, key)?),
        );
        fields.insert(
            REFRESH_FIELD.into(),
            serde_json::Value::String(keychain::encrypt_with_key(&login.refresh_token, key)?),
        );
        fields.insert(
            PROFILE_FIELD.into(),
            serde_json::Value::String(keychain::encrypt_with_key(&profile, key)?),
        );
        accounts.insert(slot.clone(), serde_json::Value::Object(fields));
    }
    if let Some(obj) = record.as_object_mut() {
        obj.insert("active".into(), serde_json::Value::String(slot.clone()));
    }
    root.insert(
        ACCOUNTS_FIELD.into(),
        serde_json::Value::String(serde_json::to_string(&record)?),
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = format!("{}\n", serde_json::to_string_pretty(&root)?);
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sand-secrets.json"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, &body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    let mut last_err = None;
    for attempt in 0..4 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    }
    if let Some(e) = last_err {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(slot)
}

/// 写本机 Grok Bot 的 `sand-secrets.json`（macOS 走钥匙串，Windows 走 DPAPI + Local State 主密钥）。
pub fn install_active_login(login: &ClientLogin) -> Result<String> {
    let key = keychain::load_key()?;
    write_active_login(&secrets_path(), &key, login)
}

pub fn jwt_exp_ms(token: &str) -> Option<u64> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("exp")?.as_u64().map(|s| s * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    const JWT: &str =
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhdXRoMHx1c2VyXzAxIiwiZXhwIjoxNzAwMDAwMDAwfQ.sig";

    #[test]
    fn subject_and_exp_parse() {
        assert_eq!(jwt_subject(JWT).as_deref(), Some("auth0|user_01"));
        assert_eq!(jwt_exp_ms(JWT), Some(1_700_000_000_000));
    }

    #[test]
    fn scope_hashes_the_subject() {
        let s = account_scope(JWT);
        assert_eq!(s.len(), 64);
        assert_eq!(s, account_scope(JWT));
    }

    #[test]
    fn active_login_keeps_machine_id_and_other_slots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sand-secrets.json");
        let key = keychain::SafeStorageKey::MacOsAes128Cbc(keychain::derive_key("test-key"));
        let existing = serde_json::json!({
            "cursor-machine-id": "enc-machine",
            "local-exec-file-key": "enc-file",
            "cursor-accounts": serde_json::json!({
                "active": "old",
                "accounts": { "old": { "cursor-access-token": "keep" } }
            }).to_string()
        });
        std::fs::write(&path, existing.to_string()).unwrap();
        let slot = write_active_login(
            &path,
            &key,
            &ClientLogin {
                access_token: JWT.into(),
                refresh_token: JWT.into(),
                email: "a@b.c".into(),
            },
        )
        .unwrap();
        assert_eq!(slot, account_scope(JWT));
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["cursor-machine-id"], "enc-machine");
        assert_eq!(root["local-exec-file-key"], "enc-file");
        let accounts: serde_json::Value =
            serde_json::from_str(root["cursor-accounts"].as_str().unwrap()).unwrap();
        assert_eq!(accounts["active"], slot);
        assert!(accounts["accounts"]["old"]["cursor-access-token"].is_string());
        let fields = &accounts["accounts"][&slot];
        let access =
            keychain::decrypt_with_key(fields["cursor-access-token"].as_str().unwrap(), &key)
                .unwrap();
        let refresh =
            keychain::decrypt_with_key(fields["cursor-refresh-token"].as_str().unwrap(), &key)
                .unwrap();
        let profile =
            keychain::decrypt_with_key(fields["cursor-account-profile"].as_str().unwrap(), &key)
                .unwrap();
        assert_eq!(access, JWT);
        assert_eq!(refresh, JWT);
        assert!(profile.contains("a@b.c"));

        // Windows AES-256-GCM 密钥也能完整写入并解密回读
        let win_key = keychain::SafeStorageKey::WindowsAes256Gcm([0x5Au8; 32]);
        let win_slot = write_active_login(
            &path,
            &win_key,
            &ClientLogin {
                access_token: JWT.into(),
                refresh_token: JWT.into(),
                email: "win@b.c".into(),
            },
        )
        .unwrap();
        assert_eq!(win_slot, account_scope(JWT));
        let root2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accounts2: serde_json::Value =
            serde_json::from_str(root2["cursor-accounts"].as_str().unwrap()).unwrap();
        let fields2 = &accounts2["accounts"][&win_slot];
        assert_eq!(
            keychain::decrypt_with_key(fields2["cursor-access-token"].as_str().unwrap(), &win_key)
                .unwrap(),
            JWT
        );
    }

    #[test]
    fn write_active_login_encrypts_generated_machine_id_on_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sand-secrets.json");
        let key = keychain::SafeStorageKey::MacOsAes128Cbc(keychain::derive_key("fresh-key"));
        write_active_login(
            &path,
            &key,
            &ClientLogin {
                access_token: JWT.into(),
                refresh_token: JWT.into(),
                email: "fresh@b.c".into(),
            },
        )
        .unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let enc_mid = root["cursor-machine-id"].as_str().unwrap();
        let dec_mid = keychain::decrypt_with_key(enc_mid, &key).unwrap();
        assert!(uuid::Uuid::parse_str(&dec_mid).is_ok());
        assert_ne!(enc_mid, dec_mid);
    }
}
