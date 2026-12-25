//! 本地网关的统一出站代理与 HTTP 客户端池。
//!
//! 以前各通道自己建一个 `OnceLock<reqwest::Client>` 并硬编码 `.no_proxy()`：
//! - 好处：避免每次轮询状态时重复读 macOS 系统根证书库（每次 100~300ms）；
//! - 缺陷：当用户没开 Clash / Surge 的 TUN 虚拟网卡、只开了本地 HTTP 或 SOCKS5 代理端口
//!   （如 `127.0.0.1:7890`）时，网关所有通道都强制直连、全线超时。
//!
//! 这里把客户端缓存收口成「按当前 `proxy_url` 缓存一份」：
//! - 代理配置没变时，直接 `clone()` 复用已有客户端（零证书库开销、共享 HTTP/2 连接池）；
//! - 用户在网关设置里改了 `proxy_url` 后，热更新当前槽位并同步给 `aetherhub-claude` 的
//!   BoringSSL 传输层，**不用重启网关**，下一发请求立刻按新代理（或直连）走；
//! - 本机回环与内网地址（`127.0.0.1`、`localhost`、`::1`、局域网 Ollama）自动绕过代理。

use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

pub const BYPASS_LOCAL: &str = "localhost,127.0.0.1,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16";
const FAIL_CLOSED_PROXY: &str = "http://127.0.0.1:1";

/// 按账号分桶隔离的最大出站连接池数量（超出时按 FIFO 淘汰最老槽位）。
/// 支持 Clash Verge 多端口节点池（80+ 独立出口监听器）而不频繁淘汰连接池。
const MAX_SCOPED_CLIENTS: usize = 256;

/// 允许跨 HTTPS / WSS 共享的基础设施与边缘负载均衡白名单 Cookie。
/// 严禁混入业务会话 Cookie，防止多路径状态串扰（对齐官方 `codex-rs` 的受控 Cookie 罐）。
const INFRA_COOKIE_ALLOWLIST: &[&str] = &[
    "__cf_bm",
    "__cflb",
    "__cfruid",
    "__cfseq",
    "__cfwaitingroom",
    "__oailb",
    "_cfuvid",
    "cf_clearance",
    "cf_ob_info",
    "cf_use_ob",
];

#[derive(Default)]
struct CachedSlot {
    configured: bool,
    proxy_url: Option<String>,
    client: Option<reqwest::Client>,
}

#[derive(Default)]
struct ScopedPool {
    order: VecDeque<(Option<String>, String)>,
    clients: BTreeMap<(Option<String>, String), reqwest::Client>,
}

impl ScopedPool {
    fn clear(&mut self) {
        self.order.clear();
        self.clients.clear();
    }

    fn get_or_insert(
        &mut self,
        wanted_proxy: Option<String>,
        key: &str,
        build: impl FnOnce(Option<&str>) -> reqwest::Client,
    ) -> reqwest::Client {
        let composite = (wanted_proxy.clone(), key.to_string());
        if let Some(existing) = self.clients.get(&composite) {
            return existing.clone();
        }
        let client = build(wanted_proxy.as_deref());
        if self.clients.len() >= MAX_SCOPED_CLIENTS {
            if let Some(oldest) = self.order.pop_front() {
                self.clients.remove(&oldest);
            }
        }
        self.order.push_back(composite.clone());
        self.clients.insert(composite, client.clone());
        client
    }
}

tokio::task_local! {
    static ACCOUNT_PROXY_OVERRIDE: Option<String>;
}

static MAIN_SLOT: OnceLock<RwLock<CachedSlot>> = OnceLock::new();
static H2C_SLOT: OnceLock<RwLock<CachedSlot>> = OnceLock::new();
static MEDIA_SLOT: OnceLock<RwLock<CachedSlot>> = OnceLock::new();
static SCOPED_H2_POOL: OnceLock<Mutex<ScopedPool>> = OnceLock::new();
static SCOPED_H1_POOL: OnceLock<Mutex<ScopedPool>> = OnceLock::new();
static INFRA_COOKIES: OnceLock<Mutex<BTreeMap<String, BTreeMap<String, String>>>> = OnceLock::new();
static CONFIGURED_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();
static ACCOUNT_PROXY_MAP: OnceLock<RwLock<BTreeMap<String, String>>> = OnceLock::new();
static ACCOUNT_MACHINE_PIN_MAP: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
/// 强隔离守卫：开启后，未绑定独立代理节点的账号拒绝回退到全局代理/本机直连。
static STRICT_PROXY_ISOLATION: AtomicBool = AtomicBool::new(false);

/// 更新全局运行时「账号 → 固定 64 位 hex 机器码」映射表（键自动归一化为小写）。
pub fn set_account_machine_pins(pins: HashMap<String, String>) {
    let mut cleaned = HashMap::with_capacity(pins.len());
    for (k, v) in pins {
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_ascii_lowercase();
        if !key.is_empty() && !val.is_empty() {
            cleaned.insert(key, val);
        }
    }
    let lock = ACCOUNT_MACHINE_PIN_MAP.get_or_init(|| RwLock::new(HashMap::new()));
    *lock.write().expect("account machine pin map") = cleaned;
}

