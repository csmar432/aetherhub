//! 网关号池的名单：哪些号被用户**明确**放进了接力队。
//!
//! 号池里有号、Cursor 里登着号，不等于它们该被网关拿去出流量。网关背后是 Claude Code、Codex
//! 这类会自己跑很久的客户端，一个号被它悄悄用光，用户回到 IDE 才发现——所以进队必须是
//! 用户自己点的：没点过的号，[`RelayLane`](super::RelayLane) 既不列也不选。
//!
//! 三种名单：
//!
//! - **Cursor 号池**：按小写邮箱记，落在 `settings` 表的一个 JSON 数组里；号从哪个来源来
//!   （Cursor 正登着 / 托管）不影响它在不在名单里。
//! - **用户建的通道**（[`ChannelMembers`]）：按账号主键记，由通道表管（`channel_store`）。
//!   同一个号可以同时在几条通道里。
//! - **不过滤**：来源给什么就要什么。只剩测试和探针在用。

use super::sources::{Candidate, CandidateKind};
use aetherhub_core::Result;
use aetherhub_store::{settings, Db};
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

pub const SETTING_MEMBERS: &str = "gateway.members";

/// 通道里的一个号。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    /// 平台账号表里的主键（供应商通道是供应商的 id）。改了邮箱、换了显示名也认得。
    pub id: String,
    /// 加进来时的显示名。号被删了、拿不出凭证了，界面上还说得出是谁。
    pub label: String,
}

/// 用户建的一条通道里放了哪些号，顺序是加进来的顺序。
///
/// 通道表和接力队共用同一份：在界面上加一个号、移一个号，正在听的网关下一发就照新的走，
/// 不用重建通道。
#[derive(Debug, Default)]
pub struct ChannelMembers {
    list: RwLock<Vec<Member>>,
}

impl ChannelMembers {
    pub fn new(list: Vec<Member>) -> Self {
        Self {
            list: RwLock::new(dedupe(list)),
        }
    }

    pub fn list(&self) -> Vec<Member> {
        self.list.read().expect("channel members").clone()
    }

    pub fn ids(&self) -> Vec<String> {
        self.list
            .read()
            .expect("channel members")
            .iter()
            .map(|m| m.id.clone())
            .collect()
    }

    pub fn contains_id(&self, id: &str) -> bool {
        self.list
            .read()
            .expect("channel members")
            .iter()
            .any(|m| m.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.list.read().expect("channel members").is_empty()
    }

    pub fn len(&self) -> usize {
        self.list.read().expect("channel members").len()
    }

    /// 整份换掉。只有通道表在落库之后调它。
    pub fn replace(&self, list: Vec<Member>) {
        *self.list.write().expect("channel members") = dedupe(list);
    }
}

fn dedupe(list: Vec<Member>) -> Vec<Member> {
    let mut out: Vec<Member> = Vec::with_capacity(list.len());
    for m in list {
        if !m.id.trim().is_empty() && !out.iter().any(|e| e.id == m.id) {
            out.push(m);
        }
    }
    out
}

pub struct Roster {
    /// `None` = 只在内存里（测试、探针）。
    db: Option<Arc<Db>>,
    members: RwLock<BTreeSet<String>>,
    /// 「来源给什么就要什么」的名单：不过滤。
    open: bool,
    /// 用户建的通道：名单是通道表里的那一份，按账号主键比。
    bound: Option<Arc<ChannelMembers>>,
}

fn key(email: &str) -> String {
    email.trim().to_lowercase()
}

impl Roster {
    /// 从库里读出来；没有就是空名单——**默认谁也不在队里**。
    pub fn load(db: Arc<Db>) -> Self {
        let stored: Vec<String> = settings::get_or(&db, SETTING_MEMBERS, Vec::new());
        Self {
            db: Some(db),
            members: RwLock::new(
                stored
                    .iter()
                    .map(|e| key(e))
                    .filter(|e| !e.is_empty())
                    .collect(),
            ),
            open: false,
            bound: None,
        }
    }

    /// 不落库的名单。
    pub fn in_memory<S: AsRef<str>>(members: &[S]) -> Self {
        Self {
            db: None,
            members: RwLock::new(members.iter().map(|e| key(e.as_ref())).collect()),
            open: false,
            bound: None,
        }
    }

    /// 不过滤的名单：来源给出的候选都算在队里。
    pub fn open() -> Self {
        Self {
            db: None,
            members: RwLock::new(BTreeSet::new()),
            open: true,
            bound: None,
        }
    }

