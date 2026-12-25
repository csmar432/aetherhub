//! Claude 这一条通道自己的出站。
//!
//! 其它通道继续用网关里那个 reqwest。这里只服务打到 Anthropic 自己域名的请求：
//! 推理走 Claude Code 2.1.220 在 macOS 上抓到的 Node/OpenSSL ClientHello（ALPN
//! 只有 `http/1.1`，带 OCSP 和 SCT），换票和读资料走同一套密码套件，但不带
//! ALPN、OCSP、SCT。请求在这条 TLS 上按 HTTP/1.1 自己写，头的大小写才会原样
//! 到达上游。

use std::net::SocketAddr;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use boring2::ssl::{SslConnector, SslCurve, SslMethod, SslVersion};
use boring2::x509::store::X509StoreBuilder;
use boring2::x509::X509;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::http1;

pub use crate::http1::{Profile, Response, TransportError};

/// 由本地网关同步过来的可选出站代理（`http://`、`https://`、`socks5://`、`socks5h://`）。
///
/// Claude 订阅通道自己走 BoringSSL 写 HTTP/1.1，不能交给 reqwest；但用户配了网关出站代理时，
/// TCP 连接要先穿过这个代理（HTTP CONNECT 或 SOCKS5 隧道），再在连通的字节流上叠一模一样的
/// BoringSSL 握手——这样上游看到的 TLS ClientHello 丝毫不变。
static OUTBOUND_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

pub fn set_outbound_proxy(proxy_url: Option<String>) {
    let clean = proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let slot = OUTBOUND_PROXY.get_or_init(|| RwLock::new(None));
    *slot.write().expect("claude outbound proxy") = clean;
}

pub fn current_outbound_proxy() -> Option<String> {
    OUTBOUND_PROXY
        .get()
        .and_then(|s| s.read().expect("claude outbound proxy").clone())
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// Claude Code 2.1.220 的密码套件，顺序按抓包。TLS 1.3 的三套写在最前：
/// BoringSSL 的 `set_cipher_list` 不会自己补上它们。
const CIPHERS: &str = "TLS_AES_128_GCM_SHA256:\
TLS_AES_256_GCM_SHA384:\
TLS_CHACHA20_POLY1305_SHA256:\
ECDHE-ECDSA-AES128-GCM-SHA256:\
ECDHE-RSA-AES128-GCM-SHA256:\
ECDHE-ECDSA-AES256-GCM-SHA384:\
ECDHE-RSA-AES256-GCM-SHA384:\
ECDHE-ECDSA-CHACHA20-POLY1305:\
ECDHE-RSA-CHACHA20-POLY1305:\
ECDHE-ECDSA-AES128-SHA:\
ECDHE-RSA-AES128-SHA:\
ECDHE-ECDSA-AES256-SHA:\
ECDHE-RSA-AES256-SHA:\
AES128-GCM-SHA256:\
AES256-GCM-SHA384:\
AES128-SHA:\
AES256-SHA";

const SIGALGS: &str = "ecdsa_secp256r1_sha256:\
rsa_pss_rsae_sha256:\
rsa_pkcs1_sha256:\
ecdsa_secp384r1_sha384:\
rsa_pss_rsae_sha384:\
rsa_pkcs1_sha384:\
rsa_pss_rsae_sha512:\
rsa_pkcs1_sha512:\
rsa_pkcs1_sha1";

const CURVES: &[SslCurve] = &[SslCurve::X25519, SslCurve::SECP256R1, SslCurve::SECP384R1];

/// `api.anthropic.com` 才换这套握手。供应商即使讲 Messages，域名不是这家就不动。
pub fn is_anthropic_api(base_url: &str) -> bool {
    let rest = base_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = rest.split(['/', ':', '?', '#']).next().unwrap_or("").trim();
    host.eq_ignore_ascii_case("api.anthropic.com")
}

pub async fn request(
    profile: Profile,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<Response, TransportError> {
    request_with_proxy(profile, method, url, headers, body, None).await
}

/// 带可选账号级代理覆盖的出站请求：`proxy_override` 为 `Some` 时优先走该代理，
/// 为 `None` 时回退全局 `current_outbound_proxy()`。
pub async fn request_with_proxy(
    profile: Profile,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    proxy_override: Option<&str>,
) -> Result<Response, TransportError> {
    let (host, port, path) = split_url(url).map_err(http1::fail)?;
    let deadline = match profile {
        Profile::Control => Some(Instant::now() + CONTROL_TIMEOUT),
        Profile::Inference => None,
    };
    let stream = connect(profile, &host, port, deadline, proxy_override).await?;
    http1::exchange(
        stream,
        http1::ExchangeRequest {
            profile,
            method,
            host: &host,
            port,
            path: &path,
            headers,
            body,
            deadline,
        },
    )
    .await
}

fn split_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("只走 https：{url}"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            let port = port
                .parse::<u16>()
                .map_err(|_| format!("端口无效：{port}"))?;
            (host.to_string(), port)
        }
        _ => (hostport.to_string(), 443),
    };
    if host.is_empty() {
        return Err("缺少主机名".into());
    }
    let path = if path.is_empty() {
        "/".to_string()
    } else {
        path
    };
    Ok((host, port, path))
}

