//! 字节跳动 Trae IDE（国内版 CN + 国际版 Global + SOLO）原生协议、
//! `tc`/`byteCrypto` 离线解密器与 `llm_utils_chat` 原生流式推理引擎。
//!
//! 协议出处：`trae2api-hub` / `Trae2api-cn` / `dsh-trae-api`：
//!
//! - 凭证存储：Trae 桌面端将 `iCubeAuthInfo://icube.cloudide` 写入 `User/globalStorage/storage.json`
//!   （明文 JSON 或 6 字节魔数头的 `tc`/`byteCrypto` AES-128-CBC + SHA-512 完整性校验密文）；
//! - 令牌刷新：`POST {account_host}/cloudide/api/v3/trae/oauth/ExchangeToken`（进程内按号单飞缓存，
//!   距 JWT `exp` 不足 300s 或遇到 401/1001 时自动刷新）；
//! - 推理端点：`POST {base_url}/api/agent/v3/llm_utils_chat`（`messages[].content` 必须为 parts 数组，
//!   assistant 历史工具调用走 `function_call`，`tools[].function.parameters` 必须为 JSON 字符串，
//!   `tool_choice` 拍平为字符串且 `None` 时同时省略 `tool_choice` 与 `tools`）；
//! - SSE 事件：`output`（正文 / 思考 / 工具调用）、`token_usage`、`done`、`error`。

use super::common::{
    async_lock_for, jwt_claim_identity, now_unix_ms, now_unix_secs,
    provider_matches_local_identity, sha256_hex, short_identity_suffix,
    upsert_local_pool_provider_with_identity, user_home_dir,
};
use crate::error::{UpstreamError, UpstreamKind};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Role, ToolCall,
    ToolChoice, Usage,
};
use crate::sse::SseDecoder;
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, bare_model, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use boring2::symm::{decrypt as aes_decrypt, Cipher};
use rand::Rng as _;
use regex::Regex;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_CN_BASE_URL: &str = "https://trae-api-cn.mchost.guru";
pub const DEFAULT_INTL_BASE_URL: &str = "https://coresg-normal.trae.ai";
pub const DEFAULT_CN_OAUTH_HOST: &str = "https://api.trae.com.cn";
pub const DEFAULT_CN_DESKTOP_OAUTH_HOST: &str = "https://api.trae.cn";
pub const DEFAULT_INTL_OAUTH_HOST: &str = "https://api-sg-central.trae.ai";
pub const WEBSITE_CN: &str = "https://www.trae.cn";
pub const WEBSITE_INTL: &str = "https://www.trae.ai";

pub const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
pub const IDE_VERSION_CN: &str = "3.4.36";
pub const IDE_VERSION_INTL: &str = "3.6.2";
pub const IDE_VERSION_SOLO: &str = "0.1.52";
pub const IDE_VERSION_CODE: &str = "20260901";
pub const PLUGIN_VERSION_IDE: &str = "2.3.118016";
pub const PLUGIN_VERSION_SOLO: &str = "2.3.62834";
pub const CLIENT_ID_IDE: &str = "ono9krqynydwx5";
pub const CLIENT_ID_SOLO: &str = "en1oxy7wnw8j9n";
const TRAE_DESKTOP_EXCHANGE_PATH: &str = "/trae/api/v3/oauth/ExchangeToken";
const TRAE_LEGACY_EXCHANGE_PATH: &str = "/cloudide/api/v3/trae/oauth/ExchangeToken";
const TRAE_USER_INFO_PATH: &str = "/cloudide/api/v3/trae/GetUserInfo";

pub const LOCAL_PROVIDER_NAME_CN: &str = "Trae CN";
pub const LOCAL_PROVIDER_NAME_INTL: &str = "Trae Global";

/// JWT 提前刷新窗口（到期前 300 秒触发自动刷新）。
pub const TOKEN_REFRESH_MARGIN_SECS: i64 = 300;
const TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const CHAT_SEND_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(1200);
const RATE_LIMIT_BACKOFF_SECS: i64 = 60;
const TRAE_DEVICE_ID_MIN: u64 = 1_000_000_000_000_000;
const TRAE_DEVICE_ID_MAX_EXCLUSIVE: u64 = 4_000_000_000_000_000;

pub const CN_SEED_MODELS: &[&str] = &[
    "Doubao-Seed-Evolving",
    "Doubao-Seed-2.1-Pro",
    "Doubao-Seed-2.1-Turbo",
    "Doubao-Seed-Code",
    "DeepSeek-V4-Pro-Official",
    "DeepSeek-V4-Flash-Official",
    "deepseek-v4.1-flash",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "kimi-k3",
    "kimi-k2.8-preview",
    "qwen3.8-max",
    "qwen3.8-flash",
    "minimax-m3",
];

pub const INTL_SEED_MODELS: &[&str] = &[
    "aws_claude_4.7_opus",
    "aws_claude_4.6_sonnet",
    "gpt-6-astra",
    "gpt-5.5",
    "gpt-5.4",
    "gemini_3.1_pro",
    "gemini_3_flash",
    "grok-4",
    "kimi-k2.5",
    "minimax-m3",
];

// ---------- tc / byteCrypto 离线解密器 ----------

const TC_MAGIC_AES: [u8; 6] = [0x74, 0x63, 0x05, 0x10, 0x00, 0x00];
const TC_MAGIC_AES_PRIVATE: [u8; 6] = [0x12, 0x39, 0x20, 0x20, 0x02, 0x03];

const SALT_A: [u8; 64] = [
    82, 9, 106, 213, 48, 54, 165, 56, 191, 64, 163, 158, 129, 243, 215, 251, 124, 227, 57, 130,
    155, 47, 255, 135, 52, 142, 67, 68, 196, 222, 233, 203, 84, 123, 148, 50, 166, 194, 35, 61,
    238, 76, 149, 11, 66, 250, 195, 78, 8, 46, 161, 102, 40, 217, 36, 178, 118, 91, 162, 73, 109,
    139, 209, 37,
];

const SALT_B: [u8; 64] = [
    31, 221, 168, 51, 136, 7, 199, 49, 177, 18, 16, 89, 39, 128, 236, 95, 96, 81, 127, 169, 25,
    181, 74, 13, 45, 229, 122, 159, 147, 201, 156, 239, 160, 224, 59, 77, 174, 42, 245, 176, 200,
    235, 187, 60, 131, 83, 153, 97, 23, 43, 4, 126, 186, 119, 214, 38, 225, 105, 20, 99, 85, 33,
    12, 125,
];

const SALT_C: [u8; 64] = [
    191, 192, 216, 250, 122, 246, 220, 97, 31, 254, 98, 27, 8, 72, 71, 176, 135, 99, 96, 18, 127,
    101, 203, 104, 211, 102, 191, 125, 37, 72, 150, 156, 51, 229, 121, 35, 17, 153, 141, 177, 110,
    131, 150, 128, 172, 255, 254, 6, 18, 140, 55, 62, 236, 249, 135, 64, 135, 12, 117, 4, 89, 149,
    168, 209,
];

const SALT_D: [u8; 64] = [
    246, 204, 26, 232, 232, 70, 129, 109, 223, 146, 169, 242, 23, 241, 105, 145, 50, 196, 165, 42,
    254, 120, 3, 54, 244, 207, 209, 85, 53, 6, 138, 106, 175, 148, 31, 204, 186, 186, 165, 182, 87,
    142, 49, 10, 39, 110, 26, 154, 86, 56, 173, 125, 18, 64, 198, 225, 99, 99, 83, 82, 191, 134,
    76, 170,
];

fn xor_salt(a: &[u8; 64], b: &[u8; 64]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for i in 0..64 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// 离线解密 Trae `tc` / `byteCrypto` Base64 密文块。
///
/// 格式：`magic[0..6] || random[6..38] || AES-128-CBC(PKCS#7, SHA512(plain) || plain)`。
/// 密钥派生：`h1 = SHA512(random)`，`h2 = SHA512(h1 || salt)`，`key = h2[0..16]`，`iv = h2[16..32]`。
pub fn decrypt_tc_blob(b64: &str) -> Result<String> {
    let clean: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Err(AppError::invalid("tc 密文为空"));
    }
    let raw = STANDARD
        .decode(&clean)
        .or_else(|_| STANDARD_NO_PAD.decode(clean.trim_end_matches('=')))
        .map_err(|e| AppError::invalid(format!("tc 密文 Base64 解码失败：{e}")))?;

    if raw.len() < 6 + 32 + 16 {
        return Err(AppError::invalid("tc 密文长度不足"));
    }
    let salt = if raw[..6] == TC_MAGIC_AES {
        xor_salt(&SALT_A, &SALT_B)
    } else if raw[..6] == TC_MAGIC_AES_PRIVATE {
        xor_salt(&SALT_C, &SALT_D)
    } else {
        return Err(AppError::invalid("未知的 tc 密文魔数头"));
    };

    let random = &raw[6..38];
    let ciphertext = &raw[38..];
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(AppError::invalid("tc 密文块长度不是 16 字节对齐"));
    }

    let h1 = Sha512::digest(random);
    let mut hasher = Sha512::new();
    hasher.update(h1);
    hasher.update(salt);
    let h2 = hasher.finalize();

    let key = &h2[0..16];
    let iv = &h2[16..32];

    let plain = aes_decrypt(Cipher::aes_128_cbc(), key, Some(iv), ciphertext)
        .map_err(|e| AppError::invalid(format!("tc 密文 AES-128-CBC 解密失败：{e}")))?;

    if plain.len() < 64 {
        return Err(AppError::invalid("tc 明文缺少 64 字节 SHA-512 校验头"));
    }
    let expected_hash = &plain[..64];
    let payload = &plain[64..];
    let actual_hash = Sha512::digest(payload);
    if actual_hash.as_slice() != expected_hash {
        return Err(AppError::invalid("tc 密文 SHA-512 完整性校验失败"));
    }

    String::from_utf8(payload.to_vec())
        .map_err(|e| AppError::invalid(format!("tc 明文不是合法 UTF-8：{e}")))
}

fn looks_like_tc_blob(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 60 || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }
    let prefix: String = trimmed.chars().take(12).collect();
    let Ok(bytes) = STANDARD_NO_PAD.decode(prefix.trim_end_matches('=')) else {
        return false;
    };
    bytes.len() >= 6 && (bytes[..6] == TC_MAGIC_AES || bytes[..6] == TC_MAGIC_AES_PRIVATE)
}

// ---------- 凭证模型与解析 ----------

/// Trae 客户端表面类型（IDE 桌面端 / SOLO 客户端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraeClientSurface {
    #[serde(rename = "trae-ide")]
    Ide,
    #[serde(rename = "trae-solo")]
    Solo,
}

impl TraeClientSurface {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ide => "trae-ide",
            Self::Solo => "trae-solo",
        }
    }

    pub fn from_opt(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("trae-solo" | "solo" | "solo-cn" | "solo-sg") => Self::Solo,
            _ => Self::Ide,
        }
    }

    pub fn client_id(&self) -> &'static str {
        match self {
            Self::Ide => CLIENT_ID_IDE,
            Self::Solo => CLIENT_ID_SOLO,
        }
    }

    pub fn auth_from(&self) -> &'static str {
        match self {
            Self::Ide => "trae",
            Self::Solo => "solo",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraeCredentials {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `"cn"` | `"intl"`
    pub realm: String,
    /// `"cn"` | `"solo"` | `"sg"` | `"solo-sg"`
    pub edition: String,
    pub device_id: String,
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_private_key_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_public_key_pem: Option<String>,
}

impl fmt::Debug for TraeCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraeCredentials")
            .field("token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("user_id", &self.user_id)
            .field("host", &self.host)
            .field("realm", &self.realm)
            .field("edition", &self.edition)
            .field("device_id", &self.device_id)
            .field("machine_id", &self.machine_id)
            .field("email", &self.email)
            .field("client_surface", &self.client_surface)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("platform_code", &self.platform_code)
            .field(
                "device_private_key_pem",
                &self.device_private_key_pem.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "device_public_key_pem",
                &self.device_public_key_pem.as_ref().map(|_| "[PRESENT]"),
            )
            .finish()
    }
}

/// Trae Loopback OAuth 登录发起态（供 `webview_login.rs` 与桌面端 PKCE+ECDSA 授权使用）。
#[derive(Clone, Serialize, Deserialize)]
pub struct TraeOAuthStart {
    pub authorize_url: String,
    pub state: String,
    pub code_verifier: String,
    pub device_id: String,
    pub machine_id: String,
    pub client_id: String,
    pub device_private_key_pem: String,
    pub device_public_key_pem: String,
    pub realm: String,
    pub surface: String,
    pub callback_url: String,
}

impl fmt::Debug for TraeOAuthStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraeOAuthStart")
            .field("authorize_url", &self.authorize_url)
            .field("state", &self.state)
            .field("code_verifier", &"[REDACTED]")
            .field("device_id", &self.device_id)
            .field("machine_id", &self.machine_id)
            .field("client_id", &self.client_id)
            .field("device_private_key_pem", &"[REDACTED]")
            .field("device_public_key_pem", &"[PRESENT]")
            .field("realm", &self.realm)
            .field("surface", &self.surface)
            .field("callback_url", &self.callback_url)
            .finish()
    }
}

// ---------- ECDSA P-256 设备密钥对与 DeviceProof 签名 ----------

const P256_SPKI_HEADER: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn decode_pem_block(pem: &str) -> Result<(String, Vec<u8>)> {
    let mut label = String::new();
    let mut body = String::new();
    let mut inside = false;
    for raw_line in pem.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            if let Some(l) = rest.strip_suffix("-----") {
                label = l.trim().to_string();
                inside = true;
                continue;
            }
        }
        if line.starts_with("-----END ") {
            break;
        }
        if inside {
            body.push_str(line);
        }
    }
    if label.is_empty() || body.is_empty() {
        return Err(AppError::invalid("Trae 设备密钥不是合法 PEM 格式"));
    }
    let der = STANDARD
        .decode(&body)
        .or_else(|_| STANDARD_NO_PAD.decode(body.trim_end_matches('=')))
        .map_err(|e| AppError::invalid(format!("Trae 设备密钥 PEM Base64 解码失败：{e}")))?;
    Ok((label, der))
}

fn p256_public_pem_from_uncompressed(pub_bytes: &[u8]) -> Result<String> {
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        return Err(AppError::invalid("Trae P-256 公钥格式无效"));
    }
    let mut spki = Vec::with_capacity(P256_SPKI_HEADER.len() + pub_bytes.len());
    spki.extend_from_slice(&P256_SPKI_HEADER);
    spki.extend_from_slice(pub_bytes);
    Ok(encode_pem("PUBLIC KEY", &spki))
}

fn generate_p256_device_keypair() -> Result<(String, String)> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| AppError::invalid("生成 Trae ECDSA P-256 设备密钥对失败"))?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| AppError::invalid("加载新生成的 Trae P-256 设备密钥失败"))?;
    let priv_pem = encode_pem("PRIVATE KEY", pkcs8.as_ref());
    let pub_pem = p256_public_pem_from_uncompressed(kp.public_key().as_ref())?;
    Ok((priv_pem, pub_pem))
}

fn load_p256_keypair_from_pem(private_key_pem: &str) -> Result<EcdsaKeyPair> {
    let rng = SystemRandom::new();
    let (label, der) = decode_pem_block(private_key_pem)?;
    if label == "PRIVATE KEY" {
        if let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &der, &rng) {
            return Ok(kp);
        }
    }
    // 兼容 SEC1 (`BEGIN EC PRIVATE KEY`) 或其他 OpenSSL PEM 形态：经 boring2 转为标准 PKCS#8 DER 再交给 ring 签名。
    let pkey = boring2::pkey::PKey::private_key_from_pem(private_key_pem.as_bytes())
        .map_err(|e| AppError::invalid(format!("解析 Trae 设备私钥 PEM 失败：{e}")))?;
    let pkcs8_pem = pkey
        .private_key_to_pem_pkcs8()
        .map_err(|e| AppError::invalid(format!("转换 Trae 设备私钥为 PKCS#8 失败：{e}")))?;
    let pkcs8_str = String::from_utf8(pkcs8_pem)
        .map_err(|e| AppError::invalid(format!("PKCS#8 PEM UTF-8 异常：{e}")))?;
    let (_, pkcs8_der) = decode_pem_block(&pkcs8_str)?;
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_der, &rng)
        .map_err(|_| AppError::invalid("Trae 设备私钥不是合法的 P-256 ECDSA 私钥"))
}

fn derive_public_key_pem(private_key_pem: &str) -> Result<String> {
    let kp = load_p256_keypair_from_pem(private_key_pem)?;
    p256_public_pem_from_uncompressed(kp.public_key().as_ref())
}

/// 为 Trae v3 桌面端 `ExchangeToken` 签发 `DeviceProof.Signature`（ECDSA-SHA256 ASN.1 DER → Base64）。
///
/// 签名载荷：`"POST\n{path}\n{client_id}\n{refresh_token}\n{timestamp}\n{nonce}"`
pub fn sign_device_proof(
    private_key_pem: &str,
    path: &str,
    client_id: &str,
    refresh_token: &str,
    timestamp: i64,
    nonce: &str,
) -> Result<String> {
    let kp = load_p256_keypair_from_pem(private_key_pem)?;
    let rng = SystemRandom::new();
    let payload = format!("POST\n{path}\n{client_id}\n{refresh_token}\n{timestamp}\n{nonce}");
    let sig = kp
        .sign(&rng, payload.as_bytes())
        .map_err(|_| AppError::invalid("Trae DeviceProof ECDSA-SHA256 签名失败"))?;
    Ok(STANDARD.encode(sig.as_ref()))
}

fn generate_random_device_id() -> String {
    let span = TRAE_DEVICE_ID_MAX_EXCLUSIVE - TRAE_DEVICE_ID_MIN;
    let mut raw = [0u8; 8];
    rand::rng().fill_bytes(&mut raw);
    let r = u64::from_be_bytes(raw);
    let id = TRAE_DEVICE_ID_MIN + (r % span);
    id.to_string()
}

fn generate_pkce_pair() -> (String, String) {
    let mut raw = [0u8; 48];
    rand::rng().fill_bytes(&mut raw);
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn build_oauth_http_client(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let trimmed = proxy_url.map(str::trim).filter(|s| !s.is_empty());
    let Some(proxy) = trimmed else {
        return Ok(crate::outbound::http_client());
    };
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));
    let mut req_proxy = reqwest::Proxy::all(proxy)
        .map_err(|e| AppError::invalid(format!("代理地址格式无效：{e}")))?;
    req_proxy = req_proxy.no_proxy(reqwest::NoProxy::from_string(crate::outbound::BYPASS_LOCAL));
    builder = builder.proxy(req_proxy);
    builder
        .build()
        .map_err(|e| AppError::network(format!("构造 OAuth HTTP 客户端失败：{e}")))
}

fn os_info_for_device() -> (&'static str, &'static str) {
    #[cfg(target_os = "windows")]
    {
        ("windows", "Windows 11")
    }
    #[cfg(target_os = "linux")]
    {
        ("linux", "Linux")
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        ("mac", "macOS")
    }
}

