//! 用户建的通道，落在 `gateway_channels` / `gateway_channel_members` 两张表里（迁移 v26）。
//!
//! 一条通道 = 一个平台 + 一个前缀（就是它的 id）+ 用户挑进来的几个号。成员按账号主键记，
//! 同一个号可以同时在几条通道里。删除只打 `deleted_at`：前缀留下来当墓碑，客户端配置里还写着
//! 它的请求会被明确拒绝；同名的通道再建一次就把墓碑换掉。
//!
//! 这里只管存取，不认识平台的账号服务——成员的显示名由调用方（服务层）在加号时给。
//! 内存里留一份当前的通道和成员：网关每个请求都要问「这个号在不在队里」，不能每次查库。

use crate::lane::{ChannelMembers, Member};
use crate::pricing::DEFAULT_MULTIPLIER_BPS;
use aetherhub_core::{now_iso, AppError, Result};
use aetherhub_store::{Db, SqlExt};
use rusqlite::params;
use std::sync::{Arc, RwLock};

pub const MAX_MULTIPLIER_BPS: u32 = 1_000_000;

pub const fn default_multiplier_bps() -> u32 {
    DEFAULT_MULTIPLIER_BPS
}

#[derive(Clone)]
pub struct StoredChannel {
    pub id: String,
    pub platform: String,
    pub label: String,
    pub multiplier_bps: u32,
    pub created_at: String,
    /// 和接力队共用的那一份：改了立刻生效。
    pub members: Arc<ChannelMembers>,
}

impl std::fmt::Debug for StoredChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredChannel")
            .field("id", &self.id)
            .field("platform", &self.platform)
            .field("label", &self.label)
            .field("multiplier_bps", &self.multiplier_bps)
            .field("members", &self.members.len())
            .finish()
    }
}

/// 删掉的通道：只剩前缀当墓碑。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredChannel {
    pub id: String,
    pub platform: String,
    pub label: String,
}

pub struct ChannelStore {
    db: Arc<Db>,
    active: RwLock<Vec<StoredChannel>>,
}

impl ChannelStore {
    /// 读出来；读不出来（库坏了）就当一条都没有，网关照样起得来，界面上会显示空。
    pub fn load(db: Arc<Db>) -> Self {
        let active = read_active(&db).unwrap_or_else(|err| {
            tracing::warn!(%err, "读通道表失败，当作没有通道");
            Vec::new()
        });
        Self {
            db,
            active: RwLock::new(active),
        }
    }

    /// 当前的通道，按用户排的顺序。
    pub fn list(&self) -> Vec<StoredChannel> {
        self.active.read().expect("channel store").clone()
    }

    pub fn is_empty(&self) -> bool {
        self.active.read().expect("channel store").is_empty()
    }

    pub fn get(&self, id: &str) -> Option<StoredChannel> {
        let id = id.trim().to_ascii_lowercase();
        self.active
            .read()
            .expect("channel store")
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    /// 内存直取通道计费倍率基点（`10_000 = 1.0x`）；内置通道或未找到时回退 `10_000`。
    pub fn multiplier_bps(&self, id: &str) -> u32 {
        let id = id.trim();
        self.active
            .read()
            .expect("channel store")
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(id))
            .map(|c| c.multiplier_bps)
            .unwrap_or(DEFAULT_MULTIPLIER_BPS)
    }

