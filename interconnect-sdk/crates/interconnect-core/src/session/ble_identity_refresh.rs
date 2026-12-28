//! BLE 运行代次拥有的设备属性同步时间。各对端的时间门槛彼此独立。

use crate::util::lock_policy::CacheMutex;
use std::{collections::HashMap, time::Instant};

struct PeerRefresh {
    revision: u64,
    last_sync_at: Option<Instant>,
}

pub struct DeviceInfoRefresh(CacheMutex<HashMap<String, PeerRefresh>>);

impl Default for DeviceInfoRefresh {
    fn default() -> Self {
        Self(CacheMutex::new_default("BLE 设备属性刷新时间缓存"))
    }
}

impl DeviceInfoRefresh {
    /// 返回当前身份代次的最近同步时间。新身份代次从未同步时返回 None。
    pub fn observe(&self, peer: &str, revision: u64) -> Option<Instant> {
        let mut peers = self.0.lock();
        let state = peers.entry(peer.into()).or_insert(PeerRefresh {
            revision,
            last_sync_at: None,
        });
        if revision > state.revision {
            *state = PeerRefresh { revision, last_sync_at: None };
        }
        if revision != state.revision { return None; }
        state.last_sync_at
    }

    pub fn record_sync(&self, peer: &str, revision: u64, at: Instant) {
        let mut peers = self.0.lock();
        if let Some(state) = peers.get_mut(peer).filter(|state| state.revision == revision) {
            state.last_sync_at = Some(at);
        }
    }

    /// 人工刷新清除时间门槛，但不改变当前身份代次。
    pub fn clear_last_sync(&self, peer: &str) {
        let mut peers = self.0.lock();
        if let Some(state) = peers.get_mut(peer) {
            state.last_sync_at = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_and_revisions_keep_independent_sync_times() {
        let run = DeviceInfoRefresh::default();
        let other_run = DeviceInfoRefresh::default();
        assert_eq!(run.observe("fixture-a", 1), None);
        assert_eq!(run.observe("fixture-b", 1), None);
        assert_eq!(other_run.observe("fixture-a", 1), None);
        let now = Instant::now();
        run.record_sync("fixture-a", 1, now);
        assert_eq!(run.observe("fixture-a", 1), Some(now));
        assert_eq!(run.observe("fixture-b", 1), None);
        assert_eq!(other_run.observe("fixture-a", 1), None);
    }

    #[test]
    fn stale_attempt_cannot_change_new_revision_progress() {
        let run = DeviceInfoRefresh::default();
        let now = Instant::now();
        run.observe("fixture-peer", 1);
        run.record_sync("fixture-peer", 1, now);
        assert_eq!(run.observe("fixture-peer", 1), Some(now));
        assert_eq!(run.observe("fixture-peer", 2), None);
        assert_eq!(run.observe("fixture-peer", 1), None);
        run.record_sync("fixture-peer", 1, now);
        assert_eq!(run.observe("fixture-peer", 2), None);
    }
}
