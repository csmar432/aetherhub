//! 可选的独立隧道端口的 TLS。
//!
//! 出借隧道默认经 Broker 的 HTTP 入口升级建立（前面的 Caddy 终结 HTTPS），用不到这里。只有部署者
//! 额外开了独立隧道端口（`AETHERHUB_PORT_TUNNEL`）时，Broker 才自己终结 TLS。
//!
//! 隧道里跑的内容本身已经是端到端加密的密文，TLS 是在它外面再包一层，保护的是元数据
//! （谁在线、通道和模型清单、配对确认）不被路上的人看到，并让出借方确认自己连的真是 Broker。
//!
//! Broker 一侧读证书文件，并随文件更新热加载（证书由 Caddy / certbot 自动续期，不能让续期后
//! 还得重启服务）；客户端一侧用系统根证书，与走 HTTPS 的那部分一致。

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::{info, warn};

/// 默认每隔多久看一次证书文件有没有更新。
pub const RELOAD_INTERVAL: Duration = Duration::from_secs(60);

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// ───────────────────────── 客户端 ─────────────────────────

fn load_pem_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("读取证书文件 {} 失败：{e}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析证书文件 {} 失败：{e}", path.display()))
}

fn connector_from_roots(roots: RootCertStore) -> Result<TlsConnector, String> {
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS 协议版本不可用：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// 出借方连 Broker 用的 TLS 连接器：信任系统根证书。
/// 自建 Broker 用私有 CA 签发时，把 CA 的 PEM 路径放在 `NEXUS_EXTRA_CA_FILE` 里。
pub fn client_connector() -> Result<TlsConnector, String> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    if !native.errors.is_empty() {
        warn!("读取系统证书库时有 {} 处错误，已忽略", native.errors.len());
    }
    roots.add_parsable_certificates(native.certs);
    if let Ok(path) = std::env::var("NEXUS_EXTRA_CA_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            for cert in load_pem_certs(Path::new(path))? {
                roots
                    .add(cert)
                    .map_err(|e| format!("NEXUS_EXTRA_CA_FILE 里的证书无效：{e}"))?;
            }
        }
    }
    if roots.is_empty() {
        return Err("系统证书库里没有可用的根证书，无法验证协调服务器".to_string());
    }
    connector_from_roots(roots)
}

/// 只信任给定证书的连接器。测试用。
pub fn connector_trusting(certs: Vec<CertificateDer<'static>>) -> Result<TlsConnector, String> {
    let mut roots = RootCertStore::empty();
    for c in certs {
        roots.add(c).map_err(|e| format!("证书无效：{e}"))?;
    }
    connector_from_roots(roots)
}

pub fn server_name(host: &str) -> Result<ServerName<'static>, String> {
    ServerName::try_from(host.to_string()).map_err(|e| format!("主机名 {host} 不合法：{e}"))
}

// ───────────────────────── 服务端 ─────────────────────────

#[derive(Debug, Clone)]
pub struct CertFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl CertFiles {
    fn stamp(&self) -> Option<(SystemTime, SystemTime)> {
        let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        Some((m(&self.cert)?, m(&self.key)?))
    }
}

pub fn load_certified_key(files: &CertFiles) -> Result<CertifiedKey, String> {
    let chain = load_pem_certs(&files.cert)?;
    if chain.is_empty() {
        return Err(format!("证书文件 {} 里没有证书", files.cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|e| format!("读取私钥 {} 失败：{e}", files.key.display()))?;
    let signing = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| format!("不支持的私钥类型：{e}"))?;
    let ck = CertifiedKey::new(chain, signing);
    // 证书和私钥必须是一对：续期时两个文件不是同一瞬间写好的，读到一半就拿去用会让所有连接握手失败。
    ck.keys_match()
        .map_err(|e| format!("证书与私钥对不上：{e}"))?;
    Ok(ck)
}

struct Resolver {
    current: RwLock<Arc<CertifiedKey>>,
}

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolver")
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.current.read().ok().map(|g| Arc::clone(&g))
    }
}

