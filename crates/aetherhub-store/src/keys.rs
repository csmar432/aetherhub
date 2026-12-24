//! 秘密的命名。形如 `acct/<id>/refresh`，按模块分段。
//!
//! ref 只在这里构造。散落各处手写字符串的后果是拼错一个字符就"秘密丢了"，
//! 而且 grep 不出来谁在读谁在写。

use aetherhub_core::{
    AccountId, AntigravityAccountId, BackupId, ChatGptAccountId, ClaudeAccountId,
    GeminiWebAccountId, KiroAccountId, ProfileId, QoderAccountId, ZcodeAccountId,
};

/// 一条秘密的引用。SQLite 里存的就是它的字符串形式。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef(String);

impl SecretRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 从库里读回来的 ref。不校验形状：老版本写下的 ref 也得能读。
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }
}

impl std::fmt::Display for SecretRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 一个账号身上可能存在的几种秘密。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccountSecret {
    /// Cursor refresh_token —— 长期凭证，能换 session、查用量。
    Refresh,
    /// Cursor access_token（refresh 换来的缓存，会过期）。
    Access,
    /// 当初粘进来的网站会话 JWT（`type=web`）。转成桌面 session 后 Access 会被盖掉，
    /// 这一份单独留着，凭证页还能看见原来那把。
    Web,
    /// Cursor 登录密码。
    CursorPassword,
    /// 邮箱密码（少数渠道要）。
    EmailPassword,
    /// 辅助邮箱。严格说不是秘密，但它和密码一起构成找回路径，同等对待。
    RecoveryEmail,
    /// 长期 User API Key（`crsr_…`）。不能登回 IDE，能兑短期 access 查基础用量。
    ApiKey,
}

impl AccountSecret {
    fn slug(self) -> &'static str {
        match self {
            AccountSecret::Refresh => "refresh",
            AccountSecret::Access => "access",
            AccountSecret::Web => "web",
            AccountSecret::CursorPassword => "cursor_pw",
            AccountSecret::EmailPassword => "email_pw",
            AccountSecret::RecoveryEmail => "recovery_email",
            AccountSecret::ApiKey => "api_key",
        }
    }

    /// 全部种类，删账号时逐个清。
    pub const ALL: [AccountSecret; 7] = [
        AccountSecret::Refresh,
        AccountSecret::Access,
        AccountSecret::Web,
        AccountSecret::CursorPassword,
        AccountSecret::EmailPassword,
        AccountSecret::RecoveryEmail,
        AccountSecret::ApiKey,
    ];
}

pub fn account_secret(id: &AccountId, kind: AccountSecret) -> SecretRef {
    SecretRef(format!("acct/{}/{}", id.as_str(), kind.slug()))
}

/// 一个 ChatGPT 账号身上的几种秘密。三样都是 OAuth 产物，来自 `codex login` 或我们自己的授权流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatGptSecret {
    /// refresh_token —— 长期凭证，会轮换（每次刷新换一把，旧的立刻作废）。
    Refresh,
    /// access_token（约十天有效，刷出来的缓存）。推理请求头 `Authorization` 就是它。
    Access,
    /// id_token。只为读身份 claims（邮箱、套餐、组织）；重新授权才会更新。
    IdToken,
}

impl ChatGptSecret {
    fn slug(self) -> &'static str {
        match self {
            ChatGptSecret::Refresh => "refresh",
            ChatGptSecret::Access => "access",
            ChatGptSecret::IdToken => "id_token",
        }
    }

    pub const ALL: [ChatGptSecret; 3] = [
        ChatGptSecret::Refresh,
        ChatGptSecret::Access,
        ChatGptSecret::IdToken,
    ];
}

pub fn chatgpt_secret(id: &ChatGptAccountId, kind: ChatGptSecret) -> SecretRef {
    SecretRef(format!("chatgpt/{}/{}", id.as_str(), kind.slug()))
}

/// Kiro 账号：access / refresh，以及 AWS SSO 刷新要用的 client 对。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiroSecret {
    Refresh,
    Access,
    ClientId,
    ClientSecret,
}

impl KiroSecret {
    fn slug(self) -> &'static str {
        match self {
            KiroSecret::Refresh => "refresh",
            KiroSecret::Access => "access",
            KiroSecret::ClientId => "client_id",
            KiroSecret::ClientSecret => "client_secret",
        }
    }

    pub const ALL: [KiroSecret; 4] = [
        KiroSecret::Refresh,
        KiroSecret::Access,
        KiroSecret::ClientId,
        KiroSecret::ClientSecret,
    ];
}

