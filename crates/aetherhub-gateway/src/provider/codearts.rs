//! 华为云 CodeArts（盘古助手 / 码道）原生协议与 `SDK-HMAC-SHA256` 签名（2026-10 规范）。
//!
//! 协议出处：`niyouqianma/workbuddy2api-hub`（`wb_codearts.py`、`wb_codearts_crypto.py`）、
//! `zhuweiyou/codearts2api` 与华为云 `@huaweicloud/huaweicloud-sdk-core`：
//!
//! - 聊天端点：`POST https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions`
//! - 模型目录：`GET https://snap-access.cn-north-4.myhuaweicloud.com/v1/model/builtin`（含 `Agent-Type: PromptCenter`）
//! - 签名算法：华为云 `SDK-HMAC-SHA256`（CanonicalURI 每段 percent-encode 且末尾补 `/`、
//!   全头小写排序、CanonicalHeaders 与 SignedHeaders 间保留空行、payload 哈希填
//!   `X-Sdk-Content-Sha256`、可选 STS `X-Security-Token`）；
//! - Agent 26.9.902 身份头全量参与签名，且 `x-ot-session-id` / `user-session-id` 按凭证确定性派生
//!   （`ses_<sha256[..16]>`），防止触发 `TM.00001041` 3 并发会话上限；
//! - `maas_type: benefit` 头已于 2026-10 退役（继续发送会触发 4000 错误），不再附带。
//!
//! 凭证支持三种写法（存入 `KeyProvider` 的 `api_key`）：
//! 1. JSON：`{"access_key":"...","secret_key":"...","security_token":"...","auth_token":"...","domain_id":"..."}`
//!    （兼容 `HuaweiCloudSession` 的 `access_key_id` / `secret_access_key` / `securitytoken` / `domainId` 字段）
//! 2. 冒号分段：`ak:sk`、`ak:sk:security_token` 或 `ak:sk:security_token:auth_token`
//! 3. 裸 token：直接走 `x-auth-token` + `Bearer`（兼容代理转发场景）

#[cfg(not(windows))]
use super::common::user_home_dir;
use super::common::{
    async_lock_for, hex_lower, jwt_claim_identity, now_unix_ms, now_unix_secs,
    provider_matches_local_identity, sha256_hex, short_identity_suffix,
    upsert_local_pool_provider_with_identity,
};
use crate::error::{UpstreamError, UpstreamKind};
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, bare_model, ApiFormat, Endpoint, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::Rng as _;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://snap-access.cn-north-4.myhuaweicloud.com";
pub const WEBSITE: &str = "https://codearts.huaweicloud.com";
pub const LOCAL_PROVIDER_NAME: &str = "华为云 CodeArts";

pub const PORTAL_AUTHORIZE_BASE: &str = "https://codearts.huaweicloud.com/portal/authorize";
pub const STS_TOKEN_ENDPOINT: &str = "https://sts.cn-north-4.myhuaweicloud.com/v1/oauth2/tokens";
pub const TICKET_CREDENTIAL_ENDPOINT: &str =
    "https://snap-access.cn-north-4.myhuaweicloud.com/snap-manager/v1/login/ticket";
pub const OAUTH_CLIENT_ID: &str = "codearts-agent";
pub const LOGIN_PLUGIN_NAME: &str = "snap_AIIDE";
pub const LOGIN_PLUGIN_VERSION: &str = "5.2.0";
pub const MAX_OUTPUT_TOKENS: u64 = 131_072;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 65_536;

pub const SIGNING_ALGORITHM: &str = "SDK-HMAC-SHA256";
pub const HEADER_MAAS_TYPE: &str = "maas_type";
pub const MAAS_BENEFIT: &str = "benefit";

pub const AGENT_APP_ID: &str = "CodeAgent3.0";
pub const AGENT_PLUGIN_NAME: &str = "codemate_vscode";
pub const AGENT_VERSION: &str = "26.9.902";
pub const AGENT_IDE_NAME: &str = "VSCode";
pub const AGENT_CLIENT_TYPE: &str = "IDE";
pub const AGENT_FUNCTION: &str = "agent-general";

/// CodeArts 2026-10 默认种子模型列表。
pub const SEED_MODELS: &[&str] = &[
    "glm-5.3",
    "GLM-5.2",
    "glm-5.2-sft-harmony",
    "openpangu-2.0-pro",
    "openpangu-2.0-flash",
    "deepseek-v4.1-flash",
    "Qwen3-VL-235B",
    "kimi-k2.6-vl",
];

/// 历史限时福利模型清单（保留兼容；2026-10 起不再附带已退役的 `maas_type: benefit` 头）。
pub const BENEFIT_MODELS: &[&str] = &[
    "deepseek-v4-flash-0731",
    "deepseek-v4-pro-0813",
    "glm-5.3-flash",
];

/// `TM.00001041` 并发会话上限限流的保守退避秒数（不误杀账号）。
pub const CONCURRENT_SESSION_BACKOFF_SECS: i64 = 30;

#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodeArtsCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(
        default,
        alias = "expiresAt",
        alias = "expired_at",
        alias = "expiredAt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<i64>,
    #[serde(
        default,
        alias = "codeVerifier",
        skip_serializing_if = "Option::is_none"
    )]
    pub code_verifier: Option<String>,
    #[serde(
        default,
        alias = "dpopPrivateKeyJwk",
        skip_serializing_if = "Option::is_none"
    )]
    pub dpop_private_key_jwk: Option<Value>,
}

impl fmt::Debug for CodeArtsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeArtsCredentials")
            .field(
                "access_key",
                &self.access_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "secret_key",
                &self.secret_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "security_token",
                &self.security_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("domain_id", &self.domain_id)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("client_id", &self.client_id)
            .field("expires_at", &self.expires_at)
            .field(
                "code_verifier",
                &self.code_verifier.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "dpop_private_key_jwk",
                &self.dpop_private_key_jwk.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// CodeArts OAuth 2.0 + PKCE (S256) + ES256 DPoP 登录发起态。
#[derive(Clone, Serialize, Deserialize)]
pub struct CodeArtsOAuthStart {
    pub authorize_url: String,
    pub port: u16,
    pub code_verifier: String,
    pub ticket_id: String,
    pub dpop_private_key_jwk: Value,
    pub redirect_uri: String,
}

impl fmt::Debug for CodeArtsOAuthStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeArtsOAuthStart")
            .field("authorize_url", &self.authorize_url)
            .field("port", &self.port)
            .field("code_verifier", &"[REDACTED]")
            .field("ticket_id", &self.ticket_id)
            .field("dpop_private_key_jwk", &"[REDACTED]")
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

// ---------- ES256 DPoP P-256 JWK 生成与 JWT 签发 ----------

fn read_der_tlv(buf: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    if buf.len() < 2 {
        return Err(AppError::invalid("ASN.1 DER 长度不足"));
    }
    let tag = buf[0];
    let len_byte = buf[1];
    let (len, header_len) = if len_byte & 0x80 == 0 {
        (len_byte as usize, 2usize)
    } else {
        let num_bytes = (len_byte & 0x7f) as usize;
        if num_bytes == 0 || num_bytes > 4 || buf.len() < 2 + num_bytes {
            return Err(AppError::invalid("ASN.1 DER 长度编码无效"));
        }
        let mut len = 0usize;
        for &b in &buf[2..2 + num_bytes] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + num_bytes)
    };
    if buf.len() < header_len + len {
        return Err(AppError::invalid("ASN.1 DER 截断"));
    }
    Ok((
        tag,
        &buf[header_len..header_len + len],
        &buf[header_len + len..],
    ))
}

fn pad_to_32(raw: &[u8]) -> Result<[u8; 32]> {
    let trimmed = if raw.len() == 33 && raw[0] == 0 {
        &raw[1..]
    } else {
        raw
    };
    if trimmed.len() > 32 {
        return Err(AppError::invalid("P-256 标量/坐标超过 32 字节"));
    }
    let mut out = [0u8; 32];
    out[32 - trimmed.len()..].copy_from_slice(trimmed);
    Ok(out)
}

fn extract_p256_private_scalar_from_pkcs8(pkcs8_der: &[u8]) -> Result<[u8; 32]> {
    let (tag, seq, _) = read_der_tlv(pkcs8_der)?;
    if tag != 0x30 {
        return Err(AppError::invalid("PKCS#8 根节点不是 SEQUENCE"));
    }
    let (_, _, rest) = read_der_tlv(seq)?; // version INTEGER
    let (_, _, rest) = read_der_tlv(rest)?; // AlgorithmIdentifier SEQUENCE
    let (pk_tag, sec1, _) = read_der_tlv(rest)?; // privateKey OCTET STRING
    if pk_tag != 0x04 {
        return Err(AppError::invalid("PKCS#8 privateKey 不是 OCTET STRING"));
    }
    let (ec_tag, ec_seq, _) = read_der_tlv(sec1)?;
    if ec_tag != 0x30 {
        return Err(AppError::invalid("SEC1 ECPrivateKey 不是 SEQUENCE"));
    }
    let (_, _, ec_rest) = read_der_tlv(ec_seq)?; // version INTEGER
    let (d_tag, d_bytes, _) = read_der_tlv(ec_rest)?; // privateKey OCTET STRING
    if d_tag != 0x04 {
        return Err(AppError::invalid("SEC1 私钥标量不是 OCTET STRING"));
    }
    pad_to_32(d_bytes)
}

fn build_p256_pkcs8_v1_der(d: &[u8; 32], x: &[u8; 32], y: &[u8; 32]) -> Vec<u8> {
    let mut der = Vec::with_capacity(138);
    // SEQUENCE (135 bytes)
    der.extend_from_slice(&[0x30, 0x81, 0x87]);
    // INTEGER 0 (version v1)
    der.extend_from_slice(&[0x02, 0x01, 0x00]);
    // AlgorithmIdentifier SEQUENCE { id-ecPublicKey, prime256v1 }
    der.extend_from_slice(&[
        0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
        0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    ]);
    // OCTET STRING (109 bytes) -> SEC1 ECPrivateKey SEQUENCE (107 bytes)
    der.extend_from_slice(&[0x04, 0x6d, 0x30, 0x6b]);
    // INTEGER 1 (SEC1 version)
    der.extend_from_slice(&[0x02, 0x01, 0x01]);
    // privateKey OCTET STRING (32 bytes)
    der.extend_from_slice(&[0x04, 0x20]);
    der.extend_from_slice(d);
    // [1] EXPLICIT BIT STRING (66 bytes: 0x00 unused bits + 0x04 + x + y)
    der.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00, 0x04]);
    der.extend_from_slice(x);
    der.extend_from_slice(y);
    der
}

fn decode_jwk_coord(jwk: &Value, field: &str) -> Result<[u8; 32]> {
    let raw = jwk
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::invalid(format!("DPoP JWK 缺少 {field} 字段")))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(raw))
        .map_err(|e| AppError::invalid(format!("DPoP JWK {field} Base64URL 解码失败：{e}")))?;
    pad_to_32(&bytes)
}

/// 生成符合 RFC 7517 / RFC 9449 的 ES256 (P-256) DPoP 私钥 JWK。
pub fn generate_dpop_key_jwk() -> Result<Value> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .map_err(|_| AppError::invalid("生成 CodeArts ES256 DPoP 密钥失败"))?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| AppError::invalid("加载 CodeArts ES256 DPoP 密钥失败"))?;
    let pub_bytes = kp.public_key().as_ref();
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        return Err(AppError::invalid("生成的 P-256 公钥格式无效"));
    }
    let d = extract_p256_private_scalar_from_pkcs8(pkcs8.as_ref())?;
    let x = &pub_bytes[1..33];
    let y = &pub_bytes[33..65];
    Ok(json!({
        "kty": "EC",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(x),
        "y": URL_SAFE_NO_PAD.encode(y),
        "d": URL_SAFE_NO_PAD.encode(d),
    }))
}

