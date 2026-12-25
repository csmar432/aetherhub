//! 分发子密钥（Sub-Keys）、`KeyRing` 内存常量时间鉴权、先跑后付（Run-Pay）对账单与 Nexus Cursor JWT。
//!
//! 设计要点：
//! - `gateway_sub_keys` 表只存 SHA-256 `key_hash`、`key_hint` 与 `secret_ref`（`subkey/<id>`），明文 `nxk-<32hex>`
//!   只落 `secrets` 表，严格遵守 `aetherhub-store`「业务表零明文凭证」的不变量。
//! - 热路径零查库：`KeyRing` 由 `GatewayService` 与运行中的 `Gateway` 通过 `Arc<RwLock<KeyRing>>` 共享，
//!   同时索引主口令 `nx-…`、子密钥 `nxk-…` 哈希与 `nx_sub:<id>` / `nx_master` 三段式 Cursor JWT；
//!   轮换主口令（`rotate_api_key`）或增删改子密钥都会原地刷新 `KeyRing`，在途网关无需重启立即生效。
//! - 配额（`quota_micros`）与每分钟请求上限（`rpm_limit`）在 `RuntimeSubKey` 内用原子计数与 60s 滑窗实时拦停，
//!   请求收尾（含中途断开的流式 SSE）同步扣减 `used_micros` 并落库。

use crate::channel_store::{default_multiplier_bps, MAX_MULTIPLIER_BPS};
use crate::ledger::{self, Ledger};
use crate::pricing::MICROS_PER_USD;
use crate::routes::ClientRoutes;
use aetherhub_core::{now_iso, AppError, Result, Secret};
use aetherhub_store::keys::SecretRef;
use aetherhub_store::{Db, SecretStore};
use axum::http::HeaderMap;
use base64::Engine;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use time::OffsetDateTime;
use uuid::Uuid;

/// 2099-01-01T00:00:00Z（未设过期时间时 Nexus Cursor JWT 的默认 `exp`）。
const DEFAULT_JWT_EXP_SECS: i64 = 4_070_908_800;
/// 默认美元兑人民币参考汇率。
pub const DEFAULT_CNY_RATE: f64 = 7.25;
/// 一个 UTC 自然日的毫秒数。
const MS_PER_UTC_DAY: i64 = 86_400_000;

/// 将 Unix 毫秒时间戳折算为 UTC 日索引。
pub fn utc_day(now_ms: i64) -> i64 {
    now_ms.div_euclid(MS_PER_UTC_DAY)
}

// ── 零外部依赖 FIPS 180-4 SHA-256 & RFC 2104 HMAC-SHA256 ────────────────────

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() + 8) % 64 != 0 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner_input = Vec::with_capacity(64 + message.len());
    for &b in &key_block {
        inner_input.push(b ^ 0x36);
    }
    inner_input.extend_from_slice(message);
    let inner_hash = sha256(&inner_input);

    let mut outer_input = [0u8; 64 + 32];
    for (i, &b) in key_block.iter().enumerate() {
        outer_input[i] = b ^ 0x5c;
    }
    outer_input[64..].copy_from_slice(&inner_hash);
    sha256(&outer_input)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)? as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

// ── IPC / RPC DTOs ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyView {
    pub id: String,
    pub label: String,
    pub key_hint: String,
    pub enabled: bool,
    #[serde(default = "default_multiplier_bps")]
    pub multiplier_bps: u32,
    #[serde(default)]
    pub per_request_micros: Option<i64>,
    #[serde(default)]
    pub allowed_channels: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub client_routes: Option<ClientRoutes>,
    #[serde(default)]
    pub quota_micros: Option<i64>,
    #[serde(default)]
    pub used_micros: i64,
    #[serde(default)]
    pub daily_quota_micros: Option<i64>,
    #[serde(default)]
    pub daily_used_micros: i64,
    #[serde(default)]
    pub daily_day_utc: i64,
    pub period_anchor_ms: i64,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<u32>,
    #[serde(default)]
    pub note: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyInput {
    pub label: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub multiplier_bps: Option<u32>,
    #[serde(default)]
    pub per_request_micros: Option<i64>,
    #[serde(default)]
    pub allowed_channels: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub client_routes: Option<ClientRoutes>,
    #[serde(default)]
    pub quota_micros: Option<i64>,
    #[serde(default)]
    pub daily_quota_micros: Option<i64>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<u32>,
    #[serde(default)]
    pub note: Option<String>,
}

/// 更新子密钥。遵循全仓 Patch 约定：`None` 表示不动；
/// - `quota_micros`: `Some(v <= 0)` 清空为不限额；
/// - `daily_quota_micros`: `Some(v <= 0)` 清空为不限日额；
/// - `per_request_micros`: `Some(v < 0)` 清空回按 token 倍率计费；
/// - `expires_at_ms`: `Some(v <= 0)` 清空为永不过期；
/// - `rpm_limit`: `Some(0)` 清空为不限速；
/// - `allowed_channels`: `Some([])` 清空为允许全部通道；
/// - `allowed_models`: `Some([])` 清空为允许全部模型；
/// - `client_routes`: `Some({})` 清空覆盖路由；
/// - `note`: `Some("")` 清空备注。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyPatch {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub multiplier_bps: Option<u32>,
    #[serde(default)]
    pub per_request_micros: Option<i64>,
    #[serde(default)]
    pub allowed_channels: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub client_routes: Option<ClientRoutes>,
    #[serde(default)]
    pub quota_micros: Option<i64>,
    #[serde(default)]
    pub daily_quota_micros: Option<i64>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<u32>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyCreated {
    /// 新生成的完整子密钥明文（`nxk-<32hex>`）。同时落 `SecretStore`，随时可 `reveal`。
    pub key: String,
    pub sub_key: SubKeyView,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyModelBreakdown {
    pub model: String,
    pub calls: i64,
    pub ok_calls: i64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub base_cost_micros: i64,
    pub billed_micros: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubKeyStatement {
    pub sub_key_id: String,
    pub label: String,
    pub period_start_ms: i64,
    pub period_end_ms: i64,
    pub calls: i64,
    pub ok_calls: i64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub base_cost_micros: i64,
    pub billed_micros: i64,
    pub multiplier_bps: u32,
    pub cny_rate: f64,
    pub payable_usd: f64,
    pub payable_cny: f64,
    pub by_model: Vec<SubKeyModelBreakdown>,
    pub receipt_text: String,
}

// ── 三段式 Nexus Cursor JWT ──────────────────────────────────────────────────

fn sanitize_email_slug(raw: &str) -> String {
    let mut slug: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "user".to_string()
    } else {
        slug.chars().take(32).collect()
    }
}

/// 签发三段式 HS256 Nexus Cursor JWT（`eyJ…`），供无感登录本机/远端 Cursor IDE 直连网关。
pub fn mint_cursor_jwt_token(
    sub: &str,
    email_slug: &str,
    expires_at_ms: Option<i64>,
    signing_secret: &str,
) -> Result<String> {
    let secret = signing_secret.trim();
    if secret.is_empty() {
        return Err(AppError::invalid("签名密钥不能为空。"));
    }
    let now_secs = ledger::now_ms() / 1000;
    let exp_secs = expires_at_ms
        .filter(|&ms| ms > 0)
        .map(|ms| ms / 1000)
        .unwrap_or(DEFAULT_JWT_EXP_SECS);
    let slug = sanitize_email_slug(email_slug);
    let header_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"alg":"HS256","typ":"JWT"}"#.as_bytes());
    let payload = json!({
        "iss": "nexus",
        "sub": sub,
        "email": format!("{slug}@nexus.local"),
        "membership_type": "pro",
        "subscription_status": "active",
        "iat": now_secs,
        "exp": exp_secs,
    });
    let payload_b64 =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let sig = hmac_sha256(secret.as_bytes(), signing_input.as_bytes());
    let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
    Ok(format!("{signing_input}.{sig_b64}"))
}

struct ParsedNexusJwt<'a> {
    signing_input: &'a str,
    sig_bytes: Vec<u8>,
    sub: String,
    exp_secs: Option<i64>,
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
        .ok()
}

/// 仅当 token 是 `iss == "nexus"` 的三段式 JWT 时返回解析结果；
/// Cursor 官方 WorkOS JWT（`iss: "https://authentication.cursor.sh"`）返回 `None`。
fn parse_nexus_jwt(token: &str) -> Option<ParsedNexusJwt<'_>> {
    if !token.starts_with("eyJ") {
        return None;
    }
    let first_dot = token.find('.')?;
    let rest = &token[first_dot + 1..];
    let second_dot_rel = rest.find('.')?;
    let second_dot = first_dot + 1 + second_dot_rel;
    let sig_part = &token[second_dot + 1..];
    if sig_part.contains('.') || sig_part.is_empty() {
        return None;
    }
    let header_bytes = b64url_decode(&token[..first_dot])?;
    let payload_bytes = b64url_decode(&token[first_dot + 1..second_dot])?;
    let header: serde_json::Value = serde_json::from_slice(&header_bytes).ok()?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    if payload.get("iss").and_then(|v| v.as_str()) != Some("nexus") {
        return None;
    }
    if header.get("alg").and_then(|v| v.as_str()) != Some("HS256") {
        return Some(ParsedNexusJwt {
            signing_input: &token[..second_dot],
            sig_bytes: Vec::new(),
            sub: String::new(),
            exp_secs: Some(0),
        });
    }
    let sig_bytes = b64url_decode(sig_part).unwrap_or_default();
    let sub = payload
        .get("sub")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let exp_secs = payload.get("exp").and_then(|v| v.as_i64());
    Some(ParsedNexusJwt {
        signing_input: &token[..second_dot],
        sig_bytes,
        sub,
        exp_secs,
    })
}

// ── `KeyRing` 内存运行时鉴权与限流 ───────────────────────────────────────────