/// 查询某 `scope`（如 `"trae:abc"`、`"cursor:alice@example.com"`、`"provider:id"`、`"doubao:name"`）是否绑定了固定机器码：
/// 1. 精确匹配小写 `scope`；
/// 2. 显式平台别名映射（`chatgpt` ↔ `codex`，`provider` ↔ 内置号池前缀）；
/// 3. 兼容旧库未加前缀的裸账号键（按 `:` 剥去平台前缀匹配裸键，但新写入一律使用 `{canonical}:{id/label}` 命名空间键，避免跨平台串号）。
pub fn pinned_machine_id_for_scope(scope: &str) -> Option<String> {
    let trimmed = scope.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let map_lock = ACCOUNT_MACHINE_PIN_MAP.get()?;
    let map = map_lock.read().expect("account machine pin map");
    let lookup = |k: &str| -> Option<String> {
        map.get(k)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(pin) = lookup(&trimmed) {
        return Some(pin);
    }
    if let Some((raw_plat, raw_rest)) = trimmed.split_once(':') {
        let plat = raw_plat.trim();
        let rest = raw_rest.trim();
        if !plat.is_empty() && !rest.is_empty() {
            if let Some(pin) = lookup(&format!("{plat}:{rest}")) {
                return Some(pin);
            }
            if plat == "chatgpt" {
                if let Some(pin) = lookup(&format!("codex:{rest}")) {
                    return Some(pin);
                }
            } else if plat == "codex" {
                if let Some(pin) = lookup(&format!("chatgpt:{rest}")) {
                    return Some(pin);
                }
            } else if plat == "provider" {
                for spec in crate::provider::BUILTIN_POOL_SPECS {
                    if let Some(pin) = lookup(&format!("{}:{rest}", spec.id)) {
                        return Some(pin);
                    }
                }
            } else if crate::provider::builtin_pool_spec(plat).is_some() {
                if let Some(pin) = lookup(&format!("provider:{rest}")) {
                    return Some(pin);
                }
            }
            // 向后兼容旧版用户库里裸写的机器码键。
            if let Some(pin) = lookup(rest) {
                return Some(pin);
            }
        }
    }
    if let Some((_, tail)) = trimmed.rsplit_once(':') {
        let bare = tail.trim();
        if !bare.is_empty() {
            if let Some(pin) = lookup(bare) {
                return Some(pin);
            }
        }
    }
    None
}

/// 从账号绑定的 64 位 hex 机器码确定性派生合法 RFC 4122 UUIDv4（`xxxxxxxx-xxxx-4xxx-8xxx-xxxxxxxxxxxx`），
/// 供需要 UUID 形态设备 ID 的通道（ChatGPT / Qoder / Amazon Quick）使用。
pub fn pinned_uuid_for_scope(scope: &str) -> Option<String> {
    let pin = pinned_machine_id_for_scope(scope)?;
    let hex: String = if pin.len() >= 32 && pin.bytes().take(32).all(|b| b.is_ascii_hexdigit()) {
        pin[..32].to_ascii_lowercase()
    } else {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(pin.as_bytes());
        let mut s = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    };
    Some(format!(
        "{}-{}-4{}-8{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    ))
}

/// 使用加密安全随机数生成 64 位小写十六进制机器码（32 字节随机熵）。
pub fn generate_machine_id_hex() -> String {
    use rand::Rng as _;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn set_strict_proxy_isolation(enabled: bool) {
    let prev = STRICT_PROXY_ISOLATION.swap(enabled, Ordering::SeqCst);
    if prev != enabled {
        if let Some(pool) = SCOPED_H2_POOL.get() {
            pool.lock().expect("scoped h2 pool").clear();
        }
        if let Some(pool) = SCOPED_H1_POOL.get() {
            pool.lock().expect("scoped h1 pool").clear();
        }
        clear_infra_cookies();
    }
}

fn clear_infra_cookies() {
    if let Some(store) = INFRA_COOKIES.get() {
        store.lock().expect("infra cookie jar").clear();
    }
}

fn normalize_proxy_fail_closed(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    match normalize_proxy_url(Some(trimmed)) {
        Ok(Some(norm)) => Some(norm),
        Ok(None) => None,
        Err(err) => {
            tracing::error!(
                %err,
                proxy = trimmed,
                "出站代理配置无效，按 Fail-Closed 阻断外部直连"
            );
            Some(FAIL_CLOSED_PROXY.to_string())
        }
    }
}

fn fail_closed_client() -> reqwest::Client {
    let dead =
        reqwest::Proxy::all(FAIL_CLOSED_PROXY).expect("static fail-closed proxy URL is valid");
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .no_proxy()
        .proxy(dead)
        .build()
        .expect("static fail-closed reqwest client")
}

pub fn strict_proxy_isolation_enabled() -> bool {
    STRICT_PROXY_ISOLATION.load(Ordering::SeqCst)
}

/// 在 `ACCOUNT_PROXY_MAP` 中按严格平台前缀规则查找已绑定的代理 URL：
/// - 若 `scope_key` 含 `:`（如 `"cursor:alice@gmail.com"`），仅匹配精确平台前缀键与显式别名对
///   （`chatgpt` ↔ `codex`），绝不剥离前缀回退到裸账号/裸邮箱键，杜绝跨平台代理串流与强隔离绕过。
/// - 若 `scope_key` 不含 `:`，仅精确匹配该键（大小写不敏感）。
fn lookup_bound_proxy<'a>(map: &'a BTreeMap<String, String>, scope_key: &str) -> Option<&'a str> {
    let trimmed = scope_key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(hit) = map.get(trimmed).or_else(|| map.get(&lower)) {
        return Some(hit.as_str());
    }
    if let Some((raw_plat, raw_rest)) = trimmed.split_once(':') {
        let plat = raw_plat.trim().to_ascii_lowercase();
        let rest = raw_rest.trim().to_ascii_lowercase();
        if !plat.is_empty() && !rest.is_empty() {
            if let Some(hit) = map.get(&format!("{plat}:{rest}")) {
                return Some(hit.as_str());
            }
            if plat == "chatgpt" {
                if let Some(hit) = map.get(&format!("codex:{rest}")) {
                    return Some(hit.as_str());
                }
            } else if plat == "codex" {
                if let Some(hit) = map.get(&format!("chatgpt:{rest}")) {
                    return Some(hit.as_str());
                }
            }
        }
    }
    None
}

/// 检查某 `scope_key` 是否已绑定独立代理节点（或处于任务级代理覆盖中）。
pub fn has_bound_proxy_for_scope(scope_key: &str) -> bool {
    if let Ok(Some(_)) = ACCOUNT_PROXY_OVERRIDE.try_with(Clone::clone) {
        return true;
    }
    let trimmed = scope_key.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(map_lock) = ACCOUNT_PROXY_MAP.get() else {
        return false;
    };
    let map = map_lock.read().expect("account proxy map");
    lookup_bound_proxy(&map, trimmed).is_some()
}
#[cfg(test)]
pub(crate) static TEST_PROXY_MAP_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
pub(crate) static TEST_MACHINE_PIN_LOCK: Mutex<()> = Mutex::new(());

/// 校验并规整用户输入的出站代理地址。空字符串返回 `Ok(None)`（表示直连）。
pub fn normalize_proxy_url(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .or_else(|| lower.strip_prefix("socks5://"))
        .or_else(|| lower.strip_prefix("socks5h://"))
        .ok_or_else(|| {
            "代理地址需以 http://、https://、socks5:// 或 socks5h:// 开头，例如 http://127.0.0.1:7890"
                .to_string()
        })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, port_str) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, tail) = v6
            .split_once(']')
            .ok_or_else(|| "代理 IPv6 地址缺少右括号 `]`".to_string())?;
        let p = tail
            .strip_prefix(':')
            .ok_or_else(|| "代理地址缺少端口号，例如 [::1]:7890".to_string())?;
        (h, p)
    } else {
        hostport
            .rsplit_once(':')
            .ok_or_else(|| "代理地址缺少端口号，例如 http://127.0.0.1:7890".to_string())?
    };
    if host.trim().is_empty() {
        return Err("代理地址缺少主机名".to_string());
    }
    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("代理端口无效：{port_str}"))?;
    let _ = port;

    // 让 reqwest::Proxy 自己也校验一遍，确保构建客户端时绝不会失败。
    reqwest::Proxy::all(trimmed).map_err(|e| format!("代理地址格式不合法：{e}"))?;
    Ok(Some(trimmed.to_string()))
}

