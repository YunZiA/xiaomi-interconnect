//! 通用 P2P 交接资源表。键由已准入会话指定，待交接与回退资源归属运行代次。

use crate::driver_api::StopToken;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::Mutex,
    time::{Duration, Instant},
};

struct Entry<T> {
    inserted: Instant,
    value: T,
}

struct State<K, P, F> {
    pending: HashMap<K, Entry<P>>,
    failed: HashMap<K, Entry<F>>,
}

pub struct P2pHandoffStore<K, P, F> {
    state: Mutex<State<K, P, F>>,
    stop: StopToken,
}

impl<K: Eq + Hash, P, F> P2pHandoffStore<K, P, F> {
    pub fn new(stop: StopToken) -> Self {
        Self {
            state: Mutex::new(State {
                pending: HashMap::new(),
                failed: HashMap::new(),
            }),
            stop,
        }
    }

    pub fn register_pending(&self, key: K, value: P) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.is_stopped() {
            return false;
        }
        state
            .pending
            .retain(|_, entry| entry.inserted.elapsed() < Duration::from_secs(120));
        state.pending.insert(
            key,
            Entry {
                inserted: Instant::now(),
                value,
            },
        );
        true
    }

    pub fn take_pending(&self, key: &K) -> Option<P> {
        let mut state = self.state.lock().ok()?;
        if self.stop.is_stopped() {
            return None;
        }
        state
            .pending
            .retain(|_, entry| entry.inserted.elapsed() < Duration::from_secs(120));
        state.pending.remove(key).map(|entry| entry.value)
    }

    pub fn remember_failed(&self, key: K, value: F) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.is_stopped() {
            return false;
        }
        state
            .failed
            .retain(|_, entry| entry.inserted.elapsed() < Duration::from_secs(30));
        state.failed.insert(
            key,
            Entry {
                inserted: Instant::now(),
                value,
            },
        );
        true
    }

    pub fn take_failed(&self, key: &K) -> Option<F> {
        let mut state = self.state.lock().ok()?;
        if self.stop.is_stopped() {
            return None;
        }
        state
            .failed
            .retain(|_, entry| entry.inserted.elapsed() < Duration::from_secs(30));
        state.failed.remove(key).map(|entry| entry.value)
    }

    /// 停止代次时主动释放尚未交付的监听器等资源。
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending.clear();
        state.failed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_peers_and_generations_never_share_the_same_logic_id() {
        let stop = StopToken::default();
        let first = P2pHandoffStore::<_, &str, &str>::new(stop.clone());
        let second = P2pHandoffStore::<_, &str, &str>::new(Default::default());
        assert!(first.register_pending(("peer-a", 7), "a"));
        assert!(first.register_pending(("peer-b", 7), "b"));
        assert_eq!(first.take_pending(&("peer-a", 7)), Some("a"));
        assert_eq!(second.take_pending(&("peer-b", 7)), None);
        assert_eq!(first.take_pending(&("peer-b", 7)), Some("b"));
        stop.request_stop();
        assert!(!first.remember_failed(("peer-a", 7), "old"));
        assert!(second.remember_failed(("peer-a", 7), "new"));
        assert_eq!(second.take_failed(&("peer-a", 7)), Some("new"));
    }
}
