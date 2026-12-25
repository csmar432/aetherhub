//! 应用状态：所有 crate 在这里被组装成一个整体。
//!
//! 这是唯一知道全部业务 crate 的地方。`aetherhub-switcher` 和 `aetherhub-accounts` 互相不认识
//! （ARCHITECTURE R1），它们之间的数据流动只发生在这一层的显式拷贝里（见
//! `commands::accounts::accounts_add_to_switch_book`）。

use aetherhub_accounts::{AccountsService, OauthSession};
use aetherhub_antigravity::AntigravityService;
use aetherhub_chatgpt::ChatGptService;
use aetherhub_claude::ClaudeService;
use aetherhub_crsr::CrsrService;
use aetherhub_cursor::{Cursor, CursorControl};
use aetherhub_gateway::{GatewayService, SubscriptionServices};
use aetherhub_gemini_web::GeminiWebService;
use aetherhub_grokbot::GrokBotService;
use aetherhub_kiro::KiroService;
use aetherhub_playground::PlaygroundService;
use aetherhub_qoder::QoderService;
use aetherhub_store::{settings, Backups, Db, SecretStore, SqliteSecrets};
use aetherhub_switcher::Switcher;
use aetherhub_zcode::ZcodeService;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct AppState {
    pub db: Arc<Db>,
    /// 供应商 API Key 等不属于某个账号 crate 的秘密。和库是同一份。
    pub secrets: Arc<dyn SecretStore>,
    /// 整库快照，落在用户目录下的 `~/.roviix/backups`（ARCHITECTURE §1.1）。放在应用数据目录
    /// **之外**是有意的：卸载应用、换机器搬家时，那个目录要还在。
    pub backups: Arc<Backups>,
    /// 账号清单导出落在这里（`~/.roviix/exports`）。同上，不在应用数据目录里。
    pub exports_dir: PathBuf,
    /// 用户目录。一键接入要找 `~/.claude` / `~/.codex`；权限预检要看它们能不能写。
    pub home_dir: PathBuf,
    /// 一键接入改客户端配置前的备份（`~/.roviix/backups/clients`）。和整库备份同一个屋顶。
    pub client_backups_dir: PathBuf,
    pub switcher: Arc<Switcher>,
    pub accounts: Arc<AccountsService>,
    /// CRSR 补丁：原生 Agent 面板走账号里的 `crsr_` User API Key。
    pub crsr: Arc<CrsrService>,
    /// 本机 Grok Bot 客户端桥：探测安装/登录状态、把 Cursor 账号注入写入 Grok Bot 客户端并重启。
    pub grokbot: Arc<GrokBotService>,
    /// ChatGPT 订阅号：本地网关的第二种号源。和 Cursor 账号两张表、互不认识（ARCHITECTURE §5.3）。
    pub chatgpt: Arc<ChatGptService>,
    /// Kiro：第三种号源，同样分表。
    pub kiro: Arc<KiroService>,
    pub zcode: Arc<ZcodeService>,
    pub qoder: Arc<QoderService>,
    pub claude: Arc<ClaudeService>,
    pub antigravity: Arc<AntigravityService>,
    #[allow(dead_code)]
    pub gemini_web: Arc<GeminiWebService>,
    /// Nexus Mesh：去中心化订阅共享与反向住宅中继网络。
    pub mesh: Arc<aetherhub_mesh::MeshService>,
    /// 本地推理网关。默认关着，由用户点开；读 accounts 取号、读 cursor 拿当前登录号，
    /// 不碰 switcher（ARCHITECTURE §3.4）。
    pub gateway: Arc<GatewayService>,
    /// 游乐场：会话、消息、图片的持久化与进行中的请求。它不认识网关——地址与口令由
    /// `commands::gateway::local_endpoint` 在每次发送时解出来交给它。
    pub playground: Arc<PlaygroundService>,
    /// 进行中的 OAuth 会话，按 uuid 索引。用户可以同时给几个号授权。
    pub oauth: Mutex<HashMap<String, Arc<OauthSession>>>,
}

