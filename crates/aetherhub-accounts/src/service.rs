//! 把仓库、刷新、用量串起来的那一层。
//!
//! 上层（Tauri 命令）只跟它打交道，不用自己记「先刷 token 再查用量、刷出来的新
//! refresh 要存回去」这套顺序。

use crate::billing::{self, AccountBilling};
use crate::model::{Account, NewAccount, Source};
use crate::oauth::OauthTokens;
use crate::provision::{
    self, ProvisionPlan, ProvisionReport, ProvisionStep, StepReport, StepState,
};
use crate::repo::Accounts;
use crate::token::{self, RefreshedSession};
use crate::usage::{self, AccountUsage, UsageEventsReport};
use aetherhub_core::{AccountId, AppError, ErrorCode, Result};
use aetherhub_store::keys::AccountSecret;
use aetherhub_store::{Db, SecretStore};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

static OUTBOUND_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn normalize_proxy(proxy_url: Option<String>) -> Option<String> {
    proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn current_outbound_proxy() -> Option<String> {
    OUTBOUND_PROXY
        .get()
        .and_then(|slot| slot.read().unwrap_or_else(|e| e.into_inner()).clone())
}

fn set_global_outbound_proxy(proxy_url: Option<String>) {
    let slot = OUTBOUND_PROXY.get_or_init(|| RwLock::new(None));
    *slot.write().unwrap_or_else(|e| e.into_inner()) = proxy_url;
}

/// 批量刷号时，两个号之间的间隔。
///
/// 一个号要打 7 个请求（1 次 token 交换 + 6 个 dashboard 接口）。几十个号连着不喘气地发，
/// 就是几百个请求从同一个 IP 冲出去——被限流、被当成抓取，都是从这儿来的。歇一下的代价
/// 是几十个号多花十几秒，而这本来就是个后台动作。
const ACCOUNT_GAP: Duration = Duration::from_millis(350);

/// 单飞闸的守卫。析构即放闸，中途 `?` 提前返回也不会把闸卡死。
#[derive(Debug)]
struct RunGuard<'a>(&'a AtomicBool);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct AccountsService {
    pub repo: Accounts,
    db: Arc<Db>,
    default_http: reqwest::Client,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    proxy_error: RwLock<Option<String>>,
    proxy_clients: Mutex<HashMap<String, reqwest::Client>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 批量刷的单飞闸。前端的 busy 标记是组件局部的（切个 tab 再回来就重置了），
    /// 拦不住第二次点击；两批同时跑等于把请求量翻倍，正是最该避免的那种突发。
    refreshing: AtomicBool,
}

