//! Mesh 端到端加密。
//!
//! 目标：协调服务器（Broker）只搬运密文，看不到提示词和回复，也无法冒充出借方或使用方。
//!
//! # 信任模型
//!
//! - 每台设备有一对长期 X25519 密钥（[`Identity`]）。`node_id` 是公钥的哈希，不是随机串，
//!   所以 id 本身就把公钥钉死了。
//! - 配对码 `S`（74 位熵）只在两台设备之间传递，Broker 只见到由它派生的 `lookup_id`。
//!   出借方用 `S` 派生的 MAC 密钥给自己的登记信息（公钥、通道、模型）签名，使用方用同一把
//!   钥匙验证，所以 Broker 换不掉公钥。
//! - 请求用 `Noise_X`（发送方静态密钥认证）加密：只有持有出借方私钥的人能解开，
//!   出借方据此知道发送者是哪个公钥，再查它是否在授权名单里。
//!   回复是反方向的另一次 `Noise_X`，序言里绑定请求的握手哈希，别的请求的回复挪不过来。
//! - 隧道握手里的“持有证明”（[`PopChallenge`]）让 Broker 确认连进来的人真的持有 `node_id`
//!   对应的私钥，冒名者连不上。
//!
//! # 线格式
//!
//! 一串记录：`[u16 大端长度][Noise 消息]`。第 0 条是握手消息（载荷是头部 JSON），其后是传输消息。
//! 请求体切成不超过 [`CHUNK`] 的块，每块明文首字节是标志：`0` = 后面还有，`1` = 最后一块。
//! 回复的每条传输消息明文首字节是种类，见 [`KIND_EVENT`] 等。
//!
//! # 不做什么
//!
//! 不提供前向保密：长期私钥泄露会暴露过往流量（但端点本来就持有明文）。
//! 不隐藏元数据：Broker 看得到谁在线、谁在调谁、请求多大。

use ring::rand::{SecureRandom, SystemRandom};
use ring::{digest, hkdf, hmac};
use serde::{Deserialize, Serialize};
use snow::params::NoiseParams;
use snow::{Builder, HandshakeState, TransportState};
use std::collections::HashMap;
use std::fmt;
use zeroize::Zeroize;

pub const NOISE_PATTERN: &str = "Noise_X_25519_ChaChaPoly_SHA256";
pub const PROTOCOL_V: u8 = 2;

const PROLOGUE_REQUEST: &[u8] = b"aetherhub-mesh/v2/request";
const PROLOGUE_RESPONSE: &[u8] = b"aetherhub-mesh/v2/response";
const PROLOGUE_POP: &[u8] = b"aetherhub-mesh/v2/pop";
const PROLOGUE_BIDI_UP: &[u8] = b"aetherhub-mesh/v2/bidi-up";
const PROLOGUE_BIDI_DOWN: &[u8] = b"aetherhub-mesh/v2/bidi-down";

/// Noise 规范规定的单条消息上限。
const MAX_NOISE_MSG: usize = 65_535;
/// 明文分块大小。留足余量给标志字节与 16 字节认证标签。
pub const CHUNK: usize = 48 * 1024;
/// 一次请求体的上限。
pub const MAX_BODY: usize = 32 * 1024 * 1024;
/// 重组后的单个回复事件上限（工具调用参数可能很长）。
pub const MAX_EVENT: usize = 8 * 1024 * 1024;
/// 请求头 JSON 的上限。
const MAX_HEADER: usize = 4096;
/// 请求时间戳允许的偏差。
pub const MAX_SKEW_SECS: i64 = 600;
/// 重放缓存保留多久：必须覆盖整个时间窗口的前后两侧。
pub const REPLAY_TTL_SECS: i64 = 2 * MAX_SKEW_SECS + 60;
const REPLAY_CAP: usize = 100_000;

const FLAG_MORE: u8 = 0;
const FLAG_LAST: u8 = 1;

/// 回复里的一个完整事件（一条 `TunnelFrame` 的 JSON）。
pub const KIND_EVENT: u8 = 0;
/// 回复结束标记：没有它就说明流被截断了。
pub const KIND_END: u8 = 1;
/// 过大的事件分片：后面还有。
pub const KIND_FRAG: u8 = 2;
/// 过大的事件分片：最后一片。
pub const KIND_FRAG_LAST: u8 = 3;

#[derive(Debug, thiserror::Error)]
pub enum E2eError {
    #[error("加密处理失败：{0}")]
    Noise(#[from] snow::Error),
    #[error("密钥格式不对")]
    BadKey,
    #[error("系统随机数不可用")]
    Rng,
    #[error("密文记录格式不合法")]
    BadRecord,
    #[error("密文不完整（被截断）")]
    Truncated,
    #[error("请求头不合法：{0}")]
    Header(String),
    #[error("协议版本不匹配")]
    Version,
    #[error("两台设备的系统时间相差超过 10 分钟，请先校准时间")]
    ClockSkew,
    #[error("内容超过上限")]
    TooLarge,
    #[error("对端身份与配对时记录的不一致")]
    WrongPeer,
}

// ───────────────────────── 小工具 ─────────────────────────

pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.trim().as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    b.chunks_exact(2)
        .map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?))
        .collect()
}

pub fn key_from_hex(s: &str) -> Result<[u8; 32], E2eError> {
    from_hex(s)
        .ok_or(E2eError::BadKey)?
        .try_into()
        .map_err(|_| E2eError::BadKey)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], E2eError> {
    let mut out = [0u8; N];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| E2eError::Rng)?;
    Ok(out)
}

fn noise_params() -> Result<NoiseParams, E2eError> {
    Ok(NOISE_PATTERN.parse::<NoiseParams>()?)
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut ctx = digest::Context::new(&digest::SHA256);
    for p in parts {
        ctx.update(p);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

fn handshake_hash(hs: &HandshakeState) -> [u8; 32] {
    let mut out = [0u8; 32];
    let h = hs.get_handshake_hash();
    let n = h.len().min(32);
    out[..n].copy_from_slice(&h[..n]);
    out
}

fn push_record(out: &mut Vec<u8>, msg: &[u8]) {
    // Noise 消息不会超过 65535，这里的转换不会截断。
    out.extend_from_slice(&(msg.len() as u16).to_be_bytes());
    out.extend_from_slice(msg);
}

/// 把一整段字节切成记录。长度不够就是被截断了。
fn split_records(data: &[u8]) -> Result<Vec<&[u8]>, E2eError> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        if i + 2 > data.len() {
            return Err(E2eError::Truncated);
        }
        let len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        i += 2;
        if len == 0 {
            return Err(E2eError::BadRecord);
        }
        if i + len > data.len() {
            return Err(E2eError::Truncated);
        }
        out.push(&data[i..i + len]);
        i += len;
    }
    Ok(out)
}

// ───────────────────────── 身份 ─────────────────────────

/// 设备的长期身份：一对 X25519 密钥。私钥只在本机，Debug 与日志里不会出现。
pub struct Identity {
    secret: [u8; 32],
    public: [u8; 32],
}

impl Identity {
    pub fn generate() -> Result<Self, E2eError> {
        let kp = Builder::new(noise_params()?).generate_keypair()?;
        Self::from_parts(&kp.private, &kp.public)
    }

    /// 由已有的私钥 / 公钥还原。会实际做一次密钥协商来确认两者是一对，
    /// 配置文件被改坏时在这里就报错，而不是等到别人解不开密文。
    pub fn from_parts(secret: &[u8], public: &[u8]) -> Result<Self, E2eError> {
        let secret: [u8; 32] = secret.try_into().map_err(|_| E2eError::BadKey)?;
        let public: [u8; 32] = public.try_into().map_err(|_| E2eError::BadKey)?;
        let id = Self { secret, public };
        id.check_pair()?;
        Ok(id)
    }

    pub fn from_hex(secret_hex: &str, public_hex: &str) -> Result<Self, E2eError> {
        let mut secret = from_hex(secret_hex).ok_or(E2eError::BadKey)?;
        let public = from_hex(public_hex).ok_or(E2eError::BadKey)?;
        let id = Self::from_parts(&secret, &public);
        secret.zeroize();
        id
    }

