//! 远端响铃操作与本机音频状态完全独立。线路响应不含请求 ID，因此复用同一租约的同方法响应可能无法关联。

use super::packet::{method, ring_state};
use crate::host::lock_policy::LatchMutex;
use crate::host::logging::{Operation, Trace};
use interconnect_core::sdk::{ChannelLeaseId, ChannelLeaseKey, DeliveryReceipt, DeliveryState};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::{Duration, Instant}};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RingToken {
    pub(crate) trace: Trace,
    pub(crate) peer: String,
    pub(crate) id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RemoteRingPhase {
    Connecting, Queued, Sending, AwaitingConfirmation, Ringing, Stopped, Failed, Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RemoteRingSnapshot {
    pub target: String,
    pub operation_id: u64,
    pub start: bool,
    pub phase: RemoteRingPhase,
}

impl RemoteRingSnapshot {
    pub(crate) fn wants_ringing(&self) -> bool {
        self.start && matches!(self.phase, RemoteRingPhase::Connecting | RemoteRingPhase::Queued |
            RemoteRingPhase::Sending | RemoteRingPhase::AwaitingConfirmation | RemoteRingPhase::Ringing)
    }
    fn is_pending(&self) -> bool {
        matches!(self.phase, RemoteRingPhase::Connecting | RemoteRingPhase::Queued |
            RemoteRingPhase::Sending | RemoteRingPhase::AwaitingConfirmation | RemoteRingPhase::Ringing)
    }
}

struct Entry {
    trace: Trace,
    snapshot: RemoteRingSnapshot,
    deadline: Instant,
    receipt: Option<DeliveryReceipt>,
    lease: Option<ChannelLeaseKey>,
    claim_recorded: bool,
    ambiguous: bool,
    history: Vec<(ChannelLeaseKey, bool)>,
}

#[derive(Default)]
pub(super) struct RemoteRingBook {
    entries: HashMap<String, Entry>,
    sequence: u64,
}

impl RemoteRingBook {
    pub(super) fn begin(&mut self, target: &str, peer: &str, start: bool, now: Instant) -> RingToken {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        let target = crate::continuity::netbus::peer::canonical_peer_key(target);
        self.sequence = self.sequence.wrapping_add(1).max(1);
        let token = RingToken { trace: Trace::background(Operation::Ring), peer: peer.clone(), id: self.sequence };
        let old_key = self.entries.iter().find(|(_, entry)| entry.snapshot.target == target)
            .map(|(key, _)| key.clone()).unwrap_or_else(|| peer.clone());
        let history = self.entries.remove(&old_key).map(|mut old| {
            if let Some(receipt) = &old.receipt { receipt.cancel_queued(); }
            Self::refresh_claim(&mut old);
            old.history
        }).unwrap_or_default();
        self.entries.insert(peer, Entry {
            trace: token.trace,
            snapshot: RemoteRingSnapshot { target, operation_id: token.id, start, phase: RemoteRingPhase::Connecting },
            deadline: now + Duration::from_secs(45),
            receipt: None, lease: None, claim_recorded: false, ambiguous: false, history,
        });
        token
    }

    fn entry(&mut self, token: &RingToken) -> Option<&mut Entry> {
        self.entries.get_mut(&token.peer).filter(|entry| entry.snapshot.operation_id == token.id)
    }

    pub(super) fn is_current(&self, token: &RingToken) -> bool {
        self.entries.get(&token.peer).is_some_and(|entry| entry.snapshot.operation_id == token.id && entry.snapshot.is_pending())
    }

    pub(super) fn bind(&mut self, token: &RingToken, lease: ChannelLeaseId, receipt: DeliveryReceipt) -> bool {
        let Some(entry) = self.entry(token).filter(|entry| entry.snapshot.is_pending()) else {
            receipt.cancel_queued();
            return false;
        };
        entry.lease = Some(lease.key());
        entry.receipt = Some(receipt);
        entry.claim_recorded = false;
        entry.snapshot.phase = RemoteRingPhase::Queued;
        Self::refresh_claim(entry);
        true
    }

    fn refresh_claim(entry: &mut Entry) {
        if entry.claim_recorded { return; }
        let Some(lease) = entry.receipt.as_ref().and_then(DeliveryReceipt::claimed_lease) else { return; };
        // 邮箱迁移保留请求身份；以实际领取者关联响应，而不是最初入队的租约。
        entry.history.retain(|(old, _)| *old == lease);
        entry.ambiguous = entry.history.iter().any(|(_, start)| *start == entry.snapshot.start);
        if !entry.ambiguous { entry.history.push((lease, entry.snapshot.start)); }
        entry.lease = Some(lease);
        entry.claim_recorded = true;
    }

    pub(super) fn set_phase(&mut self, token: &RingToken, phase: RemoteRingPhase) -> bool {
        let Some(entry) = self.entry(token).filter(|entry| entry.snapshot.is_pending()) else { return false; };
        // 传输回调不能覆盖已经由手机确认的状态。
        if entry.snapshot.phase == RemoteRingPhase::Ringing { return false; }
        entry.snapshot.phase = phase;
        true
    }

    pub(super) fn response(&mut self, token: &RingToken, lease: Option<&ChannelLeaseId>, method_code: u8, status: i32, now: Instant) -> bool {
        let Some(entry) = self.entry(token) else { return false; };
        Self::refresh_claim(entry);
        if entry.lease != lease.map(ChannelLeaseId::key) || entry.ambiguous
            || !matches!(entry.snapshot.phase, RemoteRingPhase::Sending | RemoteRingPhase::AwaitingConfirmation | RemoteRingPhase::Ringing | RemoteRingPhase::Queued | RemoteRingPhase::Unknown)
            || (entry.snapshot.phase == RemoteRingPhase::Queued && entry.receipt.as_ref().is_none_or(|receipt|
                !matches!(receipt.snapshot().state, DeliveryState::Claimed | DeliveryState::Submitted)))
            || (entry.snapshot.phase == RemoteRingPhase::Unknown && entry.receipt.as_ref().is_some_and(|receipt|
                !matches!(receipt.snapshot().state, DeliveryState::Submitted | DeliveryState::OutcomeUnknown)))
        { return false; }
        let expected = if entry.snapshot.start { method::START_RING } else { method::STOP_RING };
        if method_code != expected { return false; }
        let phase = match status {
            ring_state::RINGING if entry.snapshot.start => RemoteRingPhase::Ringing,
            ring_state::IDLE | ring_state::RING_INTERRUPT | ring_state::RING_TIMEOUT |
            ring_state::STOP_RING_BY_USER | ring_state::LOSS_AUDIO_FOCUS | ring_state::STOP_SERVICE_STATUS => RemoteRingPhase::Stopped,
            ring_state::ERROR | ring_state::NOT_SUPPORT => RemoteRingPhase::Failed,
            _ => return false,
        };
        if entry.snapshot.phase == phase { return false; }
        entry.snapshot.phase = phase;
        if phase == RemoteRingPhase::Ringing { entry.deadline = now + Duration::from_secs(31); }
        true
    }

    pub(super) fn token_for_peer(&self, peer: &str) -> Option<RingToken> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        let entry = self.entries.get(&peer)?;
        Some(RingToken { trace: entry.trace, peer, id: entry.snapshot.operation_id })
    }

    /// 唯一回退条件是同一请求确认未发送，不依赖通道事件。
    pub(super) fn reconcile(&mut self, now: Instant) -> (Vec<(RingToken, String, bool)>, bool) {
        let mut fallback = Vec::new();
        let mut changed = false;
        for (peer, entry) in &mut self.entries {
            Self::refresh_claim(entry);
            if entry.snapshot.phase == RemoteRingPhase::Queued {
                if let Some(receipt) = entry.receipt.as_ref() {
                    match receipt.snapshot().state {
                        DeliveryState::Queued | DeliveryState::Claimed => {}
                        DeliveryState::Submitted => { entry.snapshot.phase = RemoteRingPhase::AwaitingConfirmation; changed = true; }
                        DeliveryState::OutcomeUnknown => { entry.snapshot.phase = RemoteRingPhase::Unknown; changed = true; }
                        DeliveryState::NotSent => {
                            entry.snapshot.phase = RemoteRingPhase::Connecting;
                            entry.receipt = None;
                            entry.lease = None;
                            entry.claim_recorded = false;
                            entry.ambiguous = false;
                            fallback.push((RingToken { trace: entry.trace, peer: peer.clone(), id: entry.snapshot.operation_id }, entry.snapshot.target.clone(), entry.snapshot.start));
                            changed = true;
                        }
                    }
                }
            }
            if entry.snapshot.is_pending() && now >= entry.deadline {
                if let Some(receipt) = &entry.receipt { receipt.cancel_queued(); }
                entry.snapshot.phase = RemoteRingPhase::Unknown;
                changed = true;
            }
        }
        fallback.retain(|(token, _, _)| self.is_current(token));
        (fallback, changed)
    }

    pub(super) fn has_active_work(&self) -> bool {
        self.entries.values().any(|entry| entry.snapshot.is_pending())
    }

    pub(super) fn snapshots(&self) -> Vec<RemoteRingSnapshot> {
        let mut snapshots: Vec<_> = self.entries.values().map(|entry| entry.snapshot.clone()).collect();
        snapshots.sort_by(|a, b| a.target.cmp(&b.target));
        snapshots
    }

    pub(super) fn clear(&mut self) {
        for entry in self.entries.values() { if let Some(receipt) = &entry.receipt { receipt.cancel_queued(); } }
        self.entries.clear();
    }
}

/// 一条专用 BLE 会话只承载本次开始操作和显式交给它的停止操作。
/// 快速重启时旧会话失去操作权，不能自行发送 StopRing。
pub(crate) struct BleRingAttempt {
    service: Arc<super::service::RingFindShareChannelImpl>,
    initial: RingToken,
    stop: LatchMutex<Option<RingToken>>,
    pub(crate) notify: tokio::sync::Notify,
    attempted: AtomicBool,
    start: bool,
}

impl BleRingAttempt {
    pub(crate) fn new(service: Arc<super::service::RingFindShareChannelImpl>, token: RingToken, start: bool) -> Self {
        Self { service, initial: token, stop: LatchMutex::new(None), notify: tokio::sync::Notify::new(),
            attempted: AtomicBool::new(false), start }
    }
    pub(crate) fn request_stop(&self, token: RingToken) -> bool {
        if !self.start || !self.attempted.load(Ordering::Acquire) || !self.service.remote_is_current(&token) { return false; }
        self.stop.with(|slot| *slot = Some(token));
        self.notify.notify_one();
        true
    }
    fn token(&self, followup: bool) -> Option<RingToken> {
        if followup { self.stop.with(|slot| slot.clone()) } else { Some(self.initial.clone()) }
    }
    pub(crate) fn active(&self) -> bool {
        let token = self.stop.with(|slot| slot.clone()).unwrap_or_else(|| self.initial.clone());
        self.service.remote_is_current(&token)
    }
    pub(crate) fn may_connect(&self) -> bool {
        !self.attempted.load(Ordering::Acquire) && self.service.remote_is_current(&self.initial)
    }
    pub(crate) fn has_stop_request(&self) -> bool {
        let token = self.stop.with(|slot| slot.clone());
        token.as_ref().is_some_and(|token| self.service.remote_is_current(token))
    }
    pub(crate) fn begin_send(&self, followup: bool) -> bool {
        let Some(token) = self.token(followup) else { return false; };
        if !self.service.remote_phase(&token, RemoteRingPhase::Sending) { return false; }
        self.attempted.store(true, Ordering::Release);
        true
    }
    pub(crate) fn submitted(&self, followup: bool) {
        if let Some(token) = self.token(followup) { self.service.remote_phase(&token, RemoteRingPhase::AwaitingConfirmation); }
    }
    pub(crate) fn response(&self, method_code: u8, status: i32) {
        let followup = self.start && method_code == method::STOP_RING;
        if let Some(token) = self.token(followup) { self.service.remote_response(&token, None, method_code, status); }
    }
    pub(crate) fn finish(&self, error: Option<String>) {
        let token = self.stop.with(|slot| slot.clone()).unwrap_or_else(|| self.initial.clone());
        if self.service.remote_is_current(&token) {
            // 正常退出也不能替手机确认，未获得终态时保留未知。
            let phase = if self.attempted.load(Ordering::Acquire) { RemoteRingPhase::Unknown } else { RemoteRingPhase::Failed };
            self.service.remote_failure(&token, phase, error.unwrap_or_else(|| "蓝牙响铃会话结束，远端结果未确认".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::protocol::session_registry::PluginRoutes;

    #[test]
    fn only_unsent_requests_fall_back_and_peer_confirmations_are_isolated() {
        let mut book = RemoteRingBook::default();
        let routes = PluginRoutes::default();
        let a = routes.register("ABCDEF01", "fixture-ring");
        let b = routes.register("ABCDEF02", "fixture-ring");
        let now = Instant::now();
        let first = book.begin("ABCDEF01", "ABCDEF01", true, now);
        let second = book.begin("ABCDEF02", "ABCDEF02", true, now);
        let sender_a = a.sender();
        let sender_b = b.sender();
        let receipt_a = sender_a.send_tracked(vec![1]).unwrap();
        let receipt_b = sender_b.send_tracked(vec![1]).unwrap();
        book.bind(&first, sender_a.lease_id(), receipt_a.clone());
        book.bind(&second, sender_b.lease_id(), receipt_b.clone());
        receipt_a.cancel_queued();
        b.claim_pending().pop().unwrap().submit_with(|_| Ok::<_, std::io::Error>(())).unwrap();
        let (fallback, _) = book.reconcile(now);
        assert_eq!(fallback, vec![(first.clone(), "ABCDEF01".into(), true)]);
        assert!(!book.response(&second, Some(&sender_a.lease_id()), method::START_RING, ring_state::RINGING, now));
        assert!(book.response(&second, Some(&sender_b.lease_id()), method::START_RING, ring_state::RINGING, now));
        assert!(!book.set_phase(&second, RemoteRingPhase::AwaitingConfirmation));
        assert_eq!(book.snapshots()[1].phase, RemoteRingPhase::Ringing);
    }

    #[test]
    fn superseded_operations_and_ambiguous_wire_responses_cannot_confirm_new_requests() {
        let mut book = RemoteRingBook::default();
        let routes = PluginRoutes::default();
        let route = routes.register("ABCDEF01", "fixture-ring");
        let sender = route.sender();
        let now = Instant::now();
        let first = book.begin("ABCDEF01", "ABCDEF01", true, now);
        book.bind(&first, sender.lease_id(), sender.send_tracked(vec![1]).unwrap());
        route.claim_pending().pop().unwrap().submit_with(|_| Ok::<_, std::io::Error>(())).unwrap();
        let stop = book.begin("ABCDEF01", "ABCDEF01", false, now);
        book.set_phase(&stop, RemoteRingPhase::Sending);
        let next = book.begin("ABCDEF01", "ABCDEF01", true, now);
        book.bind(&next, sender.lease_id(), sender.send_tracked(vec![1]).unwrap());
        route.claim_pending().pop().unwrap().submit_with(|_| Ok::<_, std::io::Error>(())).unwrap();
        book.reconcile(now);
        assert!(!book.response(&first, Some(&sender.lease_id()), method::START_RING, ring_state::RINGING, now));
        assert!(!book.response(&stop, None, method::STOP_RING, ring_state::IDLE, now));
        assert!(!book.response(&next, Some(&sender.lease_id()), method::START_RING, ring_state::RINGING, now));
        book.clear();
        assert!(!book.is_current(&next));
    }

    #[test]
    fn migrated_delivery_correlates_the_replacement_worker_without_channel_events() {
        let mut book = RemoteRingBook::default();
        let routes = PluginRoutes::default();
        let first = routes.register("ABCDEF01", "fixture-ring");
        let sender = first.sender();
        let now = Instant::now();
        let token = book.begin("ABCDEF01", "ABCDEF01", true, now);
        book.bind(&token, sender.lease_id(), sender.send_tracked(vec![1]).unwrap());
        let next = routes.register("ABCDEF01", "fixture-ring");
        next.claim_pending().pop().unwrap().submit_with(|_| Ok::<_, std::io::Error>(())).unwrap();
        assert!(!book.response(&token, Some(&sender.lease_id()), method::START_RING, ring_state::RINGING, now));
        assert!(book.response(&token, Some(&next.sender().lease_id()), method::START_RING, ring_state::RINGING, now));
    }

    #[test]
    fn unknown_delivery_allows_correlated_late_confirmation_without_resend() {
        let mut book = RemoteRingBook::default();
        let routes = PluginRoutes::default();
        let route = routes.register("ABCDEF01", "fixture-ring");
        let sender = route.sender();
        let now = Instant::now();
        let token = book.begin("ABCDEF01", "ABCDEF01", true, now);
        book.bind(&token, sender.lease_id(), sender.send_tracked(vec![1]).unwrap());
        assert!(route.claim_pending().pop().unwrap().submit_with(|_| Err(std::io::Error::other("模拟断连"))).is_err());
        assert!(book.reconcile(now).0.is_empty());
        assert_eq!(book.snapshots()[0].phase, RemoteRingPhase::Unknown);
        assert!(book.response(&token, Some(&sender.lease_id()), method::START_RING, ring_state::RINGING, now));
        assert_eq!(book.snapshots()[0].phase, RemoteRingPhase::Ringing);
    }
}