/// 生成 Trae Loopback OAuth 登录启动参数（支持 IDE PKCE+ECDSA 与 SOLO 两种表面）。
pub fn prepare_oauth_login(
    realm: &str,
    surface: Option<&str>,
    callback_port: u16,
) -> Result<TraeOAuthStart> {
    let norm_realm = if infer_realm_from_str(realm) == Some("intl") {
        "intl"
    } else {
        "cn"
    };
    let surface_enum = if surface.is_some() {
        TraeClientSurface::from_opt(surface)
    } else if realm.to_ascii_lowercase().contains("solo") {
        TraeClientSurface::Solo
    } else {
        TraeClientSurface::Ide
    };
    let (code_verifier, code_challenge) = generate_pkce_pair();
    let state = Uuid::new_v4().to_string();
    let device_id = generate_random_device_id();
    let machine_id = Uuid::new_v4().to_string();
    let client_id = surface_enum.client_id().to_string();
    let (device_private_key_pem, device_public_key_pem) = generate_p256_device_keypair()?;
    let callback_url = format!("http://127.0.0.1:{callback_port}/authorize");

    let console_host = if norm_realm == "intl" {
        WEBSITE_INTL
    } else {
        WEBSITE_CN
    };
    let (app_version, plugin_version) = match surface_enum {
        TraeClientSurface::Solo => (IDE_VERSION_SOLO, PLUGIN_VERSION_SOLO),
        TraeClientSurface::Ide => (
            if norm_realm == "intl" {
                IDE_VERSION_INTL
            } else {
                IDE_VERSION_CN
            },
            PLUGIN_VERSION_IDE,
        ),
    };
    let (_, os_version, device_brand) = device_platform_headers();

    let mut url = reqwest::Url::parse(&format!("{console_host}/authorization"))
        .map_err(|e| AppError::invalid(format!("构造 Trae 授权地址失败：{e}")))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("login_version", "1");
        q.append_pair("auth_from", surface_enum.auth_from());
        q.append_pair("login_channel", "native_ide");
        q.append_pair("plugin_version", plugin_version);
        q.append_pair("auth_type", "local");
        q.append_pair("client_id", &client_id);
        q.append_pair("redirect", "0");
        q.append_pair("login_trace_id", &state);
        q.append_pair("auth_callback_url", &callback_url);
        q.append_pair("machine_id", &machine_id);
        q.append_pair("device_id", &device_id);
        q.append_pair("x_device_id", &device_id);
        q.append_pair("x_machine_id", &machine_id);
        q.append_pair("x_device_brand", device_brand);
        q.append_pair("x_device_type", "PC");
        q.append_pair("x_os_version", os_version);
        q.append_pair("x_app_version", app_version);
        q.append_pair("x_app_type", "stable");
        if surface_enum == TraeClientSurface::Ide {
            q.append_pair("code_challenge", &code_challenge);
            q.append_pair("code_challenge_method", "S256");
        }
    }

    Ok(TraeOAuthStart {
        authorize_url: url.to_string(),
        state,
        code_verifier,
        device_id,
        machine_id,
        client_id,
        device_private_key_pem,
        device_public_key_pem,
        realm: norm_realm.to_string(),
        surface: surface_enum.as_str().to_string(),
        callback_url,
    })
}

fn parse_callback_query(callback_url: &str) -> Result<HashMap<String, String>> {
    let trimmed = callback_url.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid("Trae OAuth 回调地址为空"));
    }
    let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("http://127.0.0.1{trimmed}")
    } else if trimmed.starts_with('?') {
        format!("http://127.0.0.1/authorize{trimmed}")
    } else {
        format!("http://127.0.0.1/authorize?{trimmed}")
    };
    let parsed = reqwest::Url::parse(&normalized)
        .map_err(|e| AppError::invalid(format!("Trae OAuth 回调 URL 无法解析：{e}")))?;
    let mut map = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        map.insert(k.into_owned(), v.into_owned());
    }
    Ok(map)
}

fn parse_json_query_param(raw: Option<&String>) -> Option<Value> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(s)
        .ok()
        .filter(|v| v.is_object())
}

/// 完成 Trae Loopback OAuth 回调换票，兼容 IDE PKCE `authCodeInfo`/`code` 与 SOLO 直返 `refreshToken`/`userJwt` 两种形态，
/// 并跟进调用 `GetUserInfo` 补齐 `user_id` 与昵称/邮箱。
pub async fn complete_oauth_callback(
    start: &TraeOAuthStart,
    callback_url: &str,
    proxy_url: Option<&str>,
    oauth_host_override: Option<&str>,
) -> Result<TraeCredentials> {
    let params = parse_callback_query(callback_url)?;

    for trace_key in ["loginTraceID", "loginTraceId", "login_trace_id", "state"] {
        if let Some(trace) = params
            .get(trace_key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !start.state.trim().is_empty() && trace != start.state.trim() {
                return Err(AppError::invalid(
                    "Trae 授权回调 state / loginTraceID 与本次登录会话不匹配",
                ));
            }
            break;
        }
    }

    let is_intl = start.realm.eq_ignore_ascii_case("intl");
    let surface_enum = TraeClientSurface::from_opt(Some(&start.surface));
    let is_solo = surface_enum == TraeClientSurface::Solo;
    let edition = match (is_intl, is_solo) {
        (false, false) => "cn",
        (false, true) => "solo",
        (true, false) => "sg",
        (true, true) => "solo-sg",
    };
    let ide_version = if is_solo {
        IDE_VERSION_SOLO
    } else if is_intl {
        IDE_VERSION_INTL
    } else {
        IDE_VERSION_CN
    };

    let oauth_host = oauth_host_override
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if is_intl {
                DEFAULT_INTL_OAUTH_HOST.to_string()
            } else {
                DEFAULT_CN_DESKTOP_OAUTH_HOST.to_string()
            }
        });

    let user_info_param = parse_json_query_param(params.get("userInfo"));
    let user_jwt_param = parse_json_query_param(params.get("userJwt"));
    let auth_code_info = parse_json_query_param(params.get("authCodeInfo"));

    let auth_code = auth_code_info
        .as_ref()
        .and_then(|v| pick_json_field(v, &["/AuthCode", "/authCode", "/code"]))
        .or_else(|| {
            ["code", "authCode", "auth_code"].iter().find_map(|k| {
                params
                    .get(*k)
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });

    let direct_refresh = params
        .get("refreshToken")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            user_jwt_param.as_ref().and_then(|v| {
                pick_json_field(v, &["/RefreshToken", "/refreshToken", "/refresh_token"])
            })
        });
    let direct_jwt = user_jwt_param
        .as_ref()
        .and_then(|v| pick_json_field(v, &["/Token", "/token", "/accessToken", "/access_token"]));

    let mut user_id = user_info_param
        .as_ref()
        .and_then(|v| pick_json_field(v, &["/UserID", "/userId", "/user_id", "/uid"]));
    let mut email_or_nick = user_info_param.as_ref().and_then(|v| {
        pick_json_field(
            v,
            &[
                "/Email",
                "/email",
                "/ScreenName",
                "/screenName",
                "/Username",
                "/username",
            ],
        )
    });

    let client = build_oauth_http_client(proxy_url)?;
    let (os_info, os_version) = os_info_for_device();
    let ua = if is_solo {
        format!("Trae/{IDE_VERSION_SOLO}")
    } else {
        format!("Trae/{ide_version}")
    };

    let (token, refresh_token): (String, Option<String>) = if let Some(code) = auth_code {
        let exchange_url = format!("{oauth_host}{TRAE_DESKTOP_EXCHANGE_PATH}");
        let body = json!({
            "ClientID": start.client_id,
            "AuthCode": code,
            "CodeVerifier": start.code_verifier,
            "IDEVersion": ide_version,
            "DeviceInfo": {
                "DeviceID": start.device_id,
                "MachineID": start.machine_id,
                "PlatformCode": if is_solo { "SOLO_PC" } else { "IDE_PC" },
                "DeviceType": "PC",
                "ClientVersion": ide_version,
                "OSInfo": os_info,
                "OSVersion": os_version,
                "DevicePublicKey": start.device_public_key_pem,
            }
        });
        let resp = client
            .post(&exchange_url)
            .timeout(TOKEN_REFRESH_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("User-Agent", &ua)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::network(format!("Trae OAuth 换票网络失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(AppError::upstream(format!(
                "Trae OAuth 换票被拒绝（HTTP {status}）"
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::upstream(format!("Trae OAuth 换票响应不是 JSON：{e}")))?;
        let tok = pick_json_field(
            &v,
            &[
                "/Result/Token",
                "/Result/token",
                "/Data/Token",
                "/data/token",
                "/Token",
                "/token",
            ],
        )
        .ok_or_else(|| AppError::upstream("Trae OAuth 换票响应缺少 Token"))?;
        let rt = pick_json_field(
            &v,
            &[
                "/Result/RefreshToken",
                "/Result/refresh_token",
                "/Data/RefreshToken",
                "/data/refresh_token",
                "/RefreshToken",
                "/refresh_token",
            ],
        );
        if user_id.is_none() {
            user_id = pick_json_field(&v, &["/Result/UserID", "/Result/userId", "/UserID"]);
        }
        (tok, rt)
    } else if let Some(rt_in) = direct_refresh {
        let exchange_url = format!("{oauth_host}{TRAE_LEGACY_EXCHANGE_PATH}");
        let body = json!({
            "ClientID": start.client_id,
            "RefreshToken": rt_in,
            "ClientSecret": "-",
            "UserID": user_id.clone().unwrap_or_default(),
        });
        let resp = client
            .post(&exchange_url)
            .timeout(TOKEN_REFRESH_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("X-App-Id", APP_ID)
            .header("X-Ide-Version", ide_version)
            .header("X-Device-Id", &start.device_id)
            .header("X-Machine-Id", &start.machine_id)
            .header("User-Agent", &ua)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::network(format!("Trae SOLO 换票网络失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(AppError::upstream(format!(
                "Trae SOLO 换票被拒绝（HTTP {status}）"
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::upstream(format!("Trae SOLO 换票响应不是 JSON：{e}")))?;
        let tok = pick_json_field(
            &v,
            &[
                "/Result/Token",
                "/Result/token",
                "/Data/Token",
                "/data/token",
                "/Token",
                "/token",
            ],
        )
        .or(direct_jwt)
        .ok_or_else(|| AppError::upstream("Trae SOLO 换票响应缺少 Token"))?;
        let rt_out = pick_json_field(
            &v,
            &[
                "/Result/RefreshToken",
                "/Result/refresh_token",
                "/Data/RefreshToken",
                "/data/refresh_token",
                "/RefreshToken",
                "/refresh_token",
            ],
        )
        .or(Some(rt_in));
        if user_id.is_none() {
            user_id = pick_json_field(&v, &["/Result/UserID", "/Result/userId", "/UserID"]);
        }
        (tok, rt_out)
    } else if let Some(tok) = direct_jwt {
        (tok, None)
    } else {
        return Err(AppError::invalid(
            "Trae 授权回调缺少 authCodeInfo/code 或 refreshToken/userJwt",
        ));
    };

    // 跟进调用 GetUserInfo 补齐 user_id 与昵称/邮箱（容错：若已有 user_id 则不阻断登录）
    let user_info_url = format!("{oauth_host}{TRAE_USER_INFO_PATH}");
    if let Ok(resp) = client
        .post(&user_info_url)
        .timeout(Duration::from_secs(15))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("X-Cloudide-Token", &token)
        .header("Authorization", format!("Cloud-IDE-JWT {token}"))
        .header("User-Agent", &ua)
        .json(&json!({
            "ReqSource": "IDE",
            "IDEVersion": ide_version,
        }))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(uid) = pick_json_field(
                    &v,
                    &["/Result/UserID", "/Result/userId", "/Result/uid", "/UserID"],
                ) {
                    user_id = Some(uid);
                }
                if let Some(label) = pick_json_field(
                    &v,
                    &[
                        "/Result/Email",
                        "/Result/email",
                        "/Result/ScreenName",
                        "/Result/screenName",
                        "/Result/Username",
                        "/Result/NonPlainTextMobile",
                    ],
                ) {
                    email_or_nick = Some(label);
                }
            }
        }
    }

    if user_id.is_none() {
        user_id = extract_jwt_uid(&token);
    }

    let oauth_client_id = if start.client_id.trim().is_empty() {
        if is_solo {
            CLIENT_ID_SOLO
        } else {
            CLIENT_ID_IDE
        }
        .to_string()
    } else {
        start.client_id.clone()
    };
    let platform_code = if is_solo { "SOLO_PC" } else { "IDE_PC" }.to_string();

    Ok(TraeCredentials {
        token,
        refresh_token,
        user_id,
        host: None,
        realm: start.realm.clone(),
        edition: edition.to_string(),
        device_id: start.device_id.clone(),
        machine_id: start.machine_id.clone(),
        email: email_or_nick,
        client_surface: Some(start.surface.clone()),
        oauth_client_id: Some(oauth_client_id),
        platform_code: Some(platform_code),
        device_private_key_pem: Some(start.device_private_key_pem.clone()),
        device_public_key_pem: Some(start.device_public_key_pem.clone()),
    })
}

fn is_valid_trae_device_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 16
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && trimmed
            .parse::<u64>()
            .is_ok_and(|n| n > 0 && n < TRAE_DEVICE_ID_MAX_EXCLUSIVE)
}

fn deterministic_device_id(seed: &str) -> String {
    let digest = Sha256::digest(format!("trae:device:{seed}").as_bytes());
    let n = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    let span = TRAE_DEVICE_ID_MAX_EXCLUSIVE - TRAE_DEVICE_ID_MIN;
    let id = TRAE_DEVICE_ID_MIN + (n % span);
    id.to_string()
}

fn normalize_device_id(raw: Option<String>, seed: &str) -> String {
    if let Some(candidate) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if is_valid_trae_device_id(candidate) {
            return candidate.to_string();
        }
        return deterministic_device_id(&format!("norm:{candidate}"));
    }
    deterministic_device_id(seed)
}

fn deterministic_machine_id(seed: &str) -> String {
    sha256_hex(format!("trae:machine:{seed}").as_bytes())
}

fn strip_auth_prefix(raw: &str) -> &str {
    let s = raw.trim();
    for prefix in [
        "Cloud-IDE-JWT ",
        "cloud-ide-jwt ",
        "Bearer ",
        "bearer ",
        "JWT ",
        "jwt ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    s
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let payload = strip_auth_prefix(token).split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 从 Trae JWT 中解析 `exp`（Unix 秒）。
pub fn jwt_exp_unix(token: &str) -> Option<i64> {
    decode_jwt_payload(token)?
        .get("exp")
        .and_then(Value::as_i64)
}

fn extract_jwt_uid(token: &str) -> Option<String> {
    let payload = decode_jwt_payload(token)?;
    for ptr in [
        "/user_id",
        "/userId",
        "/uid",
        "/sub",
        "/data/user_id",
        "/data/userId",
        "/data/uid",
    ] {
        if let Some(v) = payload.pointer(ptr) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            if let Some(n) = v.as_i64().filter(|&n| n > 0) {
                return Some(n.to_string());
            }
        }
    }
    None
}

fn infer_realm_from_str(s: &str) -> Option<&'static str> {
    let lower = s.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower == "cn"
        || lower == "solo"
        || lower.contains("trae.cn")
        || lower.contains("trae.com.cn")
        || lower.contains("mchost.guru")
        || lower.contains("marscode.cn")
        || lower.contains("api-cn")
        || lower.contains("cn-")
    {
        return Some("cn");
    }
    if lower == "intl"
        || lower == "sg"
        || lower == "global"
        || lower == "solo-sg"
        || lower.contains("trae.ai")
        || lower.contains("marscode.com")
        || lower.contains("coresg")
        || lower.contains("api-sg")
    {
        return Some("intl");
    }
    None
}

/// 根据 `base_url` 判断是否属于 Trae 国内区（CN：`trae.cn` / `mchost.guru` / `marscode.cn` / `api-cn` / `cn-`）。
pub fn is_cn_base_url(base_url: &str) -> bool {
    infer_realm_from_str(base_url) == Some("cn")
}

