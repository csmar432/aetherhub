//! 活动日志。
//!
//! 记「谁在什么时候动了什么」，给用户看的那份账。两个用途：切号出问题时能回溯是哪一步，
//! 以及「显示明文凭证」这类敏感动作留痕（§8）。
//!
//! **不记秘密**：邮箱可以，token 绝不。这条靠 `Secret` 不实现 `Display` 挡住大半，
//! 剩下的靠 review。

use crate::db::Db;
use aetherhub_core::{now_iso, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "warn" => Level::Warn,
            "error" => Level::Error,
            _ => Level::Info,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: i64,
    pub at: String,
    pub level: Level,
    pub scope: String,
    pub email: Option<String>,
    pub message: String,
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+' | b'=')
}

/// 对写入活动日志的消息做脱敏处理，拦截意外拼入错误串的代理密码、Bearer、JWT、API Key 与 Refresh Token。
pub fn redact_secrets(input: &str) -> String {
    // 1. URL 基本认证凭据（`scheme://user:pass@host` -> `scheme://***@host`）
    let mut url_masked = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("://") {
        let after = &rest[pos + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        let url_part = &after[..end];
        let auth_end = url_part.find(['/', '?', '#']).unwrap_or(url_part.len());
        let authority = &url_part[..auth_end];
        if let Some(at) = authority.rfind('@') {
            url_masked.push_str(&rest[..pos + 3]);
            url_masked.push_str("***@");
            url_masked.push_str(&url_part[at + 1..]);
            rest = &after[end..];
        } else {
            url_masked.push_str(&rest[..pos + 3]);
            rest = after;
        }
    }
    url_masked.push_str(rest);

    // 2. Bearer 令牌与常见密钥/JWT 前缀逐 token 脱敏
    let bytes = url_masked.as_bytes();
    let mut out = String::with_capacity(url_masked.len());
    let mut i = 0usize;
    let mut next_is_bearer = false;
    while i < bytes.len() {
        if !is_token_char(bytes[i]) {
            let ch = url_masked[i..].chars().next().expect("valid utf8");
            out.push(ch);
            if !ch.is_whitespace() {
                next_is_bearer = false;
            }
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_char(bytes[i]) {
            i += 1;
        }
        let tok = &url_masked[start..i];
        if next_is_bearer {
            next_is_bearer = false;
            if tok.len() >= 8 {
                out.push_str("[REDACTED]");
                continue;
            }
        }
        if tok.eq_ignore_ascii_case("bearer") {
            next_is_bearer = true;
            out.push_str(tok);
            continue;
        }
        let is_jwt = tok.starts_with("eyJ") && tok.len() >= 24 && tok.matches('.').count() == 2;
        let known_prefix = [
            "sk-", "crsr_", "sbi_", "ghp_", "gho_", "AIza", "1//", "aor", "aoa",
        ]
        .iter()
        .find(|p| tok.starts_with(**p) && tok.len() >= p.len() + 10)
        .copied();
        if is_jwt {
            out.push_str("eyJ[REDACTED]");
        } else if let Some(prefix) = known_prefix {
            out.push_str(prefix);
            out.push_str("[REDACTED]");
        } else {
            out.push_str(tok);
        }
    }
    out
}

/// 写一条。失败只 warn 不返回错误 —— 日志写不进去不该让业务动作失败。
pub fn log(db: &Db, level: Level, scope: &str, email: Option<&str>, message: impl AsRef<str>) {
    let message = redact_secrets(message.as_ref());
    let result = db.with(|c| {
        c.execute(
            "INSERT INTO activity (at, level, scope, email, message) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![now_iso(), level.as_str(), scope, email, message],
        )
    });
    if let Err(err) = result {
        tracing::warn!(%err, "活动日志写入失败");
    }
}

pub fn info(db: &Db, scope: &str, email: Option<&str>, message: impl AsRef<str>) {
    log(db, Level::Info, scope, email, message);
}

pub fn warn(db: &Db, scope: &str, email: Option<&str>, message: impl AsRef<str>) {
    log(db, Level::Warn, scope, email, message);
}

pub fn error(db: &Db, scope: &str, email: Option<&str>, message: impl AsRef<str>) {
    log(db, Level::Error, scope, email, message);
}

/// 最近 N 条，新的在前。
pub fn recent(db: &Db, limit: u32) -> Result<Vec<Entry>> {
    db.read(|c| {
        let mut stmt = c.prepare(
            "SELECT id, at, level, scope, email, message FROM activity ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(Entry {
                id: r.get(0)?,
                at: r.get(1)?,
                level: Level::parse(&r.get::<_, String>(2)?),
                scope: r.get(3)?,
                email: r.get(4)?,
                message: r.get(5)?,
            })
        })?;
        rows.collect()
    })
}

/// 只留最近 `keep` 条。启动时跑一次，日志不会无限长。
pub fn prune(db: &Db, keep: u32) -> Result<usize> {
    db.with(|c| {
        c.execute(
            "DELETE FROM activity WHERE id NOT IN (SELECT id FROM activity ORDER BY id DESC LIMIT ?1)",
            [keep],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_reads_back_newest_first() {
        let db = Db::open_in_memory().unwrap();
        info(&db, "switcher", Some("a@example.com"), "已备份当前登录");
        warn(&db, "switcher", None, "Cursor 没在限时内退出");
        let rows = recent(&db, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].level, Level::Warn);
        assert_eq!(rows[1].level, Level::Info);
        assert_eq!(rows[1].email.as_deref(), Some("a@example.com"));
    }

    #[test]
    fn prune_keeps_only_the_newest() {
        let db = Db::open_in_memory().unwrap();
        for i in 0..20 {
            info(&db, "app", None, format!("事件 {i}"));
        }
        prune(&db, 5).unwrap();
        let rows = recent(&db, 100).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].message, "事件 19");
    }

    #[test]
    fn limit_is_honoured() {
        let db = Db::open_in_memory().unwrap();
        for i in 0..10 {
            info(&db, "app", None, format!("{i}"));
        }
        assert_eq!(recent(&db, 3).unwrap().len(), 3);
    }
}