    fn check_pair(&self) -> Result<(), E2eError> {
        let mut init = Builder::new(noise_params()?)
            .local_private_key(&self.secret)?
            .remote_public_key(&self.public)?
            .build_initiator()?;
        let mut resp = Builder::new(noise_params()?)
            .local_private_key(&self.secret)?
            .build_responder()?;
        let mut msg = [0u8; 512];
        let mut out = [0u8; 512];
        let n = init.write_message(b"nexus", &mut msg)?;
        let m = resp
            .read_message(&msg[..n], &mut out)
            .map_err(|_| E2eError::BadKey)?;
        if &out[..m] == b"nexus" {
            Ok(())
        } else {
            Err(E2eError::BadKey)
        }
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    pub fn public_hex(&self) -> String {
        to_hex(&self.public)
    }

    /// 仅用于落盘。别把它放进日志或界面。
    pub fn secret_hex(&self) -> String {
        to_hex(&self.secret)
    }

    pub fn node_id(&self) -> String {
        node_id_of(&self.public)
    }

    pub fn fingerprint(&self) -> String {
        fingerprint_of(&self.public)
    }
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            secret: self.secret,
            public: self.public,
        }
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("node_id", &self.node_id())
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// `node_<公钥哈希前 128 位>`。id 由公钥决定，没法给别人的公钥编一个自己的 id。
pub fn node_id_of(public: &[u8]) -> String {
    let h = sha256(&[b"aetherhub-mesh/v2/node", public]);
    format!("node_{}", to_hex(&h[..16]))
}

/// 给人核对用的指纹：`A1B2-C3D4-E5F6-0718-293A`。
pub fn fingerprint_of(public: &[u8]) -> String {
    let h = sha256(&[b"aetherhub-mesh/v2/fingerprint", public]);
    let hex = to_hex(&h[..10]).to_ascii_uppercase();
    hex.as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

// ───────────────────────── 配对码 ─────────────────────────

/// 去掉了 0/O、1/I/L、S、B、A、D、E、U 等容易看错或拼成单词的字符，共 25 个。
pub const CODE_ALPHABET: &[u8; 25] = b"23456789CFGHJKMNPQRTVWXYZ";
pub const CODE_LEN: usize = 16;

/// 生成配对秘密 `S`：16 个字符，约 74 位熵。
pub fn generate_pairing_secret() -> Result<String, E2eError> {
    let rng = SystemRandom::new();
    let n = CODE_ALPHABET.len() as u8; // 25
    let limit = 250u8; // 250 = 25 * 10，丢掉 250..=255 避免取模偏差
    let mut out = String::with_capacity(CODE_LEN);
    let mut buf = [0u8; 32];
    while out.len() < CODE_LEN {
        rng.fill(&mut buf).map_err(|_| E2eError::Rng)?;
        for &b in &buf {
            if b < limit && out.len() < CODE_LEN {
                out.push(CODE_ALPHABET[(b % n) as usize] as char);
            }
        }
    }
    Ok(out)
}

/// 用户输入 → 规范化的 `S`。大小写、空格、连字符、`NX` 前缀都容忍；字符或长度不对返回 `None`。
pub fn normalize_pairing_code(input: &str) -> Option<String> {
    let mut s: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if s.len() == CODE_LEN + 2 && s.starts_with("NX") {
        s.drain(..2);
    }
    if s.len() != CODE_LEN || !s.bytes().all(|b| CODE_ALPHABET.contains(&b)) {
        return None;
    }
    Some(s)
}

/// `S` → 展示给人的 `NX-XXXX-XXXX-XXXX-XXXX`。
pub fn format_pairing_code(secret: &str) -> String {
    let groups: Vec<&str> = secret
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    format!("NX-{}", groups.join("-"))
}

/// 由配对秘密派生出来的三样东西。Broker 只会见到 `lookup_id`。
pub struct PairingKeys {
    pub lookup_id: String,
    reg: hmac::Key,
    confirm: hmac::Key,
}

struct OutLen(usize);
impl hkdf::KeyType for OutLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, label: &[u8], out: &mut [u8]) {
    // 只有输出超过 255 * 32 字节才会失败，这里的长度是固定的小常数。
    prk.expand(&[label], OutLen(out.len()))
        .and_then(|okm| okm.fill(out))
        .expect("HKDF 输出长度合法");
}

pub fn derive_pairing_keys(secret: &str) -> PairingKeys {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"aetherhub-mesh/v2/pairing");
    let prk = salt.extract(secret.as_bytes());
    let mut lookup = [0u8; 16];
    let mut reg = [0u8; 32];
    let mut confirm = [0u8; 32];
    expand(&prk, b"lookup", &mut lookup);
    expand(&prk, b"registration", &mut reg);
    expand(&prk, b"confirmation", &mut confirm);
    let keys = PairingKeys {
        lookup_id: to_hex(&lookup),
        reg: hmac::Key::new(hmac::HMAC_SHA256, &reg),
        confirm: hmac::Key::new(hmac::HMAC_SHA256, &confirm),
    };
    reg.zeroize();
    confirm.zeroize();
    keys
}

fn lp(buf: &mut Vec<u8>, s: &[u8]) {
    buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
    buf.extend_from_slice(s);
}

fn lp_list(buf: &mut Vec<u8>, items: &[String]) {
    buf.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for i in items {
        lp(buf, i.as_bytes());
    }
}

/// 出借方登记的内容。MAC 覆盖每一个字段，Broker 改任何一项使用方都会发现。
pub struct Registration<'a> {
    pub lookup_id: &'a str,
    pub node_id: &'a str,
    pub pubkey_hex: &'a str,
    pub device_name: &'a str,
    pub channels: &'a [String],
    pub models: &'a [String],
    pub expires_at: i64,
}

fn registration_transcript(r: &Registration<'_>) -> Vec<u8> {
    let mut t = b"aetherhub-mesh/v2/reg".to_vec();
    lp(&mut t, r.lookup_id.as_bytes());
    lp(&mut t, r.node_id.as_bytes());
    lp(&mut t, r.pubkey_hex.as_bytes());
    lp(&mut t, r.device_name.as_bytes());
    lp_list(&mut t, r.channels);
    lp_list(&mut t, r.models);
    t.extend_from_slice(&r.expires_at.to_be_bytes());
    t
}

pub fn registration_mac(keys: &PairingKeys, r: &Registration<'_>) -> String {
    to_hex(hmac::sign(&keys.reg, &registration_transcript(r)).as_ref())
}

pub fn verify_registration_mac(keys: &PairingKeys, r: &Registration<'_>, mac_hex: &str) -> bool {
    from_hex(mac_hex)
        .is_some_and(|m| hmac::verify(&keys.reg, &registration_transcript(r), &m).is_ok())
}

fn confirm_transcript(
    lookup_id: &str,
    provider_pk_hex: &str,
    consumer_pk_hex: &str,
    consumer_name: &str,
) -> Vec<u8> {
    let mut t = b"aetherhub-mesh/v2/confirm".to_vec();
    lp(&mut t, lookup_id.as_bytes());
    lp(&mut t, provider_pk_hex.as_bytes());
    lp(&mut t, consumer_pk_hex.as_bytes());
    lp(&mut t, consumer_name.as_bytes());
    t
}

/// 使用方证明“我知道配对码”，并把自己的公钥钉在这次配对上。
pub fn confirm_mac(
    keys: &PairingKeys,
    lookup_id: &str,
    provider_pk_hex: &str,
    consumer_pk_hex: &str,
    consumer_name: &str,
) -> String {
    let t = confirm_transcript(lookup_id, provider_pk_hex, consumer_pk_hex, consumer_name);
    to_hex(hmac::sign(&keys.confirm, &t).as_ref())
}

pub fn verify_confirm_mac(
    keys: &PairingKeys,
    lookup_id: &str,
    provider_pk_hex: &str,
    consumer_pk_hex: &str,
    consumer_name: &str,
    mac_hex: &str,
) -> bool {
    let t = confirm_transcript(lookup_id, provider_pk_hex, consumer_pk_hex, consumer_name);
    from_hex(mac_hex).is_some_and(|m| hmac::verify(&keys.confirm, &t, &m).is_ok())
}

