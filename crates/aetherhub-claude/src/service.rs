//! 登录、导入、刷额度、给网关发 access token。

use crate::callback::CallbackServer;
use crate::model::{
    ClaudeAccount, ClaudeAuthMode, ClaudeStatus, ClientProbe, ImportReport, LoginStart, LoginState,
};
use crate::oauth::{self, TokenSet};
use crate::protocol::{self, ImportPiece, OAuthCode};
use crate::repo::{ClaudeAccounts, SavedOauth, SavedToken};
use aetherhub_core::{AppError, ClaudeAccountId, Result, Secret};
use aetherhub_store::{Db, SecretStore};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

struct Pending {
    state: String,
    verifier: String,
    expires_at: i64,
    note: Option<String>,
    proxy_url: Option<String>,
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    server: Option<CallbackServer>,
    /// 授权码只能换一次。自动回调和手贴可能同时走到这里。
    used: Arc<AtomicBool>,
}

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);

pub struct ClaudeService {
    db: Arc<Db>,
    accounts: ClaudeAccounts,
    pending: Mutex<HashMap<String, Pending>>,
    latest_login: Mutex<Option<String>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    local_credentials_override: Mutex<Option<String>>,
}

impl ClaudeService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            accounts: ClaudeAccounts::new(db.clone(), secrets),
            db,
            pending: Mutex::new(HashMap::new()),
            latest_login: Mutex::new(None),
            refresh_locks: Mutex::new(HashMap::new()),
            #[cfg(test)]
            local_credentials_override: Mutex::new(None),
        }
    }

    /// 优先解析该 Claude 账号专属绑定的代理节点，开启强代理隔离时拦截未绑定账号，避免刷新与额度查询和推理走不同 IP。
    fn resolve_account_proxy_checked(
        &self,
        id: &ClaudeAccountId,
        account: Option<&ClaudeAccount>,
    ) -> Result<Option<String>> {
        let mut keys: Vec<&str> = vec![id.as_str()];
        if let Some(a) = account {
            keys.push(&a.label);
            keys.push(&a.account_ref);
            if let Some(ref em) = a.email {
                keys.push(em);
            }
        }
        aetherhub_store::proxy_nodes::resolve_account_proxy_checked(
            &self.db,
            &["claude"],
            &keys,
            None,
        )
    }

    /// 同步网关配置的出站代理（同时作用于推理与 OAuth 换票 / 资料 / 角色 / 额度请求）。
    pub fn set_proxy(&self, proxy_url: Option<String>) {
        crate::transport::set_outbound_proxy(proxy_url);
    }

    fn refresh_lock(&self, id: &ClaudeAccountId) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.as_str().to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<ClaudeAccount>> {
        self.accounts.list()
    }

    pub async fn start_login(&self, note: Option<String>) -> Result<LoginStart> {
        self.start_login_with_proxy(note, None).await
    }

    pub async fn start_login_with_proxy(
        &self,
        note: Option<String>,
        proxy_url: Option<String>,
    ) -> Result<LoginStart> {
        let verifier = random_token(32);
        let state = random_token(24);
        let authorize_url = protocol::authorize_url(&state, &protocol::code_challenge(&verifier));

        // 清理已过期会话，并通知任何仍在监听 54545 端口的旧回调退出释放端口，
        // 同时保留未过期未使用的 PKCE verifier 以防用户手贴上一页的回调地址。
        let had_active_listener = {
            let now = unix_now();
            let mut map = self.pending.lock().expect("claude login");
            map.retain(|_, p| {
                if p.expires_at < now || p.used.load(Ordering::SeqCst) {
                    p.cancelled.store(true, Ordering::SeqCst);
                    p.cancel_notify.notify_waiters();
                    false
                } else {
                    true
                }
            });
            let mut released = false;
            for p in map.values_mut() {
                if !p.cancelled.swap(true, Ordering::SeqCst) || p.server.is_some() {
                    released = true;
                }
                p.server.take();
                p.cancel_notify.notify_waiters();
            }
            released
        };
        if had_active_listener {
            tokio::task::yield_now().await;
        }

        let server = match CallbackServer::bind().await {
            Ok(server) => Some(server),
            Err(_) if had_active_listener => {
                tokio::time::sleep(Duration::from_millis(25)).await;
                match CallbackServer::bind().await {
                    Ok(server) => Some(server),
                    Err(err) => {
                        tracing::info!(%err, "54545 端口绑不上，退回手贴回调地址");
                        None
                    }
                }
            }
            Err(err) => {
                tracing::info!(%err, "54545 端口绑不上，退回手贴回调地址");
                None
            }
        };
        let callback_listening = server.is_some();
        self.pending.lock().expect("claude login").insert(
            state.clone(),
            Pending {
                state: state.clone(),
                verifier,
                expires_at: unix_now() + 600,
                note,
                proxy_url: proxy_url
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel_notify: Arc::new(tokio::sync::Notify::new()),
                server,
                used: Arc::new(AtomicBool::new(false)),
            },
        );
        *self.latest_login.lock().expect("claude latest login") = Some(state.clone());
        Ok(LoginStart {
            login_id: state,
            authorize_url,
            callback_listening,
        })
    }

    pub fn cancel_login(&self) {
        let mut map = self.pending.lock().expect("claude login");
        for (_, p) in map.drain() {
            p.cancelled.store(true, Ordering::SeqCst);
            p.cancel_notify.notify_waiters();
        }
        *self.latest_login.lock().expect("claude latest login") = None;
    }

    /// 等浏览器跳回 `localhost:54545/callback`，换票并落库。
    pub async fn wait_login(
        &self,
        session_id: &str,
        on_state: &(dyn Fn(LoginState) + Sync),
    ) -> Result<ClaudeAccount> {
        let (server, cancelled, cancel_notify) = {
            let mut pending = self.pending.lock().expect("claude login");
            if pending.is_empty() {
                return Err(AppError::new(
                    aetherhub_core::ErrorCode::Cancelled,
                    "已取消这次授权。",
                ));
            }
            let Some(slot) = pending.get_mut(session_id) else {
                return Err(AppError::invalid("这次授权已过期或不存在，重新发起一次。"));
            };
            (
                slot.server.take(),
                slot.cancelled.clone(),
                slot.cancel_notify.clone(),
            )
        };
        let Some(server) = server else {
            return Err(AppError::invalid("这次授权没有在本机监听回调。")
                .with_hint("把浏览器地址栏的回调地址贴进来完成。"));
        };
        let sid = session_id.to_string();
        let started = std::time::Instant::now();
        on_state(LoginState::Waiting {
            session_id: sid.clone(),
            elapsed_secs: 0,
        });
        let progress = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                on_state(LoginState::Waiting {
                    session_id: sid.clone(),
                    elapsed_secs: started.elapsed().as_secs(),
                });
            }
        };
        let is_cancelled = || cancelled.load(Ordering::SeqCst);
        let cancel_wait = async {
            if !cancelled.load(Ordering::SeqCst) {
                cancel_notify.notified().await;
            }
        };
        let received = tokio::select! {
            r = server.wait(session_id, CALLBACK_TIMEOUT, &is_cancelled) => r,
            _ = cancel_wait => Err(AppError::new(
                aetherhub_core::ErrorCode::Cancelled,
                "已取消这次授权。",
            )),
            _ = progress => unreachable!("进度循环不会自己结束"),
        };
        let received = match received {
            Ok(r) => r,
            Err(err) => {
                if err.code == aetherhub_core::ErrorCode::Cancelled {
                    on_state(LoginState::Cancelled { session_id: sid });
                } else {
                    self.pending
                        .lock()
                        .expect("claude login")
                        .remove(session_id);
                    on_state(LoginState::Failed {
                        session_id: sid,
                        message: err.message.clone(),
                        hint: err.hint.clone(),
                    });
                }
                return Err(err);
            }
        };
        match self
            .finish_code(
                protocol::OAuthCode {
                    code: received.code,
                    state: received.state,
                },
                None,
                None,
            )
            .await
        {
            Ok(account) => {
                on_state(LoginState::Succeeded {
                    session_id: sid,
                    account: Box::new(account.clone()),
                    created: true,
                });
                Ok(account)
            }
            Err(err) => {
                on_state(LoginState::Failed {
                    session_id: sid,
                    message: err.message.clone(),
                    hint: err.hint.clone(),
                });
                Err(err)
            }
        }
    }

    pub async fn import_text(&self, text: &str, note: Option<&str>) -> Result<ImportReport> {
        self.import_text_with_proxy(text, note, None).await
    }

    pub async fn import_text_with_proxy(
        &self,
        text: &str,
        note: Option<&str>,
        proxy_url: Option<&str>,
    ) -> Result<ImportReport> {
        let pieces = protocol::classify_import_many(text);
        if pieces.is_empty() {
            return Err(AppError::invalid("认不出这份 Claude 凭证。").with_hint(
                "贴授权页回调地址、~/.claude/.credentials.json（支持 JSON 数组 / sub2api 包），或 sk-ant- 开头的 setup-token / API Key。",
            ));
        }
        let mut accounts = Vec::new();
        let mut skipped = Vec::new();
        for piece in pieces {
            let res = match piece {
                ImportPiece::Code(code) => self.finish_code(code, note, proxy_url).await,
                ImportPiece::Credentials(creds) => {
                    let expires_at = creds.expires_at_ms.and_then(rfc3339_ms);
                    self.accounts.save_oauth(SavedOauth {
                        account_ref: creds
                            .account_uuid
                            .clone()
                            .unwrap_or_else(|| stable_ref("oauth", &creds.access_token)),
                        email: creds.email,
                        plan: creds.plan,
                        access_token: creds.access_token,
                        refresh_token: creds.refresh_token,
                        expires_at,
                        note: note.map(str::to_string),
                    })
                }
                ImportPiece::SetupToken(token) => self.accounts.save_static(SavedToken {
                    account_ref: stable_ref("setup", &token),
                    mode: ClaudeAuthMode::SetupToken,
                    token,
                    note: note.map(str::to_string),
                }),
                ImportPiece::ApiKey(token) => self.accounts.save_static(SavedToken {
                    account_ref: stable_ref("apikey", &token),
                    mode: ClaudeAuthMode::ApiKey,
                    token,
                    note: note.map(str::to_string),
                }),
            };
            match res {
                Ok(acct) => accounts.push(acct),
                Err(err) => skipped.push(err.message),
            }
        }
        if accounts.is_empty() {
            let detail = skipped.first().cloned().unwrap_or_default();
            return Err(AppError::invalid(format!("Claude 凭证导入失败：{detail}")));
        }
        Ok(ImportReport { accounts, skipped })
    }

    pub fn probe_local(&self) -> ClientProbe {
        let path = credentials_path();
        let present = path.as_ref().is_some_and(|p| p.is_file());
        ClientProbe {
            present,
            path: path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/.claude/.credentials.json".into()),
            also: (!present && cfg!(target_os = "macos")).then(|| KEYCHAIN_LABEL.into()),
        }
    }

    pub async fn import_local(&self, note: Option<&str>) -> Result<ImportReport> {
        self.import_local_with_proxy(note, None).await
    }

    pub async fn import_local_with_proxy(
        &self,
        note: Option<&str>,
        proxy_override: Option<&str>,
    ) -> Result<ImportReport> {
        let file = read_credentials_file();
        let keychain = if file.as_deref().is_some_and(has_oauth) {
            None
        } else {
            tokio::task::spawn_blocking(read_keychain)
                .await
                .ok()
                .flatten()
        };
        let Some(text) = prefer_local_blob(file, keychain) else {
            return Err(AppError::invalid("这台电脑上没找到 Claude Code 的登录态。").with_hint(
                "先在这台电脑上用 claude 登录一次，或改用「粘贴」。凭证在 ~/.claude/.credentials.json，macOS 上也可能在钥匙串「Claude Code-credentials」。",
            ));
        };
        self.import_text_with_proxy(&text, note, proxy_override)
            .await
    }

    pub async fn refresh_quota(&self, id: &ClaudeAccountId) -> Result<ClaudeAccount> {
        let account = self.accounts.get(id)?;
        if account.auth_mode == ClaudeAuthMode::ApiKey {
            let _ = self.accounts.set_error(
                id,
                account.status,
                "API Key 不走订阅额度。用量在 Anthropic Console。",
            );
            return self.accounts.get(id);
        }
        let token = self.access_token(id).await?;
        let proxy = self.resolve_account_proxy_checked(id, Some(&account))?;
        match oauth::usage_with_proxy(token.expose(), proxy.as_deref()).await {
            Ok(quota) => self.accounts.set_usage(id, &quota),
            Err(err)
                if (err.code == aetherhub_core::ErrorCode::Unauthorized
                    || err.message.contains("HTTP 401"))
                    && account.auth_mode == ClaudeAuthMode::Oauth
                    && account.has_refresh =>
            {
                match self
                    .refresh_rejected_token(id.as_str(), Some(token.expose()))
                    .await
                {
                    Ok(true) => {
                        let fresh = self.access_token(id).await?;
                        match oauth::usage_with_proxy(fresh.expose(), proxy.as_deref()).await {
                            Ok(quota) => self.accounts.set_usage(id, &quota),
                            Err(retry_err) => {
                                let current_status = self
                                    .accounts
                                    .get(id)
                                    .map(|a| a.status)
                                    .unwrap_or(account.status);
                                let _ =
                                    self.accounts
                                        .set_error(id, current_status, &retry_err.message);
                                Err(retry_err)
                            }
                        }
                    }
                    Ok(false) => {
                        let _ = self.accounts.set_error(id, account.status, &err.message);
                        Err(err)
                    }
                    Err(refresh_err) => {
                        let current_status = self
                            .accounts
                            .get(id)
                            .map(|a| a.status)
                            .unwrap_or(account.status);
                        let _ = self
                            .accounts
                            .set_error(id, current_status, &refresh_err.message);
                        Err(refresh_err)
                    }
                }
            }
            Err(err) => {
                let _ = self.accounts.set_error(id, account.status, &err.message);
                Err(err)
            }
        }
    }

    pub fn set_enabled(&self, id: &ClaudeAccountId, enabled: bool) -> Result<ClaudeAccount> {
        self.accounts.set_enabled(id, enabled)
    }

    pub fn set_note(&self, id: &ClaudeAccountId, note: Option<&str>) -> Result<ClaudeAccount> {
        self.accounts.set_note(id, note)
    }

    pub fn remove(&self, id: &ClaudeAccountId) -> Result<()> {
        self.accounts.remove(id)?;
        self.refresh_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id.as_str());
        Ok(())
    }

    pub fn auth_mode_of_label(&self, label: &str) -> Option<ClaudeAuthMode> {
        self.route_of_label(label).map(|(mode, _)| mode)
    }

    /// 网关出站要知道这是哪一种票、账号锚点是谁（写进 `metadata.user_id`）。
    pub fn route_of_label(&self, label: &str) -> Option<(ClaudeAuthMode, String)> {
        self.accounts
            .by_label(label)
            .ok()
            .flatten()
            .map(|a| (a.auth_mode, a.account_ref))
    }

    /// 网关每次拿号都走这里。快过期的 OAuth 会先刷新，刷新失败把号标成需要重新授权。
    pub async fn access_token(&self, id: &ClaudeAccountId) -> Result<Secret> {
        let account = self.accounts.get(id)?;
        if account.status == ClaudeStatus::Dead || !account.enabled {
            return Err(AppError::unauthorized("这个 Claude 账号停用了。"));
        }
        if account.auth_mode == ClaudeAuthMode::ApiKey {
            return self
                .accounts
                .api_key(id)?
                .ok_or_else(|| AppError::unauthorized("这把 API Key 不在了。"));
        }
        if account.auth_mode == ClaudeAuthMode::Oauth {
            let expires = self.expiry_of(id)?;
            let stale = ClaudeAccounts::expires_soon(expires.as_deref(), unix_now());
            if stale || self.accounts.access(id)?.is_none() {
                let refreshed = self.refresh_oauth(id).await?;
                if !refreshed {
                    let latest_exp = self.expiry_of(id)?;
                    if ClaudeAccounts::expires_within(latest_exp.as_deref(), unix_now(), 0) {
                        let msg = "Claude OAuth 凭证已过期且无法续期，请重新授权。";
                        let _ = self.accounts.set_error(id, ClaudeStatus::NeedsLogin, msg);
                        return Err(AppError::unauthorized(msg).with_hint("重新授权一次。"));
                    }
                }
            }
        }
        self.accounts.access(id)?.ok_or_else(|| {
            AppError::unauthorized("没有可用的 Claude 登录态。").with_hint("重新授权一次。")
        })
    }

    /// 将缓存的 OAuth access token 标为已过期（仅限 OAuth 模式，不动 SetupToken / API Key），
    /// 供网关收到 401 后立即驱逐旧票。
    pub fn expire_access_token(&self, id: &str) -> Result<()> {
        let account_id = ClaudeAccountId::from_raw(id);
        let account = self.accounts.get(&account_id)?;
        if account.auth_mode == ClaudeAuthMode::Oauth {
            self.accounts.expire_access_token(&account_id)?;
        }
        Ok(())
    }

    /// 后台保活续期：仅刷新启用且活跃的 OAuth 账号且在 `margin_secs` 内过期；
    /// 自动跳过 SetupToken / ApiKey / 停用 / 无 refresh token 账号。
    pub async fn keepalive_refresh_if_due(&self, id: &str, margin_secs: i64) -> Result<bool> {
        let account_id = ClaudeAccountId::from_raw(id);
        let account = self.accounts.get(&account_id)?;
        if !account.enabled
            || account.status != ClaudeStatus::Active
            || account.auth_mode != ClaudeAuthMode::Oauth
            || !account.has_refresh
        {
            return Ok(false);
        }
        let margin = margin_secs.max(0);
        let expires = self.expiry_of(&account_id)?;
        let has_access = self.accounts.access(&account_id)?.is_some();
        if has_access && !ClaudeAccounts::expires_within(expires.as_deref(), unix_now(), margin) {
            return Ok(false);
        }
        self.refresh_oauth_inner(&account_id, Some(margin), None, false, true)
            .await
    }

    /// 后台本机热同步恢复：当启用的 OAuth 账号处于 `NeedsLogin` 时，通过身份核验的本地凭证解析
    /// （`~/.claude/.credentials.json` / macOS 钥匙串）查找同账号更新后的 `refresh_token`，
    /// 找到则落库并恢复 `Active`，返回 `Ok(true)`。
    pub async fn keepalive_resync_local_if_needed(&self, id: &str) -> Result<bool> {
        let account_id = ClaudeAccountId::from_raw(id);
        let account = self.accounts.get(&account_id)?;
        if !account.enabled
            || account.status != ClaudeStatus::NeedsLogin
            || account.auth_mode != ClaudeAuthMode::Oauth
        {
            return Ok(false);
        }
        let lock = self.refresh_lock(&account_id);
        let _guard = lock.lock().await;
        let account = self.accounts.get(&account_id)?;
        if !account.enabled
            || account.status != ClaudeStatus::NeedsLogin
            || account.auth_mode != ClaudeAuthMode::Oauth
        {
            return Ok(false);
        }
        let current_rt = self
            .accounts
            .refresh_token(&account_id)?
            .map(|s| s.expose().to_string())
            .unwrap_or_default();
        let Some(creds) = self
            .find_local_fresher_credentials(&account, &current_rt)
            .await
        else {
            return Ok(false);
        };
        let Some(new_rt) = creds
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(false);
        };
        let expires_at = creds.expires_at_ms.and_then(rfc3339_ms);
        self.accounts.store_access(
            &account_id,
            &creds.access_token,
            Some(new_rt),
            expires_at.as_deref(),
        )?;
        tracing::info!(
            account = %account_id,
            "Claude 保活本机热同步：已合并同账号新凭证并恢复 Active"
        );
        Ok(true)
    }

    /// 强制单飞刷新：OAuth 账号在互斥锁下刷新（等锁期间若已被别的任务刷出新票则直接复用）；
    /// SetupToken / ApiKey 不可刷新，直接返回当前凭证。
    pub async fn force_refresh(&self, id: &str) -> Result<String> {
        let account_id = ClaudeAccountId::from_raw(id);
        let account = self.accounts.get(&account_id)?;
        if account.status == ClaudeStatus::Dead || !account.enabled {
            return Err(AppError::unauthorized("这个 Claude 账号停用了。"));
        }
        if account.auth_mode == ClaudeAuthMode::ApiKey {
            let key = self
                .accounts
                .api_key(&account_id)?
                .ok_or_else(|| AppError::unauthorized("这把 API Key 不在了。"))?;
            return Ok(key.expose().to_string());
        }
        if account.auth_mode == ClaudeAuthMode::SetupToken {
            let tok = self
                .accounts
                .access(&account_id)?
                .ok_or_else(|| AppError::unauthorized("没有可用的 Claude setup-token。"))?;
            return Ok(tok.expose().to_string());
        }
        let before = self
            .accounts
            .access(&account_id)?
            .map(|s| s.expose().to_string());
        self.refresh_oauth_inner(&account_id, None, before.as_deref(), false, false)
            .await?;
        let fresh = self.accounts.access(&account_id)?.ok_or_else(|| {
            AppError::unauthorized("没有可用的 Claude 登录态。").with_hint("重新授权一次。")
        })?;
        Ok(fresh.expose().to_string())
    }

    /// 上游 401 后按被拒的旧 token 触发单飞刷新：若已有更新且未过期的票则返回 `Ok(true)` 不重复刷；
    /// 非 OAuth 账号返回 `Ok(false)`。
    pub async fn refresh_rejected_token(
        &self,
        id: &str,
        rejected_access: Option<&str>,
    ) -> Result<bool> {
        let account_id = ClaudeAccountId::from_raw(id);
        let account = self.accounts.get(&account_id)?;
        if account.status == ClaudeStatus::Dead
            || !account.enabled
            || account.auth_mode != ClaudeAuthMode::Oauth
            || !account.has_refresh
        {
            return Ok(false);
        }
        self.refresh_oauth_inner(&account_id, None, rejected_access, false, false)
            .await?;
        Ok(true)
    }

    async fn finish_code(
        &self,
        code: OAuthCode,
        note: Option<&str>,
        proxy_override: Option<&str>,
    ) -> Result<ClaudeAccount> {
        let (verifier, state, saved_note, saved_proxy, used, expired) = {
            let pending = self.pending.lock().expect("claude login");
            if pending.is_empty() {
                return Err(AppError::invalid("还没有开始授权。")
                    .with_hint("先点「打开授权页」，登录后再把回调地址贴回来。"));
            }
            let target = match code.state.as_deref() {
                Some(got) => pending.get(got).ok_or_else(|| {
                    AppError::invalid("授权回调的 state 对不上。")
                        .with_hint("重新打开授权页，不要混用已失效的链接。")
                })?,
                None => {
                    let latest = self
                        .latest_login
                        .lock()
                        .expect("claude latest login")
                        .clone();
                    latest
                        .as_deref()
                        .and_then(|k| pending.get(k))
                        .ok_or_else(|| {
                            AppError::invalid("还没有开始授权。")
                                .with_hint("先点「打开授权页」，登录后再把回调地址贴回来。")
                        })?
                }
            };
            (
                target.verifier.clone(),
                target.state.clone(),
                target.note.clone(),
                target.proxy_url.clone(),
                target.used.clone(),
                target.expires_at < unix_now(),
            )
        };
        if expired {
            if let Some(slot) = self.pending.lock().expect("claude login").remove(&state) {
                // 若通过隔离 WebView 拦截或手贴回调完成授权，立即唤醒并停止 54545 监听任务释放端口。
                slot.cancelled.store(true, Ordering::SeqCst);
                slot.cancel_notify.notify_waiters();
            }
            return Err(AppError::invalid("这次授权过期了。").with_hint("重新打开授权页。"));
        }
        if used.swap(true, Ordering::SeqCst) {
            return Err(AppError::invalid("这次授权已经用过了。"));
        }
        let effective_proxy = proxy_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(saved_proxy);
        let tokens = oauth::exchange_code_with_proxy(
            &code.code,
            &verifier,
            &state,
            effective_proxy.as_deref(),
        )
        .await?;
        if let Some(slot) = self.pending.lock().expect("claude login").remove(&state) {
            // 若通过隔离 WebView 拦截或手贴回调完成授权，立即唤醒并停止 54545 监听任务释放端口。
            slot.cancelled.store(true, Ordering::SeqCst);
            slot.cancel_notify.notify_waiters();
        }
        let note = note.map(str::to_string).or(saved_note);
        self.store_tokens(tokens, None, note.as_deref(), effective_proxy.as_deref())
            .await
    }

    async fn refresh_oauth(&self, id: &ClaudeAccountId) -> Result<bool> {
        self.refresh_oauth_inner(id, Some(protocol::REFRESH_AHEAD_SECS), None, true, false)
            .await
    }

    /// 核心单飞刷新逻辑。
    /// - `margin_secs = Some(m)`: 仅当过期时间在 `m` 秒内或无 access token 时才刷新（返回 `Ok(true)` 表示真的刷新了）。
    /// - `margin_secs = None`: 强制刷新；若提供了 `rejected_access` 且锁内已有不同且新鲜的新 access token，直接复用。
    /// - `allow_stale_fallback`: 仅实时 `access_token()` 路径允许暂态失败时回退到未过期旧票；
    ///   后台保活 `keepalive_refresh_if_due()` 传 `false`，确保暂态错误透传给退避/熔断器。
    /// - `only_active`: 仅后台保活传 `true`；主动取票与强制刷新允许 `NeedsLogin` 账号用现存 RT 重试恢复。
    async fn refresh_oauth_inner(
        &self,
        id: &ClaudeAccountId,
        margin_secs: Option<i64>,
        rejected_access: Option<&str>,
        allow_stale_fallback: bool,
        only_active: bool,
    ) -> Result<bool> {
        let lock = self.refresh_lock(id);
        let guard = lock.lock().await;
        let account = self.accounts.get(id)?;
        if only_active {
            if account.auth_mode != ClaudeAuthMode::Oauth
                || !account.enabled
                || account.status != ClaudeStatus::Active
                || !account.has_refresh
            {
                return Ok(false);
            }
        } else {
            if account.status == ClaudeStatus::Dead || !account.enabled {
                return Err(AppError::unauthorized("这个 Claude 账号停用了。"));
            }
            if account.auth_mode != ClaudeAuthMode::Oauth {
                return Ok(false);
            }
        }
        let expires = self.expiry_of(id)?;
        let current_access = self.accounts.access(id)?;
        if let Some(margin) = margin_secs {
            if !ClaudeAccounts::expires_within(expires.as_deref(), unix_now(), margin)
                && current_access.is_some()
            {
                return Ok(false);
            }
        } else if let (Some(rejected), Some(cur)) = (rejected_access, current_access.as_ref()) {
            if cur.expose() != rejected
                && !ClaudeAccounts::expires_soon(expires.as_deref(), unix_now())
            {
                return Ok(false);
            }
        }
        let Some(refresh) = self.accounts.refresh_token(id)? else {
            if allow_stale_fallback
                && margin_secs.is_some()
                && current_access.is_some()
                && !ClaudeAccounts::expires_within(expires.as_deref(), unix_now(), 0)
            {
                return Ok(false);
            }
            let msg = "这个号没有 refresh token，续不上。";
            let _ = self.accounts.set_error(id, ClaudeStatus::NeedsLogin, msg);
            return Err(AppError::unauthorized(msg).with_hint("重新授权一次。"));
        };
        let proxy = self.resolve_account_proxy_checked(id, Some(&account))?;
        match oauth::refresh_with_proxy(refresh.expose(), proxy.as_deref()).await {
            Ok(tokens) => {
                let expires_at = rfc3339_in(tokens.expires_in);
                // 续期换到的新票先落库，随即释放该账号的刷新锁，绝不跨 profile / roles 网络查询持锁！
                self.accounts.store_access(
                    id,
                    &tokens.access_token,
                    tokens.refresh_token.as_deref(),
                    expires_at.as_deref(),
                )?;
                drop(guard);
                self.enrich_profile_after_refresh(id, tokens).await;
                Ok(true)
            }
            // 换票端点说这把登录作废了（400/401 invalid_grant）：
            // 标 NeedsLogin 前先检查本机 `~/.claude/.credentials.json` / 钥匙串是否有同账号轮换出的新 refresh_token，
            // 有则热合并重试 1 次，避免与本机 Claude Code CLI 并发轮换时误杀好号。
            Err(err) if err.code == aetherhub_core::ErrorCode::Unauthorized => {
                if let Some(local_rt) = self
                    .find_local_fresher_refresh(&account, refresh.expose())
                    .await
                {
                    tracing::info!(
                        account = %id,
                        "Claude OAuth 刷新被拒，检测到本机凭证存在同账号的新 refresh_token，热合并重试 1 次"
                    );
                    match oauth::refresh_with_proxy(&local_rt, proxy.as_deref()).await {
                        Ok(tokens) => {
                            let expires_at = rfc3339_in(tokens.expires_in);
                            self.accounts.store_access(
                                id,
                                &tokens.access_token,
                                tokens.refresh_token.as_deref().or(Some(&local_rt)),
                                expires_at.as_deref(),
                            )?;
                            drop(guard);
                            self.enrich_profile_after_refresh(id, tokens).await;
                            return Ok(true);
                        }
                        Err(retry_err)
                            if retry_err.code == aetherhub_core::ErrorCode::Unauthorized =>
                        {
                            let _ = self.accounts.set_error(
                                id,
                                ClaudeStatus::NeedsLogin,
                                &retry_err.message,
                            );
                            return Err(retry_err);
                        }
                        Err(retry_err) => {
                            return Err(retry_err);
                        }
                    }
                }
                let _ = self
                    .accounts
                    .set_error(id, ClaudeStatus::NeedsLogin, &err.message);
                Err(err)
            }
            // 暂时续不上（网络、5xx、限流）：别把号标成要重新授权——那会把一个好号踢出号池，
            // 直到用户手动去点。提前 5 分钟换票，旧 token 多半还能用，先顶着。
            Err(err) => {
                if allow_stale_fallback && margin_secs.is_some() {
                    let still_valid = !ClaudeAccounts::expires_soon(
                        expires.as_deref(),
                        unix_now() - REFRESH_GRACE_SECS,
                    ) && self.accounts.access(id)?.is_some();
                    if still_valid {
                        tracing::warn!(account = %id, %err, "Claude 续期暂时失败，先用还没过期的旧 token");
                        return Ok(false);
                    }
                }
                Err(err)
            }
        }
    }

    async fn find_local_fresher_refresh(
        &self,
        account: &ClaudeAccount,
        tried_refresh: &str,
    ) -> Option<String> {
        self.find_local_fresher_credentials(account, tried_refresh)
            .await
            .and_then(|c| c.refresh_token)
    }

    async fn find_local_fresher_credentials(
        &self,
        account: &ClaudeAccount,
        tried_refresh: &str,
    ) -> Option<protocol::ImportedOauth> {
        let blobs: Vec<String> = {
            #[cfg(test)]
            {
                if let Some(override_blob) = self
                    .local_credentials_override
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    vec![override_blob]
                } else {
                    Vec::new()
                }
            }
            #[cfg(not(test))]
            {
                let mut out = Vec::new();
                if let Some(file) = read_credentials_file() {
                    out.push(file);
                }
                if let Some(kc) = tokio::task::spawn_blocking(read_keychain)
                    .await
                    .ok()
                    .flatten()
                {
                    out.push(kc);
                }
                out
            }
        };
        let oauth_count = self
            .accounts
            .list()
            .map(|l| {
                l.into_iter()
                    .filter(|a| a.auth_mode == ClaudeAuthMode::Oauth)
                    .count()
            })
            .unwrap_or(0);
        for blob in blobs {
            if let Some(creds) =
                match_local_claude_credentials(account, &blob, tried_refresh, oauth_count == 1)
            {
                return Some(creds);
            }
        }
        None
    }

    async fn enrich_profile_after_refresh(&self, id: &ClaudeAccountId, tokens: TokenSet) {
        let account = self.accounts.get(id).ok();
        let Ok(proxy) = self.resolve_account_proxy_checked(id, account.as_ref()) else {
            return;
        };
        let profile = oauth::profile_with_proxy(&tokens.access_token, proxy.as_deref())
            .await
            .ok();
        if let Err(err) = oauth::roles_with_proxy(&tokens.access_token, proxy.as_deref()).await {
            tracing::warn!("读取 Claude CLI 角色失败：{err}");
        }
        let email = profile
            .as_ref()
            .and_then(protocol::email_from_profile)
            .or(tokens.email);
        let plan = profile.as_ref().and_then(protocol::plan_from_profile);
        let _ = self
            .accounts
            .touch_profile(id, email.as_deref(), plan.as_deref());
    }

    async fn store_tokens(
        &self,
        tokens: TokenSet,
        existing: Option<&ClaudeAccountId>,
        note: Option<&str>,
        proxy_override: Option<&str>,
    ) -> Result<ClaudeAccount> {
        let expires_at = rfc3339_in(tokens.expires_in);
        // 续期换到的票先落库，再去查资料：refresh token 已经轮换，查资料卡住或进程退出，
        // 新票也不能跟着丢。
        if let Some(id) = existing {
            self.accounts.store_access(
                id,
                &tokens.access_token,
                tokens.refresh_token.as_deref(),
                expires_at.as_deref(),
            )?;
        }
        let proxy = match existing {
            Some(id) => {
                let account = self.accounts.get(id).ok();
                self.resolve_account_proxy_checked(id, account.as_ref())?
            }
            None => proxy_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let profile = oauth::profile_with_proxy(&tokens.access_token, proxy.as_deref())
            .await
            .ok();
        // 官方客户端换票后马上查角色。查不到不影响这次登录。
        if let Err(err) = oauth::roles_with_proxy(&tokens.access_token, proxy.as_deref()).await {
            tracing::warn!("读取 Claude CLI 角色失败：{err}");
        }
        let email = profile
            .as_ref()
            .and_then(protocol::email_from_profile)
            .or(tokens.email);
        let plan = profile.as_ref().and_then(protocol::plan_from_profile);
        let uuid = profile
            .as_ref()
            .and_then(protocol::uuid_from_profile)
            .or(tokens.account_uuid);
        if let Some(id) = existing {
            self.accounts
                .touch_profile(id, email.as_deref(), plan.as_deref())?;
            return self.accounts.get(id);
        }
        let account_ref = uuid.unwrap_or_else(|| stable_ref("oauth", &tokens.access_token));
        self.accounts.save_oauth(SavedOauth {
            account_ref,
            email,
            plan,
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at,
            note: note.map(str::to_string),
        })
    }

    fn expiry_of(&self, id: &ClaudeAccountId) -> Result<Option<String>> {
        self.accounts.access_expires_at(id)
    }
}