/// 使用 P-256 私钥 JWK 签发 RFC 9449 `dpop+jwt`（ES256 JOSE 64 字节固定签名）。
pub fn build_dpop_proof(private_jwk: &Value, method: &str, htu: &str) -> Result<String> {
    let kty = private_jwk.get("kty").and_then(Value::as_str).unwrap_or("");
    let crv = private_jwk.get("crv").and_then(Value::as_str).unwrap_or("");
    if kty != "EC" || crv != "P-256" {
        return Err(AppError::invalid("DPoP JWK 必须是 EC P-256 密钥"));
    }
    let x = decode_jwk_coord(private_jwk, "x")?;
    let y = decode_jwk_coord(private_jwk, "y")?;
    let d = decode_jwk_coord(private_jwk, "d")?;

    let pkcs8_der = build_p256_pkcs8_v1_der(&d, &x, &y);
    let rng = SystemRandom::new();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8_der, &rng)
        .map_err(|_| AppError::invalid("DPoP P-256 私钥 JWK 无法加载"))?;

    let header = json!({
        "alg": "ES256",
        "typ": "dpop+jwt",
        "jwk": {
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(x),
            "y": URL_SAFE_NO_PAD.encode(y),
        }
    });
    let mut jti_raw = [0u8; 32];
    rand::rng().fill_bytes(&mut jti_raw);
    let payload = json!({
        "htm": method.trim().to_ascii_uppercase(),
        "htu": htu,
        "iat": now_unix_secs(),
        "jti": hex_lower(&jti_raw),
    });

    let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
    let signing_input = format!("{header_b64}.{payload_b64}");

    let sig = kp
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| AppError::invalid("DPoP ES256 签名失败"))?;
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    Ok(format!("{signing_input}.{sig_b64}"))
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
        .map_err(|e| AppError::network(format!("构造 CodeArts OAuth 客户端失败：{e}")))
}

/// 生成 CodeArts OAuth 2.0 + PKCE (SHA-256) + ES256 DPoP 登录启动参数。
pub fn prepare_oauth_login(port: u16) -> Result<CodeArtsOAuthStart> {
    let mut cv_raw = [0u8; 48];
    rand::rng().fill_bytes(&mut cv_raw);
    let code_verifier = URL_SAFE_NO_PAD.encode(cv_raw);
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));

    let mut ticket_raw = [0u8; 32];
    rand::rng().fill_bytes(&mut ticket_raw);
    let ticket_id = hex_lower(&ticket_raw);

    let dpop_private_key_jwk = generate_dpop_key_jwk()?;
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth/callback");
    let authorize_url = format!(
        "{PORTAL_AUTHORIZE_BASE}?theme=2&locale=zh-cn&uri_scheme={OAUTH_CLIENT_ID}&client_id={OAUTH_CLIENT_ID}&port={port}&code_challenge={code_challenge}&code_challenge_method=SHA-256&ticket_id={ticket_id}&plugin-name={LOGIN_PLUGIN_NAME}&plugin-version={LOGIN_PLUGIN_VERSION}"
    );

    Ok(CodeArtsOAuthStart {
        authorize_url,
        port,
        code_verifier,
        ticket_id,
        dpop_private_key_jwk,
        redirect_uri,
    })
}

fn parse_callback_query(callback_url: &str) -> Result<HashMap<String, String>> {
    let trimmed = callback_url.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid("CodeArts OAuth 回调地址为空"));
    }
    let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("http://127.0.0.1{trimmed}")
    } else if trimmed.starts_with('?') {
        format!("http://127.0.0.1/oauth/callback{trimmed}")
    } else {
        format!("http://127.0.0.1/oauth/callback?{trimmed}")
    };
    let parsed = reqwest::Url::parse(&normalized)
        .map_err(|e| AppError::invalid(format!("CodeArts OAuth 回调 URL 解析失败：{e}")))?;
    let mut map = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        map.insert(k.into_owned(), v.into_owned());
    }
    Ok(map)
}

/// 完成 CodeArts OAuth 2.0 回调换票：
/// - 若回调携带 `?code=...`：附带 ES256 `DPoP` 证明向华为云 STS `/v1/oauth2/tokens` 换取 AK/SK/STS + `refresh_token`，
///   并持久化 `code_verifier` 与 `dpop_private_key_jwk`；
/// - 若回调携带 `?secret=...`：调用 `snap-manager/v1/login/ticket` 拉取临时凭证。
pub async fn complete_oauth_callback(
    start: &CodeArtsOAuthStart,
    callback_url: &str,
    proxy_url: Option<&str>,
    sts_endpoint_override: Option<&str>,
) -> Result<CodeArtsCredentials> {
    let params = parse_callback_query(callback_url)?;
    let client = build_oauth_http_client(proxy_url)?;

    if let Some(code) = params
        .get("code")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sts_url = sts_endpoint_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(STS_TOKEN_ENDPOINT);
        let dpop = build_dpop_proof(&start.dpop_private_key_jwk, "POST", sts_url)?;
        let form = [
            ("client_id", OAUTH_CLIENT_ID),
            ("code", code),
            ("code_verifier", start.code_verifier.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", start.redirect_uri.as_str()),
        ];
        let resp = client
            .post(sts_url)
            .timeout(Duration::from_secs(30))
            .header("DPoP", dpop)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| AppError::network(format!("CodeArts STS OAuth 换票网络失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(AppError::upstream(format!(
                "CodeArts STS OAuth 换票失败（HTTP {status}）"
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::upstream(format!("CodeArts STS 响应不是合法 JSON：{e}")))?;
        let mut creds = parse_from_value(&v)
            .filter(CodeArtsCredentials::has_usable_auth)
            .ok_or_else(|| AppError::upstream("CodeArts STS 响应缺少有效的 AK/SK/STS 凭证"))?;
        if creds.expires_at.is_none() {
            let data = v
                .get("data")
                .or_else(|| v.get("result"))
                .filter(|n| n.is_object())
                .unwrap_or(&v);
            creds.expires_at = parse_expires_in_secs(data, &v);
        }
        creds.client_id = Some(OAUTH_CLIENT_ID.to_string());
        creds.code_verifier = Some(start.code_verifier.clone());
        creds.dpop_private_key_jwk = Some(start.dpop_private_key_jwk.clone());
        if creds.domain_id.is_none() {
            creds.domain_id = creds
                .refresh_token
                .as_deref()
                .and_then(extract_refresh_token_user_profile_identity);
        }
        return Ok(creds);
    }

    if let Some(secret) = params
        .get("secret")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        const TICKET_POLL_MAX_ATTEMPTS: usize = 15;
        let poll_delay = if cfg!(test) {
            Duration::from_millis(5)
        } else {
            Duration::from_secs(1)
        };
        let base_ticket_endpoint = sts_endpoint_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(TICKET_CREDENTIAL_ENDPOINT);
        let mut url = reqwest::Url::parse(base_ticket_endpoint)
            .map_err(|e| AppError::invalid(format!("CodeArts ticket 地址无效：{e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("ticket_id", &start.ticket_id);
            q.append_pair("secret", secret);
        }
        let mut last_err: Option<AppError> = None;
        for attempt in 0..TICKET_POLL_MAX_ATTEMPTS {
            let resp = client
                .get(url.clone())
                .timeout(Duration::from_secs(20))
                .header("Content-Type", "application/json;charset=UTF-8")
                .header("plugin-name", LOGIN_PLUGIN_NAME)
                .header("plugin-version", LOGIN_PLUGIN_VERSION)
                .send()
                .await
                .map_err(|e| AppError::network(format!("CodeArts ticket 凭证换取网络失败：{e}")))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if (200..300).contains(&status) {
                if !text.trim().is_empty() {
                    let v: Value = serde_json::from_str(&text).map_err(|e| {
                        AppError::upstream(format!("CodeArts ticket 响应不是合法 JSON：{e}"))
                    })?;
                    let data = v.get("result").filter(|n| n.is_object()).unwrap_or(&v);
                    if let Some(mut creds) = parse_from_value(data)
                        .or_else(|| parse_from_value(&v))
                        .filter(CodeArtsCredentials::has_usable_auth)
                    {
                        if creds.expires_at.is_none() {
                            creds.expires_at = parse_expires_in_secs(data, &v);
                        }
                        if creds.domain_id.is_none() {
                            creds.domain_id = creds
                                .refresh_token
                                .as_deref()
                                .and_then(extract_refresh_token_user_profile_identity);
                        }
                        return Ok(creds);
                    }
                }
                last_err = Some(AppError::upstream("CodeArts ticket 响应未包含有效凭证"));
            } else if status == 404 || status == 429 || status >= 500 {
                last_err = Some(AppError::upstream(format!(
                    "CodeArts ticket 凭证换取失败（HTTP {status}）"
                )));
            } else {
                return Err(AppError::upstream(format!(
                    "CodeArts ticket 凭证换取失败（HTTP {status}）"
                )));
            }
            if attempt + 1 < TICKET_POLL_MAX_ATTEMPTS {
                tokio::time::sleep(poll_delay).await;
            }
        }
        return Err(
            last_err.unwrap_or_else(|| AppError::upstream("CodeArts ticket 响应未包含有效凭证"))
        );
    }

    Err(AppError::invalid(
        "CodeArts OAuth 回调地址缺少 code 或 secret 参数",
    ))
}

#[derive(Deserialize)]
struct JsonCreds {
    #[serde(
        alias = "accessKey",
        alias = "ak",
        alias = "access_key_id",
        alias = "accessKeyId",
        alias = "access"
    )]
    access_key: Option<String>,
    #[serde(
        alias = "secretKey",
        alias = "sk",
        alias = "secret_access_key",
        alias = "secretAccessKey",
        alias = "secret"
    )]
    secret_key: Option<String>,
    #[serde(
        alias = "securityToken",
        alias = "sts_token",
        alias = "securitytoken",
        alias = "stsToken"
    )]
    security_token: Option<String>,
    #[serde(
        alias = "authToken",
        alias = "x_auth_token",
        alias = "access_token",
        alias = "accessToken"
    )]
    auth_token: Option<String>,
    #[serde(alias = "domainId", alias = "domainID", alias = "accountId")]
    domain_id: Option<String>,
    #[serde(alias = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(alias = "clientId", alias = "clientID")]
    client_id: Option<String>,
    #[serde(alias = "expiresAt", alias = "expired_at", alias = "expiredAt")]
    expires_at: Option<Value>,
    #[serde(alias = "codeVerifier")]
    code_verifier: Option<String>,
    #[serde(alias = "dpopPrivateKeyJwk")]
    dpop_private_key_jwk: Option<Value>,
}

fn parse_expires_in_secs(data: &Value, root: &Value) -> Option<i64> {
    data.get("expires_in")
        .or_else(|| data.get("expiresIn"))
        .or_else(|| root.get("expires_in"))
        .or_else(|| root.get("expiresIn"))
        .and_then(|val| {
            val.as_i64()
                .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
                .or_else(|| {
                    val.as_f64()
                        .filter(|f| f.is_finite())
                        .map(|f| f.round() as i64)
                })
                .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .filter(|&s| s > 0)
        .map(|s| now_unix_secs().saturating_add(s))
}

fn parse_expiry_unix_secs(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let raw = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            if raw <= 0 {
                return None;
            }
            Some(if raw > 10_000_000_000 {
                raw / 1000
            } else {
                raw
            })
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(raw) = t.parse::<i64>() {
                if raw > 0 {
                    return Some(if raw > 10_000_000_000 {
                        raw / 1000
                    } else {
                        raw
                    });
                }
            }
            time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                .ok()
                .map(|dt| dt.unix_timestamp())
        }
        _ => None,
    }
}