/// 解析 Trae `POST /api/ide/v1/batch_get_detail_param` 响应中的可用模型名列表（保序去重）。
/// 自动过滤掉用户自定义模型（`display_config.is_custom_model == true` / `custom_model_*`）、
/// 不可见模型（`is_invisible_to_user == true`）以及已关闭的模型（`config_switch == false`）。
pub fn parse_batch_detail_param_models(v: &Value) -> Vec<String> {
    fn is_excluded_catalog_item(item: &Value, name: &str) -> bool {
        if name.starts_with("custom_model_") {
            return true;
        }
        let display = item.get("display_config");
        let is_custom = display
            .and_then(|d| d.get("is_custom_model"))
            .and_then(Value::as_bool)
            .or_else(|| item.get("is_custom_model").and_then(Value::as_bool))
            .unwrap_or(false);
        if is_custom {
            return true;
        }
        let is_invisible = item
            .get("is_invisible_to_user")
            .and_then(Value::as_bool)
            .or_else(|| {
                display
                    .and_then(|d| d.get("is_invisible_to_user"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        if is_invisible {
            return true;
        }
        let config_switch = item
            .get("config_switch")
            .and_then(Value::as_bool)
            .or_else(|| {
                display
                    .and_then(|d| d.get("config_switch"))
                    .and_then(Value::as_bool)
            });
        config_switch == Some(false)
    }

    fn push_config_names(
        arr: &[Value],
        out: &mut Vec<String>,
        seen: &mut std::collections::HashSet<String>,
    ) {
        for item in arr {
            if let Some(name) = item
                .get("config_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if is_excluded_catalog_item(item, name) {
                    continue;
                }
                if seen.insert(name.to_string()) {
                    out.push(name.to_string());
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Some(fn_configs) = v
        .get("function_configs")
        .or_else(|| v.pointer("/data/function_configs"))
        .or_else(|| v.pointer("/Result/function_configs"))
        .and_then(Value::as_array)
    {
        for cfg in fn_configs {
            if let Some(list) = cfg.get("config_info_list").and_then(Value::as_array) {
                push_config_names(list, &mut out, &mut seen);
            }
        }
    }

    if out.is_empty() {
        if let Some(list) = v
            .get("config_info_list")
            .or_else(|| v.pointer("/data/config_info_list"))
            .or_else(|| v.pointer("/Result/config_info_list"))
            .and_then(Value::as_array)
        {
            push_config_names(list, &mut out, &mut seen);
        }
    }
    out
}

/// 实时拉取 Trae 在线模型目录（`POST {root}/api/ide/v1/batch_get_detail_param`），经账号隔离代理执行。
pub async fn fetch_live_model_catalog(
    base_url: &str,
    raw_key: &str,
    scope: Option<&str>,
) -> std::result::Result<Vec<String>, String> {
    let mut creds = TraeCredentials::parse_with_base_url(raw_key, base_url)
        .map_err(|e| format!("Trae 凭证解析失败：{e}"))?;
    if let Some(sc) = scope.map(str::trim).filter(|s| !s.is_empty()) {
        creds = creds.with_pinned_machine_id(sc);
    }
    if creds.token.trim().is_empty() {
        return Err("Trae token 为空，无法拉取在线模型目录".to_string());
    }
    let root = if !base_url.trim().is_empty() {
        base_url.trim().trim_end_matches('/').to_string()
    } else {
        creds.account_host(None)
    };
    let url = format!("{root}/api/ide/v1/batch_get_detail_param");
    let client = match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sc) => crate::outbound::http_client_for_account(sc),
        None => crate::outbound::http_client(),
    };
    let mut req = client.post(&url).timeout(Duration::from_secs(20));
    for (k, v) in build_chat_headers(&creds, &[]) {
        if k.eq_ignore_ascii_case("accept") {
            req = req.header("Accept", "application/json");
        } else {
            req = req.header(k, v);
        }
    }
    let body = json!({
        "functions": ["solo_work_lite", "chat_v3", "solo_agent", "builder_v3"],
        "agent_type": "",
        "current_config_info": {
            "config_name": "",
            "is_custom_model": false
        },
        "mode_type": 0,
        "access_type": 0,
        "show_custom_model": true
    });
    let resp = req
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Trae 模型目录请求失败：{e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!("Trae 模型目录接口返回 HTTP {status}"));
    }
    let val: Value =
        serde_json::from_str(&text).map_err(|e| format!("Trae 模型目录响应 JSON 解析失败：{e}"))?;
    let models = parse_batch_detail_param_models(&val);
    if models.is_empty() {
        return Err("Trae batch_get_detail_param 未返回任何模型".to_string());
    }
    Ok(models)
}

fn normalize_host(raw: Option<String>) -> Option<String> {
    let s = raw?.trim().trim_end_matches('/').to_string();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("http://") || s.starts_with("https://") {
        Some(s)
    } else {
        Some(format!("https://{s}"))
    }
}

fn value_as_non_empty_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    None
}

fn pick_json_field(v: &Value, pointers: &[&str]) -> Option<String> {
    for ptr in pointers {
        if let Some(found) = v.pointer(ptr).and_then(value_as_non_empty_string) {
            return Some(found);
        }
    }
    None
}

impl TraeCredentials {
    pub fn parse(raw: &str) -> Result<Self> {
        Self::parse_with_hints(raw, None, None, None, None)
    }

    pub fn parse_with_base_url(raw: &str, base_url: &str) -> Result<Self> {
        Self::parse_with_hints(raw, Some(base_url), None, None, None)
    }

    fn parse_with_hints(
        raw: &str,
        base_url_hint: Option<&str>,
        edition_hint: Option<&str>,
        device_id_hint: Option<&str>,
        machine_id_hint: Option<&str>,
    ) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid("Trae 凭证为空"));
        }

        // 1. 若本身是 tc 密文块，先离线解密再递归解析
        if looks_like_tc_blob(trimmed) {
            let decrypted = decrypt_tc_blob(trimmed)?;
            return Self::parse_with_hints(
                &decrypted,
                base_url_hint,
                edition_hint,
                device_id_hint,
                machine_id_hint,
            );
        }

        // 2. JSON 凭证（支持 TraeCredentials 与原始 iCubeAuthInfo://icube.cloudide JSON）
        if trimmed.starts_with('{') || trimmed.starts_with('"') {
            if let Ok(mut val) = serde_json::from_str::<Value>(trimmed) {
                if let Some(inner_str) = val.as_str() {
                    if looks_like_tc_blob(inner_str) {
                        let dec = decrypt_tc_blob(inner_str)?;
                        return Self::parse_with_hints(
                            &dec,
                            base_url_hint,
                            edition_hint,
                            device_id_hint,
                            machine_id_hint,
                        );
                    }
                    if let Ok(parsed_inner) = serde_json::from_str::<Value>(inner_str) {
                        val = parsed_inner;
                    }
                }
                if val.is_object() {
                    return Self::from_json_value(
                        &val,
                        base_url_hint,
                        edition_hint,
                        device_id_hint,
                        machine_id_hint,
                    );
                }
            }
        }

        // 3. `token----refresh----uid` 分段格式
        if trimmed.contains("----") {
            let parts: Vec<&str> = trimmed.split("----").map(str::trim).collect();
            let token = strip_auth_prefix(parts.first().copied().unwrap_or("")).to_string();
            if token.is_empty() {
                return Err(AppError::invalid("Trae 凭证中缺少 token"));
            }
            let refresh_token = parts
                .get(1)
                .copied()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let user_id = parts
                .get(2)
                .copied()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| extract_jwt_uid(&token));
            let host = normalize_host(
                parts
                    .get(3)
                    .copied()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
            let explicit_realm = parts.get(4).copied().filter(|s| !s.is_empty());
            let explicit_edition = parts.get(5).copied().filter(|s| !s.is_empty());

            return Ok(Self::finalize(
                token,
                refresh_token,
                user_id,
                host,
                explicit_realm,
                explicit_edition.or(edition_hint),
                device_id_hint.map(str::to_string),
                machine_id_hint.map(str::to_string),
                None,
                base_url_hint,
            ));
        }

        // 4. 裸 JWT
        let token = strip_auth_prefix(trimmed).to_string();
        if token.is_empty() {
            return Err(AppError::invalid("Trae 凭证中缺少有效 token"));
        }
        let user_id = extract_jwt_uid(&token);
        Ok(Self::finalize(
            token,
            None,
            user_id,
            None,
            None,
            edition_hint,
            device_id_hint.map(str::to_string),
            machine_id_hint.map(str::to_string),
            None,
            base_url_hint,
        ))
    }

    fn from_json_value(
        val: &Value,
        base_url_hint: Option<&str>,
        edition_hint: Option<&str>,
        device_id_hint: Option<&str>,
        machine_id_hint: Option<&str>,
    ) -> Result<Self> {
        let raw_token = pick_json_field(
            val,
            &[
                "/token",
                "/Token",
                "/accessToken",
                "/access_token",
                "/jwtToken",
                "/data/token",
                "/Result/Token",
            ],
        );
        let token = raw_token
            .as_deref()
            .map(strip_auth_prefix)
            .unwrap_or("")
            .to_string();

        let refresh_token = pick_json_field(
            val,
            &[
                "/refresh_token",
                "/refreshToken",
                "/RefreshToken",
                "/data/refreshToken",
                "/Result/RefreshToken",
            ],
        );
        if token.is_empty() && refresh_token.is_none() {
            return Err(AppError::invalid(
                "Trae JSON 凭证缺少 token 或 refresh_token 字段",
            ));
        }
        let user_id = pick_json_field(
            val,
            &[
                "/user_id",
                "/userId",
                "/UserID",
                "/uid",
                "/account/userId",
                "/account/user_id",
                "/account/uid",
            ],
        )
        .or_else(|| extract_jwt_uid(&token));
        let host = normalize_host(pick_json_field(
            val,
            &[
                "/host",
                "/Host",
                "/apiHost",
                "/accountHost",
                "/account/host",
            ],
        ));
        let email = pick_json_field(val, &["/email", "/account/email", "/account/username"]);
        let realm_field = pick_json_field(
            val,
            &[
                "/realm",
                "/region",
                "/userRegion",
                "/userRegion/region",
                "/userRegion/Region",
                "/storeRegion",
                "/aiRegion",
                "/account/storeRegion",
                "/account/region",
                "/account/scope",
            ],
        );
        let edition_field = pick_json_field(val, &["/edition", "/appEdition"]);
        let device_id = pick_json_field(val, &["/device_id", "/deviceId", "/deviceID"])
            .or_else(|| device_id_hint.map(str::to_string));
        let machine_id = pick_json_field(val, &["/machine_id", "/machineId", "/machineID"])
            .or_else(|| machine_id_hint.map(str::to_string));
        let client_surface =
            pick_json_field(val, &["/client_surface", "/clientSurface", "/surface"]);
        let oauth_client_id = pick_json_field(
            val,
            &[
                "/oauth_client_id",
                "/oauthClientId",
                "/client_id",
                "/clientId",
            ],
        );
        let platform_code = pick_json_field(val, &["/platform_code", "/platformCode"]);
        let pick_pem = |ptrs: &[&str]| -> Option<String> {
            for ptr in ptrs {
                if let Some(s) = val.pointer(ptr).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            None
        };
        let device_private_key_pem = pick_pem(&[
            "/device_private_key_pem",
            "/devicePrivateKeyPem",
            "/privateKeyPEM",
            "/deviceKey",
        ]);
        let device_public_key_pem = pick_pem(&[
            "/device_public_key_pem",
            "/devicePublicKeyPem",
            "/publicKeyPEM",
        ]);

        let mut creds = Self::finalize(
            token,
            refresh_token,
            user_id,
            host,
            realm_field.as_deref(),
            edition_field.as_deref().or(edition_hint),
            device_id,
            machine_id,
            email,
            base_url_hint,
        );
        creds.client_surface = client_surface;
        creds.oauth_client_id = oauth_client_id;
        creds.platform_code = platform_code;
        creds.device_private_key_pem = device_private_key_pem;
        creds.device_public_key_pem = device_public_key_pem;
        Ok(creds)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize(
        token: String,
        refresh_token: Option<String>,
        user_id: Option<String>,
        host: Option<String>,
        realm_hint: Option<&str>,
        edition_hint: Option<&str>,
        device_id: Option<String>,
        machine_id: Option<String>,
        email: Option<String>,
        base_url_hint: Option<&str>,
    ) -> Self {
        let realm = realm_hint
            .and_then(infer_realm_from_str)
            .or_else(|| edition_hint.and_then(infer_realm_from_str))
            .or_else(|| host.as_deref().and_then(infer_realm_from_str))
            .or_else(|| base_url_hint.and_then(infer_realm_from_str))
            .unwrap_or("cn")
            .to_string();

        let edition = match edition_hint.map(|s| s.trim().to_ascii_lowercase()) {
            Some(e) if matches!(e.as_str(), "cn" | "solo" | "sg" | "solo-sg") => e,
            _ => {
                if realm == "intl" {
                    "sg".to_string()
                } else {
                    "cn".to_string()
                }
            }
        };

        let seed = user_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(email.as_deref().filter(|s| !s.is_empty()))
            .or(refresh_token.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or(token.as_str());

        // 保留真实桌面端 15–19 位 ByteDance `device_id`（供 v3 DeviceProof 刷新 `DeviceInfo.DeviceID` 验签），
        // 聊天线头 `< 4e15` 规整仅在 `wire_chat_device_id()` 中按需计算，绝不篡改持久化凭证。
        let device_id = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| deterministic_device_id(seed));
        let machine_id = machine_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| deterministic_machine_id(seed));

        Self {
            token,
            refresh_token,
            user_id,
            host,
            realm,
            edition,
            device_id,
            machine_id,
            email,
            client_surface: None,
            oauth_client_id: None,
            platform_code: None,
            device_private_key_pem: None,
            device_public_key_pem: None,
        }
    }

    pub fn to_stored_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn is_cn(&self) -> bool {
        self.realm.eq_ignore_ascii_case("cn")
    }

    pub fn is_solo(&self) -> bool {
        if let Some(surface) = self
            .client_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return surface.to_ascii_lowercase().contains("solo");
        }
        self.edition.to_ascii_lowercase().contains("solo")
    }

    pub fn client_id(&self) -> &str {
        if let Some(cid) = self
            .oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return cid;
        }
        if self.is_solo() {
            CLIENT_ID_SOLO
        } else {
            CLIENT_ID_IDE
        }
    }

    pub fn effective_platform_code(&self) -> &str {
        if let Some(pc) = self
            .platform_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return pc;
        }
        if self.is_solo() {
            "SOLO_PC"
        } else {
            "IDE_PC"
        }
    }

    /// 专供聊天请求头 `X-Device-Id` 使用的安全设备号（严格规整至 `< 4_000_000_000_000_000`），
    /// 绝不修改持久化在凭证内的真实桌面端 `device_id`。
    pub fn wire_chat_device_id(&self) -> String {
        let seed = self
            .user_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.email.as_deref().filter(|s| !s.is_empty()))
            .or(self.refresh_token.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or(self.token.as_str());
        normalize_device_id(Some(self.device_id.clone()), seed)
    }

    pub fn ide_version(&self) -> &'static str {
        if self.is_solo() {
            IDE_VERSION_SOLO
        } else if self.is_cn() {
            IDE_VERSION_CN
        } else {
            IDE_VERSION_INTL
        }
    }

    pub fn default_base_url(&self) -> &'static str {
        if self.is_cn() {
            DEFAULT_CN_BASE_URL
        } else {
            DEFAULT_INTL_BASE_URL
        }
    }

    pub fn default_website(&self) -> &'static str {
        if self.is_cn() {
            WEBSITE_CN
        } else {
            WEBSITE_INTL
        }
    }

    pub fn seed_models(&self) -> &'static [&'static str] {
        if self.is_cn() {
            CN_SEED_MODELS
        } else {
            INTL_SEED_MODELS
        }
    }

    pub fn account_host(&self, fallback_base_url: Option<&str>) -> String {
        if let Some(h) = self.host.as_deref().filter(|s| !s.trim().is_empty()) {
            return h.trim().trim_end_matches('/').to_string();
        }
        if let Some(fb) = fallback_base_url.filter(|s| !s.trim().is_empty()) {
            return fb.trim().trim_end_matches('/').to_string();
        }
        self.default_base_url().to_string()
    }

    fn apply_pinned_machine_id(mut self, pin: Option<String>) -> Self {
        if self
            .device_private_key_pem
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && !self.device_id.trim().is_empty()
            && !self.machine_id.trim().is_empty()
        {
            return self;
        }
        if let Some(pin) = pin {
            self.device_id = deterministic_device_id(&pin);
            self.machine_id = pin;
        }
        self
    }

    /// 若该账号在网关运行时绑定了固定机器码，则覆盖 `machine_id`（`X-Machine-Id`）
    /// 并由其确定性派生稳定的 <= 16 位纯数字 `device_id`（`< 4_000_000_000_000_000`，避免触发 4011 风控）。
    ///
    /// 注意：若凭证已持有 OAuth / 桌面端绑定的 v3 ECDSA 设备私钥且 `device_id`/`machine_id` 非空，
    /// 则严禁覆盖，确保 v3 `DeviceProof` 刷新始终与已注册的 `(DeviceID, MachineID, DevicePublicKey)` 一致。
    pub fn with_pinned_machine_id(self, scope_key: &str) -> Self {
        let pin = crate::outbound::pinned_machine_id_for_scope(scope_key);
        self.apply_pinned_machine_id(pin)
    }
}

// ---------- 本机桌面端多版本探测与一键收割 ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeLocalAccountInfo {
    pub display_name: String,
    pub edition: String,
    pub realm: String,
    pub path: String,
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub encrypted: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeLocalProbe {
    pub present: bool,
    pub accounts: Vec<TraeLocalAccountInfo>,
    pub message: String,
}

struct DiscoveredLocalTrae {
    info: TraeLocalAccountInfo,
    creds: TraeCredentials,
}

fn app_support_root() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(appdata));
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            roots.push(PathBuf::from(xdg));
        }
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".config"));
        }
    }
    roots
}

fn extract_storage_device_info(
    obj: &serde_json::Map<String, Value>,
) -> (Option<String>, Option<String>, Option<String>) {
    for (k, v) in obj {
        if let Some(rest) = k.strip_prefix("iCubeAuthInfo://icube-dc:") {
            let trimmed = rest.trim();
            let device_id = if !trimmed.is_empty() {
                Some(trimmed.to_string())
            } else {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let decoded_obj: Option<Value> = match v {
                Value::Object(_) => Some(v.clone()),
                Value::String(s) => {
                    let t = s.trim();
                    let raw_json = if looks_like_tc_blob(t) {
                        decrypt_tc_blob(t).ok()
                    } else if t.starts_with('{') {
                        Some(t.to_string())
                    } else {
                        None
                    };
                    raw_json
                        .and_then(|j| serde_json::from_str::<Value>(&j).ok())
                        .filter(|val| val.is_object())
                }
                _ => None,
            };
            let priv_pem = decoded_obj
                .as_ref()
                .and_then(|d| pick_json_field(d, &["/privateKeyPEM", "/device_private_key_pem"]));
            let pub_pem = decoded_obj
                .as_ref()
                .and_then(|d| pick_json_field(d, &["/publicKeyPEM", "/device_public_key_pem"]));
            return (device_id, priv_pem, pub_pem);
        }
    }
    (None, None, None)
}

fn read_storage_json_account(
    path: &Path,
    display_name: &str,
    default_realm: &str,
    default_edition: &str,
) -> Option<DiscoveredLocalTrae> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;

    let auth_val = obj.get("iCubeAuthInfo://icube.cloudide")?;
    let machine_id = obj
        .get("telemetry.machineId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (device_id, dc_priv_pem, dc_pub_pem) = extract_storage_device_info(obj);

    let (auth_str, encrypted) = match auth_val {
        Value::String(s) => {
            let t = s.trim();
            if looks_like_tc_blob(t) {
                (decrypt_tc_blob(t).ok()?, true)
            } else {
                (t.to_string(), false)
            }
        }
        Value::Object(_) => (auth_val.to_string(), false),
        _ => return None,
    };

    let default_base = if default_realm == "cn" {
        DEFAULT_CN_BASE_URL
    } else {
        DEFAULT_INTL_BASE_URL
    };
    let mut creds = TraeCredentials::parse_with_hints(
        &auth_str,
        Some(default_base),
        Some(default_edition),
        device_id.as_deref(),
        machine_id,
    )
    .ok()?;
    if creds.device_private_key_pem.is_none() {
        creds.device_private_key_pem = dc_priv_pem;
    }
    if creds.device_public_key_pem.is_none() {
        creds.device_public_key_pem = dc_pub_pem;
    }
    if creds.client_surface.is_none() {
        creds.client_surface = Some(if creds.is_solo() {
            TraeClientSurface::Solo.as_str().to_string()
        } else {
            TraeClientSurface::Ide.as_str().to_string()
        });
    }
    let harvested_solo = creds.is_solo();
    if creds.oauth_client_id.is_none() {
        creds.oauth_client_id = Some(
            if harvested_solo {
                CLIENT_ID_SOLO
            } else {
                CLIENT_ID_IDE
            }
            .to_string(),
        );
    }
    if creds.platform_code.is_none() {
        creds.platform_code = Some(if harvested_solo { "SOLO_PC" } else { "IDE_PC" }.to_string());
    }

    let info = TraeLocalAccountInfo {
        display_name: display_name.to_string(),
        edition: creds.edition.clone(),
        realm: creds.realm.clone(),
        path: path.display().to_string(),
        user_id: creds.user_id.clone(),
        email: creds.email.clone(),
        encrypted,
    };
    Some(DiscoveredLocalTrae { info, creds })
}

fn read_fallback_jwt_account(
    path: &Path,
    display_name: &str,
    default_realm: &str,
    default_edition: &str,
) -> Option<DiscoveredLocalTrae> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let encrypted = looks_like_tc_blob(trimmed);
    let default_base = if default_realm == "cn" {
        DEFAULT_CN_BASE_URL
    } else {
        DEFAULT_INTL_BASE_URL
    };
    let mut creds = TraeCredentials::parse_with_hints(
        trimmed,
        Some(default_base),
        Some(default_edition),
        None,
        None,
    )
    .ok()?;
    let harvested_solo = creds.is_solo();
    if creds.oauth_client_id.is_none() {
        creds.oauth_client_id = Some(
            if harvested_solo {
                CLIENT_ID_SOLO
            } else {
                CLIENT_ID_IDE
            }
            .to_string(),
        );
    }
    if creds.platform_code.is_none() {
        creds.platform_code = Some(if harvested_solo { "SOLO_PC" } else { "IDE_PC" }.to_string());
    }

    let info = TraeLocalAccountInfo {
        display_name: display_name.to_string(),
        edition: creds.edition.clone(),
        realm: creds.realm.clone(),
        path: path.display().to_string(),
        user_id: creds.user_id.clone(),
        email: creds.email.clone(),
        encrypted,
    };
    Some(DiscoveredLocalTrae { info, creds })
}