pub fn kiro_secret(id: &KiroAccountId, kind: KiroSecret) -> SecretRef {
    SecretRef(format!("kiro/{}/{}", id.as_str(), kind.slug()))
}

/// ZCode 账号：编码套餐的永久 API key、体验套餐的 JWT。
///
/// 两把不合并成一把：一份官方凭证里两者可能同时存在，而它们走的是不同的上游地址和认证头。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZcodeSecret {
    /// `{apiKeyId}.{apiKeySecret}`，coding-plan 用。
    ApiKey,
    /// zcode-plan 网关的 JWT，start-plan 用。
    Jwt,
}

impl ZcodeSecret {
    fn slug(self) -> &'static str {
        match self {
            ZcodeSecret::ApiKey => "api_key",
            ZcodeSecret::Jwt => "jwt",
        }
    }

    pub const ALL: [ZcodeSecret; 2] = [ZcodeSecret::ApiKey, ZcodeSecret::Jwt];
}

pub fn zcode_secret(id: &ZcodeAccountId, kind: ZcodeSecret) -> SecretRef {
    SecretRef(format!("zcode/{}/{}", id.as_str(), kind.slug()))
}

/// Qoder 账号的三把凭证。PAT 是长期的；job token 是拿它换来的短票，过期再换。
///
/// 聊天请求不拿 PAT 签名，只拿 job token。两把分开存，续期时不会把 PAT 盖掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QoderSecret {
    /// Personal Access Token（`pt-…`）。
    Pat,
    /// `jobToken/exchange` 换来的短票。
    JobToken,
    /// 短票的 refresh token。PAT 号续期走重新交换，这把留给设备登录的号。
    JobRefresh,
}

impl QoderSecret {
    fn slug(self) -> &'static str {
        match self {
            QoderSecret::Pat => "pat",
            QoderSecret::JobToken => "job_token",
            QoderSecret::JobRefresh => "job_refresh",
        }
    }

    pub const ALL: [QoderSecret; 3] = [
        QoderSecret::Pat,
        QoderSecret::JobToken,
        QoderSecret::JobRefresh,
    ];
}

pub fn qoder_secret(id: &QoderAccountId, kind: QoderSecret) -> SecretRef {
    SecretRef(format!("qoder/{}/{}", id.as_str(), kind.slug()))
}

/// Claude 账号的凭证。OAuth 用 access + refresh；setup-token 只占 access；
/// Console Key 占 api_key。三种不混在同一格里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaudeSecret {
    Access,
    Refresh,
    ApiKey,
}

impl ClaudeSecret {
    fn slug(self) -> &'static str {
        match self {
            ClaudeSecret::Access => "access",
            ClaudeSecret::Refresh => "refresh",
            ClaudeSecret::ApiKey => "api_key",
        }
    }

    pub const ALL: [ClaudeSecret; 3] = [
        ClaudeSecret::Access,
        ClaudeSecret::Refresh,
        ClaudeSecret::ApiKey,
    ];
}

pub fn claude_secret(id: &ClaudeAccountId, kind: ClaudeSecret) -> SecretRef {
    SecretRef(format!("claude/{}/{}", id.as_str(), kind.slug()))
}

/// Google 反重力 (Antigravity) 账号的凭证。OAuth 用 access + refresh。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AntigravitySecret {
    Access,
    Refresh,
}

impl AntigravitySecret {
    fn slug(self) -> &'static str {
        match self {
            AntigravitySecret::Access => "access",
            AntigravitySecret::Refresh => "refresh",
        }
    }

    pub const ALL: [AntigravitySecret; 2] = [AntigravitySecret::Access, AntigravitySecret::Refresh];
}

pub fn antigravity_secret(id: &AntigravityAccountId, kind: AntigravitySecret) -> SecretRef {
    SecretRef(format!("antigravity/{}/{}", id.as_str(), kind.slug()))
}

/// Gemini 网页账号的浏览器 Cookie。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeminiWebSecret {
    Cookie,
}

impl GeminiWebSecret {
    fn slug(self) -> &'static str {
        "cookie"
    }
}

pub fn gemini_web_secret(id: &GeminiWebAccountId, kind: GeminiWebSecret) -> SecretRef {
    SecretRef(format!("gemini-web/{}/{}", id.as_str(), kind.slug()))
}

/// 一个切号档的整套 `cursorAuth/*`（JSON）。
pub fn profile_auth(id: &ProfileId) -> SecretRef {
    SecretRef(format!("switch/{}/auth", id.as_str()))
}