/// 续期暂时失败时，旧 token 离真正过期还剩至少一分钟才接着用。`expires_soon` 按提前
/// `REFRESH_AHEAD_SECS` 算，往回挪这么多秒就是「还剩 60 秒以上」。
const REFRESH_GRACE_SECS: i64 = protocol::REFRESH_AHEAD_SECS - 60;

fn random_token(n: usize) -> String {
    let mut raw = vec![0u8; n];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

fn stable_ref(kind: &str, token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    format!("{kind}:{}", hex_prefix(&digest, 8))
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    bytes.iter().take(n).map(|b| format!("{b:02x}")).collect()
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn rfc3339_in(secs: i64) -> Option<String> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_now() + secs).ok()?;
    dt.format(&Rfc3339).ok()
}

fn unix_secs_from_ts(ts: i64) -> i64 {
    if ts >= 10_000_000_000 || ts <= -10_000_000_000 {
        ts / 1000
    } else {
        ts
    }
}

fn rfc3339_ms(ts: i64) -> Option<String> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs_from_ts(ts)).ok()?;
    dt.format(&Rfc3339).ok()
}

fn match_local_claude_credentials(
    account: &ClaudeAccount,
    blob: &str,
    tried_refresh: &str,
    is_sole_oauth_account: bool,
) -> Option<protocol::ImportedOauth> {
    for piece in protocol::classify_import_many(blob) {
        let ImportPiece::Credentials(mut creds) = piece else {
            continue;
        };
        let Some(new_rt) = creds
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|rt| !rt.is_empty() && *rt != tried_refresh)
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(ref uuid) = creds.account_uuid {
            if !account.account_ref.starts_with("oauth:")
                && !uuid.trim().eq_ignore_ascii_case(account.account_ref.trim())
            {
                continue;
            }
        }
        if let (Some(ref local_email), Some(ref acct_email)) = (&creds.email, &account.email) {
            if !local_email.trim().eq_ignore_ascii_case(acct_email.trim()) {
                continue;
            }
        }
        let uuid_match = creds
            .account_uuid
            .as_deref()
            .is_some_and(|u| u.trim().eq_ignore_ascii_case(account.account_ref.trim()));
        let email_match = creds.email.as_deref().is_some_and(|e| {
            account
                .email
                .as_deref()
                .is_some_and(|mine| mine.trim().eq_ignore_ascii_case(e.trim()))
        });
        if uuid_match || email_match || is_sole_oauth_account {
            creds.refresh_token = Some(new_rt);
            return Some(creds);
        }
    }
    None
}