impl AccountsService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        let http = usage::http_client();
        Self {
            repo: Accounts::new(db.clone(), secrets),
            db,
            default_http: http.clone(),
            http: RwLock::new(http),
            proxy_url: RwLock::new(None),
            proxy_error: RwLock::new(None),
            proxy_clients: Mutex::new(HashMap::new()),
            refresh_locks: Mutex::new(HashMap::new()),
            refreshing: AtomicBool::new(false),
        }
    }

    /// 同步网关配置的出站代理（`http://`、`https://`、`socks5://`、`socks5h://`）。
    pub fn set_proxy(&self, proxy_url: Option<String>) {
        let clean = normalize_proxy(proxy_url);
        set_global_outbound_proxy(clean.clone());
        {
            let current = self.proxy_url.read().unwrap_or_else(|e| e.into_inner());
            if *current == clean {
                return;
            }
        }
        match usage::http_client_with_proxy(clean.as_deref()) {
            Ok(next) => {
                *self.http.write().unwrap_or_else(|e| e.into_inner()) = next;
                *self.proxy_error.write().unwrap_or_else(|e| e.into_inner()) = None;
            }
            Err(err) => {
                tracing::warn!(%err, proxy = ?clean, "Cursor 全局出站代理地址无效，启用 Fail-Closed 阻断");
                *self.proxy_error.write().unwrap_or_else(|e| e.into_inner()) = Some(err.message);
            }
        }
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    /// 返回当前生效的（含可选出站代理的）HTTP 客户端克隆。
    pub fn client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn client_checked(&self) -> Result<reqwest::Client> {
        if let Some(msg) = self
            .proxy_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(AppError::invalid(msg));
        }
        Ok(self.client())
    }

    fn current_proxy(&self) -> Option<String> {
        self.proxy_url
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn account_proxy_candidates<'a>(
        id: &'a AccountId,
        account: Option<&'a Account>,
    ) -> Vec<&'a str> {
        let mut candidates = Vec::with_capacity(2);
        candidates.push(id.as_str());
        if let Some(a) = account {
            candidates.push(a.email.as_str());
        }
        candidates
    }

    fn bound_proxy_for_account(&self, id: &AccountId, account: Option<&Account>) -> Option<String> {
        let loaded;
        let acct = match account {
            Some(a) => Some(a),
            None => {
                loaded = self.repo.get(id).ok();
                loaded.as_ref()
            }
        };
        let candidates = Self::account_proxy_candidates(id, acct);
        aetherhub_store::proxy_nodes::resolved_proxy_for_account(&self.db, "cursor", &candidates)
    }

    /// 解析某个 Cursor 账号应走的出口代理：优先采用账号绑定的启用中固定节点，否则回退全局代理。
    pub fn resolve_account_proxy(
        &self,
        id: &AccountId,
        account: Option<&Account>,
    ) -> Option<String> {
        self.bound_proxy_for_account(id, account)
            .or_else(|| self.current_proxy())
    }

    /// 强代理隔离校验版：开启 `strictProxyIsolation` 时未绑定启用节点的账号直接返回 `Err` 阻断出站。
    fn resolve_account_proxy_checked(
        &self,
        id: &AccountId,
        account: Option<&Account>,
    ) -> Result<Option<String>> {
        let loaded;
        let acct = match account {
            Some(a) => Some(a),
            None => {
                loaded = self.repo.get(id).ok();
                loaded.as_ref()
            }
        };
        let candidates = Self::account_proxy_candidates(id, acct);
        let global = self.current_proxy();
        aetherhub_store::proxy_nodes::resolve_account_proxy_checked(
            &self.db,
            &["cursor"],
            &candidates,
            global.as_deref(),
        )
    }

    /// 按账号出口构造/复用 HTTP 客户端，保证 OAuth 刷新与配额探测和网关推理走同一出口 IP。
    fn client_for_account(
        &self,
        id: &AccountId,
        account: Option<&Account>,
    ) -> Result<reqwest::Client> {
        let resolved = self.resolve_account_proxy_checked(id, account)?;
        let Some(bound_url) = resolved else {
            return self.client_checked();
        };
        if self.current_proxy().as_deref() == Some(bound_url.as_str()) {
            return self.client_checked();
        }
        let mut cache = self.proxy_clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.get(&bound_url) {
            return Ok(existing.clone());
        }
        if cache.len() >= 64 {
            cache.clear();
        }
        let built = usage::http_client_with_proxy(Some(&bound_url))?;
        cache.insert(bound_url, built.clone());
        Ok(built)
    }

    fn refresh_lock(&self, id: &AccountId) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.as_str().to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 拿一把能用的会话：**先看手上那把还有效没有**，没有才按账号单飞加锁去换。
    ///
    /// Cursor WorkOS `refresh_token` 单次轮换，并发刷新会把第二个请求打成 401 作废。
    /// 进锁后再查一次：等锁期间别的任务可能已经刷好并落库了，直接复用。
    pub async fn session(&self, id: &AccountId) -> Result<RefreshedSession> {
        if let Some(reused) = self.reusable_session(id)? {
            return Ok(reused);
        }
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        if let Some(reused) = self.reusable_session(id)? {
            return Ok(reused);
        }
        self.exchange_locked(id).await
    }

    /// 使缓存的短期 access token 失效（仅对带 `refresh_token` 的号清理，绝不误删仅会话号唯一的 token）。
    pub fn invalidate_cached(&self, id: &AccountId) -> Result<()> {
        let account = self.repo.get(id)?;
        if account.has_refresh {
            self.repo.clear_secret(id, AccountSecret::Access)?;
        }
        Ok(())
    }

    /// 强制单飞刷新这个号的会话。若等锁期间已有别的任务刚轮换出新的有效 access，直接返回新票。
    pub async fn force_refresh(&self, id: &AccountId) -> Result<RefreshedSession> {
        let before = self
            .repo
            .secret(id, AccountSecret::Access)?
            .map(|s| s.expose().to_string());
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        if let Some(current) = self.reusable_session(id)? {
            if before.as_deref() != Some(current.access_token.expose()) {
                return Ok(current);
            }
        }
        self.exchange_locked(id).await
    }

    /// 后台保活续期：跳过归档 / 非活跃 / 仅网页会话 / 无 refresh_token 账号；
    /// 仅当 access token 缺失或将在 `margin_secs` 内过期时才加单飞锁执行刷新。
    pub async fn keepalive_refresh_if_due(&self, id: &AccountId, margin_secs: i64) -> Result<bool> {
        let account = self.repo.get(id)?;
        if !Self::eligible_for_keepalive(&account) {
            return Ok(false);
        }
        if !self.access_due_for_keepalive(id, &account, margin_secs)? {
            return Ok(false);
        }
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        let account = self.repo.get(id)?;
        if !Self::eligible_for_keepalive(&account) {
            return Ok(false);
        }
        if !self.access_due_for_keepalive(id, &account, margin_secs)? {
            return Ok(false);
        }
        self.exchange_locked(id).await?;
        Ok(true)
    }

    /// 后台只读探活：仅针对「无 refresh_token、仅持有 `crsr_` API Key」的活跃未归档账号；
    /// 经由该账号专属出口代理调用只读 `exchange_api_key`：
    /// - 健康返回 `Ok(true)`；
    /// - 仅在明确 `401/403`（`ErrorCode::Unauthorized`）时标记 `NeedsLogin` 并返回 `Err`；
    /// - 网络/5xx/429 暂态错误保留 `Active` 状态并返回 `Err`；
    /// - 非适用账号返回 `Ok(false)`。
    pub async fn keepalive_probe_api_key(&self, id: &AccountId) -> Result<bool> {
        let account = self.repo.get(id)?;
        if account.is_archived()
            || account.status != crate::model::Status::Active
            || account.has_refresh
            || !account.has_api_key
        {
            return Ok(false);
        }
        let Some(key) = self
            .repo
            .secret(id, AccountSecret::ApiKey)?
            .filter(|k| !k.expose().trim().is_empty())
        else {
            return Ok(false);
        };
        let http = self.client_for_account(id, Some(&account))?;
        match token::exchange_api_key(&http, key.expose()).await {
            Ok(_) => Ok(true),
            Err(err) => {
                let fatal = err.code == ErrorCode::Unauthorized;
                self.repo.record_failure(id, &err.message, fatal)?;
                Err(err)
            }
        }
    }

    fn eligible_for_keepalive(account: &Account) -> bool {
        !account.is_archived()
            && account.status == crate::model::Status::Active
            && account.has_refresh
            && !account.web_session_only()
    }

    fn access_due_for_keepalive(
        &self,
        id: &AccountId,
        account: &Account,
        margin_secs: i64,
    ) -> Result<bool> {
        let Some(access) = self.repo.secret(id, AccountSecret::Access)? else {
            return Ok(true);
        };
        if access.expose().trim().is_empty() {
            return Ok(true);
        }
        let exp_iso = account
            .access_expires_at
            .clone()
            .or_else(|| token::jwt_expiry_iso(access.expose()));
        let Some(raw) = exp_iso else {
            return Ok(true);
        };
        let Some(at) = aetherhub_core::clock::parse_iso(&raw) else {
            return Ok(true);
        };
        Ok(at <= time::OffsetDateTime::now_utc() + time::Duration::seconds(margin_secs.max(0)))
    }

    /// 手上那把会话还能不能直接用。没 access、或 access 过期就当没有，交给调用方去换。
    ///
    /// refresh 不是必需的：只靠 session token 撑着的号就是没有它，有效期内照样能拼会话。
    fn reusable_session(&self, id: &AccountId) -> Result<Option<RefreshedSession>> {
        let account = self.repo.get(id)?;
        let Some(access) = self.repo.secret(id, AccountSecret::Access)? else {
            return Ok(None);
        };
        // 老库里 OAuth 进来的号可能没落 user_id；JWT 的 sub 里有，算一个出来比放弃复用强。
        let user_id = match account.workos_user_id.as_deref() {
            Some(u) => u.to_string(),
            None => match token::extract_user_id(access.expose()) {
                Some(u) => u,
                None => return Ok(None),
            },
        };
        let refresh = self.repo.secret(id, AccountSecret::Refresh)?;
        Ok(token::reuse_session(&user_id, &access, refresh.as_ref()))
    }

    /// 用这个号手上那把 access 铸一把长期 `crsr_` API Key，落库。
    ///
    /// **这是「只有一把 session token」的号唯一的保命动作。** 那批号没有 refresh、接不了
    /// 验证码，授权链整条走不通；access 的 `exp` 一到，这个号就再也拿不回来了。趁它还活着
    /// 铸一把 `crsr_`，之后查用量、进网关、走 CRSR 通道都不再依赖那把会死的 access。
    ///
    /// 复用手上那把 access（`session()`）而不是强制换新：仅会话的号本来就换不出新的，而
    /// 有 refresh 的号也没必要为铸一把 key 多轮换一次 refresh。
    pub async fn mint_api_key(&self, id: &AccountId) -> Result<token::MintedApiKeyInfo> {
        let http = self.client_for_account(id, None)?;
        let session = self.session(id).await?;
        let minted = token::mint_user_api_key(
            &http,
            session.access_token.expose(),
            token::DEFAULT_API_KEY_NAME,
        )
        .await?;
        self.repo
            .put_secret(id, AccountSecret::ApiKey, Some(minted.api_key.expose()))?;
        Ok(minted.info())
    }

    /// 拿一把会话去打上游；复用的那把被拒了就换一把新的重试一次。
    ///
    /// 复用手上那把 access 省下一半请求（见 [`Self::session`]），代价是它可能已经提前失效。
    /// 上游回 401 时不能直接下结论「这号废了」——那多半只说明这把复用的会话没了，refresh
    /// 还好着。换一把再打一次，还是 401 才算真的。少了这一步，省请求这件事就会以「偶尔
    /// 误判一个号已失效」为代价，那比多发一个请求糟得多。
    ///
    /// 只有**没有 refresh** 的号（仅会话）没有第二次机会：此刻就该退回待登录让人重新粘。
    ///
    /// 闭包收的是 `String` 而不是 `&str`：两次调用分别拿复用的和新换的那把，各自 move
    /// 进自己的 future 最省事。
    async fn with_session<T, F, Fut>(&self, id: &AccountId, call: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let session = self.session(id).await?;
        let outcome = call(session.session_token.expose().to_string()).await;

        let rejected = matches!(&outcome, Err(e) if e.code == ErrorCode::Unauthorized);
        if !(session.reused && rejected) {
            return outcome;
        }
        if session.refresh_token.is_none() {
            let err = AppError::unauthorized("session token 已被上游拒绝，需要重新粘一份。")
                .with_hint(
                    "这个号没有 refresh_token；到凭证页更新 session token，或用密码授权一次。",
                );
            self.repo.record_failure(id, &err.message, true)?;
            return Err(err);
        }
        let fresh = self
            .exchange_rejected(id, session.access_token.expose())
            .await?;
        call(fresh.session_token.expose().to_string()).await
    }

    /// 强制换一把新的，不复用（同账号下仍走单飞锁，防并发撞碎轮换 refresh_token）。
    ///
    /// 给「要把 token 交出去」的场合用 —— 典型是写进 Cursor 的登录态。复用的那把可能只剩
    /// 一分钟寿命，交出去等于让 Cursor 一启动就得先去续期，而那正是用户在切号的当口。
    /// 这类操作本来就不频繁，多发一个请求换一把足寿的 token 是划算的。
    pub async fn fresh_session(&self, id: &AccountId) -> Result<RefreshedSession> {
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        self.exchange_locked(id).await
    }

    async fn exchange_rejected(
        &self,
        id: &AccountId,
        rejected_access: &str,
    ) -> Result<RefreshedSession> {
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        if let Some(current) = self.reusable_session(id)? {
            if current.access_token.expose() != rejected_access {
                return Ok(current);
            }
        }
        self.exchange_locked(id).await
    }

    /// 真去换一把新的 session token（调用方须已持有该账号的 `refresh_lock`）。
    ///
    /// 顺带把两件事落库：Cursor 轮换过的 refresh_token（不存回去，下次刷新就废了），
    /// 以及 `user_xxx`（拼 cookie 用，不算秘密）。
    async fn exchange_locked(&self, id: &AccountId) -> Result<RefreshedSession> {
        let account = self.repo.get(id)?;
        let Some(refresh) = self.repo.secret(id, AccountSecret::Refresh)? else {
            if account.has_access {
                if account.has_live_access() {
                    // 调用方要的是「一把全新的」（踢会话后验活、有 refresh 时写进 Cursor）。
                    // 仅会话的号给不了新的，切号那条路应走 `session()` 复用手上这把。
                    // 不是号坏了，别记失败。
                    return Err(AppError::new(
                        ErrorCode::SecretMissing,
                        format!("{} 只有 session token，换不出新会话。", account.email),
                    )
                    .with_hint("这个操作需要 refresh_token；用密码授权一次就有了。"));
                }
                // 只靠 session token 撑着的号，token 到期了。这是预期内的到期，不是号坏了：
                // 退回待登录，让人粘一份新的。
                let err = AppError::new(
                    ErrorCode::Unauthorized,
                    format!("{} 的 session token 已过期。", account.email),
                )
                .with_hint("这个号没有 refresh_token，续不了；到凭证页粘一份新的 session token、crsr_ API Key，或用密码授权一次拿到 refresh_token。");
                // 还有 crsr_ 时别退回待登录：切号这条路确实走不通，但基础用量还能查。
                if !account.has_api_key {
                    self.repo.record_failure(id, &err.message, true)?;
                }
                return Err(err);
            }
            return Err(AppError::new(
                ErrorCode::SecretMissing,
                format!("{} 还没有 refresh_token。", account.email),
            )
            .with_hint("点「登录」走一次授权就能拿到。"));
        };

        let http = self.client_for_account(id, Some(&account))?;
        let session = match token::refresh_to_session(&http, refresh.expose()).await {
            Ok(s) => s,
            Err(err) => {
                let fatal = err.code == ErrorCode::Unauthorized;
                self.repo.record_failure(id, &err.message, fatal)?;
                return Err(err);
            }
        };

        if let Some(next) = session.refresh_token.as_ref() {
            if next.expose() != refresh.expose() {
                self.repo
                    .put_secret(id, AccountSecret::Refresh, Some(next.expose()))?;
            }
        }
        self.repo.put_secret(
            id,
            AccountSecret::Access,
            Some(session.access_token.expose()),
        )?;
        if account.workos_user_id.as_deref() != Some(session.user_id.as_str()) {
            self.repo.set_workos_user_id(id, &session.user_id)?;
        }
        Ok(session)
    }

    /// 把一个**只有活着的 web token** 的号转成长期号：拿它的网站会话走一次官方 `loginDeepControl`
    /// 深链，换出桌面 session + refresh 落库。见 [`crate::convert`]。
    ///
    /// 转换成功后号就有了 refresh（`has_refresh` 变真），从此可直接切号、可续期。切号入口在写
    /// Cursor 之前对 web-only 号调它；有 refresh 或已经是 session 型的号用不到。
    ///
    /// 不改判死逻辑：`put_access` / `put_secret` 里 `status=dead` 的号不会被凭证写活。
    pub async fn convert_web_to_session(&self, id: &AccountId) -> Result<Account> {
        let account = self.repo.get(id)?;
        let access = self
            .repo
            .secret(id, AccountSecret::Access)?
            .ok_or_else(|| {
                AppError::new(ErrorCode::SecretMissing, "这个号没有 web token，转换不了。")
            })?;
        let jwt = access.expose();
        let user_id = account
            .workos_user_id
            .clone()
            .or_else(|| token::extract_user_id(jwt))
            .ok_or_else(|| {
                AppError::invalid("这把 token 里读不出 user_id，转换不了。")
                    .with_hint("到凭证页粘一份 user_xxx::eyJ… 形态的 session token。")
            })?;

        let proxy = self.resolve_account_proxy_checked(id, Some(&account))?;
        let tokens =
            crate::convert::web_to_session_with_proxy(&user_id, jwt, proxy.as_deref()).await?;

        // Access 马上会被桌面 session 盖掉。网站 JWT 另存一份，凭证页还能看见当初粘进来的那把。
        if token::jwt_type(jwt).as_deref() == Some("web") {
            self.repo.put_secret(id, AccountSecret::Web, Some(jwt))?;
        }

        // 先写 refresh 再写 access：任一步中断，下次要么当仅会话号、要么已升级，不会半吊子。
        self.repo.put_secret(
            id,
            AccountSecret::Refresh,
            Some(tokens.refresh_token.expose()),
        )?;
        self.repo.put_access(id, tokens.access_token.expose())?;
        self.repo.get(id)
    }

    /// 刷一个号的用量，并写回库。
    ///
    /// 复用的会话被拒时**换一把新的重试一次**再下结论：那多半只说明这把会话提前失效了，
    /// 不代表 refresh_token 废了。少了这一步，省请求这件事就会以「偶尔误判一个号已失效」
    /// 为代价——那比多发一个请求糟得多。
    ///
    /// `day_start_ms` 是调用方（前端）的本地零点：给了才有「今天 / 近 7 天」两个时间窗。
    pub async fn refresh_usage(
        &self,
        id: &AccountId,
        day_start_ms: Option<i64>,
    ) -> Result<AccountUsage> {
        let account = self.repo.get(id)?;
        let can_session = account.has_refresh || account.has_live_access();

        if can_session {
            match self.dashboard_usage(id, day_start_ms).await {
                Ok(u) => {
                    self.repo.record_usage(id, &u)?;
                    return Ok(u);
                }
                Err(err) => {
                    if !account.has_api_key {
                        return Err(err);
                    }
                    tracing::info!(
                        email = %account.email,
                        error = %err.message,
                        "dashboard 用量失败，改走 crsr_ API Key"
                    );
                }
            }
        }

        if account.has_api_key {
            return self.api_key_usage(id, day_start_ms).await;
        }

        if !can_session {
            // 没有会话、也没有 API Key：把原因说清，别绕去 exchange 报「缺 refresh」。
            if account.session_only() {
                let err = AppError::new(
                    ErrorCode::Unauthorized,
                    format!("{} 的 session token 已过期。", account.email),
                )
                .with_hint("这个号没有 refresh_token，续不了；到凭证页粘一份新的 session token、crsr_ API Key，或用密码授权一次。");
                self.repo.record_failure(id, &err.message, true)?;
                return Err(err);
            }
            return Err(AppError::new(
                ErrorCode::SecretMissing,
                format!("{} 还没有 refresh_token。", account.email),
            )
            .with_hint("点「登录」走一次授权，或到凭证页填一把 crsr_ API Key 查基础用量。"));
        }

        Err(AppError::upstream("拉取用量失败。"))
    }

    async fn dashboard_usage(
        &self,
        id: &AccountId,
        day_start_ms: Option<i64>,
    ) -> Result<AccountUsage> {
        let http = self.client_for_account(id, None)?;
        let outcome = self
            .with_session(id, |token| {
                let http = http.clone();
                async move { usage::fetch(&http, &token, day_start_ms).await }
            })
            .await;

        match outcome {
            Ok(u) => Ok(u),
            Err(err) => {
                self.repo
                    .record_failure(id, &err.message, err.code == ErrorCode::Unauthorized)?;
                Err(err)
            }
        }
    }

    async fn api_key_usage(
        &self,
        id: &AccountId,
        day_start_ms: Option<i64>,
    ) -> Result<AccountUsage> {
        let key = self.repo.require_secret(id, AccountSecret::ApiKey)?;
        let http = self.client_for_account(id, None)?;
        match usage::fetch_via_api_key(&http, key.expose(), day_start_ms).await {
            Ok(u) => {
                self.repo.record_usage(id, &u)?;
                Ok(u)
            }
            Err(err) => {
                self.repo
                    .record_failure(id, &err.message, err.code == ErrorCode::Unauthorized)?;
                Err(err)
            }
        }
    }

    /// 刷一个号的订阅账单（标价 / 折扣 / 发票），并写回库。
    ///
    /// 复用会话被拒时的重试规矩跟 `refresh_usage` 一样：先换一把再下结论，
    /// 免得一把提前失效的 access 把号误判成已失效。门户读失败（没有个人账单、
    /// 页面改了）不是凭证废了，不记 fatal。
    pub async fn refresh_billing(&self, id: &AccountId) -> Result<AccountBilling> {
        let http = self.client_for_account(id, None)?;
        let outcome = self
            .with_session(id, |token| {
                let http = http.clone();
                async move { billing::fetch(&http, &token).await }
            })
            .await;

        match outcome {
            Ok(b) => {
                self.repo.record_billing(id, &b)?;
                Ok(b)
            }
            Err(err) => {
                if err.code == ErrorCode::Unauthorized {
                    self.repo.record_failure(id, &err.message, true)?;
                }
                Err(err)
            }
        }
    }

    /// 拉取这个号的调用明细记录（官方 `GetFilteredUsageEvents` / `get-filtered-usage-events`）。
    pub async fn list_usage_events(
        &self,
        id: &AccountId,
        page: u32,
        page_size: u32,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> Result<UsageEventsReport> {
        let account = self.repo.get(id)?;
        let can_session = account.has_refresh || account.has_live_access();

        if can_session {
            let page = page.max(1);
            let page_size = page_size.clamp(1, 100);
            let http = self.client_for_account(id, Some(&account))?;
            let outcome = self
                .with_session(id, |token| {
                    let http = http.clone();
                    async move {
                        usage::fetch_filtered_events(
                            &http, &token, page, page_size, start_ms, end_ms,
                        )
                        .await
                    }
                })
                .await;

            match outcome {
                Ok(r) => return Ok(r),
                Err(err) => {
                    if !account.has_api_key {
                        return Err(err);
                    }
                    tracing::info!(
                        email = %account.email,
                        error = %err.message,
                        "session 调用明细失败，改走 crsr_ API Key"
                    );
                }
            }
        }

        if account.has_api_key {
            let key = self.repo.require_secret(id, AccountSecret::ApiKey)?;
            let page = page.max(1);
            let page_size = page_size.clamp(1, 100);
            let http = self.client_for_account(id, Some(&account))?;
            return usage::fetch_filtered_events_via_api_key(
                &http,
                key.expose(),
                page,
                page_size,
                start_ms,
                end_ms,
            )
            .await;
        }

        Err(AppError::invalid(
            "该账号没有可用的 session token 或 API Key，无法查询调用明细。",
        ))
    }

    /// 改按需计费，成功后再刷一遍用量，让抽屉立刻看到新上限。
    pub async fn set_on_demand(
        &self,
        id: &AccountId,
        enabled: bool,
        limit_cents: Option<f64>,
        day_start_ms: Option<i64>,
    ) -> Result<AccountUsage> {
        self.apply_on_demand(id, enabled, limit_cents).await?;
        self.refresh_usage(id, day_start_ms).await
    }

    /// 只写按需计费，不刷用量。
    ///
    /// 自动配置流水线用它：刷用量是流水线的最后一步，中间每步各刷一次等于把最贵的那个
    /// 动作做四遍。
    pub async fn apply_on_demand(
        &self,
        id: &AccountId,
        enabled: bool,
        limit_cents: Option<f64>,
    ) -> Result<()> {
        let http = self.client_for_account(id, None)?;
        self.with_session(id, |token| {
            let http = http.clone();
            async move { usage::set_on_demand(&http, &token, enabled, limit_cents).await }
        })
        .await
    }

    /// 打开 Fable 5 的数据保留策略同意。幂等，见 [`usage::set_data_retention_consent`]。
    pub async fn apply_data_retention(&self, id: &AccountId) -> Result<()> {
        let http = self.client_for_account(id, None)?;
        self.with_session(id, |token| {
            let http = http.clone();
            async move {
                usage::set_data_retention_consent(
                    &http,
                    &token,
                    usage::FABLE5_MODEL_ID,
                    usage::FABLE5_CONSENT_VERSION,
                )
                .await
            }
        })
        .await
    }

    /// 批量刷。**一个失败不影响其余**——刷一批号时中途报错整批停掉是最没用的行为。
    ///
    /// 串行而不是并发：六个 dashboard 接口本身已经是并发的，再叠一层会被 Cursor 限流。
    /// 号与号之间还要再歇 `ACCOUNT_GAP`，把一次「全刷」摊平成细水长流而不是一记突发。
    pub async fn refresh_all(
        &self,
        ids: &[AccountId],
        day_start_ms: Option<i64>,
        on_each: &(dyn Fn(&AccountId, std::result::Result<(), &AppError>) + Sync),
    ) -> Result<Vec<(AccountId, Result<AccountUsage>)>> {
        let _guard = self.begin_batch()?;
        let mut out = Vec::with_capacity(ids.len());
        for (i, id) in ids.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(ACCOUNT_GAP).await;
            }
            let result = self.refresh_usage(id, day_start_ms).await;
            match &result {
                Ok(_) => on_each(id, Ok(())),
                Err(err) => on_each(id, Err(err)),
            }
            out.push((id.clone(), result));
        }
        Ok(out)
    }

    fn begin_batch(&self) -> Result<RunGuard<'_>> {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return Err(AppError::new(ErrorCode::Busy, "已经有一批号在跑了。")
                .with_hint("等这一批跑完再点；两批同时跑只会更慢，还容易被上游限流。"));
        }
        Ok(RunGuard(&self.refreshing))
    }

    /* ── 自动配置 ──────────────────────────────────────────────────────────── */

    /// 给一个号跑一条自动配置流水线：铸 key → 换 session → 开按需 → 开数据保留 → 刷用量。
    /// 哪几步跑、为什么跳过，见 [`crate::provision`]。
    ///
    /// 一步失败只记在报告里，不中断后面的步骤；返回 `Err` 只有一种情况——号本身读不出来
    /// （跑到一半被删了）。
    pub async fn provision(
        &self,
        id: &AccountId,
        plan: &ProvisionPlan,
        day_start_ms: Option<i64>,
    ) -> Result<ProvisionReport> {
        let mut account = self.repo.get(id)?;
        let mut steps = Vec::new();

        for step in plan.steps() {
            let report = match provision::decide(step, &account) {
                Err(reason) => StepReport::skipped(step, reason),
                Ok(()) => match self.run_provision_step(step, id, plan, day_start_ms).await {
                    Ok(()) => StepReport::done(step),
                    Err(err) => StepReport::failed(step, err.message.clone()),
                },
            };
            // 做成了就重读一遍：转换给号添了 refresh、铸 key 翻了 has_api_key、刷用量换了
            // 那份快照，后面几步的前置条件跟着一起变（见 `provision::decide` 的注释）。
            if report.state == StepState::Done {
                account = self.repo.get(id)?;
            }
            steps.push(report);
        }

        Ok(ProvisionReport {
            id: id.as_str().to_string(),
            email: account.email.clone(),
            steps,
        })
    }

    async fn run_provision_step(
        &self,
        step: ProvisionStep,
        id: &AccountId,
        plan: &ProvisionPlan,
        day_start_ms: Option<i64>,
    ) -> Result<()> {
        match step {
            ProvisionStep::MintApiKey => self.mint_api_key(id).await.map(|_| ()),
            ProvisionStep::ConvertSession => self.convert_web_to_session(id).await.map(|_| ()),
            ProvisionStep::OnDemand => {
                self.apply_on_demand(id, true, plan.on_demand_limit_cents)
                    .await
            }
            ProvisionStep::DataRetention => self.apply_data_retention(id).await,
            ProvisionStep::RefreshUsage => self.refresh_usage(id, day_start_ms).await.map(|_| ()),
        }
    }

    /// 批量配置。纪律跟 [`Self::refresh_all`] 一样：串行、号与号之间歇 `ACCOUNT_GAP`、
    /// 共用同一把单飞闸（两者花的是同一份上游请求预算），一个号出事不影响其余。
    ///
    /// `on_each` 在每个号跑完时回调一次，用来把进度发给前端——一个号要走五步、十来个请求，
    /// 一批几十个号是分钟级的活，只在最后一次性交付结果的话界面得空着转几分钟。
    pub async fn provision_all(
        &self,
        ids: &[AccountId],
        plan: &ProvisionPlan,
        day_start_ms: Option<i64>,
        on_each: &(dyn Fn(&ProvisionReport) + Sync),
    ) -> Result<Vec<ProvisionReport>> {
        if plan.is_empty() {
            return Err(AppError::invalid("没勾任何要配置的项。").with_hint("至少勾一项再开始。"));
        }
        let _guard = self.begin_batch()?;
        let mut out = Vec::with_capacity(ids.len());
        for (i, id) in ids.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(ACCOUNT_GAP).await;
            }
            match self.provision(id, plan, day_start_ms).await {
                Ok(report) => {
                    on_each(&report);
                    out.push(report);
                }
                Err(err) => {
                    // 号读不出来（配置途中被删、被换 id）：这一个略过，不拖累整批。
                    tracing::warn!(
                        account = %id.as_str(),
                        error = %err.message,
                        "自动配置略过一个号"
                    );
                }
            }
        }
        Ok(out)
    }

    /// OAuth 拿到 token 之后的落点：存 refresh，账号转「可用」。
    ///
    /// 若调用方留空邮箱，则优先回退到轮询响应携带的 `tokens.email`；仍为空时再经由
    /// 对应代理调用 Cursor `/api/auth/me` 从刚拿到的 `access_token` 反查真实邮箱。
    pub async fn complete_oauth(&self, email: &str, tokens: &OauthTokens) -> Result<Account> {
        self.complete_oauth_with_proxy(email, tokens, None).await
    }

    pub async fn complete_oauth_with_proxy(
        &self,
        email: &str,
        tokens: &OauthTokens,
        proxy_url: Option<&str>,
    ) -> Result<Account> {
        let resolved_email = if !email.trim().is_empty() {
            email.trim().to_string()
        } else if let Some(tok_email) = tokens
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            tok_email.to_string()
        } else {
            let http = match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
                Some(url) => usage::http_client_with_proxy(Some(url))?,
                None => self.client_checked()?,
            };
            token::resolve_email_from_token(&http, tokens.access_token.expose()).await?
        };
        let account = self.repo.upsert(NewAccount {
            email: resolved_email,
            refresh_token: Some(tokens.refresh_token.expose().to_string()),
            source: Some(Source::Local),
            ..Default::default()
        })?;
        self.repo.put_secret(
            &account.id,
            AccountSecret::Access,
            Some(tokens.access_token.expose()),
        )?;
        if let Some(user_id) = token::extract_user_id(tokens.access_token.expose()) {
            self.repo.set_workos_user_id(&account.id, &user_id)?;
        }
        self.repo.mark_active_clear_error(&account.id)?;
        self.repo.get(&account.id)
    }

    /// 列出这个号在 Cursor 侧的活跃会话。
    pub async fn list_sessions(
        &self,
        id: &AccountId,
    ) -> Result<Vec<crate::sessions::ActiveSession>> {
        let http = self.client_for_account(id, None)?;
        let session = self.session(id).await?;
        let current = token::extract_session_id(session.access_token.expose());
        crate::sessions::list_active(&http, session.access_token.expose(), current.as_deref()).await
    }

    /// 踢掉其它活跃会话，尽量保留 Nexus 手里这把。
    ///
    /// 对不上当前会话 id 时会全踢，然后验一把 refresh：还活着就继续用，废了就标
    /// 「需要重新授权」。
    pub async fn kick_other_sessions(
        &self,
        id: &AccountId,
    ) -> Result<crate::sessions::KickOutcome> {
        let http = self.client_for_account(id, None)?;
        let session = self.fresh_session(id).await?;
        let current = token::extract_session_id(session.access_token.expose());
        let (mut outcome, _) =
            crate::sessions::kick_others(&http, session.access_token.expose(), current.as_deref())
                .await?;

        // 验 refresh：全踢或踢错当前时，refresh 可能一起废。（`fresh_session` 走的是真交换，
        // 一定带 refresh；这里的兜底只是不让类型上的 Option 变成一个 unwrap。）
        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;
        let Some(refresh) = self
            .repo
            .secret(id, AccountSecret::Refresh)?
            .or_else(|| session.refresh_token.clone())
        else {
            return Ok(outcome);
        };
        let still = token::refresh_to_session(&http, refresh.expose()).await;
        match still {
            Ok(next) => {
                outcome.refresh_alive = true;
                if let Some(rotated) = next.refresh_token.as_ref() {
                    if rotated.expose() != refresh.expose() {
                        self.repo
                            .put_secret(id, AccountSecret::Refresh, Some(rotated.expose()))?;
                    }
                }
                self.repo.put_secret(
                    id,
                    AccountSecret::Access,
                    Some(next.access_token.expose()),
                )?;
            }
            Err(err) if err.code == ErrorCode::Unauthorized => {
                outcome.refresh_alive = false;
                self.repo.record_failure(
                    id,
                    "踢会话后 refresh_token 已失效，需要重新授权。",
                    true,
                )?;
            }
            Err(err) => {
                // 网络抖动别误判成废号——没拿到明确的 unauthorized 就当还活着。
                tracing::warn!(error = %err.message, "踢会话后校验 refresh 失败（未判死）");
            }
        }

        Ok(outcome)
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.default_http
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::MemorySecrets;

    fn service() -> AccountsService {
        AccountsService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
        )
    }

    #[tokio::test]
    async fn an_account_without_a_refresh_token_says_what_to_do_next() {
        let svc = service();
        let a = svc
            .repo
            .upsert(NewAccount {
                email: "a@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        let err = svc.session(&a.id).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::SecretMissing);
        assert!(err.hint.unwrap().contains("授权"));
    }

    #[tokio::test]
    async fn a_missing_account_reports_account_not_found() {
        let svc = service();
        let err = svc.session(&AccountId::from_raw("nope")).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::AccountNotFound);
    }

    #[tokio::test]
    async fn completing_oauth_creates_an_active_account() {
        let svc = service();
        let tokens = OauthTokens {
            access_token: aetherhub_core::Secret::new("at"),
            refresh_token: aetherhub_core::Secret::new("rt"),
            auth_id: None,
            email: None,
        };
        let a = svc
            .complete_oauth("New@Example.com", &tokens)
            .await
            .unwrap();
        assert_eq!(a.email, "new@example.com");
        assert_eq!(a.status, crate::model::Status::Active);
        assert!(a.has_refresh);
        assert_eq!(
            svc.repo
                .require_secret(&a.id, AccountSecret::Refresh)
                .unwrap()
                .expose(),
            "rt"
        );

        // 邮箱留空时应自动回退到 tokens.email，绝不因 Email::parse("") 崩掉。
        let blank_email_tokens = OauthTokens {
            access_token: aetherhub_core::Secret::new("at2"),
            refresh_token: aetherhub_core::Secret::new("rt2"),
            auth_id: None,
            email: Some("FromPoll@Example.com".into()),
        };
        let from_poll = svc
            .complete_oauth_with_proxy("   ", &blank_email_tokens, None)
            .await
            .unwrap();
        assert_eq!(from_poll.email, "frompoll@example.com");
        assert_eq!(from_poll.status, crate::model::Status::Active);
    }

    #[tokio::test]
    async fn completing_oauth_on_an_existing_account_upgrades_it_in_place() {
        let svc = service();
        let before = svc
            .repo
            .upsert(NewAccount {
                email: "a@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(before.status, crate::model::Status::NeedsLogin);

        let tokens = OauthTokens {
            access_token: aetherhub_core::Secret::new("at"),
            refresh_token: aetherhub_core::Secret::new("rt"),
            auth_id: None,
            email: None,
        };
        let after = svc.complete_oauth("a@example.com", &tokens).await.unwrap();
        assert_eq!(after.id, before.id, "不该建出第二个号");
        assert_eq!(after.status, crate::model::Status::Active);
        assert!(after.has_password, "原有的密码要留着");
    }

    #[tokio::test]
    async fn refresh_all_keeps_going_past_a_failure() {
        let svc = service();
        // 两个都没有 refresh，两个都会失败——重点是第二个也被处理到了。
        let a = svc
            .repo
            .upsert(NewAccount {
                email: "a@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        let b = svc
            .repo
            .upsert(NewAccount {
                email: "b@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();

        let seen = std::sync::Mutex::new(Vec::new());
        let out = svc
            .refresh_all(&[a.id.clone(), b.id.clone()], None, &|id, r| {
                seen.lock().unwrap().push((id.clone(), r.is_ok()))
            })
            .await
            .expect("闸没人占着，这一批该跑起来");

        assert_eq!(out.len(), 2);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "第一个失败不该让第二个被跳过"
        );
        assert!(out.iter().all(|(_, r)| r.is_err()));
    }

    #[tokio::test]
    async fn a_second_batch_is_refused_while_one_is_still_running() {
        // 前端的 busy 标记是组件局部的（切个 tab 再回来就重置了），拦不住第二次点击；
        // 两批同时跑等于把请求量翻倍，正是最该避免的那种突发。
        let svc = service();
        let guard = svc.begin_batch().expect("第一批该拿到闸");

        let err = svc.begin_batch().unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert!(err.hint.is_some(), "被拒了要说下一步怎么办");

        // 守卫析构即放闸，中途出错提前返回也不会把闸卡死。
        drop(guard);
        assert!(svc.begin_batch().is_ok(), "闸没放开");
    }

    /// 批量刷和批量配置花的是同一份上游预算，闸也该是同一把——否则「一边刷一边配」
    /// 正好绕过限流保护。
    #[tokio::test]
    async fn provisioning_and_refreshing_share_one_gate() {
        let svc = service();
        let guard = svc.begin_batch().unwrap();
        let err = svc
            .provision_all(&[], &ProvisionPlan::default(), None, &|_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        drop(guard);
        assert!(svc
            .provision_all(&[], &ProvisionPlan::default(), None, &|_| {})
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn an_empty_plan_is_refused_before_the_gate_is_taken() {
        let svc = service();
        let plan = ProvisionPlan {
            convert_session: false,
            mint_api_key: false,
            on_demand: false,
            on_demand_limit_cents: None,
            data_retention: false,
            refresh_usage: false,
        };
        let err = svc
            .provision_all(&[], &plan, None, &|_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
        assert!(svc.begin_batch().is_ok(), "空计划不该占着闸");
    }

    /// 只有密码的号：五步全都因为前置条件不满足而跳过，一个上游请求都不发，
    /// 报告仍然是「成功」——「本来就没什么可做」和「做失败了」不是一回事。
    #[tokio::test]
    async fn an_account_with_nothing_to_do_reports_all_skips_and_no_failures() {
        let svc = service();
        let a = svc
            .repo
            .upsert(NewAccount {
                email: "a@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();

        let report = svc
            .provision(&a.id, &ProvisionPlan::default(), None)
            .await
            .unwrap();

        assert_eq!(report.email, "a@example.com");
        assert_eq!(report.steps.len(), 5);
        assert!(report
            .steps
            .iter()
            .all(|s| s.state == crate::provision::StepState::Skipped));
        assert!(report.ok());
    }

    /// 批量配置里一个号出事不该让后面的号被跳过——这跟 `refresh_all` 是同一条纪律。
    #[tokio::test]
    async fn provision_all_keeps_going_past_a_deleted_account() {
        let svc = service();
        let a = svc
            .repo
            .upsert(NewAccount {
                email: "a@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();

        let seen = std::sync::Mutex::new(Vec::new());
        let out = svc
            .provision_all(
                &[AccountId::from_raw("gone"), a.id.clone()],
                &ProvisionPlan::default(),
                None,
                &|r| seen.lock().unwrap().push(r.email.clone()),
            )
            .await
            .unwrap();

        assert_eq!(out.len(), 1, "读不出来的那个略过，不进结果");
        assert_eq!(*seen.lock().unwrap(), vec!["a@example.com".to_string()]);
    }

    #[tokio::test]
    async fn an_empty_batch_still_releases_the_gate() {
        let svc = service();
        assert!(svc
            .refresh_all(&[], None, &|_, _| {})
            .await
            .unwrap()
            .is_empty());
        assert!(svc.begin_batch().is_ok());
    }

    #[tokio::test]
    async fn session_and_force_refresh_coalesce_concurrent_waiters_under_per_account_lock() {
        use base64::Engine;
        let enc = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        let mk_jwt = |exp: i64| {
            let p = serde_json::json!({ "sub": "auth0|user_singleflight", "exp": exp });
            format!(
                "{}.{}.sig",
                enc(br#"{"alg":"HS256"}"#),
                enc(p.to_string().as_bytes())
            )
        };

        let svc = Arc::new(service());
        let stale_jwt = mk_jwt(1_600_000_000);
        let fresh_jwt =
            mk_jwt((time::OffsetDateTime::now_utc() + time::Duration::hours(2)).unix_timestamp());

        let acct = svc
            .repo
            .upsert(NewAccount {
                email: "singleflight@example.com".into(),
                refresh_token: Some("rt_rotating_1".into()),
                ..Default::default()
            })
            .unwrap();
        svc.repo
            .put_secret(&acct.id, AccountSecret::Access, Some(&stale_jwt))
            .unwrap();

        // 模拟第 1 个任务已拿到该账号的刷新锁正在与 WorkOS 换票，另外 5 个并发请求同时进来：
        let lock = svc.refresh_lock(&acct.id);
        let guard = lock.lock().await;

        let mut waiters = Vec::new();
        for _ in 0..5 {
            let s = Arc::clone(&svc);
            let id = acct.id.clone();
            waiters.push(tokio::spawn(async move { s.session(&id).await }));
        }
        let s_force = Arc::clone(&svc);
        let id_force = acct.id.clone();
        let force_waiter = tokio::spawn(async move { s_force.force_refresh(&id_force).await });
        tokio::task::yield_now().await;

        // 第 1 个任务把新 access 写回库并放锁；等待者醒来双检命中新票，绝不再打 refresh_to_session。
        svc.repo
            .put_secret(&acct.id, AccountSecret::Access, Some(&fresh_jwt))
            .unwrap();
        svc.repo
            .set_workos_user_id(&acct.id, "user_singleflight")
            .unwrap();
        drop(guard);

        for w in waiters {
            let sess = w.await.unwrap().unwrap();
            assert_eq!(sess.access_token.expose(), fresh_jwt);
            assert!(sess.reused);
        }
        let forced = force_waiter.await.unwrap().unwrap();
        assert_eq!(forced.access_token.expose(), fresh_jwt);

        // invalidate_cached 只清有 refresh_token 账号的缓存 access，不清 refresh_token 本身。
        svc.invalidate_cached(&acct.id).unwrap();
        assert!(svc
            .repo
            .secret(&acct.id, AccountSecret::Access)
            .unwrap()
            .is_none());
        assert!(svc
            .repo
            .secret(&acct.id, AccountSecret::Refresh)
            .unwrap()
            .is_some());

        svc.set_proxy(Some(" http://127.0.0.1:7890 ".into()));
        assert_eq!(
            svc.current_proxy().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        svc.set_proxy(None);
        assert!(svc.current_proxy().is_none());
    }

    #[tokio::test]
    async fn per_account_bound_proxy_overrides_global_proxy_and_routes_traffic() {
        use aetherhub_store::proxy_nodes::{bind_account, upsert_node, ProxyNodeInput};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let svc = service();
        svc.set_proxy(Some("http://127.0.0.1:19999".into()));

        let acct_bound = svc
            .repo
            .upsert(NewAccount {
                email: "bound@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        let acct_disabled = svc
            .repo
            .upsert(NewAccount {
                email: "disabled@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        let acct_unbound = svc
            .repo
            .upsert(NewAccount {
                email: "unbound@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();

        // 起一个本地假代理，验证绑定的账号请求真正经由该节点出站。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy_url = format!("http://127.0.0.1:{port}");
        let hit = Arc::new(Mutex::new(String::new()));
        let hit_clone = Arc::clone(&hit);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            *hit_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let enabled_node = upsert_node(
            &svc.db,
            ProxyNodeInput {
                id: None,
                name: "US-Home".into(),
                url: proxy_url.clone(),
                region: Some("US".into()),
                enabled: true,
                note: None,
                ..Default::default()
            },
        )
        .unwrap();
        let disabled_node = upsert_node(
            &svc.db,
            ProxyNodeInput {
                id: None,
                name: "JP-Off".into(),
                url: "http://127.0.0.1:18888".into(),
                region: Some("JP".into()),
                enabled: false,
                note: None,
                ..Default::default()
            },
        )
        .unwrap();

        bind_account(
            &svc.db,
            "cursor",
            acct_bound.id.as_str(),
            Some(&enabled_node.id),
        )
        .unwrap();
        bind_account(
            &svc.db,
            "cursor",
            acct_disabled.id.as_str(),
            Some(&disabled_node.id),
        )
        .unwrap();

        assert_eq!(
            svc.resolve_account_proxy(&acct_bound.id, Some(&acct_bound))
                .as_deref(),
            Some(proxy_url.as_str())
        );
        assert_eq!(
            svc.resolve_account_proxy(&acct_disabled.id, Some(&acct_disabled))
                .as_deref(),
            Some("http://127.0.0.1:19999"),
            "停用节点应回退全局代理"
        );
        assert_eq!(
            svc.resolve_account_proxy(&acct_unbound.id, Some(&acct_unbound))
                .as_deref(),
            Some("http://127.0.0.1:19999"),
            "未绑定账号应回退全局代理"
        );

        let client = svc
            .client_for_account(&acct_bound.id, Some(&acct_bound))
            .unwrap();
        let resp = client
            .get("http://example.com/cursor-probe")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
        server.await.unwrap();
        assert!(hit.lock().unwrap().contains("example.com"));

        // 开启强代理隔离：未绑定账号必须拦截，已绑定账号仍放行
        aetherhub_store::settings::set(
            &svc.db,
            "gateway.routing_policy",
            &serde_json::json!({ "strictProxyIsolation": true }),
        )
        .unwrap();
        assert!(svc
            .client_for_account(&acct_bound.id, Some(&acct_bound))
            .is_ok());
        assert!(svc
            .client_for_account(&acct_unbound.id, Some(&acct_unbound))
            .is_err());
        assert!(svc
            .client_for_account(&acct_disabled.id, Some(&acct_disabled))
            .is_err());
    }

    #[tokio::test]
    async fn keepalive_refresh_if_due_skips_archived_web_only_no_refresh_and_fresh_accounts() {
        use base64::Engine;
        let enc = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        let mk_jwt = |exp: i64, ty: &str| {
            let p = serde_json::json!({ "sub": "auth0|user_ka", "exp": exp, "type": ty });
            format!(
                "{}.{}.sig",
                enc(br#"{"alg":"HS256"}"#),
                enc(p.to_string().as_bytes())
            )
        };

        let svc = service();
        let far_exp =
            (time::OffsetDateTime::now_utc() + time::Duration::hours(48)).unix_timestamp();

        // 1) 无 refresh_token（仅 web 会话）→ 跳过
        let web_only = svc
            .repo
            .upsert(NewAccount {
                email: "web@example.com".into(),
                access_token: Some(mk_jwt(1_600_000_000, "web")),
                ..Default::default()
            })
            .unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(&web_only.id, 3600)
            .await
            .unwrap());

        // 2) 仅密码（无 refresh）→ 跳过
        let pw_only = svc
            .repo
            .upsert(NewAccount {
                email: "pw@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(&pw_only.id, 3600)
            .await
            .unwrap());

        // 3) 有 refresh 但 access token 还剩 48h，超过 margin(1h) → 跳过
        let fresh = svc
            .repo
            .upsert(NewAccount {
                email: "fresh@example.com".into(),
                refresh_token: Some("rt_fresh".into()),
                access_token: Some(mk_jwt(far_exp, "session")),
                ..Default::default()
            })
            .unwrap();
        assert!(!svc.keepalive_refresh_if_due(&fresh.id, 3600).await.unwrap());

        // 4) 已归档账号（即便 access 缺失且有 refresh）→ 跳过
        let archived = svc
            .repo
            .upsert(NewAccount {
                email: "archived@example.com".into(),
                refresh_token: Some("rt_archived".into()),
                ..Default::default()
            })
            .unwrap();
        svc.repo.set_archived(&archived.id, true).unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(&archived.id, 3600)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn keepalive_probe_api_key_skips_non_applicable_and_preserves_active_on_transient_error()
    {
        let svc = service();

        // 1) 同时带 refresh_token 与 api_key → 非 crsr_-only，跳过返回 Ok(false)
        let with_rt = svc
            .repo
            .upsert(NewAccount {
                email: "with-rt@example.com".into(),
                refresh_token: Some("rt_1".into()),
                api_key: Some("crsr_with_rt_123456".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!svc.keepalive_probe_api_key(&with_rt.id).await.unwrap());

        // 2) 无 api_key → 跳过返回 Ok(false)
        let no_key = svc
            .repo
            .upsert(NewAccount {
                email: "no-key@example.com".into(),
                cursor_password: Some("pw".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!svc.keepalive_probe_api_key(&no_key.id).await.unwrap());

        // 3) 已归档 crsr_-only → 跳过返回 Ok(false)
        let archived = svc
            .repo
            .upsert(NewAccount {
                email: "archived-key@example.com".into(),
                api_key: Some("crsr_archived_123456".into()),
                ..Default::default()
            })
            .unwrap();
        svc.repo.set_archived(&archived.id, true).unwrap();
        assert!(!svc.keepalive_probe_api_key(&archived.id).await.unwrap());

        // 4) Active crsr_-only 遇到暂态网络/代理故障：返回 Err 但绝不误标 NeedsLogin！
        let crsr_only = svc
            .repo
            .upsert(NewAccount {
                email: "crsr-only@example.com".into(),
                api_key: Some("crsr_live_1234567890".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(crsr_only.status, crate::model::Status::Active);
        svc.set_proxy(Some("http://127.0.0.1:1".into()));
        let err = svc
            .keepalive_probe_api_key(&crsr_only.id)
            .await
            .unwrap_err();
        assert_ne!(err.code, ErrorCode::Unauthorized);
        assert_eq!(
            svc.repo.get(&crsr_only.id).unwrap().status,
            crate::model::Status::Active,
            "暂态网络错误绝不能把 crsr_-only 账号误标为 NeedsLogin"
        );
    }
}