fn discover_local_trae_accounts() -> Vec<DiscoveredLocalTrae> {
    const EDITIONS: &[(&str, &str, &str, &str)] = &[
        ("Trae CN", LOCAL_PROVIDER_NAME_CN, "cn", "cn"),
        ("trae-cn", LOCAL_PROVIDER_NAME_CN, "cn", "cn"),
        ("TRAE SOLO CN", "Trae SOLO CN", "cn", "solo"),
        ("trae-solo-cn", "Trae SOLO CN", "cn", "solo"),
        ("Trae", LOCAL_PROVIDER_NAME_INTL, "intl", "sg"),
        ("trae", LOCAL_PROVIDER_NAME_INTL, "intl", "sg"),
        ("TRAE SOLO", "Trae SOLO Global", "intl", "solo-sg"),
        ("trae-solo", "Trae SOLO Global", "intl", "solo-sg"),
    ];

    let mut found = Vec::new();
    let mut seen_keys = Vec::<String>::new();

    for root in app_support_root() {
        for &(dir_name, display_name, realm, edition) in EDITIONS {
            let storage = root
                .join(dir_name)
                .join("User")
                .join("globalStorage")
                .join("storage.json");
            if storage.is_file() {
                if let Some(item) =
                    read_storage_json_account(&storage, display_name, realm, edition)
                {
                    let dedup_key = format!("{}:{}", item.info.display_name, item.creds.edition);
                    if !seen_keys.contains(&dedup_key) {
                        seen_keys.push(dedup_key);
                        found.push(item);
                    }
                }
            }
        }
    }

    if let Some(home_dir) = user_home_dir() {
        let fallbacks = [
            (
                home_dir.join(".trae-cn").join("trae-jwt-token"),
                LOCAL_PROVIDER_NAME_CN,
                "cn",
                "cn",
            ),
            (
                home_dir.join(".trae").join("trae-jwt-token"),
                LOCAL_PROVIDER_NAME_INTL,
                "intl",
                "sg",
            ),
        ];
        for (path, display_name, realm, edition) in fallbacks {
            let dedup_key = format!("{display_name}:{edition}");
            if !seen_keys.contains(&dedup_key) && path.is_file() {
                if let Some(item) = read_fallback_jwt_account(&path, display_name, realm, edition) {
                    seen_keys.push(dedup_key);
                    found.push(item);
                }
            }
        }
    }

    found
}

/// 只读探测本机已登录的 Trae IDE（国内版 / 国际版 / SOLO）。
pub fn probe_local_trae() -> TraeLocalProbe {
    let discovered = discover_local_trae_accounts();
    if discovered.is_empty() {
        return TraeLocalProbe {
            present: false,
            accounts: Vec::new(),
            message: "未检测到本机 Trae IDE（CN / Global / SOLO）的登录态，请先打开 Trae 登录账号或手动粘贴凭证".into(),
        };
    }
    let accounts: Vec<TraeLocalAccountInfo> = discovered.into_iter().map(|d| d.info).collect();
    let names: Vec<&str> = accounts.iter().map(|a| a.display_name.as_str()).collect();
    let message = format!(
        "已检测到本机 {} 个 Trae 登录态（{}），支持一键离线解密同步接入",
        accounts.len(),
        names.join("、")
    );
    TraeLocalProbe {
        present: true,
        accounts,
        message,
    }
}

/// 提取 Trae 稳定账号身份（`user_id` / `uid` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    if let Ok(creds) = TraeCredentials::parse(secret_payload) {
        if let Some(uid) = creds
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(uid.to_string());
        }
        if let Some(em) = creds
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(em.to_string());
        }
        if let Some(claim) = jwt_claim_identity(&creds.token) {
            return Some(claim);
        }
    }
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in ["user_id", "userId", "uid", "email"] {
                if let Some(s) = v
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
        }
    }
    jwt_claim_identity(trimmed)
}

/// 导入本机全部检测到的 Trae 桌面端账号（CN / SOLO CN / Global / SOLO Global）。
pub fn import_all_local_trae(db: &Db, secrets: &dyn SecretStore) -> Result<Vec<KeyProvider>> {
    let discovered = discover_local_trae_accounts();
    if discovered.is_empty() {
        return Err(
            AppError::invalid("未在本机找到已登录的 Trae IDE（CN / Global / SOLO）凭证。")
                .with_hint("请先安装并登录 Trae 桌面端，或在添加账号弹窗粘贴 JWT / token----refresh----uid / storage.json 内容。"),
        );
    }

    let mut saved = Vec::with_capacity(discovered.len());
    for item in discovered {
        let name = item.info.display_name;
        let api_key = serde_json::to_string(&item.creds)?;
        let identity = extract_account_identity(&api_key);
        let suffix = item
            .creds
            .email
            .as_deref()
            .or(identity.as_deref())
            .and_then(short_identity_suffix);
        let provider = upsert_local_pool_provider_with_identity(
            db,
            secrets,
            &name,
            suffix.as_deref(),
            item.creds.default_website(),
            item.creds.default_base_url(),
            ApiFormat::Trae,
            api_key,
            item.creds.seed_models(),
            identity.as_deref(),
            extract_account_identity,
        )?;
        saved.push(provider);
    }
    Ok(saved)
}

/// 从本机 Trae 桌面端一键收割登录态凭据，并写入/更新 Trae 号池账号（返回首个导入账号）。
pub fn import_local_trae(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let all = import_all_local_trae(db, secrets)?;
    all.into_iter()
        .next()
        .ok_or_else(|| AppError::invalid("未导入到任何 Trae 账号"))
}

// ---------- 单飞令牌缓存与刷新 ----------

#[derive(Clone)]
struct CachedTraeToken {
    token: String,
    refresh_token: Option<String>,
    exp_unix: Option<i64>,
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedTraeToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedTraeToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_key_for(provider_id: Option<&str>, creds: &TraeCredentials) -> String {
    if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("trae:id:{pid}");
    }
    if let Some(uid) = creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("trae:uid:{}:{}:{uid}", creds.realm, creds.edition);
    }
    // 绝不以可轮换的 refresh_token 作为缓存键，防止 ExchangeToken 轮换后 401 驱逐失效。
    let basis = creds
        .email
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(creds.device_id.as_str());
    sha256_hex(
        format!(
            "trae:{}:{}:{}:{basis}",
            creds.realm, creds.edition, creds.machine_id
        )
        .as_bytes(),
    )
}

fn is_expiring_soon_within(exp_unix: Option<i64>, now: i64, margin_secs: i64) -> bool {
    exp_unix.is_some_and(|exp| now.saturating_add(margin_secs) >= exp)
}

fn needs_token_refresh(token: &str, now: i64, margin_secs: i64) -> bool {
    token.trim().is_empty() || is_expiring_soon_within(jwt_exp_unix(token), now, margin_secs)
}

#[allow(dead_code)]
fn is_expiring_soon(exp_unix: Option<i64>, now: i64) -> bool {
    is_expiring_soon_within(exp_unix, now, TOKEN_REFRESH_MARGIN_SECS)
}

/// 主动驱逐进程内某个 Trae 账号的刷新缓存（例如遇到 401 / 1001 时）。
pub fn evict_cached_token(provider_id: Option<&str>, creds: &TraeCredentials) {
    let key = cache_key_for(provider_id, creds);
    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&key);
}

/// 单飞令牌刷新：JWT 距过期不足 300 秒或强制刷新时，经账号隔离客户端调用
/// `POST {account_host}/cloudide/api/v3/trae/oauth/ExchangeToken` 换取新票，
/// 并在单飞锁内将轮换后的 `token` + `refresh_token` 原子写回 SQLite。
#[allow(clippy::too_many_arguments)]
pub async fn refresh_token_if_needed(
    client: &reqwest::Client,
    provider_name: &str,
    creds: TraeCredentials,
    fallback_base_url: Option<&str>,
    force_refresh: bool,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<TraeCredentials, UpstreamError> {
    let (updated, _) = refresh_token_inner(
        client,
        provider_name,
        creds,
        fallback_base_url,
        force_refresh,
        TOKEN_REFRESH_MARGIN_SECS,
        provider_id,
        secrets,
    )
    .await?;
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
async fn refresh_token_inner(
    client: &reqwest::Client,
    provider_name: &str,
    mut creds: TraeCredentials,
    fallback_base_url: Option<&str>,
    force_refresh: bool,
    margin_secs: i64,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<(TraeCredentials, bool), UpstreamError> {
    let key = cache_key_for(provider_id, &creds);
    let initial_token = creds.token.clone();
    let now = now_unix_secs();

    if !force_refresh {
        let cached = {
            let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        if let Some(hit) = cached {
            if !hit.token.trim().is_empty()
                && !is_expiring_soon_within(hit.exp_unix, now, margin_secs)
            {
                creds.token = hit.token;
                if let Some(rt) = hit.refresh_token {
                    creds.refresh_token = Some(rt);
                }
                return Ok((creds, false));
            }
            if !hit.token.trim().is_empty() {
                creds.token = hit.token;
            }
            if let Some(rt) = hit.refresh_token {
                creds.refresh_token = Some(rt);
            }
        }
        if !needs_token_refresh(&creds.token, now, margin_secs) {
            return Ok((creds, false));
        }
    }

    let has_store_lookup = provider_id.is_some_and(|s| !s.trim().is_empty()) && secrets.is_some();
    if creds
        .refresh_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
        && !has_store_lookup
    {
        if force_refresh {
            evict_cached_token(provider_id, &creds);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Trae「{provider_name}」缺少 refresh_token，无法刷新失效令牌"),
            ));
        }
        return Ok((creds, false));
    }

    let lock = async_lock_for("trae", &key);
    let _guard = lock.lock().await;

    let now2 = now_unix_secs();
    // 拿到锁后二次检查内存缓存，避免并发重复刷票（force_refresh 时仅采纳已轮换的新令牌）
    {
        let cached = {
            let map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        if let Some(hit) = cached {
            let cache_fresh = !hit.token.trim().is_empty()
                && !is_expiring_soon_within(hit.exp_unix, now2, margin_secs);
            let cache_rotated = force_refresh && cache_fresh && hit.token != initial_token;
            if (!force_refresh && cache_fresh) || cache_rotated {
                creds.token = hit.token;
                if let Some(rt) = hit.refresh_token {
                    creds.refresh_token = Some(rt);
                }
                return Ok((creds, false));
            }
            if let Some(rt) = hit.refresh_token {
                creds.refresh_token = Some(rt);
            }
        }
    }

    // 关键：拿锁后重读 SQLite 最新密文，避免重放已被并发协程或本地同步轮换的旧 refresh_token！
    let mut stored_creds: Option<TraeCredentials> = None;
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(Some(latest_sec)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            if let Ok(latest_raw) = TraeCredentials::parse_with_base_url(
                latest_sec.expose(),
                fallback_base_url.unwrap_or(""),
            ) {
                stored_creds = Some(latest_raw.clone());
                let latest = latest_raw.with_pinned_machine_id(&format!("trae:{pid}"));
                let latest_fresh = !latest.token.trim().is_empty()
                    && !needs_token_refresh(&latest.token, now2, margin_secs);
                let latest_rotated = force_refresh && latest_fresh && latest.token != initial_token;
                if (!force_refresh && latest_fresh) || latest_rotated {
                    let exp_unix = jwt_exp_unix(&latest.token);
                    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        key.clone(),
                        CachedTraeToken {
                            token: latest.token.clone(),
                            refresh_token: latest.refresh_token.clone(),
                            exp_unix,
                        },
                    );
                    return Ok((latest, false));
                }
                if latest
                    .refresh_token
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    creds.refresh_token = latest.refresh_token;
                }
                if !latest.token.trim().is_empty() {
                    creds.token = latest.token;
                }
                if latest.user_id.is_some() {
                    creds.user_id = latest.user_id;
                }
                if latest.host.is_some() {
                    creds.host = latest.host;
                }
                if latest
                    .client_surface
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    creds.client_surface = latest.client_surface;
                } else if !latest.edition.trim().is_empty() && creds.client_surface.is_none() {
                    creds.edition = latest.edition;
                }
                if latest.oauth_client_id.is_some() {
                    creds.oauth_client_id = latest.oauth_client_id;
                }
                if latest.platform_code.is_some() {
                    creds.platform_code = latest.platform_code;
                }
                if latest.device_private_key_pem.is_some() {
                    creds.device_private_key_pem = latest.device_private_key_pem;
                    if !latest.device_id.trim().is_empty() {
                        creds.device_id = latest.device_id;
                    }
                    if !latest.machine_id.trim().is_empty() {
                        creds.machine_id = latest.machine_id;
                    }
                }
                if latest.device_public_key_pem.is_some() {
                    creds.device_public_key_pem = latest.device_public_key_pem;
                }
            }
        }
    }

    let Some(refresh_tok) = creds
        .refresh_token
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
    else {
        if force_refresh && creds.token == initial_token {
            evict_cached_token(provider_id, &creds);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Trae「{provider_name}」令牌已失效且缺少 refresh_token，无法自动刷新"),
            ));
        }
        return Ok((creds, false));
    };

    fn is_loopback_host(url: &str) -> bool {
        let lower = url.trim().to_ascii_lowercase();
        lower.starts_with("http://127.0.0.1")
            || lower.starts_with("http://localhost")
            || lower.starts_with("http://[::1]")
    }

    fn is_chat_only_host(url: &str) -> bool {
        let lower = url.trim().to_ascii_lowercase();
        lower.contains("trae-api-cn.mchost.guru") || lower.contains("coresg-normal.trae.ai")
    }

    fn resolve_oauth_host(
        creds: &TraeCredentials,
        fallback_base_url: Option<&str>,
        desktop_v3: bool,
    ) -> String {
        if let Some(fb) = fallback_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if is_loopback_host(fb) {
                return fb.trim_end_matches('/').to_string();
            }
        }
        if let Some(h) = creds
            .host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !is_chat_only_host(h) {
                return h.trim_end_matches('/').to_string();
            }
        }
        if creds.is_cn() {
            if desktop_v3 {
                DEFAULT_CN_DESKTOP_OAUTH_HOST.to_string()
            } else {
                DEFAULT_CN_OAUTH_HOST.to_string()
            }
        } else {
            DEFAULT_INTL_OAUTH_HOST.to_string()
        }
    }

    let mut desktop_v3_result: Option<(String, Option<String>)> = None;
    if let Some(priv_pem) = creds
        .device_private_key_pem
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pub_pem = creds
            .device_public_key_pem
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| derive_public_key_pem(priv_pem).ok());
        let ts = now_unix_secs();
        let nonce = Uuid::new_v4().simple().to_string();
        if let (Some(pub_key), Ok(signature)) = (
            pub_pem,
            sign_device_proof(
                priv_pem,
                TRAE_DESKTOP_EXCHANGE_PATH,
                creds.client_id(),
                &refresh_tok,
                ts,
                &nonce,
            ),
        ) {
            let v3_host = resolve_oauth_host(&creds, fallback_base_url, true);
            let v3_url = format!("{v3_host}{TRAE_DESKTOP_EXCHANGE_PATH}");
            let (os_info, os_version) = os_info_for_device();
            let v3_body = json!({
                "ClientID": creds.client_id(),
                "ClientSecret": "",
                "RefreshToken": refresh_tok,
                "IDEVersion": creds.ide_version(),
                "DeviceInfo": {
                    "DeviceID": creds.device_id,
                    "MachineID": creds.machine_id,
                    "PlatformCode": creds.effective_platform_code(),
                    "DeviceType": "PC",
                    "ClientVersion": creds.ide_version(),
                    "DevicePublicKey": pub_key,
                    "OSInfo": os_info,
                    "OSVersion": os_version,
                },
                "DeviceProof": {
                    "Signature": signature,
                    "Timestamp": ts,
                    "Nonce": nonce,
                }
            });
            let v3_resp = client
                .post(&v3_url)
                .timeout(TOKEN_REFRESH_TIMEOUT)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .header("User-Agent", default_user_agent(&creds))
                .json(&v3_body)
                .send()
                .await
                .map_err(|e| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("Trae「{provider_name}」桌面端 v3 刷新令牌网络失败：{e}"),
                    )
                })?;
            let v3_status = v3_resp.status().as_u16();
            let v3_text = v3_resp.text().await.unwrap_or_default();
            if (200..300).contains(&v3_status) {
                if let Ok(v3_val) = serde_json::from_str::<Value>(&v3_text) {
                    if let Some(tok) = pick_json_field(
                        &v3_val,
                        &[
                            "/Result/Token",
                            "/Result/token",
                            "/Data/Token",
                            "/Data/token",
                            "/data/token",
                            "/Token",
                            "/token",
                        ],
                    ) {
                        let rt = pick_json_field(
                            &v3_val,
                            &[
                                "/Result/RefreshToken",
                                "/Result/refresh_token",
                                "/Data/RefreshToken",
                                "/Data/refresh_token",
                                "/data/refresh_token",
                                "/RefreshToken",
                                "/refresh_token",
                            ],
                        );
                        desktop_v3_result = Some((tok, rt));
                    } else if !matches!(v3_status, 400 | 401 | 403) {
                        // 2xx 业务错误（例如 10101）仍尝试回退旧接口以兼容 SOLO / 历史凭据
                    }
                }
            } else if !matches!(v3_status, 400 | 401 | 403) {
                // 仅在 400 / 401 / 403 时回退旧接口；5xx 等错误直接向上抛出
                if let Some(err) = classify_trae_error(provider_name, v3_status, &v3_text) {
                    return Err(err);
                }
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    v3_status,
                    format!(
                        "Trae「{provider_name}」桌面端 v3 刷新令牌失败（HTTP {v3_status}）：{v3_text}"
                    ),
                ));
            }
        }
    }

    let (tok, new_refresh) = if let Some((t, rt)) = desktop_v3_result {
        (t, rt.or_else(|| creds.refresh_token.clone()))
    } else {
        let oauth_host = resolve_oauth_host(&creds, fallback_base_url, false);
        let url = format!("{oauth_host}{TRAE_LEGACY_EXCHANGE_PATH}");
        let body = json!({
            "ClientID": creds.client_id(),
            "RefreshToken": refresh_tok,
            "ClientSecret": "-",
            "UserID": creds.user_id.clone().unwrap_or_default(),
        });

        let resp = client
            .post(&url)
            .timeout(TOKEN_REFRESH_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("X-App-Id", APP_ID)
            .header("X-Ide-Version", creds.ide_version())
            .header("X-Ide-Version-Code", IDE_VERSION_CODE)
            .header("X-Device-Id", &creds.device_id)
            .header("X-Machine-Id", &creds.machine_id)
            .header("User-Agent", default_user_agent(&creds))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Trae「{provider_name}」刷新令牌网络失败：{e}"),
                )
            })?;

        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            if let Some(err) = classify_trae_error(provider_name, status, &text) {
                return Err(err);
            }
            let kind = if matches!(status, 401 | 403) {
                UpstreamKind::Auth
            } else {
                UpstreamKind::Upstream
            };
            return Err(UpstreamError::new(
                kind,
                status,
                format!("Trae「{provider_name}」刷新令牌失败（HTTP {status}）：{text}"),
            ));
        }

        let v: Value = serde_json::from_str(&text).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Trae「{provider_name}」刷新响应不是 JSON：{e}"),
            )
        })?;

        let new_token = pick_json_field(
            &v,
            &[
                "/Result/Token",
                "/Result/token",
                "/Data/Token",
                "/Data/token",
                "/data/token",
                "/Token",
                "/token",
            ],
        );

        let Some(tok) = new_token else {
            if let Some(err) = classify_trae_error(provider_name, status, &text) {
                return Err(err);
            }
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Trae「{provider_name}」刷新令牌未返回新 Token，请重新同步登录态"),
            ));
        };

        let new_refresh = pick_json_field(
            &v,
            &[
                "/Result/RefreshToken",
                "/Result/refresh_token",
                "/Data/RefreshToken",
                "/Data/refresh_token",
                "/data/refresh_token",
                "/RefreshToken",
                "/refresh_token",
            ],
        )
        .or_else(|| creds.refresh_token.clone());
        (tok, new_refresh)
    };

    let exp_unix = jwt_exp_unix(&tok);
    creds.token = tok.clone();
    creds.refresh_token = new_refresh.clone();

    // 在单飞互斥锁内将轮换后的 token + refresh_token 原子写回 SQLite，防止重启丢失新凭证，
    // 同时完整保留原库中的设备身份与 OAuth 注册元数据（device_id/machine_id/oauth_client_id/platform_code/ECDSA 密钥对）。
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        let mut to_persist = creds.clone();
        if let Some(orig) = stored_creds {
            if !orig.device_id.trim().is_empty() {
                to_persist.device_id = orig.device_id;
            }
            if !orig.machine_id.trim().is_empty() {
                to_persist.machine_id = orig.machine_id;
            }
            if orig
                .client_surface
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                to_persist.client_surface = orig.client_surface;
            }
            if orig.oauth_client_id.is_some() {
                to_persist.oauth_client_id = orig.oauth_client_id;
            }
            if orig.platform_code.is_some() {
                to_persist.platform_code = orig.platform_code;
            }
            if orig.device_private_key_pem.is_some() {
                to_persist.device_private_key_pem = orig.device_private_key_pem;
            }
            if orig.device_public_key_pem.is_some() {
                to_persist.device_public_key_pem = orig.device_public_key_pem;
            }
        }
        if let Ok(json_str) = serde_json::to_string(&to_persist) {
            if let Err(err) = super::persist_provider_secret(sec, pid, &json_str) {
                tracing::warn!(
                    provider_id = pid,
                    %err,
                    "Trae 轮换令牌写回 SQLite 失败"
                );
            }
        }
    }

    {
        let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            key,
            CachedTraeToken {
                token: tok,
                refresh_token: new_refresh,
                exp_unix,
            },
        );
    }

    Ok((creds, true))
}