#[cfg(test)]
fn match_local_claude_refresh(
    account: &ClaudeAccount,
    blob: &str,
    tried_refresh: &str,
    is_sole_oauth_account: bool,
) -> Option<String> {
    match_local_claude_credentials(account, blob, tried_refresh, is_sole_oauth_account)
        .and_then(|c| c.refresh_token)
}

fn credentials_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))?;
    Some(
        PathBuf::from(home)
            .join(".claude")
            .join(".credentials.json"),
    )
}

const KEYCHAIN_LABEL: &str = "钥匙串 Claude Code-credentials";
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

fn read_credentials_file() -> Option<String> {
    let path = credentials_path()?;
    std::fs::read_to_string(path).ok()
}

fn has_oauth(text: &str) -> bool {
    matches!(
        protocol::classify_import(text),
        Some(protocol::ImportPiece::Credentials(_))
    )
}

/// 文件里已经是一份 OAuth 就用文件，免得再去碰钥匙串。
/// 两边都有时用过期更晚的那份。都认不出就把原文交回去，让导入去说该贴什么。
fn prefer_local_blob(file: Option<String>, keychain: Option<String>) -> Option<String> {
    match (file, keychain) {
        (Some(file), Some(keychain)) if has_oauth(&file) && has_oauth(&keychain) => {
            let file_exp = oauth_expiry(&file);
            let key_exp = oauth_expiry(&keychain);
            if key_exp > file_exp {
                Some(keychain)
            } else {
                Some(file)
            }
        }
        (Some(file), _) if has_oauth(&file) => Some(file),
        (_, Some(keychain)) if has_oauth(&keychain) => Some(keychain),
        (Some(file), keychain) => Some(file).or(keychain),
        (None, keychain) => keychain,
    }
}

