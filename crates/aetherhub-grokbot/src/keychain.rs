//! Electron `safeStorage` 的跨平台加解密实现：
//!
//! - **macOS**：钥匙串里存一段口令（service = `"Grok Bot Safe Storage"`），
//!   数据 = `base64("v10" + AES-128-CBC(pbkdf2_sha1(口令, "saltysalt", 1003, 16), IV = 16 个空格))`。
//! - **Windows**：对齐 Chromium `os_crypt/sync/os_crypt_win.cc`：
//!   `%APPDATA%\Grok Bot\Local State` 里 `os_crypt.encrypted_key` 是 `base64("DPAPI" + DPAPI(32B AES-256 密钥))`；
//!   数据 = `base64("v10" + 12B nonce + AES-256-GCM(32B 密钥, nonce, 明文) + 16B tag)`，
//!   同时兼容早期无 `v10` 前缀的纯 DPAPI 密文读取。
//!
//! Grok Bot 是 Electron 应用，`sand-secrets.json` / `gateway-descriptor.json` 里的加密字段都走这套协议。

use aetherhub_core::{AppError, ErrorCode, Result};

#[cfg(target_os = "macos")]
const SAFE_STORAGE_SERVICES: &[&str] = &["Grok Bot Safe Storage", "Grok Bot"];
#[cfg(any(target_os = "macos", test))]
const SALT: &[u8] = b"saltysalt";
#[cfg(any(target_os = "macos", test))]
const ITERATIONS: u32 = 1003;
const ENVELOPE_PREFIX: &[u8] = b"v10";
const ENVELOPE_PREFIX_V11: &[u8] = b"v11";
const GCM_NONCE_LEN: usize = 12;
#[cfg(any(target_os = "windows", test))]
const DPAPI_PREFIX: &[u8] = b"DPAPI";

/// 当前平台解析好的 Electron `safeStorage` 对称密钥。
#[derive(Clone)]
#[allow(dead_code)]
pub enum SafeStorageKey {
    MacOsAes128Cbc([u8; 16]),
    WindowsAes256Gcm([u8; 32]),
}

/// 加载当前操作系统的 Grok Bot `safeStorage` 密钥。
pub fn load_key() -> Result<SafeStorageKey> {
    #[cfg(target_os = "macos")]
    {
        let pw = safe_storage_password()?;
        Ok(SafeStorageKey::MacOsAes128Cbc(derive_key(&pw)))
    }
    #[cfg(target_os = "windows")]
    {
        let key = load_windows_master_key()?;
        Ok(SafeStorageKey::WindowsAes256Gcm(key))
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        Err(AppError::new(
            ErrorCode::UnsupportedPlatform,
            "读取 Grok Bot 凭证目前支持 macOS 与 Windows。",
        ))
    }
}

/// 从钥匙串取 macOS safeStorage 口令。GUI 应用首次调用会弹「允许访问钥匙串」。
#[cfg(target_os = "macos")]
pub fn safe_storage_password() -> Result<String> {
    for service in SAFE_STORAGE_SERVICES {
        let out = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", service, "-w"])
            .output();
        if let Ok(out) = out {
            if out.status.success() {
                let pw = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !pw.is_empty() {
                    return Ok(pw);
                }
            }
        }
    }
    Err(AppError::new(
        ErrorCode::SecretMissing,
        "钥匙串里没有 Grok Bot 的 safeStorage 口令。",
    )
    .with_hint("确认 Grok Bot 已安装并至少登录过一次；若刚弹了钥匙串授权，点「始终允许」后重试。"))
}

/// 从 `Local State` JSON 文本中提取去掉 `"DPAPI"` 前缀后的密文主密钥字节。
#[cfg(any(target_os = "windows", test))]
pub fn parse_local_state_encrypted_key(local_state_json: &str) -> Result<Vec<u8>> {
    use base64::Engine;

    let root: serde_json::Value =
        serde_json::from_str(local_state_json.trim_start_matches('\u{feff}'))
            .map_err(|_| AppError::internal("Grok Bot 的 Local State 不是合法 JSON。"))?;
    let b64 = root
        .get("os_crypt")
        .and_then(|v| v.get("encrypted_key"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::SecretMissing,
                "Grok Bot 的 Local State 里没有 os_crypt.encrypted_key。",
            )
            .with_hint("请先打开 Grok Bot 并登录一次，让它初始化加密主密钥。")
        })?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| AppError::internal("os_crypt.encrypted_key 不是合法 base64。"))?;
    if raw.len() <= DPAPI_PREFIX.len() || &raw[..DPAPI_PREFIX.len()] != DPAPI_PREFIX {
        return Err(AppError::internal(
            "os_crypt.encrypted_key 缺少 DPAPI 前缀。",
        ));
    }
    Ok(raw[DPAPI_PREFIX.len()..].to_vec())
}

