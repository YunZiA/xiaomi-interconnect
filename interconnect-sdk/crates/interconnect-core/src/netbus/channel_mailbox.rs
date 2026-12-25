//! 逻辑通道租约的状态与待发请求。全局路由锁决定所有权，邮箱锁串行化关闭、迁移与领取。

use super::{
    session_registry::{ChannelSendError, QueueLimits},
};
use crate::{
    delivery::{ClaimedDelivery, DeliveryFailure, DeliveryReceipt, PendingDelivery},
    domain::channel::{ChannelLeaseKey, ChannelSnapshot, ChannelState, CloseReason},
    util::state_watch::StateWatch,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak, atomic::{AtomicU64, Ordering}},
    time::Duration,
};

pub(super) type Mailbox = Arc<ChannelMailbox>;
static NEXT_LEASE_KEY: AtomicU64 = AtomicU64::new(1);

pub(super) struct ChannelMailbox {
    key: ChannelLeaseKey,
    queue: Mutex<VecDeque<QueuedRpc>>,
    state: StateWatch<ChannelSnapshot>,
}

struct QueuedRpc {
    delivery: PendingDelivery,
    /// 独立业务请求可迁移；对某一通道内交换的应答必须留在原租约。
    allow_handoff: bool,
}

impl Default for ChannelMailbox {
    fn default() -> Self {
        Self {
            key: ChannelLeaseKey(NEXT_LEASE_KEY.fetch_add(1, Ordering::Relaxed)),
            queue: Mutex::default(),
            state: StateWatch::new(ChannelSnapshot::default()),
        }
    }
}

/// RPC 可复用双向邮箱。流式处理器独占读写，入站流仍在等待请求时，反向拉取必须能独立开通。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RouteSlot {
    Send,
    InboundStream,
}

pub(super) type RouteKey = (String, String, RouteSlot);

/// 只用于关联租约事件；不会延长邮箱数据生命周期。
#[derive(Clone)]
pub struct ChannelLeaseId(
    Weak<ChannelMailbox>,
    Weak<Mutex<HashMap<RouteKey, Mailbox>>>,
    ChannelLeaseKey,
);

impl PartialEq for ChannelLeaseId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for ChannelLeaseId {}
impl std::fmt::Debug for ChannelLeaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelLeaseId(..)")
    }
}

impl ChannelLeaseId {
    pub(super) fn new(
        mailbox: &Mailbox,
        routes: &Arc<Mutex<HashMap<RouteKey, Mailbox>>>,
    ) -> Self {
        Self(Arc::downgrade(mailbox), Arc::downgrade(routes), mailbox.key)
    }
    /// 提取请求凭据可持有的不可变身份，不延长租约生命周期。
    pub fn key(&self) -> ChannelLeaseKey { self.2 }
    pub(crate) fn confirmed(&self) {
        if let Some(mailbox) = self.0.upgrade() {
            mailbox.advance(ChannelState::Confirmed);
        }
    }
    pub(crate) fn failed(&self, status: Option<u32>, detail: String) {
        if let (Some(mailbox), Some(routes)) = (self.0.upgrade(), self.1.upgrade()) {
            let mut routes = routes.lock().unwrap_or_else(|e| e.into_inner());
            mailbox.fail(status, detail);
            routes.retain(|_, entry| !Arc::ptr_eq(entry, &mailbox));
        }
    }
}

impl ChannelMailbox {
    pub(super) fn snapshot(&self) -> ChannelSnapshot {
        self.state.snapshot()
    }
    pub(super) fn wait_open(&self, timeout: Duration) -> ChannelSnapshot {
        self.state.wait_until(timeout, |s| {
            s.state == ChannelState::Open || s.state.is_terminal()
        })
    }
    pub(super) fn wait_for_change(&self, revision: u64, timeout: Duration) -> ChannelSnapshot {
        self.state
            .wait_until(timeout, |s| s.revision != revision || s.state.is_terminal())
    }
    pub(super) fn advance(&self, phase: ChannelState) -> bool {
        self.state.update(|s| {
            if s.state.is_terminal() {
                return false;
            }
            let valid = match phase {
                ChannelState::Negotiating => s.state == ChannelState::Opening,
                ChannelState::Confirmed => {
                    matches!(s.state, ChannelState::Opening | ChannelState::Negotiating)
                }
                ChannelState::Open => matches!(
                    s.state,
                    ChannelState::Opening | ChannelState::Negotiating | ChannelState::Confirmed
                ),
                _ => false,
            };
            if !valid {
                return s.state == phase;
            }
            s.state = phase;
            s.was_established |= phase == ChannelState::Open;
            s.revision += 1;
            true
        })
    }
    pub(super) fn can_accept(&self, limits: QueueLimits, size: usize) -> bool {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.retain(|item| item.delivery.is_queued());
        !self.snapshot().state.is_terminal() && Self::fits(&queue, limits, size)
    }
    fn fits(queue: &VecDeque<QueuedRpc>, limits: QueueLimits, size: usize) -> bool {
        let used = queue
            .iter()
            .fold(0usize, |total, item| total.saturating_add(item.delivery.payload().len()));
        queue.len() < limits.messages && size <= limits.bytes.saturating_sub(used)
    }
    pub(super) fn push(
        &self,
        limits: QueueLimits,
        bytes: Vec<u8>,
    ) -> Result<DeliveryReceipt, ChannelSendError> {
        self.push_with_handoff(limits, bytes, true)
    }