/// 当前网关生效的出站代理地址（任务级账号节点覆盖优先，否则取全局出站代理，`None` = 直连）。
pub fn current_proxy() -> Option<String> {
    if let Ok(Some(overridden)) = ACCOUNT_PROXY_OVERRIDE.try_with(Clone::clone) {
        return Some(overridden);
    }
    CONFIGURED_PROXY
        .get()
        .and_then(|s| s.read().expect("configured proxy").clone())
}

/// 在当前异步任务作用域内临时指定账号级代理节点。
pub async fn with_account_proxy<F, T>(proxy_url: Option<String>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let normalized = normalize_proxy_fail_closed(proxy_url.as_deref());
    ACCOUNT_PROXY_OVERRIDE.scope(normalized, fut).await
}

/// 更新账号级代理节点映射表（键统一归一化为小写，推荐使用 `"{platform}:{account_id}"`）。
pub fn set_account_proxy_map(entries: BTreeMap<String, String>) {
    let mut cleaned = BTreeMap::new();
    for (k, v) in entries {
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Some(norm) = normalize_proxy_fail_closed(Some(&v)) {
            cleaned.insert(key, norm);
        }
    }
    let lock = ACCOUNT_PROXY_MAP.get_or_init(|| RwLock::new(BTreeMap::new()));
    let changed = {
        let mut guard = lock.write().expect("account proxy map");
        let changed = *guard != cleaned;
        *guard = cleaned;
        changed
    };
    if let Some(pool) = SCOPED_H2_POOL.get() {
        pool.lock().expect("scoped h2 pool").clear();
    }
    if let Some(pool) = SCOPED_H1_POOL.get() {
        pool.lock().expect("scoped h1 pool").clear();
    }
    if changed {
        clear_infra_cookies();
    }
}

/// 解析某个 `scope_key`（如 `"chatgpt:acc_1"`、`"cursor:alice@example.com"`）应走的出站代理：
/// 1. 任务级 `with_account_proxy` 覆盖；
/// 2. 账号级绑定表 `ACCOUNT_PROXY_MAP`（按精确平台前缀与 `chatgpt`↔`codex` 显式映射匹配，绝不剥离前缀回退裸键）；
/// 3. 强隔离守卫开启时对未绑定账号（含空 `scope_key`）Fail-Closed；否则回退全局 `CONFIGURED_PROXY`。
pub fn resolve_proxy_for_scope(scope_key: &str) -> Option<String> {
    if let Ok(Some(overridden)) = ACCOUNT_PROXY_OVERRIDE.try_with(Clone::clone) {
        return Some(overridden);
    }
    let trimmed = scope_key.trim();
    if !trimmed.is_empty() {
        if let Some(map_lock) = ACCOUNT_PROXY_MAP.get() {
            let map = map_lock.read().expect("account proxy map");
            if let Some(hit) = lookup_bound_proxy(&map, trimmed) {
                return Some(hit.to_string());
            }
        }
    }
    if strict_proxy_isolation_enabled() {
        // 强隔离兜底：未绑定独立代理节点（含空 scope）时绝不静默回退到全局代理或本机直连，指向本机死端口 Fail-Closed。
        tracing::warn!(
            scope = trimmed,
            "强隔离守卫已拦截：账号未绑定独立代理节点，拒绝回退至全局线路或直连"
        );
        return Some(FAIL_CLOSED_PROXY.to_string());
    }
    CONFIGURED_PROXY
        .get()
        .and_then(|s| s.read().expect("configured proxy").clone())
}

