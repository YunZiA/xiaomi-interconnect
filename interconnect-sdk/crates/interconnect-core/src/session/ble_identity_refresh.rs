//! BLE 运行代次拥有的设备属性更新进度。各对端的缓存驱逐预算彼此独立。

use std::{collections::HashMap, sync::Mutex, time::Instant};

const CACHE_EVICTION_ATTEMPTS: u8 = 3;

struct PeerRefresh {
    revision: u64,
    remaining: u8,
    last_sync_at: Option<Instant>,
}

#[derive(Default)]
pub struct DeviceInfoRefresh(Mutex<HashMap<String, PeerRefresh>>);

impl DeviceInfoRefresh {
    /// 第一次连接或宿主身份更新后，新的身份代次自有完整预算。
    pub fn observe(&self, peer: &str, revision: u64) -> (bool, Option<Instant>) {
        let mut peers = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let state = peers.entry(peer.into()).or_insert(PeerRefresh {
            revision,
            remaining: CACHE_EVICTION_ATTEMPTS,
            last_sync_at: None,
        });
        if revision > state.revision {
            *state = PeerRefresh { revision, remaining: CACHE_EVICTION_ATTEMPTS, last_sync_at: None };
        }
        if revision != state.revision { return (false, None); }
        (state.remaining > 0, state.last_sync_at)
    }

    /// 只在已认证连接即将发送离线通知时消费一次兼容尝试。
    pub fn claim_eviction(&self, peer: &str, revision: u64) -> bool {
        let mut peers = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let Some(state) = peers.get_mut(peer) else { return false; };
        if state.revision != revision || state.remaining == 0 { return false; }
        state.remaining -= 1;
        true
    }

    pub fn record_sync(&self, peer: &str, revision: u64, at: Instant) {
        let mut peers = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(state) = peers.get_mut(peer).filter(|state| state.revision == revision) {
            state.last_sync_at = Some(at);
        }
    }

    /// 人工刷新清除时间门槛，但不改变当前身份代次及驱逐预算。
    pub fn clear_last_sync(&self, peer: &str) {
        let mut peers = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(state) = peers.get_mut(peer) {
            state.last_sync_at = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_and_runs_do_not_consume_one_anothers_budget() {
        let run = DeviceInfoRefresh::default();
        let other_run = DeviceInfoRefresh::default();
        assert!(run.observe("fixture-a", 1).0);
        assert!(run.observe("fixture-b", 1).0);
        assert!(other_run.observe("fixture-a", 1).0);
        for _ in 0..3 {
            assert!(run.claim_eviction("fixture-a", 1));
        }
        assert!(!run.claim_eviction("fixture-a", 1));
        assert!(run.claim_eviction("fixture-b", 1));
        assert!(other_run.claim_eviction("fixture-a", 1));
    }

    #[test]
    fn stale_attempt_cannot_change_new_revision_progress() {
        let run = DeviceInfoRefresh::default();
        let now = Instant::now();
        run.observe("fixture-peer", 1);
        run.claim_eviction("fixture-peer", 1);
        run.record_sync("fixture-peer", 1, now);
        assert_eq!(run.observe("fixture-peer", 1), (true, Some(now)));
        assert_eq!(run.observe("fixture-peer", 2), (true, None));
        assert!(!run.claim_eviction("fixture-peer", 1));
        assert_eq!(run.observe("fixture-peer", 1), (false, None));
        run.record_sync("fixture-peer", 1, now);
        assert_eq!(run.observe("fixture-peer", 2), (true, None));
        for _ in 0..3 {
            assert!(run.claim_eviction("fixture-peer", 2));
        }
        assert!(!run.observe("fixture-peer", 2).0);
    }
}