/// 统一保活入口：当 Trae JWT 距过期不足 `margin_secs` 且具备 `refresh_token` 时执行单飞刷新并写回 SQLite。
pub async fn keepalive_refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<bool> {
    let creds = TraeCredentials::parse_with_base_url(raw_key, base_url)?;
    if creds
        .refresh_token
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Ok(false);
    }
    let client = crate::outbound::http_client_for_account(&format!("trae:{provider_id}"));
    let (_, refreshed) = refresh_token_inner(
        &client,
        provider_id,
        creds,
        Some(base_url),
        false,
        margin_secs,
        Some(provider_id),
        Some(secrets),
    )
    .await
    .map_err(|e| AppError::upstream(e.message))?;
    Ok(refreshed)
}

fn trae_creds_identity(creds: &TraeCredentials) -> Option<String> {
    creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            creds
                .email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| jwt_claim_identity(&creds.token))
}

fn find_matching_local_trae<'a>(
    discovered: &'a [DiscoveredLocalTrae],
    provider: &KeyProvider,
    current: &TraeCredentials,
) -> Option<&'a DiscoveredLocalTrae> {
    let cur_id = trae_creds_identity(current);
    if let Some(ref cid) = cur_id {
        if let Some(hit) = discovered.iter().find(|d| {
            trae_creds_identity(&d.creds).is_some_and(|lid| lid.eq_ignore_ascii_case(cid))
        }) {
            return Some(hit);
        }
    }
    discovered.iter().find(|d| {
        if let (Some(ref cid), Some(lid)) = (&cur_id, trae_creds_identity(&d.creds)) {
            if !cid.eq_ignore_ascii_case(&lid) {
                return false;
            }
        }
        provider.name.starts_with(&d.info.display_name)
            && d.creds.edition.eq_ignore_ascii_case(&current.edition)
            && d.creds.realm.eq_ignore_ascii_case(&current.realm)
    })
}

fn try_resync_local_trae_from(
    discovered: &[DiscoveredLocalTrae],
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &TraeCredentials,
) -> bool {
    let Some(matched) = find_matching_local_trae(discovered, provider, current) else {
        return false;
    };
    if matched.creds.token == current.token && matched.creds.refresh_token == current.refresh_token
    {
        return false;
    }
    let Ok(json_str) = serde_json::to_string(&matched.creds) else {
        return false;
    };
    if secrets
        .get(&aetherhub_store::keys::key_provider_secret(&provider.id))
        .ok()
        .flatten()
        .is_some()
        && !provider_matches_local_identity(secrets, provider, &json_str, extract_account_identity)
    {
        return false;
    }
    if super::persist_provider_secret(secrets, &provider.id, &json_str).is_err() {
        return false;
    }
    evict_cached_token(Some(&provider.id), current);
    true
}

/// 统一保活入口（含本机 Trae 桌面端安全热同步回退，报错输出可读 `provider.name`）。
pub async fn keepalive_trae(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let raw_key = match secrets.get(&aetherhub_store::keys::key_provider_secret(&provider.id)) {
        Ok(Some(s)) => s.expose().to_string(),
        _ => {
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "Trae「{}」凭证为空",
                provider.name
            ))
        }
    };
    let scope = format!("trae:{}", provider.id);
    let creds = match TraeCredentials::parse_with_base_url(&raw_key, &provider.base_url) {
        Ok(c) => c.with_pinned_machine_id(&scope),
        Err(err) => {
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "Trae「{}」凭证解析失败：{err}",
                provider.name
            ))
        }
    };

    if creds
        .refresh_token
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        let client = crate::outbound::http_client_for_account(&scope);
        match refresh_token_inner(
            &client,
            &provider.name,
            creds.clone(),
            Some(&provider.base_url),
            false,
            margin_secs,
            Some(&provider.id),
            Some(secrets),
        )
        .await
        {
            Ok((_, true)) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok((_, false)) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local {
                    let discovered = discover_local_trae_accounts();
                    if try_resync_local_trae_from(&discovered, secrets, provider, &creds) {
                        return super::PoolKeepaliveOutcome::ResyncedLocal;
                    }
                }
                return super::PoolKeepaliveOutcome::Skipped(err.message);
            }
        }
    }

    if !needs_token_refresh(&creds.token, now_unix_secs(), margin_secs) {
        return super::PoolKeepaliveOutcome::NotDue;
    }

    if auto_resync_local {
        let discovered = discover_local_trae_accounts();
        if try_resync_local_trae_from(&discovered, secrets, provider, &creds) {
            return super::PoolKeepaliveOutcome::ResyncedLocal;
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "Trae「{}」令牌已临期/过期且缺少 refresh_token",
        provider.name
    ))
}

// ---------- 请求头构造 ----------

fn default_user_agent(creds: &TraeCredentials) -> String {
    if creds.is_solo() {
        return format!("Trae/{IDE_VERSION_SOLO}");
    }
    let ver = creds.ide_version();
    #[cfg(target_os = "windows")]
    {
        format!("Trae/{ver} (Windows NT 10.0; Win64; x64)")
    }
    #[cfg(target_os = "linux")]
    {
        format!("Trae/{ver} (X11; Linux x86_64)")
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        format!("Trae/{ver} (Macintosh; Intel Mac OS X 10_15_7)")
    }
}

fn device_platform_headers() -> (&'static str, &'static str, &'static str) {
    #[cfg(target_os = "windows")]
    {
        ("windows", "10.0.22631", "PC")
    }
    #[cfg(target_os = "linux")]
    {
        ("linux", "6.8.0", "PC")
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        ("macos", "15.7.4", "Apple")
    }
}

/// 组装发往 `POST {base_url}/api/agent/v3/llm_utils_chat` 的全套 Trae 协议头。
pub fn build_chat_headers(
    creds: &TraeCredentials,
    extra_headers: &[(String, String)],
) -> Vec<(String, String)> {
    let (device_type, os_version, device_brand) = device_platform_headers();
    let mut headers: Vec<(String, String)> = vec![
        (
            "Authorization".into(),
            format!("Cloud-IDE-JWT {}", creds.token),
        ),
        ("X-Cloudide-Token".into(), creds.token.clone()),
        ("X-Ide-Token".into(), creds.token.clone()),
        ("X-Uid".into(), creds.user_id.clone().unwrap_or_default()),
        ("X-App-Id".into(), APP_ID.into()),
        ("X-App-Version".into(), "default".into()),
        ("X-App-Version-Code".into(), IDE_VERSION_CODE.into()),
        ("X-Ide-Version".into(), creds.ide_version().into()),
        ("X-Ide-Version-Code".into(), IDE_VERSION_CODE.into()),
        ("X-Ide-Version-Type".into(), "stable".into()),
        ("X-Plugin-Channel".into(), "icube-ai".into()),
        ("X-Device-Id".into(), creds.wire_chat_device_id()),
        ("X-Machine-Id".into(), creds.machine_id.clone()),
        ("X-Request-Id".into(), Uuid::new_v4().to_string()),
        ("X-Device-Type".into(), device_type.into()),
        ("X-OS-Version".into(), os_version.into()),
        ("X-Device-Brand".into(), device_brand.into()),
        ("Request-Traffic-Type".into(), "prod".into()),
        ("User-Agent".into(), default_user_agent(creds)),
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "text/event-stream".into()),
    ];

    for (k, v) in extra_headers {
        if !headers.iter().any(|(hk, _)| hk.eq_ignore_ascii_case(k)) {
            headers.push((k.clone(), v.clone()));
        }
    }
    headers
}

/// 为 `key_providers.rs` 的连通探针 / 模型参数接口（`/api/ide/v1/get_detail_param`）构造请求头。
pub fn build_detail_param_headers(raw_key: &str, base_url: &str) -> Vec<(String, String)> {
    let creds = TraeCredentials::parse_with_base_url(raw_key, base_url).unwrap_or_else(|_| {
        TraeCredentials::finalize(
            strip_auth_prefix(raw_key).to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(base_url),
        )
    });
    let mut headers = build_chat_headers(&creds, &[]);
    if let Some((_, accept)) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("accept"))
    {
        *accept = "application/json".into();
    }
    headers
}

// ---------- 请求体编码 ----------

fn image_to_part(img: &crate::normalized::ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(remote) = img.as_remote_url() {
            return json!({
                "type": "file",
                "file": { "filename": "document.pdf", "file_url": remote },
            });
        }
        return json!({
            "type": "file",
            "file": {
                "filename": "document.pdf",
                "file_data": format!("data:application/pdf;base64,{}", img.data),
            },
        });
    }
    let url = match img.as_remote_url() {
        Some(remote) => remote.to_string(),
        None => format!("data:{};base64,{}", img.effective_image_mime(), img.data),
    };
    json!({
        "type": "image_url",
        "image_url": { "url": url },
    })
}

/// 将归一化 [`ChatRequest`] 编码为 Trae `POST /api/agent/v3/llm_utils_chat` JSON 请求体。
pub fn encode_chat_body(creds: &TraeCredentials, model: &str, request: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = Vec::with_capacity(request.messages.len());

    for msg in &request.messages {
        match msg.role {
            Role::System => {
                messages.push(json!({
                    "role": "system",
                    "content": [{ "type": "text", "text": msg.text }],
                }));
            }
            Role::User => {
                let mut parts: Vec<Value> = Vec::new();
                if !msg.text.is_empty() {
                    parts.push(json!({ "type": "text", "text": msg.text }));
                }
                for img in &msg.images {
                    parts.push(image_to_part(img));
                }
                if parts.is_empty() {
                    parts.push(json!({ "type": "text", "text": "" }));
                }
                messages.push(json!({
                    "role": "user",
                    "content": parts,
                }));
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                if !msg.text.is_empty() {
                    parts.push(json!({ "type": "text", "text": msg.text }));
                } else if msg.tool_calls.is_empty() {
                    parts.push(json!({ "type": "text", "text": "" }));
                }

                let mut obj = json!({
                    "role": "assistant",
                    "content": parts,
                });

                if !msg.tool_calls.is_empty() {
                    let calls: Vec<Value> = msg
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function_call": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                }
                            })
                        })
                        .collect();
                    obj["tool_calls"] = Value::Array(calls);
                }

                let reasoning_joined: String = msg
                    .reasoning
                    .iter()
                    .filter(|r| !r.text.is_empty())
                    .map(|r| r.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !reasoning_joined.is_empty() {
                    obj["reasoning_content"] = Value::String(reasoning_joined);
                }
                messages.push(obj);
            }
            Role::Tool => {
                if msg.tool_results.is_empty() {
                    messages.push(json!({
                        "role": "tool",
                        "content": [{ "type": "text", "text": msg.text }],
                    }));
                } else {
                    for tr in &msg.tool_results {
                        let mut parts = vec![json!({ "type": "text", "text": tr.text })];
                        for img in &tr.images {
                            parts.push(image_to_part(img));
                        }
                        let mut item = json!({
                            "role": "tool",
                            "tool_call_id": tr.tool_call_id,
                            "content": parts,
                        });
                        if !tr.tool_name.is_empty() {
                            item["name"] = Value::String(tr.tool_name.clone());
                        }
                        messages.push(item);
                    }
                }
            }
        }
    }

    let is_solo = creds.is_solo();
    let function_name = if is_solo { "solo_work_lite" } else { "chat_v3" };
    let bare = bare_model(model);
    let clean_model = bare
        .split_once("__")
        .map(|(head, _)| head)
        .filter(|s| !s.is_empty())
        .unwrap_or(bare);

    let mut body = json!({
        "function": function_name,
        "config_name": clean_model,
        "model": clean_model,
        "model_name": clean_model,
        "config_source": 1,
        "is_custom_model": false,
        "provider": "",
        "stream": true,
        "session_id": Uuid::new_v4().to_string(),
        "messages": messages,
    });

    // `ToolChoice::None` 时同时省略 `tool_choice` 与 `tools`
    if request.tool_choice != ToolChoice::None && !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                let schema = if t.grammar || t.parameters.is_null() {
                    json!({
                        "type": "object",
                        "properties": { "input": { "type": "string" } },
                        "required": ["input"],
                    })
                } else {
                    t.parameters.clone()
                };
                let params_str = match schema {
                    Value::String(s) => s,
                    other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".to_string()),
                };
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": params_str,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);

        let choice_str = match &request.tool_choice {
            ToolChoice::Auto => "auto",
            ToolChoice::Required => "required",
            ToolChoice::Tool(name) => name.as_str(),
            ToolChoice::None => unreachable!(),
        };
        body["tool_choice"] = Value::String(choice_str.to_string());
    }

    if let Some(max_tok) = request.sampling.max_output_tokens {
        body["max_tokens"] = json!(max_tok);
    }
    if let Some(temp) = request.sampling.temperature {
        body["temperature"] = json!(temp);
    }
    if let Some(top_p) = request.sampling.top_p {
        body["top_p"] = json!(top_p);
    }
    if !request.sampling.stop_sequences.is_empty() {
        body["stop"] = json!(request.sampling.stop_sequences);
    }
    if !request.is_thinking_disabled() {
        if let Some(effort) = request.requested_reasoning_effort() {
            if !effort.trim().is_empty() {
                body["reasoning_effort"] = Value::String(effort.to_string());
            }
        }
    }

    body
}

// ---------- 错误分类 ----------

/// 识别 Trae 上游错误（含 HTTP 非 2xx、HTTP 200 业务错误 JSON 及 SSE `event: error`）。
///
/// - `1001` / 401：Auth；
/// - `1005` / `4008` / 402：Quota；
/// - `4011` / `4015` / `4019` / 429：RateLimit / 风控限流（60s 软退避）；
/// - `4001` / `4023`：BadRequest。
pub fn classify_trae_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let now_ms = now_unix_ms();
    let trimmed = body.trim();
    let parsed: Option<Value> = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()
    } else {
        None
    };

    let code_num: Option<i64> = parsed
        .as_ref()
        .and_then(|v| {
            for ptr in [
                "/code",
                "/error_code",
                "/err_no",
                "/errno",
                "/status_code",
                "/error/code",
            ] {
                if let Some(val) = v.pointer(ptr) {
                    if let Some(n) = val.as_i64() {
                        return Some(n);
                    }
                    if let Some(n) = val.as_str().and_then(|s| s.trim().parse::<i64>().ok()) {
                        return Some(n);
                    }
                }
            }
            None
        })
        .or_else(|| {
            static PLAIN_CODE_RE: OnceLock<Regex> = OnceLock::new();
            let re = PLAIN_CODE_RE.get_or_init(|| {
                Regex::new(r"(?i)\bcode\s*[=:]\s*(\d+)").expect("valid trae code regex")
            });
            re.captures(trimmed)
                .and_then(|cap| cap.get(1))
                .and_then(|m| m.as_str().parse::<i64>().ok())
        });

    if code_num == Some(0) && status < 400 {
        return None;
    }

    let msg = parsed
        .as_ref()
        .and_then(|v| {
            pick_json_field(
                v,
                &[
                    "/message",
                    "/msg",
                    "/error_msg",
                    "/err_msg",
                    "/detail",
                    "/error/message",
                    "/error",
                ],
            )
        })
        .unwrap_or_else(|| {
            if trimmed.is_empty() {
                format!("HTTP {status}")
            } else {
                trimmed.chars().take(240).collect()
            }
        });

    let code_label = code_num.map(|c| c.to_string());

    let map_code = |code: i64| -> Option<(UpstreamKind, u16, bool)> {
        match code {
            1001 => Some((UpstreamKind::Auth, 401, false)),
            1005 | 4008 => Some((UpstreamKind::Quota, 402, false)),
            3004 | 4011 | 4015 | 4017 | 4019 => Some((UpstreamKind::RateLimit, 429, true)),
            4001 | 4023 => Some((UpstreamKind::BadRequest, 400, false)),
            _ => None,
        }
    };

    if let Some(code) = code_num {
        if let Some((kind, http_status, with_backoff)) = map_code(code) {
            let mut err = UpstreamError::new(
                kind,
                http_status,
                format!("Trae「{name}」上游错误（code={code}：{msg}）"),
            )
            .with_cursor_code(code.to_string());
            if with_backoff {
                err = err.with_reset_at_ms(now_ms + RATE_LIMIT_BACKOFF_SECS * 1000);
            }
            return Some(err);
        }
        if crate::error::is_context_overflow(&msg) {
            return Some(
                UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("Trae「{name}」上下文超长（code={code}：{msg}）"),
                )
                .with_cursor_code(code.to_string()),
            );
        }
        let eff_status = if status >= 400 { status } else { 502 };
        let kind = match eff_status {
            401 => UpstreamKind::Auth,
            402 => UpstreamKind::Quota,
            403 => UpstreamKind::Forbidden,
            404 => UpstreamKind::ModelUnsupported,
            429 => UpstreamKind::RateLimit,
            400 => UpstreamKind::BadRequest,
            _ => UpstreamKind::Upstream,
        };
        let mut err = UpstreamError::new(
            kind,
            eff_status,
            format!("Trae「{name}」业务错误（code={code}：{msg}）"),
        )
        .with_cursor_code(code.to_string());
        if kind == UpstreamKind::RateLimit {
            err = err.with_reset_at_ms(now_ms + RATE_LIMIT_BACKOFF_SECS * 1000);
        }
        return Some(err);
    }

    if status >= 400 {
        let lower = msg.to_ascii_lowercase();
        let (kind, eff_status) = if status == 401
            || lower.contains("unauthorized")
            || lower.contains("token expired")
            || lower.contains("invalid token")
        {
            (UpstreamKind::Auth, 401)
        } else if status == 402 || lower.contains("quota") || lower.contains("insufficient") {
            (UpstreamKind::Quota, 402)
        } else if status == 429 || lower.contains("rate limit") || lower.contains("too many") {
            (UpstreamKind::RateLimit, 429)
        } else if status == 400 || crate::error::is_context_overflow(&msg) {
            (UpstreamKind::BadRequest, 400)
        } else if status == 403 {
            (UpstreamKind::Forbidden, 403)
        } else if status == 404 {
            (UpstreamKind::ModelUnsupported, 404)
        } else {
            (UpstreamKind::Upstream, status)
        };
        let mut err = UpstreamError::new(
            kind,
            eff_status,
            format!("Trae「{name}」请求失败（HTTP {status}：{msg}）"),
        );
        if let Some(cl) = code_label {
            err = err.with_cursor_code(cl);
        }
        if kind == UpstreamKind::RateLimit {
            err = err.with_reset_at_ms(now_ms + RATE_LIMIT_BACKOFF_SECS * 1000);
        }
        return Some(err);
    }

    None
}

