//! 无头服务端共享核心状态（`ServerState`）。
//!
//! 职责与桌面端 `apps/desktop/src-tauri/src/state.rs` 一一对应，但零 GUI / Tauri 依赖：
//! 组装本地 SQLite、秘密仓库、九大平台账号服务、Mesh 节点、统一网关、游乐场与事件广播总线。

use aetherhub_accounts::{AccountsService, OauthSession};
use aetherhub_antigravity::AntigravityService;
use aetherhub_chatgpt::ChatGptService;
use aetherhub_claude::ClaudeService;
use aetherhub_core::{AppError, Result, Secret};
use aetherhub_cursor::Cursor;
use aetherhub_gateway::{GatewayService, SubscriptionServices};
use aetherhub_gemini_web::GeminiWebService;
use aetherhub_kiro::KiroService;
use aetherhub_playground::PlaygroundService;
use aetherhub_qoder::QoderService;
use aetherhub_store::keys::SecretRef;
use aetherhub_store::{activity, settings, Backups, Db, SecretStore, SqliteSecrets};
use aetherhub_zcode::ZcodeService;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

const SECRET_ADMIN_TOKEN: &str = "admin/token";
const ACTIVITY_KEEP: u32 = 2000;

/// 服务端推送到 Web 管理台 SSE 的事件帧。
#[derive(Debug, Clone, Serialize)]
pub struct ServerEvent {
    pub event: String,
    pub payload: serde_json::Value,
}

#[derive(Clone)]
pub struct EventHub {
    tx: broadcast::Sender<ServerEvent>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self { tx }
    }

    pub fn emit<T: Serialize>(&self, event: &str, payload: T) {
        if let Ok(val) = serde_json::to_value(payload) {
            let _ = self.tx.send(ServerEvent {
                event: event.to_string(),
                payload: val,
            });
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.tx.subscribe()
    }
}

/// 解析服务端默认数据目录：
/// 1. 显式传入或环境变量 `AETHERHUB_DATA_DIR`；
/// 2. Linux 下优先 `$XDG_DATA_HOME/nexus` 或 `~/.local/share/nexus`（无 HOME 时退回 `/var/lib/nexus`）；
/// 3. 其它平台退回 `~/.roviix/aetherhub-server`。
pub fn resolve_data_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(env_dir) = std::env::var_os("AETHERHUB_DATA_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return env_dir;
    }
    if cfg!(target_os = "linux") {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return xdg.join("nexus");
        }
        if let Some(home) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return home.join(".local/share/nexus");
        }
        return PathBuf::from("/var/lib/nexus");
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        return home.join(".roviix/aetherhub-server");
    }
    PathBuf::from("./nexus-data")
}

pub struct ServerState {
    pub data_dir: PathBuf,
    pub home_dir: PathBuf,
    pub backups: Arc<Backups>,
    pub exports_dir: PathBuf,
    pub client_backups_dir: PathBuf,
    pub db: Arc<Db>,
    pub secrets: Arc<dyn SecretStore>,
    pub cursor: Cursor,
    pub accounts: Arc<AccountsService>,
    pub chatgpt: Arc<ChatGptService>,
    pub kiro: Arc<KiroService>,
    pub zcode: Arc<ZcodeService>,
    pub qoder: Arc<QoderService>,
    pub claude: Arc<ClaudeService>,
    pub antigravity: Arc<AntigravityService>,
    pub gemini_web: Arc<GeminiWebService>,
    pub mesh: Arc<aetherhub_mesh::MeshService>,
    pub gateway: Arc<GatewayService>,
    pub playground: Arc<PlaygroundService>,
    pub oauth: Mutex<HashMap<String, Arc<OauthSession>>>,
    pub events: EventHub,
}

impl ServerState {
    pub fn open(data_dir: &Path) -> Result<Arc<Self>> {
        Self::open_with_workers(data_dir, true)
    }

    /// 供短命 CLI 子命令打开状态：不自动拉起 Mesh 常驻反向隧道，避免顶掉正在运行的 `aetherhubd serve`。
    pub fn open_cli(data_dir: &Path) -> Result<Arc<Self>> {
        Self::open_with_workers(data_dir, false)
    }

    pub fn open_with_workers(data_dir: &Path, spawn_mesh_workers: bool) -> Result<Arc<Self>> {
        std::fs::create_dir_all(data_dir)?;
        restrict_dir(data_dir);

        let home_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| data_dir.to_path_buf());

        let roviix_dir = if home_dir != data_dir {
            home_dir.join(".roviix")
        } else {
            data_dir.join("roviix")
        };