fn ack_transcript(lookup_id: &str, consumer_pk_hex: &str) -> Vec<u8> {
    let mut t = b"aetherhub-mesh/v2/ack".to_vec();
    lp(&mut t, lookup_id.as_bytes());
    lp(&mut t, consumer_pk_hex.as_bytes());
    t
}

/// 出借方回给使用方的“我真的收下了你”：Broker 谎称成功也伪造不出它。
pub fn ack_mac(keys: &PairingKeys, lookup_id: &str, consumer_pk_hex: &str) -> String {
    to_hex(hmac::sign(&keys.confirm, &ack_transcript(lookup_id, consumer_pk_hex)).as_ref())
}

pub fn verify_ack_mac(
    keys: &PairingKeys,
    lookup_id: &str,
    consumer_pk_hex: &str,
    mac_hex: &str,
) -> bool {
    from_hex(mac_hex).is_some_and(|m| {
        hmac::verify(
            &keys.confirm,
            &ack_transcript(lookup_id, consumer_pk_hex),
            &m,
        )
        .is_ok()
    })
}

// ───────────────────────── 请求：使用方 → 出借方 ─────────────────────────

/// 随请求一起加密的头。`ts` 与 `rid` 用来防重放。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestHeader {
    pub v: u8,
    pub ts: i64,
    pub rid: String,
    pub channel: String,
    pub model: String,
}

impl RequestHeader {
    pub fn new(channel: &str, model: &str, now: i64) -> Result<Self, E2eError> {
        Ok(Self {
            v: PROTOCOL_V,
            ts: now,
            rid: to_hex(&random_bytes::<16>()?),
            channel: channel.to_string(),
            model: model.to_string(),
        })
    }
}

pub struct SealedRequest {
    /// 要发给 Broker 的整段密文。
    pub bytes: Vec<u8>,
    /// 握手哈希。回复的序言里要绑它。
    pub binding: [u8; 32],
}

/// 把请求加密给出借方。只有持有 `recipient_pk` 对应私钥的人能解开。
pub fn seal_request(
    sender: &Identity,
    recipient_pk: &[u8; 32],
    header: &RequestHeader,
    body: &[u8],
) -> Result<SealedRequest, E2eError> {
    if body.len() > MAX_BODY {
        return Err(E2eError::TooLarge);
    }
    let hdr = serde_json::to_vec(header).map_err(|e| E2eError::Header(e.to_string()))?;
    if hdr.len() > MAX_HEADER {
        return Err(E2eError::TooLarge);
    }
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&sender.secret)?
        .remote_public_key(recipient_pk)?
        .prologue(PROLOGUE_REQUEST)?
        .build_initiator()?;

    let mut buf = vec![0u8; MAX_NOISE_MSG];
    let mut out = Vec::with_capacity(body.len() + (body.len() / CHUNK + 2) * 24 + 256);
    let n = hs.write_message(&hdr, &mut buf)?;
    push_record(&mut out, &buf[..n]);
    let binding = handshake_hash(&hs);
    let mut tr = hs.into_transport_mode()?;

    let mut plain = Vec::with_capacity(CHUNK + 1);
    let mut off = 0;
    loop {
        let end = (off + CHUNK).min(body.len());
        let last = end == body.len();
        plain.clear();
        plain.push(if last { FLAG_LAST } else { FLAG_MORE });
        plain.extend_from_slice(&body[off..end]);
        let n = tr.write_message(&plain, &mut buf)?;
        push_record(&mut out, &buf[..n]);
        if last {
            break;
        }
        off = end;
    }
    Ok(SealedRequest {
        bytes: out,
        binding,
    })
}

pub struct OpenedRequest {
    /// 发送者的公钥。已经由握手认证，调用方拿它去查授权名单。
    pub sender: [u8; 32],
    pub header: RequestHeader,
    pub body: Vec<u8>,
    pub binding: [u8; 32],
}

/// 解开请求。时间戳超出窗口、记录被改动 / 截断 / 多余，一律报错。
/// 重放检测不在这里：要先确认发送者已授权，再查 [`ReplayCache`]。
pub fn open_request(
    recipient: &Identity,
    data: &[u8],
    now: i64,
) -> Result<OpenedRequest, E2eError> {
    let records = split_records(data)?;
    let (first, rest) = records.split_first().ok_or(E2eError::Truncated)?;
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&recipient.secret)?
        .prologue(PROLOGUE_REQUEST)?
        .build_responder()?;
    let mut payload = vec![0u8; MAX_NOISE_MSG];
    let n = hs.read_message(first, &mut payload)?;
    let header: RequestHeader =
        serde_json::from_slice(&payload[..n]).map_err(|e| E2eError::Header(e.to_string()))?;
    if header.v != PROTOCOL_V {
        return Err(E2eError::Version);
    }
    if (now - header.ts).abs() > MAX_SKEW_SECS {
        return Err(E2eError::ClockSkew);
    }
    let sender: [u8; 32] = hs
        .get_remote_static()
        .ok_or(E2eError::WrongPeer)?
        .try_into()
        .map_err(|_| E2eError::BadKey)?;
    let binding = handshake_hash(&hs);
    let mut tr = hs.into_transport_mode()?;

    let mut body = Vec::new();
    let mut ended = false;
    for rec in rest {
        if ended {
            return Err(E2eError::BadRecord);
        }
        let n = tr.read_message(rec, &mut payload)?;
        if n == 0 {
            return Err(E2eError::BadRecord);
        }
        let chunk = &payload[1..n];
        if body.len() + chunk.len() > MAX_BODY {
            return Err(E2eError::TooLarge);
        }
        body.extend_from_slice(chunk);
        match payload[0] {
            FLAG_MORE => {}
            FLAG_LAST => ended = true,
            _ => return Err(E2eError::BadRecord),
        }
    }
    if !ended {
        return Err(E2eError::Truncated);
    }
    Ok(OpenedRequest {
        sender,
        header,
        body,
        binding,
    })
}

/// 记住见过的请求（以握手哈希为键），挡住 Broker 把同一份密文再发一遍。
#[derive(Default)]
pub struct ReplayCache {
    seen: HashMap<[u8; 32], i64>,
}

