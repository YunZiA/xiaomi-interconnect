//! 与路由和线路编码无关的请求交付所有权，供 RPC 邮箱及 Topic 发布、应答共用。

pub use crate::domain::delivery::{DeliveryFailure, DeliveryId, DeliverySnapshot, DeliveryState};
use crate::domain::channel::ChannelLeaseKey;
use crate::util::state_watch::StateWatch;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

static NEXT_DELIVERY_ID: AtomicU64 = AtomicU64::new(1);

/// 只读交付凭据及排队取消能力。凭据可以在通道关闭后继续查询。
#[derive(Clone)]
pub struct DeliveryReceipt(Arc<StateWatch<TrackedDelivery>>);

#[derive(Clone)]
struct TrackedDelivery {
    snapshot: DeliverySnapshot,
    claimed_lease: Option<ChannelLeaseKey>,
}

impl std::fmt::Debug for DeliveryReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.snapshot().fmt(f)
    }
}

impl DeliveryReceipt {
    fn new() -> Self {
        Self(Arc::new(StateWatch::new(TrackedDelivery {
            snapshot: DeliverySnapshot {
                id: DeliveryId(NEXT_DELIVERY_ID.fetch_add(1, Ordering::Relaxed)),
                state: DeliveryState::Queued,
                failure: None,
            },
            claimed_lease: None,
        })))
    }

    pub fn snapshot(&self) -> DeliverySnapshot {
        self.0.snapshot().snapshot
    }

    /// RPC 实际领取本请求的租约，可能不是最初入队的租约。Topic 没有 RPC 租约。
    /// 与 Claimed 状态原子写入，关闭或替换通道后仍可用于关联业务响应。
    pub fn claimed_lease(&self) -> Option<ChannelLeaseKey> {
        self.0.snapshot().claimed_lease
    }

    /// 超时只返回当前状态，不隐式取消或推断未发送。
    pub fn wait_terminal(&self, timeout: Duration) -> DeliverySnapshot {
        self.0
            .wait_until(timeout, |value| value.snapshot.state.is_terminal()).snapshot
    }

    /// 仅可撤销未领取请求；返回 true 时保证该载荷不会再由工作者提交。
    pub fn cancel_queued(&self) -> bool {
        self.transition(
            DeliveryState::Queued,
            DeliveryState::NotSent,
            Some(DeliveryFailure::Cancelled),
        )
    }

    fn transition(
        &self,
        from: DeliveryState,
        to: DeliveryState,
        failure: Option<DeliveryFailure>,
    ) -> bool {
        self.0.update(|value| {
            if value.snapshot.state != from {
                return false;
            }
            value.snapshot.state = to;
            value.snapshot.failure = failure;
            true
        })
    }
}

pub(crate) struct PendingDelivery<T = Vec<u8>> {
    payload: Option<T>,
    receipt: DeliveryReceipt,
}

impl<T> PendingDelivery<T> {
    pub(crate) fn new(payload: T) -> Self {
        Self {
            payload: Some(payload),
            receipt: DeliveryReceipt::new(),
        }
    }

    pub(crate) fn receipt(&self) -> DeliveryReceipt {
        self.receipt.clone()
    }
    pub(crate) fn payload(&self) -> &T {
        self.payload.as_ref().expect("排队请求持有载荷")
    }
    pub(crate) fn is_queued(&self) -> bool {
        self.receipt.snapshot().state == DeliveryState::Queued
    }

    pub(crate) fn not_sent(&self, failure: DeliveryFailure) {
        self.receipt
            .transition(DeliveryState::Queued, DeliveryState::NotSent, Some(failure));
    }

    pub(crate) fn claim(self) -> Option<ClaimedDelivery<T>> {
        self.claim_for(None)
    }

    pub(crate) fn claim_for(mut self, lease: Option<ChannelLeaseKey>) -> Option<ClaimedDelivery<T>> {
        self.receipt.0.update(|value| {
            if value.snapshot.state != DeliveryState::Queued { return false; }
            value.snapshot.state = DeliveryState::Claimed;
            value.claimed_lease = lease;
            true
        })
            .then(|| ClaimedDelivery {
                payload: self.payload.take(),
                receipt: self.receipt.clone(),
                submitting: false,
            })
    }
}

impl<T> Drop for PendingDelivery<T> {
    fn drop(&mut self) {
        self.not_sent(DeliveryFailure::ChannelClosed {
            reason: None,
            wire_status: None,
            detail: None,
        });
    }
}

/// 通道工作者独占的发送权。离开作用域时自动结算未提交的请求。
pub struct ClaimedDelivery<T = Vec<u8>> {
    payload: Option<T>,
    receipt: DeliveryReceipt,
    submitting: bool,
}

impl<T> ClaimedDelivery<T> {
    pub(crate) fn payload(&self) -> &T {
        self.payload.as_ref().expect("领取请求持有载荷")
    }
    /// 回调必须覆盖完整载荷的提交。错误可能发生在部分数据已提交之后，故保守结算为未知。
    pub fn submit_with<E: std::fmt::Display>(
        mut self,
        submit: impl FnOnce(&T) -> Result<(), E>,
    ) -> Result<(), E> {
        self.submitting = true;
        let result = submit(self.payload());
        self.settle(&result);
        result
    }

    /// 异步传输被取消时由守卫析构结算为未知，不能重新入队。
    pub(crate) async fn submit_async<E: std::fmt::Display, F: std::future::Future<Output = Result<(), E>>>(
        mut self, submit: impl FnOnce(T) -> F,
    ) -> Result<(), E> {
        self.submitting = true;
        let result = submit(self.payload.take().expect("领取请求持有载荷")).await;
        self.settle(&result);
        result
    }

    fn settle<E: std::fmt::Display>(&self, result: &Result<(), E>) {
        match &result {
            Ok(()) => {
                self.receipt
                    .transition(DeliveryState::Claimed, DeliveryState::Submitted, None);
            }
            Err(error) => {
                self.receipt.transition(
                    DeliveryState::Claimed,
                    DeliveryState::OutcomeUnknown,
                    Some(DeliveryFailure::Transport(error.to_string())),
                );
            }
        }
    }

    pub(crate) fn into_untracked(mut self) -> T {
        self.receipt.transition(
            DeliveryState::Claimed,
            DeliveryState::OutcomeUnknown,
            Some(DeliveryFailure::UntrackedConsumer),
        );
        self.payload.take().expect("领取请求持有载荷")
    }
}

impl<T> Drop for ClaimedDelivery<T> {
    fn drop(&mut self) {
        self.receipt.transition(
            DeliveryState::Claimed,
            if self.submitting {
                DeliveryState::OutcomeUnknown
            } else {
                DeliveryState::NotSent
            },
            Some(DeliveryFailure::WorkerAbandoned),
        );
    }
}