        let db = Arc::new(Db::open(data_dir.join("nexus.db"))?);
        let _ = activity::prune(&db, ACTIVITY_KEEP);
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));

        let app_dir = settings::get_raw(&db, settings::CURSOR_APP_DIR)?;
        let cursor = match settings::get_raw(&db, settings::CURSOR_USER_DIR)?
            .filter(|s| !s.is_empty())
        {
            Some(dir) => Cursor::at(dir),
            None => Cursor::detect().unwrap_or_else(|_| Cursor::at(data_dir.join("cursor-empty"))),
        }
        .with_app_override(app_dir.as_deref());

        let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
        let _ = accounts.repo.backfill_access_token_types();

        let chatgpt = Arc::new(ChatGptService::new(db.clone(), secrets.clone()));
        let kiro = Arc::new(KiroService::new(db.clone(), secrets.clone()));
        let zcode = Arc::new(ZcodeService::new(db.clone(), secrets.clone()));
        let qoder = Arc::new(QoderService::new(db.clone(), secrets.clone()));
        let claude = Arc::new(ClaudeService::new(db.clone(), secrets.clone()));
        let antigravity = Arc::new(AntigravityService::new(db.clone(), secrets.clone()));
        let gemini_web = Arc::new(GeminiWebService::new(db.clone(), secrets.clone()));

        let mesh_cfg = settings::get_or(&db, "mesh.config", aetherhub_mesh::MeshConfig::default());
        let db_mesh = db.clone();
        let on_mesh_save: aetherhub_mesh::MeshSaveHook = Arc::new(move |cfg| {
            if let Err(e) = settings::set(&db_mesh, "mesh.config", cfg) {
                tracing::warn!(error = ?e, "保存 mesh.config 失败");
            }
        });
        let mesh = Arc::new(aetherhub_mesh::MeshService::with_persistence_and_workers(
            mesh_cfg,
            Some(on_mesh_save),
            spawn_mesh_workers,
        ));

        let gateway = Arc::new(GatewayService::with_services(
            db.clone(),
            secrets.clone(),
            Arc::new(cursor.clone()),
            accounts.clone(),
            SubscriptionServices {
                chatgpt: chatgpt.clone(),
                kiro: kiro.clone(),
                zcode: zcode.clone(),
                qoder: qoder.clone(),
                claude: claude.clone(),
                antigravity: antigravity.clone(),
                gemini_web: gemini_web.clone(),
                mesh: mesh.clone(),
            },
        ));

        let playground = Arc::new(PlaygroundService::new(db.clone(), data_dir));
        playground.set_outbound_proxy(gateway.settings().proxy_url);

        // 若通过环境变量显式指定了 AETHERHUB_ADMIN_TOKEN，启动时直接同步进秘密表。
        if let Ok(env_token) = std::env::var("AETHERHUB_ADMIN_TOKEN") {
            let trimmed = env_token.trim();
            if !trimmed.is_empty() {
                if trimmed.len() < 12 {
                    return Err(AppError::invalid(
                        "AETHERHUB_ADMIN_TOKEN 长度至少需要 12 个字符。",
                    ));
                }
                let key = SecretRef::from_raw(SECRET_ADMIN_TOKEN);
                secrets.set(&key, &Secret::new(trimmed.to_string()))?;
            }
        }

        Ok(Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            backups: Arc::new(Backups::new(data_dir.join("backups"))),
            exports_dir: data_dir.join("exports"),
            client_backups_dir: roviix_dir.join("backups").join("clients"),
            home_dir,
            db,
            secrets,
            cursor,
            accounts,
            chatgpt,
            kiro,
            zcode,
            qoder,
            claude,
            antigravity,
            gemini_web,
            mesh,
            gateway,
            playground,
            oauth: Mutex::new(HashMap::new()),
            events: EventHub::new(),
        }))
    }

    /// 读取或首次生成 Web 管理口令。返回值 `(token, newly_created)`。
    pub fn ensure_admin_token(&self) -> Result<(String, bool)> {
        let key = SecretRef::from_raw(SECRET_ADMIN_TOKEN);
        if let Some(existing) = self.secrets.get(&key)? {
            let val = existing.expose().trim().to_string();
            if !val.is_empty() {
                return Ok((val, false));
            }
        }
        let fresh = generate_admin_token();
        self.secrets.set(&key, &Secret::new(fresh.clone()))?;
        Ok((fresh, true))
    }

    /// 轮换一把新的 Web 管理口令（所有已登录浏览器的会话 Cookie 随之立即失效）。
    pub fn rotate_admin_token(&self) -> Result<String> {
        let key = SecretRef::from_raw(SECRET_ADMIN_TOKEN);
        let fresh = generate_admin_token();
        self.secrets.set(&key, &Secret::new(fresh.clone()))?;
        activity::warn(&self.db, "admin", None, "已轮换服务端 Admin Token");
        Ok(fresh)
    }
}

fn generate_admin_token() -> String {
    use rand::Rng;
    let mut raw = [0u8; 20];
    rand::rng().fill_bytes(&mut raw);
    let mut hex = String::with_capacity(44);
    hex.push_str("nxa-");
    for b in raw {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn restrict_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// 以 0600 权限写出敏感导出文件。
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        restrict_dir(dir);
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
    }
    Ok(())
}