    /// 删掉的通道（墓碑）。
    pub fn retired(&self) -> Vec<RetiredChannel> {
        self.db
            .read(|c| {
                let mut stmt = c.prepare(
                    "SELECT id, platform, label FROM gateway_channels
                     WHERE deleted_at IS NOT NULL ORDER BY deleted_at",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(RetiredChannel {
                        id: r.get(0)?,
                        platform: r.get(1)?,
                        label: r.get(2)?,
                    })
                })?;
                rows.collect()
            })
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "读删掉的通道失败");
                Vec::new()
            })
    }

    /// 这个平台建过的全部通道 id（含删掉的）。账本按通道记，按平台合计时要它。
    pub fn ids_ever(&self, platform: &str) -> Vec<String> {
        self.db
            .read(|c| {
                let mut stmt = c.prepare("SELECT id FROM gateway_channels WHERE platform = ?1")?;
                let rows = stmt.query_map([platform], |r| r.get::<_, String>(0))?;
                rows.collect()
            })
            .unwrap_or_default()
    }

    /// 建一条。`id` 已经校验过格式（见 `platform::validate_slug`）；这里只管「有没有重名」。
    /// 同名的墓碑会被换掉。
    pub fn create(
        &self,
        id: &str,
        platform: &str,
        label: &str,
        members: Vec<Member>,
    ) -> Result<StoredChannel> {
        self.create_with_multiplier(id, platform, label, members, DEFAULT_MULTIPLIER_BPS)
    }

    pub fn create_with_multiplier(
        &self,
        id: &str,
        platform: &str,
        label: &str,
        members: Vec<Member>,
        multiplier_bps: u32,
    ) -> Result<StoredChannel> {
        if multiplier_bps > MAX_MULTIPLIER_BPS {
            return Err(AppError::invalid(
                "通道计费倍率不能超过 100x（1000000 bps）。",
            ));
        }
        let id = id.trim().to_ascii_lowercase();
        let label = clean_label(label, &id);
        let mut active = self.active.write().expect("channel store");
        if active.iter().any(|c| c.id == id) {
            return Err(AppError::invalid(format!("已经有一条叫「{id}」的通道了。")));
        }
        let now = now_iso();
        let members = dedupe(members);
        self.db.tx(|tx| {
            // 同名的墓碑：成员随级联一起清掉。
            tx.execute(
                "DELETE FROM gateway_channels WHERE id = ?1 AND deleted_at IS NOT NULL",
                [&id],
            )
            .sql()?;
            let position: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM gateway_channels",
                    [],
                    |r| r.get(0),
                )
                .sql()?;
            tx.execute(
                "INSERT INTO gateway_channels
                   (id, platform, label, position, multiplier_bps, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    id,
                    platform,
                    label,
                    position,
                    i64::from(multiplier_bps),
                    now
                ],
            )
            .sql()?;
            write_members(tx, &id, &members, &now)
        })?;
        let stored = StoredChannel {
            id,
            platform: platform.to_string(),
            label,
            multiplier_bps,
            created_at: now,
            members: Arc::new(ChannelMembers::new(members)),
        };
        active.push(stored.clone());
        Ok(stored)
    }

    pub fn set_multiplier(&self, id: &str, multiplier_bps: u32) -> Result<StoredChannel> {
        if multiplier_bps > MAX_MULTIPLIER_BPS {
            return Err(AppError::invalid(
                "通道计费倍率不能超过 100x（1000000 bps）。",
            ));
        }
        let id = id.trim().to_ascii_lowercase();
        let mut active = self.active.write().expect("channel store");
        let Some(ch) = active.iter_mut().find(|c| c.id == id) else {
            return Err(no_such(&id));
        };
        self.db.with(|c| {
            c.execute(
                "UPDATE gateway_channels SET multiplier_bps = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, i64::from(multiplier_bps), now_iso()],
            )
        })?;
        ch.multiplier_bps = multiplier_bps;
        Ok(ch.clone())
    }

    pub fn rename(&self, id: &str, label: &str) -> Result<StoredChannel> {
        let mut active = self.active.write().expect("channel store");
        let Some(ch) = active.iter_mut().find(|c| c.id == id) else {
            return Err(no_such(id));
        };
        let label = clean_label(label, id);
        self.db.with(|c| {
            c.execute(
                "UPDATE gateway_channels SET label = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, label, now_iso()],
            )
        })?;
        ch.label = label;
        Ok(ch.clone())
    }

    /// 整份换掉这条通道的成员。
    pub fn set_members(&self, id: &str, members: Vec<Member>) -> Result<StoredChannel> {
        let active = self.active.read().expect("channel store");
        let Some(ch) = active.iter().find(|c| c.id == id) else {
            return Err(no_such(id));
        };
        let members = dedupe(members);
        let now = now_iso();
        self.db.tx(|tx| {
            write_members(tx, id, &members, &now)?;
            tx.execute(
                "UPDATE gateway_channels SET updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .sql()?;
            Ok(())
        })?;
        ch.members.replace(members);
        Ok(ch.clone())
    }

    /// 删掉：留下墓碑，成员清空。
    pub fn delete(&self, id: &str) -> Result<StoredChannel> {
        let mut active = self.active.write().expect("channel store");
        let Some(index) = active.iter().position(|c| c.id == id) else {
            return Err(no_such(id));
        };
        let now = now_iso();
        self.db.tx(|tx| {
            tx.execute(
                "DELETE FROM gateway_channel_members WHERE channel_id = ?1",
                [id],
            )
            .sql()?;
            tx.execute(
                "UPDATE gateway_channels SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .sql()?;
            Ok(())
        })?;
        let removed = active.remove(index);
        removed.members.replace(Vec::new());
        Ok(removed)
    }

    /// 一个号被删掉了：从这个平台的每条通道里拿掉它。返回动了几条通道。
    pub fn remove_account(&self, platform: &str, account_id: &str) -> Result<usize> {
        let active = self.active.read().expect("channel store");
        let mut touched = 0;
        for ch in active
            .iter()
            .filter(|c| c.platform == platform && c.members.contains_id(account_id))
        {
            self.db.with(|c| {
                c.execute(
                    "DELETE FROM gateway_channel_members WHERE channel_id = ?1 AND account_id = ?2",
                    params![ch.id, account_id],
                )
            })?;
            let rest: Vec<Member> = ch
                .members
                .list()
                .into_iter()
                .filter(|m| m.id != account_id)
                .collect();
            ch.members.replace(rest);
            touched += 1;
        }
        Ok(touched)
    }
}

fn no_such(id: &str) -> AppError {
    AppError::invalid(format!("没有这条通道：{id}"))
}

fn clean_label(label: &str, id: &str) -> String {
    let t: String = label.trim().chars().take(40).collect();
    if t.is_empty() {
        id.to_string()
    } else {
        t
    }
}

fn dedupe(list: Vec<Member>) -> Vec<Member> {
    let mut out: Vec<Member> = Vec::with_capacity(list.len());
    for m in list {
        let id = m.id.trim().to_string();
        if !id.is_empty() && !out.iter().any(|e| e.id == id) {
            out.push(Member { id, label: m.label });
        }
    }
    out
}

fn write_members(
    tx: &rusqlite::Transaction<'_>,
    channel_id: &str,
    members: &[Member],
    now: &str,
) -> Result<()> {
    tx.execute(
        "DELETE FROM gateway_channel_members WHERE channel_id = ?1",
        [channel_id],
    )
    .sql()?;
    for (i, m) in members.iter().enumerate() {
        tx.execute(
            "INSERT INTO gateway_channel_members (channel_id, account_id, label, position, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![channel_id, m.id, m.label, i as i64, now],
        )
        .sql()?;
    }
    Ok(())
}

fn read_active(db: &Db) -> Result<Vec<StoredChannel>> {
    db.read(|c| {
        let mut stmt = c.prepare(
            "SELECT id, platform, label, multiplier_bps, created_at FROM gateway_channels
             WHERE deleted_at IS NULL ORDER BY position, created_at",
        )?;
        let channels: Vec<(String, String, String, i64, String)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = c.prepare(
            "SELECT channel_id, account_id, label FROM gateway_channel_members
             ORDER BY position, added_at",
        )?;
        let members: Vec<(String, Member)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    Member {
                        id: r.get(1)?,
                        label: r.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(channels
            .into_iter()
            .map(|(id, platform, label, multiplier_bps, created_at)| {
                let list: Vec<Member> = members
                    .iter()
                    .filter(|(cid, _)| *cid == id)
                    .map(|(_, m)| m.clone())
                    .collect();
                StoredChannel {
                    id,
                    platform,
                    label,
                    multiplier_bps: u32::try_from(multiplier_bps.max(0))
                        .unwrap_or(DEFAULT_MULTIPLIER_BPS),
                    created_at,
                    members: Arc::new(ChannelMembers::new(list)),
                }
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, label: &str) -> Member {
        Member {
            id: id.into(),
            label: label.into(),
        }
    }

    #[test]
    fn channels_and_members_round_trip_through_the_db() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let store = ChannelStore::load(db.clone());
        assert!(store.is_empty());
        let a = store
            .create(
                " Claude-Work ",
                "claude",
                " 工作 ",
                vec![m("1", "a@x"), m("1", "dup")],
            )
            .unwrap();
        assert_eq!(a.id, "claude-work");
        assert_eq!(a.label, "工作");
        assert_eq!(a.members.len(), 1);
        store.create("claude", "claude", "", vec![]).unwrap();
        assert!(
            store.create("claude", "claude", "x", vec![]).is_err(),
            "重名不行"
        );

        let again = ChannelStore::load(db.clone());
        let ids: Vec<String> = again.list().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["claude-work", "claude"], "按建的顺序");
        assert_eq!(again.get("claude").unwrap().label, "claude", "空名字用 id");
        assert_eq!(
            again.get("claude-work").unwrap().members.list(),
            vec![m("1", "a@x")]
        );

        let shared = store.get("claude").unwrap().members;
        store
            .set_members("claude", vec![m("2", "b@x"), m("3", "c@x")])
            .unwrap();
        assert_eq!(shared.len(), 2, "内存里那一份跟着变：接力队立刻看得到");
        store.rename("claude", "个人").unwrap();
        assert_eq!(
            ChannelStore::load(db.clone()).get("claude").unwrap().label,
            "个人"
        );

        assert_eq!(store.remove_account("claude", "2").unwrap(), 1);
        assert_eq!(shared.ids(), vec!["3".to_string()]);
        assert_eq!(
            store.remove_account("kiro", "3").unwrap(),
            0,
            "只动这个平台的通道"
        );
    }

    #[test]
    fn deleting_leaves_a_tombstone_that_a_new_channel_can_take_over() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let store = ChannelStore::load(db.clone());
        store
            .create("claude-work", "claude", "工作", vec![m("1", "a@x")])
            .unwrap();
        let gone = store.delete("claude-work").unwrap();
        assert!(gone.members.is_empty());
        assert!(store.get("claude-work").is_none());
        assert_eq!(
            store.retired(),
            vec![RetiredChannel {
                id: "claude-work".into(),
                platform: "claude".into(),
                label: "工作".into(),
            }]
        );
        assert_eq!(store.ids_ever("claude"), vec!["claude-work".to_string()]);
        assert!(store.delete("claude-work").is_err());

        // 同名再建：墓碑没了，成员是新的。
        let back = store
            .create("claude-work", "kiro", "换了平台", vec![])
            .unwrap();
        assert_eq!(back.platform, "kiro");
        assert!(store.retired().is_empty());
        assert!(ChannelStore::load(db)
            .get("claude-work")
            .unwrap()
            .members
            .is_empty());
    }

    #[test]
    fn channel_multiplier_bps_defaults_and_updates_in_memory_and_db() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let store = ChannelStore::load(db.clone());
        let ch = store.create("claude", "claude", "Claude", vec![]).unwrap();
        assert_eq!(ch.multiplier_bps, 10_000);
        assert_eq!(store.multiplier_bps("claude"), 10_000);
        assert_eq!(store.multiplier_bps("nonexistent"), 10_000);

        let updated = store.set_multiplier("claude", 15_000).unwrap();
        assert_eq!(updated.multiplier_bps, 15_000);
        assert_eq!(store.multiplier_bps("claude"), 15_000);

        let reloaded = ChannelStore::load(db);
        assert_eq!(reloaded.multiplier_bps("claude"), 15_000);
    }
}