    pub(super) fn push_with_handoff(
        &self,
        limits: QueueLimits,
        bytes: Vec<u8>,
        allow_handoff: bool,
    ) -> Result<DeliveryReceipt, ChannelSendError> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.snapshot().state.is_terminal() {
            return Err(ChannelSendError::Closed(bytes));
        }
        queue.retain(|item| item.delivery.is_queued());
        if !Self::fits(&queue, limits, bytes.len()) {
            return Err(ChannelSendError::Backpressure(bytes));
        }
        let pending = PendingDelivery::new(bytes);
        let receipt = pending.receipt();
        queue.push_back(QueuedRpc { delivery: pending, allow_handoff });
        Ok(receipt)
    }
    pub(super) fn claim(&self, lease: ChannelLeaseKey) -> Vec<ClaimedDelivery> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.snapshot().state.is_terminal() {
            return Vec::new();
        }
        queue.drain(..).filter_map(|item| item.delivery.claim_for(Some(lease))).collect()
    }
    pub(super) fn replace_with(&self, next: &Self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.retain(|item| {
            if !item.allow_handoff {
                item.delivery.not_sent(DeliveryFailure::ChannelClosed {
                    reason: Some(CloseReason::Replaced), wire_status: None, detail: None,
                });
                return false;
            }
            item.delivery.is_queued()
        });
        let handed_off = !queue.is_empty();
        next.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(&mut queue);
        self.finish(
            ChannelState::Superseded,
            CloseReason::Replaced,
            None,
            None,
            handed_off,
        );
    }
    pub(super) fn close(&self, reason: CloseReason) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.finish(ChannelState::Closed, reason, None, None, false);
        self.settle_queue(&mut queue);
    }
    pub(super) fn abandoned(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.snapshot().was_established {
            self.finish(
                ChannelState::Closed,
                CloseReason::LocalClosed,
                None,
                None,
                false,
            );
        } else {
            self.finish(
                ChannelState::Failed,
                CloseReason::TransportError,
                None,
                None,
                false,
            );
        }
        self.settle_queue(&mut queue);
    }
    fn fail(&self, status: Option<u32>, detail: String) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.state.update(|s| {
            // 工作者未能调度时守卫可能先析构；只允许补全本租约尚未记录的失败详情。
            if s.state.is_terminal() && !(s.state == ChannelState::Failed && s.detail.is_none()) {
                return;
            }
            s.revision += 1;
            s.state = ChannelState::Failed;
            s.close_reason = Some(CloseReason::TransportError);
            s.wire_status = status;
            s.detail = Some(detail);
        });
        self.settle_queue(&mut queue);
    }
    fn settle_queue(&self, queue: &mut VecDeque<QueuedRpc>) {
        let snapshot = self.snapshot();
        for item in queue.drain(..) {
            item.delivery.not_sent(DeliveryFailure::ChannelClosed {
                reason: snapshot.close_reason,
                wire_status: snapshot.wire_status,
                detail: snapshot.detail.clone(),
            });
        }
    }
    fn finish(
        &self,
        phase: ChannelState,
        reason: CloseReason,
        status: Option<u32>,
        detail: Option<String>,
        handed_off: bool,
    ) {
        self.state.update(|s| {
            if s.state.is_terminal() {
                return;
            }
            s.revision += 1;
            s.state = phase;
            s.close_reason = Some(reason);
            s.wire_status = status;
            s.detail = detail;
            s.was_handed_off = handed_off;
        });
    }
}