pub struct RuntimeSubKey {
    pub id: String,
    pub label: String,
    pub key_hash: [u8; 32],
    pub signing_secret: Vec<u8>,
    pub enabled: bool,
    pub multiplier_bps: u32,
    pub per_request_micros: Option<i64>,
    pub allowed_channels: Option<Vec<String>>,
    pub allowed_models: Option<Vec<String>>,
    pub client_routes: Option<ClientRoutes>,
    pub quota_micros: Option<i64>,
    pub used_micros: AtomicI64,
    pub daily_quota_micros: Option<i64>,
    pub daily_used_micros: AtomicI64,
    pub daily_day_utc: AtomicI64,
    daily_lock: Mutex<()>,
    pub period_anchor_ms: AtomicI64,
    pub expires_at_ms: Option<i64>,
    pub rpm_limit: Option<u32>,
    rpm_window: Mutex<VecDeque<i64>>,
}

impl std::fmt::Debug for RuntimeSubKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeSubKey")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("enabled", &self.enabled)
            .field("multiplier_bps", &self.multiplier_bps)
            .field("used_micros", &self.used_micros.load(Ordering::Relaxed))
            .field("daily_quota_micros", &self.daily_quota_micros)
            .field(
                "daily_used_micros",
                &self.daily_used_micros.load(Ordering::Relaxed),
            )
            .field("daily_day_utc", &self.daily_day_utc.load(Ordering::Relaxed))
            .finish()
    }
}

/// 迭代式双指针通配符匹配，支持任意数量的 `*` 段（输入均已归一化为小写 UTF-8）。
fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

impl RuntimeSubKey {
    pub fn check_active(&self, now_ms: i64) -> std::result::Result<(), AuthError> {
        if !self.enabled {
            return Err(AuthError::Forbidden("sub-key is disabled"));
        }
        if let Some(exp) = self.expires_at_ms {
            if now_ms >= exp {
                return Err(AuthError::Unauthorized("sub-key has expired"));
            }
        }
        Ok(())
    }

    /// 返回按 UTC 自然日自动归零后的当日已用微美元数。
    pub fn current_daily_used(&self, now_ms: i64) -> i64 {
        let today = utc_day(now_ms);
        if self.daily_day_utc.load(Ordering::Acquire) == today {
            return self.daily_used_micros.load(Ordering::Acquire);
        }
        let _guard = self.daily_lock.lock().expect("daily quota lock");
        let stored_day = self.daily_day_utc.load(Ordering::Relaxed);
        if stored_day != today {
            if today > stored_day {
                self.daily_used_micros.store(0, Ordering::Release);
                self.daily_day_utc.store(today, Ordering::Release);
            }
            return 0;
        }
        self.daily_used_micros.load(Ordering::Acquire)
    }

    /// 校验总配额与当日 UTC 自动重置配额。
    pub fn check_quota_at(&self, now_ms: i64) -> std::result::Result<(), AuthError> {
        if let Some(limit) = self.quota_micros {
            if self.used_micros.load(Ordering::Relaxed) >= limit {
                return Err(AuthError::QuotaExceeded(
                    "sub-key quota exceeded: please contact the gateway owner to settle & reset",
                ));
            }
        }
        if let Some(daily_limit) = self.daily_quota_micros {
            if self.current_daily_used(now_ms) >= daily_limit {
                return Err(AuthError::QuotaExceeded("sub-key daily quota exceeded"));
            }
        }
        Ok(())
    }

    pub fn check_quota(&self) -> std::result::Result<(), AuthError> {
        self.check_quota_at(ledger::now_ms())
    }

    pub fn check_and_record_rpm(&self, now_ms: i64) -> std::result::Result<(), AuthError> {
        let Some(limit) = self.rpm_limit.filter(|&n| n > 0) else {
            return Ok(());
        };
        let cutoff = now_ms - 60_000;
        let mut win = self.rpm_window.lock().expect("rpm window");
        while win.front().is_some_and(|&ts| ts <= cutoff) {
            win.pop_front();
        }
        if win.len() >= limit as usize {
            return Err(AuthError::RateLimited("sub-key RPM limit exceeded"));
        }
        win.push_back(now_ms);
        Ok(())
    }

    /// 推理 / 媒体入口统一预检：启用态、过期、配额上限（总 + 日）、60s 滑窗 RPM。
    pub fn enforce_budget(&self, now_ms: i64) -> std::result::Result<(), AuthError> {
        self.check_active(now_ms)?;
        self.check_quota_at(now_ms)?;
        self.check_and_record_rpm(now_ms)
    }

    pub fn allows_channel(&self, channel_id: &str) -> bool {
        match &self.allowed_channels {
            None => true,
            Some(list) if list.is_empty() => true,
            Some(list) => list.iter().any(|c| c.eq_ignore_ascii_case(channel_id)),
        }
    }

    /// 校验子密钥是否允许访问指定模型：支持空值全放行、`*` 全放行、任意 `*` 通配段与大小写不敏感精确匹配，
    /// 并自动对照原始名、剥离 `models/` 后的名称以及剥离 `{channel}/` 后的裸模型名。
    pub fn allows_model(&self, requested_or_target: &str) -> bool {
        let Some(list) = self.allowed_models.as_deref() else {
            return true;
        };
        if list.is_empty() {
            return true;
        }
        let full = requested_or_target.trim().to_ascii_lowercase();
        let no_models = full.strip_prefix("models/").unwrap_or(full.as_str()).trim();
        let bare = no_models
            .rsplit_once('/')
            .map(|(_, rest)| rest.trim())
            .filter(|s| !s.is_empty());

        let matches_candidate = |pat: &str, cand: &str| -> bool {
            if pat.contains('*') {
                glob_match(pat, cand)
            } else {
                pat == cand
            }
        };

        list.iter().any(|raw_pat| {
            let pat = raw_pat.trim().to_ascii_lowercase();
            if pat.is_empty() {
                return false;
            }
            if pat == "*" {
                return true;
            }
            matches_candidate(&pat, &full)
                || matches_candidate(&pat, no_models)
                || bare.is_some_and(|c| matches_candidate(&pat, c))
        })
    }

    /// 仅对照包含 `/` 的限定通配符（或全放行 `*` / 空列表）校验 `{scope}/{model}`，
    /// 防止供应商显示名或渠道名误命中裸模型通配符（如 `*rerank*` 误放行 `rerank-hub/whisper-1`）。
    pub fn allows_scoped_model(&self, qualified: &str) -> bool {
        let Some(list) = self.allowed_models.as_deref() else {
            return true;
        };
        if list.is_empty() {
            return true;
        }
        let full = qualified.trim().to_ascii_lowercase();
        let no_models = full.strip_prefix("models/").unwrap_or(full.as_str()).trim();
        list.iter().any(|raw_pat| {
            let pat = raw_pat.trim().to_ascii_lowercase();
            if pat.is_empty() {
                return false;
            }
            if pat == "*" {
                return true;
            }
            if !pat.contains('/') {
                return false;
            }
            if pat.contains('*') {
                glob_match(&pat, &full) || glob_match(&pat, no_models)
            } else {
                pat == full || pat == no_models
            }
        })
    }

    pub fn add_used_micros(&self, delta: i64) -> i64 {
        self.add_used_micros_at(delta, ledger::now_ms())
    }

    pub fn add_used_micros_at(&self, delta: i64, now_ms: i64) -> i64 {
        if delta <= 0 {
            return self.used_micros.load(Ordering::Relaxed);
        }
        let today = utc_day(now_ms);
        let total = self.used_micros.fetch_add(delta, Ordering::Relaxed) + delta;
        let _guard = self.daily_lock.lock().expect("daily quota lock");
        let stored_day = self.daily_day_utc.load(Ordering::Relaxed);
        if today > stored_day {
            self.daily_used_micros.store(delta, Ordering::Release);
            self.daily_day_utc.store(today, Ordering::Release);
        } else if today == stored_day {
            self.daily_used_micros.fetch_add(delta, Ordering::AcqRel);
        }
        total
    }
}

#[derive(Debug, Clone)]
pub enum AuthPrincipal {
    Anonymous,
    Master,
    SubKey(Arc<RuntimeSubKey>),
}

impl AuthPrincipal {
    /// 用于按身份隔离有状态缓存（如 `previous_response_id`）的稳定键。
    pub fn partition_id(&self) -> String {
        match self {
            AuthPrincipal::Anonymous => "anon".to_string(),
            AuthPrincipal::Master => "master".to_string(),
            AuthPrincipal::SubKey(sk) => format!("sub:{}", sk.id),
        }
    }