async fn connect(
    profile: Profile,
    host: &str,
    port: u16,
    deadline: Option<Instant>,
    proxy_override: Option<&str>,
) -> Result<tokio_boring2::SslStream<TcpStream>, TransportError> {
    let effective_proxy = proxy_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(current_outbound_proxy);
    let tcp = match effective_proxy {
        Some(proxy) if !is_bypass_host(host) => {
            connect_via_proxy(&proxy, host, port, deadline).await?
        }
        _ => connect_any(host, port, deadline, "连接 Anthropic 超时").await?,
    };
    tcp.set_nodelay(true).ok();
    let mut conf = connector(profile)
        .configure()
        .map_err(|err| http1::fail(err.to_string()))?;
    conf.set_enable_ech_grease(false);
    let handshake = tokio_boring2::connect(conf, host, tcp);
    bounded(handshake, deadline, CONNECT_TIMEOUT, "TLS 握手超时")
        .await
        .map_err(|err| {
            if err.timeout {
                err
            } else {
                http1::fail(format!("TLS 握手失败：{}", err.message))
            }
        })
}

fn is_bypass_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProxyKind {
    Http,
    Socks5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedProxy {
    kind: ProxyKind,
    host: String,
    port: u16,
    auth: Option<(String, String)>,
}

fn parse_proxy_url(raw: &str) -> Result<ParsedProxy, String> {
    let raw = raw.trim();
    let (kind, rest) = if let Some(r) = raw.strip_prefix("http://") {
        (ProxyKind::Http, r)
    } else if raw.starts_with("https://") {
        return Err(format!(
            "不支持 https:// 代理（避免在明文 TCP 上发送代理凭据，请改用 http://、socks5:// 或 socks5h://）：{raw}"
        ));
    } else if let Some(r) = raw
        .strip_prefix("socks5h://")
        .or_else(|| raw.strip_prefix("socks5://"))
    {
        (ProxyKind::Socks5, r)
    } else {
        return Err(format!(
            "不支持的代理协议（支持 http://、socks5://、socks5h://）：{raw}"
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (auth, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            let (u, p) = userinfo.split_once(':').unwrap_or((userinfo, ""));
            (Some((percent_decode(u), percent_decode(p))), hp)
        }
        None => (None, authority),
    };
    let (host, port_str) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, tail) = v6
            .split_once(']')
            .ok_or_else(|| format!("代理 IPv6 地址格式错误：{raw}"))?;
        let p = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("代理地址缺少端口号：{raw}"))?;
        (h, p)
    } else {
        hostport
            .rsplit_once(':')
            .ok_or_else(|| format!("代理地址缺少端口号：{raw}"))?
    };
    if host.is_empty() {
        return Err(format!("代理地址缺少主机名：{raw}"));
    }
    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("代理端口无效：{port_str}"))?;
    Ok(ParsedProxy {
        kind,
        host: host.to_string(),
        port,
        auth,
    })
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn connect_via_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
    deadline: Option<Instant>,
) -> Result<TcpStream, TransportError> {
    let proxy = parse_proxy_url(proxy_url).map_err(http1::fail)?;
    let mut tcp = connect_any(&proxy.host, proxy.port, deadline, "连接本地出站代理超时")
        .await
        .map_err(|e| {
            if e.timeout {
                e
            } else {
                http1::fail(format!(
                    "连不上出站代理 {}:{}（{}）",
                    proxy.host, proxy.port, e.message
                ))
            }
        })?;
    tcp.set_nodelay(true).ok();

    match proxy.kind {
        ProxyKind::Http => {
            http_connect_tunnel(&mut tcp, &proxy, target_host, target_port, deadline).await?
        }
        ProxyKind::Socks5 => {
            socks5_connect_tunnel(&mut tcp, &proxy, target_host, target_port, deadline).await?
        }
    }
    Ok(tcp)
}

