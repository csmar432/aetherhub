//! 内置号池公共轻量工具底座（去冗余 SSOT）。
//!
//! 统一封装 10 个内置号池共用的：
//! - 按账号作用域隔离的有界异步单飞互斥锁（杜绝无界增长与 poisoned panic）；
//! - 时间戳（秒/毫秒）、Bearer 前缀剥离、小写 hex / SHA-256；
//! - Chromium / Electron / SQLite WAL 快照只读拷贝（`TempSqliteCopy`，Drop 自动清理）；
//! - 跨平台用户目录定位；
//! - Set-Cookie 删除指令判定（`Max-Age<=0` / `Expires=1970` / `deleted`）；
//! - 本机客户端凭证统一落库合并（保留已有模型与开关状态）。

use aetherhub_core::Result;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use aetherhub_store::keys::key_provider_secret;
use aetherhub_store::{Db, SecretStore};
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// 跨渠道共享的有界单飞异步互斥锁表（按 `namespace:key` 隔离，自动回收无争用项）。
static ASYNC_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();

pub fn async_lock_for(namespace: &str, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let map = ASYNC_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let full = format!("{namespace}:{key}");
    if guard.len() > 512 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    guard
        .entry(full)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn strip_bearer(raw: &str) -> String {
    let t = raw.trim();
    t.strip_prefix("Bearer ")
        .or_else(|| t.strip_prefix("bearer "))
        .unwrap_or(t)
        .trim()
        .to_string()
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_hex(input: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(input);
    hex_lower(&h.finalize())
}

pub fn user_home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty() && v.to_str().is_none_or(|s| !s.trim().is_empty()))
        .map(PathBuf::from)
}

/// 判定一条 `Set-Cookie` 响应头是否属于删除/清空指令（`Max-Age<=0`、`Expires=1970`、`deleted` 或空值）。
pub fn is_cookie_deletion(raw_set_cookie: &str) -> bool {
    let mut parts = raw_set_cookie.split(';');
    let Some(first) = parts.next() else {
        return true;
    };
    let Some((_, val)) = first.split_once('=') else {
        return true;
    };
    let v = val.trim();
    if v.is_empty() || v == "\"\"" || v.eq_ignore_ascii_case("deleted") {
        return true;
    }
    for attr in parts {
        let a = attr.trim();
        let lower = a.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("max-age=") {
            if rest.trim().parse::<i64>().map(|n| n <= 0).unwrap_or(false) {
                return true;
            }
        } else if let Some(rest) = lower.strip_prefix("expires=") {
            if rest.contains("1970") || rest.contains("1969") {
                return true;
            }
        }
    }
    false
}

/// 安全的本地 SQLite 快照（同步拷贝主库 + `-wal` + `-shm` 到独立临时目录，Drop 自动清理）。
pub struct TempSqliteCopy {
    dir: PathBuf,
    pub db_path: PathBuf,
}

impl TempSqliteCopy {
    pub fn copy_from(src: &Path, prefix: &str) -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("snapshot.sqlite");
        std::fs::copy(src, &db_path)?;
        let src_str = src.to_string_lossy();
        for suffix in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{src_str}{suffix}"));
            if side.exists() {
                let dst_side = dir.join(format!("snapshot.sqlite{suffix}"));
                let _ = std::fs::copy(&side, &dst_side);
            }
        }
        Ok(Self { dir, db_path })
    }
}

impl Drop for TempSqliteCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 统一本机客户端收割入库（按名称查找已有行，合并种子模型列表并保留已有启用状态）。
#[allow(clippy::too_many_arguments)]
pub fn upsert_local_pool_provider(
    db: &Db,
    secrets: &dyn SecretStore,
    name: &str,
    website: &str,
    base_url: &str,
    api_format: ApiFormat,
    secret_payload: String,
    seed_models: &[&str],
) -> Result<KeyProvider> {
    let existing = key_providers::list(db)
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name) && p.api_format == api_format);

    let mut models: Vec<String> = existing
        .as_ref()
        .map(|p| p.models.clone())
        .unwrap_or_default();
    for m in seed_models {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: existing.as_ref().map(|p| p.id.clone()),
        name: name.to_string(),
        website: Some(website.to_string()),
        base_url: base_url.to_string(),
        api_format,
        auth_field: AuthField::AuthToken,
        api_key: Some(secret_payload),
        models,
        enabled: Some(existing.as_ref().map(|p| p.enabled).unwrap_or(true)),
    };
    key_providers::save(db, secrets, input)
}