#[cfg(target_os = "windows")]
fn load_windows_master_key() -> Result<[u8; 32]> {
    let path = crate::app::user_data_dir().join("Local State");
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        AppError::new(
            ErrorCode::SecretMissing,
            "没找到 Grok Bot 的 Local State 文件。",
        )
        .with_hint("确认已在当前 Windows 用户下安装并至少打开过一次 Grok Bot。")
    })?;
    let dpapi_blob = parse_local_state_encrypted_key(&raw)?;
    let plain = dpapi_unprotect(&dpapi_blob)?;
    let key: [u8; 32] = plain.try_into().map_err(|_| {
        AppError::new(
            ErrorCode::SecretMissing,
            "DPAPI 解出的 Grok Bot 主密钥长度不是 32 字节。",
        )
    })?;
    Ok(key)
}

/// 直接 `#[link]` Windows `crypt32` / `kernel32` 调用 DPAPI，不引入整棵 `windows-sys` 依赖树。
#[cfg(target_os = "windows")]
fn dpapi_unprotect(encrypted: &[u8]) -> Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            p_data_in: *mut DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *mut DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    let mut input = encrypted.to_vec();
    let mut in_blob = DataBlob {
        cb_data: u32::try_from(input.len())
            .map_err(|_| AppError::internal("DPAPI 密文长度溢出。"))?,
        pb_data: input.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };

    // CRYPTPROTECT_UI_FORBIDDEN = 0x1：后台调用不弹系统窗。
    let ok = unsafe {
        CryptUnprotectData(
            &mut in_blob,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            0x1,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return Err(AppError::new(
            ErrorCode::SecretMissing,
            "Windows DPAPI 解密 Grok Bot 主密钥失败。",
        )
        .with_hint("需在与 Grok Bot 相同的 Windows 登录用户下运行 AetherHub；如重装过系统请重新登录 Grok Bot。"));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
    let out = slice.to_vec();
    unsafe {
        LocalFree(out_blob.pb_data.cast::<c_void>());
    }
    Ok(out)
}

/// 由 macOS 钥匙串口令派生 AES-128 密钥。
#[cfg(any(target_os = "macos", test))]
pub fn derive_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), SALT, ITERATIONS, &mut key);
    key
}

/// 打成 macOS Electron safeStorage 的 v10 信封（AES-128-CBC）。
pub fn encrypt(plain: &str, key: &[u8; 16]) -> String {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    use base64::Engine;

    let iv = [0x20u8; 16];
    let enc = cbc::Encryptor::<aes::Aes128>::new(key.into(), &iv.into());
    let ct = enc.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    let mut raw = ENVELOPE_PREFIX.to_vec();
    raw.extend(ct);
    base64::engine::general_purpose::STANDARD.encode(raw)
}

/// 解一个 macOS safeStorage 字段（AES-128-CBC）。
pub fn decrypt(value_b64: &str, key: &[u8; 16]) -> Result<String> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    use base64::Engine;

    let raw = base64::engine::general_purpose::STANDARD
        .decode(value_b64.trim())
        .map_err(|_| AppError::internal("Grok Bot 加密字段不是合法 base64。"))?;
    if raw.len() < ENVELOPE_PREFIX.len() || &raw[..ENVELOPE_PREFIX.len()] != ENVELOPE_PREFIX {
        return Err(AppError::internal("Grok Bot 加密字段不是 v10 信封。"));
    }
    let iv = [0x20u8; 16];
    let dec = cbc::Decryptor::<aes::Aes128>::new(key.into(), &iv.into());
    let plain = dec
        .decrypt_padded_vec_mut::<Pkcs7>(&raw[ENVELOPE_PREFIX.len()..])
        .map_err(|_| {
            AppError::new(ErrorCode::SecretMissing, "Grok Bot 凭证解密失败。").with_hint(
                "钥匙串里的 safeStorage 口令与数据不匹配——多半是重装过 Grok Bot；重新登录一次即可。",
            )
        })?;
    String::from_utf8(plain).map_err(|_| AppError::internal("Grok Bot 解密结果不是 UTF-8。"))
}

/// 打成 Windows Electron safeStorage 的 v10 信封（`"v10" || nonce[12] || AES-256-GCM(ct || tag)`）。
pub fn encrypt_windows_gcm(
    plain: &str,
    key: &[u8; 32],
    nonce: &[u8; GCM_NONCE_LEN],
) -> Result<String> {
    use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
    use base64::Engine;

    let cipher = Aes256Gcm::new(key.into());
    let ct = cipher
        .encrypt(Nonce::from_slice(nonce), plain.as_bytes())
        .map_err(|_| AppError::internal("Windows safeStorage AES-256-GCM 加密失败。"))?;
    let mut raw = Vec::with_capacity(ENVELOPE_PREFIX.len() + GCM_NONCE_LEN + ct.len());
    raw.extend_from_slice(ENVELOPE_PREFIX);
    raw.extend_from_slice(nonce);
    raw.extend_from_slice(&ct);
    Ok(base64::engine::general_purpose::STANDARD.encode(raw))
}