// ---------- SSE 状态累加器与解析 ----------

#[derive(Default)]
struct ToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

struct TraeStreamAcc {
    started: Instant,
    ttft_ms: Option<u64>,
    text: String,
    thinking: String,
    tool_calls: BTreeMap<usize, ToolCallAcc>,
    finish_reason: FinishReason,
    usage: Usage,
    usage_measured: bool,
    routed_model: Option<String>,
    error: Option<UpstreamError>,
    events: usize,
}

impl TraeStreamAcc {
    fn new(started: Instant) -> Self {
        Self {
            started,
            ttft_ms: None,
            text: String::new(),
            thinking: String::new(),
            tool_calls: BTreeMap::new(),
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
            usage_measured: false,
            routed_model: None,
            error: None,
            events: 0,
        }
    }

    fn emitted(&self) -> bool {
        !self.text.is_empty() || !self.thinking.is_empty() || !self.tool_calls.is_empty()
    }

    fn note_first_token(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(self.started.elapsed().as_millis() as u64);
        }
    }

    fn apply_usage(&mut self, v: &Value) {
        let u = v.get("token_usage").or_else(|| v.get("usage")).unwrap_or(v);
        let input = u
            .get("prompt_tokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(Value::as_u64);
        let output = u
            .get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(Value::as_u64);
        let cache_read = u
            .get("cache_read_tokens")
            .or_else(|| u.get("cached_tokens"))
            .or_else(|| u.get("cache_read_input_tokens"))
            .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens"))
            .and_then(Value::as_u64);
        let cache_write = u
            .get("cache_write_tokens")
            .or_else(|| u.get("cache_creation_input_tokens"))
            .and_then(Value::as_u64);
        let reasoning = u
            .get("reasoning_tokens")
            .or_else(|| u.pointer("/completion_tokens_details/reasoning_tokens"))
            .and_then(Value::as_u64);

        if input.is_some() || output.is_some() || cache_read.is_some() {
            if let Some(n) = input {
                self.usage.input_tokens = n as u32;
            }
            if let Some(n) = output {
                self.usage.output_tokens = n as u32;
            }
            if let Some(n) = cache_read {
                self.usage.cache_read_tokens = n as u32;
            }
            if let Some(n) = cache_write {
                self.usage.cache_write_tokens = n as u32;
            }
            if let Some(n) = reasoning {
                self.usage.reasoning_tokens = n as u32;
            }
            self.usage.input_basis = InputBasis::IncludesCache;
            self.usage_measured = true;
        }
    }

    fn apply_tool_call_item(&mut self, fallback_idx: usize, item: &Value) {
        let idx = item
            .get("index")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(fallback_idx);
        let entry = self.tool_calls.entry(idx).or_default();

        if let Some(id) = item
            .get("id")
            .or_else(|| item.get("tool_call_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.id = id.to_string();
        }

        let func = item
            .get("function_call")
            .or_else(|| item.get("function"))
            .unwrap_or(item);

        if let Some(name) = func
            .get("name")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.name = name.to_string();
        }

        // 优先处理非空增量字段 `partial_arguments`；为空串 `""` 时必须继续回落到 `arguments`，避免丢弃完整参数！
        if let Some(partial) = func
            .get("partial_arguments")
            .or_else(|| item.get("partial_arguments"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            entry.arguments.push_str(partial);
            self.note_first_token();
            return;
        }

        // 兼容累计态与增量态的 `arguments`
        if let Some(args_val) = func.get("arguments").or_else(|| item.get("arguments")) {
            let chunk = match args_val {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            if !chunk.is_empty() {
                if entry.arguments.is_empty() || chunk.starts_with(&entry.arguments) {
                    entry.arguments = chunk;
                } else {
                    entry.arguments.push_str(&chunk);
                }
                self.note_first_token();
            }
        }
    }

    fn apply_event(
        &mut self,
        provider_name: &str,
        event: &str,
        data: &str,
        on_delta: &mut dyn FnMut(Delta),
    ) {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        if event.trim().eq_ignore_ascii_case("error") {
            self.events += 1;
            let err = classify_trae_error(provider_name, 502, trimmed).unwrap_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Trae「{provider_name}」流式错误：{trimmed}"),
                )
            });
            self.error = Some(err);
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        self.events += 1;

        if self.routed_model.is_none() {
            if let Some(m) = v
                .get("model")
                .or_else(|| v.get("model_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.routed_model = Some(m.to_string());
            }
        }

        match event.trim().to_ascii_lowercase().as_str() {
            "token_usage" | "usage" => {
                self.apply_usage(&v);
            }
            "done" | "finish" | "end" => {
                self.apply_usage(&v);
                if let Some(reason) = v
                    .get("finish_reason")
                    .or_else(|| v.get("stop_reason"))
                    .or_else(|| v.get("reason"))
                    .and_then(Value::as_str)
                {
                    self.finish_reason = parse_finish_reason(reason);
                }
            }
            // `output` / `message` / `text` / 匿名事件
            _ => {
                if let Some(reasoning) = v
                    .get("reasoning_content")
                    .or_else(|| v.get("reasoning"))
                    .or_else(|| v.get("thinking"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.note_first_token();
                    self.thinking.push_str(reasoning);
                    on_delta(Delta::Thinking(reasoning.to_string()));
                }

                if let Some(text) = v
                    .get("response")
                    .or_else(|| v.get("content"))
                    .or_else(|| v.get("delta"))
                    .or_else(|| v.get("text"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.note_first_token();
                    self.text.push_str(text);
                    on_delta(Delta::Text(text.to_string()));
                }

                if let Some(calls) = v.get("tool_calls").and_then(Value::as_array) {
                    for (i, item) in calls.iter().enumerate() {
                        self.apply_tool_call_item(i, item);
                    }
                } else if let Some(call) = v.get("tool_call").filter(|c| c.is_object()) {
                    self.apply_tool_call_item(0, call);
                }

                if v.get("usage").is_some() || v.get("token_usage").is_some() {
                    self.apply_usage(&v);
                }
                if let Some(reason) = v.get("finish_reason").and_then(Value::as_str) {
                    self.finish_reason = parse_finish_reason(reason);
                }
                // 部分网关把错误 JSON 塞进无名 data 帧里
                if !self.emitted() && (v.get("code").is_some() || v.get("error_code").is_some()) {
                    if let Some(err) = classify_trae_error(provider_name, 200, trimmed) {
                        self.error = Some(err);
                    }
                }
            }
        }
    }

    fn into_completion(self, request: &ChatRequest) -> Completion {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .filter(|tc| !tc.name.is_empty())
            .map(|tc| ToolCall {
                id: if tc.id.is_empty() {
                    format!("call_{}", &Uuid::new_v4().simple().to_string()[..12])
                } else {
                    tc.id
                },
                name: tc.name,
                arguments: if tc.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    tc.arguments
                },
            })
            .collect();

        let finish_reason = if !tool_calls.is_empty() && self.finish_reason == FinishReason::Stop {
            FinishReason::ToolCalls
        } else {
            self.finish_reason
        };

        let mut usage = self.usage;
        if !self.usage_measured {
            let input_est: u32 = request
                .messages
                .iter()
                .map(|m| {
                    estimate_tokens(&m.text)
                        + m.tool_results
                            .iter()
                            .map(|tr| estimate_tokens(&tr.text))
                            .sum::<u32>()
                })
                .sum();
            let output_est = estimate_tokens(&self.text)
                + estimate_tokens(&self.thinking)
                + tool_calls
                    .iter()
                    .map(|tc| estimate_tokens(&tc.name) + estimate_tokens(&tc.arguments))
                    .sum::<u32>();
            usage.input_tokens = input_est;
            usage.output_tokens = output_est;
        }

        Completion {
            text: self.text,
            thinking: self.thinking,
            tool_calls,
            finish_reason,
            usage,
            usage_measured: self.usage_measured,
            routed_model: self.routed_model,
            ttft_ms: self.ttft_ms,
            turn_ms: self.started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        }
    }
}

fn parse_finish_reason(raw: &str) -> FinishReason {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tool_calls" | "tool_use" | "function_call" => FinishReason::ToolCalls,
        "length" | "max_tokens" => FinishReason::Length,
        "content_filter" | "safety" => FinishReason::ContentFilter,
        "error" | "failed" => FinishReason::Error,
        _ => FinishReason::Stop,
    }
}

// ---------- 原生流式推理执行入口 ----------

fn is_burst_rate_limit_error(err: &UpstreamError) -> bool {
    err.kind == UpstreamKind::RateLimit
        && matches!(err.cursor_code.as_deref(), Some("4011" | "4017" | "3004"))
}

fn burst_retry_backoff(attempt: usize) -> Duration {
    #[cfg(test)]
    {
        let _ = attempt;
        Duration::from_millis(5)
    }
    #[cfg(not(test))]
    {
        match attempt {
            0 => Duration::from_millis(1500),
            _ => Duration::from_millis(3000),
        }
    }
}

/// 执行一次完整的 Trae `llm_utils_chat` 原生流式推理请求。
///
/// - 严格使用 `crate::outbound::http_client_for_account(scope_key)` 做账号级出站代理隔离；
/// - 发送前自动检查 JWT 过期时间并单飞刷新，遇到 401 / 1001 且具备 `refresh_token` 时自动强制刷新重试一次；
/// - 尚未吐字前遇到瞬时突发限流码 `4011` / `4017` / `3004` 时，在同账号上短暂退避重试最多 2 次（1.5s、3.0s）再交由号池故障转移。
pub async fn execute(
    target: &super::wire::Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> std::result::Result<Completion, UpstreamError> {
    const MAX_BURST_RETRIES: usize = 2;

    let started = Instant::now();
    let scope_key = target.scope_key.as_deref().unwrap_or(target.name.as_str());
    let client = crate::outbound::http_client_for_account(scope_key);

    let initial_creds = TraeCredentials::parse_with_base_url(&target.api_key, &target.base_url)
        .map(|c| c.with_pinned_machine_id(scope_key))
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Trae「{}」凭证格式无效：{e}", target.name),
            )
        })?;

    let mut creds = refresh_token_if_needed(
        &client,
        &target.name,
        initial_creds,
        Some(&target.base_url),
        false,
        target.provider_id.as_deref(),
        target.secrets.as_deref(),
    )
    .await?;

    let url = key_providers::endpoint(&target.base_url, ApiFormat::Trae, Endpoint::Chat);
    let body = encode_chat_body(&creds, &target.upstream_model, request);

    let mut retried_auth = false;
    let mut burst_retries: usize = 0;
    loop {
        let headers = build_chat_headers(&creds, &target.extra_headers);
        let mut req_builder = client.post(&url).json(&body);
        for (k, v) in &headers {
            req_builder = req_builder.header(k.as_str(), v.as_str());
        }

        let mut resp = tokio::time::timeout(CHAT_SEND_TIMEOUT, req_builder.send())
            .await
            .map_err(|_| {
                UpstreamError::new(
                    UpstreamKind::Timeout,
                    504,
                    format!(
                        "Trae「{}」建连/等待响应头超时（>{}s）",
                        target.name,
                        CHAT_SEND_TIMEOUT.as_secs()
                    ),
                )
            })?
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                };
                let status = if e.is_timeout() { 504 } else { 502 };
                UpstreamError::new(
                    kind,
                    status,
                    format!("Trae「{}」网络请求失败：{e}", target.name),
                )
            })?;

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let err_text = resp.text().await.unwrap_or_default();
            let err = classify_trae_error(&target.name, status, &err_text).unwrap_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    status,
                    format!("Trae「{}」返回 HTTP {status}：{err_text}", target.name),
                )
            });
            if err.kind == UpstreamKind::Auth
                && !retried_auth
                && (creds
                    .refresh_token
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                    || (target
                        .provider_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        && target.secrets.is_some()))
            {
                retried_auth = true;
                creds = refresh_token_if_needed(
                    &client,
                    &target.name,
                    creds,
                    Some(&target.base_url),
                    true,
                    target.provider_id.as_deref(),
                    target.secrets.as_deref(),
                )
                .await?;
                continue;
            }
            if is_burst_rate_limit_error(&err) && burst_retries < MAX_BURST_RETRIES {
                let delay = burst_retry_backoff(burst_retries);
                burst_retries += 1;
                tracing::info!(
                    provider = %target.name,
                    code = ?err.cursor_code,
                    attempt = burst_retries,
                    delay_ms = delay.as_millis() as u64,
                    "Trae 上游返回瞬时突发限流码，同账号短暂退避重试"
                );
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(err);
        }

        let mut acc = TraeStreamAcc::new(started);
        let mut decoder = SseDecoder::default();
        let mut is_sse: Option<bool> = None;
        let mut whole_json = Vec::new();
        let mut head = Vec::new();

        loop {
            let next_chunk = tokio::time::timeout(STREAM_IDLE_TIMEOUT, resp.chunk())
                .await
                .map_err(|_| {
                    UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!(
                            "Trae「{}」流式响应空闲超时（>{}s）",
                            target.name,
                            STREAM_IDLE_TIMEOUT.as_secs()
                        ),
                    )
                })?
                .map_err(|e| {
                    let kind = if e.is_timeout() {
                        UpstreamKind::Timeout
                    } else {
                        UpstreamKind::Upstream
                    };
                    let status = if e.is_timeout() { 504 } else { 502 };
                    UpstreamError::new(
                        kind,
                        status,
                        format!("Trae「{}」读取流式响应失败：{e}", target.name),
                    )
                })?;
            let Some(chunk) = next_chunk else {
                break;
            };
            if head.len() < 512 {
                let take = chunk.len().min(512 - head.len());
                head.extend_from_slice(&chunk[..take]);
            }
            if is_sse.is_none() {
                if let Some(&first) = chunk.iter().find(|b| !b.is_ascii_whitespace()) {
                    is_sse = Some(first != b'{');
                }
            }
            if is_sse == Some(true) {
                for ev in decoder.push(&chunk) {
                    acc.apply_event(&target.name, &ev.event, &ev.data, &mut *on_delta);
                }
            } else {
                whole_json.extend_from_slice(&chunk);
            }
        }

        if is_sse == Some(true) {
            for ev in decoder.finish() {
                acc.apply_event(&target.name, &ev.event, &ev.data, &mut *on_delta);
            }
        } else if !whole_json.is_empty() {
            let text = String::from_utf8_lossy(&whole_json);
            apply_non_sse_json_body(&target.name, &text, &mut acc, &mut *on_delta);
        }

        if let Some(err) = acc.error.take() {
            if !acc.emitted() {
                if err.kind == UpstreamKind::Auth
                    && !retried_auth
                    && (creds
                        .refresh_token
                        .as_deref()
                        .is_some_and(|s| !s.is_empty())
                        || (target
                            .provider_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                            && target.secrets.is_some()))
                {
                    retried_auth = true;
                    creds = refresh_token_if_needed(
                        &client,
                        &target.name,
                        creds,
                        Some(&target.base_url),
                        true,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                    )
                    .await?;
                    continue;
                }
                if is_burst_rate_limit_error(&err) && burst_retries < MAX_BURST_RETRIES {
                    let delay = burst_retry_backoff(burst_retries);
                    burst_retries += 1;
                    tracing::info!(
                        provider = %target.name,
                        code = ?err.cursor_code,
                        attempt = burst_retries,
                        delay_ms = delay.as_millis() as u64,
                        "Trae 流式首包返回瞬时突发限流码，同账号短暂退避重试"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(err);
            }
            acc.finish_reason = FinishReason::Error;
        }

        if acc.events == 0 {
            let preview = String::from_utf8_lossy(&head);
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!(
                    "Trae「{}」返回了 200 但不包含有效 SSE 事件：{preview}",
                    target.name
                ),
            ));
        }

        return Ok(acc.into_completion(request));
    }
}