fn non_empty(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn pick_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn parse_from_value(v: &Value) -> Option<CodeArtsCredentials> {
    let obj = v.as_object()?;
    let nested = obj
        .get("credential")
        .or_else(|| obj.get("credentials"))
        .or_else(|| obj.get("sts"))
        .or_else(|| obj.get("session"))
        .and_then(Value::as_object);

    let pick =
        |keys: &[&str]| pick_str(obj, keys).or_else(|| nested.and_then(|sub| pick_str(sub, keys)));

    let access_key = pick(&[
        "access_key",
        "accessKey",
        "access_key_id",
        "accessKeyId",
        "ak",
        "access",
    ]);
    let secret_key = pick(&[
        "secret_key",
        "secretKey",
        "secret_access_key",
        "secretAccessKey",
        "sk",
        "secret",
    ]);
    let security_token = pick(&[
        "security_token",
        "securityToken",
        "securitytoken",
        "sts_token",
        "stsToken",
    ]);
    let auth_token = pick(&[
        "auth_token",
        "authToken",
        "x_auth_token",
        "access_token",
        "accessToken",
    ]);
    let domain_id = pick(&[
        "domain_id",
        "domainId",
        "domainID",
        "accountId",
        "account_id",
    ]);
    let refresh_token = pick(&["refresh_token", "refreshToken"]);
    let client_id = pick(&["client_id", "clientId", "clientID"]);
    let code_verifier = pick(&["code_verifier", "codeVerifier"]);
    let dpop_private_key_jwk = obj
        .get("dpop_private_key_jwk")
        .or_else(|| obj.get("dpopPrivateKeyJwk"))
        .or_else(|| {
            nested.and_then(|sub| {
                sub.get("dpop_private_key_jwk")
                    .or_else(|| sub.get("dpopPrivateKeyJwk"))
            })
        })
        .filter(|j| j.is_object())
        .cloned();
    let expires_at = [
        "expires_at",
        "expiresAt",
        "expired_at",
        "expiredAt",
        "expiration",
    ]
    .iter()
    .find_map(|k| {
        obj.get(*k)
            .or_else(|| nested.and_then(|sub| sub.get(*k)))
            .and_then(parse_expiry_unix_secs)
    });

    if access_key.is_none()
        && secret_key.is_none()
        && security_token.is_none()
        && auth_token.is_none()
        && domain_id.is_none()
        && refresh_token.is_none()
        && client_id.is_none()
    {
        return None;
    }

    Some(CodeArtsCredentials {
        access_key,
        secret_key,
        security_token,
        auth_token,
        domain_id,
        refresh_token,
        client_id,
        expires_at,
        code_verifier,
        dpop_private_key_jwk,
    })
}

impl CodeArtsCredentials {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                if let Some(creds) = parse_from_value(&val) {
                    return creds;
                }
            }
            if let Ok(parsed) = serde_json::from_str::<JsonCreds>(trimmed) {
                return Self {
                    access_key: non_empty(parsed.access_key),
                    secret_key: non_empty(parsed.secret_key),
                    security_token: non_empty(parsed.security_token),
                    auth_token: non_empty(parsed.auth_token),
                    domain_id: non_empty(parsed.domain_id),
                    refresh_token: non_empty(parsed.refresh_token),
                    client_id: non_empty(parsed.client_id),
                    expires_at: parsed.expires_at.as_ref().and_then(parse_expiry_unix_secs),
                    code_verifier: non_empty(parsed.code_verifier),
                    dpop_private_key_jwk: parsed.dpop_private_key_jwk.filter(|v| v.is_object()),
                };
            }
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() >= 2 && !parts[0].trim().is_empty() && !parts[1].trim().is_empty() {
            return Self {
                access_key: Some(parts[0].trim().to_string()),
                secret_key: Some(parts[1].trim().to_string()),
                security_token: parts
                    .get(2)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                auth_token: parts
                    .get(3)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                domain_id: None,
                refresh_token: None,
                client_id: None,
                expires_at: None,
                code_verifier: None,
                dpop_private_key_jwk: None,
            };
        }
        Self {
            access_key: None,
            secret_key: None,
            security_token: None,
            auth_token: if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            },
            domain_id: None,
            refresh_token: None,
            client_id: None,
            expires_at: None,
            code_verifier: None,
            dpop_private_key_jwk: None,
        }
    }

    pub fn has_usable_auth(&self) -> bool {
        (self.access_key.is_some() && self.secret_key.is_some()) || self.auth_token.is_some()
    }

    pub fn has_dpop_refresh_material(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .code_verifier
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            && self
                .dpop_private_key_jwk
                .as_ref()
                .is_some_and(Value::is_object)
    }

    pub fn can_refresh(&self) -> bool {
        self.has_dpop_refresh_material()
    }

    pub fn effective_expires_at(&self) -> Option<i64> {
        self.expires_at.or_else(|| {
            self.auth_token
                .as_deref()
                .and_then(crate::bundle_guard::extract_jwt_exp_unix)
        })
    }
}

/// 剥离 CodeArts `base_url` 末尾可能携带的版本路径后缀（`/api/v2`、`/api/v1`、`/v2`、`/v1`），
/// 还原为协议根地址，确保刷新接口与模型目录路径解析无误。
pub fn origin_root(base_url: &str) -> String {
    let mut s = base_url.trim().trim_end_matches('/');
    if s.is_empty() {
        return DEFAULT_BASE_URL.to_string();
    }
    let lower = s.to_ascii_lowercase();
    for suffix in ["/api/v2", "/api/v1", "/v2", "/v1"] {
        if lower.ends_with(suffix) {
            s = s[..s.len() - suffix.len()].trim_end_matches('/');
            break;
        }
    }
    if s.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        s.to_string()
    }
}

/// 清洗发往华为云 CodeArts 上游的 Chat Completions 请求体：
/// - 将 `messages[].role == "developer"` 重写为 `"system"`；
/// - 剔除上游不接受的 `"store"` 字段；
/// - 将 `max_tokens` 钳制在 `<= 131072`（缺省或无效时填充默认值 `65536`）。
pub fn sanitize_chat_body(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.remove("store");
    let clamped_max = match obj.get("max_tokens").and_then(Value::as_u64) {
        Some(n) if n > 0 => n.min(MAX_OUTPUT_TOKENS),
        _ => DEFAULT_MAX_OUTPUT_TOKENS,
    };
    obj.insert("max_tokens".into(), json!(clamped_max));
    if let Some(mct) = obj.get("max_completion_tokens").and_then(Value::as_u64) {
        if mct > MAX_OUTPUT_TOKENS {
            obj.insert("max_completion_tokens".into(), json!(MAX_OUTPUT_TOKENS));
        }
    }
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if let Some(m) = msg.as_object_mut() {
                if m.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.eq_ignore_ascii_case("developer"))
                {
                    m.insert("role".into(), Value::String("system".into()));
                }
            }
        }
    }
}

fn resolve_sts_refresh_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
    {
        if lower.contains("/v1/oauth2/tokens") {
            return trimmed.to_string();
        }
        return format!("{}/v1/oauth2/tokens", origin_root(trimmed));
    }
    STS_TOKEN_ENDPOINT.to_string()
}

/// 当 CodeArts 凭证携带 `refresh_token` + `code_verifier` + `dpop_private_key_jwk` 且进入到期窗口
/// （或收到 401/403/APIG.0602/STS 过期强制刷新）时，在按账号单飞锁内执行华为云 STS ES256 DPoP 刷新
/// 并将更新后的 AK/SK/STS/refresh_token（完整保留 `code_verifier` 与 `dpop_private_key_jwk`）原子写回 SQLite；
/// 遇到一次性 RT 并发冲突 `STS5.1806` 时等待 300ms 重读 SQLite 采纳外部轮换结果，失败绝不破坏原有密文。
pub async fn refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
    force: bool,
) -> Result<Option<String>> {
    let initial = CodeArtsCredentials::parse(raw_key);
    if !initial.can_refresh() {
        return Ok(None);
    }
    let now = now_unix_secs();
    let due = force
        || initial
            .effective_expires_at()
            .is_none_or(|exp| now.saturating_add(margin_secs) >= exp);
    if !due {
        return Ok(None);
    }

    let lock = async_lock_for("codearts", provider_id);
    let _guard = lock.lock().await;

    let latest_raw = secrets
        .get(&aetherhub_store::keys::key_provider_secret(provider_id))
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .unwrap_or_else(|| raw_key.to_string());
    let mut creds = CodeArtsCredentials::parse(&latest_raw);
    if !creds.can_refresh() {
        return Ok(None);
    }
    // 锁内重读：若并发进程/请求已完成一次性 RT 轮换（包括 force=true 并发触发 401/APIG.0602），
    // 直接采纳新凭证，防止二次消耗一次性 refresh_token 导致 STS5.1806！
    let cred_material_changed = creds.refresh_token != initial.refresh_token
        || creds.security_token != initial.security_token
        || creds.access_key != initial.access_key
        || creds.secret_key != initial.secret_key
        || creds.auth_token != initial.auth_token;
    if cred_material_changed
        && creds.has_usable_auth()
        && creds
            .effective_expires_at()
            .is_none_or(|exp| now_unix_secs().saturating_add(30) < exp)
    {
        return Ok(Some(latest_raw));
    }
    let now2 = now_unix_secs();
    if !force
        && creds
            .effective_expires_at()
            .is_some_and(|exp| now2.saturating_add(margin_secs) < exp)
    {
        return Ok(None);
    }

    let rt = creds
        .refresh_token
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AppError::invalid("CodeArts 凭证缺少 refresh_token"))?;
    let cv = creds
        .code_verifier
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            AppError::invalid(
                "CodeArts 凭证缺少 PKCE code_verifier，无法通过华为云 STS DPoP 刷新，请重新 OAuth 登录",
            )
        })?;
    let jwk = creds
        .dpop_private_key_jwk
        .clone()
        .filter(Value::is_object)
        .ok_or_else(|| {
            AppError::invalid(
                "CodeArts 凭证缺少 dpop_private_key_jwk，无法通过华为云 STS DPoP 刷新，请重新 OAuth 登录",
            )
        })?;
    let cid = creds
        .client_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| OAUTH_CLIENT_ID.to_string());

    let sts_url = resolve_sts_refresh_endpoint(base_url);
    let dpop = build_dpop_proof(&jwk, "POST", &sts_url)?;
    let client = crate::outbound::http_client_for_account(&format!("codearts:{provider_id}"));
    let form = [
        ("client_id", cid.as_str()),
        ("code_verifier", cv.as_str()),
        ("grant_type", "refresh_token"),
        ("refresh_token", rt.as_str()),
    ];

    let resp = client
        .post(&sts_url)
        .timeout(Duration::from_secs(20))
        .header("DPoP", dpop)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await
        .map_err(|e| AppError::network(format!("CodeArts STS DPoP 刷新网络失败：{e}")))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let lower_text = text.to_ascii_lowercase();
        let is_rt_used = text.contains("STS5.1806")
            || (status == 400
                && (lower_text.contains("has been used")
                    || lower_text.contains("invalid refresh token")));
        if is_rt_used {
            // 一次性 RT 被并发进程消耗：等待 300ms 重读 SQLite，若已出现外部轮换的新凭证则直接采纳
            tokio::time::sleep(Duration::from_millis(300)).await;
            if let Ok(Some(re_read_sec)) =
                secrets.get(&aetherhub_store::keys::key_provider_secret(provider_id))
            {
                let re_read_raw = re_read_sec.expose().to_string();
                let re_read_creds = CodeArtsCredentials::parse(&re_read_raw);
                if re_read_creds.has_usable_auth()
                    && (re_read_creds.refresh_token != creds.refresh_token
                        || re_read_creds.security_token != creds.security_token)
                {
                    return Ok(Some(re_read_raw));
                }
            }
        }
        return Err(AppError::upstream(format!(
            "CodeArts STS 刷新凭证失败（HTTP {status}）"
        )));
    }
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| AppError::upstream(format!("CodeArts STS 刷新响应 JSON 解析失败：{e}")))?;
    let data = v
        .get("data")
        .or_else(|| v.get("result"))
        .filter(|n| n.is_object())
        .unwrap_or(&v);

    let parsed_update = parse_from_value(data).or_else(|| parse_from_value(&v));
    let Some(upd) = parsed_update.filter(CodeArtsCredentials::has_usable_auth) else {
        return Err(AppError::upstream(
            "CodeArts STS 刷新响应未包含可用的 AK/SK/STS 或 auth_token",
        ));
    };

    if upd.access_key.is_some() {
        creds.access_key = upd.access_key;
    }
    if upd.secret_key.is_some() {
        creds.secret_key = upd.secret_key;
    }
    if upd.security_token.is_some() {
        creds.security_token = upd.security_token;
    }
    if upd.auth_token.is_some() {
        creds.auth_token = upd.auth_token;
    }
    if upd.domain_id.is_some() {
        creds.domain_id = upd.domain_id;
    }
    if upd.refresh_token.is_some() {
        creds.refresh_token = upd.refresh_token;
    }
    creds.client_id = upd.client_id.or(Some(cid));
    // 严格保留 PKCE code_verifier 与 DPoP 私钥 JWK
    creds.code_verifier = Some(cv);
    creds.dpop_private_key_jwk = Some(jwk);
    if creds.domain_id.is_none() {
        creds.domain_id = creds
            .refresh_token
            .as_deref()
            .and_then(extract_refresh_token_user_profile_identity);
    }
    creds.expires_at = upd.expires_at.or_else(|| parse_expires_in_secs(data, &v));

    let serialized = serde_json::to_string(&creds)?;
    super::persist_provider_secret(secrets, provider_id, &serialized)?;
    Ok(Some(serialized))
}