/// 更新全局出站代理（同时同步给 Claude 订阅通道的 BoringSSL 传输层与 Gemini 网页通道）。
/// 返回代理设置是否真的发生了变化（变化时调用方可以刷新通道表）。
pub fn set_outbound_proxy(proxy_url: Option<String>) -> bool {
    let normalized = normalize_proxy_fail_closed(proxy_url.as_deref());
    let cfg_lock = CONFIGURED_PROXY.get_or_init(|| RwLock::new(None));
    {
        let mut guard = cfg_lock.write().expect("configured proxy");
        if *guard == normalized {
            aetherhub_claude::transport::set_outbound_proxy(normalized);
            aetherhub_gemini_web::set_outbound_proxy(guard.clone());
            return false;
        }
        *guard = normalized.clone();
    }
    aetherhub_claude::transport::set_outbound_proxy(normalized.clone());
    aetherhub_gemini_web::set_outbound_proxy(normalized);
    if let Some(pool) = SCOPED_H2_POOL.get() {
        pool.lock().expect("scoped h2 pool").clear();
    }
    if let Some(pool) = SCOPED_H1_POOL.get() {
        pool.lock().expect("scoped h1 pool").clear();
    }
    clear_infra_cookies();
    true
}

/// 应用出站代理策略。
///
/// **Fail-Closed 铁律**：一旦配置了非空 `proxy_url`，若代理解析异常，绝不静默回退 `no_proxy()`
/// 暴露宿主机真实直连 IP（CPA #7026 / sub2api #9111），而是强制指向本机死端口 `127.0.0.1:1` 立即阻断。
fn apply_proxy(builder: reqwest::ClientBuilder, proxy_url: Option<&str>) -> reqwest::ClientBuilder {
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => match reqwest::Proxy::all(url) {
            Ok(proxy) => {
                let proxy = match reqwest::NoProxy::from_string(BYPASS_LOCAL) {
                    Some(no_proxy) => proxy.no_proxy(Some(no_proxy)),
                    None => proxy,
                };
                builder.no_proxy().proxy(proxy)
            }
            Err(err) => {
                tracing::error!(%err, proxy = url, "出站代理配置无效，按 Fail-Closed 阻断外部直连");
                let dead = reqwest::Proxy::all("http://127.0.0.1:1")
                    .expect("static fail-closed proxy URL is valid");
                builder.no_proxy().proxy(dead)
            }
        },
        None => builder.no_proxy(),
    }
}

fn get_or_build(
    slot_cell: &'static OnceLock<RwLock<CachedSlot>>,
    build_fn: impl FnOnce(Option<&str>) -> reqwest::Client,
) -> reqwest::Client {
    // 任务级账号代理覆盖绝不写入全局共享槽位，避免并发任务互相污染/抖动连接池。
    if let Ok(Some(overridden)) = ACCOUNT_PROXY_OVERRIDE.try_with(Clone::clone) {
        return build_fn(Some(overridden.as_str()));
    }
    let wanted = CONFIGURED_PROXY
        .get()
        .and_then(|s| s.read().expect("configured proxy").clone());
    let lock = slot_cell.get_or_init(|| RwLock::new(CachedSlot::default()));
    {
        let guard = lock.read().expect("client slot read");
        if guard.configured && guard.proxy_url == wanted {
            if let Some(c) = &guard.client {
                return c.clone();
            }
        }
    }
    let mut guard = lock.write().expect("client slot write");
    if guard.configured && guard.proxy_url == wanted {
        if let Some(c) = &guard.client {
            return c.clone();
        }
    }
    let built = build_fn(wanted.as_deref());
    guard.configured = true;
    guard.proxy_url = wanted;
    guard.client = Some(built.clone());
    built
}

/// 网关主出站客户端（无账号态的供应商或公共探测使用）。
pub fn http_client() -> reqwest::Client {
    get_or_build(&MAIN_SLOT, |proxy| {
        let b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .http2_keep_alive_interval(Duration::from_secs(10))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true);
        apply_proxy(b, proxy).build().unwrap_or_else(|err| {
            tracing::error!(%err, "http_client 构建失败，按 Fail-Closed 阻断直连");
            fail_closed_client()
        })
    })
}

/// 按 `(通道, 账号)` 隔离的 HTTP/2 出站客户端池：杜绝不同订阅账号的 Bearer Token 在同一条
/// TCP/TLS 多路复用连接上交错发送（CPA #7961）。
pub fn http_client_for_account(scope_key: &str) -> reqwest::Client {
    let key = scope_key.trim();
    if key.is_empty() {
        if ACCOUNT_PROXY_OVERRIDE
            .try_with(Clone::clone)
            .ok()
            .flatten()
            .is_none()
            && strict_proxy_isolation_enabled()
        {
            tracing::warn!(
                "强隔离守卫已拦截：http_client_for_account 收到空 scope_key，按 Fail-Closed 阻断直连"
            );
            return fail_closed_client();
        }
        return http_client();
    }
    let wanted = resolve_proxy_for_scope(key);
    let pool = SCOPED_H2_POOL.get_or_init(|| Mutex::new(ScopedPool::default()));
    pool.lock()
        .expect("scoped h2 pool")
        .get_or_insert(wanted, key, |proxy| {
            let b = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .http2_keep_alive_interval(Duration::from_secs(10))
                .http2_keep_alive_timeout(Duration::from_secs(10))
                .http2_keep_alive_while_idle(true);
            apply_proxy(b, proxy).build().unwrap_or_else(|err| {
                tracing::error!(%err, scope = key, "按账号 HTTP/2 客户端构建失败，按 Fail-Closed 阻断直连");
                fail_closed_client()
            })
        })
}