/// 一份登录态备份。
pub fn backup_auth(id: &BackupId) -> SecretRef {
    SecretRef(format!("backup/{}", id.as_str()))
}

/// 一把「用 Key 接入」的供应商 API Key。
pub fn key_provider_secret(id: &str) -> SecretRef {
    SecretRef(format!("keyprov/{id}/api_key"))
}

/// 一把网关分发子密钥（`nxk-…` 明文）。
pub fn sub_key_secret(id: &str) -> SecretRef {
    SecretRef(format!("subkey/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_are_namespaced_per_module() {
        let acct = AccountId::from_raw("A1");
        assert_eq!(
            account_secret(&acct, AccountSecret::Refresh).as_str(),
            "acct/A1/refresh"
        );
        assert_eq!(
            account_secret(&acct, AccountSecret::CursorPassword).as_str(),
            "acct/A1/cursor_pw"
        );
        assert_eq!(
            account_secret(&acct, AccountSecret::ApiKey).as_str(),
            "acct/A1/api_key"
        );
        assert_eq!(
            profile_auth(&ProfileId::from_raw("P1")).as_str(),
            "switch/P1/auth"
        );
        assert_eq!(backup_auth(&BackupId::from_raw("B1")).as_str(), "backup/B1");
    }

    #[test]
    fn chatgpt_secrets_live_in_their_own_namespace() {
        let id = ChatGptAccountId::from_raw("C1");
        assert_eq!(
            chatgpt_secret(&id, ChatGptSecret::Refresh).as_str(),
            "chatgpt/C1/refresh"
        );
        assert_ne!(
            chatgpt_secret(&id, ChatGptSecret::Refresh),
            account_secret(&AccountId::from_raw("C1"), AccountSecret::Refresh),
            "同一个 id 串在两个平台下是两条秘密"
        );
        let refs: std::collections::HashSet<_> = ChatGptSecret::ALL
            .iter()
            .map(|k| chatgpt_secret(&id, *k))
            .collect();
        assert_eq!(refs.len(), ChatGptSecret::ALL.len());
    }

    #[test]
    fn kiro_and_other_secrets_do_not_collide_with_chatgpt() {
        let same = "X1";
        assert_eq!(
            kiro_secret(&KiroAccountId::from_raw(same), KiroSecret::Refresh).as_str(),
            "kiro/X1/refresh"
        );
        assert_ne!(
            kiro_secret(&KiroAccountId::from_raw(same), KiroSecret::Access),
            chatgpt_secret(&ChatGptAccountId::from_raw(same), ChatGptSecret::Access)
        );
        assert_eq!(
            zcode_secret(&ZcodeAccountId::from_raw(same), ZcodeSecret::ApiKey).as_str(),
            "zcode/X1/api_key"
        );
        assert_eq!(KiroSecret::ALL.len(), 4);
        assert_eq!(ZcodeSecret::ALL.len(), 2);
        assert_eq!(
            qoder_secret(&QoderAccountId::from_raw(same), QoderSecret::Pat).as_str(),
            "qoder/X1/pat"
        );
        assert_eq!(QoderSecret::ALL.len(), 3);
        assert_eq!(
            claude_secret(&ClaudeAccountId::from_raw(same), ClaudeSecret::Refresh).as_str(),
            "claude/X1/refresh"
        );
        assert_eq!(ClaudeSecret::ALL.len(), 3);
        assert_eq!(
            antigravity_secret(
                &AntigravityAccountId::from_raw(same),
                AntigravitySecret::Refresh
            )
            .as_str(),
            "antigravity/X1/refresh"
        );
        assert_eq!(AntigravitySecret::ALL.len(), 2);
    }

    #[test]
    fn a_zcode_account_keeps_its_two_credentials_apart() {
        // 一份官方凭证里 coding 的 key 和 start 的 JWT 可能同时存在，混成一把就串了。
        let id = ZcodeAccountId::from_raw("z1");
        assert_ne!(
            zcode_secret(&id, ZcodeSecret::ApiKey),
            zcode_secret(&id, ZcodeSecret::Jwt)
        );
    }

    #[test]
    fn every_account_secret_kind_has_a_distinct_slug() {
        let id = AccountId::from_raw("x");
        let refs: std::collections::HashSet<_> = AccountSecret::ALL
            .iter()
            .map(|k| account_secret(&id, *k))
            .collect();
        assert_eq!(refs.len(), AccountSecret::ALL.len());
    }
}