async fn http_connect_tunnel(
    tcp: &mut TcpStream,
    proxy: &ParsedProxy,
    target_host: &str,
    target_port: u16,
    deadline: Option<Instant>,
) -> Result<(), TransportError> {
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((user, pass)) = &proxy.auth {
        let token =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");

    let handshake = async {
        tcp.write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        // 逐字节读到 `\r\n\r\n` 为止，绝不多读后面属于 TLS 握手的字节。
        let mut hdr = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            if hdr.len() >= 16 * 1024 {
                return Err("出站代理返回的响应头过大".to_string());
            }
            let n = tcp.read(&mut byte).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("出站代理在完成 CONNECT 握手前关闭了连接".to_string());
            }
            hdr.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&hdr);
        let first_line = text.lines().next().unwrap_or("");
        let status = first_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if !(200..300).contains(&status) {
            return Err(format!("出站代理拒绝了 CONNECT 请求（{first_line}）"));
        }
        Ok::<(), String>(())
    };

    bounded(
        handshake,
        deadline,
        CONNECT_TIMEOUT,
        "代理 CONNECT 握手超时",
    )
    .await
}

async fn socks5_connect_tunnel(
    tcp: &mut TcpStream,
    proxy: &ParsedProxy,
    target_host: &str,
    target_port: u16,
    deadline: Option<Instant>,
) -> Result<(), TransportError> {
    let handshake = async {
        if let Some((user, pass)) = &proxy.auth {
            tcp.write_all(&[0x05, 0x02, 0x00, 0x02])
                .await
                .map_err(|e| e.to_string())?;
            let mut method = [0u8; 2];
            tcp.read_exact(&mut method)
                .await
                .map_err(|e| e.to_string())?;
            if method[0] != 0x05 {
                return Err("SOCKS5 代理返回了无效的协议版本".to_string());
            }
            match method[1] {
                0x00 => {}
                0x02 => {
                    let ub = user.as_bytes();
                    let pb = pass.as_bytes();
                    if ub.len() > 255 || pb.len() > 255 {
                        return Err("SOCKS5 代理用户名或密码过长".to_string());
                    }
                    let mut auth_pkt = Vec::with_capacity(3 + ub.len() + pb.len());
                    auth_pkt.push(0x01);
                    auth_pkt.push(ub.len() as u8);
                    auth_pkt.extend_from_slice(ub);
                    auth_pkt.push(pb.len() as u8);
                    auth_pkt.extend_from_slice(pb);
                    tcp.write_all(&auth_pkt).await.map_err(|e| e.to_string())?;
                    let mut auth_res = [0u8; 2];
                    tcp.read_exact(&mut auth_res)
                        .await
                        .map_err(|e| e.to_string())?;
                    if auth_res[1] != 0x00 {
                        return Err("SOCKS5 代理账号或密码错误".to_string());
                    }
                }
                _ => return Err("SOCKS5 代理不支持免密或账号密码认证".to_string()),
            }
        } else {
            tcp.write_all(&[0x05, 0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
            let mut method = [0u8; 2];
            tcp.read_exact(&mut method)
                .await
                .map_err(|e| e.to_string())?;
            if method != [0x05, 0x00] {
                return Err("SOCKS5 代理要求身份认证".to_string());
            }
        }

        // 用 ATYP=0x03（域名）把域名交给代理解析（等价 socks5h），避免本机 DNS 污染。
        let host_clean = target_host.trim_start_matches('[').trim_end_matches(']');
        let mut req = Vec::with_capacity(7 + host_clean.len());
        req.extend_from_slice(&[0x05, 0x01, 0x00]);
        if let Ok(ip) = host_clean.parse::<std::net::IpAddr>() {
            match ip {
                std::net::IpAddr::V4(v4) => {
                    req.push(0x01);
                    req.extend_from_slice(&v4.octets());
                }
                std::net::IpAddr::V6(v6) => {
                    req.push(0x04);
                    req.extend_from_slice(&v6.octets());
                }
            }
        } else {
            let hb = host_clean.as_bytes();
            if hb.len() > 255 {
                return Err("目标主机名过长".to_string());
            }
            req.push(0x03);
            req.push(hb.len() as u8);
            req.extend_from_slice(hb);
        }
        req.extend_from_slice(&target_port.to_be_bytes());
        tcp.write_all(&req).await.map_err(|e| e.to_string())?;

        let mut head = [0u8; 4];
        tcp.read_exact(&mut head).await.map_err(|e| e.to_string())?;
        if head[0] != 0x05 || head[1] != 0x00 {
            return Err(format!("SOCKS5 代理连接目标失败（code={}）", head[1]));
        }
        match head[3] {
            0x01 => {
                let mut skip = [0u8; 4 + 2];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x04 => {
                let mut skip = [0u8; 16 + 2];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x03 => {
                let mut len = [0u8; 1];
                tcp.read_exact(&mut len).await.map_err(|e| e.to_string())?;
                let mut skip = vec![0u8; len[0] as usize + 2];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            other => return Err(format!("SOCKS5 代理返回了未知地址类型：{other}")),
        }
        Ok::<(), String>(())
    };

    bounded(handshake, deadline, CONNECT_TIMEOUT, "SOCKS5 代理握手超时").await
}

async fn resolve(
    host: &str,
    port: u16,
    deadline: Option<Instant>,
) -> Result<Vec<SocketAddr>, TransportError> {
    let lookup = tokio::net::lookup_host((host, port));
    let addrs: Vec<SocketAddr> = bounded(lookup, deadline, CONNECT_TIMEOUT, "解析主机超时")
        .await?
        .collect();
    if addrs.is_empty() {
        return Err(http1::fail(format!("解析不到 {host}")));
    }
    Ok(addrs)
}

async fn connect_any(
    host: &str,
    port: u16,
    deadline: Option<Instant>,
    timeout_msg: &str,
) -> Result<TcpStream, TransportError> {
    let addrs = resolve(host, port, deadline).await?;
    let mut last_err: Option<TransportError> = None;
    for addr in addrs {
        match bounded(
            TcpStream::connect(addr),
            deadline,
            CONNECT_TIMEOUT,
            timeout_msg,
        )
        .await
        {
            Ok(tcp) => return Ok(tcp),
            Err(err) => {
                let expired = deadline.is_some_and(|d| Instant::now() >= d);
                last_err = Some(err);
                if expired {
                    break;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| http1::fail(format!("解析不到 {host}"))))
}

async fn bounded<F, T, E>(
    fut: F,
    deadline: Option<Instant>,
    cap: Duration,
    timeout_msg: &str,
) -> Result<T, TransportError>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    let mut wait = cap;
    if let Some(deadline) = deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(http1::timed_out(timeout_msg));
        }
        wait = wait.min(left);
    }
    match tokio::time::timeout(wait, fut).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(http1::fail(err.to_string())),
        Err(_) => Err(http1::timed_out(timeout_msg)),
    }
}

fn connector(profile: Profile) -> &'static SslConnector {
    static INFERENCE: OnceLock<SslConnector> = OnceLock::new();
    static CONTROL: OnceLock<SslConnector> = OnceLock::new();
    let slot = match profile {
        Profile::Inference => &INFERENCE,
        Profile::Control => &CONTROL,
    };
    slot.get_or_init(|| build_connector(profile).expect("Claude TLS 上下文初始化失败"))
}

fn build_connector(profile: Profile) -> Result<SslConnector, boring2::error::ErrorStack> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())?;
    builder.set_cipher_list(CIPHERS)?;
    builder.set_curves(CURVES)?;
    builder.set_sigalgs_list(SIGALGS)?;
    builder.set_grease_enabled(false);
    builder.set_permute_extensions(false);
    builder.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_max_proto_version(Some(SslVersion::TLS1_3))?;
    builder.set_key_shares_limit(1);
    if matches!(profile, Profile::Inference) {
        builder.set_alpn_protos(b"\x08http/1.1")?;
        builder.enable_ocsp_stapling();
        builder.enable_signed_cert_timestamps();
    }
    install_roots(&mut builder);
    Ok(builder.build())
}