/// 按 `(通道, 账号)` 隔离的纯 HTTP/1.1 Keep-Alive 客户端池（不宣告 `h2` ALPN，对齐 Antigravity
/// 官方 `language_server` 行为；`idle_timeout` 建议 `<= 210s` 低于 Google GFE 240s 断连线）。
pub fn http1_client_for_account(scope_key: &str, idle_timeout: Duration) -> reqwest::Client {
    let trimmed = scope_key.trim();
    if trimmed.is_empty()
        && ACCOUNT_PROXY_OVERRIDE
            .try_with(Clone::clone)
            .ok()
            .flatten()
            .is_none()
        && strict_proxy_isolation_enabled()
    {
        tracing::warn!(
            "强隔离守卫已拦截：http1_client_for_account 收到空 scope_key，按 Fail-Closed 阻断直连"
        );
        return fail_closed_client();
    }
    let key = format!("{trimmed}:{}s", idle_timeout.as_secs());
    let wanted = resolve_proxy_for_scope(trimmed);
    let pool = SCOPED_H1_POOL.get_or_init(|| Mutex::new(ScopedPool::default()));
    pool.lock()
        .expect("scoped h1 pool")
        .get_or_insert(wanted, &key, |proxy| {
            let b = reqwest::Client::builder()
                .http1_only()
                .pool_idle_timeout(idle_timeout)
                .connect_timeout(Duration::from_secs(15));
            apply_proxy(b, proxy).build().unwrap_or_else(|err| {
                tracing::error!(%err, scope = trimmed, "按账号 HTTP/1.1 客户端构建失败，按 Fail-Closed 阻断直连");
                fail_closed_client()
            })
        })
}

fn is_allowed_infra_cookie(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    INFRA_COOKIE_ALLOWLIST.contains(&lower.as_str()) || lower.starts_with("cf_chl_")
}

/// 从上游 HTTP / WebSocket 握手响应头中吸收白名单边缘路由 Cookie（如 `__oailb`, `__cflb`, `__cf_bm`）。
pub fn absorb_infra_set_cookies<'a, I>(scope_key: &str, set_cookies: I)
where
    I: IntoIterator<Item = &'a str>,
{
    let scope = scope_key.trim().to_ascii_lowercase();
    if scope.is_empty() {
        return;
    }
    let store = INFRA_COOKIES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = store.lock().expect("infra cookie jar");
    if guard.len() >= 256 && !guard.contains_key(&scope) {
        if let Some(first_key) = guard.keys().next().cloned() {
            guard.remove(&first_key);
        }
    }
    let jar = guard.entry(scope).or_default();
    for raw in set_cookies {
        let mut parts = raw.split(';');
        let first_pair = parts.next().unwrap_or("").trim();
        let Some((name, value)) = first_pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || !is_allowed_infra_cookie(name)
            || name.contains('\r')
            || name.contains('\n')
            || value.contains('\r')
            || value.contains('\n')
        {
            continue;
        }
        let lower_name = name.to_ascii_lowercase();
        let expired = parts.any(|attr| {
            let Some((ak, av)) = attr.trim().split_once('=') else {
                return false;
            };
            ak.trim().eq_ignore_ascii_case("max-age")
                && av.trim().parse::<i64>().is_ok_and(|secs| secs <= 0)
        });
        if value.is_empty() || value.eq_ignore_ascii_case("deleted") || expired {
            jar.remove(&lower_name);
        } else {
            jar.insert(lower_name, value.to_string());
        }
    }
}

/// 取出该账号当前积累的边缘路由 `Cookie` 请求头值（跨 HTTPS 与 WSS 共享边缘亲和性）。
pub fn infra_cookie_header(scope_key: &str) -> Option<String> {
    let scope = scope_key.trim().to_ascii_lowercase();
    if scope.is_empty() {
        return None;
    }
    let store = INFRA_COOKIES.get()?;
    let guard = store.lock().expect("infra cookie jar");
    let jar = guard.get(&scope)?;
    if jar.is_empty() {
        return None;
    }
    let joined = jar
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    Some(joined)
}

/// 强制 HTTP/2 prior-knowledge（或 ALPN h2）的 Cursor 分流客户端。
pub fn h2_prior_client() -> reqwest::Client {
    get_or_build(&H2C_SLOT, |proxy| {
        // 注意：经 HTTP 代理时代理握手本身是 HTTP/1.1 CONNECT，不能设 http2_prior_knowledge（那是明文 h2c），
        // 对 https 目标由 TLS ALPN 自然谈出 h2，同时兼容直连与代理模式。
        let b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(12))
            .http2_keep_alive_interval(Duration::from_secs(10))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true);
        apply_proxy(b, proxy).build().unwrap_or_else(|err| {
            tracing::error!(%err, "h2_prior_client 构建失败，按 Fail-Closed 阻断直连");
            fail_closed_client()
        })
    })
}

/// 媒体大文件下载客户端（带 120s 超时，同样跟随网关出站代理）。
pub fn media_http_client() -> Result<reqwest::Client, String> {
    Ok(get_or_build(&MEDIA_SLOT, |proxy| {
        let b = reqwest::Client::builder().timeout(Duration::from_secs(120));
        apply_proxy(b, proxy).build().unwrap_or_else(|err| {
            tracing::error!(%err, "media_http_client 构建失败，按 Fail-Closed 阻断直连");
            fail_closed_client()
        })
    }))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyTestOutcome {
    pub ok: bool,
    pub proxy_url: String,
    pub latency_ms: u64,
    pub message: String,
}

/// 出口 IP 与风控地区探测结果（支持测直连或任意代理节点）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitIpProbe {
    pub ok: bool,
    pub proxy_url: Option<String>,
    pub ip: Option<String>,
    pub country: Option<String>,
    pub colo: Option<String>,
    pub latency_ms: u64,
    /// 对 Antigravity / ChatGPT 的地区风控适配判断。
    pub risk_level: String,
    pub risk_hint: String,
}

