//! Tauri 命令 —— IPC 边界。
//!
//! 约定（ARCHITECTURE §3.3）：
//!   - 命名 `<模块>_<动作>`；
//!   - **全部返回 `Result<T, AppError>`**，前端拿到的错误永远是同一个形状
//!     （`code` 分支、`message` 显示、`hint` 告诉用户下一步）；
//!   - 长任务用事件推进度，不让前端轮询；
//!   - **秘密永不经过 IPC**，除用户显式点「显示明文」的那一次（并记活动日志）。

pub mod accounts;
pub mod antigravity;
pub mod app;
pub mod backup;
pub mod chatgpt;
pub mod clash_nodes;
pub mod claude;
pub mod connect;
pub mod crsr;
pub mod daily_tasks;
pub mod gateway;
pub mod grokbot;
pub mod key_providers;
pub mod kiro;
pub mod mesh;
pub mod perms;
pub mod playground;
pub mod qoder;
pub mod switcher;
pub mod webview_login;
pub mod zcode;

/// 事件名。集中在这里，免得前后端各写各的字符串。
pub mod events {
    /// 切号进度。载荷是 `aetherhub_switcher::SwitchProgress`。
    pub const SWITCH_PROGRESS: &str = "switcher://progress";
    /// OAuth 轮询状态。载荷是 `aetherhub_accounts::OauthState`。
    pub const OAUTH_STATE: &str = "oauth://state";
    /// ChatGPT 授权（等本机 1455 回调）的状态。载荷是 `aetherhub_chatgpt::LoginState`。
    pub const CHATGPT_LOGIN: &str = "chatgpt://login";
    /// Claude 授权（等本机 54545 回调）的状态。载荷是 `aetherhub_claude::LoginState`。
    pub const CLAUDE_LOGIN: &str = "claude://login";
    /// Google Antigravity 授权（等本机 51121 回调）的状态。载荷是 `aetherhub_antigravity::LoginState`。
    pub const ANTIGRAVITY_LOGIN: &str = "antigravity://login";
    pub const KIRO_LOGIN: &str = "kiro://login";
    /// 批量刷用量的逐个结果。
    pub const ACCOUNT_REFRESHED: &str = "accounts://refreshed";
    /// 批量自动配置的逐个结果。载荷是 `aetherhub_accounts::ProvisionReport`。
    pub const ACCOUNT_PROVISIONED: &str = "accounts://provisioned";
    /// CRSR 补丁安装 / 卸载 / 还原进度。载荷是 `aetherhub_crsr::CrsrProgress`。
    pub const CRSR_PROGRESS: &str = "crsr://progress";
    /// 「试一下」的流式回字。载荷是 `commands::gateway::TryFrame`。
    pub const GATEWAY_TRY: &str = "gateway://try";
    /// 游乐场对话的流式回字。载荷同上（`TryFrame`），按 `id` 认是哪一次发送。
    pub const PLAYGROUND_CHAT: &str = "playground://chat";
}