fn oauth_expiry(text: &str) -> i64 {
    match protocol::classify_import(text) {
        Some(protocol::ImportPiece::Credentials(creds)) => {
            creds.expires_at_ms.map(unix_secs_from_ts).unwrap_or(0)
        }
        _ => 0,
    }
}

/// macOS 上 Claude Code 把 OAuth 放在登录钥匙串，服务名 `Claude Code-credentials`。
/// 只在用户点「从本机导入」时读。文件里已经有 token 就不会走到这里。
fn read_keychain() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let user = std::env::var("USER").ok();
        if let Some(user) = user.as_deref() {
            if let Some(text) = security_password(&["-a", user]) {
                return Some(text);
            }
        }
        security_password(&[])
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn security_password(extra: &[&str]) -> Option<String> {
    let mut args = vec!["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"];
    args.extend_from_slice(extra);
    let out = std::process::Command::new("/usr/bin/security")
        .args(&args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod local_import_tests {
    use super::*;

    fn blob(token: &str, expires: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{token}","refreshToken":"rt","expiresAt":{expires}}}}}"#
        )
    }

    #[test]
    fn a_usable_file_wins_over_an_older_keychain_entry() {
        let file = blob("file-token", 200);
        let keychain = blob("key-token", 100);
        let chosen = prefer_local_blob(Some(file.clone()), Some(keychain)).unwrap();
        assert!(chosen.contains("file-token"));
    }

    #[test]
    fn a_newer_keychain_entry_wins_when_both_are_oauth() {
        let file = blob("file-token", 100);
        let keychain = blob("key-token", 900);
        let chosen = prefer_local_blob(Some(file), Some(keychain)).unwrap();
        assert!(chosen.contains("key-token"));
    }

    #[test]
    fn keychain_fills_in_when_the_file_has_no_token() {
        let chosen = prefer_local_blob(Some("{}".into()), Some(blob("key-token", 1))).unwrap();
        assert!(chosen.contains("key-token"));
    }

    #[test]
    fn route_of_label_matches_case_insensitively_and_per_account_locks_are_isolated() {
        let svc = ClaudeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(aetherhub_store::MemorySecrets::new()),
        );
        let acct = svc
            .accounts
            .save_oauth(SavedOauth {
                account_ref: "ABCDEF123456".into(),
                email: Some("Alice.Upper@Example.COM".into()),
                plan: Some("max".into()),
                access_token: "at_1".into(),
                refresh_token: Some("rt_1".into()),
                expires_at: rfc3339_in(3600),
                note: None,
            })
            .unwrap();
        assert_eq!(acct.label, "Alice.Upper@Example.COM");
        // RelayLane 把标签转小写后仍然能找回原账号路由。
        let (mode, account_ref) = svc
            .route_of_label("alice.upper@example.com")
            .expect("case-insensitive label match");
        assert_eq!(mode, ClaudeAuthMode::Oauth);
        assert_eq!(account_ref, "ABCDEF123456");

        let api = svc
            .accounts
            .save_static(SavedToken {
                account_ref: "apikey:DEADBEEF1234".into(),
                mode: ClaudeAuthMode::ApiKey,
                token: "sk-ant-api03-test".into(),
                note: None,
            })
            .unwrap();
        assert_eq!(
            svc.auth_mode_of_label(&api.label.to_ascii_lowercase()),
            Some(ClaudeAuthMode::ApiKey)
        );

        // 两个不同账号各自拥有独立的单飞锁，互不阻塞。
        let lock_a = svc.refresh_lock(&acct.id);
        let lock_b = svc.refresh_lock(&api.id);
        assert!(!Arc::ptr_eq(&lock_a, &lock_b));
        assert!(Arc::ptr_eq(&lock_a, &svc.refresh_lock(&acct.id)));
    }

    #[test]
    fn rfc3339_ms_handles_both_unix_seconds_and_unix_milliseconds() {
        let secs = 1_750_000_000i64;
        let ms = secs * 1000;
        let from_secs = rfc3339_ms(secs).unwrap();
        let from_ms = rfc3339_ms(ms).unwrap();
        assert_eq!(from_secs, from_ms);
        assert!(from_secs.starts_with("2025-"), "got {from_secs}");

        // 比较文件与钥匙串过期时间时，秒与毫秒也能正确对齐比较。
        let file_secs = blob("file-secs", secs + 3600);
        let keychain_ms = blob("key-ms", ms);
        let chosen = prefer_local_blob(Some(file_secs), Some(keychain_ms)).unwrap();
        assert!(chosen.contains("file-secs"));
    }

    #[tokio::test]
    async fn keepalive_and_access_token_skip_static_modes_and_respect_margin() {
        let svc = ClaudeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(aetherhub_store::MemorySecrets::new()),
        );
        let setup = svc
            .accounts
            .save_static(SavedToken {
                account_ref: "setup:1".into(),
                mode: ClaudeAuthMode::SetupToken,
                token: "sk-ant-oat01-setup".into(),
                note: None,
            })
            .unwrap();
        let api = svc
            .accounts
            .save_static(SavedToken {
                account_ref: "apikey:1".into(),
                mode: ClaudeAuthMode::ApiKey,
                token: "sk-ant-api03-key".into(),
                note: None,
            })
            .unwrap();
        let fresh_oauth = svc
            .accounts
            .save_oauth(SavedOauth {
                account_ref: "uuid-fresh".into(),
                email: Some("fresh@example.com".into()),
                plan: Some("Max".into()),
                access_token: "at_fresh".into(),
                refresh_token: Some("rt_fresh".into()),
                expires_at: rfc3339_in(7200),
                note: None,
            })
            .unwrap();

        // SetupToken / ApiKey 即使 access_expires_at 为 None，也绝不触发 OAuth 刷新。
        assert_eq!(
            svc.access_token(&setup.id).await.unwrap().expose(),
            "sk-ant-oat01-setup"
        );
        assert_eq!(
            svc.access_token(&api.id).await.unwrap().expose(),
            "sk-ant-api03-key"
        );
        assert!(!svc
            .keepalive_refresh_if_due(setup.id.as_str(), 600)
            .await
            .unwrap());
        assert!(!svc
            .keepalive_refresh_if_due(api.id.as_str(), 600)
            .await
            .unwrap());
        assert!(!svc
            .keepalive_refresh_if_due(fresh_oauth.id.as_str(), 600)
            .await
            .unwrap());
        assert_eq!(
            svc.force_refresh(setup.id.as_str()).await.unwrap(),
            "sk-ant-oat01-setup"
        );
        assert_eq!(
            svc.force_refresh(api.id.as_str()).await.unwrap(),
            "sk-ant-api03-key"
        );

        // 停用账号同样跳过保活。
        svc.set_enabled(&fresh_oauth.id, false).unwrap();
        svc.expire_access_token(fresh_oauth.id.as_str()).unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(fresh_oauth.id.as_str(), 600)
            .await
            .unwrap());
    }

    #[test]
    fn match_local_claude_refresh_merges_same_account_and_rejects_foreign_account() {
        let svc = ClaudeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(aetherhub_store::MemorySecrets::new()),
        );
        let acct = svc
            .accounts
            .save_oauth(SavedOauth {
                account_ref: "uuid-alice".into(),
                email: Some("alice@example.com".into()),
                plan: Some("Max".into()),
                access_token: "at_1".into(),
                refresh_token: Some("rt_old".into()),
                expires_at: rfc3339_in(3600),
                note: None,
            })
            .unwrap();

        let same_uuid = r#"{"claudeAiOauth":{"accessToken":"at_2","refreshToken":"rt_new","accountUuid":"uuid-alice"}}"#;
        assert_eq!(
            match_local_claude_refresh(&acct, same_uuid, "rt_old", false).as_deref(),
            Some("rt_new")
        );
        // 相同 refresh_token 不重复试。
        assert!(match_local_claude_refresh(&acct, same_uuid, "rt_new", false).is_none());

        let foreign_uuid = r#"{"claudeAiOauth":{"accessToken":"at_3","refreshToken":"rt_foreign","accountUuid":"uuid-bob"}}"#;
        assert!(match_local_claude_refresh(&acct, foreign_uuid, "rt_old", true).is_none());

        let foreign_email = r#"{"email":"bob@example.com","claudeAiOauth":{"accessToken":"at_3","refreshToken":"rt_foreign"}}"#;
        assert!(match_local_claude_refresh(&acct, foreign_email, "rt_old", true).is_none());

        let same_email = r#"{"email":"ALICE@EXAMPLE.COM","claudeAiOauth":{"accessToken":"at_4","refreshToken":"rt_email_match"}}"#;
        assert_eq!(
            match_local_claude_refresh(&acct, same_email, "rt_old", false).as_deref(),
            Some("rt_email_match")
        );
    }

    #[tokio::test]
    async fn refresh_oauth_inner_rechecks_under_lock_and_keepalive_surfaces_transient_error() {
        let svc = Arc::new(ClaudeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(aetherhub_store::MemorySecrets::new()),
        ));
        let acct = svc
            .accounts
            .save_oauth(SavedOauth {
                account_ref: "uuid-lock".into(),
                email: Some("lock@example.com".into()),
                plan: Some("Max".into()),
                access_token: "at_still_valid".into(),
                refresh_token: Some("rt_lock".into()),
                expires_at: rfc3339_in(300),
                note: None,
            })
            .unwrap();

        // 1) 持锁期间账号被停用：等锁后必须直接返回 Ok(false)，绝不联网刷新。
        let lock = svc.refresh_lock(&acct.id);
        let guard = lock.lock().await;
        let svc_waiter = Arc::clone(&svc);
        let id_waiter = acct.id.as_str().to_string();
        let waiter =
            tokio::spawn(async move { svc_waiter.keepalive_refresh_if_due(&id_waiter, 900).await });
        tokio::task::yield_now().await;
        svc.set_enabled(&acct.id, false).unwrap();
        drop(guard);
        assert!(!waiter.await.unwrap().unwrap());

        // 2) 重新启用，经不可达账号级代理触发暂态错误：
        //    keepalive_refresh_if_due 必须返回 Err（不能被吞成 Ok(false)）且不标 NeedsLogin！
        svc.set_enabled(&acct.id, true).unwrap();
        let dead_node = aetherhub_store::proxy_nodes::upsert_node(
            &svc.db,
            aetherhub_store::proxy_nodes::ProxyNodeInput {
                id: None,
                name: "Dead".into(),
                url: "http://127.0.0.1:1".into(),
                region: None,
                enabled: true,
                note: None,
                ..Default::default()
            },
        )
        .unwrap();
        aetherhub_store::proxy_nodes::bind_account(
            &svc.db,
            "claude",
            acct.id.as_str(),
            Some(&dead_node.id),
        )
        .unwrap();

        let err = svc
            .keepalive_refresh_if_due(acct.id.as_str(), 900)
            .await
            .unwrap_err();
        assert_ne!(err.code, aetherhub_core::ErrorCode::Unauthorized);
        assert_eq!(
            svc.accounts.get(&acct.id).unwrap().status,
            ClaudeStatus::Active
        );

        // 3) 标为 NeedsLogin 后，keepalive_resync_local_if_needed 仅对同账号热恢复，异号跳过。
        svc.accounts
            .set_error(&acct.id, ClaudeStatus::NeedsLogin, "invalid_grant")
            .unwrap();
        *svc.local_credentials_override.lock().unwrap() = Some(
            r#"{"claudeAiOauth":{"accessToken":"at_foreign","refreshToken":"rt_foreign","accountUuid":"uuid-other"}}"#
                .into(),
        );
        assert!(!svc
            .keepalive_resync_local_if_needed(acct.id.as_str())
            .await
            .unwrap());
        assert_eq!(
            svc.accounts.get(&acct.id).unwrap().status,
            ClaudeStatus::NeedsLogin
        );

        *svc.local_credentials_override.lock().unwrap() = Some(
            r#"{"claudeAiOauth":{"accessToken":"at_resynced","refreshToken":"rt_resynced","accountUuid":"uuid-lock","expiresAt":4000000000}}"#
                .into(),
        );
        assert!(svc
            .keepalive_resync_local_if_needed(acct.id.as_str())
            .await
            .unwrap());
        assert_eq!(
            svc.accounts.get(&acct.id).unwrap().status,
            ClaudeStatus::Active
        );
        assert_eq!(
            svc.accounts
                .refresh_token(&acct.id)
                .unwrap()
                .unwrap()
                .expose(),
            "rt_resynced"
        );
        assert_eq!(
            svc.accounts.access(&acct.id).unwrap().unwrap().expose(),
            "at_resynced"
        );
    }
}