impl ReplayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` = 第一次见，放行；`false` = 重放（或缓存已满，宁可拒绝）。
    pub fn check_and_insert(&mut self, binding: &[u8; 32], now: i64) -> bool {
        if self.seen.len() >= REPLAY_CAP / 2 {
            self.seen.retain(|_, expires| *expires > now);
        }
        if self.seen.get(binding).is_some_and(|expires| *expires > now) {
            return false;
        }
        if self.seen.len() >= REPLAY_CAP {
            return false;
        }
        self.seen.insert(*binding, now + REPLAY_TTL_SECS);
        true
    }
}

// ───────────────────────── 回复：出借方 → 使用方 ─────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct ResponseHeader {
    v: u8,
    rid: String,
}

fn response_prologue(binding: &[u8; 32]) -> Vec<u8> {
    let mut p = PROLOGUE_RESPONSE.to_vec();
    p.extend_from_slice(binding);
    p
}

pub struct ResponseSealer {
    tr: TransportState,
    buf: Vec<u8>,
}

/// 开始一段回复。返回加密器和要先发出去的握手记录。
pub fn start_response(
    provider: &Identity,
    consumer_pk: &[u8; 32],
    binding: &[u8; 32],
    rid: &str,
) -> Result<(ResponseSealer, Vec<u8>), E2eError> {
    let prologue = response_prologue(binding);
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&provider.secret)?
        .remote_public_key(consumer_pk)?
        .prologue(&prologue)?
        .build_initiator()?;
    let hdr = serde_json::to_vec(&ResponseHeader {
        v: PROTOCOL_V,
        rid: rid.to_string(),
    })
    .map_err(|e| E2eError::Header(e.to_string()))?;
    let mut buf = vec![0u8; MAX_NOISE_MSG];
    let n = hs.write_message(&hdr, &mut buf)?;
    let mut first = Vec::with_capacity(n + 2);
    push_record(&mut first, &buf[..n]);
    let tr = hs.into_transport_mode()?;
    Ok((ResponseSealer { tr, buf }, first))
}

impl ResponseSealer {
    fn seal(&mut self, kind: u8, data: &[u8], out: &mut Vec<u8>) -> Result<(), E2eError> {
        let mut plain = Vec::with_capacity(data.len() + 1);
        plain.push(kind);
        plain.extend_from_slice(data);
        let n = self.tr.write_message(&plain, &mut self.buf)?;
        push_record(out, &self.buf[..n]);
        Ok(())
    }

    /// 加密一个事件。事件太大会自动分片。
    pub fn seal_event(&mut self, event: &[u8]) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::with_capacity(event.len() + 32);
        if event.len() <= CHUNK {
            self.seal(KIND_EVENT, event, &mut out)?;
        } else {
            let mut chunks = event.chunks(CHUNK).peekable();
            while let Some(c) = chunks.next() {
                let kind = if chunks.peek().is_some() {
                    KIND_FRAG
                } else {
                    KIND_FRAG_LAST
                };
                self.seal(kind, c, &mut out)?;
            }
        }
        Ok(out)
    }

    /// 回复正常结束的标记。
    pub fn seal_end(&mut self) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::new();
        self.seal(KIND_END, &[], &mut out)?;
        Ok(out)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResponseItem {
    /// 一个完整事件（`TunnelFrame` 的 JSON）。
    Event(Vec<u8>),
    /// 出借方声明回复到此结束。
    End,
}

/// 使用方一侧：把网络上陆续到的密文字节还原成事件。
pub struct ResponseOpener {
    secret: [u8; 32],
    provider_pk: [u8; 32],
    binding: [u8; 32],
    state: Option<TransportState>,
    pending: Vec<u8>,
    frag: Vec<u8>,
    ended: bool,
    buf: Vec<u8>,
}

impl ResponseOpener {
    pub fn new(consumer: &Identity, provider_pk: [u8; 32], binding: [u8; 32]) -> Self {
        Self {
            secret: consumer.secret,
            provider_pk,
            binding,
            state: None,
            pending: Vec::new(),
            frag: Vec::new(),
            ended: false,
            buf: vec![0u8; MAX_NOISE_MSG],
        }
    }

    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// 喂入新到的字节（任意切分都行），返回其中已完整的事件。
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<ResponseItem>, E2eError> {
        if self.ended && !data.is_empty() {
            return Err(E2eError::BadRecord);
        }
        self.pending.extend_from_slice(data);
        let mut items = Vec::new();
        loop {
            if self.pending.len() < 2 {
                break;
            }
            let len = u16::from_be_bytes([self.pending[0], self.pending[1]]) as usize;
            if len == 0 {
                return Err(E2eError::BadRecord);
            }
            if self.pending.len() < 2 + len {
                break;
            }
            let rec: Vec<u8> = self.pending[2..2 + len].to_vec();
            self.pending.drain(..2 + len);
            if self.ended {
                return Err(E2eError::BadRecord);
            }
            self.handle_record(&rec, &mut items)?;
        }
        Ok(items)
    }

    fn handle_record(&mut self, rec: &[u8], items: &mut Vec<ResponseItem>) -> Result<(), E2eError> {
        let Some(tr) = self.state.as_mut() else {
            let prologue = response_prologue(&self.binding);
            let mut hs = Builder::new(noise_params()?)
                .local_private_key(&self.secret)?
                .prologue(&prologue)?
                .build_responder()?;
            let n = hs.read_message(rec, &mut self.buf)?;
            let header: ResponseHeader = serde_json::from_slice(&self.buf[..n])
                .map_err(|e| E2eError::Header(e.to_string()))?;
            if header.v != PROTOCOL_V {
                return Err(E2eError::Version);
            }
            if hs.get_remote_static() != Some(&self.provider_pk[..]) {
                return Err(E2eError::WrongPeer);
            }
            self.state = Some(hs.into_transport_mode()?);
            return Ok(());
        };
        let n = tr.read_message(rec, &mut self.buf)?;
        if n == 0 {
            return Err(E2eError::BadRecord);
        }
        let (kind, data) = (self.buf[0], &self.buf[1..n]);
        match kind {
            KIND_EVENT => {
                if !self.frag.is_empty() {
                    return Err(E2eError::BadRecord);
                }
                items.push(ResponseItem::Event(data.to_vec()));
            }
            KIND_FRAG | KIND_FRAG_LAST => {
                if self.frag.len() + data.len() > MAX_EVENT {
                    return Err(E2eError::TooLarge);
                }
                self.frag.extend_from_slice(data);
                if kind == KIND_FRAG_LAST {
                    items.push(ResponseItem::Event(std::mem::take(&mut self.frag)));
                }
            }
            KIND_END => {
                if !self.frag.is_empty() {
                    return Err(E2eError::BadRecord);
                }
                self.ended = true;
                items.push(ResponseItem::End);
            }
            _ => return Err(E2eError::BadRecord),
        }
        Ok(())
    }
}

impl Drop for ResponseOpener {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

// ───────────────────────── 隧道握手的持有证明 ─────────────────────────

/// Broker 在隧道握手时出的题：一个随机数加一把一次性公钥。
/// 出借方只有持有 `node_id` 对应的私钥才能做出能通过验证的回答。
pub struct PopChallenge {
    nonce: [u8; 32],
    keypair: snow::Keypair,
}

impl PopChallenge {
    pub fn new() -> Result<Self, E2eError> {
        Ok(Self {
            nonce: random_bytes::<32>()?,
            keypair: Builder::new(noise_params()?).generate_keypair()?,
        })
    }

    pub fn nonce_hex(&self) -> String {
        to_hex(&self.nonce)
    }

    pub fn public_hex(&self) -> String {
        to_hex(&self.keypair.public)
    }

    /// 校验证明。`claimed_node_id` 必须就是 `claimed_pk` 的哈希，且证明确由该私钥做出。
    pub fn verify(
        &self,
        claimed_node_id: &str,
        claimed_pk: &[u8; 32],
        proof: &[u8],
    ) -> Result<(), E2eError> {
        if node_id_of(claimed_pk) != claimed_node_id {
            return Err(E2eError::WrongPeer);
        }
        let mut prologue = PROLOGUE_POP.to_vec();
        prologue.extend_from_slice(&self.nonce);
        let mut hs = Builder::new(noise_params()?)
            .local_private_key(&self.keypair.private)?
            .prologue(&prologue)?
            .build_responder()?;
        let mut out = [0u8; 512];
        let n = hs.read_message(proof, &mut out)?;
        if &out[..n] != claimed_node_id.as_bytes() {
            return Err(E2eError::WrongPeer);
        }
        if hs.get_remote_static() != Some(&claimed_pk[..]) {
            return Err(E2eError::WrongPeer);
        }
        Ok(())
    }
}

/// 出借方回答 Broker 的题。
pub fn pop_prove(
    identity: &Identity,
    broker_key_hex: &str,
    nonce_hex: &str,
) -> Result<Vec<u8>, E2eError> {
    let broker_key = key_from_hex(broker_key_hex)?;
    let nonce = key_from_hex(nonce_hex)?;
    let mut prologue = PROLOGUE_POP.to_vec();
    prologue.extend_from_slice(&nonce);
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&identity.secret)?
        .remote_public_key(&broker_key)?
        .prologue(&prologue)?
        .build_initiator()?;
    let mut out = [0u8; 512];
    let n = hs.write_message(identity.node_id().as_bytes(), &mut out)?;
    Ok(out[..n].to_vec())
}

// ───────────────────────── 全双工加密 RPC 字节流（Bidi RPC） ─────────────────────────

/// 全双工 RPC 上行首帧里的加密元数据。Broker 看不到路径与请求头。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BidiRequestHeader {
    pub v: u8,
    pub ts: i64,
    pub rid: String,
    pub channel: String,
    pub model: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl BidiRequestHeader {
    pub fn new(
        channel: &str,
        model: &str,
        path: &str,
        headers: Vec<(String, String)>,
        now: i64,
    ) -> Result<Self, E2eError> {
        Ok(Self {
            v: PROTOCOL_V,
            ts: now,
            rid: to_hex(&random_bytes::<16>()?),
            channel: channel.to_string(),
            model: model.to_string(),
            path: path.to_string(),
            headers,
        })
    }
}

/// 全双工 RPC 下行首帧里的加密响应头元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BidiResponseHeader {
    pub v: u8,
    pub rid: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

const BIDI_CHUNK: u8 = 0;
const BIDI_EOF: u8 = 1;
const BIDI_ERR: u8 = 2;

fn bidi_down_prologue(binding: &[u8; 32]) -> Vec<u8> {
    let mut p = PROLOGUE_BIDI_DOWN.to_vec();
    p.extend_from_slice(binding);
    p
}

/// 使用方上行加密流（Consumer → Provider）。
pub struct BidiUpSealer {
    tr: TransportState,
    buf: Vec<u8>,
    pub binding: [u8; 32],
}

/// 开始一条全双工上行流，返回加密器与首段握手密文记录。
pub fn start_bidi_up(
    consumer: &Identity,
    provider_pk: &[u8; 32],
    header: &BidiRequestHeader,
) -> Result<(BidiUpSealer, Vec<u8>), E2eError> {
    let hdr = serde_json::to_vec(header).map_err(|e| E2eError::Header(e.to_string()))?;
    if hdr.len() > MAX_NOISE_MSG - 128 {
        return Err(E2eError::TooLarge);
    }
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&consumer.secret)?
        .remote_public_key(provider_pk)?
        .prologue(PROLOGUE_BIDI_UP)?
        .build_initiator()?;
    let mut buf = vec![0u8; MAX_NOISE_MSG];
    let n = hs.write_message(&hdr, &mut buf)?;
    let mut first = Vec::with_capacity(n + 2);
    push_record(&mut first, &buf[..n]);
    let binding = handshake_hash(&hs);
    let tr = hs.into_transport_mode()?;
    Ok((BidiUpSealer { tr, buf, binding }, first))
}

impl BidiUpSealer {
    pub fn seal_chunk(&mut self, data: &[u8]) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::with_capacity(data.len() + 32);
        let mut plain = Vec::with_capacity(CHUNK + 1);
        for slice in data.chunks(CHUNK) {
            plain.clear();
            plain.push(BIDI_CHUNK);
            plain.extend_from_slice(slice);
            let n = self.tr.write_message(&plain, &mut self.buf)?;
            push_record(&mut out, &self.buf[..n]);
        }
        Ok(out)
    }

    pub fn seal_eof(&mut self) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::with_capacity(32);
        let n = self.tr.write_message(&[BIDI_EOF], &mut self.buf)?;
        push_record(&mut out, &self.buf[..n]);
        Ok(out)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum BidiUpItem {
    Header {
        sender: [u8; 32],
        header: BidiRequestHeader,
        binding: [u8; 32],
    },
    Chunk(Vec<u8>),
    Eof,
}

/// 出借方接收上行密文流并逐块还原。
pub struct BidiUpOpener {
    secret: [u8; 32],
    now: i64,
    state: Option<TransportState>,
    pending: Vec<u8>,
    ended: bool,
    buf: Vec<u8>,
}

impl BidiUpOpener {
    pub fn new(provider: &Identity, now: i64) -> Self {
        Self {
            secret: provider.secret,
            now,
            state: None,
            pending: Vec::new(),
            ended: false,
            buf: vec![0u8; MAX_NOISE_MSG],
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<BidiUpItem>, E2eError> {
        if self.ended && !data.is_empty() {
            return Err(E2eError::BadRecord);
        }
        self.pending.extend_from_slice(data);
        let mut items = Vec::new();
        loop {
            if self.pending.len() < 2 {
                break;
            }
            let len = u16::from_be_bytes([self.pending[0], self.pending[1]]) as usize;
            if len == 0 {
                return Err(E2eError::BadRecord);
            }
            if self.pending.len() < 2 + len {
                break;
            }
            let rec = self.pending[2..2 + len].to_vec();
            self.pending.drain(..2 + len);
            if self.ended {
                return Err(E2eError::BadRecord);
            }
            if let Some(tr) = self.state.as_mut() {
                let n = tr.read_message(&rec, &mut self.buf)?;
                if n == 0 {
                    return Err(E2eError::BadRecord);
                }
                match self.buf[0] {
                    BIDI_CHUNK => items.push(BidiUpItem::Chunk(self.buf[1..n].to_vec())),
                    BIDI_EOF => {
                        self.ended = true;
                        items.push(BidiUpItem::Eof);
                    }
                    _ => return Err(E2eError::BadRecord),
                }
            } else {
                let mut hs = Builder::new(noise_params()?)
                    .local_private_key(&self.secret)?
                    .prologue(PROLOGUE_BIDI_UP)?
                    .build_responder()?;
                let n = hs.read_message(&rec, &mut self.buf)?;
                let header: BidiRequestHeader = serde_json::from_slice(&self.buf[..n])
                    .map_err(|e| E2eError::Header(e.to_string()))?;
                if header.v != PROTOCOL_V {
                    return Err(E2eError::Version);
                }
                if (self.now - header.ts).abs() > MAX_SKEW_SECS {
                    return Err(E2eError::ClockSkew);
                }
                let sender: [u8; 32] = hs
                    .get_remote_static()
                    .ok_or(E2eError::WrongPeer)?
                    .try_into()
                    .map_err(|_| E2eError::BadKey)?;
                let binding = handshake_hash(&hs);
                self.state = Some(hs.into_transport_mode()?);
                items.push(BidiUpItem::Header {
                    sender,
                    header,
                    binding,
                });
            }
        }
        Ok(items)
    }
}

impl Drop for BidiUpOpener {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// 出借方下行加密流（Provider → Consumer）。
pub struct BidiDownSealer {
    tr: TransportState,
    buf: Vec<u8>,
}

pub fn start_bidi_down(
    provider: &Identity,
    consumer_pk: &[u8; 32],
    binding: &[u8; 32],
    header: &BidiResponseHeader,
) -> Result<(BidiDownSealer, Vec<u8>), E2eError> {
    let hdr = serde_json::to_vec(header).map_err(|e| E2eError::Header(e.to_string()))?;
    if hdr.len() > MAX_NOISE_MSG - 128 {
        return Err(E2eError::TooLarge);
    }
    let prologue = bidi_down_prologue(binding);
    let mut hs = Builder::new(noise_params()?)
        .local_private_key(&provider.secret)?
        .remote_public_key(consumer_pk)?
        .prologue(&prologue)?
        .build_initiator()?;
    let mut buf = vec![0u8; MAX_NOISE_MSG];
    let n = hs.write_message(&hdr, &mut buf)?;
    let mut first = Vec::with_capacity(n + 2);
    push_record(&mut first, &buf[..n]);
    let tr = hs.into_transport_mode()?;
    Ok((BidiDownSealer { tr, buf }, first))
}

impl BidiDownSealer {
    pub fn seal_chunk(&mut self, data: &[u8]) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::with_capacity(data.len() + 32);
        let mut plain = Vec::with_capacity(CHUNK + 1);
        for slice in data.chunks(CHUNK) {
            plain.clear();
            plain.push(BIDI_CHUNK);
            plain.extend_from_slice(slice);
            let n = self.tr.write_message(&plain, &mut self.buf)?;
            push_record(&mut out, &self.buf[..n]);
        }
        Ok(out)
    }

    pub fn seal_eof(&mut self) -> Result<Vec<u8>, E2eError> {
        let mut out = Vec::with_capacity(32);
        let n = self.tr.write_message(&[BIDI_EOF], &mut self.buf)?;
        push_record(&mut out, &self.buf[..n]);
        Ok(out)
    }

    pub fn seal_error(&mut self, code: &str, message: &str) -> Result<Vec<u8>, E2eError> {
        let err_json = serde_json::json!({ "code": code, "message": message }).to_string();
        let bytes = err_json.as_bytes();
        let mut plain = Vec::with_capacity(bytes.len() + 1);
        plain.push(BIDI_ERR);
        plain.extend_from_slice(&bytes[..bytes.len().min(CHUNK)]);
        let mut out = Vec::with_capacity(plain.len() + 32);
        let n = self.tr.write_message(&plain, &mut self.buf)?;
        push_record(&mut out, &self.buf[..n]);
        Ok(out)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum BidiDownItem {
    Header(BidiResponseHeader),
    Chunk(Vec<u8>),
    Error { code: String, message: String },
    Eof,
}

pub struct BidiDownOpener {
    secret: [u8; 32],
    provider_pk: [u8; 32],
    binding: [u8; 32],
    state: Option<TransportState>,
    pending: Vec<u8>,
    ended: bool,
    buf: Vec<u8>,
}

impl BidiDownOpener {
    pub fn new(consumer: &Identity, provider_pk: [u8; 32], binding: [u8; 32]) -> Self {
        Self {
            secret: consumer.secret,
            provider_pk,
            binding,
            state: None,
            pending: Vec::new(),
            ended: false,
            buf: vec![0u8; MAX_NOISE_MSG],
        }
    }

    pub fn is_ended(&self) -> bool {
        self.ended
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<BidiDownItem>, E2eError> {
        if self.ended && !data.is_empty() {
            return Err(E2eError::BadRecord);
        }
        self.pending.extend_from_slice(data);
        let mut items = Vec::new();
        loop {
            if self.pending.len() < 2 {
                break;
            }
            let len = u16::from_be_bytes([self.pending[0], self.pending[1]]) as usize;
            if len == 0 {
                return Err(E2eError::BadRecord);
            }
            if self.pending.len() < 2 + len {
                break;
            }
            let rec = self.pending[2..2 + len].to_vec();
            self.pending.drain(..2 + len);
            if self.ended {
                return Err(E2eError::BadRecord);
            }
            if let Some(tr) = self.state.as_mut() {
                let n = tr.read_message(&rec, &mut self.buf)?;
                if n == 0 {
                    return Err(E2eError::BadRecord);
                }
                match self.buf[0] {
                    BIDI_CHUNK => items.push(BidiDownItem::Chunk(self.buf[1..n].to_vec())),
                    BIDI_ERR => {
                        self.ended = true;
                        #[derive(Deserialize)]
                        struct ErrWire {
                            code: String,
                            message: String,
                        }
                        let e: ErrWire =
                            serde_json::from_slice(&self.buf[1..n]).unwrap_or(ErrWire {
                                code: "ERROR".into(),
                                message: "远端返回了错误".into(),
                            });
                        items.push(BidiDownItem::Error {
                            code: e.code,
                            message: e.message,
                        });
                    }
                    BIDI_EOF => {
                        self.ended = true;
                        items.push(BidiDownItem::Eof);
                    }
                    _ => return Err(E2eError::BadRecord),
                }
            } else {
                let prologue = bidi_down_prologue(&self.binding);
                let mut hs = Builder::new(noise_params()?)
                    .local_private_key(&self.secret)?
                    .prologue(&prologue)?
                    .build_responder()?;
                let n = hs.read_message(&rec, &mut self.buf)?;
                let header: BidiResponseHeader = serde_json::from_slice(&self.buf[..n])
                    .map_err(|e| E2eError::Header(e.to_string()))?;
                if header.v != PROTOCOL_V {
                    return Err(E2eError::Version);
                }
                if hs.get_remote_static() != Some(&self.provider_pk[..]) {
                    return Err(E2eError::WrongPeer);
                }
                self.state = Some(hs.into_transport_mode()?);
                items.push(BidiDownItem::Header(header));
            }
        }
        Ok(items)
    }
}

impl Drop for BidiDownOpener {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn id() -> Identity {
        Identity::generate().unwrap()
    }

    fn header(ch: &str, model: &str) -> RequestHeader {
        RequestHeader::new(ch, model, NOW).unwrap()
    }

    // ── 身份 ──

    #[test]
    fn identity_round_trips_through_hex_and_derives_a_stable_node_id() {
        let a = id();
        let b = Identity::from_hex(&a.secret_hex(), &a.public_hex()).unwrap();
        assert_eq!(a.public(), b.public());
        assert_eq!(a.node_id(), b.node_id());
        assert!(a.node_id().starts_with("node_") && a.node_id().len() == 5 + 32);
        assert_ne!(a.node_id(), id().node_id());

        // 指纹：5 组 4 位十六进制，给人核对。
        let fp = a.fingerprint();
        assert_eq!(fp.len(), 24, "{fp}");
        assert!(fp
            .split('-')
            .all(|g| g.len() == 4 && g.bytes().all(|c| c.is_ascii_hexdigit())));
    }

    #[test]
    fn a_mismatched_or_malformed_key_pair_is_rejected_at_load_time() {
        let a = id();
        let b = id();
        // 私钥和别人的公钥不是一对。
        assert!(Identity::from_hex(&a.secret_hex(), &b.public_hex()).is_err());
        assert!(Identity::from_hex("zz", &a.public_hex()).is_err());
        assert!(Identity::from_hex(&a.secret_hex(), "abcd").is_err());
        assert!(Identity::from_hex("", "").is_err());
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let a = id();
        let shown = format!("{a:?}");
        assert!(!shown.contains(&a.secret_hex()), "{shown}");
        assert!(shown.contains("redacted"));
    }

    // ── 配对码 ──

    #[test]
    fn pairing_secrets_are_long_unbiased_and_unique() {
        let mut seen = std::collections::HashSet::new();
        let mut counts = [0usize; 25];
        for _ in 0..400 {
            let s = generate_pairing_secret().unwrap();
            assert_eq!(s.len(), CODE_LEN);
            assert!(s.bytes().all(|c| CODE_ALPHABET.contains(&c)));
            for c in s.bytes() {
                counts[CODE_ALPHABET.iter().position(|a| *a == c).unwrap()] += 1;
            }
            assert!(seen.insert(s), "400 个码里不该撞");
        }
        // 6400 个字符分到 25 个符号，期望每个 256。取模偏差会让前几个明显偏高。
        for (i, c) in counts.iter().enumerate() {
            assert!((150..=370).contains(c), "符号 {i} 出现 {c} 次，分布不均");
        }
    }

    #[test]
    fn user_typed_codes_are_normalised_and_garbage_is_refused() {
        let s = "CFGHJKMNPQRTVWXY";
        let shown = format_pairing_code(s);
        assert_eq!(shown, "NX-CFGH-JKMN-PQRT-VWXY");
        for typed in [
            shown.as_str(),
            "nx-cfgh-jkmn-pqrt-vwxy",
            "  NX CFGH JKMN PQRT VWXY ",
            "CFGHJKMNPQRTVWXY",
            "nxcfghjkmnpqrtvwxy",
        ] {
            assert_eq!(normalize_pairing_code(typed).as_deref(), Some(s), "{typed}");
        }
        // 码本身就以 NX 开头时，16 位原样保留，18 位才剥前缀。
        assert_eq!(
            normalize_pairing_code("NXCFGHJKMNPQRTVW").as_deref(),
            Some("NXCFGHJKMNPQRTVW")
        );
        assert_eq!(
            normalize_pairing_code("NX-NXCF-GHJK-MNPQ-RTVW").as_deref(),
            Some("NXCFGHJKMNPQRTVW")
        );
        for bad in [
            "",
            "NX-8839",
            "NX-ABCD-EFGH",
            "NX-CFGH-JKMN-PQRT-VWX",
            "NX-CFGH-JKMN-PQRT-VWXYZ",
            "NX-0000-1111-OOOO-IIII",
            "NX-CFGH-JKMN-PQRT-VWX!",
        ] {
            assert!(normalize_pairing_code(bad).is_none(), "{bad:?} 不该被接受");
        }
    }

    #[test]
    fn the_broker_visible_lookup_id_reveals_nothing_usable() {
        let k1 = derive_pairing_keys("CFGHJKMNPQRTVWXY");
        let k2 = derive_pairing_keys("CFGHJKMNPQRTVWXY");
        let k3 = derive_pairing_keys("CFGHJKMNPQRTVWXZ");
        assert_eq!(k1.lookup_id, k2.lookup_id, "同一个码推出同一个 id");
        assert_ne!(k1.lookup_id, k3.lookup_id);
        assert_eq!(k1.lookup_id.len(), 32);
        assert!(!k1.lookup_id.contains("CFGH"), "id 里不能出现码本身");
    }

    fn reg<'a>(keys: &'a PairingKeys, pk: &'a str, ch: &'a [String]) -> Registration<'a> {
        Registration {
            lookup_id: &keys.lookup_id,
            node_id: "node_x",
            pubkey_hex: pk,
            device_name: "家里的台式机",
            channels: ch,
            models: &[],
            expires_at: NOW + 600,
        }
    }

    #[test]
    fn the_registration_mac_pins_every_field_and_needs_the_code() {
        let keys = derive_pairing_keys("CFGHJKMNPQRTVWXY");
        let ch = vec!["claude".to_string()];
        let r = reg(&keys, "aa", &ch);
        let mac = registration_mac(&keys, &r);
        assert!(verify_registration_mac(&keys, &r, &mac));

        // Broker 想换公钥、加通道、改设备名、延长有效期:全都过不了。
        let evil = vec!["claude".to_string(), "chatgpt".to_string()];
        assert!(!verify_registration_mac(
            &keys,
            &reg(&keys, "bb", &ch),
            &mac
        ));
        assert!(!verify_registration_mac(
            &keys,
            &reg(&keys, "aa", &evil),
            &mac
        ));
        let mut renamed = reg(&keys, "aa", &ch);
        renamed.device_name = "别人的机器";
        assert!(!verify_registration_mac(&keys, &renamed, &mac));
        let mut longer = reg(&keys, "aa", &ch);
        longer.expires_at += 1;
        assert!(!verify_registration_mac(&keys, &longer, &mac));
        // 通道 ["a","b"] 与 ["ab"] 不能撞出同一份摘要。
        let split = vec!["a".to_string(), "b".to_string()];
        let joined = vec!["ab".to_string()];
        assert_ne!(
            registration_mac(&keys, &reg(&keys, "aa", &split)),
            registration_mac(&keys, &reg(&keys, "aa", &joined))
        );

        // 不知道码的人用别的钥匙签，过不了。
        let other = derive_pairing_keys("CFGHJKMNPQRTVWXZ");
        assert!(!verify_registration_mac(&other, &r, &mac));
        assert!(!verify_registration_mac(&keys, &r, "not-hex"));
        assert!(!verify_registration_mac(&keys, &r, ""));
    }

    #[test]
    fn confirm_and_ack_macs_bind_the_consumer_key_and_the_provider_key() {
        let keys = derive_pairing_keys("CFGHJKMNPQRTVWXY");
        let c = confirm_mac(&keys, &keys.lookup_id, "pp", "cc", "笔记本");
        assert!(verify_confirm_mac(
            &keys,
            &keys.lookup_id,
            "pp",
            "cc",
            "笔记本",
            &c
        ));
        // 换使用方公钥 / 出借方公钥 / 设备名:不行。
        assert!(!verify_confirm_mac(
            &keys,
            &keys.lookup_id,
            "pp",
            "xx",
            "笔记本",
            &c
        ));
        assert!(!verify_confirm_mac(
            &keys,
            &keys.lookup_id,
            "qq",
            "cc",
            "笔记本",
            &c
        ));
        assert!(!verify_confirm_mac(
            &keys,
            &keys.lookup_id,
            "pp",
            "cc",
            "别的",
            &c
        ));

        let a = ack_mac(&keys, &keys.lookup_id, "cc");
        assert!(verify_ack_mac(&keys, &keys.lookup_id, "cc", &a));
        assert!(!verify_ack_mac(&keys, &keys.lookup_id, "xx", &a));
        // 确认与回执互不通用。
        assert!(!verify_ack_mac(&keys, &keys.lookup_id, "cc", &c));
    }

    // ── 请求 ──

    #[test]
    fn a_request_round_trips_and_reveals_the_authenticated_sender() {
        let (consumer, provider) = (id(), id());
        let h = header("claude", "claude-sonnet-5");
        let body = r#"{"messages":[{"role":"user","content":"你好"}]}"#.as_bytes();
        let sealed = seal_request(&consumer, &provider.public(), &h, body).unwrap();

        let opened = open_request(&provider, &sealed.bytes, NOW).unwrap();
        assert_eq!(opened.header, h);
        assert_eq!(opened.body, body);
        assert_eq!(opened.sender, consumer.public(), "发送者由握手认证");
        assert_eq!(opened.binding, sealed.binding);

        // 密文里不能出现明文。
        let hay = String::from_utf8_lossy(&sealed.bytes);
        assert!(!hay.contains("你好") && !hay.contains("claude-sonnet-5"));
    }

    #[test]
    fn empty_small_and_multi_chunk_bodies_all_survive() {
        let (consumer, provider) = (id(), id());
        for len in [
            0usize,
            1,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            3 * CHUNK + 17,
            1_000_000,
        ] {
            let body: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let sealed =
                seal_request(&consumer, &provider.public(), &header("c", "m"), &body).unwrap();
            let opened = open_request(&provider, &sealed.bytes, NOW).unwrap();
            assert_eq!(opened.body, body, "len={len}");
        }
    }

    #[test]
    fn only_the_intended_provider_can_open_a_request() {
        let (consumer, provider, other) = (id(), id(), id());
        let sealed =
            seal_request(&consumer, &provider.public(), &header("c", "m"), b"secret").unwrap();
        assert!(open_request(&other, &sealed.bytes, NOW).is_err());
        assert!(open_request(&consumer, &sealed.bytes, NOW).is_err());
    }

    #[test]
    fn any_tampering_with_a_request_is_detected() {
        let (consumer, provider) = (id(), id());
        let body = vec![7u8; 3 * CHUNK + 5];
        let sealed = seal_request(&consumer, &provider.public(), &header("c", "m"), &body).unwrap();
        let good = sealed.bytes;

        // 翻转任意位置的一个比特（跳过 2 字节长度前缀会让长度错位，同样应当失败）。
        for pos in [3, 40, 120, good.len() / 2, good.len() - 1] {
            let mut bad = good.clone();
            bad[pos] ^= 0x01;
            assert!(open_request(&provider, &bad, NOW).is_err(), "pos={pos}");
        }
        // 截断：丢掉最后一条记录（Broker 少转了一段）。
        let records = split_records(&good).unwrap();
        let mut cut = Vec::new();
        for r in &records[..records.len() - 1] {
            push_record(&mut cut, r);
        }
        assert!(matches!(
            open_request(&provider, &cut, NOW),
            Err(E2eError::Truncated)
        ));
        // 只剩半条记录。
        assert!(open_request(&provider, &good[..good.len() - 3], NOW).is_err());
        // 调换两条传输记录的顺序。
        let mut swapped = Vec::new();
        push_record(&mut swapped, records[0]);
        push_record(&mut swapped, records[2]);
        push_record(&mut swapped, records[1]);
        for r in &records[3..] {
            push_record(&mut swapped, r);
        }
        assert!(open_request(&provider, &swapped, NOW).is_err());
        // 末尾多塞一条（哪怕是合法的旧记录）。
        let mut extra = good.clone();
        push_record(&mut extra, records[1]);
        assert!(open_request(&provider, &extra, NOW).is_err());
        // 空与垃圾。
        assert!(open_request(&provider, &[], NOW).is_err());
        assert!(open_request(&provider, b"GET / HTTP/1.1\r\n\r\n", NOW).is_err());
    }

    #[test]
    fn a_request_outside_the_time_window_is_refused() {
        let (consumer, provider) = (id(), id());
        let mut h = header("c", "m");
        h.ts = NOW - MAX_SKEW_SECS - 1;
        let old = seal_request(&consumer, &provider.public(), &h, b"x").unwrap();
        assert!(matches!(
            open_request(&provider, &old.bytes, NOW),
            Err(E2eError::ClockSkew)
        ));
        h.ts = NOW + MAX_SKEW_SECS + 1;
        let future = seal_request(&consumer, &provider.public(), &h, b"x").unwrap();
        assert!(matches!(
            open_request(&provider, &future.bytes, NOW),
            Err(E2eError::ClockSkew)
        ));
        h.ts = NOW - MAX_SKEW_SECS;
        let edge = seal_request(&consumer, &provider.public(), &h, b"x").unwrap();
        assert!(open_request(&provider, &edge.bytes, NOW).is_ok());
    }

    #[test]
    fn the_replay_cache_lets_each_request_through_exactly_once() {
        let mut cache = ReplayCache::new();
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert!(cache.check_and_insert(&a, NOW));
        assert!(!cache.check_and_insert(&a, NOW + 1), "同一个请求再来一次");
        assert!(cache.check_and_insert(&b, NOW + 1));
        // 超出保留期之后条目才会过期；此时请求自己的时间戳早就超窗，open_request 会先拒。
        assert!(cache.check_and_insert(&a, NOW + REPLAY_TTL_SECS + 1));
    }

    #[test]
    fn a_captured_request_is_caught_by_the_cache_even_though_it_still_decrypts() {
        let (consumer, provider) = (id(), id());
        let sealed = seal_request(&consumer, &provider.public(), &header("c", "m"), b"x").unwrap();
        let mut cache = ReplayCache::new();
        let first = open_request(&provider, &sealed.bytes, NOW).unwrap();
        assert!(cache.check_and_insert(&first.binding, NOW));
        let again = open_request(&provider, &sealed.bytes, NOW + 5).unwrap();
        assert!(!cache.check_and_insert(&again.binding, NOW + 5));
    }

    // ── 回复 ──

    /// 一个请求 + 它的回复，返回使用方这一侧的 opener 与出借方的 sealer / 握手记录。
    fn exchange() -> (Identity, Identity, ResponseSealer, Vec<u8>, ResponseOpener) {
        let (consumer, provider) = (id(), id());
        let sealed = seal_request(&consumer, &provider.public(), &header("c", "m"), b"q").unwrap();
        let opened = open_request(&provider, &sealed.bytes, NOW).unwrap();
        let (sealer, first) = start_response(
            &provider,
            &opened.sender,
            &opened.binding,
            &opened.header.rid,
        )
        .unwrap();
        let opener = ResponseOpener::new(&consumer, provider.public(), sealed.binding);
        (consumer, provider, sealer, first, opener)
    }

    #[test]
    fn a_streamed_response_round_trips_event_by_event_and_signals_its_end() {
        let (_, _, mut sealer, first, mut opener) = exchange();
        assert!(
            opener.push(&first).unwrap().is_empty(),
            "握手本身不产生事件"
        );

        let mut got = Vec::new();
        for ev in [&b"{\"a\":1}"[..], b"{\"b\":\"\xe4\xbd\xa0\xe5\xa5\xbd\"}"] {
            got.extend(opener.push(&sealer.seal_event(ev).unwrap()).unwrap());
        }
        assert!(!opener.is_ended());
        got.extend(opener.push(&sealer.seal_end().unwrap()).unwrap());
        assert_eq!(
            got,
            vec![
                ResponseItem::Event(b"{\"a\":1}".to_vec()),
                ResponseItem::Event("{\"b\":\"你好\"}".as_bytes().to_vec()),
                ResponseItem::End,
            ]
        );
        assert!(opener.is_ended());
    }

    #[test]
    fn a_huge_event_is_fragmented_and_reassembled() {
        let (_, _, mut sealer, first, mut opener) = exchange();
        opener.push(&first).unwrap();
        let big: Vec<u8> = (0..(5 * CHUNK + 123)).map(|i| (i % 253) as u8).collect();
        let items = opener.push(&sealer.seal_event(&big).unwrap()).unwrap();
        assert_eq!(items, vec![ResponseItem::Event(big)]);
    }

    #[test]
    fn the_response_survives_being_delivered_one_byte_at_a_time() {
        let (_, _, mut sealer, first, mut opener) = exchange();
        let mut wire = first;
        wire.extend(sealer.seal_event(b"{\"x\":1}").unwrap());
        wire.extend(sealer.seal_event(b"{\"y\":2}").unwrap());
        wire.extend(sealer.seal_end().unwrap());
        let mut got = Vec::new();
        for b in &wire {
            got.extend(opener.push(std::slice::from_ref(b)).unwrap());
        }
        assert_eq!(got.len(), 3);
        assert_eq!(got[2], ResponseItem::End);
    }

    #[test]
    fn a_response_cannot_be_moved_to_a_different_request() {
        let (consumer, provider) = (id(), id());
        let req_a = seal_request(&consumer, &provider.public(), &header("c", "m"), b"a").unwrap();
        let req_b = seal_request(&consumer, &provider.public(), &header("c", "m"), b"b").unwrap();
        let opened_a = open_request(&provider, &req_a.bytes, NOW).unwrap();
        let (mut sealer, first) =
            start_response(&provider, &opened_a.sender, &opened_a.binding, "a").unwrap();
        let mut wire = first;
        wire.extend(sealer.seal_event(b"{\"for\":\"A\"}").unwrap());

        // 请求 B 的使用方收到了为 A 生成的回复：绑定不同，握手就解不开。
        let mut opener_b = ResponseOpener::new(&consumer, provider.public(), req_b.binding);
        assert!(opener_b.push(&wire).is_err());
        // 请求 A 自己的使用方当然能收。
        let mut opener_a = ResponseOpener::new(&consumer, provider.public(), req_a.binding);
        assert_eq!(opener_a.push(&wire).unwrap().len(), 1);
    }

    #[test]
    fn a_response_from_anyone_but_the_pinned_provider_is_refused() {
        let (consumer, provider, impostor) = (id(), id(), id());
        let sealed = seal_request(&consumer, &provider.public(), &header("c", "m"), b"q").unwrap();
        // 冒名者知道使用方公钥与握手哈希（Broker 都看得到），照样生成一份“回复”。
        let (mut fake, first) =
            start_response(&impostor, &consumer.public(), &sealed.binding, "r").unwrap();
        let mut wire = first;
        wire.extend(fake.seal_event(b"{\"evil\":true}").unwrap());
        let mut opener = ResponseOpener::new(&consumer, provider.public(), sealed.binding);
        assert!(matches!(opener.push(&wire), Err(E2eError::WrongPeer)));
    }

    #[test]
    fn response_truncation_reordering_and_trailing_data_are_detected() {
        let (_, _, mut sealer, first, mut opener) = exchange();
        opener.push(&first).unwrap();
        let e1 = sealer.seal_event(b"{\"n\":1}").unwrap();
        let e2 = sealer.seal_event(b"{\"n\":2}").unwrap();
        let end = sealer.seal_end().unwrap();

        // 少了结束标记：调用方凭 is_ended() 判断被截断。
        let mut o = opener;
        let got = o.push(&e1).unwrap();
        assert_eq!(got.len(), 1);
        assert!(!o.is_ended(), "没收到结束标记就不能算正常结束");

        // 乱序（先 e2 后 e1）解不开。
        let (_, _, mut s2, f2, mut o2) = exchange();
        o2.push(&f2).unwrap();
        let a = s2.seal_event(b"1").unwrap();
        let b = s2.seal_event(b"2").unwrap();
        assert!(o2.push(&b).is_err());
        let _ = a;

        // 结束之后再来数据。
        o.push(&e2).unwrap();
        o.push(&end).unwrap();
        assert!(o.is_ended());
        assert!(o.push(&e1).is_err());
    }

    #[test]
    fn a_flipped_bit_in_a_response_is_detected() {
        let (_, _, mut sealer, first, mut opener) = exchange();
        opener.push(&first).unwrap();
        let mut ev = sealer.seal_event(b"{\"secret\":\"x\"}").unwrap();
        let mid = ev.len() / 2;
        ev[mid] ^= 0x40;
        assert!(opener.push(&ev).is_err());
    }

    // ── 持有证明 ──

    #[test]
    fn only_the_holder_of_the_private_key_passes_the_ownership_proof() {
        let node = id();
        let challenge = PopChallenge::new().unwrap();
        let proof = pop_prove(&node, &challenge.public_hex(), &challenge.nonce_hex()).unwrap();
        challenge
            .verify(&node.node_id(), &node.public(), &proof)
            .unwrap();

        // 冒名者声称自己是 node，但证明只能用自己的私钥做。
        let impostor = id();
        let fake = pop_prove(&impostor, &challenge.public_hex(), &challenge.nonce_hex()).unwrap();
        assert!(challenge
            .verify(&node.node_id(), &node.public(), &fake)
            .is_err());
        // 冒名者拿自己的公钥去配别人的 node_id，id 与公钥对不上。
        assert!(challenge
            .verify(&node.node_id(), &impostor.public(), &fake)
            .is_err());
        // 把合法证明挪到另一次题目上（重放）。
        let other = PopChallenge::new().unwrap();
        assert!(other
            .verify(&node.node_id(), &node.public(), &proof)
            .is_err());
        // 垃圾。
        assert!(challenge
            .verify(&node.node_id(), &node.public(), b"junk")
            .is_err());
    }
}