/// 分配一个与已有名称列表不冲突的候选名：若 `base` 未占用则返回 `base`，
/// 否则依次尝试 `{base}-2`、`{base}-3`、…… 直到未占用（大小写不敏感）。
pub fn next_unused_name(existing_names: &[String], base: &str) -> String {
    let trimmed = base.trim();
    let base_name = if trimmed.is_empty() {
        "Account"
    } else {
        trimmed
    };
    if !existing_names
        .iter()
        .any(|n| n.trim().eq_ignore_ascii_case(base_name))
    {
        return base_name.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base_name}-{n}");
        if !existing_names
            .iter()
            .any(|existing| existing.trim().eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        n += 1;
    }
}

/// 从 JWT payload（仅做 base64url 解码，不校验签名）提取首个非空账号身份字段。
pub fn jwt_claim_identity(token: &str) -> Option<String> {
    let cleaned = strip_bearer(token);
    let mut parts = cleaned.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() || payload_b64.is_empty() {
        return None;
    }
    let unpadded = payload_b64.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(unpadded)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(unpadded))
        .ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let obj = val.as_object()?;
    const CLAIM_KEYS: &[&str] = &[
        "sub",
        "uid",
        "user_id",
        "userId",
        "email",
        "phone",
        "preferred_username",
        "account_id",
        "openid",
    ];
    for &key in CLAIM_KEYS {
        if let Some(v) = obj.get(key) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            if let Some(n) = v.as_i64() {
                return Some(n.to_string());
            }
            if let Some(n) = v.as_u64() {
                return Some(n.to_string());
            }
        }
    }
    None
}

/// 将稳定账号标识裁剪为简短可读的名称后缀（邮箱取 `@` 前段，长 UID 取末 6 位）。
pub fn short_identity_suffix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((local, _)) = trimmed.split_once('@') {
        let local = local.trim();
        if !local.is_empty() {
            return Some(local.chars().take(16).collect());
        }
    }
    let char_count = trimmed.chars().count();
    if char_count <= 12 {
        Some(trimmed.to_string())
    } else {
        let tail: String = trimmed.chars().skip(char_count.saturating_sub(6)).collect();
        Some(tail)
    }
}

fn matches_local_desktop_prefix(api_format: ApiFormat, name: &str) -> bool {
    let n = name.trim();
    match api_format {
        ApiFormat::Workbuddy => n.starts_with(super::workbuddy::LOCAL_PROVIDER_NAME),
        ApiFormat::Trae => {
            n.starts_with(super::trae::LOCAL_PROVIDER_NAME_CN)
                || n.starts_with(super::trae::LOCAL_PROVIDER_NAME_INTL)
                || n.starts_with("Trae SOLO")
        }
        ApiFormat::Catpaw => n.starts_with(super::catpaw::LOCAL_PROVIDER_NAME),
        ApiFormat::Codearts => n.starts_with(super::codearts::LOCAL_PROVIDER_NAME),
        ApiFormat::Loomy => n.starts_with(super::loomy::LOCAL_PROVIDER_NAME),
        ApiFormat::Quwork => n.starts_with(super::quwork::LOCAL_PROVIDER_NAME),
        ApiFormat::Raccoon => n.starts_with(super::raccoon::LOCAL_PROVIDER_NAME),
        ApiFormat::Kimicode => n.starts_with(super::kimicode::LOCAL_PROVIDER_NAME),
        ApiFormat::QwenCode => n.starts_with(super::qwen_code::LOCAL_PROVIDER_NAME),
        ApiFormat::Iflow => n.starts_with(super::iflow::LOCAL_PROVIDER_NAME),
        ApiFormat::BailianCoding => n.starts_with(super::bailian_coding::LOCAL_PROVIDER_NAME),
        ApiFormat::OpencodeZen => n.starts_with(super::opencode_zen::LOCAL_PROVIDER_NAME),
        ApiFormat::AmazonQuick => n.starts_with(super::amazon_quick::LOCAL_PROVIDER_NAME),
        ApiFormat::Doubao => n.starts_with("豆包桌面端"),
        _ => false,
    }
}