fn decode_jwt_payload_json(token: &str) -> Option<Value> {
    let payload_b64 = token.trim().split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn extract_refresh_token_user_profile_identity(refresh_token: &str) -> Option<String> {
    let payload = decode_jwt_payload_json(refresh_token)?;
    if let Some(up) = payload.get("user_profile") {
        let profile_val = match up {
            Value::Object(_) => Some(up.clone()),
            Value::String(s) => {
                let t = s.trim();
                if t.starts_with('{') {
                    serde_json::from_str::<Value>(t).ok()
                } else {
                    URL_SAFE_NO_PAD
                        .decode(t.trim_end_matches('='))
                        .or_else(|_| STANDARD.decode(t))
                        .or_else(|_| STANDARD_NO_PAD.decode(t.trim_end_matches('=')))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                }
            }
            _ => None,
        };
        if let Some(obj) = profile_val.as_ref().and_then(Value::as_object) {
            if let Some(id) = pick_str(
                obj,
                &[
                    "account_id",
                    "accountId",
                    "principal_id",
                    "principalId",
                    "account_name",
                    "accountName",
                    "domain_id",
                    "user_id",
                ],
            ) {
                return Some(id);
            }
        }
    }
    jwt_claim_identity(refresh_token)
}

/// 统一保活入口：当 CodeArts 具备 `refresh_token` + `client_id` 且进入到期窗口时自动刷新并写回 SQLite。
pub async fn keepalive_refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<bool> {
    Ok(
        refresh_if_due(provider_id, raw_key, base_url, secrets, margin_secs, false)
            .await?
            .is_some(),
    )
}

/// 提取华为云 CodeArts 稳定账号身份（`uid` / `user_id` / `domain_id` / `email` / JWT claim）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in ["uid", "user_id", "userId", "domain_id", "domainId", "email"] {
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
    let creds = CodeArtsCredentials::parse(trimmed);
    creds
        .domain_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            creds
                .refresh_token
                .as_deref()
                .and_then(extract_refresh_token_user_profile_identity)
        })
        .or_else(|| creds.auth_token.as_deref().and_then(jwt_claim_identity))
        .or_else(|| creds.security_token.as_deref().and_then(jwt_claim_identity))
}

fn can_resync_local_codearts(
    provider: &KeyProvider,
    current: &CodeArtsCredentials,
    local: &CodeArtsCredentials,
) -> bool {
    let cur_id = current
        .domain_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| current.auth_token.as_deref().and_then(jwt_claim_identity));
    let loc_id = local
        .domain_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| local.auth_token.as_deref().and_then(jwt_claim_identity));
    match (cur_id, loc_id) {
        (Some(cur_dom), Some(loc_dom)) => cur_dom.eq_ignore_ascii_case(&loc_dom),
        _ => provider.name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

fn find_local_plaintext_session() -> Option<CodeArtsCredentials> {
    let dir = find_local_data_dir()?;
    for path in candidate_session_files(&dir) {
        if path.is_file() {
            if let Some(creds) = extract_session_from_file(&path) {
                return Some(creds);
            }
        }
    }
    None
}

fn try_resync_local_codearts_with(
    local: &CodeArtsCredentials,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &CodeArtsCredentials,
) -> bool {
    if !can_resync_local_codearts(provider, current, local) || !local.has_usable_auth() {
        return false;
    }
    if local == current {
        return false;
    }
    let Ok(serialized) = serde_json::to_string(local) else {
        return false;
    };
    if secrets
        .get(&aetherhub_store::keys::key_provider_secret(&provider.id))
        .ok()
        .flatten()
        .is_some()
        && !provider_matches_local_identity(
            secrets,
            provider,
            &serialized,
            extract_account_identity,
        )
    {
        return false;
    }
    super::persist_provider_secret(secrets, &provider.id, &serialized).is_ok()
}

fn is_keepalive_auth_failure(provider_name: &str, status: u16, body: &str) -> bool {
    classify_codearts_error(provider_name, status, body).map_or(matches!(status, 401 | 403), |e| {
        e.kind == UpstreamKind::Auth
    })
}

/// 统一保活入口（兼容 OAuth 刷新与 STS/AK/SK 只读探活 + 安全本机 `HuaweiCloudSession.json` 热同步）：
/// - 含 `refresh_token` + `client_id`：按 `margin_secs` 触发 `refresh_if_due`；
/// - 仅含 STS / AK / SK：经账号级代理客户端发轻量只读 `GET /v1/model/builtin`（带 `build_models_headers`），
///   2xx 返回 `HeartbeatOk`；401/403 且 `auto_resync_local` 开启时，仅当默认本地号或 `domain_id` 匹配才热同步。
pub async fn keepalive_codearts(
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
                "CodeArts「{}」凭证为空",
                provider.name
            ))
        }
    };
    let creds = CodeArtsCredentials::parse(&raw_key);

    if creds.can_refresh() {
        match refresh_if_due(
            &provider.id,
            &raw_key,
            &provider.base_url,
            secrets,
            margin_secs,
            false,
        )
        .await
        {
            Ok(Some(_)) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok(None) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local {
                    if let Some(local) = find_local_plaintext_session() {
                        if try_resync_local_codearts_with(&local, secrets, provider, &creds) {
                            return super::PoolKeepaliveOutcome::ResyncedLocal;
                        }
                    }
                }
                return super::PoolKeepaliveOutcome::Skipped(format!("CodeArts 续期失败：{err}"));
            }
        }
    }

    if !creds.has_usable_auth() {
        return super::PoolKeepaliveOutcome::Skipped(format!(
            "CodeArts「{}」缺少可用的 AK/SK/STS 或 auth_token",
            provider.name
        ));
    }

    let eff_base = origin_root(&provider.base_url);
    let models_url = key_providers::endpoint(&eff_base, ApiFormat::Codearts, Endpoint::Models);
    let client = crate::outbound::http_client_for_account(&format!("codearts:{}", provider.id));
    let mut req = client.get(&models_url).timeout(Duration::from_secs(15));
    for (k, v) in build_models_headers(&models_url, &raw_key) {
        req = req.header(k, v);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "CodeArts「{}」探活网络失败：{err}",
                provider.name
            ))
        }
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();

    let auth_failed = is_keepalive_auth_failure(&provider.name, status, &body);

    if (200..300).contains(&status) && !auth_failed {
        return super::PoolKeepaliveOutcome::HeartbeatOk;
    }

    if auth_failed && auto_resync_local {
        if let Some(local) = find_local_plaintext_session() {
            if try_resync_local_codearts_with(&local, secrets, provider, &creds) {
                return super::PoolKeepaliveOutcome::ResyncedLocal;
            }
        }
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "CodeArts「{}」探活失败（HTTP {status}）",
        provider.name
    ))
}

/// 兼容旧调用方保留的福利模型判定函数；2026-10 起 `build_chat_headers` 不再附带 `maas_type: benefit`。
pub fn is_benefit_model(model: &str) -> bool {
    let m = model.trim();
    BENEFIT_MODELS.iter().any(|b| b.eq_ignore_ascii_case(m))
}

/// `glm-5.3` / `glm-5.3-flash` 在 CodeArts 上游对 `stream: false` 会直接返回 HTTP 400，必须强制走流式请求。
pub fn force_stream_required(model: &str) -> bool {
    let bare = bare_model(model);
    bare.eq_ignore_ascii_case("glm-5.3") || bare.eq_ignore_ascii_case("glm-5.3-flash")
}

/// 按凭证确定性生成 `ses_<16hex>` 会话标识（优先 `domain_id` → `access_key` → `raw_key`），
/// 防止每次请求随机生成新会话触发 CodeArts `TM.00001041` 3 并发会话限制。
pub fn deterministic_session_id(creds: &CodeArtsCredentials, raw_key: &str) -> String {
    let seed = creds
        .domain_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| creds.access_key.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| raw_key.trim());
    let digest = sha256_hex(seed.as_bytes());
    format!("ses_{}", &digest[..16])
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let h = Sha256::digest(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn canonical_uri(path: &str) -> String {
    let p = if path.is_empty() { "/" } else { path };
    let mut encoded = p.split('/').map(pct_encode).collect::<Vec<_>>().join("/");
    if !encoded.ends_with('/') {
        encoded.push('/');
    }
    encoded
}

fn canonical_query(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = raw
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", pct_encode(&k), pct_encode(&v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn utc_sdk_date_now() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    )
}

fn utc_rfc3339_now() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    )
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: String, overwrite: bool) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        if overwrite {
            *existing = value;
        }
    } else {
        headers.push((name.to_string(), value));
    }
}

/// 生成华为云 `SDK-HMAC-SHA256` 签名头集合（与 `@huaweicloud/huaweicloud-sdk-core` 逐字节对齐）。
///
/// CanonicalRequest 格式：
/// `{METHOD}\n{CanonicalURI(末尾含/)}\n{CanonicalQuery}\n{CanonicalHeaders(每行以\n结尾)}\n{SignedHeaders}\n{payloadHash}`
/// （`CanonicalHeaders` 与 `SignedHeaders` 之间保留一个空行）。
#[allow(clippy::too_many_arguments)]
pub fn sign_sdk_hmac_sha256(
    method: &str,
    url: &str,
    base_headers: &[(String, String)],
    body: &[u8],
    access_key: &str,
    secret_key: &str,
    security_token: Option<&str>,
    x_date: Option<&str>,
) -> Vec<(String, String)> {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .map(|u| match u.port() {
            Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
            None => u.host_str().unwrap_or("").to_string(),
        })
        .unwrap_or_default();
    let path = parsed.as_ref().map(|u| u.path()).unwrap_or("/");
    let query = parsed.as_ref().and_then(|u| u.query()).unwrap_or("");

    let date = x_date.map(str::to_string).unwrap_or_else(utc_sdk_date_now);
    let payload_hash = sha256_hex(body);

    let mut headers_map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in base_headers {
        let lower = k.to_ascii_lowercase();
        if lower == "authorization" {
            continue;
        }
        headers_map.insert(lower, v.trim().to_string());
    }
    headers_map.insert("x-sdk-date".into(), date.clone());
    headers_map.insert("host".into(), host);
    headers_map.insert("x-sdk-content-sha256".into(), payload_hash.clone());
    if let Some(st) = security_token.filter(|s| !s.is_empty()) {
        headers_map.insert("x-security-token".into(), st.to_string());
    }

    let mut canonical_headers = String::new();
    let mut signed_keys = Vec::with_capacity(headers_map.len());
    for (k, v) in &headers_map {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_keys.push(k.as_str());
    }
    let signed_headers = signed_keys.join(";");
    // canonical_headers 已以 `\n` 结尾，后接 `\n` 形成 CanonicalHeaders 与 SignedHeaders 间的空行。
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        canonical_uri(path),
        canonical_query(query),
        canonical_headers,
        signed_headers,
        payload_hash,
    );
    let string_to_sign = format!(
        "{SIGNING_ALGORITHM}\n{date}\n{}",
        sha256_hex(canonical_request.as_bytes()),
    );
    let sig = hex_lower(&hmac_sha256(
        secret_key.as_bytes(),
        string_to_sign.as_bytes(),
    ));
    let auth_header = format!(
        "{SIGNING_ALGORITHM} Access={access_key}, SignedHeaders={signed_headers}, Signature={sig}"
    );

    let mut out = vec![
        ("X-Sdk-Date".into(), date),
        ("X-Sdk-Content-Sha256".into(), payload_hash),
        ("Authorization".into(), auth_header),
    ];
    if let Some(st) = security_token.filter(|s| !s.is_empty()) {
        out.push(("X-Security-Token".into(), st.to_string()));
    }
    out
}