/// 探测直连或指定代理节点的真实出口 IP、国家/地区、机房与防风控适配建议。
pub async fn probe_exit_ip(raw_proxy: Option<&str>) -> Result<ExitIpProbe, String> {
    let proxy_url = normalize_proxy_url(raw_proxy)?;
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(10));
    if let Some(ref url) = proxy_url {
        let proxy = reqwest::Proxy::all(url).map_err(|e| format!("代理格式无效：{e}"))?;
        builder = builder.no_proxy().proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| format!("初始化探测客户端失败：{e}"))?;

    let started = Instant::now();
    let resp = client
        .get("https://www.cloudflare.com/cdn-cgi/trace")
        .send()
        .await
        .map_err(|e| format!("出口 IP 探测失败：{e}"))?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let body = resp.text().await.unwrap_or_default();

    let mut ip: Option<String> = None;
    let mut country: Option<String> = None;
    let mut colo: Option<String> = None;
    for line in body.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            match k.trim() {
                "ip" => ip = Some(v.to_string()),
                "loc" => country = Some(v.to_ascii_uppercase()),
                "colo" => colo = Some(v.to_string()),
                _ => {}
            }
        }
    }

    let (risk_level, risk_hint) = match country.as_deref() {
        Some("CN" | "HK" | "MO" | "RU" | "BY" | "IR" | "KP") => (
            "high".to_string(),
            "受限地区：Antigravity / ChatGPT / Claude 易触发地区拦截或风控，建议换 US / JP / SG / TW / UK / DE 节点".to_string(),
        ),
        Some("US" | "JP" | "SG" | "TW" | "KR" | "UK" | "GB" | "DE" | "NL" | "CA" | "AU") => (
            "low".to_string(),
            "推荐线路：适合作为 Antigravity / ChatGPT / Cursor 账号固定绑定线路".to_string(),
        ),
        Some(other) => (
            "medium".to_string(),
            format!("可用地区（{other}）：建议固定单号单线，避免同号跨国跳 IP"),
        ),
        None => (
            "unknown".to_string(),
            "已联通但未识别国家代码，请留意代理出口地区".to_string(),
        ),
    };

    Ok(ExitIpProbe {
        ok: ip.is_some(),
        proxy_url,
        ip,
        country,
        colo,
        latency_ms,
        risk_level,
        risk_hint,
    })
}