/// 身份感知的本机客户端收割入库：
/// - 若 `incoming_identity` 非空：按同 `api_format` 逐行比对解密凭证的稳定账号身份；
///   命中则原位更新该行（保留 `id`/`name`/`enabled` 并合并模型），未命中则自动分配不冲突名称新建一行；
/// - 若 `incoming_identity` 为空：退回旧逻辑按 `base_name` + `api_format` 匹配更新。
#[allow(clippy::too_many_arguments)]
pub fn upsert_local_pool_provider_with_identity(
    db: &Db,
    secrets: &dyn SecretStore,
    base_name: &str,
    display_suffix: Option<&str>,
    website: &str,
    base_url: &str,
    api_format: ApiFormat,
    secret_payload: String,
    seed_models: &[&str],
    incoming_identity: Option<&str>,
    identity_extractor: fn(&str) -> Option<String>,
) -> Result<KeyProvider> {
    let all = key_providers::list(db).unwrap_or_default();
    let incoming_id = incoming_identity.map(str::trim).filter(|s| !s.is_empty());

    let (existing, target_name) = if let Some(inc_id) = incoming_id {
        let matched = all.iter().find(|p| {
            if p.api_format != api_format {
                return false;
            }
            secrets
                .get(&key_provider_secret(&p.id))
                .ok()
                .flatten()
                .and_then(|s| identity_extractor(s.expose()))
                .is_some_and(|stored_id| stored_id.trim().eq_ignore_ascii_case(inc_id))
        });
        if let Some(found) = matched {
            (Some(found.clone()), found.name.clone())
        } else {
            let all_names: Vec<String> = all.iter().map(|p| p.name.clone()).collect();
            let candidate = if !all_names
                .iter()
                .any(|n| n.trim().eq_ignore_ascii_case(base_name))
            {
                base_name.to_string()
            } else if let Some(suffix) = display_suffix.map(str::trim).filter(|s| !s.is_empty()) {
                format!("{base_name}-{suffix}")
            } else {
                base_name.to_string()
            };
            let unique_name = next_unused_name(&all_names, &candidate);
            (None, unique_name)
        }
    } else {
        let matched = all
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(base_name) && p.api_format == api_format)
            .cloned();
        let name = matched
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| base_name.to_string());
        (matched, name)
    };

    let mut models: Vec<String> = existing
        .as_ref()
        .map(|p| p.models.clone())
        .unwrap_or_default();
    for m in seed_models {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: existing.as_ref().map(|p| p.id.clone()),
        name: target_name,
        website: Some(website.to_string()),
        base_url: base_url.to_string(),
        api_format,
        auth_field: AuthField::AuthToken,
        api_key: Some(secret_payload),
        models,
        enabled: Some(existing.as_ref().map(|p| p.enabled).unwrap_or(true)),
    };
    key_providers::save(db, secrets, input)
}