/// 用系统信任库，公司的解密代理证书也认。装不上就留 BoringSSL 的默认路径。
fn install_roots(builder: &mut boring2::ssl::SslConnectorBuilder) {
    let loaded = rustls_native_certs::load_native_certs();
    if loaded.certs.is_empty() {
        return;
    }
    let Ok(mut store) = X509StoreBuilder::new() else {
        return;
    };
    let mut added = 0;
    for der in &loaded.certs {
        if let Ok(cert) = X509::from_der(der.as_ref()) {
            if store.add_cert(cert).is_ok() {
                added += 1;
            }
        }
    }
    if added > 0 {
        builder.set_cert_store(store.build());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_anthropic_itself_uses_this_handshake() {
        assert!(is_anthropic_api("https://api.anthropic.com"));
        assert!(is_anthropic_api("https://api.anthropic.com/v1/messages"));
        assert!(is_anthropic_api("https://API.ANTHROPIC.COM:443"));
        assert!(!is_anthropic_api("https://api.anthropic.com.evil.test"));
        assert!(!is_anthropic_api("https://platform.claude.com"));
        assert!(!is_anthropic_api("https://relay.example/anthropic"));
    }

    /// 抓本机 ClientHello，核对密码套件和曲线。不连外网。
    #[tokio::test]
    async fn inference_hello_matches_the_node_cipher_list() {
        let hello = capture(Profile::Inference).await;
        assert_eq!(
            hello.ciphers,
            vec![
                0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8, 0xc009,
                0xc013, 0xc00a, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
            ],
            "ciphers {:04x?}\nextensions {:04x?}",
            hello.ciphers,
            hello.extensions
        );
        assert_eq!(hello.groups, vec![0x001d, 0x0017, 0x0018], "{hello:?}");
        assert_eq!(hello.alpn, vec!["http/1.1".to_string()], "{hello:?}");
        assert!(
            hello.extensions.iter().all(|id| !is_grease(*id)),
            "grease in {hello:?}"
        );
        let mut extensions = hello.extensions.clone();
        extensions.retain(|id| *id != 21);
        assert_eq!(
            extensions,
            vec![0, 23, 65281, 10, 11, 35, 16, 5, 13, 18, 51, 45, 43],
            "{hello:?}"
        );
    }

    #[tokio::test]
    async fn control_hello_omits_alpn_ocsp_and_sct() {
        let hello = capture(Profile::Control).await;
        let mut extensions = hello.extensions.clone();
        extensions.retain(|id| *id != 21);
        assert_eq!(
            extensions,
            vec![0, 23, 65281, 10, 11, 35, 13, 51, 45, 43],
            "{hello:?}"
        );
        assert!(hello.alpn.is_empty(), "{hello:?}");
        assert!(!hello.extensions.contains(&16), "{hello:?}");
        assert!(hello.extensions.iter().all(|id| !is_grease(*id)));
    }

    #[derive(Debug)]
    struct Hello {
        ciphers: Vec<u16>,
        extensions: Vec<u16>,
        groups: Vec<u16>,
        alpn: Vec<String>,
    }

    fn is_grease(id: u16) -> bool {
        id & 0x0f0f == 0x0a0a
    }

    async fn capture(profile: Profile) -> Hello {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::io::AsyncReadExt::read(&mut sock, &mut buf),
            )
            .await
            .expect("client hello timed out")
            .unwrap();
            buf.truncate(n);
            buf
        });
        let pending = tokio::spawn(async move {
            let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut conf = connector(profile).configure().unwrap();
            conf.set_enable_ech_grease(false);
            let _ = tokio_boring2::connect(conf, "api.anthropic.com", tcp).await;
        });
        let buf = accept.await.unwrap();
        pending.abort();
        parse_hello(&buf)
            .unwrap_or_else(|err| panic!("{err}; bytes {:02x?}", &buf[..buf.len().min(64)]))
    }

    fn parse_hello(buf: &[u8]) -> Result<Hello, String> {
        if buf.len() < 5 || buf[0] != 0x16 {
            return Err(format!("not a handshake record ({})", buf.len()));
        }
        let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
        let body = buf
            .get(5..5 + rec_len)
            .ok_or_else(|| "truncated record".to_string())?;
        if body.first() != Some(&0x01) {
            return Err("not a ClientHello".into());
        }
        let mut i = 4 + 2 + 32;
        if i >= body.len() {
            return Err("truncated after random".into());
        }
        let sid_len = body[i] as usize;
        i += 1 + sid_len;
        let cs_len = u16_at(body, i)? as usize;
        i += 2;
        let mut ciphers = Vec::new();
        let cs = body
            .get(i..i + cs_len)
            .ok_or_else(|| "truncated ciphers".to_string())?;
        for pair in cs.chunks(2) {
            if pair.len() == 2 {
                ciphers.push(u16::from_be_bytes([pair[0], pair[1]]));
            }
        }
        i += cs_len;
        let comp_len = *body.get(i).ok_or("truncated compression")? as usize;
        i += 1 + comp_len;
        let ext_len = u16_at(body, i)? as usize;
        i += 2;
        let ext_end = i + ext_len;
        if ext_end > body.len() {
            return Err("truncated extensions".into());
        }
        let mut extensions = Vec::new();
        let mut groups = Vec::new();
        let mut alpn = Vec::new();
        while i + 4 <= ext_end {
            let typ = u16_at(body, i)?;
            let len = u16_at(body, i + 2)? as usize;
            i += 4;
            let data = body
                .get(i..i + len)
                .ok_or_else(|| format!("truncated extension {typ}"))?;
            if typ == 10 {
                groups = parse_u16_list(data);
            }
            if typ == 16 {
                alpn = parse_alpn(data);
            }
            extensions.push(typ);
            i += len;
        }
        Ok(Hello {
            ciphers,
            extensions,
            groups,
            alpn,
        })
    }

    fn u16_at(buf: &[u8], i: usize) -> Result<u16, String> {
        let pair = buf.get(i..i + 2).ok_or_else(|| "short u16".to_string())?;
        Ok(u16::from_be_bytes([pair[0], pair[1]]))
    }

    fn parse_u16_list(data: &[u8]) -> Vec<u16> {
        if data.len() < 2 {
            return Vec::new();
        }
        let n = u16::from_be_bytes([data[0], data[1]]) as usize;
        data.get(2..2 + n)
            .unwrap_or(&[])
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect()
    }

    fn parse_alpn(data: &[u8]) -> Vec<String> {
        if data.len() < 2 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut p = 2;
        let end = 2 + u16::from_be_bytes([data[0], data[1]]) as usize;
        while p < end && p < data.len() {
            let n = data[p] as usize;
            p += 1;
            if p + n > data.len() {
                break;
            }
            out.push(String::from_utf8_lossy(&data[p..p + n]).into_owned());
            p += n;
        }
        out
    }

    #[test]
    fn parses_http_and_socks5_proxy_urls() {
        let p = parse_proxy_url("http://127.0.0.1:7890").unwrap();
        assert_eq!(p.kind, ProxyKind::Http);
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 7890);
        assert_eq!(p.auth, None);

        let s = parse_proxy_url("socks5h://alice:sec@localhost:1080/").unwrap();
        assert_eq!(s.kind, ProxyKind::Socks5);
        assert_eq!(s.host, "localhost");
        assert_eq!(s.port, 1080);
        assert_eq!(s.auth, Some(("alice".into(), "sec".into())));

        let v6 = parse_proxy_url("socks5://[::1]:7891").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 7891);

        assert!(parse_proxy_url("ftp://127.0.0.1:21").is_err());
        assert!(parse_proxy_url("http://127.0.0.1").is_err());

        // 代理用户名/密码包含 %40(@)、%3A(:)、%2F(/)、%25(%)、%23(#) 时必须正确 percent-decode。
        let encoded =
            parse_proxy_url("http://user%40corp%3A1:p%40ss%3Aw%2Fo%25r%23d@proxy.example.com:8080")
                .unwrap();
        assert_eq!(encoded.kind, ProxyKind::Http);
        assert_eq!(encoded.host, "proxy.example.com");
        assert_eq!(encoded.port, 8080);
        assert_eq!(
            encoded.auth,
            Some(("user@corp:1".into(), "p@ss:w/o%r#d".into()))
        );
    }

    #[tokio::test]
    async fn http_connect_tunnel_preserves_exact_tls_client_hello_after_200() {
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();

        let accept = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req_buf.push(b[0]);
            }
            let req_text = String::from_utf8_lossy(&req_buf);
            assert!(
                req_text.starts_with("CONNECT api.anthropic.com:443 HTTP/1.1\r\n"),
                "{req_text}"
            );
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();

            let mut hello_buf = vec![0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut hello_buf))
                .await
                .unwrap()
                .unwrap();
            hello_buf.truncate(n);
            hello_buf
        });

        let proxy_url = format!("http://127.0.0.1:{proxy_port}");
        let pending = tokio::spawn(async move {
            let tcp = connect_via_proxy(&proxy_url, "api.anthropic.com", 443, None)
                .await
                .unwrap();
            let mut conf = connector(Profile::Inference).configure().unwrap();
            conf.set_enable_ech_grease(false);
            let _ = tokio_boring2::connect(conf, "api.anthropic.com", tcp).await;
        });

        let hello_bytes = accept.await.unwrap();
        pending.abort();
        let hello = parse_hello(&hello_bytes).unwrap();
        assert_eq!(hello.alpn, vec!["http/1.1".to_string()]);
        assert_eq!(hello.groups, vec![0x001d, 0x0017, 0x0018]);
    }

    #[tokio::test]
    async fn socks5_tunnel_completes_domain_handshake_and_streams_client_hello() {
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();

        let accept = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).await.unwrap();

            let mut cmd = [0u8; 4];
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(cmd, [0x05, 0x01, 0x00, 0x03]); // CONNECT + DOMAIN
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.unwrap();
            let mut domain = vec![0u8; dlen[0] as usize];
            sock.read_exact(&mut domain).await.unwrap();
            assert_eq!(domain, b"api.anthropic.com");
            let mut port_bytes = [0u8; 2];
            sock.read_exact(&mut port_bytes).await.unwrap();
            assert_eq!(u16::from_be_bytes(port_bytes), 443);

            // Reply success bound 0.0.0.0:0
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();

            let mut hello_buf = vec![0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut hello_buf))
                .await
                .unwrap()
                .unwrap();
            hello_buf.truncate(n);
            hello_buf
        });

        let proxy_url = format!("socks5h://127.0.0.1:{proxy_port}");
        let pending = tokio::spawn(async move {
            let tcp = connect_via_proxy(&proxy_url, "api.anthropic.com", 443, None)
                .await
                .unwrap();
            let mut conf = connector(Profile::Inference).configure().unwrap();
            conf.set_enable_ech_grease(false);
            let _ = tokio_boring2::connect(conf, "api.anthropic.com", tcp).await;
        });

        let hello_bytes = accept.await.unwrap();
        pending.abort();
        let hello = parse_hello(&hello_bytes).unwrap();
        assert_eq!(hello.alpn, vec!["http/1.1".to_string()]);
    }
}