fn effective_model_name(model: &str, body: &[u8]) -> String {
    let trimmed = model.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("model").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// 判断 CodeArts 上游错误体是否为「需携带已签名 `maas_type: benefit` 头重试」的福利通道未注册错误
/// （例如 `002002009` / `"not registered"` / `"maas_type"`）。
pub fn is_benefit_registration_error(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('{')
        && serde_json::from_str::<Value>(trimmed)
            .ok()
            .is_some_and(|v| v.get("choices").is_some())
    {
        return false;
    }
    if trimmed.contains("002002009") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("not registered") || lower.contains("maas_type")
}

/// 为 CodeArts 聊天请求组装 Agent `26.9.902` 业务头并整体纳入 `SDK-HMAC-SHA256` 签名。
pub fn build_chat_headers(
    url: &str,
    raw_key: &str,
    model: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
) -> Vec<(String, String)> {
    build_signed_chat_headers_with_benefit(url, raw_key, model, extra_headers, body, false)
}

/// 为 CodeArts 聊天请求组装 Agent `26.9.902` 业务头并整体纳入 `SDK-HMAC-SHA256` 签名；
/// 当 `include_benefit == true` 时将 `maas_type: benefit` 纳入签名头（仅用于 `002002009` 单次兜底重试）。
pub fn build_signed_chat_headers_with_benefit(
    url: &str,
    raw_key: &str,
    model: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
    include_benefit: bool,
) -> Vec<(String, String)> {
    let creds = CodeArtsCredentials::parse(raw_key);
    let mut base = extra_headers.to_vec();

    let trace_id = Uuid::new_v4().simple().to_string();
    let span_id = Uuid::new_v4().simple().to_string()[..16].to_string();
    let snap_trace = format!("{trace_id}_{span_id}");
    let user_msg_id = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..24]);
    let session_id = deterministic_session_id(&creds, raw_key);
    let created_time = utc_rfc3339_now();
    let eff_model = effective_model_name(model, body);

    upsert_header(&mut base, "content-type", "application/json".into(), false);
    upsert_header(&mut base, "app-id", AGENT_APP_ID.into(), false);
    upsert_header(&mut base, "plugin-name", AGENT_PLUGIN_NAME.into(), false);
    upsert_header(&mut base, "plugin-version", AGENT_VERSION.into(), false);
    upsert_header(&mut base, "ide-name", AGENT_IDE_NAME.into(), false);
    upsert_header(&mut base, "ide-version", AGENT_VERSION.into(), false);
    upsert_header(
        &mut base,
        "x-ot-client-type",
        AGENT_CLIENT_TYPE.into(),
        false,
    );
    upsert_header(
        &mut base,
        "x-ot-client-version",
        AGENT_VERSION.into(),
        false,
    );
    upsert_header(&mut base, "x-ot-function", AGENT_FUNCTION.into(), false);
    upsert_header(&mut base, "x-ot-trace-id", trace_id, false);
    upsert_header(&mut base, "x-ot-span-id", span_id, false);
    upsert_header(&mut base, "x-snap-traceid", snap_trace, false);
    upsert_header(&mut base, "user-msg-id", user_msg_id, false);
    upsert_header(&mut base, "created-time", created_time, false);
    upsert_header(&mut base, "is_confidential", "false".into(), false);
    upsert_header(&mut base, "x-language", "zh-cn".into(), false);
    upsert_header(&mut base, "x-ot-parent-session-id", String::new(), false);
    upsert_header(&mut base, "x-ot-session-id", session_id.clone(), false);
    upsert_header(&mut base, "user-session-id", session_id, false);

    if !eff_model.is_empty() {
        upsert_header(&mut base, "model-id", eff_model.clone(), true);
        upsert_header(&mut base, "model-name", eff_model, true);
    }

    if let Some(ref at) = creds.auth_token {
        upsert_header(&mut base, "x-auth-token", at.clone(), false);
    }

    if include_benefit {
        upsert_header(&mut base, HEADER_MAAS_TYPE, MAAS_BENEFIT.into(), true);
    } else {
        // 2026-10 起默认严禁附带已退役的 `maas_type: benefit` 头；仅在 `002002009` 重试时显式开启。
        base.retain(|(k, _)| !k.eq_ignore_ascii_case(HEADER_MAAS_TYPE));
    }

    if let (Some(ak), Some(sk)) = (creds.access_key.as_deref(), creds.secret_key.as_deref()) {
        base.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization")
                && !k.eq_ignore_ascii_case("x-sdk-date")
                && !k.eq_ignore_ascii_case("x-sdk-content-sha256")
                && !k.eq_ignore_ascii_case("x-security-token")
        });
        let signed = sign_sdk_hmac_sha256(
            "POST",
            url,
            &base,
            body,
            ak,
            sk,
            creds.security_token.as_deref(),
            None,
        );
        base.extend(signed);
    } else if let Some(ref at) = creds.auth_token {
        upsert_header(&mut base, "Authorization", format!("Bearer {at}"), true);
    }
    base
}

/// 为 CodeArts `GET /v1/model/builtin` 组装签名头（含 `Agent-Type: PromptCenter`）。
pub fn build_models_headers(url: &str, raw_key: &str) -> Vec<(String, String)> {
    let creds = CodeArtsCredentials::parse(raw_key);
    let mut base = vec![
        ("Agent-Type".into(), "PromptCenter".into()),
        ("app-id".into(), AGENT_APP_ID.into()),
        ("plugin-name".into(), AGENT_PLUGIN_NAME.into()),
        ("plugin-version".into(), AGENT_VERSION.into()),
        ("ide-name".into(), AGENT_IDE_NAME.into()),
        ("ide-version".into(), AGENT_VERSION.into()),
        ("x-ot-client-type".into(), AGENT_CLIENT_TYPE.into()),
        ("x-ot-client-version".into(), AGENT_VERSION.into()),
        ("x-language".into(), "zh-cn".into()),
    ];
    if let Some(ref at) = creds.auth_token {
        base.push(("x-auth-token".into(), at.clone()));
    }

    if let (Some(ak), Some(sk)) = (creds.access_key.as_deref(), creds.secret_key.as_deref()) {
        let signed = sign_sdk_hmac_sha256(
            "GET",
            url,
            &base,
            b"",
            ak,
            sk,
            creds.security_token.as_deref(),
            None,
        );
        base.extend(signed);
    } else if let Some(ref at) = creds.auth_token {
        base.push(("Authorization".into(), format!("Bearer {at}")));
    }
    base
}

/// 解析 `GET /v1/model/builtin` 返回体里的 `builtinModels[].model_id`（跳过 `enable == false`）。
pub fn parse_builtin_models(body: &Value) -> Vec<String> {
    let arr = body
        .get("builtinModels")
        .and_then(Value::as_array)
        .or_else(|| {
            body.pointer("/data/builtinModels")
                .and_then(Value::as_array)
        })
        .or_else(|| {
            body.pointer("/result/builtinModels")
                .and_then(Value::as_array)
        });
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let enabled = item
            .get("enable")
            .and_then(Value::as_bool)
            .or_else(|| item.get("enabled").and_then(Value::as_bool))
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let Some(id) = item
            .get("model_id")
            .and_then(Value::as_str)
            .or_else(|| item.get("modelId").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(id))
        {
            out.push(id.to_string());
        }
    }
    out
}

/// 解析 `GET /api/v1/gateway/config`（`opengw.developer.huaweicloud.com`）返回的 `result.models[].model_id`
/// 作为额外模型目录来源（跳过 `enable == false` / `enabled == false` 并大小写不敏感去重）。
pub fn parse_gateway_config_models(v: &Value) -> Vec<String> {
    let arr = v
        .pointer("/result/models")
        .and_then(Value::as_array)
        .or_else(|| v.pointer("/data/models").and_then(Value::as_array))
        .or_else(|| v.get("models").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let enabled = item
            .get("enable")
            .and_then(Value::as_bool)
            .or_else(|| item.get("enabled").and_then(Value::as_bool))
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let Some(id) = item
            .get("model_id")
            .and_then(Value::as_str)
            .or_else(|| item.get("modelId").and_then(Value::as_str))
            .or_else(|| item.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(id))
        {
            out.push(id.to_string());
        }
    }
    out
}

fn is_normal_completion_payload(trimmed: &str, parsed: Option<&Value>) -> bool {
    if parsed.is_some_and(|v| v.get("choices").is_some()) {
        return true;
    }
    for line in trimmed.lines() {
        let Some(rest) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let candidate = rest.trim();
        if candidate.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                if v.get("choices").is_some() {
                    return true;
                }
            }
        }
    }
    false
}

fn trailing_http_status(error_code: &str) -> Option<u16> {
    let tail = error_code.rsplit('.').next()?;
    let n: u16 = tail.parse().ok()?;
    (400..=599).contains(&n).then_some(n)
}

/// 识别 CodeArts 上游错误（含 HTTP 200 JSON 业务错误 `{"error_code":"...","error_msg":"..."}`）。
///
/// - HTTP 200 且为正常聊天补全/SSE 响应（包含 `"choices"`）时直接返回 `None`，防止误杀账号；
/// - `TM.00001041`（3 并发会话上限）：按 `RateLimit` 429 + 30s 退避处理，绝不误杀账号；
/// - `APIG.0301` / `APIG.0303` / `STS5.1804` / `STS5.1806` / 401 / 403：按 `Auth` 401 处理；
/// - 其他 HTTP 200 业务错误码：提取尾段 `.NNN` 状态码（若合法）并正确阻断，不误判为空回复。
pub fn classify_codearts_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let now_ms = now_unix_ms();

    let trimmed = body.trim();
    let parsed: Option<Value> = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()
    } else {
        None
    };

    if status == 200 && is_normal_completion_payload(trimmed, parsed.as_ref()) {
        return None;
    }

    let error_code = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error_code")
                .and_then(Value::as_str)
                .or_else(|| v.get("errorCode").and_then(Value::as_str))
                .or_else(|| v.pointer("/error/code").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let error_msg = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error_msg")
                .and_then(Value::as_str)
                .or_else(|| v.get("errorMsg").and_then(Value::as_str))
                .or_else(|| v.get("message").and_then(Value::as_str))
                .or_else(|| v.pointer("/error/message").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let allow_raw_scan = status != 200;
    let has_code = |code: &str| {
        error_code.is_some_and(|c| c.eq_ignore_ascii_case(code))
            || (allow_raw_scan && body.contains(code))
    };

    if has_code("TM.00001041") {
        let detail = error_msg.unwrap_or("并发会话数超过上限（最多 3 个）");
        return Some(
            UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!(
                    "CodeArts「{name}」触发 TM.00001041（{detail}），已按 30s 软退避，保留账号可用"
                ),
            )
            .with_cursor_code("TM.00001041")
            .with_reset_at_ms(now_ms + CONCURRENT_SESSION_BACKOFF_SECS * 1000),
        );
    }

    if has_code("APIG.0101") {
        let detail = error_msg.unwrap_or("华为云网关路由瞬时抖动（APIG.0101）");
        return Some(
            UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!(
                    "CodeArts「{name}」触发瞬时路由错误 APIG.0101（{detail}），按可重试限流退避"
                ),
            )
            .with_cursor_code("APIG.0101")
            .with_reset_at_ms(now_ms + CONCURRENT_SESSION_BACKOFF_SECS * 1000),
        );
    }

    if has_code("TM.00001050")
        || error_code.is_some_and(|c| c.eq_ignore_ascii_case("4291"))
        || error_msg.is_some_and(|m| m.contains("积分已耗尽"))
        || (allow_raw_scan && body.contains("积分已耗尽"))
    {
        let code_str = error_code.unwrap_or("TM.00001050");
        let detail = error_msg.unwrap_or("积分已耗尽");
        return Some(
            UpstreamError::new(
                UpstreamKind::Quota,
                402,
                format!("CodeArts「{name}」额度/积分已耗尽（{code_str}：{detail}）"),
            )
            .with_cursor_code(code_str),
        );
    }

    // 非鉴权类业务码必须在通用的 HTTP 401/403 与尾段 `.401`/`.403` 判定前拦截，防止误杀健康账号！
    if has_code("InferHub.ModelArts.81003.401") || has_code("TM.000010051") {
        let code_str = error_code.unwrap_or(if body.contains("TM.000010051") {
            "TM.000010051"
        } else {
            "InferHub.ModelArts.81003.401"
        });
        let detail = error_msg.unwrap_or("当前模型不可用或无权调用");
        return Some(
            UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                404,
                format!("CodeArts「{name}」模型不可用（{code_str}：{detail}）"),
            )
            .with_cursor_code(code_str),
        );
    }

    if has_code("InferHub.ModelArts.81011.403") {
        let detail = error_msg.unwrap_or("请求被识别为非编程任务而拒绝");
        return Some(
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!(
                    "CodeArts「{name}」内容/场景拒绝（InferHub.ModelArts.81011.403：{detail}）"
                ),
            )
            .with_cursor_code("InferHub.ModelArts.81011.403"),
        );
    }

    let is_auth_code = [
        "APIG.0301",
        "APIG.0303",
        "APIG.0602",
        "STS5.1804",
        "STS5.1806",
    ]
    .iter()
    .any(|c| has_code(c));
    let tail_status = error_code.and_then(trailing_http_status);

    if is_auth_code || matches!(status, 401 | 403) || matches!(tail_status, Some(401 | 403)) {
        let code_str = error_code.unwrap_or(if status == 403 {
            "HTTP_403"
        } else {
            "HTTP_401"
        });
        let detail = error_msg.unwrap_or("AK/SK 或 STS 凭证无效/已过期");
        return Some(
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("CodeArts「{name}」鉴权失败（{code_str}：{detail}）"),
            )
            .with_cursor_code(code_str),
        );
    }

    if let Some(code) = error_code {
        let eff_status = tail_status.unwrap_or(if status >= 400 { status } else { 502 });
        let detail = error_msg.unwrap_or("上游返回业务错误");
        let kind = match eff_status {
            429 => UpstreamKind::RateLimit,
            402 => UpstreamKind::Quota,
            404 => UpstreamKind::ModelUnsupported,
            400 => UpstreamKind::BadRequest,
            _ if crate::error::is_context_overflow(detail) => UpstreamKind::BadRequest,
            _ => UpstreamKind::Upstream,
        };
        let mut err = UpstreamError::new(
            kind,
            eff_status,
            format!("CodeArts「{name}」返回业务错误（{code}：{detail}）"),
        )
        .with_cursor_code(code);
        if kind == UpstreamKind::RateLimit {
            err = err.with_reset_at_ms(now_ms + CONCURRENT_SESSION_BACKOFF_SECS * 1000);
        }
        return Some(err);
    }

    None
}

// ---------- 本机 CodeArts 客户端探测与一键导入 ----------