    /// 用户建的一条通道：只有挑进来的那几个号进队。
    pub fn bound(members: Arc<ChannelMembers>) -> Self {
        Self {
            db: None,
            members: RwLock::new(BTreeSet::new()),
            open: false,
            bound: Some(members),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn is_bound(&self) -> bool {
        self.bound.is_some()
    }

    pub fn contains(&self, email: &str) -> bool {
        if self.open {
            return true;
        }
        if let Some(b) = &self.bound {
            let k = key(email);
            return b.list().iter().any(|m| key(&m.label) == k);
        }
        self.members.read().expect("roster").contains(&key(email))
    }

    /// 这个候选在不在队里。用户建的通道按账号主键认，别的按标签。
    pub fn admits(&self, c: &Candidate) -> bool {
        if self.open {
            return true;
        }
        if let Some(b) = &self.bound {
            return match &c.kind {
                CandidateKind::Subscription { id, .. } => b.contains_id(id),
                CandidateKind::Stored(id) => b.contains_id(id.as_str()),
                CandidateKind::CursorLogin => false,
            };
        }
        self.contains(&c.label)
    }

    /// 名单里有、但此刻没有任何来源给出凭证的号（小写标签）：暂停了、掉了登录、被删了。
    pub fn missing(&self, present: &[&Candidate]) -> Vec<String> {
        if let Some(b) = &self.bound {
            return b
                .list()
                .into_iter()
                .filter(|m| {
                    !present.iter().any(|c| match &c.kind {
                        CandidateKind::Subscription { id, .. } => *id == m.id,
                        CandidateKind::Stored(id) => id.as_str() == m.id,
                        CandidateKind::CursorLogin => false,
                    })
                })
                .map(|m| key(&m.label))
                .collect();
        }
        self.list()
            .into_iter()
            .filter(|m| !present.iter().any(|c| c.label == *m))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        if let Some(b) = &self.bound {
            return b.is_empty();
        }
        !self.open && self.members.read().expect("roster").is_empty()
    }

    pub fn list(&self) -> Vec<String> {
        if let Some(b) = &self.bound {
            return b.list().iter().map(|m| key(&m.label)).collect();
        }
        self.members
            .read()
            .expect("roster")
            .iter()
            .cloned()
            .collect()
    }

    /// 放进名单。返回是不是新加的。用户建的通道的名单由通道表管，这里不动它。
    pub fn add(&self, email: &str) -> Result<bool> {
        if self.open || self.bound.is_some() {
            return Ok(false);
        }
        let k = key(email);
        if k.is_empty() {
            return Ok(false);
        }
        let mut m = self.members.write().expect("roster");
        let added = m.insert(k);
        if added {
            self.persist(&m)?;
        }
        Ok(added)
    }

    /// 移出名单。返回原来在不在。
    pub fn remove(&self, email: &str) -> Result<bool> {
        if self.open || self.bound.is_some() {
            return Ok(false);
        }
        let mut m = self.members.write().expect("roster");
        let removed = m.remove(&key(email));
        if removed {
            self.persist(&m)?;
        }
        Ok(removed)
    }

    fn persist(&self, members: &BTreeSet<String>) -> Result<()> {
        if let Some(db) = &self.db {
            let list: Vec<&String> = members.iter().collect();
            settings::set(db, SETTING_MEMBERS, &list)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::sources::QuotaHint;

    #[test]
    fn starts_empty_and_persists_across_loads() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let r = Roster::load(db.clone());
        assert!(r.is_empty(), "默认谁也不在队里");
        assert!(r.add(" A@X.com ").unwrap());
        assert!(!r.add("a@x.com").unwrap(), "同一个号第二次不算新加");
        assert!(r.contains("A@x.COM"), "按小写邮箱比");

        let again = Roster::load(db);
        assert_eq!(again.list(), vec!["a@x.com".to_string()]);
        assert!(again.remove("a@x.com").unwrap());
        assert!(!again.remove("a@x.com").unwrap());
        assert!(again.is_empty());
    }

    #[test]
    fn in_memory_roster_ignores_blank_entries_and_needs_no_db() {
        let r = Roster::in_memory(&["b@x.com", "A@x.com"]);
        assert_eq!(r.list(), vec!["a@x.com".to_string(), "b@x.com".to_string()]);
        assert!(!r.add("   ").unwrap());
        assert!(r.add("c@x.com").unwrap());
        assert!(r.contains("c@x.com"));
    }

    #[test]
    fn corrupt_setting_degrades_to_an_empty_roster() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        settings::set_raw(&db, SETTING_MEMBERS, "not json").unwrap();
        assert!(Roster::load(db).is_empty());
    }

    fn sub(id: &str, label: &str) -> Candidate {
        Candidate {
            label: label.into(),
            kind: CandidateKind::Subscription {
                channel: "claude",
                id: id.into(),
            },
            pinned_machine_id: None,
            quota: QuotaHint::default(),
        }
    }

    #[test]
    fn a_bound_roster_admits_by_account_id_and_follows_the_shared_list() {
        let members = Arc::new(ChannelMembers::new(vec![Member {
            id: "acc-1".into(),
            label: "A@x.com".into(),
        }]));
        let r = Roster::bound(members.clone());
        assert!(r.is_bound());
        assert!(
            r.admits(&sub("acc-1", "renamed@x.com")),
            "按主键认，不看标签"
        );
        assert!(!r.admits(&sub("acc-2", "a@x.com")), "标签撞上了也不算");
        assert!(!r.add("b@x.com").unwrap(), "名单由通道表管");

        let present = sub("acc-1", "a@x.com");
        assert!(r.missing(&[&present]).is_empty());
        assert_eq!(r.missing(&[]), vec!["a@x.com".to_string()]);

        members.replace(vec![
            Member {
                id: "acc-2".into(),
                label: "b@x.com".into(),
            },
            Member {
                id: "acc-2".into(),
                label: "dup".into(),
            },
        ]);
        assert_eq!(members.len(), 1, "同一个号只记一次");
        assert!(r.admits(&sub("acc-2", "b@x.com")), "换了名单立刻生效");
        assert!(!r.admits(&sub("acc-1", "a@x.com")));
        members.replace(vec![]);
        assert!(r.is_empty());
    }
}