/// 测试一个代理地址是否可达并能建立出站隧道。
///
/// 先验代理端口 TCP 可连，再经该代理对 `https://www.cloudflare.com/cdn-cgi/trace`（或 `https://api.openai.com`）
/// 做一次轻量 HEAD/GET 握手；即使目标回 4xx，只要 TLS 走通就证明代理工作正常。
pub async fn test_outbound_proxy(raw_proxy: &str) -> Result<ProxyTestOutcome, String> {
    let Some(proxy_url) = normalize_proxy_url(Some(raw_proxy))? else {
        return Err("先填一个代理地址再测试，例如 http://127.0.0.1:7890".to_string());
    };
    let proxy = reqwest::Proxy::all(&proxy_url).map_err(|e| format!("代理格式无效：{e}"))?;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("初始化测试客户端失败：{e}"))?;

    let started = Instant::now();
    let targets = [
        "https://cp.cloudflare.com/generate_204",
        "https://api.anthropic.com",
    ];
    let mut last_err = String::new();
    for target in targets {
        match client.get(target).send().await {
            Ok(resp) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                let code = resp.status().as_u16();
                return Ok(ProxyTestOutcome {
                    ok: true,
                    proxy_url,
                    latency_ms,
                    message: format!("代理连通（HTTP {code} · {latency_ms} ms）"),
                });
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Ok(ProxyTestOutcome {
        ok: false,
        proxy_url,
        latency_ms: started.elapsed().as_millis() as u64,
        message: format!("经代理出网失败：{last_err}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn normalizes_and_validates_proxy_urls() {
        assert_eq!(normalize_proxy_url(None).unwrap(), None);
        assert_eq!(normalize_proxy_url(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_proxy_url(Some(" http://127.0.0.1:7890 ")).unwrap(),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            normalize_proxy_url(Some("socks5h://127.0.0.1:7891")).unwrap(),
            Some("socks5h://127.0.0.1:7891".to_string())
        );
        assert_eq!(
            normalize_proxy_url(Some("socks5://[::1]:1080")).unwrap(),
            Some("socks5://[::1]:1080".to_string())
        );
        assert!(normalize_proxy_url(Some("127.0.0.1:7890")).is_err());
        assert!(normalize_proxy_url(Some("http://127.0.0.1")).is_err());
        assert!(normalize_proxy_url(Some("http://:7890")).is_err());
    }

    #[tokio::test]
    async fn http_client_routes_external_traffic_to_configured_local_proxy_and_bypasses_loopback() {
        // 起一个本地假代理，验证配了代理后外部 HTTP 请求真的打到了这个代理端口。
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_clone = seen.clone();

        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            *seen_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        // 本地回环目标服务：应当绕过代理直连。
        let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = local_listener.local_addr().unwrap().port();
        let local_task = tokio::spawn(async move {
            let (mut sock, _) = local_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nlocal")
                .await
                .unwrap();
        });

        let b = reqwest::Client::builder().connect_timeout(Duration::from_secs(5));
        let client = apply_proxy(b, Some(&format!("http://127.0.0.1:{proxy_port}")))
            .build()
            .unwrap();

        let local_res = client
            .get(format!("http://127.0.0.1:{local_port}/ping"))
            .send()
            .await
            .unwrap();
        assert_eq!(local_res.text().await.unwrap(), "local");
        local_task.await.unwrap();

        let ext_res = client.get("http://example.com/hello").send().await.unwrap();
        assert_eq!(ext_res.text().await.unwrap(), "ok");
        proxy_task.await.unwrap();
        assert!(
            seen.lock().unwrap().contains("example.com"),
            "外部请求应当经过本地代理"
        );
    }

    #[tokio::test]
    async fn invalid_proxy_url_fails_closed_instead_of_leaking_direct_connection() {
        let local_ext = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = reqwest::Client::builder().connect_timeout(Duration::from_millis(500));
        // 故意传入非法代理串：apply_proxy 必须 Fail-Closed 指向死端口，绝不直连外网。
        let client = apply_proxy(b, Some("not-a-valid-proxy-url"))
            .build()
            .unwrap();
        let res = client
            .get("http://example.com/should-not-leak")
            .send()
            .await;
        assert!(res.is_err(), "非法代理配置必须 Fail-Closed 阻断请求");
        drop(local_ext);
    }

    #[test]
    fn infra_cookie_jar_filters_allowlist_and_isolates_accounts() {
        absorb_infra_set_cookies(
            "chatgpt:acct_unit_1",
            [
                "__oailb=edge-a; Path=/; HttpOnly",
                "__cflb=lb-1; SameSite=None; Secure",
                "cf_chl_2=tok123; Path=/",
                "__Secure-next-auth.session-token=secret; Path=/",
                "random_tracking=xyz",
            ],
        );
        absorb_infra_set_cookies("chatgpt:acct_unit_2", ["__oailb=edge-b; Path=/"]);

        let c1 = infra_cookie_header("chatgpt:acct_unit_1").expect("acct 1 cookies");
        assert!(c1.contains("__oailb=edge-a"), "{c1}");
        assert!(c1.contains("__cflb=lb-1"), "{c1}");
        assert!(c1.contains("cf_chl_2=tok123"), "{c1}");
        assert!(
            !c1.contains("session-token") && !c1.contains("random_tracking"),
            "非基础设施 Cookie 必须被过滤：{c1}"
        );

        let c2 = infra_cookie_header("chatgpt:acct_unit_2").expect("acct 2 cookies");
        assert_eq!(
            c2, "__oailb=edge-b",
            "不同账号的边缘路由 Cookie 必须严格隔离"
        );

        // 空值应清除该键
        absorb_infra_set_cookies("chatgpt:acct_unit_2", ["__oailb=; Max-Age=0"]);
        assert!(infra_cookie_header("chatgpt:acct_unit_2").is_none());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn per_account_proxy_map_and_task_local_override_take_precedence() {
        let _guard = TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_global = current_proxy();
        set_outbound_proxy(None);
        let mut map = BTreeMap::new();
        map.insert("chatgpt:acc-jp".into(), "http://127.0.0.1:17890".into());
        map.insert(
            "antigravity:acc-us".into(),
            "socks5://127.0.0.1:17891".into(),
        );
        map.insert(
            "cursor:alice@example.com".into(),
            "http://127.0.0.1:17892".into(),
        );
        set_account_proxy_map(map);

        assert_eq!(
            resolve_proxy_for_scope("chatgpt:acc-jp").as_deref(),
            Some("http://127.0.0.1:17890")
        );
        assert_eq!(
            resolve_proxy_for_scope("codex:ACC-JP").as_deref(),
            Some("http://127.0.0.1:17890"),
            "chatgpt ↔ codex 显式别名对必须互通"
        );
        assert_eq!(
            resolve_proxy_for_scope("antigravity:acc-us").as_deref(),
            Some("socks5://127.0.0.1:17891")
        );
        assert_eq!(
            resolve_proxy_for_scope("cursor:Alice@Example.COM").as_deref(),
            Some("http://127.0.0.1:17892")
        );

        let overridden = with_account_proxy(Some("http://127.0.0.1:17899".into()), async {
            resolve_proxy_for_scope("chatgpt:acc-jp")
        })
        .await;
        assert_eq!(overridden.as_deref(), Some("http://127.0.0.1:17899"));

        set_account_proxy_map(BTreeMap::new());
        set_outbound_proxy(prev_global);
    }

    #[test]
    fn cross_platform_proxy_bleed_and_bare_key_fallback_are_blocked() {
        let _guard = TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_global = current_proxy();
        let prev_strict = strict_proxy_isolation_enabled();
        set_outbound_proxy(None);
        set_strict_proxy_isolation(false);

        let mut map = BTreeMap::new();
        map.insert(
            "chatgpt:alice@gmail.com".into(),
            "http://127.0.0.1:17890".into(),
        );
        // 即便映射表里存在历史裸键，带平台前缀的 scope 也绝不能回退到裸键造成跨平台串流。
        map.insert("alice@gmail.com".into(), "http://127.0.0.1:17899".into());
        set_account_proxy_map(map);

        assert_eq!(
            resolve_proxy_for_scope("chatgpt:alice@gmail.com").as_deref(),
            Some("http://127.0.0.1:17890")
        );
        assert_eq!(
            resolve_proxy_for_scope("codex:Alice@Gmail.COM").as_deref(),
            Some("http://127.0.0.1:17890")
        );
        assert!(
            !has_bound_proxy_for_scope("cursor:alice@gmail.com"),
            "chatgpt 绑定绝不能泄漏给同邮箱的 cursor 账号"
        );
        assert_eq!(
            resolve_proxy_for_scope("cursor:alice@gmail.com"),
            None,
            "未绑定代理的 cursor:alice@gmail.com 不得命中 chatgpt 或裸邮箱键"
        );

        set_strict_proxy_isolation(true);
        assert_eq!(
            resolve_proxy_for_scope("cursor:alice@gmail.com").as_deref(),
            Some("http://127.0.0.1:1"),
            "强隔离开启时，同邮箱未绑定的 cursor 账号必须 Fail-Closed 而不是借用 chatgpt 线路"
        );

        set_strict_proxy_isolation(prev_strict);
        set_account_proxy_map(BTreeMap::new());
        set_outbound_proxy(prev_global);
    }

    #[test]
    fn strict_proxy_isolation_fail_closes_unbound_scopes_and_allows_bound() {
        let _guard = TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut map = BTreeMap::new();
        map.insert(
            "cursor:bound@example.com".into(),
            "http://127.0.0.1:17895".into(),
        );
        set_account_proxy_map(map);
        set_strict_proxy_isolation(true);

        assert!(has_bound_proxy_for_scope("cursor:bound@example.com"));
        assert!(!has_bound_proxy_for_scope("cursor:unbound@example.com"));
        assert_eq!(
            resolve_proxy_for_scope("cursor:bound@example.com").as_deref(),
            Some("http://127.0.0.1:17895")
        );
        assert_eq!(
            resolve_proxy_for_scope("cursor:unbound@example.com").as_deref(),
            Some("http://127.0.0.1:1"),
            "强隔离守卫开启时未绑定账号必须 Fail-Closed 指向无效死端口，禁止回退全局或直连"
        );

        set_strict_proxy_isolation(false);
        set_account_proxy_map(BTreeMap::new());
    }

    #[test]
    fn account_machine_pin_map_uuid_and_hex_generation() {
        let _guard = TEST_MACHINE_PIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pin_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let pin_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let pin_c = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut pins = HashMap::new();
        pins.insert("trae:abc".to_string(), pin_a.to_string());
        pins.insert("alice@example.com".to_string(), pin_b.to_string());
        pins.insert("doubao:db-id-1".to_string(), pin_c.to_string());
        pins.insert("doubao:豆包主力号".to_string(), pin_c.to_string());
        pins.insert("chatgpt:bob@example.com".to_string(), pin_a.to_string());
        set_account_machine_pins(pins);

        assert_eq!(
            pinned_machine_id_for_scope("TRAE:ABC").as_deref(),
            Some(pin_a)
        );
        assert_eq!(
            pinned_machine_id_for_scope("cursor:Alice@Example.com").as_deref(),
            Some(pin_b),
            "应兼容旧库裸账号标识匹配"
        );
        assert_eq!(
            pinned_machine_id_for_scope("doubao:db-id-1").as_deref(),
            Some(pin_c)
        );
        assert_eq!(
            pinned_machine_id_for_scope("provider:db-id-1").as_deref(),
            Some(pin_c),
            "provider:<id> 应能解析内置号池 doubao:<id> 的固定机器码"
        );
        assert_eq!(
            pinned_machine_id_for_scope("doubao:豆包主力号").as_deref(),
            Some(pin_c)
        );
        assert_eq!(
            pinned_machine_id_for_scope("codex:bob@example.com").as_deref(),
            Some(pin_a)
        );
        assert!(
            pinned_machine_id_for_scope("cursor:bob@example.com").is_none(),
            "带命名空间的 chatgpt 机器码不得串号到 cursor"
        );
        assert!(pinned_machine_id_for_scope("kiro:unknown").is_none());

        let uuid1 = pinned_uuid_for_scope("trae:abc").expect("pinned uuid");
        let uuid2 = pinned_uuid_for_scope("trae:abc").expect("pinned uuid deterministic");
        assert_eq!(uuid1, uuid2);
        assert_eq!(uuid1.len(), 36);
        assert_eq!(
            uuid1.as_bytes()[14],
            b'4',
            "version nibble must be 4: {uuid1}"
        );
        assert_eq!(
            uuid1.as_bytes()[19],
            b'8',
            "variant nibble must be 8: {uuid1}"
        );
        let parsed = uuid::Uuid::parse_str(&uuid1).expect("valid RFC 4122 UUID");
        assert_eq!(parsed.get_version_num(), 4);
        assert_eq!(parsed.get_variant(), uuid::Variant::RFC4122);

        let gen1 = generate_machine_id_hex();
        let gen2 = generate_machine_id_hex();
        assert_eq!(gen1.len(), 64);
        assert_eq!(gen2.len(), 64);
        assert!(gen1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(gen1, gen2);

        set_account_machine_pins(HashMap::new());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn bad_proxy_and_empty_scope_fail_closed_and_infra_cookies_reset_on_change() {
        let _guard = TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_global = current_proxy();
        let prev_strict = strict_proxy_isolation_enabled();

        // 1. with_account_proxy 遇到非法代理串必须 Fail-Closed 指向 127.0.0.1:1
        let bad_override = with_account_proxy(Some("not-a-proxy".into()), async {
            resolve_proxy_for_scope("chatgpt:acc-1")
        })
        .await;
        assert_eq!(bad_override.as_deref(), Some("http://127.0.0.1:1"));

        // 2. set_account_proxy_map 遇到非法代理串必须 Fail-Closed 而非静默丢弃
        let mut map = BTreeMap::new();
        map.insert("chatgpt:bad-proxy".into(), "invalid://bad".into());
        set_account_proxy_map(map);
        assert_eq!(
            resolve_proxy_for_scope("chatgpt:bad-proxy").as_deref(),
            Some("http://127.0.0.1:1")
        );

        // 3. INFRA_COOKIES：大小写归一化 + Max-Age=0 删除 + 代理变更清空
        absorb_infra_set_cookies(
            "ChatGPT:Case_User",
            ["__CF_BM=tok1; Path=/", "__OAILB=edge1; Path=/"],
        );
        let hdr = infra_cookie_header("chatgpt:case_user").expect("lowercase lookup");
        assert!(hdr.contains("__cf_bm=tok1"), "{hdr}");
        assert!(hdr.contains("__oailb=edge1"), "{hdr}");
        absorb_infra_set_cookies(
            "chatgpt:case_user",
            ["__CF_BM=still_val; Max-Age=0; Path=/"],
        );
        let hdr_after = infra_cookie_header("chatgpt:case_user").expect("oailb remains");
        assert!(!hdr_after.contains("__cf_bm"), "{hdr_after}");
        assert_eq!(hdr_after, "__oailb=edge1");

        // 变更全局代理必须清空边缘路由 Cookie 罐
        assert!(set_outbound_proxy(Some("http://127.0.0.1:17898".into())));
        assert!(infra_cookie_header("chatgpt:case_user").is_none());

        // 4. 强隔离模式下空 scope 也必须 Fail-Closed
        set_strict_proxy_isolation(true);
        assert_eq!(
            resolve_proxy_for_scope("").as_deref(),
            Some("http://127.0.0.1:1")
        );

        // 5. set_outbound_proxy 遇到非法代理串也必须 Fail-Closed
        set_outbound_proxy(Some("bad-global-proxy".into()));
        assert_eq!(current_proxy().as_deref(), Some("http://127.0.0.1:1"));

        set_strict_proxy_isolation(prev_strict);
        set_account_proxy_map(BTreeMap::new());
        set_outbound_proxy(prev_global);
    }
}