/// 本机华为云 CodeArts 客户端探测结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeArtsLocalProbe {
    pub present: bool,
    pub data_dir: Option<String>,
    pub session_path: Option<String>,
    pub has_plaintext_session: bool,
    pub encrypted_only: bool,
    pub message: String,
}

fn local_codearts_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = user_home_dir() {
        dirs.push(
            home.join("Library")
                .join("Application Support")
                .join("codearts-agent"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("codearts-agent"));
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            dirs.push(PathBuf::from(xdg).join("codearts-agent"));
        }
        if let Some(home) = user_home_dir() {
            dirs.push(home.join(".config").join("codearts-agent"));
        }
    }
    dirs
}

fn find_local_data_dir() -> Option<PathBuf> {
    local_codearts_data_dirs().into_iter().find(|p| p.is_dir())
}

fn candidate_session_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![
        dir.join("HuaweiCloudSession.json"),
        dir.join("huawei_cloud_session.json"),
        dir.join("session.json"),
        dir.join("auth.json"),
        dir.join("credentials.json"),
        dir.join("User").join("globalStorage").join("storage.json"),
    ];
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                && !out.contains(&p)
            {
                out.push(p);
            }
        }
    }
    out
}

fn extract_session_from_file(path: &Path) -> Option<CodeArtsCredentials> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    if let Some(creds) = parse_from_value(&val).filter(CodeArtsCredentials::has_usable_auth) {
        return Some(creds);
    }
    if let Some(obj) = val.as_object() {
        for (k, v) in obj {
            let lower = k.to_ascii_lowercase();
            if lower.contains("huaweicloudsession") || lower.contains("codearts") {
                if let Some(creds) =
                    parse_from_value(v).filter(CodeArtsCredentials::has_usable_auth)
                {
                    return Some(creds);
                }
                if let Some(s) = v.as_str() {
                    let parsed = CodeArtsCredentials::parse(s);
                    if parsed.has_usable_auth() {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

fn has_encrypted_session_artifacts(dir: &Path) -> bool {
    let markers = [
        dir.join("HuaweiCloudSession"),
        dir.join("HuaweiCloudSession.enc"),
        dir.join("HuaweiCloudSession.dat"),
        dir.join("Local Storage"),
        dir.join("User").join("globalStorage").join("state.vscdb"),
    ];
    markers.iter().any(|p| p.exists())
}

/// 只读探测本机 CodeArts Agent 数据目录与可用会话文件（不暴露明文密钥）。
pub fn probe_local_codearts() -> CodeArtsLocalProbe {
    let Some(dir) = find_local_data_dir() else {
        return CodeArtsLocalProbe {
            present: false,
            data_dir: None,
            session_path: None,
            has_plaintext_session: false,
            encrypted_only: false,
            message: "未检测到本机 CodeArts Agent 目录（请先安装并登录华为云 CodeArts，或手动粘贴 HuaweiCloudSession JSON / AK:SK:STS）".into(),
        };
    };
    let dir_str = dir.display().to_string();

    for path in candidate_session_files(&dir) {
        if path.is_file() && extract_session_from_file(&path).is_some() {
            return CodeArtsLocalProbe {
                present: true,
                data_dir: Some(dir_str),
                session_path: Some(path.display().to_string()),
                has_plaintext_session: true,
                encrypted_only: false,
                message: "已检测到本机华为云 CodeArts 明文会话文件，可一键同步接入".into(),
            };
        }
    }

    let encrypted = has_encrypted_session_artifacts(&dir);
    let message = if encrypted {
        "已检测到本机 CodeArts Agent 目录，但会话凭据受系统安全存储（Windows DPAPI / macOS Keychain）加密；请在客户端导出或粘贴 HuaweiCloudSession JSON（含 access_key_id / secret_access_key / securitytoken / domainId）手动导入".into()
    } else {
        "已检测到本机 CodeArts Agent 目录，但尚未发现登录态会话文件；请先在 CodeArts 中登录账号或直接粘贴 HuaweiCloudSession JSON".into()
    };
    CodeArtsLocalProbe {
        present: true,
        data_dir: Some(dir_str),
        session_path: None,
        has_plaintext_session: false,
        encrypted_only: encrypted,
        message,
    }
}

/// 从本机 CodeArts Agent 目录读取未加密的 `HuaweiCloudSession` JSON 并写入/更新号池账号。
pub fn import_local_codearts(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let dir = find_local_data_dir().ok_or_else(|| {
        AppError::invalid("未检测到本机华为云 CodeArts Agent 数据目录。").with_hint(
            "请先安装并登录 CodeArts，或在供应商弹窗中直接粘贴 HuaweiCloudSession JSON / AK:SK:STS。",
        )
    })?;

    let mut found: Option<CodeArtsCredentials> = None;
    for path in candidate_session_files(&dir) {
        if path.is_file() {
            if let Some(creds) = extract_session_from_file(&path) {
                found = Some(creds);
                break;
            }
        }
    }

    let creds = found.ok_or_else(|| {
        let hint = if has_encrypted_session_artifacts(&dir) {
            "本机 CodeArts 会话由系统安全存储（Windows DPAPI / macOS Keychain）加密。请导出明文 HuaweiCloudSession JSON（含 access_key_id、secret_access_key、securitytoken、domainId）或按 ak:sk:sts 格式粘贴导入。"
        } else {
            "请先在 CodeArts 客户端完成登录，或手动粘贴 HuaweiCloudSession JSON / AK:SK:STS 凭证。"
        };
        AppError::invalid("未在 CodeArts 数据目录中找到可直接读取的明文会话凭证。").with_hint(hint)
    })?;

    let api_key_json = serde_json::to_string(&creds)?;
    let identity = extract_account_identity(&api_key_json);
    let suffix = identity.as_deref().and_then(short_identity_suffix);
    upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE,
        DEFAULT_BASE_URL,
        ApiFormat::Codearts,
        api_key_json,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_colon_bare_and_huawei_session_credentials() {
        let j = CodeArtsCredentials::parse(
            r#"{"access_key":"AK1","secret_key":"SK1","security_token":"ST1","auth_token":"AT1","domain_id":"DOM1","refresh_token":"RT1","client_id":"CID1"}"#,
        );
        assert_eq!(j.access_key.as_deref(), Some("AK1"));
        assert_eq!(j.secret_key.as_deref(), Some("SK1"));
        assert_eq!(j.security_token.as_deref(), Some("ST1"));
        assert_eq!(j.auth_token.as_deref(), Some("AT1"));
        assert_eq!(j.domain_id.as_deref(), Some("DOM1"));
        assert_eq!(j.refresh_token.as_deref(), Some("RT1"));
        assert_eq!(j.client_id.as_deref(), Some("CID1"));

        let session = CodeArtsCredentials::parse(
            r#"{"access_key_id":"AK_H","secret_access_key":"SK_H","securitytoken":"STS_H","domainId":"DOM_H","refreshToken":"RT_H","clientId":"CID_H"}"#,
        );
        assert_eq!(session.access_key.as_deref(), Some("AK_H"));
        assert_eq!(session.secret_key.as_deref(), Some("SK_H"));
        assert_eq!(session.security_token.as_deref(), Some("STS_H"));
        assert_eq!(session.domain_id.as_deref(), Some("DOM_H"));
        assert_eq!(session.refresh_token.as_deref(), Some("RT_H"));
        assert_eq!(session.client_id.as_deref(), Some("CID_H"));

        let c = CodeArtsCredentials::parse("AK2:SK2:ST2:AT2");
        assert_eq!(c.access_key.as_deref(), Some("AK2"));
        assert_eq!(c.auth_token.as_deref(), Some("AT2"));

        let b = CodeArtsCredentials::parse("bare-token-only");
        assert!(b.access_key.is_none());
        assert_eq!(b.auth_token.as_deref(), Some("bare-token-only"));
    }

    #[test]
    fn sdk_hmac_sha256_produces_deterministic_huawei_signature() {
        let body = br#"{"model":"GLM-5.2","stream":true}"#;
        let base = vec![("content-type".into(), "application/json".into())];
        let signed = sign_sdk_hmac_sha256(
            "POST",
            "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions",
            &base,
            body,
            "AK_TEST_01",
            "SK_TEST_SECRET",
            Some("STS_TOKEN_01"),
            Some("20261201T080000Z"),
        );
        let auth = signed
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(auth.starts_with("SDK-HMAC-SHA256 Access=AK_TEST_01, SignedHeaders="));
        assert!(auth.contains("x-sdk-content-sha256;x-sdk-date;x-security-token"));
        assert!(auth.contains("Signature="));

        // 同一输入必须稳定产出完全一致的签名
        let signed2 = sign_sdk_hmac_sha256(
            "POST",
            "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions",
            &base,
            body,
            "AK_TEST_01",
            "SK_TEST_SECRET",
            Some("STS_TOKEN_01"),
            Some("20261201T080000Z"),
        );
        assert_eq!(signed, signed2);
    }

    #[test]
    fn chat_headers_drop_retired_maas_type_and_inject_agent_26_9_902_headers() {
        assert!(is_benefit_model("deepseek-v4-flash-0731"));
        assert!(!is_benefit_model("GLM-5.2"));
        assert!(force_stream_required("glm-5.3"));
        assert!(force_stream_required("glm-5.3-flash"));
        assert!(!force_stream_required("GLM-5.2"));

        let creds_a =
            r#"{"access_key_id":"AK1","secret_access_key":"SK1","domainId":"dom-fixed-1"}"#;
        let creds_a_rotated =
            r#"{"access_key_id":"AK_NEW","secret_access_key":"SK_NEW","domainId":"dom-fixed-1"}"#;
        let body = br#"{"model":"glm-5.3","stream":true}"#;

        let h1 = build_chat_headers(
            "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions",
            creds_a,
            "glm-5.3",
            &[],
            body,
        );
        let h2 = build_chat_headers(
            "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions",
            creds_a_rotated,
            "glm-5.3",
            &[],
            body,
        );

        fn find_header<'a>(hdrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
            hdrs.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        assert!(
            find_header(&h1, HEADER_MAAS_TYPE).is_none(),
            "2026-10 已退役的 maas_type 头不得再发送"
        );
        assert_eq!(find_header(&h1, "app-id"), Some("CodeAgent3.0"));
        assert_eq!(find_header(&h1, "plugin-name"), Some("codemate_vscode"));
        assert_eq!(find_header(&h1, "plugin-version"), Some("26.9.902"));
        assert_eq!(find_header(&h1, "ide-name"), Some("VSCode"));
        assert_eq!(find_header(&h1, "ide-version"), Some("26.9.902"));
        assert_eq!(find_header(&h1, "x-ot-client-type"), Some("IDE"));
        assert_eq!(find_header(&h1, "x-ot-client-version"), Some("26.9.902"));
        assert_eq!(find_header(&h1, "x-ot-function"), Some("agent-general"));
        assert_eq!(find_header(&h1, "is_confidential"), Some("false"));
        assert_eq!(find_header(&h1, "x-language"), Some("zh-cn"));
        assert_eq!(find_header(&h1, "x-ot-parent-session-id"), Some(""));
        assert_eq!(find_header(&h1, "model-id"), Some("glm-5.3"));
        assert_eq!(find_header(&h1, "model-name"), Some("glm-5.3"));

        let ses1 = find_header(&h1, "x-ot-session-id").unwrap();
        let ses2 = find_header(&h2, "x-ot-session-id").unwrap();
        assert!(ses1.starts_with("ses_") && ses1.len() == 20);
        assert_eq!(ses1, find_header(&h1, "user-session-id").unwrap());
        assert_eq!(
            ses1, ses2,
            "同一 domainId 在 STS 轮换后应保持相同确定性 session_id"
        );

        let auth = find_header(&h1, "Authorization").unwrap();
        assert!(auth.contains("app-id"));
        assert!(auth.contains("model-id"));
        assert!(auth.contains("model-name"));
        assert!(auth.contains("x-ot-session-id"));
        assert!(auth.contains("user-session-id"));
    }

    #[test]
    fn models_headers_include_prompt_center_and_signature() {
        let headers = build_models_headers(
            "https://snap-access.cn-north-4.myhuaweicloud.com/v1/model/builtin",
            "AK1:SK1:STS1",
        );
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Agent-Type"), Some("PromptCenter"));
        let auth = get("Authorization").unwrap();
        assert!(auth.starts_with("SDK-HMAC-SHA256 Access=AK1"));
        assert!(auth.contains("agent-type"));
        assert_eq!(get("X-Security-Token"), Some("STS1"));
    }

    #[test]
    fn parses_builtin_models_and_skips_disabled() {
        let payload = serde_json::json!({
            "builtinModels": [
                {"model_id": "glm-5.3", "enable": true},
                {"model_id": "retired-model", "enable": false},
                {"model_id": "GLM-5.2"},
                {"model_id": "glm-5.3", "enable": true}
            ]
        });
        assert_eq!(
            parse_builtin_models(&payload),
            vec!["glm-5.3".to_string(), "GLM-5.2".to_string()]
        );
    }

    #[test]
    fn classifies_tm_1041_auth_and_http_200_business_errors() {
        let rl = classify_codearts_error(
            "ca-1",
            200,
            r#"{"error_code":"TM.00001041","error_msg":"concurrent session limit exceeded"}"#,
        )
        .unwrap();
        assert_eq!(rl.kind, UpstreamKind::RateLimit);
        assert_eq!(rl.status, 429);
        assert_eq!(rl.cursor_code.as_deref(), Some("TM.00001041"));
        assert!(rl.reset_at_ms.is_some());

        for code in ["APIG.0301", "APIG.0303", "STS5.1804", "STS5.1806"] {
            let body = format!(r#"{{"error_code":"{code}","error_msg":"expired"}}"#);
            let err = classify_codearts_error("ca-1", 401, &body).unwrap();
            assert_eq!(err.kind, UpstreamKind::Auth);
            assert_eq!(err.status, 401);
        }

        let biz200 = classify_codearts_error(
            "ca-1",
            200,
            r#"{"error_code":"MOD.400","error_msg":"invalid parameter"}"#,
        )
        .unwrap();
        assert_eq!(biz200.kind, UpstreamKind::BadRequest);
        assert_eq!(biz200.status, 400);

        // 正常 200 完成体（即使正文提及 APIG.0301 / STS5.1804 / TM.00001041）绝不应被误判为错误
        assert!(classify_codearts_error(
            "ca-1",
            200,
            r#"{"choices":[{"message":{"content":"ok STS5.1804 APIG.0301 TM.00001041"}}]}"#,
        )
        .is_none());
        assert!(classify_codearts_error(
            "ca-1",
            200,
            "data: {\"choices\":[{\"delta\":{\"content\":\"APIG.0301 STS5.1804\"}}]}\n\n",
        )
        .is_none());
    }

    #[test]
    fn origin_root_strips_version_suffixes_and_sanitizes_body_and_gateway_models() {
        assert_eq!(
            origin_root("https://snap-access.cn-north-4.myhuaweicloud.com/api/v2"),
            "https://snap-access.cn-north-4.myhuaweicloud.com"
        );
        assert_eq!(
            origin_root("https://snap-access.cn-north-4.myhuaweicloud.com/api/v1/"),
            "https://snap-access.cn-north-4.myhuaweicloud.com"
        );
        assert_eq!(
            origin_root("https://snap-access.cn-north-4.myhuaweicloud.com/v2"),
            "https://snap-access.cn-north-4.myhuaweicloud.com"
        );
        assert_eq!(
            origin_root("https://snap-access.cn-north-4.myhuaweicloud.com/v1"),
            "https://snap-access.cn-north-4.myhuaweicloud.com"
        );
        assert_eq!(origin_root(""), DEFAULT_BASE_URL);

        let mut body = json!({
            "model": "glm-5.3-flash",
            "store": true,
            "messages": [
                { "role": "developer", "content": "rules" },
                { "role": "user", "content": "hello" }
            ]
        });
        sanitize_chat_body(&mut body);
        assert!(body.get("store").is_none());
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");

        let gw = json!({
            "result": {
                "models": [
                    { "model_id": "glm-5.3-flash", "enable": true },
                    { "model_id": "disabled-m", "enable": false },
                    { "model_id": "openpangu-2.0-pro" },
                    { "model_id": "GLM-5.3-FLASH" }
                ]
            }
        });
        assert_eq!(
            parse_gateway_config_models(&gw),
            vec!["glm-5.3-flash".to_string(), "openpangu-2.0-pro".to_string()]
        );
    }

    #[tokio::test]
    async fn codearts_refresh_if_due_skips_when_not_expiring_or_missing_refresh_fields() {
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);

        let no_rt = r#"{"access_key":"AK1","secret_key":"SK1"}"#;
        assert!(!CodeArtsCredentials::parse(no_rt).can_refresh());
        assert!(
            !keepalive_refresh_if_due("ca-1", no_rt, DEFAULT_BASE_URL, &secrets, 300)
                .await
                .unwrap()
        );

        // 仅含 refresh_token + client_id（缺 DPoP 私钥或 PKCE code_verifier）不得宣称可刷新
        let non_dpop = r#"{"access_key":"AK1","secret_key":"SK1","refresh_token":"RT1","client_id":"CID1","expires_at":4102444800}"#;
        let parsed_non_dpop = CodeArtsCredentials::parse(non_dpop);
        assert!(!parsed_non_dpop.can_refresh());
        assert!(
            !keepalive_refresh_if_due("ca-2", non_dpop, DEFAULT_BASE_URL, &secrets, 300)
                .await
                .unwrap()
        );

        // 完整 DPoP 材料 + 远期 expires_at：can_refresh == true 但未到期不刷新
        let dpop_jwk = generate_dpop_key_jwk().unwrap();
        let future_dpop = json!({
            "access_key": "AK1",
            "secret_key": "SK1",
            "refresh_token": "RT1",
            "client_id": "codearts-agent",
            "code_verifier": "verifier_123",
            "dpop_private_key_jwk": dpop_jwk,
            "expires_at": 4_102_444_800i64,
        })
        .to_string();
        let parsed_dpop = CodeArtsCredentials::parse(&future_dpop);
        assert!(parsed_dpop.can_refresh());
        assert_eq!(parsed_dpop.effective_expires_at(), Some(4_102_444_800));
        assert!(
            !keepalive_refresh_if_due("ca-3", &future_dpop, DEFAULT_BASE_URL, &secrets, 300)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn keepalive_codearts_sts_heartbeat_and_safe_local_resync_guard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for status_line in ["HTTP/1.1 200 OK", "HTTP/1.1 401 Unauthorized"] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = if status_line.contains("200") {
                    r#"{"builtinModels":[{"model_id":"glm-5.3","enable":true}]}"#
                } else {
                    r#"{"error_code":"STS5.1804","error_msg":"expired"}"#
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let prov = KeyProvider {
            id: "ca-hb-1".into(),
            name: "CodeArts-STS".into(),
            website: None,
            base_url: format!("http://{addr}"),
            api_format: ApiFormat::Codearts,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        super::super::persist_provider_secret(
            &secrets,
            &prov.id,
            r#"{"access_key":"AK1","secret_key":"SK1","security_token":"STS1","domain_id":"dom-1"}"#,
        )
        .unwrap();

        let ok_out = keepalive_codearts(&db, &secrets, &prov, 600, false).await;
        assert_eq!(ok_out, super::super::PoolKeepaliveOutcome::HeartbeatOk);

        let err_out = keepalive_codearts(&db, &secrets, &prov, 600, false).await;
        assert!(matches!(
            err_out,
            super::super::PoolKeepaliveOutcome::Skipped(_)
        ));

        server.await.unwrap();

        // 多账号防覆盖护栏测试
        let local = CodeArtsCredentials::parse(
            r#"{"access_key":"AK_NEW","secret_key":"SK_NEW","domain_id":"dom-local"}"#,
        );
        let cur_other = CodeArtsCredentials::parse(
            r#"{"access_key":"AK_OLD","secret_key":"SK_OLD","domain_id":"dom-other"}"#,
        );
        let cur_same = CodeArtsCredentials::parse(
            r#"{"access_key":"AK_OLD","secret_key":"SK_OLD","domain_id":"dom-local"}"#,
        );
        assert!(!can_resync_local_codearts(&prov, &cur_other, &local));
        assert!(can_resync_local_codearts(&prov, &cur_same, &local));
        let local_prov = KeyProvider {
            name: LOCAL_PROVIDER_NAME.into(),
            ..prov
        };
        assert!(!can_resync_local_codearts(&local_prov, &cur_other, &local));
        let cur_no_dom =
            CodeArtsCredentials::parse(r#"{"access_key":"AK_OLD","secret_key":"SK_OLD"}"#);
        assert!(can_resync_local_codearts(&local_prov, &cur_no_dom, &local));
    }

    #[test]
    fn dpop_es256_jwt_generation_verifies_and_prepare_oauth_login_matches_portal_spec() {
        use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

        let start = prepare_oauth_login(18888).unwrap();
        assert_eq!(start.port, 18888);
        assert_eq!(start.redirect_uri, "http://127.0.0.1:18888/oauth/callback");
        assert!(start.authorize_url.starts_with(
            "https://codearts.huaweicloud.com/portal/authorize?theme=2&locale=zh-cn&uri_scheme=codearts-agent&client_id=codearts-agent&port=18888&code_challenge="
        ));
        assert!(start
            .authorize_url
            .contains("&code_challenge_method=SHA-256&ticket_id="));
        assert!(start
            .authorize_url
            .ends_with("&plugin-name=snap_AIIDE&plugin-version=5.2.0"));

        let proof = build_dpop_proof(&start.dpop_private_key_jwk, "POST", STS_TOKEN_ENDPOINT)
            .expect("ES256 DPoP JWT must sign cleanly");
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);

        let hdr: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(hdr["alg"], "ES256");
        assert_eq!(hdr["typ"], "dpop+jwt");
        assert_eq!(hdr["jwk"]["kty"], "EC");
        assert_eq!(hdr["jwk"]["crv"], "P-256");
        assert!(
            hdr["jwk"].get("d").is_none(),
            "DPoP header jwk must only contain public key"
        );

        let payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], STS_TOKEN_ENDPOINT);
        assert!(payload["iat"].as_i64().unwrap() > 0);
        assert_eq!(payload["jti"].as_str().unwrap().len(), 64);

        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(
            sig.len(),
            64,
            "ES256 JOSE signature must be 64 bytes (r || s)"
        );

        let x = URL_SAFE_NO_PAD
            .decode(hdr["jwk"]["x"].as_str().unwrap())
            .unwrap();
        let y = URL_SAFE_NO_PAD
            .decode(hdr["jwk"]["y"].as_str().unwrap())
            .unwrap();
        let mut pub_uncompressed = vec![0x04u8];
        pub_uncompressed.extend_from_slice(&x);
        pub_uncompressed.extend_from_slice(&y);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &pub_uncompressed)
            .verify(signing_input.as_bytes(), &sig)
            .expect("DPoP ES256 signature must verify with embedded public JWK");
    }

    #[test]
    fn classifies_apig_0602_81003_81011_apig_0101_tm_1050_and_clamps_max_tokens_and_extracts_rt_profile(
    ) {
        // APIG.0602 on HTTP 400 -> Auth (401), NEVER BadRequest
        let apig_0602 = classify_codearts_error(
            "ca-1",
            400,
            r#"{"error_code":"APIG.0602","error_msg":"the security token has expired"}"#,
        )
        .unwrap();
        assert_eq!(apig_0602.kind, UpstreamKind::Auth);
        assert_eq!(apig_0602.status, 401);

        // InferHub.ModelArts.81003.401 & TM.000010051 -> NOT Auth (ModelUnsupported)
        let e81003 = classify_codearts_error(
            "ca-1",
            401,
            r#"{"error_code":"InferHub.ModelArts.81003.401","error_msg":"model not allowed"}"#,
        )
        .unwrap();
        assert_ne!(e81003.kind, UpstreamKind::Auth);
        assert_eq!(e81003.kind, UpstreamKind::ModelUnsupported);

        let e10051 = classify_codearts_error(
            "ca-1",
            401,
            r#"{"error_code":"TM.000010051","error_msg":"model unavailable"}"#,
        )
        .unwrap();
        assert_ne!(e10051.kind, UpstreamKind::Auth);
        assert_eq!(e10051.kind, UpstreamKind::ModelUnsupported);

        // InferHub.ModelArts.81011.403 -> BadRequest (NOT Auth)
        let e81011 = classify_codearts_error(
            "ca-1",
            403,
            r#"{"error_code":"InferHub.ModelArts.81011.403","error_msg":"non-coding request rejected"}"#,
        )
        .unwrap();
        assert_ne!(e81011.kind, UpstreamKind::Auth);
        assert_eq!(e81011.kind, UpstreamKind::BadRequest);

        // APIG.0101 -> RateLimit (retryable)
        let e0101 = classify_codearts_error(
            "ca-1",
            404,
            r#"{"error_code":"APIG.0101","error_msg":"API does not exist"}"#,
        )
        .unwrap();
        assert_eq!(e0101.kind, UpstreamKind::RateLimit);
        assert_eq!(e0101.status, 429);
        assert!(e0101.reset_at_ms.is_some());

        // TM.00001050 / 4291 -> Quota (402)
        let e1050 = classify_codearts_error(
            "ca-1",
            429,
            r#"{"error_code":"TM.00001050","error_msg":"积分已耗尽"}"#,
        )
        .unwrap();
        assert_eq!(e1050.kind, UpstreamKind::Quota);
        assert_eq!(e1050.status, 402);

        let e4291 = classify_codearts_error(
            "ca-1",
            400,
            r#"{"error_code":"4291","error_msg":"积分已耗尽"}"#,
        )
        .unwrap();
        assert_eq!(e4291.kind, UpstreamKind::Quota);
        assert_eq!(e4291.status, 402);

        // max_tokens clamp <= 131072 (default 65536)
        let mut high = json!({ "model": "glm-5.3", "max_tokens": 500000, "messages": [] });
        sanitize_chat_body(&mut high);
        assert_eq!(high["max_tokens"], 131072);

        let mut missing = json!({ "model": "glm-5.3", "messages": [] });
        sanitize_chat_body(&mut missing);
        assert_eq!(missing["max_tokens"], 65536);

        // refresh_token JWT user_profile base64 JSON identity extraction
        let profile_b64 = STANDARD.encode(
            r#"{"account_id":"acct-hw-8899","principal_id":"prin-1","account_name":"alice"}"#,
        );
        let jwt_payload = URL_SAFE_NO_PAD
            .encode(json!({ "exp": 4_102_444_800i64, "user_profile": profile_b64 }).to_string());
        let rt_jwt = format!("eyJhbGciOiJSUzI1NiJ9.{jwt_payload}.sig");
        let cred_json = json!({
            "access_key": "AK1",
            "secret_key": "SK1",
            "refresh_token": rt_jwt,
        })
        .to_string();
        assert_eq!(
            extract_account_identity(&cred_json).as_deref(),
            Some("acct-hw-8899")
        );
    }

    #[tokio::test]
    async fn complete_oauth_callback_and_dpop_sts_refresh_and_1806_adoption() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1) authorization_code -> STS 200
            // 2) refresh_token -> STS 200
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                let lower = req_str.to_ascii_lowercase();
                assert!(
                    lower.contains("dpop: "),
                    "STS request must include DPoP header"
                );
                let body = if step == 0 {
                    assert!(req_str.contains("grant_type=authorization_code"));
                    assert!(req_str.contains("code=hw_code_123"));
                    r#"{"credentials":{"access_key_id":"AK_OAUTH_1","secret_access_key":"SK_OAUTH_1","security_token":"STS_OAUTH_1","expiration":"2020-01-01T00:00:00Z"},"refresh_token":"RT_OAUTH_1"}"#
                } else {
                    assert!(req_str.contains("grant_type=refresh_token"));
                    assert!(req_str.contains("refresh_token=RT_OAUTH_1"));
                    r#"{"credentials":{"access_key_id":"AK_OAUTH_2","secret_access_key":"SK_OAUTH_2","security_token":"STS_OAUTH_2","expiration":"2099-01-01T00:00:00Z"},"refresh_token":"RT_OAUTH_2"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let start = prepare_oauth_login(18888).unwrap();
        let sts_url = format!("http://{addr}/v1/oauth2/tokens");
        let creds = complete_oauth_callback(
            &start,
            "http://127.0.0.1:18888/oauth/callback?code=hw_code_123",
            None,
            Some(&sts_url),
        )
        .await
        .unwrap();
        assert_eq!(creds.access_key.as_deref(), Some("AK_OAUTH_1"));
        assert_eq!(creds.refresh_token.as_deref(), Some("RT_OAUTH_1"));
        assert_eq!(
            creds.code_verifier.as_deref(),
            Some(start.code_verifier.as_str())
        );
        assert!(creds.dpop_private_key_jwk.is_some());

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let initial_raw = serde_json::to_string(&creds).unwrap();
        super::super::persist_provider_secret(&secrets, "ca-oauth-1", &initial_raw).unwrap();

        let refreshed_raw = refresh_if_due(
            "ca-oauth-1",
            &initial_raw,
            &format!("http://{addr}"),
            &secrets,
            300,
            true,
        )
        .await
        .unwrap()
        .expect("DPoP STS refresh must succeed");
        let refreshed = CodeArtsCredentials::parse(&refreshed_raw);
        assert_eq!(refreshed.access_key.as_deref(), Some("AK_OAUTH_2"));
        assert_eq!(refreshed.refresh_token.as_deref(), Some("RT_OAUTH_2"));
        assert_eq!(
            refreshed.code_verifier.as_deref(),
            Some(start.code_verifier.as_str())
        );
        assert!(refreshed.dpop_private_key_jwk.is_some());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn force_refresh_adopts_concurrent_sqlite_rotation_without_double_burning_rt() {
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let jwk = generate_dpop_key_jwk().unwrap();

        let stale_initial = json!({
            "access_key": "AK_OLD",
            "secret_key": "SK_OLD",
            "security_token": "STS_OLD",
            "refresh_token": "RT_OLD",
            "client_id": OAUTH_CLIENT_ID,
            "code_verifier": "cv_concurrent",
            "dpop_private_key_jwk": jwk,
            "expires_at": 1_500_000_000i64,
        })
        .to_string();

        let already_rotated = json!({
            "access_key": "AK_NEW",
            "secret_key": "SK_NEW",
            "security_token": "STS_NEW",
            "refresh_token": "RT_NEW",
            "client_id": OAUTH_CLIENT_ID,
            "code_verifier": "cv_concurrent",
            "dpop_private_key_jwk": jwk,
            "expires_at": 4_102_444_800i64,
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, "ca-conc-1", &already_rotated).unwrap();

        // force=true 且传入一个不可达端口：若未采纳 SQLite 并发轮换就会发起网络请求并失败；
        // 正确行为是直接采纳 SQLite 中已轮换的新凭证，绝不二次消耗一次性 RT！
        let adopted = refresh_if_due(
            "ca-conc-1",
            &stale_initial,
            "http://127.0.0.1:1",
            &secrets,
            300,
            true,
        )
        .await
        .unwrap()
        .expect("must adopt concurrent rotated credentials even when force=true");
        let parsed = CodeArtsCredentials::parse(&adopted);
        assert_eq!(parsed.refresh_token.as_deref(), Some("RT_NEW"));
        assert_eq!(parsed.security_token.as_deref(), Some("STS_NEW"));
    }

    #[tokio::test]
    async fn missing_expires_at_with_dpop_material_is_due_and_refreshes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("grant_type=refresh_token"));
            assert!(req.contains("refresh_token=RT_UNKNOWN_EXP"));
            let body = r#"{"credentials":{"access_key_id":"AK_FRESH","secret_access_key":"SK_FRESH","security_token":"STS_FRESH","expiration":"2099-01-01T00:00:00Z"},"refresh_token":"RT_FRESH"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let jwk = generate_dpop_key_jwk().unwrap();
        let unknown_exp = json!({
            "access_key": "AK_1",
            "secret_key": "SK_1",
            "security_token": "STS_1",
            "refresh_token": "RT_UNKNOWN_EXP",
            "client_id": OAUTH_CLIENT_ID,
            "code_verifier": "cv_unknown_exp",
            "dpop_private_key_jwk": jwk,
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, "ca-noexp-1", &unknown_exp).unwrap();

        let refreshed = refresh_if_due(
            "ca-noexp-1",
            &unknown_exp,
            &format!("http://{addr}"),
            &secrets,
            300,
            false,
        )
        .await
        .unwrap()
        .expect("missing expires_at with DPoP material must be treated as due");
        let parsed = CodeArtsCredentials::parse(&refreshed);
        assert_eq!(parsed.access_key.as_deref(), Some("AK_FRESH"));
        assert_eq!(parsed.refresh_token.as_deref(), Some("RT_FRESH"));
        assert!(parsed.expires_at.is_some());

        server.await.unwrap();
    }

    #[test]
    fn keepalive_auth_check_distinguishes_non_auth_401_403_and_benefit_helpers_work() {
        // P1-2: 81003.401 / 81011.403 不得被误判为鉴权失败
        assert!(!is_keepalive_auth_failure(
            "ca-1",
            401,
            r#"{"error_code":"InferHub.ModelArts.81003.401","error_msg":"model not allowed"}"#
        ));
        assert!(!is_keepalive_auth_failure(
            "ca-1",
            403,
            r#"{"error_code":"InferHub.ModelArts.81011.403","error_msg":"non-coding rejected"}"#
        ));
        assert!(is_keepalive_auth_failure(
            "ca-1",
            401,
            r#"{"error_code":"STS5.1804","error_msg":"expired"}"#
        ));
        assert!(is_keepalive_auth_failure("ca-1", 401, ""));
        assert!(is_keepalive_auth_failure("ca-1", 403, "Forbidden"));
        assert!(!is_keepalive_auth_failure(
            "ca-1",
            200,
            r#"{"builtinModels":[]}"#
        ));

        // P2-3: is_benefit_registration_error & build_signed_chat_headers_with_benefit
        assert!(is_benefit_registration_error(
            r#"{"error_code":"002002009","error_msg":"benefit not active"}"#
        ));
        assert!(is_benefit_registration_error(
            r#"{"error_msg":"Account is NOT REGISTERED for model"}"#
        ));
        assert!(is_benefit_registration_error(
            r#"{"error_msg":"invalid header maas_type"}"#
        ));
        assert!(!is_benefit_registration_error(
            r#"{"error_code":"STS5.1804","error_msg":"expired"}"#
        ));
        assert!(!is_benefit_registration_error(
            r#"{"choices":[{"message":{"content":"002002009 not registered maas_type"}}]}"#
        ));

        let url = "https://snap-access.cn-north-4.myhuaweicloud.com/api/v2/chat/completions";
        let raw_key = r#"{"access_key":"AK1","secret_key":"SK1","security_token":"STS1"}"#;
        let body = br#"{"model":"glm-5.3","stream":true}"#;

        let without_benefit =
            build_signed_chat_headers_with_benefit(url, raw_key, "glm-5.3", &[], body, false);
        assert!(without_benefit
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case(HEADER_MAAS_TYPE)));
        let auth_without = without_benefit
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(!auth_without.contains("maas_type"));

        let with_benefit =
            build_signed_chat_headers_with_benefit(url, raw_key, "glm-5.3", &[], body, true);
        let maas_hdr = with_benefit
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(HEADER_MAAS_TYPE))
            .map(|(_, v)| v.as_str());
        assert_eq!(maas_hdr, Some(MAAS_BENEFIT));
        let auth_with = with_benefit
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(
            auth_with.contains("maas_type"),
            "include_benefit=true 必须把 maas_type 纳入 SDK-HMAC-SHA256 SignedHeaders"
        );
    }

    #[tokio::test]
    async fn secret_ticket_callback_polls_pending_responses_until_credentials_arrive() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();
        let server = tokio::spawn(async move {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                attempts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.contains("secret=sec_poll_1"));
                let body = match step {
                    0 => "",
                    1 => r#"{"result":{}}"#,
                    _ => {
                        r#"{"result":{"access_key_id":"AK_TKT","secret_access_key":"SK_TKT","security_token":"STS_TKT"}}"#
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let start = prepare_oauth_login(18888).unwrap();
        let ticket_url = format!("http://{addr}/snap-manager/v1/login/ticket");
        let creds = complete_oauth_callback(
            &start,
            "http://127.0.0.1:18888/oauth/callback?secret=sec_poll_1",
            None,
            Some(&ticket_url),
        )
        .await
        .unwrap();
        assert_eq!(creds.access_key.as_deref(), Some("AK_TKT"));
        assert_eq!(creds.security_token.as_deref(), Some("STS_TKT"));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        server.await.unwrap();
    }

    #[test]
    fn codearts_4291_only_matches_parsed_error_code() {
        let false_pos = classify_codearts_error(
            "ca-1",
            500,
            r#"{"error_code":"APIG.0500","error_msg":"backend timeout request_id=req-942918"}"#,
        )
        .unwrap();
        assert_ne!(false_pos.kind, UpstreamKind::Quota);

        let exact = classify_codearts_error(
            "ca-1",
            429,
            r#"{"error_code":"4291","error_msg":"quota exceeded"}"#,
        )
        .unwrap();
        assert_eq!(exact.kind, UpstreamKind::Quota);
    }

    #[test]
    fn parse_expires_in_secs_handles_int_and_string_in_data_or_root() {
        let now = now_unix_secs();
        let data = json!({ "expires_in": 3600 });
        let root = json!({});
        let exp = parse_expires_in_secs(&data, &root).expect("expires_in int");
        assert!(exp >= now + 3595 && exp <= now + 3605);

        let data_empty = json!({});
        let root_str = json!({ "expiresIn": "1800" });
        let exp2 = parse_expires_in_secs(&data_empty, &root_str).expect("expiresIn string");
        assert!(exp2 >= now + 1795 && exp2 <= now + 1805);

        assert!(parse_expires_in_secs(&json!({ "expires_in": 0 }), &json!({})).is_none());
    }
}
