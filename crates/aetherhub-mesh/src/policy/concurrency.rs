//! 出借并发限流与统计。
//!
//! 每条出借通道有自己的并发上限（`HostChannel.max_concurrency`）：超出的外部请求直接被拒，
//! 免得一次把出借方的号打满。只管外部请求；本机自己的请求不经过这里，也不会被它排队或让路。

use crate::types::EgressMetrics;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// L4 出站（`Connect` 帧）没有通道概念，统一记在这个键下。
const L4_KEY: &str = "_l4";

#[derive(Debug, Default)]
struct State {
    /// 通道 → 上限（键小写）。
    limits: HashMap<String, usize>,
    /// 通道 → 正在服务的请求数。
    active: HashMap<String, usize>,
}

#[derive(Debug)]
pub struct ConcurrencyLimiter {
    /// 没有单独规则的通道用的上限。
    default_limit: AtomicUsize,
    state: Arc<Mutex<State>>,
    total_served: AtomicU64,
    rejected: AtomicU64,
}

impl ConcurrencyLimiter {
    pub fn new(default_limit: usize) -> Self {
        Self {
            default_limit: AtomicUsize::new(default_limit.max(1)),
            state: Arc::new(Mutex::new(State::default())),
            total_served: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // 持锁期间没有会 panic 的代码；万一中毒也照用，限流器不该因此把整条出借链路带崩。
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 用最新的配置换掉上限表。正在服务的请求不受影响，新上限从下一个请求起生效。
    pub fn set_limits<I>(&self, default_limit: usize, per_channel: I)
    where
        I: IntoIterator<Item = (String, usize)>,
    {
        self.default_limit
            .store(default_limit.max(1), Ordering::Relaxed);
        let mut st = self.lock();
        st.limits = per_channel
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.max(1)))
            .collect();
    }

    /// 尝试放行一路外部请求。`channel` 是被调用的通道 id；返回的守卫在请求结束时释放名额。
    pub fn try_acquire(&self, channel: &str) -> Result<ActiveGuard, &'static str> {
        self.acquire_key(channel.trim().to_ascii_lowercase())
    }

    /// L4 出站连接的放行（没有通道 id）。
    pub fn try_acquire_l4(&self) -> Result<ActiveGuard, &'static str> {
        self.acquire_key(L4_KEY.to_string())
    }

    fn acquire_key(&self, key: String) -> Result<ActiveGuard, &'static str> {
        let default = self.default_limit.load(Ordering::Relaxed);
        let mut st = self.lock();
        let limit = st.limits.get(&key).copied().unwrap_or(default);
        let current = st.active.get(&key).copied().unwrap_or(0);
        if current >= limit {
            drop(st);
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return Err("该通道的并发已满，请稍后再试");
        }
        st.active.insert(key.clone(), current + 1);
        drop(st);
        self.total_served.fetch_add(1, Ordering::Relaxed);
        Ok(ActiveGuard {
            state: Arc::clone(&self.state),
            key,
        })
    }

    /// 导出实时统计快照。
    pub fn metrics(&self) -> EgressMetrics {
        let active = self.lock().active.values().sum();
        EgressMetrics {
            total_requests_served: self.total_served.load(Ordering::Relaxed),
            active_connections: active,
            rejected_connections: self.rejected.load(Ordering::Relaxed),
        }
    }
}

/// 一路正在服务的外部请求。Drop 时把名额还给对应通道。
pub struct ActiveGuard {
    state: Arc<Mutex<State>>,
    key: String,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = st.active.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.active.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_channel_has_its_own_limit() {
        let l = ConcurrencyLimiter::new(4);
        l.set_limits(4, [("claude".to_string(), 1), ("chatgpt".to_string(), 2)]);

        let claude = l.try_acquire("claude").expect("claude 第 1 路");
        assert!(
            l.try_acquire("Claude").is_err(),
            "claude 上限 1，大小写不敏感"
        );

        // 别的通道不受 claude 占满的影响。
        let _g1 = l.try_acquire("chatgpt").expect("chatgpt 第 1 路");
        let _g2 = l.try_acquire("chatgpt").expect("chatgpt 第 2 路");
        assert!(l.try_acquire("chatgpt").is_err(), "chatgpt 上限 2");

        // 没有单独规则的通道走默认上限。
        let _k: Vec<_> = (0..4)
            .map(|_| l.try_acquire("kiro").expect("kiro"))
            .collect();
        assert!(l.try_acquire("kiro").is_err(), "默认上限 4");

        let m = l.metrics();
        assert_eq!(m.active_connections, 1 + 2 + 4);
        assert_eq!(m.total_requests_served, 7);
        assert_eq!(m.rejected_connections, 3);

        // 释放后名额回来。
        drop(claude);
        assert!(l.try_acquire("claude").is_ok());
    }

    #[test]
    fn a_higher_limit_than_the_default_is_honoured() {
        // 界面里能选 8 路：不能再被一个全局的小上限盖住。
        let l = ConcurrencyLimiter::new(2);
        l.set_limits(2, [("claude".to_string(), 8)]);
        let held: Vec<_> = (0..8)
            .map(|_| l.try_acquire("claude").expect("8 路内"))
            .collect();
        assert_eq!(held.len(), 8);
        assert!(l.try_acquire("claude").is_err());
    }

    #[test]
    fn changing_limits_applies_to_the_next_request_only() {
        let l = ConcurrencyLimiter::new(1);
        let g = l.try_acquire("claude").expect("1 路");
        l.set_limits(1, [("claude".to_string(), 3)]);
        // 正在服务的不被打断，新上限让后面的请求进来。
        let _a = l.try_acquire("claude").expect("放宽后第 2 路");
        let _b = l.try_acquire("claude").expect("放宽后第 3 路");
        assert!(l.try_acquire("claude").is_err());
        drop(g);
    }

    #[test]
    fn l4_connections_are_counted_apart_from_channels() {
        let l = ConcurrencyLimiter::new(1);
        let _c = l.try_acquire("claude").expect("claude");
        assert!(l.try_acquire_l4().is_ok(), "L4 不占通道名额");
    }
}