/// 解一个 Windows safeStorage 字段（`"v10"` / `"v11"` + AES-256-GCM；无前缀时在 Windows 上回退纯 DPAPI）。
pub fn decrypt_windows_gcm(value_b64: &str, key: &[u8; 32]) -> Result<String> {
    use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
    use base64::Engine;

    let raw = base64::engine::general_purpose::STANDARD
        .decode(value_b64.trim())
        .map_err(|_| AppError::internal("Grok Bot 加密字段不是合法 base64。"))?;
    let has_v10 = raw.len() >= ENVELOPE_PREFIX.len()
        && (&raw[..ENVELOPE_PREFIX.len()] == ENVELOPE_PREFIX
            || &raw[..ENVELOPE_PREFIX_V11.len()] == ENVELOPE_PREFIX_V11);
    if !has_v10 {
        #[cfg(target_os = "windows")]
        {
            let plain = dpapi_unprotect(&raw)?;
            return String::from_utf8(plain)
                .map_err(|_| AppError::internal("Grok Bot DPAPI 解密结果不是 UTF-8。"));
        }
        #[cfg(not(target_os = "windows"))]
        {
            return Err(AppError::internal("Grok Bot 加密字段不是 v10 信封。"));
        }
    }
    let body = &raw[ENVELOPE_PREFIX.len()..];
    if body.len() <= GCM_NONCE_LEN + 16 {
        return Err(AppError::internal("Grok Bot AES-GCM 信封长度不完整。"));
    }
    let (nonce, ciphertext) = body.split_at(GCM_NONCE_LEN);
    let cipher = Aes256Gcm::new(key.into());
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| {
            AppError::new(ErrorCode::SecretMissing, "Grok Bot 凭证解密失败。").with_hint(
                "Local State 主密钥与数据不匹配——多半是重装过 Grok Bot；重新登录一次即可。",
            )
        })?;
    String::from_utf8(plain).map_err(|_| AppError::internal("Grok Bot 解密结果不是 UTF-8。"))
}

/// 统一的平台感知加密入口。
pub fn encrypt_with_key(plain: &str, key: &SafeStorageKey) -> Result<String> {
    match key {
        SafeStorageKey::MacOsAes128Cbc(k) => Ok(encrypt(plain, k)),
        SafeStorageKey::WindowsAes256Gcm(k) => {
            let id = uuid::Uuid::new_v4();
            let mut nonce = [0u8; GCM_NONCE_LEN];
            nonce.copy_from_slice(&id.as_bytes()[..GCM_NONCE_LEN]);
            encrypt_windows_gcm(plain, k, &nonce)
        }
    }
}

/// 统一的平台感知解密入口。
pub fn decrypt_with_key(value_b64: &str, key: &SafeStorageKey) -> Result<String> {
    match key {
        SafeStorageKey::MacOsAes128Cbc(k) => decrypt(value_b64, k),
        SafeStorageKey::WindowsAes256Gcm(k) => decrypt_windows_gcm(value_b64, k),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn round_trip_matches_electron_safe_storage_shape() {
        let key = derive_key("2+y7KT2VvjXoIN2O/zY5Lw==");
        let ct = encrypt(r#"{"email":"a@b.c"}"#, &key);
        assert_eq!(decrypt(&ct, &key).unwrap(), r#"{"email":"a@b.c"}"#);
    }

    #[test]
    fn wrong_key_is_reported_as_secret_missing() {
        let key = derive_key("right");
        let ct = encrypt("x", &key);
        let err = decrypt(&ct, &derive_key("wrong")).unwrap_err();
        assert_eq!(err.code, ErrorCode::SecretMissing);
    }

    #[test]
    fn non_v10_envelope_is_rejected() {
        let key = derive_key("k");
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"v11zzzz");
        assert!(decrypt(&b64, &key).is_err());
    }

    #[test]
    fn windows_aes_256_gcm_round_trip_and_wrong_key_detection() {
        let key = [0x42u8; 32];
        let nonce = [0x11u8; GCM_NONCE_LEN];
        let ct = encrypt_windows_gcm(r#"{"email":"win@grok.test"}"#, &key, &nonce).unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&ct)
            .unwrap();
        assert_eq!(&raw[..3], b"v10");
        assert_eq!(&raw[3..15], &nonce);
        assert_eq!(
            decrypt_windows_gcm(&ct, &key).unwrap(),
            r#"{"email":"win@grok.test"}"#
        );

        let wrong_key = [0x99u8; 32];
        let err = decrypt_windows_gcm(&ct, &wrong_key).unwrap_err();
        assert_eq!(err.code, ErrorCode::SecretMissing);
    }

    #[test]
    fn local_state_encrypted_key_strips_dpapi_prefix() {
        let mut payload = b"DPAPI".to_vec();
        payload.extend_from_slice(&[1, 2, 3, 4, 5]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        let json = serde_json::json!({
            "os_crypt": { "encrypted_key": b64 }
        })
        .to_string();
        assert_eq!(
            parse_local_state_encrypted_key(&json).unwrap(),
            vec![1, 2, 3, 4, 5]
        );
    }
}