/// 建立接受器，并启动热加载：文件更新后新连接自动换用新证书，已建立的连接不受影响。
pub fn server_acceptor(
    files: CertFiles,
    reload_every: Duration,
) -> Result<(TlsAcceptor, tokio::task::JoinHandle<()>), String> {
    let first = load_certified_key(&files)?;
    let resolver = Arc::new(Resolver {
        current: RwLock::new(Arc::new(first)),
    });
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS 协议版本不可用：{e}"))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);

    let mut seen = files.stamp();
    let watcher = tokio::spawn(async move {
        loop {
            tokio::time::sleep(reload_every).await;
            let now = files.stamp();
            if now.is_none() || now == seen {
                continue;
            }
            match load_certified_key(&files) {
                Ok(ck) => {
                    if let Ok(mut g) = resolver.current.write() {
                        *g = Arc::new(ck);
                    }
                    seen = now;
                    info!("隧道 TLS 证书已更新并重新加载");
                }
                // 不更新 seen：下一轮再试（续期时两个文件常常先后写入）。
                Err(e) => warn!("隧道 TLS 证书更新后读取失败，继续使用旧证书: {e}"),
            }
        }
    });
    Ok((TlsAcceptor::from(Arc::new(config)), watcher))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    pub(crate) struct TestCert {
        pub cert_pem: String,
        pub key_pem: String,
        pub der: CertificateDer<'static>,
    }

    pub(crate) fn make_cert(names: &[&str]) -> TestCert {
        let ck = rcgen::generate_simple_self_signed(
            names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
        .unwrap();
        TestCert {
            cert_pem: ck.cert.pem(),
            key_pem: ck.key_pair.serialize_pem(),
            der: ck.cert.der().clone(),
        }
    }

    fn write_files(dir: &Path, c: &TestCert) -> CertFiles {
        let files = CertFiles {
            cert: dir.join("tunnel.crt"),
            key: dir.join("tunnel.key"),
        };
        std::fs::write(&files.cert, &c.cert_pem).unwrap();
        std::fs::write(&files.key, &c.key_pem).unwrap();
        files
    }

    /// 起一个 TLS 回显服务,返回地址。
    async fn echo_server(acceptor: TlsAcceptor) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(sock).await {
                        let mut buf = [0u8; 64];
                        if let Ok(n) = tls.read(&mut buf).await {
                            let _ = tls.write_all(&buf[..n]).await;
                            let _ = tls.shutdown().await;
                        }
                    }
                });
            }
        });
        addr
    }

    async fn dial(
        connector: &TlsConnector,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(addr).await?;
        connector
            .connect(server_name("localhost").unwrap(), tcp)
            .await
    }

    fn tmp() -> tempdir::Dir {
        tempdir::Dir::new()
    }

    /// 极简临时目录(避免为测试再加一个依赖)。
    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let p = std::env::temp_dir().join(format!("nexus-tls-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&p).unwrap();
                Self(p)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[tokio::test]
    async fn a_client_that_trusts_the_certificate_talks_over_tls() {
        let dir = tmp();
        let c = make_cert(&["localhost"]);
        let files = write_files(&dir.0, &c);
        let (acceptor, _w) = server_acceptor(files, RELOAD_INTERVAL).unwrap();
        let addr = echo_server(acceptor).await;

        let connector = connector_trusting(vec![c.der.clone()]).unwrap();
        let mut tls = dial(&connector, addr)
            .await
            .expect("受信任的证书应当握手成功");
        tls.write_all(b"hello").await.unwrap();
        let mut got = [0u8; 5];
        tls.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }

    #[tokio::test]
    async fn an_untrusted_or_impersonating_server_is_rejected() {
        let dir = tmp();
        let real = make_cert(&["localhost"]);
        let fake = make_cert(&["localhost"]);
        let files = write_files(&dir.0, &fake);
        let (acceptor, _w) = server_acceptor(files, RELOAD_INTERVAL).unwrap();
        let addr = echo_server(acceptor).await;

        // 客户端只信任真证书:冒充者拿着另一张(同名)自签证书,过不了。
        let connector = connector_trusting(vec![real.der]).unwrap();
        assert!(dial(&connector, addr).await.is_err());

        // 证书里没有这个主机名,同样过不了。
        let other = make_cert(&["other.example"]);
        let dir2 = tmp();
        let (acceptor, _w2) =
            server_acceptor(write_files(&dir2.0, &other), RELOAD_INTERVAL).unwrap();
        let addr2 = echo_server(acceptor).await;
        let connector = connector_trusting(vec![other.der]).unwrap();
        assert!(
            dial(&connector, addr2).await.is_err(),
            "主机名不匹配必须失败"
        );
    }

    #[tokio::test]
    async fn a_renewed_certificate_is_picked_up_without_a_restart() {
        let dir = tmp();
        let first = make_cert(&["localhost"]);
        let files = write_files(&dir.0, &first);
        let (acceptor, _w) = server_acceptor(files.clone(), Duration::from_millis(50)).unwrap();
        let addr = echo_server(acceptor).await;

        let both = |c: &TestCert| connector_trusting(vec![c.der.clone()]).unwrap();
        assert!(dial(&both(&first), addr).await.is_ok());

        // 续期:换成新证书。
        tokio::time::sleep(Duration::from_millis(1100)).await; // 保证 mtime 变化
        let second = make_cert(&["localhost"]);
        std::fs::write(&files.cert, &second.cert_pem).unwrap();
        std::fs::write(&files.key, &second.key_pem).unwrap();

        let mut ok = false;
        for _ in 0..100 {
            if dial(&both(&second), addr).await.is_ok() {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ok, "新证书应当在不重启的情况下生效");
        // 旧证书不再被服务端出示。
        assert!(dial(&both(&first), addr).await.is_err());
    }

    #[tokio::test]
    async fn a_half_written_renewal_keeps_the_old_certificate() {
        let dir = tmp();
        let first = make_cert(&["localhost"]);
        let files = write_files(&dir.0, &first);
        let (acceptor, _w) = server_acceptor(files.clone(), Duration::from_millis(50)).unwrap();
        let addr = echo_server(acceptor).await;

        // 证书先换了、私钥还没换:两者对不上,不能拿去用。
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let second = make_cert(&["localhost"]);
        std::fs::write(&files.cert, &second.cert_pem).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let connector = connector_trusting(vec![first.der.clone()]).unwrap();
        assert!(
            dial(&connector, addr).await.is_ok(),
            "对不上的新证书不该生效"
        );

        // 私钥也换了,恢复一致后新证书生效。
        std::fs::write(&files.key, &second.key_pem).unwrap();
        let connector = connector_trusting(vec![second.der.clone()]).unwrap();
        let mut ok = false;
        for _ in 0..100 {
            if dial(&connector, addr).await.is_ok() {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ok);
    }

    #[test]
    fn bad_certificate_files_fail_loudly_at_startup() {
        let dir = tmp();
        let c = make_cert(&["localhost"]);
        let files = write_files(&dir.0, &c);
        assert!(load_certified_key(&files).is_ok());

        let other = make_cert(&["localhost"]);
        std::fs::write(&files.key, &other.key_pem).unwrap();
        assert!(load_certified_key(&files).unwrap_err().contains("对不上"));

        std::fs::write(&files.cert, "not a pem").unwrap();
        assert!(load_certified_key(&files).is_err());
        let missing = CertFiles {
            cert: dir.0.join("nope.crt"),
            key: dir.0.join("nope.key"),
        };
        assert!(load_certified_key(&missing).is_err());
    }
}