fn apply_non_sse_json_body(
    provider_name: &str,
    text: &str,
    acc: &mut TraeStreamAcc,
    on_delta: &mut dyn FnMut(Delta),
) {
    if let Some(err) = classify_trae_error(provider_name, 200, text) {
        acc.error = Some(err);
        return;
    }
    acc.apply_event(provider_name, "output", text, on_delta);
    // 严防未识别的非 SSE 200 错误 JSON 被静默当成空成功回复（Ok(Completion { text: "" })）！
    if acc.error.is_none() && !acc.emitted() {
        let preview: String = text.trim().chars().take(240).collect();
        acc.error = Some(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Trae「{provider_name}」返回了未识别的非 SSE JSON 响应且无有效输出：{preview}"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::{ImageInput, Message, ToolDef, ToolResult};
    use boring2::symm::encrypt as aes_encrypt;

    fn encrypt_tc_blob_for_test(magic: [u8; 6], plaintext: &str) -> String {
        let salt = if magic == TC_MAGIC_AES {
            xor_salt(&SALT_A, &SALT_B)
        } else {
            xor_salt(&SALT_C, &SALT_D)
        };
        let random: [u8; 32] = [0x42; 32];
        let h1 = Sha512::digest(random);
        let mut hasher = Sha512::new();
        hasher.update(h1);
        hasher.update(salt);
        let h2 = hasher.finalize();
        let key = &h2[0..16];
        let iv = &h2[16..32];

        let mut plain_buf = Vec::with_capacity(64 + plaintext.len());
        plain_buf.extend_from_slice(&Sha512::digest(plaintext.as_bytes()));
        plain_buf.extend_from_slice(plaintext.as_bytes());

        let ct = aes_encrypt(Cipher::aes_128_cbc(), key, Some(iv), &plain_buf).unwrap();

        let mut blob = Vec::with_capacity(6 + 32 + ct.len());
        blob.extend_from_slice(&magic);
        blob.extend_from_slice(&random);
        blob.extend_from_slice(&ct);
        STANDARD.encode(blob)
    }

    #[test]
    fn tc_blob_roundtrip_both_headers_and_rejects_tampered_sha512() {
        let sample = r#"{"token":"eyJ.test.sig","refreshToken":"rt_123","userId":"u_999"}"#;

        let enc_aes = encrypt_tc_blob_for_test(TC_MAGIC_AES, sample);
        assert_eq!(decrypt_tc_blob(&enc_aes).unwrap(), sample);

        let enc_priv = encrypt_tc_blob_for_test(TC_MAGIC_AES_PRIVATE, sample);
        assert_eq!(decrypt_tc_blob(&enc_priv).unwrap(), sample);

        // 篡改密文中的随机盐会导致明文与前 64 字节 SHA-512 校验不匹配或解密失败
        let mut raw = STANDARD.decode(&enc_aes).unwrap();
        // 构造一个合法 AES 加密但 SHA-512 校验和被故意写坏的密文块
        let salt = xor_salt(&SALT_A, &SALT_B);
        let random: [u8; 32] = [0x11; 32];
        let h1 = Sha512::digest(random);
        let mut hasher = Sha512::new();
        hasher.update(h1);
        hasher.update(salt);
        let h2 = hasher.finalize();
        let mut bad_plain = vec![0xAA; 64];
        bad_plain.extend_from_slice(b"{\"token\":\"tampered\"}");
        let bad_ct = aes_encrypt(
            Cipher::aes_128_cbc(),
            &h2[0..16],
            Some(&h2[16..32]),
            &bad_plain,
        )
        .unwrap();
        raw.clear();
        raw.extend_from_slice(&TC_MAGIC_AES);
        raw.extend_from_slice(&random);
        raw.extend_from_slice(&bad_ct);
        let bad_b64 = STANDARD.encode(raw);
        let err = decrypt_tc_blob(&bad_b64).unwrap_err();
        assert!(err.message.contains("SHA-512"));
    }

    #[test]
    fn parses_credentials_and_derives_deterministic_device_and_machine_ids() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"user_id":"uid_7788","exp":4102444800}"#);
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig");

        let c1 = TraeCredentials::parse(&format!("{jwt}----rt_abc----uid_7788")).unwrap();
        let c2 = TraeCredentials::parse(&format!("{jwt}----rt_abc----uid_7788")).unwrap();
        assert_eq!(c1.user_id.as_deref(), Some("uid_7788"));
        assert_eq!(c1.refresh_token.as_deref(), Some("rt_abc"));
        assert_eq!(c1.device_id, c2.device_id);
        assert_eq!(c1.machine_id, c2.machine_id);
        assert_eq!(c1.machine_id.len(), 64);

        // 也支持直接传入 tc 加密块
        let raw_json = serde_json::json!({
            "token": jwt,
            "refreshToken": "rt_999",
            "host": "https://coresg-normal.trae.ai",
            "storeRegion": "SG",
        })
        .to_string();
        let tc = encrypt_tc_blob_for_test(TC_MAGIC_AES_PRIVATE, &raw_json);
        let parsed = TraeCredentials::parse(&tc).unwrap();
        assert_eq!(parsed.realm, "intl");
        assert_eq!(parsed.edition, "sg");
        assert_eq!(parsed.user_id.as_deref(), Some("uid_7788"));
    }

    #[test]
    fn encode_chat_body_formats_parts_stringified_tools_and_function_call() {
        let creds_ide =
            TraeCredentials::parse(r#"{"token":"tok","user_id":"u1","realm":"cn","edition":"cn"}"#)
                .unwrap();
        let mut user_msg = Message::text(Role::User, "看图回答");
        user_msg.images.push(ImageInput {
            data: "aGVsbG8=".into(),
            mime_type: "image/png".into(),
        });
        let mut asst_msg = Message::text(Role::Assistant, "");
        asst_msg.tool_calls.push(ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"README.md"}"#.into(),
        });
        let mut tool_msg = Message::text(Role::Tool, "");
        tool_msg.tool_results.push(ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "read_file".into(),
            text: "file body".into(),
            is_error: false,
            images: Vec::new(),
        });

        let req = ChatRequest {
            model: "glm-5.3".into(),
            messages: vec![
                Message::text(Role::System, "你是助手"),
                user_msg,
                asst_msg,
                tool_msg,
            ],
            tools: vec![ToolDef {
                name: "read_file".into(),
                description: "读取文件".into(),
                parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
                grammar: false,
                namespace: None,
            }],
            tool_choice: ToolChoice::Tool("read_file".into()),
            ..Default::default()
        };

        let body = encode_chat_body(&creds_ide, "glm-5.3__dev", &req);
        assert_eq!(body["function"], "chat_v3");
        assert_eq!(body["config_name"], "glm-5.3");
        assert_eq!(body["model"], "glm-5.3");
        assert_eq!(body["model_name"], "glm-5.3");
        assert_eq!(body["config_source"], 1);
        assert_eq!(body["is_custom_model"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"], "read_file");

        // messages[].content 必须为 parts 数组
        assert!(body["messages"][0]["content"].is_array());
        assert_eq!(body["messages"][1]["content"][0]["type"], "text");
        assert_eq!(body["messages"][1]["content"][1]["type"], "image_url");

        // assistant 工具调用使用 function_call
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function_call"]["name"],
            "read_file"
        );
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function_call"]["arguments"],
            r#"{"path":"README.md"}"#
        );

        // tools[].function.parameters 必须是 JSON 字符串
        assert!(body["tools"][0]["function"]["parameters"].is_string());

        // ToolChoice::None 时省略 tools 与 tool_choice；SOLO 版用 solo_work_lite 且不加 __dev
        let creds_solo = TraeCredentials::parse(
            r#"{"token":"tok","user_id":"u1","realm":"cn","edition":"solo"}"#,
        )
        .unwrap();
        let mut req_none = req;
        req_none.tool_choice = ToolChoice::None;
        let body_solo = encode_chat_body(&creds_solo, "glm-5.3", &req_none);
        assert_eq!(body_solo["function"], "solo_work_lite");
        assert_eq!(body_solo["model"], "glm-5.3");
        assert!(body_solo.get("tools").is_none());
        assert!(body_solo.get("tool_choice").is_none());
    }

    #[test]
    fn sse_parser_handles_output_tools_usage_done_and_error() {
        let mut acc = TraeStreamAcc::new(Instant::now());
        let mut deltas = Vec::new();
        let mut on_delta = |d: Delta| deltas.push(d);

        acc.apply_event(
            "trae-1",
            "output",
            r#"{"reasoning_content":"先思考","response":"你好"}"#,
            &mut on_delta,
        );
        acc.apply_event(
            "output-ignored",
            "output",
            r#"{"tool_calls":[{"index":0,"id":"tc_1","function_call":{"name":"ls","partial_arguments":"{\"dir\":"}}]}"#,
            &mut on_delta,
        );
        acc.apply_event(
            "trae-1",
            "output",
            r#"{"tool_calls":[{"index":0,"function_call":{"partial_arguments":"\".\"}"}}]}"#,
            &mut on_delta,
        );
        acc.apply_event(
            "trae-1",
            "token_usage",
            r#"{"prompt_tokens":120,"completion_tokens":45,"cached_tokens":30}"#,
            &mut on_delta,
        );
        acc.apply_event(
            "trae-1",
            "done",
            r#"{"finish_reason":"tool_calls"}"#,
            &mut on_delta,
        );

        assert_eq!(
            deltas,
            vec![Delta::Thinking("先思考".into()), Delta::Text("你好".into()),]
        );
        let done = acc.into_completion(&ChatRequest::default());
        assert_eq!(done.text, "你好");
        assert_eq!(done.thinking, "先思考");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "tc_1");
        assert_eq!(done.tool_calls[0].name, "ls");
        assert_eq!(done.tool_calls[0].arguments, r#"{"dir":"."}"#);
        assert!(done.usage_measured);
        assert_eq!(done.usage.input_tokens, 120);
        assert_eq!(done.usage.output_tokens, 45);
        assert_eq!(done.usage.cache_read_tokens, 30);

        // event: error 映射
        let mut err_acc = TraeStreamAcc::new(Instant::now());
        let mut noop = |_: Delta| {};
        err_acc.apply_event(
            "trae-1",
            "error",
            r#"{"code":1001,"message":"jwt expired"}"#,
            &mut noop,
        );
        let err = err_acc.error.unwrap();
        assert_eq!(err.kind, UpstreamKind::Auth);
        assert_eq!(err.status, 401);
    }

    #[test]
    fn classifies_trae_error_codes() {
        let e1001 = classify_trae_error("t1", 200, r#"{"code":1001,"message":"expired"}"#).unwrap();
        assert_eq!(e1001.kind, UpstreamKind::Auth);
        assert_eq!(e1001.status, 401);

        for c in [1005, 4008] {
            let e = classify_trae_error("t1", 200, &format!(r#"{{"code":{c},"message":"quota"}}"#))
                .unwrap();
            assert_eq!(e.kind, UpstreamKind::Quota);
            assert_eq!(e.status, 402);
        }

        for c in [4011, 4015, 4019] {
            let e = classify_trae_error("t1", 200, &format!(r#"{{"code":{c},"message":"risk"}}"#))
                .unwrap();
            assert_eq!(e.kind, UpstreamKind::RateLimit);
            assert_eq!(e.status, 429);
            assert!(e.reset_at_ms.is_some());
        }

        for c in [4001, 4023] {
            let e = classify_trae_error("t1", 200, &format!(r#"{{"code":{c},"message":"bad"}}"#))
                .unwrap();
            assert_eq!(e.kind, UpstreamKind::BadRequest);
            assert_eq!(e.status, 400);
        }
    }

    #[test]
    fn cache_key_stays_stable_when_refresh_token_rotates() {
        let mut creds = TraeCredentials::parse(
            r#"{"token":"eyJ.a.b","refresh_token":"rt_v1","user_id":"uid_777","realm":"cn"}"#,
        )
        .unwrap();
        let k_before_pid = cache_key_for(Some("prov-trae-1"), &creds);
        let k_before_uid = cache_key_for(None, &creds);
        creds.refresh_token = Some("rt_v2_rotated".into());
        creds.token = "eyJ.new.tok".into();
        assert_eq!(cache_key_for(Some("prov-trae-1"), &creds), k_before_pid);
        assert_eq!(cache_key_for(None, &creds), k_before_uid);
    }

    #[tokio::test]
    async fn empty_token_triggers_refresh_and_sqlite_reread_avoids_replay() {
        assert!(needs_token_refresh("", now_unix_secs(), 300));
        let parsed = TraeCredentials::parse(r#"{"token":"","refresh_token":"rt_only"}"#).unwrap();
        assert!(parsed.token.is_empty());
        assert_eq!(parsed.refresh_token.as_deref(), Some("rt_only"));

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "trae-reread-test";
        let fresh_payload = URL_SAFE_NO_PAD.encode(r#"{"user_id":"u_fresh","exp":4102444800}"#);
        let fresh_jwt = format!("hdr.{fresh_payload}.sig");
        let fresh_creds = TraeCredentials::parse(
            &json!({"token": fresh_jwt, "refresh_token": "rt_new", "user_id": "u_fresh"})
                .to_string(),
        )
        .unwrap();
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &serde_json::to_string(&fresh_creds).unwrap(),
        )
        .unwrap();

        let client = reqwest::Client::new();
        let (resolved, refreshed) = refresh_token_inner(
            &client,
            "Trae CN 账号1",
            parsed,
            Some(DEFAULT_CN_BASE_URL),
            false,
            300,
            Some(pid),
            Some(&secrets),
        )
        .await
        .unwrap();
        assert_eq!(resolved.token, fresh_jwt);
        assert!(!refreshed);
    }

    #[test]
    fn trae_local_resync_matches_uid_or_edition_and_protects_other_accounts() {
        let local_cn = DiscoveredLocalTrae {
            info: TraeLocalAccountInfo {
                display_name: LOCAL_PROVIDER_NAME_CN.into(),
                edition: "cn".into(),
                realm: "cn".into(),
                path: "/tmp/storage.json".into(),
                user_id: Some("uid_cn_1".into()),
                email: None,
                encrypted: false,
            },
            creds: TraeCredentials::parse(
                r#"{"token":"tok_new","refresh_token":"rt_new","user_id":"uid_cn_1","realm":"cn","edition":"cn"}"#,
            )
            .unwrap(),
        };
        let other_prov = KeyProvider {
            id: "trae-other".into(),
            name: "Trae CN 备用号".into(),
            website: None,
            base_url: DEFAULT_CN_BASE_URL.into(),
            api_format: ApiFormat::Trae,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let other_creds = TraeCredentials::parse(
            r#"{"token":"tok_other","user_id":"uid_other_2","realm":"cn","edition":"cn"}"#,
        )
        .unwrap();
        assert!(find_matching_local_trae(&[local_cn], &other_prov, &other_creds).is_none());

        let local_cn2 = DiscoveredLocalTrae {
            info: TraeLocalAccountInfo {
                display_name: LOCAL_PROVIDER_NAME_CN.into(),
                edition: "cn".into(),
                realm: "cn".into(),
                path: "/tmp/storage.json".into(),
                user_id: Some("uid_cn_1".into()),
                email: None,
                encrypted: false,
            },
            creds: TraeCredentials::parse(
                r#"{"token":"tok_new","refresh_token":"rt_new","user_id":"uid_cn_1","realm":"cn","edition":"cn"}"#,
            )
            .unwrap(),
        };
        let same_uid_creds = TraeCredentials::parse(
            r#"{"token":"tok_old","user_id":"uid_cn_1","realm":"cn","edition":"cn"}"#,
        )
        .unwrap();
        assert!(find_matching_local_trae(&[local_cn2], &other_prov, &same_uid_creds).is_some());
    }

    #[test]
    fn parses_batch_detail_param_models_and_recognizes_cn_base_urls() {
        let payload = json!({
            "function_configs": [
                {
                    "function": "chat_v3",
                    "config_info_list": [
                        {"config_name": "Doubao-Seed-2.1-Pro"},
                        {"config_name": "deepseek-v4.1-flash"},
                        {"config_name": ""}
                    ]
                },
                {
                    "function": "solo_work_lite",
                    "config_info_list": [
                        {"config_name": "deepseek-v4.1-flash"},
                        {"config_name": "glm-5.3"}
                    ]
                }
            ]
        });
        assert_eq!(
            parse_batch_detail_param_models(&payload),
            vec![
                "Doubao-Seed-2.1-Pro".to_string(),
                "deepseek-v4.1-flash".to_string(),
                "glm-5.3".to_string(),
            ]
        );

        assert!(is_cn_base_url("https://trae-api-cn.mchost.guru"));
        assert!(is_cn_base_url("https://api.marscode.cn"));
        assert!(is_cn_base_url("https://api-cn.trae.cn"));
        assert!(is_cn_base_url("https://cn-gateway.example.com"));
        assert!(!is_cn_base_url("https://coresg-normal.trae.ai"));
        assert!(!is_cn_base_url("https://api-sg.marscode.com"));
    }

    #[test]
    fn numeric_device_id_is_strictly_bounded_under_4e15() {
        for seed in ["u1", "u2", "pin-abc", "account-9999999999"] {
            let did = deterministic_device_id(seed);
            assert!(did.len() <= 16, "device_id too long: {did}");
            assert!(did.bytes().all(|b| b.is_ascii_digit()));
            let num: u64 = did.parse().unwrap();
            assert!(
                num > 0 && num < 4_000_000_000_000_000,
                "device_id {num} must be < 4e15 to avoid 4011"
            );
        }

        // 真实 19 位 ByteDance 桌面端 device_id 在持久化凭证内必须原样保留（供 v3 DeviceProof 刷新），
        // 仅在聊天线头 wire_chat_device_id() / X-Device-Id 中规整至 < 4e15！
        let c = TraeCredentials::parse(
            r#"{"token":"tok","user_id":"u1","device_id":"7891234567891234567"}"#,
        )
        .unwrap();
        assert_eq!(c.device_id, "7891234567891234567");
        let wire_id = c.wire_chat_device_id();
        let n: u64 = wire_id.parse().unwrap();
        assert!(wire_id.len() <= 16 && n < 4_000_000_000_000_000);
        let hdrs = build_chat_headers(&c, &[]);
        let sent_did = hdrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-device-id"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(sent_did, wire_id);
        assert_eq!(c.device_id, "7891234567891234567");
    }

    #[test]
    fn non_sse_unrecognized_json_never_returns_silent_empty_200_and_pdf_and_grammar_encode_cleanly()
    {
        let mut acc = TraeStreamAcc::new(Instant::now());
        let mut noop = |_: Delta| {};
        apply_non_sse_json_body(
            "trae-1",
            r#"{"status":"blocked","detail":"unexpected envelope"}"#,
            &mut acc,
            &mut noop,
        );
        let err = acc
            .error
            .expect("unrecognized non-SSE 200 JSON with 0 output must produce UpstreamError");
        assert_eq!(err.kind, UpstreamKind::Upstream);
        assert_eq!(err.status, 502);

        // PDF 不再被污染成 data:image/png;base64,...；grammar 工具带 {input: string} schema
        let pdf_part = image_to_part(&ImageInput {
            data: "JVBERi0xLjQ=".into(),
            mime_type: "application/pdf".into(),
        });
        assert_eq!(pdf_part["type"], "file");
        assert_eq!(
            pdf_part["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0xLjQ="
        );

        let creds = TraeCredentials::parse(r#"{"token":"tok","user_id":"u1"}"#).unwrap();
        let req = ChatRequest {
            model: "glm-5.3".into(),
            messages: vec![Message::text(Role::User, "patch")],
            tools: vec![ToolDef {
                name: "apply_patch".into(),
                description: "apply freeform patch".into(),
                parameters: Value::Null,
                grammar: true,
                namespace: None,
            }],
            tool_choice: ToolChoice::Auto,
            ..Default::default()
        };
        let body = encode_chat_body(&creds, "glm-5.3", &req);
        let params_str = body["tools"][0]["function"]["parameters"].as_str().unwrap();
        let params_val: Value = serde_json::from_str(params_str).unwrap();
        assert_eq!(params_val["properties"]["input"]["type"], "string");
        assert_eq!(params_val["required"], json!(["input"]));
    }

    #[test]
    fn prepare_oauth_login_builds_ide_and_solo_urls_and_valid_device_proof() {
        use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};

        let ide = prepare_oauth_login("cn", Some("trae-ide"), 18432).unwrap();
        assert_eq!(ide.realm, "cn");
        assert_eq!(ide.surface, "trae-ide");
        assert_eq!(ide.client_id, CLIENT_ID_IDE);
        assert_eq!(ide.callback_url, "http://127.0.0.1:18432/authorize");
        assert!(ide
            .authorize_url
            .starts_with("https://www.trae.cn/authorization?"));
        assert!(ide.authorize_url.contains("auth_from=trae"));
        assert!(ide.authorize_url.contains("client_id=ono9krqynydwx5"));
        assert!(ide.authorize_url.contains("code_challenge_method=S256"));
        assert!(ide.authorize_url.contains("code_challenge="));
        assert!(is_valid_trae_device_id(&ide.device_id));
        assert_eq!(ide.device_id.len(), 16);
        assert!(ide.device_private_key_pem.contains("BEGIN PRIVATE KEY"));
        assert!(ide.device_public_key_pem.contains("BEGIN PUBLIC KEY"));

        let solo = prepare_oauth_login("intl", Some("trae-solo"), 19001).unwrap();
        assert_eq!(solo.realm, "intl");
        assert_eq!(solo.surface, "trae-solo");
        assert_eq!(solo.client_id, CLIENT_ID_SOLO);
        assert!(solo
            .authorize_url
            .starts_with("https://www.trae.ai/authorization?"));
        assert!(solo.authorize_url.contains("auth_from=solo"));
        assert!(solo.authorize_url.contains("client_id=en1oxy7wnw8j9n"));
        assert!(!solo.authorize_url.contains("code_challenge="));

        // 验证 DeviceProof ECDSA-SHA256 ASN.1 DER 签名能用对应公钥数学验签通过
        let ts = 1_770_000_000i64;
        let nonce = "abc123nonce";
        let sig_b64 = sign_device_proof(
            &ide.device_private_key_pem,
            TRAE_DESKTOP_EXCHANGE_PATH,
            &ide.client_id,
            "rt_test_value",
            ts,
            nonce,
        )
        .unwrap();
        let sig_der = STANDARD.decode(&sig_b64).unwrap();
        let (_, spki_der) = decode_pem_block(&ide.device_public_key_pem).unwrap();
        let uncompressed_pub = &spki_der[P256_SPKI_HEADER.len()..];
        let payload = format!(
            "POST\n{TRAE_DESKTOP_EXCHANGE_PATH}\n{}\nrt_test_value\n{ts}\n{nonce}",
            ide.client_id
        );
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, uncompressed_pub)
            .verify(payload.as_bytes(), &sig_der)
            .expect("DeviceProof signature must verify with device public key");
    }

    #[test]
    fn plaintext_code_4011_and_4017_classify_as_rate_limit_before_quota() {
        let e4011 = classify_trae_error(
            "t1",
            429,
            "upstream rejected: code=4011 quota risk control triggered",
        )
        .unwrap();
        assert_eq!(e4011.kind, UpstreamKind::RateLimit);
        assert_eq!(e4011.status, 429);
        assert_eq!(e4011.cursor_code.as_deref(), Some("4011"));

        let e4017 =
            classify_trae_error("t1", 400, "error code: 4017 insufficient quota temp burst")
                .unwrap();
        assert_eq!(e4017.kind, UpstreamKind::RateLimit);
        assert_eq!(e4017.status, 429);

        let e3004 = classify_trae_error("t1", 400, "failed code=3004 quota throttle").unwrap();
        assert_eq!(e3004.kind, UpstreamKind::RateLimit);
        assert_eq!(e3004.status, 429);
    }

    #[test]
    fn empty_partial_arguments_preserves_non_empty_arguments_and_catalog_filters_custom_models() {
        let mut acc = TraeStreamAcc::new(Instant::now());
        let mut noop = |_: Delta| {};
        acc.apply_event(
            "trae-1",
            "output",
            r#"{"tool_calls":[{"index":0,"id":"tc_keep","function_call":{"name":"read_file","partial_arguments":"","arguments":"{\"path\":\"src/lib.rs\"}"}}]}"#,
            &mut noop,
        );
        let done = acc.into_completion(&ChatRequest::default());
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].arguments, r#"{"path":"src/lib.rs"}"#);

        let catalog = json!({
            "function_configs": [
                {
                    "function": "chat_v3",
                    "config_info_list": [
                        {"config_name": "glm-5.3", "config_switch": true, "is_invisible_to_user": false, "display_config": {"is_custom_model": false}},
                        {"config_name": "my-custom-byok", "display_config": {"is_custom_model": true}},
                        {"config_name": "hidden-internal", "is_invisible_to_user": true},
                        {"config_name": "disabled-model", "config_switch": false},
                        {"config_name": "custom_model_99"}
                    ]
                }
            ]
        });
        assert_eq!(
            parse_batch_detail_param_models(&catalog),
            vec!["glm-5.3".to_string()]
        );

        let solo_creds = TraeCredentials::parse(
            r#"{"token":"tok","user_id":"u1","realm":"cn","edition":"solo","client_surface":"trae-solo"}"#,
        )
        .unwrap();
        assert_eq!(solo_creds.ide_version(), "0.1.52");
        assert_eq!(default_user_agent(&solo_creds), "Trae/0.1.52");
        let hdrs = build_chat_headers(&solo_creds, &[]);
        let dt = hdrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-device-type"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(dt, dt.to_ascii_lowercase());
    }

    #[tokio::test]
    async fn complete_oauth_callback_and_v3_device_proof_refresh_preserve_keys() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1) POST /trae/api/v3/oauth/ExchangeToken (AuthCode)
            // 2) POST /cloudide/api/v3/trae/GetUserInfo
            // 3) POST /trae/api/v3/oauth/ExchangeToken (DeviceProof refresh)
            for step in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = match step {
                    0 => {
                        assert!(req_str.starts_with("POST /trae/api/v3/oauth/ExchangeToken "));
                        assert!(req_str.contains("\"AuthCode\":\"code_xyz\""));
                        assert!(req_str.contains("\"DevicePublicKey\""));
                        r#"{"Result":{"Token":"jwt_init_1","RefreshToken":"rt_init_1"}}"#
                    }
                    1 => {
                        assert!(req_str.starts_with("POST /cloudide/api/v3/trae/GetUserInfo "));
                        r#"{"Result":{"UserID":"uid_oauth_77","ScreenName":"TraeAlice"}}"#
                    }
                    _ => {
                        assert!(req_str.starts_with("POST /trae/api/v3/oauth/ExchangeToken "));
                        assert!(req_str.contains("\"DeviceProof\""));
                        assert!(req_str.contains("\"RefreshToken\":\"rt_init_1\""));
                        r#"{"Result":{"Token":"jwt_refreshed_2","RefreshToken":"rt_refreshed_2"}}"#
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let start = prepare_oauth_login("cn", Some("trae-ide"), 18432).unwrap();
        let cb = format!(
            "http://127.0.0.1:18432/authorize?loginTraceID={}&authCodeInfo=%7B%22AuthCode%22%3A%22code_xyz%22%7D",
            start.state
        );
        let oauth_host = format!("http://{addr}");
        let creds = complete_oauth_callback(&start, &cb, None, Some(&oauth_host))
            .await
            .unwrap();
        assert_eq!(creds.token, "jwt_init_1");
        assert_eq!(creds.refresh_token.as_deref(), Some("rt_init_1"));
        assert_eq!(creds.user_id.as_deref(), Some("uid_oauth_77"));
        assert_eq!(creds.email.as_deref(), Some("TraeAlice"));
        assert_eq!(creds.client_surface.as_deref(), Some("trae-ide"));
        assert!(creds.device_private_key_pem.is_some());
        assert!(creds.device_public_key_pem.is_some());

        // 验证 to_stored_json 完整保留扩展字段
        let roundtrip = TraeCredentials::parse(&creds.to_stored_json()).unwrap();
        assert_eq!(roundtrip.client_surface, creds.client_surface);
        assert_eq!(
            roundtrip.device_private_key_pem,
            creds.device_private_key_pem
        );
        assert_eq!(roundtrip.device_public_key_pem, creds.device_public_key_pem);

        // 验证 v3 DeviceProof 刷新并保留私钥/表面字段
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let refreshed = refresh_token_if_needed(
            &client,
            "Trae OAuth",
            creds,
            Some(&oauth_host),
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(refreshed.token, "jwt_refreshed_2");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt_refreshed_2"));
        assert_eq!(refreshed.client_surface.as_deref(), Some("trae-ide"));
        assert_eq!(refreshed.oauth_client_id.as_deref(), Some(CLIENT_ID_IDE));
        assert_eq!(refreshed.platform_code.as_deref(), Some("IDE_PC"));
        assert!(refreshed.device_private_key_pem.is_some());

        server.await.unwrap();
    }

    #[test]
    fn auth_bound_device_and_machine_id_survive_pinned_machine_id_and_surface_switch() {
        let (priv_pem, pub_pem) = generate_p256_device_keypair().unwrap();
        let bound = TraeCredentials::parse(
            &json!({
                "token": "tok_1",
                "refresh_token": "rt_1",
                "user_id": "u_bound",
                "device_id": "7891234567891234567",
                "machine_id": "auth-bound-machine-uuid-1234",
                "client_surface": "trae-ide",
                "oauth_client_id": CLIENT_ID_IDE,
                "platform_code": "IDE_PC",
                "device_private_key_pem": priv_pem,
                "device_public_key_pem": pub_pem,
            })
            .to_string(),
        )
        .unwrap();

        // P0-1: 携带 ECDSA 私钥且 device_id/machine_id 非空时，pin 绝不覆盖绑定设备对
        let after_pin = bound
            .clone()
            .apply_pinned_machine_id(Some("pinned-machine-override-9999".into()));
        assert_eq!(after_pin.device_id, "7891234567891234567");
        assert_eq!(after_pin.machine_id, "auth-bound-machine-uuid-1234");

        // 无 ECDSA 私钥的旧凭据仍可应用 pinned machine_id
        let unbound = TraeCredentials::parse(
            r#"{"token":"tok_u","user_id":"u_plain","device_id":"1234567890123456","machine_id":"orig-mid"}"#,
        )
        .unwrap();
        let unbound_pinned = unbound.apply_pinned_machine_id(Some("pinned-override-abc".into()));
        assert_eq!(unbound_pinned.machine_id, "pinned-override-abc");
        assert_eq!(
            unbound_pinned.device_id,
            deterministic_device_id("pinned-override-abc")
        );

        // P1-3: 切换 client_surface 到 trae-solo 后，client_id() 与 effective_platform_code() 仍锁定初始注册值
        let mut switched = after_pin.clone();
        switched.client_surface = Some("trae-solo".into());
        assert!(switched.is_solo());
        assert_eq!(switched.client_id(), CLIENT_ID_IDE);
        assert_eq!(switched.effective_platform_code(), "IDE_PC");

        // JSON 别名与持久化往返
        let alias = TraeCredentials::parse(
            r#"{"token":"tok_a","oauthClientId":"en1oxy7wnw8j9n","platformCode":"SOLO_PC"}"#,
        )
        .unwrap();
        assert_eq!(alias.client_id(), CLIENT_ID_SOLO);
        assert_eq!(alias.effective_platform_code(), "SOLO_PC");
        let rt = TraeCredentials::parse(&alias.to_stored_json()).unwrap();
        assert_eq!(rt.oauth_client_id.as_deref(), Some(CLIENT_ID_SOLO));
        assert_eq!(rt.platform_code.as_deref(), Some("SOLO_PC"));
    }

    #[tokio::test]
    async fn refresh_preserves_original_sqlite_device_metadata_and_uses_immutable_oauth_client_id()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (priv_pem, pub_pem) = generate_p256_device_keypair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req_str.starts_with("POST /trae/api/v3/oauth/ExchangeToken "));
            // 即便 client_surface 切成了 trae-solo，ExchangeToken 必须继续发初始注册的 IDE ClientID 与 PlatformCode 与真实 19 位 DeviceID
            assert!(req_str.contains(&format!("\"ClientID\":\"{CLIENT_ID_IDE}\"")));
            assert!(req_str.contains("\"PlatformCode\":\"IDE_PC\""));
            assert!(req_str.contains("\"DeviceID\":\"7489123456789123456\""));
            assert!(req_str.contains("\"MachineID\":\"orig-desktop-machine-id\""));
            let body = r#"{"Result":{"Token":"jwt_new_v3","RefreshToken":"rt_new_v3"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "trae-preserve-meta-1";
        let stored = json!({
            "token": "jwt_old",
            "refresh_token": "rt_old",
            "user_id": "uid_meta",
            "realm": "cn",
            "edition": "cn",
            "device_id": "7489123456789123456",
            "machine_id": "orig-desktop-machine-id",
            "client_surface": "trae-solo",
            "oauth_client_id": CLIENT_ID_IDE,
            "platform_code": "IDE_PC",
            "device_private_key_pem": priv_pem,
            "device_public_key_pem": pub_pem,
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, pid, &stored).unwrap();

        let runtime_creds = TraeCredentials::parse(&stored).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let host = format!("http://{addr}");
        let (refreshed, did_refresh) = refresh_token_inner(
            &client,
            "Trae Preserve",
            runtime_creds,
            Some(&host),
            true,
            300,
            Some(pid),
            Some(&secrets),
        )
        .await
        .unwrap();
        assert!(did_refresh);
        assert_eq!(refreshed.token, "jwt_new_v3");

        let persisted_raw = secrets
            .get(&aetherhub_store::keys::key_provider_secret(pid))
            .unwrap()
            .unwrap();
        let persisted = TraeCredentials::parse(persisted_raw.expose()).unwrap();
        assert_eq!(persisted.token, "jwt_new_v3");
        assert_eq!(persisted.refresh_token.as_deref(), Some("rt_new_v3"));
        assert_eq!(persisted.device_id, "7489123456789123456");
        assert_eq!(persisted.machine_id, "orig-desktop-machine-id");
        assert_eq!(persisted.oauth_client_id.as_deref(), Some(CLIENT_ID_IDE));
        assert_eq!(persisted.platform_code.as_deref(), Some("IDE_PC"));
        assert_eq!(
            persisted.device_private_key_pem.as_deref(),
            Some(priv_pem.as_str())
        );
        assert_eq!(
            persisted.device_public_key_pem.as_deref(),
            Some(pub_pem.as_str())
        );

        server.await.unwrap();
    }

    #[test]
    fn encode_chat_body_honors_reasoning_effort_and_realm_inference_handles_com_cn_and_object_user_region(
    ) {
        let creds = TraeCredentials::parse(
            r#"{"token":"tok","user_id":"u1","userRegion":{"region":"SG"}}"#,
        )
        .unwrap();
        assert_eq!(creds.realm, "intl");
        assert_eq!(creds.edition, "sg");
        assert!(is_cn_base_url("https://api.trae.com.cn"));
        assert_eq!(infer_realm_from_str("https://api.trae.com.cn"), Some("cn"));

        let creds_cn_obj = TraeCredentials::parse(
            r#"{"token":"tok","user_id":"u1","userRegion":{"region":"CN"}}"#,
        )
        .unwrap();
        assert_eq!(creds_cn_obj.realm, "cn");
        assert_eq!(creds_cn_obj.edition, "cn");

        // reasoning_effort enabled
        let mut req_high = ChatRequest {
            model: "glm-5.3".into(),
            messages: vec![Message::text(Role::User, "hi")],
            raw_inbound: Some(crate::normalized::RawInbound {
                dialect: crate::inbound::Dialect::OpenAiChat,
                body: std::sync::Arc::new(json!({ "reasoning_effort": "high" })),
                headers: Vec::new(),
                stream: true,
            }),
            ..Default::default()
        };
        let body_high = encode_chat_body(&creds, "glm-5.3", &req_high);
        assert_eq!(body_high["reasoning_effort"], "high");

        // thinking disabled -> omit reasoning_effort
        req_high.raw_inbound = Some(crate::normalized::RawInbound {
            dialect: crate::inbound::Dialect::OpenAiChat,
            body: std::sync::Arc::new(json!({
                "reasoning_effort": "high",
                "thinking": { "type": "disabled" }
            })),
            headers: Vec::new(),
            stream: true,
        });
        let body_disabled = encode_chat_body(&creds, "glm-5.3", &req_high);
        assert!(body_disabled.get("reasoning_effort").is_none());

        // local desktop harvest sets oauth_client_id & platform_code and preserves 19-digit device_id
        let tmp_dir =
            std::env::temp_dir().join(format!("trae_harvest_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let storage_path = tmp_dir.join("storage.json");
        std::fs::write(
            &storage_path,
            json!({
                "telemetry.machineId": "desktop-mid-77",
                "iCubeAuthInfo://icube-dc:7891234567891234567": {
                    "privateKeyPEM": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----\n"
                },
                "iCubeAuthInfo://icube.cloudide": {
                    "token": "tok_desk",
                    "refreshToken": "rt_desk",
                    "userId": "u_desk"
                }
            })
            .to_string(),
        )
        .unwrap();
        let harvested =
            read_storage_json_account(&storage_path, "Trae SOLO CN", "cn", "solo").unwrap();
        assert_eq!(harvested.creds.device_id, "7891234567891234567");
        assert_eq!(
            harvested.creds.oauth_client_id.as_deref(),
            Some(CLIENT_ID_SOLO)
        );
        assert_eq!(harvested.creds.platform_code.as_deref(), Some("SOLO_PC"));
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn execute_retries_same_account_on_burst_4011_4017_and_fails_after_2_retries_on_3004() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Case 1: 4011 (HTTP 429) -> 4017 (HTTP 200 SSE error) -> 200 SSE success on attempt 3
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = tokio::spawn(async move {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let resp = match step {
                    0 => {
                        let b = r#"{"code":4011,"message":"burst throttle"}"#;
                        format!("HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len())
                    }
                    1 => {
                        let b =
                            "event: error\ndata: {\"code\":4017,\"message\":\"temp burst\"}\n\n";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len())
                    }
                    _ => {
                        let b = "event: output\ndata: {\"response\":\"recovered\"}\n\nevent: done\ndata: {\"finish_reason\":\"stop\"}\n\n";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len())
                    }
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let fresh_payload = URL_SAFE_NO_PAD.encode(r#"{"user_id":"u_burst","exp":4102444800}"#);
        let fresh_jwt = format!("hdr.{fresh_payload}.sig");
        let target = super::super::wire::Target {
            name: "Trae Burst".into(),
            provider_id: None,
            secrets: None,
            scope_key: Some("trae:burst-test-1".into()),
            base_url: format!("http://{addr}"),
            api_key: json!({"token": fresh_jwt, "user_id": "u_burst"}).to_string(),
            format: ApiFormat::Trae,
            auth: aetherhub_store::key_providers::AuthField::AuthToken,
            upstream_model: "glm-5.3".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let req = ChatRequest {
            model: "glm-5.3".into(),
            messages: vec![Message::text(Role::User, "hello")],
            ..Default::default()
        };
        let mut noop = |_: Delta| {};
        let done = execute(&target, &req, &mut noop).await.unwrap();
        assert_eq!(done.text, "recovered");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        server.await.unwrap();

        // Case 2: 3 consecutive 3004 errors -> 2 retries (3 total requests), then returns RateLimit
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let hits2 = Arc::new(AtomicUsize::new(0));
        let hits2_srv = hits2.clone();
        let server2 = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                hits2_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let b = r#"{"code":3004,"message":"persistent burst"}"#;
                let resp = format!("HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let target2 = super::super::wire::Target {
            base_url: format!("http://{addr2}"),
            scope_key: Some("trae:burst-test-2".into()),
            ..target
        };
        let err = execute(&target2, &req, &mut noop).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::RateLimit);
        assert_eq!(err.cursor_code.as_deref(), Some("3004"));
        assert_eq!(hits2.load(Ordering::SeqCst), 3);
        server2.await.unwrap();
    }

    #[test]
    fn trae_client_surface_precedence_and_non_json_sse_error() {
        let mut creds =
            TraeCredentials::parse(r#"{"token":"t1","edition":"solo","client_surface":"ide"}"#)
                .unwrap();
        assert!(
            !creds.is_solo(),
            "explicit client_surface='ide' must override edition='solo'"
        );
        creds.client_surface = Some("solo".into());
        creds.edition = "cn".into();
        assert!(creds.is_solo());

        let mut acc = TraeStreamAcc::new(Instant::now());
        let mut noop = |_: Delta| {};
        acc.apply_event("trae-1", "error", "plain text gateway failure", &mut noop);
        assert!(acc.error.is_some());
        assert_eq!(acc.events, 1);
    }
}