impl AppState {
    /// 组装。
    ///
    /// `data_dir` 是应用数据目录（库、日志、补丁备份）；`roviix_dir` 是用户目录下的
    /// `~/.roviix`，只放用户主动生成、要带走的东西（整库备份、账号导出）。
    pub fn build(data_dir: &Path, user_data_dir: &Path) -> aetherhub_core::Result<Self> {
        let db = Arc::new(Db::open(data_dir.join("aetherhub.db"))?);

        // 秘密全在本地库里，不碰 OS 钥匙串（理由见 `aetherhub_store::SqliteSecrets`）。
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));

        // 用户在设置里手动指定过目录就用它，否则按平台默认位置探测。
        // 安装目录单独一条：探不到它只影响启动 Cursor 与 Sand，不影响读写登录态。
        let app_dir = settings::get_raw(&db, settings::CURSOR_APP_DIR)?;
        let cursor =
            match settings::get_raw(&db, settings::CURSOR_USER_DIR)?.filter(|s| !s.is_empty()) {
                Some(dir) => Cursor::at(dir),
                None => Cursor::detect()?,
            }
            .with_app_override(app_dir.as_deref());

        let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
        // v16 之前入库的号 access_token_type 是空的；补一遍，web 号才会被正确拦在直接切号之外。
        // 失败不该拖垮启动——顶多是老 web 号这次没标上，下次写凭证会补。
        if let Err(err) = accounts.repo.backfill_access_token_types() {
            tracing::warn!(%err, "启动补 access_token_type 失败");
        }
        let crsr = Arc::new(CrsrService::new(
            db.clone(),
            data_dir,
            cursor.paths.clone(),
            Arc::new(cursor.control()),
            accounts.clone(),
        ));
        let grokbot = Arc::new(GrokBotService::new(data_dir));
        let chatgpt = Arc::new(ChatGptService::new(db.clone(), secrets.clone()));
        let kiro = Arc::new(KiroService::new(db.clone(), secrets.clone()));
        let zcode = Arc::new(ZcodeService::new(db.clone(), secrets.clone()));
        let qoder = Arc::new(QoderService::new(db.clone(), secrets.clone()));
        let claude = Arc::new(ClaudeService::new(db.clone(), secrets.clone()));
        let antigravity = Arc::new(AntigravityService::new(db.clone(), secrets.clone()));
        let gemini_web = Arc::new(GeminiWebService::new(db.clone(), secrets.clone()));
        let mesh_cfg = aetherhub_store::settings::get_or(
            &db,
            "mesh.config",
            aetherhub_mesh::MeshConfig::default(),
        );
        let db_mesh = db.clone();
        let on_mesh_save: aetherhub_mesh::MeshSaveHook = Arc::new(move |cfg| {
            if let Err(e) = aetherhub_store::settings::set(&db_mesh, "mesh.config", cfg) {
                tracing::warn!(error = ?e, "Failed to persist mesh config to sqlite");
            }
        });
        let mesh = Arc::new(aetherhub_mesh::MeshService::with_persistence(
            mesh_cfg,
            Some(on_mesh_save),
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
        let initial_proxy = gateway.settings().proxy_url;
        aetherhub_playground::set_outbound_proxy(initial_proxy);

        Ok(Self {
            backups: Arc::new(Backups::new(user_data_dir.join("backups"))),
            exports_dir: user_data_dir.join("exports"),
            // `~/.aetherhub` 的上一级就是用户目录；万一给的是根目录，就退回它自己。
            home_dir: user_data_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| user_data_dir.to_path_buf()),
            client_backups_dir: user_data_dir.join("backups").join("clients"),
            crsr,
            grokbot,
            chatgpt,
            kiro,
            zcode,
            qoder,
            claude,
            antigravity,
            gemini_web,
            mesh,
            gateway,
            playground: Arc::new(PlaygroundService::new(db.clone(), data_dir)),
            switcher: Arc::new(Switcher::new(db.clone(), secrets.clone(), cursor)),
            accounts,
            oauth: Mutex::new(HashMap::new()),
            db,
            secrets,
        })
    }

    /// 按设置里的两行目录装配一份 `Cursor`。空数据目录 = 平台默认探测。
    pub fn assemble_cursor(
        user_dir: Option<&str>,
        app_dir: Option<&str>,
    ) -> aetherhub_core::Result<Cursor> {
        let cursor = match user_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(dir) => Cursor::at(dir),
            None => Cursor::detect()?,
        };
        Ok(cursor.with_app_override(app_dir))
    }

    /// 设置页改了目录之后立刻换上：切号 / Sand / CRSR / 网关一起指到新路径，不用重启客户端。
    ///
    /// 切号或补丁正在跑时拒绝——路径换一半会把备份写到新库、写入写到旧库。
    pub fn retarget_cursor(&self, cursor: Cursor) -> aetherhub_core::Result<()> {
        if self.switcher.is_busy() {
            return Err(aetherhub_core::AppError::new(
                aetherhub_core::ErrorCode::Busy,
                "切号正在进行，等它结束再改 Cursor 目录。",
            )
            .with_hint("改目录会换掉登录态库的路径，不能和切号叠在一起。"));
        }
        let paths = cursor.paths.clone();
        let control: Arc<dyn CursorControl> = Arc::new(cursor.control());
        self.crsr.retarget(paths, control)?;
        self.switcher.retarget(cursor.clone())?;
        self.gateway.retarget_cursor(cursor);
        Ok(())
    }
}