/// 判定后台 `auto_resync_local` 是否允许将本机桌面端最新凭证写回指定 `provider`：
/// - 若本机凭证与库内凭证均能提取稳定账号身份，则必须大小写不敏感完全一致（防止桌面端切号后污染账号 #1）；
/// - 若任一方缺失稳定身份，仅当 `provider.name` 属于对应平台本机桌面端前缀时才允许回退同步。
pub fn provider_matches_local_identity(
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    local_payload: &str,
    identity_extractor: fn(&str) -> Option<String>,
) -> bool {
    let local_id = identity_extractor(local_payload)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let stored_id = secrets
        .get(&key_provider_secret(&provider.id))
        .ok()
        .flatten()
        .and_then(|s| identity_extractor(s.expose()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    match (local_id, stored_id) {
        (Some(loc), Some(stored)) => loc.eq_ignore_ascii_case(&stored),
        _ => matches_local_desktop_prefix(provider.api_format, &provider.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::MemorySecrets;

    fn test_extract_uid(raw: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(raw).ok()?;
        v.get("uid")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    #[test]
    fn cookie_deletion_detects_max_age_zero_and_1970_and_empty() {
        assert!(is_cookie_deletion("sessionid=; Path=/"));
        assert!(is_cookie_deletion("sessionid=deleted; Path=/"));
        assert!(is_cookie_deletion("sessionid=abc; Max-Age=0; Path=/"));
        assert!(is_cookie_deletion(
            "sessionid=abc; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
        ));
        assert!(!is_cookie_deletion(
            "sessionid=live_val; Max-Age=86400; Path=/; HttpOnly"
        ));
    }

    #[test]
    fn strip_bearer_and_sha256_are_consistent() {
        assert_eq!(strip_bearer("  Bearer tok_123  "), "tok_123");
        assert_eq!(strip_bearer("bearer tok_456"), "tok_456");
        assert_eq!(strip_bearer("tok_789"), "tok_789");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn next_unused_name_handles_collisions_and_gaps() {
        let empty: Vec<String> = vec![];
        assert_eq!(next_unused_name(&empty, "WorkBuddy"), "WorkBuddy");

        let only_two = vec!["WorkBuddy-2".to_string()];
        assert_eq!(next_unused_name(&only_two, "WorkBuddy"), "WorkBuddy");

        let with_gap = vec!["WorkBuddy".to_string(), "workbuddy-3".to_string()];
        assert_eq!(next_unused_name(&with_gap, "WorkBuddy"), "WorkBuddy-2");

        let full = vec![
            "WorkBuddy".to_string(),
            "WorkBuddy-2".to_string(),
            "WorkBuddy-3".to_string(),
        ];
        assert_eq!(next_unused_name(&full, "WorkBuddy"), "WorkBuddy-4");
    }

    #[test]
    fn jwt_claim_identity_extracts_standard_claims() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#);
        let payload_sub = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"user_abc","email":"a@example.com"}"#);
        let jwt_sub = format!("{header}.{payload_sub}.sig");
        assert_eq!(jwt_claim_identity(&jwt_sub).as_deref(), Some("user_abc"));

        let payload_uid_num =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"uid":987654}"#);
        let jwt_num = format!("Bearer {header}.{payload_uid_num}.sig");
        assert_eq!(jwt_claim_identity(&jwt_num).as_deref(), Some("987654"));

        assert_eq!(jwt_claim_identity("not-a-jwt"), None);
    }

    #[test]
    fn upsert_local_pool_provider_with_identity_keeps_two_accounts_and_updates_in_place() {
        let db = Db::open_in_memory().unwrap();
        let secrets = MemorySecrets::new();

        // 1. First local harvest: Account A
        let acct_a = upsert_local_pool_provider_with_identity(
            &db,
            &secrets,
            super::super::workbuddy::LOCAL_PROVIDER_NAME,
            Some("alice"),
            "https://www.workbuddy.cn",
            "https://copilot.tencent.com",
            ApiFormat::Workbuddy,
            r#"{"accessToken":"tok_a1","uid":"uid_a"}"#.into(),
            &["glm-5.0"],
            Some("uid_a"),
            test_extract_uid,
        )
        .unwrap();
        assert_eq!(acct_a.name, super::super::workbuddy::LOCAL_PROVIDER_NAME);

        // 2. Second local harvest after desktop client switches to Account B -> creates a NEW row
        let acct_b = upsert_local_pool_provider_with_identity(
            &db,
            &secrets,
            super::super::workbuddy::LOCAL_PROVIDER_NAME,
            Some("bob"),
            "https://www.workbuddy.cn",
            "https://copilot.tencent.com",
            ApiFormat::Workbuddy,
            r#"{"accessToken":"tok_b1","uid":"uid_b"}"#.into(),
            &["glm-5.0"],
            Some("uid_b"),
            test_extract_uid,
        )
        .unwrap();
        assert_ne!(acct_a.id, acct_b.id);
        assert_eq!(
            acct_b.name,
            format!("{}-bob", super::super::workbuddy::LOCAL_PROVIDER_NAME)
        );
        assert_eq!(key_providers::list(&db).unwrap().len(), 2);

        // 3. Re-importing Account A updates Account A in-place without touching Account B
        let acct_a2 = upsert_local_pool_provider_with_identity(
            &db,
            &secrets,
            super::super::workbuddy::LOCAL_PROVIDER_NAME,
            Some("alice"),
            "https://www.workbuddy.cn",
            "https://copilot.tencent.com",
            ApiFormat::Workbuddy,
            r#"{"accessToken":"tok_a2","uid":"UID_A"}"#.into(),
            &["glm-5.0", "deepseek-v3"],
            Some("UID_A"),
            test_extract_uid,
        )
        .unwrap();
        assert_eq!(acct_a2.id, acct_a.id);
        assert_eq!(acct_a2.name, acct_a.name);
        assert_eq!(key_providers::list(&db).unwrap().len(), 2);
        let secret_a = secrets
            .get(&key_provider_secret(&acct_a.id))
            .unwrap()
            .unwrap();
        let secret_b = secrets
            .get(&key_provider_secret(&acct_b.id))
            .unwrap()
            .unwrap();
        assert!(secret_a.expose().contains("tok_a2"));
        assert!(secret_b.expose().contains("tok_b1"));
    }

    #[test]
    fn provider_matches_local_identity_blocks_cross_account_resync_even_on_local_name() {
        let db = Db::open_in_memory().unwrap();
        let secrets = MemorySecrets::new();

        let acct_a = upsert_local_pool_provider_with_identity(
            &db,
            &secrets,
            super::super::workbuddy::LOCAL_PROVIDER_NAME,
            None,
            "https://www.workbuddy.cn",
            "https://copilot.tencent.com",
            ApiFormat::Workbuddy,
            r#"{"accessToken":"tok_a","uid":"uid_a"}"#.into(),
            &["glm-5.0"],
            Some("uid_a"),
            test_extract_uid,
        )
        .unwrap();

        // Same identity -> allowed
        assert!(provider_matches_local_identity(
            &secrets,
            &acct_a,
            r#"{"accessToken":"tok_a_new","uid":"UID_A"}"#,
            test_extract_uid,
        ));
        // Different identity -> BLOCKED even though acct_a.name == LOCAL_PROVIDER_NAME!
        assert!(!provider_matches_local_identity(
            &secrets,
            &acct_a,
            r#"{"accessToken":"tok_b","uid":"uid_b"}"#,
            test_extract_uid,
        ));
        // Missing identity on local payload -> falls back to local desktop prefix check
        assert!(provider_matches_local_identity(
            &secrets,
            &acct_a,
            r#"{"accessToken":"tok_no_uid"}"#,
            test_extract_uid,
        ));
    }
}