    pub fn sub_key(&self) -> Option<&Arc<RuntimeSubKey>> {
        match self {
            AuthPrincipal::SubKey(sk) => Some(sk),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    Unauthorized(&'static str),
    Forbidden(&'static str),
    QuotaExceeded(&'static str),
    RateLimited(&'static str),
}

impl AuthError {
    pub fn status(&self) -> u16 {
        match self {
            AuthError::Unauthorized(_) => 401,
            AuthError::QuotaExceeded(_) => 402,
            AuthError::Forbidden(_) => 403,
            AuthError::RateLimited(_) => 429,
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            AuthError::Unauthorized(m)
            | AuthError::Forbidden(m)
            | AuthError::QuotaExceeded(m)
            | AuthError::RateLimited(m) => m,
        }
    }
}

#[derive(Default)]
pub struct KeyRing {
    master_key: Option<String>,
    by_hash: HashMap<[u8; 32], Arc<RuntimeSubKey>>,
    by_id: HashMap<String, Arc<RuntimeSubKey>>,
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 从 URL 查询串（不含或含前导 `?`）读取指定参数值并做百分号解码。
/// 调用方严禁将返回的凭证值写入 `RequestLog`、错误消息或 tracing 日志。
pub fn extract_query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?.trim_start_matches('?');
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == name {
            let decoded = percent_decode(v).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

impl KeyRing {
    pub fn new(master_key: Option<String>) -> Self {
        Self {
            master_key: master_key.filter(|k| !k.trim().is_empty()),
            by_hash: HashMap::new(),
            by_id: HashMap::new(),
        }
    }

    pub fn set_master_key(&mut self, master_key: Option<String>) {
        self.master_key = master_key.filter(|k| !k.trim().is_empty());
    }

    pub fn master_key(&self) -> Option<&str> {
        self.master_key.as_deref()
    }

    pub fn sub_key_by_id(&self, id: &str) -> Option<Arc<RuntimeSubKey>> {
        self.by_id.get(id).cloned()
    }

    /// 根据用户输入的子密钥明文（`sk-nx-…`）查找有效子密钥。
    pub fn resolve_sub_key_token(&self, token: &str) -> Option<Arc<RuntimeSubKey>> {
        let digest = sha256(token.trim().as_bytes());
        let sk = self.by_hash.get(&digest)?;
        if crate::server::constant_time_eq(&digest, &sk.key_hash) {
            Some(sk.clone())
        } else {
            None
        }
    }

    pub fn upsert_sub_key(&mut self, sk: Arc<RuntimeSubKey>) {
        if let Some(old) = self.by_id.remove(&sk.id) {
            self.by_hash.remove(&old.key_hash);
        }
        self.by_hash.insert(sk.key_hash, sk.clone());
        self.by_id.insert(sk.id.clone(), sk);
    }

    pub fn remove_sub_key(&mut self, id: &str) {
        if let Some(old) = self.by_id.remove(id) {
            self.by_hash.remove(&old.key_hash);
        }
    }

    /// 提取请求头里的凭证字符串（优先 `Authorization: Bearer`，其次 `x-api-key`，最后 `x-goog-api-key`）。
    pub fn extract_token(headers: &HeaderMap) -> Option<&str> {
        let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
        header("authorization")
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| header("x-api-key").filter(|s| !s.is_empty()))
            .or_else(|| header("x-goog-api-key").filter(|s| !s.is_empty()))
    }

    /// 请求头是否显式携带了网关口令或网关签发的 Cursor JWT（供本机回环 `/cursor/*` 判断是否走子密钥管控）。
    pub fn carries_nexus_credential(headers: &HeaderMap) -> bool {
        Self::carries_nexus_credential_with_query(headers, None)
    }

    /// 同 [`Self::carries_nexus_credential`]，同时识别 URL `?key=` 凭证（绝不记录原始查询串）。
    pub fn carries_nexus_credential_with_query(headers: &HeaderMap, query: Option<&str>) -> bool {
        let query_key = extract_query_param(query, "key");
        let Some(tok) = Self::extract_token(headers).or(query_key.as_deref()) else {
            return false;
        };
        tok.starts_with("nx-") || tok.starts_with("nxk-") || parse_nexus_jwt(tok).is_some()
    }

    /// 常量时间校验 `nx-…` / `nxk-…` / `eyJ…`（Cursor JWT），支持 `Authorization`、`x-api-key`、`x-goog-api-key` 及 `?key=`。
    ///
    /// - `fallback_master`：兼容单测里只填了 `Gateway { api_key: Some(...) }` 而未初始化 `KeyRing` 的情形；
    /// - `force_auth`：非回环监听或经过反向代理（`X-Forwarded-*`）时置 `true`，绝不允许匿名放行。
    pub fn authenticate_with_query(
        &self,
        headers: &HeaderMap,
        query: Option<&str>,
        fallback_master: Option<&str>,
        force_auth: bool,
    ) -> std::result::Result<AuthPrincipal, AuthError> {
        let query_key = extract_query_param(query, "key");
        let token = Self::extract_token(headers).or(query_key.as_deref());
        self.authenticate_token(token, fallback_master, force_auth)
    }

    /// 常量时间校验请求头凭证（不包含 URL `?key=` 查询参数）。
    pub fn authenticate(
        &self,
        headers: &HeaderMap,
        fallback_master: Option<&str>,
        force_auth: bool,
    ) -> std::result::Result<AuthPrincipal, AuthError> {
        self.authenticate_token(Self::extract_token(headers), fallback_master, force_auth)
    }

    fn authenticate_token(
        &self,
        token: Option<&str>,
        fallback_master: Option<&str>,
        force_auth: bool,
    ) -> std::result::Result<AuthPrincipal, AuthError> {
        let effective_master = self
            .master_key
            .as_deref()
            .or_else(|| fallback_master.filter(|k| !k.trim().is_empty()));
        let has_any_keys = effective_master.is_some() || !self.by_hash.is_empty();
        let now_ms = ledger::now_ms();

        let Some(token) = token else {
            if force_auth || has_any_keys {
                return Err(AuthError::Unauthorized("invalid api key"));
            }
            return Ok(AuthPrincipal::Anonymous);
        };

        // 1. 三段式 Nexus Cursor JWT（`iss == "nexus"`）
        if let Some(jwt) = parse_nexus_jwt(token) {
            if jwt.sig_bytes.len() != 32 {
                return Err(AuthError::Unauthorized("invalid cursor jwt"));
            }
            if let Some(exp_secs) = jwt.exp_secs {
                if now_ms / 1000 >= exp_secs {
                    return Err(AuthError::Unauthorized("cursor jwt has expired"));
                }
            }
            if jwt.sub == "nx_master" {
                let Some(master) = effective_master else {
                    return Err(AuthError::Unauthorized("master key not configured"));
                };
                let expected = hmac_sha256(master.as_bytes(), jwt.signing_input.as_bytes());
                if crate::server::constant_time_eq(&expected, &jwt.sig_bytes) {
                    return Ok(AuthPrincipal::Master);
                }
                return Err(AuthError::Unauthorized("invalid cursor jwt signature"));
            }
            if let Some(id) = jwt.sub.strip_prefix("nx_sub:") {
                let Some(sk) = self.by_id.get(id) else {
                    return Err(AuthError::Unauthorized("unknown sub-key cursor jwt"));
                };
                if sk.signing_secret.is_empty() {
                    return Err(AuthError::Unauthorized("sub-key secret unavailable"));
                }
                let expected = hmac_sha256(&sk.signing_secret, jwt.signing_input.as_bytes());
                if !crate::server::constant_time_eq(&expected, &jwt.sig_bytes) {
                    return Err(AuthError::Unauthorized("invalid cursor jwt signature"));
                }
                sk.check_active(now_ms)?;
                return Ok(AuthPrincipal::SubKey(sk.clone()));
            }
            return Err(AuthError::Unauthorized("invalid cursor jwt subject"));
        }

        // 2. 主口令常量时间比对
        if let Some(want) = effective_master {
            if crate::server::constant_time_eq(token.as_bytes(), want.as_bytes()) {
                return Ok(AuthPrincipal::Master);
            }
        }

        // 3. 子密钥 SHA-256 + 常量时间哈希复核
        let digest = sha256(token.as_bytes());
        if let Some(sk) = self.by_hash.get(&digest) {
            if crate::server::constant_time_eq(&digest, &sk.key_hash) {
                sk.check_active(now_ms)?;
                return Ok(AuthPrincipal::SubKey(sk.clone()));
            }
        }

        // 若完全没有配置任何密钥且非强制鉴权（如本机无口令测试带上了第三方头），允许匿名；
        // 但只要带的是 `nx-` / `nxk-` 却没对上，一律明确 401。
        if !force_auth && !has_any_keys && !token.starts_with("nx-") && !token.starts_with("nxk-") {
            return Ok(AuthPrincipal::Anonymous);
        }

        Err(AuthError::Unauthorized("invalid api key"))
    }
}

// ── `SubKeyStore` 持久化与对账单生成 ─────────────────────────────────────────

pub struct SubKeyStore {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    keyring: Arc<RwLock<KeyRing>>,
    /// 串行化扣费落库、`reload_keyring()` 与 `settle_reset()`，
    /// 防止 `update()` 重建 `KeyRing` 时丢失在途请求对旧 `Arc<RuntimeSubKey>` 的增量。
    charge_lock: Mutex<()>,
}

struct StoredRow {
    id: String,
    label: String,
    key_hash: String,
    key_hint: String,
    secret_ref: String,
    enabled: bool,
    multiplier_bps: u32,
    per_request_micros: Option<i64>,
    allowed_channels: Option<Vec<String>>,
    allowed_models: Option<Vec<String>>,
    client_routes: Option<ClientRoutes>,
    quota_micros: Option<i64>,
    used_micros: i64,
    daily_quota_micros: Option<i64>,
    daily_used_micros: i64,
    daily_day_utc: i64,
    period_anchor_ms: i64,
    expires_at_ms: Option<i64>,
    rpm_limit: Option<u32>,
    note: Option<String>,
    created_at: String,
    updated_at: String,
}

impl StoredRow {
    fn into_view(self, now_ms: i64) -> SubKeyView {
        let today = utc_day(now_ms);
        let (daily_used_micros, daily_day_utc) = if self.daily_day_utc == today {
            (self.daily_used_micros, self.daily_day_utc)
        } else if self.daily_day_utc < today {
            (0, today)
        } else {
            (0, self.daily_day_utc)
        };
        SubKeyView {
            id: self.id,
            label: self.label,
            key_hint: self.key_hint,
            enabled: self.enabled,
            multiplier_bps: self.multiplier_bps,
            per_request_micros: self.per_request_micros,
            allowed_channels: self.allowed_channels,
            allowed_models: self.allowed_models,
            client_routes: self.client_routes,
            quota_micros: self.quota_micros,
            used_micros: self.used_micros,
            daily_quota_micros: self.daily_quota_micros,
            daily_used_micros,
            daily_day_utc,
            period_anchor_ms: self.period_anchor_ms,
            expires_at_ms: self.expires_at_ms,
            rpm_limit: self.rpm_limit,
            note: self.note,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

fn clean_models(raw: Option<Vec<String>>) -> Option<Vec<String>> {
    let list = raw?;
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let pat = item.trim().to_ascii_lowercase();
        if !pat.is_empty() && !out.contains(&pat) {
            out.push(pat);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// 兜底补齐 `gateway_sub_keys` 扩展列并传播 SQLite 错误（注意：为兼容旧快照的
/// `Db::restore_from`，`aetherhub-store/src/db.rs` 仍需同步补齐 v28 迁移）。
fn ensure_columns(db: &Db) -> Result<()> {
    db.with(|c| {
        let mut stmt = c.prepare("PRAGMA table_info(gateway_sub_keys)")?;
        let existing: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if existing.is_empty() {
            return Ok(());
        }
        const COLS: &[(&str, &str)] = &[
            ("allowed_models", "TEXT"),
            ("daily_quota_micros", "INTEGER"),
            ("daily_used_micros", "INTEGER NOT NULL DEFAULT 0"),
            ("daily_day_utc", "INTEGER NOT NULL DEFAULT 0"),
        ];
        for (name, ty) in COLS {
            if !existing.iter().any(|col| col.eq_ignore_ascii_case(name)) {
                c.execute(
                    &format!("ALTER TABLE gateway_sub_keys ADD COLUMN {name} {ty}"),
                    [],
                )?;
            }
        }
        Ok(())
    })
}

fn secret_ref_for(id: &str) -> SecretRef {
    SecretRef::from_raw(format!("subkey/{id}"))
}

fn clean_label(raw: &str) -> Result<String> {
    let label: String = raw.trim().chars().take(60).collect();
    if label.is_empty() {
        return Err(AppError::invalid("先给子密钥起个名字（例如使用者昵称）。"));
    }
    Ok(label)
}

fn clean_note(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(240).collect())
}

fn clean_channels(raw: Option<Vec<String>>) -> Option<Vec<String>> {
    let list = raw?;
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let slug = item.trim().to_ascii_lowercase();
        if !slug.is_empty() && !out.contains(&slug) {
            out.push(slug);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn clean_routes(raw: Option<ClientRoutes>) -> Option<ClientRoutes> {
    let routes = raw?;
    let cleaned: ClientRoutes = routes
        .into_iter()
        .filter_map(|(k, v)| {
            let key = k.trim().to_ascii_lowercase();
            let r = v.cleaned();
            (!key.is_empty() && !r.model.is_empty()).then_some((key, r))
        })
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
    let allowed_json: Option<String> = r.get(8)?;
    let routes_json: Option<String> = r.get(9)?;
    let allowed_models_json: Option<String> = r.get(18)?;
    let allowed_channels = allowed_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .and_then(|v| clean_channels(Some(v)));
    let allowed_models = allowed_models_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .and_then(|v| clean_models(Some(v)));
    let client_routes = routes_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<ClientRoutes>(s).ok())
        .and_then(|v| clean_routes(Some(v)));
    let mult_i64: i64 = r.get(6)?;
    let rpm_opt: Option<i64> = r.get(14)?;
    let daily_quota_micros: Option<i64> = r.get::<_, Option<i64>>(19)?.filter(|&v| v > 0);

    Ok(StoredRow {
        id: r.get(0)?,
        label: r.get(1)?,
        key_hash: r.get(2)?,
        key_hint: r.get(3)?,
        secret_ref: r.get(4)?,
        enabled: r.get::<_, i64>(5)? != 0,
        multiplier_bps: u32::try_from(mult_i64.max(0)).unwrap_or(default_multiplier_bps()),
        per_request_micros: r.get(7)?,
        allowed_channels,
        allowed_models,
        client_routes,
        quota_micros: r.get(10)?,
        used_micros: r.get(11)?,
        daily_quota_micros,
        daily_used_micros: r.get(20)?,
        daily_day_utc: r.get(21)?,
        period_anchor_ms: r.get(12)?,
        expires_at_ms: r.get(13)?,
        rpm_limit: rpm_opt
            .and_then(|v| u32::try_from(v.max(0)).ok())
            .filter(|&v| v > 0),
        note: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

const SELECT_COLS: &str = "id, label, key_hash, key_hint, secret_ref, enabled, multiplier_bps, \
    per_request_micros, allowed_channels, client_routes_json, quota_micros, used_micros, \
    period_anchor_ms, expires_at_ms, rpm_limit, note, created_at, updated_at, \
    allowed_models, daily_quota_micros, daily_used_micros, daily_day_utc";

impl SubKeyStore {
    pub fn load(db: Arc<Db>, secrets: Arc<dyn SecretStore>, master_key: Option<String>) -> Self {
        if let Err(err) = ensure_columns(&db) {
            tracing::error!(%err, "补充 gateway_sub_keys 扩展列失败");
        }
        let keyring = Arc::new(RwLock::new(KeyRing::new(master_key)));
        let store = Self {
            db,
            secrets,
            keyring,
            charge_lock: Mutex::new(()),
        };
        store.reload_keyring();
        store
    }

    pub fn keyring(&self) -> Arc<RwLock<KeyRing>> {
        self.keyring.clone()
    }

    pub fn db(&self) -> &Arc<Db> {
        &self.db
    }

    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.secrets
    }

    pub fn set_master_key(&self, master_key: Option<String>) {
        self.keyring
            .write()
            .expect("keyring")
            .set_master_key(master_key);
    }

    pub fn reload_keyring(&self) {
        let _charge_guard = self.charge_lock.lock().expect("sub-key charge lock");
        let rows = match self.read_all_rows() {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(%err, "加载子密钥表失败，KeyRing 保持空表");
                return;
            }
        };
        let mut ring = self.keyring.write().expect("keyring");
        let prev_by_id = std::mem::take(&mut ring.by_id);
        ring.by_hash.clear();

        for row in rows {
            let Some(hash_bytes) = hex_decode_32(&row.key_hash) else {
                continue;
            };
            let signing_secret = self
                .secrets
                .get(&SecretRef::from_raw(row.secret_ref.clone()))
                .ok()
                .flatten()
                .map(|s| s.expose().as_bytes().to_vec())
                .unwrap_or_default();
            let (rpm_window, used_micros, daily_used_micros, daily_day_utc) =
                if let Some(old) = prev_by_id.get(&row.id) {
                    let win = {
                        let g = old.rpm_window.lock().expect("rpm window");
                        Mutex::new(g.clone())
                    };
                    if old.period_anchor_ms.load(Ordering::Acquire) == row.period_anchor_ms {
                        let used = row.used_micros.max(old.used_micros.load(Ordering::Relaxed));
                        let (daily_used, daily_day) = {
                            let _daily = old.daily_lock.lock().expect("daily quota lock");
                            let old_day = old.daily_day_utc.load(Ordering::Relaxed);
                            let old_daily = old.daily_used_micros.load(Ordering::Relaxed);
                            if old_day > row.daily_day_utc {
                                (old_daily, old_day)
                            } else if old_day == row.daily_day_utc {
                                (row.daily_used_micros.max(old_daily), row.daily_day_utc)
                            } else {
                                (row.daily_used_micros, row.daily_day_utc)
                            }
                        };
                        (win, used, daily_used, daily_day)
                    } else {
                        (
                            win,
                            row.used_micros,
                            row.daily_used_micros,
                            row.daily_day_utc,
                        )
                    }
                } else {
                    (
                        Mutex::new(VecDeque::new()),
                        row.used_micros,
                        row.daily_used_micros,
                        row.daily_day_utc,
                    )
                };
            let rt = Arc::new(RuntimeSubKey {
                id: row.id,
                label: row.label,
                key_hash: hash_bytes,
                signing_secret,
                enabled: row.enabled,
                multiplier_bps: row.multiplier_bps,
                per_request_micros: row.per_request_micros,
                allowed_channels: row.allowed_channels,
                allowed_models: row.allowed_models,
                client_routes: row.client_routes,
                quota_micros: row.quota_micros,
                used_micros: AtomicI64::new(used_micros),
                daily_quota_micros: row.daily_quota_micros,
                daily_used_micros: AtomicI64::new(daily_used_micros),
                daily_day_utc: AtomicI64::new(daily_day_utc),
                daily_lock: Mutex::new(()),
                period_anchor_ms: AtomicI64::new(row.period_anchor_ms),
                expires_at_ms: row.expires_at_ms,
                rpm_limit: row.rpm_limit,
                rpm_window,
            });
            ring.upsert_sub_key(rt);
        }
    }

    fn read_all_rows(&self) -> Result<Vec<StoredRow>> {
        self.db.read(|c| {
            let sql = format!(
                "SELECT {SELECT_COLS} FROM gateway_sub_keys ORDER BY created_at DESC, id DESC"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map([], row_from_sql)?;
            rows.collect()
        })
    }

    fn read_row(&self, id: &str) -> Result<StoredRow> {
        let id = id.trim();
        let opt = self.db.read(|c| {
            let sql = format!("SELECT {SELECT_COLS} FROM gateway_sub_keys WHERE id = ?1");
            c.query_row(&sql, [id], row_from_sql)
                .map(Some)
                .or_else(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
        })?;
        opt.ok_or_else(|| AppError::invalid(format!("没有这把子密钥：{id}")))
    }

    pub fn list(&self) -> Result<Vec<SubKeyView>> {
        let rows = self.read_all_rows()?;
        let ring = self.keyring.read().expect("keyring");
        let now_ms = ledger::now_ms();
        Ok(rows
            .into_iter()
            .map(|mut row| {
                if let Some(rt) = ring.by_id.get(&row.id) {
                    row.used_micros = rt.used_micros.load(Ordering::Relaxed);
                    row.daily_used_micros = rt.current_daily_used(now_ms);
                    row.daily_day_utc = rt.daily_day_utc.load(Ordering::Acquire);
                }
                row.into_view(now_ms)
            })
            .collect())
    }

    pub fn get(&self, id: &str) -> Result<SubKeyView> {
        let mut row = self.read_row(id)?;
        let now_ms = ledger::now_ms();
        if let Some(rt) = self.keyring.read().expect("keyring").by_id.get(&row.id) {
            row.used_micros = rt.used_micros.load(Ordering::Relaxed);
            row.daily_used_micros = rt.current_daily_used(now_ms);
            row.daily_day_utc = rt.daily_day_utc.load(Ordering::Acquire);
        }
        Ok(row.into_view(now_ms))
    }

    pub fn create(&self, input: SubKeyInput) -> Result<SubKeyCreated> {
        let label = clean_label(&input.label)?;
        let enabled = input.enabled.unwrap_or(true);
        let multiplier_bps = input.multiplier_bps.unwrap_or(default_multiplier_bps());
        if multiplier_bps > MAX_MULTIPLIER_BPS {
            return Err(AppError::invalid(
                "子密钥计费倍率不能超过 100x（1000000 bps）。",
            ));
        }
        let per_request_micros = input.per_request_micros.filter(|&v| v >= 0);
        let allowed_channels = clean_channels(input.allowed_channels);
        let allowed_models = clean_models(input.allowed_models);
        let client_routes = clean_routes(input.client_routes);
        let quota_micros = input.quota_micros.filter(|&v| v > 0);
        let daily_quota_micros = input.daily_quota_micros.filter(|&v| v > 0);
        let expires_at_ms = input.expires_at_ms.filter(|&v| v > 0);
        let rpm_limit = input.rpm_limit.filter(|&v| v > 0);
        let note = clean_note(input.note.as_deref());

        let id = Uuid::new_v4().to_string();
        let raw_key = format!("nxk-{}", Uuid::new_v4().simple());
        let hash_bytes = sha256(raw_key.as_bytes());
        let key_hash = hex_encode(&hash_bytes);
        let key_hint = format!("nxk-…{}", &raw_key[raw_key.len() - 4..]);
        let secret_ref = secret_ref_for(&id);
        let now = now_iso();
        let anchor_ms = ledger::now_ms();
        let day_utc = utc_day(anchor_ms);

        let allowed_json = allowed_channels
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let allowed_models_json = allowed_models
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let routes_json = client_routes
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        self.secrets
            .set(&secret_ref, &Secret::new(raw_key.clone()))?;

        let inserted = self.db.with(|c| {
            c.execute(
                "INSERT INTO gateway_sub_keys
                   (id, label, key_hash, key_hint, secret_ref, enabled, multiplier_bps,
                    per_request_micros, allowed_channels, client_routes_json, quota_micros,
                    used_micros, period_anchor_ms, expires_at_ms, rpm_limit, note, created_at,
                    updated_at, allowed_models, daily_quota_micros, daily_used_micros, daily_day_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12, ?13, ?14, ?15, ?16, ?16, ?17, ?18, 0, ?19)",
                params![
                    id,
                    label,
                    key_hash,
                    key_hint,
                    secret_ref.as_str(),
                    i64::from(enabled),
                    i64::from(multiplier_bps),
                    per_request_micros,
                    allowed_json,
                    routes_json,
                    quota_micros,
                    anchor_ms,
                    expires_at_ms,
                    rpm_limit.map(i64::from),
                    note,
                    now,
                    allowed_models_json,
                    daily_quota_micros,
                    day_utc,
                ],
            )
        });
        if let Err(err) = inserted {
            let _ = self.secrets.delete(&secret_ref);
            return Err(err);
        }

        let rt = Arc::new(RuntimeSubKey {
            id: id.clone(),
            label: label.clone(),
            key_hash: hash_bytes,
            signing_secret: raw_key.as_bytes().to_vec(),
            enabled,
            multiplier_bps,
            per_request_micros,
            allowed_channels: allowed_channels.clone(),
            allowed_models: allowed_models.clone(),
            client_routes: client_routes.clone(),
            quota_micros,
            used_micros: AtomicI64::new(0),
            daily_quota_micros,
            daily_used_micros: AtomicI64::new(0),
            daily_day_utc: AtomicI64::new(day_utc),
            daily_lock: Mutex::new(()),
            period_anchor_ms: AtomicI64::new(anchor_ms),
            expires_at_ms,
            rpm_limit,
            rpm_window: Mutex::new(VecDeque::new()),
        });
        self.keyring.write().expect("keyring").upsert_sub_key(rt);

        Ok(SubKeyCreated {
            key: raw_key,
            sub_key: SubKeyView {
                id,
                label,
                key_hint,
                enabled,
                multiplier_bps,
                per_request_micros,
                allowed_channels,
                allowed_models,
                client_routes,
                quota_micros,
                used_micros: 0,
                daily_quota_micros,
                daily_used_micros: 0,
                daily_day_utc: day_utc,
                period_anchor_ms: anchor_ms,
                expires_at_ms,
                rpm_limit,
                note,
                created_at: now.clone(),
                updated_at: now,
            },
        })
    }

    pub fn update(&self, id: &str, patch: SubKeyPatch) -> Result<SubKeyView> {
        let mut row = self.read_row(id)?;
        if let Some(label) = patch.label {
            row.label = clean_label(&label)?;
        }
        if let Some(enabled) = patch.enabled {
            row.enabled = enabled;
        }
        if let Some(mult) = patch.multiplier_bps {
            if mult > MAX_MULTIPLIER_BPS {
                return Err(AppError::invalid(
                    "子密钥计费倍率不能超过 100x（1000000 bps）。",
                ));
            }
            row.multiplier_bps = mult;
        }
        if let Some(flat) = patch.per_request_micros {
            row.per_request_micros = (flat >= 0).then_some(flat);
        }
        if let Some(channels) = patch.allowed_channels {
            row.allowed_channels = clean_channels(Some(channels));
        }
        if let Some(models) = patch.allowed_models {
            row.allowed_models = clean_models(Some(models));
        }
        if let Some(routes) = patch.client_routes {
            row.client_routes = clean_routes(Some(routes));
        }
        if let Some(quota) = patch.quota_micros {
            row.quota_micros = (quota > 0).then_some(quota);
        }
        if let Some(daily_quota) = patch.daily_quota_micros {
            row.daily_quota_micros = (daily_quota > 0).then_some(daily_quota);
        }
        if let Some(exp) = patch.expires_at_ms {
            row.expires_at_ms = (exp > 0).then_some(exp);
        }
        if let Some(rpm) = patch.rpm_limit {
            row.rpm_limit = (rpm > 0).then_some(rpm);
        }
        if let Some(note) = patch.note {
            row.note = clean_note(Some(&note));
        }
        row.updated_at = now_iso();

        let allowed_json = row
            .allowed_channels
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let allowed_models_json = row
            .allowed_models
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let routes_json = row
            .client_routes
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        self.db.with(|c| {
            c.execute(
                "UPDATE gateway_sub_keys
                 SET label = ?2, enabled = ?3, multiplier_bps = ?4, per_request_micros = ?5,
                     allowed_channels = ?6, client_routes_json = ?7, quota_micros = ?8,
                     expires_at_ms = ?9, rpm_limit = ?10, note = ?11, updated_at = ?12,
                     allowed_models = ?13, daily_quota_micros = ?14
                 WHERE id = ?1",
                params![
                    row.id,
                    row.label,
                    i64::from(row.enabled),
                    i64::from(row.multiplier_bps),
                    row.per_request_micros,
                    allowed_json,
                    routes_json,
                    row.quota_micros,
                    row.expires_at_ms,
                    row.rpm_limit.map(i64::from),
                    row.note,
                    row.updated_at,
                    allowed_models_json,
                    row.daily_quota_micros,
                ],
            )
        })?;

        self.reload_keyring();
        self.get(&row.id)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let row = self.read_row(id)?;
        self.db
            .with(|c| c.execute("DELETE FROM gateway_sub_keys WHERE id = ?1", [&row.id]))?;
        let _ = self.secrets.delete(&SecretRef::from_raw(row.secret_ref));
        self.keyring
            .write()
            .expect("keyring")
            .remove_sub_key(&row.id);
        Ok(())
    }

    /// 供网关拥有者查看/复制完整明文 `nxk-…` 密钥。
    pub fn reveal(&self, id: &str) -> Result<String> {
        let row = self.read_row(id)?;
        let secret = self.secrets.require(&SecretRef::from_raw(row.secret_ref))?;
        Ok(secret.expose().to_string())
    }

    /// 记一笔子密钥消费（内存原子计数已在请求收尾时加过，这里同步累加到 SQLite 持久化，并按 UTC 日滚动日用量）。
    pub fn record_charge(&self, id: &str, billed_micros: i64) {
        self.record_charge_at(id, billed_micros, ledger::now_ms());
    }

    pub fn record_charge_at(&self, id: &str, billed_micros: i64, now_ms: i64) {
        if billed_micros <= 0 {
            return;
        }
        let _charge_guard = self.charge_lock.lock().expect("sub-key charge lock");
        self.record_charge_unlocked(id, billed_micros, now_ms);
    }

    /// 以同一时间戳 `now_ms` 在 `charge_lock` 下同步完成 SQLite 落库与当前/在途 `RuntimeSubKey` 计数累加，
    /// 避免跨 UTC 午夜时钟分裂或 `update()` 重建 `KeyRing` 导致的计数丢失。
    pub fn charge_at(&self, held: &RuntimeSubKey, billed_micros: i64, now_ms: i64) {
        if billed_micros <= 0 {
            return;
        }
        let _charge_guard = self.charge_lock.lock().expect("sub-key charge lock");
        self.record_charge_unlocked(&held.id, billed_micros, now_ms);
        let current = self
            .keyring
            .read()
            .expect("keyring")
            .by_id
            .get(&held.id)
            .cloned();
        match current {
            Some(rt) => {
                rt.add_used_micros_at(billed_micros, now_ms);
                if !std::ptr::eq(Arc::as_ptr(&rt), held) {
                    held.add_used_micros_at(billed_micros, now_ms);
                }
            }
            None => {
                held.add_used_micros_at(billed_micros, now_ms);
            }
        }
    }

    fn record_charge_unlocked(&self, id: &str, billed_micros: i64, now_ms: i64) {
        let today = utc_day(now_ms);
        let res = self.db.with(|c| {
            c.execute(
                "UPDATE gateway_sub_keys
                 SET used_micros = used_micros + ?2,
                     daily_used_micros = CASE
                         WHEN daily_day_utc < ?4 THEN ?2
                         WHEN daily_day_utc = ?4 THEN daily_used_micros + ?2
                         ELSE daily_used_micros
                     END,
                     daily_day_utc = CASE
                         WHEN daily_day_utc < ?4 THEN ?4
                         ELSE daily_day_utc
                     END,
                     updated_at = ?3
                 WHERE id = ?1",
                params![id, billed_micros, now_iso(), today],
            )
        });
        if let Err(err) = res {
            tracing::warn!(%err, sub_key_id = id, "子密钥配额扣减落库失败");
        }
    }

    /// 结清当前周期：刷盘账本、把 `used_micros` / `daily_used_micros` 归零并把 `period_anchor_ms` 推进到此刻之后，开启新计费周期。
    pub fn settle_reset(&self, id: &str, ledger: Option<&Ledger>) -> Result<SubKeyView> {
        if let Some(l) = ledger {
            l.flush();
        }
        {
            let _charge_guard = self.charge_lock.lock().expect("sub-key charge lock");
            let row = self.read_row(id)?;
            let last_req_ms: i64 = self
                .db
                .read(|c| {
                    c.query_row(
                        "SELECT COALESCE(MAX(at_ms), 0) FROM gateway_requests WHERE sub_key_id = ?1",
                        [&row.id],
                        |r| r.get(0),
                    )
                })
                .unwrap_or(0);
            let min_next = row
                .period_anchor_ms
                .saturating_add(1)
                .max(last_req_ms.saturating_add(1));
            let next_anchor = ledger::advance_clock_past(min_next);
            let today = utc_day(next_anchor);
            let now = now_iso();

            self.db.with(|c| {
                c.execute(
                    "UPDATE gateway_sub_keys
                     SET used_micros = 0, daily_used_micros = 0, daily_day_utc = ?4,
                         period_anchor_ms = ?2, updated_at = ?3
                     WHERE id = ?1",
                    params![row.id, next_anchor, now, today],
                )
            })?;

            if let Some(rt) = self.keyring.read().expect("keyring").by_id.get(&row.id) {
                rt.used_micros.store(0, Ordering::SeqCst);
                rt.period_anchor_ms.store(next_anchor, Ordering::SeqCst);
                let _guard = rt.daily_lock.lock().expect("daily quota lock");
                rt.daily_used_micros.store(0, Ordering::Release);
                rt.daily_day_utc.store(today, Ordering::Release);
            }
        }

        self.get(id)
    }

    /// 生成当前计费周期的对账单与可直接复制发微信 / Markdown 的结算收据。
    pub fn statement(
        &self,
        id: &str,
        cny_rate: Option<f64>,
        ledger: Option<&Ledger>,
    ) -> Result<SubKeyStatement> {
        if let Some(l) = ledger {
            l.flush();
        }
        let row = self.read_row(id)?;
        let rate = cny_rate
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(DEFAULT_CNY_RATE);
        let start_ms = row.period_anchor_ms;
        let end_ms = ledger::now_ms().max(start_ms);

        let (
            (
                calls,
                ok_calls,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                output_tokens,
                base_cost_micros,
                billed_micros,
            ),
            by_model,
        ) = self.db.read(|c| {
            let totals = c.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(ok = 1), 0),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(cache_read), 0),
                        COALESCE(SUM(cache_write), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(base_cost_micros), 0),
                        COALESCE(SUM(billed_micros), 0)
                 FROM gateway_requests
                 WHERE sub_key_id = ?1 AND at_ms >= ?2 AND at_ms <= ?3",
                params![row.id, start_ms, end_ms],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )?;

            let mut stmt = c.prepare(
                "SELECT model,
                        COUNT(*),
                        COALESCE(SUM(ok = 1), 0),
                        COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(cache_read), 0),
                        COALESCE(SUM(cache_write), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(base_cost_micros), 0),
                        COALESCE(SUM(billed_micros), 0)
                 FROM gateway_requests
                 WHERE sub_key_id = ?1 AND at_ms >= ?2 AND at_ms <= ?3
                 GROUP BY model
                 ORDER BY COALESCE(SUM(billed_micros), 0) DESC, COUNT(*) DESC",
            )?;
            let models = stmt
                .query_map(params![row.id, start_ms, end_ms], |r| {
                    Ok(SubKeyModelBreakdown {
                        model: r.get(0)?,
                        calls: r.get(1)?,
                        ok_calls: r.get(2)?,
                        input_tokens: r.get(3)?,
                        cache_read_tokens: r.get(4)?,
                        cache_write_tokens: r.get(5)?,
                        output_tokens: r.get(6)?,
                        base_cost_micros: r.get(7)?,
                        billed_micros: r.get(8)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            Ok((totals, models))
        })?;

        let raw_usd = (billed_micros as f64) / (MICROS_PER_USD as f64);
        let payable_usd = (raw_usd * 10_000.0).round() / 10_000.0;
        let payable_cny = (raw_usd * rate * 100.0).round() / 100.0;

        let receipt_text = format_receipt(
            &row,
            start_ms,
            end_ms,
            calls,
            ok_calls,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            base_cost_micros,
            billed_micros,
            rate,
            payable_usd,
            payable_cny,
            &by_model,
        );

        Ok(SubKeyStatement {
            sub_key_id: row.id,
            label: row.label,
            period_start_ms: start_ms,
            period_end_ms: end_ms,
            calls,
            ok_calls,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
            base_cost_micros,
            billed_micros,
            multiplier_bps: row.multiplier_bps,
            cny_rate: rate,
            payable_usd,
            payable_cny,
            by_model,
            receipt_text,
        })
    }

    /// 签发子密钥或主口令对应的三段式 Nexus Cursor JWT。
    pub fn mint_cursor_jwt(&self, sub_key_id: Option<&str>, master_key: &str) -> Result<String> {
        match sub_key_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                let row = self.read_row(id)?;
                let secret = self.secrets.require(&SecretRef::from_raw(row.secret_ref))?;
                mint_cursor_jwt_token(
                    &format!("nx_sub:{}", row.id),
                    &row.label,
                    row.expires_at_ms,
                    secret.expose(),
                )
            }
            None => mint_cursor_jwt_token("nx_master", "master", None, master_key),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_receipt(
    row: &StoredRow,
    start_ms: i64,
    end_ms: i64,
    calls: i64,
    ok_calls: i64,
    input_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    output_tokens: i64,
    base_cost_micros: i64,
    _billed_micros: i64,
    cny_rate: f64,
    payable_usd: f64,
    payable_cny: f64,
    by_model: &[SubKeyModelBreakdown],
) -> String {
    let fmt_ts = |ms: i64| -> String {
        OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
            .map(|t| {
                let d = t.date();
                format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}",
                    d.year(),
                    u8::from(d.month()),
                    d.day(),
                    t.hour(),
                    t.minute()
                )
            })
            .unwrap_or_else(|_| ms.to_string())
    };
    let mult_str = match row.per_request_micros {
        Some(flat) => {
            let eff = ((flat as f64) * (row.multiplier_bps as f64) / 10_000.0) / 1_000_000.0;
            format!("按次定额 ${eff:.4}/次")
        }
        None => format!("{:.2}x", (row.multiplier_bps as f64) / 10_000.0),
    };
    let base_usd = (base_cost_micros as f64) / (MICROS_PER_USD as f64);

    let mut lines = Vec::new();
    lines.push("【AetherHub API 用量对账单】".to_string());
    lines.push(format!("密钥：{} ({})", row.label, row.key_hint));
    lines.push(format!(
        "周期：{} ~ {} UTC",
        fmt_ts(start_ms),
        fmt_ts(end_ms)
    ));
    lines.push(format!("倍率：{mult_str}"));
    lines.push(format!("调用：{ok_calls} 成功 / {calls} 总计"));
    lines.push(format!(
        "Token：输入 {} · 缓存读 {} · 缓存写 {} · 输出 {}",
        input_tokens, cache_read_tokens, cache_write_tokens, output_tokens
    ));
    if !by_model.is_empty() {
        lines.push("模型明细：".to_string());
        for m in by_model {
            let m_usd = (m.billed_micros as f64) / (MICROS_PER_USD as f64);
            lines.push(format!(
                "- {}：{} 次 | 入 {} / 出 {} | ${:.4}",
                m.model, m.calls, m.input_tokens, m.output_tokens, m_usd
            ));
        }
    }
    lines.push("------------------------".to_string());
    lines.push(format!("官方基准：${base_usd:.4} USD"));
    lines.push(format!(
        "应付合计：${payable_usd:.4} USD（约 ¥{payable_cny:.2} CNY，按汇率 {cny_rate:.2}）"
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{BillingMeta, RequestRecord};
    use crate::normalized::Usage;
    use aetherhub_store::MemorySecrets;

    #[test]
    fn sha256_and_hmac_sha256_match_nist_and_rfc4231_vectors() {
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    fn setup() -> (Arc<Db>, Arc<SubKeyStore>, Ledger) {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::durable_for_tests());
        let store = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets,
            Some("nx-master-secret".into()),
        ));
        let ledger = Ledger::new(db.clone());
        (db, store, ledger)
    }

    #[test]
    fn sub_key_crud_reveal_quota_rpm_and_statement_settle_reset() {
        let (db, store, ledger) = setup();
        let created = store
            .create(SubKeyInput {
                label: " 小王 ".into(),
                multiplier_bps: Some(15_000),
                quota_micros: Some(50_000),
                rpm_limit: Some(2),
                allowed_channels: Some(vec!["Claude-Work".into()]),
                note: Some("微信好友按周结".into()),
                ..Default::default()
            })
            .unwrap();

        assert!(created.key.starts_with("nxk-") && created.key.len() == 36);
        assert_eq!(created.sub_key.label, "小王");
        assert_eq!(created.sub_key.multiplier_bps, 15_000);
        assert_eq!(
            created.sub_key.allowed_channels,
            Some(vec!["claude-work".into()])
        );
        assert_eq!(store.reveal(&created.sub_key.id).unwrap(), created.key);

        // 业务表绝不含明文 key。
        let table_dump: String = db
            .read(|c| {
                c.query_row(
                    "SELECT label || key_hash || key_hint || secret_ref FROM gateway_sub_keys",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert!(!table_dump.contains(&created.key));

        // KeyRing 鉴权 + 60s 滑窗 RPM + 配额阻断。
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", created.key).parse().unwrap(),
        );
        let principal = store
            .keyring()
            .read()
            .unwrap()
            .authenticate(&headers, None, true)
            .unwrap();
        let sk = principal.sub_key().unwrap().clone();
        assert!(sk.allows_channel("claude-work"));
        assert!(!sk.allows_channel("chatgpt"));

        let t0 = ledger::now_ms();
        sk.enforce_budget(t0).unwrap();
        sk.enforce_budget(t0 + 100).unwrap();
        assert_eq!(
            sk.enforce_budget(t0 + 200).unwrap_err().status(),
            429,
            "超过 2 RPM 限流"
        );
        // 滑出 60s 窗口后恢复。
        sk.enforce_budget(t0 + 61_000).unwrap();

        // 记两笔账并扣减配额，直达 50_000 micros 上限。
        ledger.record_billed(
            RequestRecord {
                channel: "claude-work",
                account: "pool@x.com",
                model: "claude-work/claude-sonnet-5",
                routed: Some("claude-sonnet-5"),
                dialect: "anthropic",
                ok: true,
                status: 200,
                kind: None,
                usage: Usage {
                    input_tokens: 4_000,
                    output_tokens: 1_000,
                    ..Default::default()
                },
                usage_measured: true,
                ttft_ms: Some(400),
                duration_ms: 1500,
            },
            BillingMeta {
                sub_key_id: Some(&sk.id),
                sub_key_label: Some(&sk.label),
                client: Some("claude"),
                base_cost_micros: 27_000,
                billed_micros: 40_500,
            },
        );
        sk.add_used_micros(40_500);
        store.record_charge(&sk.id, 40_500);

        ledger.record_billed(
            RequestRecord {
                channel: "claude-work",
                account: "pool@x.com",
                model: "claude-work/claude-haiku-4-5",
                routed: Some("claude-haiku-4-5"),
                dialect: "anthropic",
                ok: true,
                status: 200,
                kind: None,
                usage: Usage {
                    input_tokens: 2_000,
                    output_tokens: 1_500,
                    ..Default::default()
                },
                usage_measured: true,
                ttft_ms: Some(200),
                duration_ms: 800,
            },
            BillingMeta {
                sub_key_id: Some(&sk.id),
                sub_key_label: Some(&sk.label),
                client: Some("claude"),
                base_cost_micros: 7_600,
                billed_micros: 11_400,
            },
        );
        sk.add_used_micros(11_400);
        store.record_charge(&sk.id, 11_400);

        // 配额已超 50_000 -> 402 拒单。
        assert_eq!(sk.check_quota().unwrap_err().status(), 402);

        // 生成对账单与微信收据。
        let stmt = store.statement(&sk.id, Some(7.20), Some(&ledger)).unwrap();
        assert_eq!(stmt.calls, 2);
        assert_eq!(stmt.ok_calls, 2);
        assert_eq!(stmt.input_tokens, 6_000);
        assert_eq!(stmt.output_tokens, 2_500);
        assert_eq!(stmt.base_cost_micros, 34_600);
        assert_eq!(stmt.billed_micros, 51_900);
        assert_eq!(stmt.by_model.len(), 2);
        assert_eq!(stmt.payable_usd, 0.0519);
        assert_eq!(stmt.payable_cny, 0.37);
        assert!(stmt.receipt_text.contains("【AetherHub API 用量对账单】"));
        assert!(stmt.receipt_text.contains("小王"));
        assert!(stmt.receipt_text.contains("1.50x"));

        // 结清重置：used_micros 归零，新周期对账单从零算起，配额立刻恢复可用！
        let reset = store.settle_reset(&sk.id, Some(&ledger)).unwrap();
        assert_eq!(reset.used_micros, 0);
        assert!(sk.check_quota().is_ok());

        let clean_stmt = store.statement(&sk.id, Some(7.20), Some(&ledger)).unwrap();
        assert_eq!(clean_stmt.calls, 0);
        assert_eq!(clean_stmt.billed_micros, 0);

        // 停用与删除。
        store
            .update(
                &sk.id,
                SubKeyPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .keyring()
                .read()
                .unwrap()
                .authenticate(&headers, None, true)
                .unwrap_err()
                .status(),
            403
        );
        store.delete(&sk.id).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert_eq!(
            store
                .keyring()
                .read()
                .unwrap()
                .authenticate(&headers, None, true)
                .unwrap_err()
                .status(),
            401
        );
    }

    #[test]
    fn cursor_jwt_round_trips_for_master_and_sub_key_and_invalidates_on_rotate() {
        let (_db, store, _ledger) = setup();
        let created = store
            .create(SubKeyInput {
                label: "Cursor Dev".into(),
                ..Default::default()
            })
            .unwrap();

        let sub_jwt = store
            .mint_cursor_jwt(Some(&created.sub_key.id), "nx-master-secret")
            .unwrap();
        assert_eq!(sub_jwt.split('.').count(), 3);
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            format!("Bearer {sub_jwt}").parse().unwrap(),
        );
        let p = store
            .keyring()
            .read()
            .unwrap()
            .authenticate(&h, None, true)
            .unwrap();
        assert_eq!(p.sub_key().unwrap().id, created.sub_key.id);

        let master_jwt = store.mint_cursor_jwt(None, "nx-master-secret").unwrap();
        h.insert(
            "authorization",
            format!("Bearer {master_jwt}").parse().unwrap(),
        );
        assert!(matches!(
            store
                .keyring()
                .read()
                .unwrap()
                .authenticate(&h, None, true)
                .unwrap(),
            AuthPrincipal::Master
        ));

        // 轮换主口令后，旧的 master_jwt 与旧主口令立即 401，而子密钥 JWT 不受影响！
        store.set_master_key(Some("nx-rotated-secret".into()));
        assert_eq!(
            store
                .keyring()
                .read()
                .unwrap()
                .authenticate(&h, None, true)
                .unwrap_err()
                .status(),
            401
        );

        h.insert(
            "authorization",
            format!("Bearer {sub_jwt}").parse().unwrap(),
        );
        assert!(store
            .keyring()
            .read()
            .unwrap()
            .authenticate(&h, None, true)
            .is_ok());
    }

    #[test]
    fn google_auth_accepts_x_goog_api_key_and_query_key_without_echoing_secrets() {
        let (_db, store, _ledger) = setup();
        let created = store
            .create(SubKeyInput {
                label: "Gemini SDK".into(),
                ..Default::default()
            })
            .unwrap();
        let ring = store.keyring();
        let ring = ring.read().unwrap();

        // x-goog-api-key 请求头支持主口令与子密钥。
        let mut h_master = HeaderMap::new();
        h_master.insert("x-goog-api-key", "nx-master-secret".parse().unwrap());
        assert!(matches!(
            ring.authenticate(&h_master, None, true).unwrap(),
            AuthPrincipal::Master
        ));
        assert!(KeyRing::carries_nexus_credential(&h_master));

        let mut h_sub = HeaderMap::new();
        h_sub.insert("x-goog-api-key", created.key.parse().unwrap());
        let p = ring.authenticate(&h_sub, None, true).unwrap();
        assert_eq!(p.sub_key().unwrap().id, created.sub_key.id);

        // ?key= 查询参数支持（含百分号解码与空值跳过）。
        let empty_headers = HeaderMap::new();
        let encoded = created.key.replace('-', "%2D");
        let q = format!("alt=sse&key=&key={encoded}");
        let p_q = ring
            .authenticate_with_query(&empty_headers, Some(&q), None, true)
            .unwrap();
        assert_eq!(p_q.sub_key().unwrap().id, created.sub_key.id);
        assert!(KeyRing::carries_nexus_credential_with_query(
            &empty_headers,
            Some(&q)
        ));
        assert_eq!(extract_query_param(Some(&q), "alt").as_deref(), Some("sse"));
        assert_eq!(extract_query_param(Some("?foo=bar"), "missing"), None);

        // Authorization 优先级高于 x-goog-api-key 与 ?key=。
        let mut h_precedence = HeaderMap::new();
        h_precedence.insert("authorization", "Bearer tok_bad_1".parse().unwrap());
        h_precedence.insert("x-goog-api-key", created.key.parse().unwrap());
        let err = ring
            .authenticate_with_query(
                &h_precedence,
                Some(&format!("key={}", created.key)),
                None,
                true,
            )
            .unwrap_err();
        assert_eq!(err.status(), 401);
        assert!(!err.message().contains("tok_bad_1"));

        // 无效 ?key= 必须 401 且错误消息不包含凭证内容。
        let err_q = ring
            .authenticate_with_query(&empty_headers, Some("key=tok_bad_2"), None, true)
            .unwrap_err();
        assert_eq!(err_q.status(), 401);
        assert!(!err_q.message().contains("tok_bad_2"));

        // 无口令本机模式下，非网关前缀的 ?key= 允许匿名，网关前缀错误口令仍拒 401。
        let open_ring = KeyRing::new(None);
        assert!(matches!(
            open_ring
                .authenticate_with_query(&empty_headers, Some("key=tok_test_1"), None, false)
                .unwrap(),
            AuthPrincipal::Anonymous
        ));
        assert_eq!(
            open_ring
                .authenticate_with_query(&empty_headers, Some("key=nxk-bad_1"), None, false)
                .unwrap_err()
                .status(),
            401
        );
    }

    #[test]
    fn allows_model_supports_empty_exact_case_insensitive_and_wildcards() {
        let (_db, store, _ledger) = setup();
        let open_key = store
            .create(SubKeyInput {
                label: "Open Models".into(),
                ..Default::default()
            })
            .unwrap();
        let open_rt = store
            .keyring()
            .read()
            .unwrap()
            .sub_key_by_id(&open_key.sub_key.id)
            .unwrap();
        assert!(open_rt.allows_model("anything/goes"));

        let restricted = store
            .create(SubKeyInput {
                label: "Scoped Models".into(),
                allowed_models: Some(vec![
                    "*-free".into(),
                    "DeepSeek-*".into(),
                    "*coder*".into(),
                    "qwen-code/*".into(),
                    "openai/gpt-4o-mini".into(),
                    "bge-m3".into(),
                ]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            restricted.sub_key.allowed_models,
            Some(vec![
                "*-free".into(),
                "deepseek-*".into(),
                "*coder*".into(),
                "qwen-code/*".into(),
                "openai/gpt-4o-mini".into(),
                "bge-m3".into(),
            ])
        );
        let rt = store
            .keyring()
            .read()
            .unwrap()
            .sub_key_by_id(&restricted.sub_key.id)
            .unwrap();
        assert!(rt.allows_model("opencode-zen/big-pickle-free"));
        assert!(rt.allows_model("provider/DEEPSEEK-V3"));
        assert!(rt.allows_model("models/qwen3-coder-plus"));
        assert!(rt.allows_model("qwen-code/any-model"));
        assert!(rt.allows_model("models/qwen-code/other-model"));
        assert!(rt.allows_model("openai/gpt-4o-mini"));
        assert!(rt.allows_model("provider/bge-m3"));
        assert!(rt.allows_model("BGE-M3"));

        assert!(!rt.allows_model("anthropic/claude-opus-5"));
        assert!(!rt.allows_model("anthropic/gpt-4o-mini"));
        assert!(!rt.allows_model("evil/openai/gpt-4o-mini"));
        assert!(!rt.allows_model("other/not-allowed"));

        // 单独测试 "*" 与多段通配 "claude-*-4*"。
        let star = store
            .create(SubKeyInput {
                label: "Star".into(),
                allowed_models: Some(vec!["*".into()]),
                ..Default::default()
            })
            .unwrap();
        let star_rt = store
            .keyring()
            .read()
            .unwrap()
            .sub_key_by_id(&star.sub_key.id)
            .unwrap();
        assert!(star_rt.allows_model("anthropic/claude-sonnet-5"));

        let multi = store
            .create(SubKeyInput {
                label: "Multi".into(),
                allowed_models: Some(vec!["claude-*-4*".into()]),
                ..Default::default()
            })
            .unwrap();
        let multi_rt = store
            .keyring()
            .read()
            .unwrap()
            .sub_key_by_id(&multi.sub_key.id)
            .unwrap();
        assert!(multi_rt.allows_model("anthropic/claude-sonnet-4-6"));
        assert!(!multi_rt.allows_model("anthropic/claude-sonnet-5"));
    }

    #[test]
    fn daily_quota_rolls_over_at_utc_midnight_and_patch_clears_fields() {
        let (db, store, _ledger) = setup();
        let created = store
            .create(SubKeyInput {
                label: "Daily Cap".into(),
                allowed_models: Some(vec!["gpt-*".into()]),
                quota_micros: Some(100_000),
                daily_quota_micros: Some(20_000),
                ..Default::default()
            })
            .unwrap();
        let id = created.sub_key.id.clone();
        let rt = store.keyring().read().unwrap().sub_key_by_id(&id).unwrap();

        let day0_ms = ledger::now_ms();
        let day0 = utc_day(day0_ms);
        assert_eq!(created.sub_key.daily_quota_micros, Some(20_000));
        assert_eq!(created.sub_key.daily_used_micros, 0);
        assert_eq!(created.sub_key.daily_day_utc, day0);

        rt.add_used_micros_at(20_000, day0_ms);
        store.record_charge_at(&id, 20_000, day0_ms);
        let err = rt.check_quota_at(day0_ms).unwrap_err();
        assert_eq!(err.status(), 402);
        assert_eq!(err.message(), "sub-key daily quota exceeded");
        let view_day0 = store.get(&id).unwrap();
        assert_eq!(view_day0.used_micros, 20_000);
        assert_eq!(view_day0.daily_used_micros, 20_000);

        // 跨过 UTC 午夜后，日用量自动归零，总用量仍保留。
        let day1_ms = (day0 + 1) * MS_PER_UTC_DAY + 1_000;
        assert_eq!(rt.current_daily_used(day1_ms), 0);
        assert!(rt.check_quota_at(day1_ms).is_ok());

        rt.add_used_micros_at(5_000, day1_ms);
        store.record_charge_at(&id, 5_000, day1_ms);
        let (db_used, db_daily_used, db_day): (i64, i64, i64) = db
            .read(|c| {
                c.query_row(
                    "SELECT used_micros, daily_used_micros, daily_day_utc FROM gateway_sub_keys WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .unwrap();
        assert_eq!(db_used, 25_000);
        assert_eq!(db_daily_used, 5_000);
        assert_eq!(db_day, day0 + 1);

        // Patch 传 [] 清空 allowed_models，传 <= 0 清空 daily_quota_micros。
        let cleared = store
            .update(
                &id,
                SubKeyPatch {
                    allowed_models: Some(vec![]),
                    daily_quota_micros: Some(-1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cleared.allowed_models, None);
        assert_eq!(cleared.daily_quota_micros, None);
    }

    #[test]
    fn sub_key_store_migrates_legacy_table_idempotently() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        db.with(|c| {
            c.execute_batch(
                "DROP TABLE gateway_sub_keys;
                 CREATE TABLE gateway_sub_keys (
                   id                 TEXT PRIMARY KEY,
                   label              TEXT NOT NULL,
                   key_hash           TEXT UNIQUE NOT NULL,
                   key_hint           TEXT NOT NULL,
                   secret_ref         TEXT NOT NULL,
                   enabled            INTEGER NOT NULL DEFAULT 1,
                   multiplier_bps     INTEGER NOT NULL DEFAULT 10000,
                   per_request_micros INTEGER,
                   allowed_channels   TEXT,
                   client_routes_json TEXT,
                   quota_micros       INTEGER,
                   used_micros        INTEGER NOT NULL DEFAULT 0,
                   period_anchor_ms   INTEGER NOT NULL,
                   expires_at_ms      INTEGER,
                   rpm_limit          INTEGER,
                   note               TEXT,
                   created_at         TEXT NOT NULL,
                   updated_at         TEXT NOT NULL
                 );",
            )
        })
        .unwrap();
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::durable_for_tests());
        let _store1 = SubKeyStore::load(db.clone(), secrets.clone(), Some("tok_test_1".into()));
        let store2 = SubKeyStore::load(db, secrets, Some("tok_test_1".into()));
        let created = store2
            .create(SubKeyInput {
                label: "Migrated".into(),
                allowed_models: Some(vec!["deepseek-*".into()]),
                daily_quota_micros: Some(10_000),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            created.sub_key.allowed_models,
            Some(vec!["deepseek-*".into()])
        );
        assert_eq!(created.sub_key.daily_quota_micros, Some(10_000));
    }

    #[test]
    fn patch_preserves_unspecified_fields_and_charge_at_survives_update_and_midnight() {
        let (db, store, _ledger) = setup();
        let created = store
            .create(SubKeyInput {
                label: "Inflight".into(),
                allowed_models: Some(vec!["*rerank*".into(), "qwen3-*".into()]),
                daily_quota_micros: Some(15_000),
                ..Default::default()
            })
            .unwrap();
        let id = created.sub_key.id.clone();
        let old_rt = store.keyring().read().unwrap().sub_key_by_id(&id).unwrap();

        // allows_scoped_model 绝不让裸通配 *rerank* 误匹配供应商/渠道显示名。
        assert!(!old_rt.allows_scoped_model("rerank-hub/whisper-1"));
        assert!(!old_rt.allows_model("whisper-1"));
        assert!(old_rt.allows_model("bge-reranker-v2-m3"));

        // Patch 传 None 必须保留 allowed_models 与 daily_quota_micros 不变。
        let updated = store
            .update(
                &id,
                SubKeyPatch {
                    label: Some("Inflight Renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.label, "Inflight Renamed");
        assert_eq!(
            updated.allowed_models,
            Some(vec!["*rerank*".into(), "qwen3-*".into()])
        );
        assert_eq!(updated.daily_quota_micros, Some(15_000));

        // 模拟在途请求仍持有 old_rt，在 update() 替换 KeyRing 后完成扣费。
        let day0_ms = ledger::now_ms();
        let day0 = utc_day(day0_ms);
        store.charge_at(&old_rt, 4_000, day0_ms);
        let new_rt = store.keyring().read().unwrap().sub_key_by_id(&id).unwrap();
        assert_eq!(old_rt.used_micros.load(Ordering::Relaxed), 4_000);
        assert_eq!(new_rt.used_micros.load(Ordering::Relaxed), 4_000);
        assert_eq!(new_rt.current_daily_used(day0_ms), 4_000);

        // 跨 UTC 午夜使用同一时间戳同时落库与更新内存。
        let day1_ms = (day0 + 1) * MS_PER_UTC_DAY + 2_000;
        store.charge_at(&old_rt, 2_500, day1_ms);
        assert_eq!(new_rt.used_micros.load(Ordering::Relaxed), 6_500);
        assert_eq!(new_rt.current_daily_used(day1_ms), 2_500);
        let (db_used, db_daily_used, db_day): (i64, i64, i64) = db
            .read(|c| {
                c.query_row(
                    "SELECT used_micros, daily_used_micros, daily_day_utc FROM gateway_sub_keys WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .unwrap();
        assert_eq!((db_used, db_daily_used, db_day), (6_500, 2_500, day0 + 1));

        // 显式清空语义：Some(vec![]) 清空 allowed_models，Some(0) 清空 daily_quota_micros。
        let cleared = store
            .update(
                &id,
                SubKeyPatch {
                    allowed_models: Some(vec![]),
                    daily_quota_micros: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cleared.allowed_models, None);
        assert_eq!(cleared.daily_quota_micros, None);
        // 清空配置时不得回退内存计数。
        let after_clear_rt = store.keyring().read().unwrap().sub_key_by_id(&id).unwrap();
        assert_eq!(after_clear_rt.used_micros.load(Ordering::Relaxed), 6_500);
        assert_eq!(after_clear_rt.current_daily_used(day1_ms), 2_500);
    }
}
