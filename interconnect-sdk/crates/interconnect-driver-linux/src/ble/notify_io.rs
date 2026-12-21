//! AcquireNotify 的连接级队列、协商容量及 fd 生命周期。不回退至广播通知。

use super::backend::{EventStream, NotificationWriter};
use super::connection_watch::ConnectionTracker;
use interconnect_core::driver_api::{
    GattConnectionId, GattNotification, GattNotificationTarget, GattPeripheralHandler,
    GattPeripheralLifetime, GattRequestError, GattResult, GattUuid,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use tokio_stream::StreamExt;

type CharacteristicKey = (GattUuid, GattUuid);
pub(super) type IoNotifications = HashMap<CharacteristicKey, Arc<SubscriptionSlot>>;

struct Subscription {
    queue: mpsc::Sender<GattNotification>,
    // 替换相同连接的订阅时关闭旧取消通道，仅新 fd 可以消费后续消息。
    _cancel: watch::Sender<()>,
    token: Arc<()>,
}

#[derive(Default)]
pub(super) struct SubscriptionSlot(Mutex<HashMap<GattConnectionId, Subscription>>);

struct SubscriptionLease {
    slot: Arc<SubscriptionSlot>,
    connection: GattConnectionId,
    token: Arc<()>,
}

impl Drop for SubscriptionLease {
    fn drop(&mut self) {
        let mut subscriptions = self.slot.0.lock().unwrap();
        if subscriptions
            .get(&self.connection)
            .is_some_and(|sub| Arc::ptr_eq(&sub.token, &self.token))
        {
            subscriptions.remove(&self.connection);
        }
    }
}

impl SubscriptionSlot {
    fn subscribe(
        self: &Arc<Self>,
        connection: GattConnectionId,
        capacity: usize,
    ) -> (
        SubscriptionLease,
        mpsc::Receiver<GattNotification>,
        watch::Receiver<()>,
    ) {
        let (queue, rx) = mpsc::channel(capacity.max(1));
        let (cancel, cancelled) = watch::channel(());
        let token = Arc::new(());
        self.0.lock().unwrap().insert(
            connection.clone(),
            Subscription {
                queue,
                _cancel: cancel,
                token: token.clone(),
            },
        );
        (
            SubscriptionLease {
                slot: self.clone(),
                connection,
                token,
            },
            rx,
            cancelled,
        )
    }

    fn senders(&self, target: &GattNotificationTarget) -> Vec<mpsc::Sender<GattNotification>> {
        let subscriptions = self.0.lock().unwrap();
        match target {
            GattNotificationTarget::Connection(id) => subscriptions
                .get(id)
                .into_iter()
                .map(|sub| sub.queue.clone())
                .collect(),
            GattNotificationTarget::AllSubscribers => subscriptions
                .values()
                .map(|sub| sub.queue.clone())
                .collect(),
        }
    }
}

/// 一批候选特征可能仅有其中一个已订阅；定向批次至少须有对应连接的一个有效订阅。
/// 先保留全部队列容量，背压时不投递部分批次。
pub(super) fn queue_notifications(
    slots: &IoNotifications,
    notifications: Vec<GattNotification>,
) -> GattResult<()> {
    let mut permits = Vec::new();
    let mut directed = HashMap::<GattConnectionId, bool>::new();
    for notification in notifications {
        let slot = slots
            .get(&(notification.service_uuid, notification.characteristic_uuid))
            .ok_or(GattRequestError::NotSupported)?;
        let target = match &notification.target {
            GattNotificationTarget::Connection(id) => {
                Some(directed.entry(id.clone()).or_insert(false))
            }
            GattNotificationTarget::AllSubscribers => None,
        };
        let mut accepted = false;
        for sender in slot.senders(&notification.target) {
            match sender.try_reserve_owned() {
                Ok(permit) => {
                    permits.push((permit, notification.clone()));
                    accepted = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(_)) => return Err(GattRequestError::Failed),
            }
        }
        if let Some(target) = target {
            *target |= accepted;
        }
    }
    if directed.values().any(|accepted| !accepted) {
        return Err(GattRequestError::Disconnected);
    }
    for (permit, notification) in permits {
        permit.send(notification);
    }
    Ok(())
}

/// 接收 BlueZ 按订阅生成的 writer。兼容形状的 Io 特征仅维持 fd，不发送业务消息。
pub(super) async fn control_loop(
    mut control: EventStream<'static, Box<dyn NotificationWriter>>,
    slot: Option<Arc<SubscriptionSlot>>,
    capacity: usize,
    lifetime: GattPeripheralLifetime,
    tracker: ConnectionTracker,
    handler: Arc<dyn GattPeripheralHandler>,
) {
    let mut workers = JoinSet::new();
    // 兼容形状特征也按连接管理 fd，避免重复订阅积累旧任务；该槽不加入公开发送表。
    let slot = slot.unwrap_or_default();
    loop {
        tokio::select! {
            biased;
            _ = lifetime.stopped() => break,
            _ = workers.join_next(), if !workers.is_empty() => {},
            event = control.next() => match event {
                Some(writer) => {
                    let Ok(connection) = tracker.observe(writer.device_address(), handler.clone()) else { continue; };
                    let lifetime = lifetime.clone();
                    // writer.mtu() 已扣除 BlueZ 兼容余量，不能再次扣除 ATT 头部。
                    if writer.mtu() == 0 { continue; }
                    let (lease, rx, cancelled) = slot.subscribe(connection.id.clone(), capacity);
                    workers.spawn(writer_loop(writer, lease, rx, cancelled, lifetime));
                }
                None => break,
            }
        }
    }
    workers.shutdown().await;
}

async fn writer_loop(
    writer: Box<dyn NotificationWriter>,
    lease: SubscriptionLease,
    mut rx: mpsc::Receiver<GattNotification>,
    mut cancelled: watch::Receiver<()>,
    lifetime: GattPeripheralLifetime,
) {
    let id = lease.connection.clone();
    let capacity = writer.mtu();
    let send = async {
        let mut sequence = 0u16;
        while let Some(batch) = rx.recv().await {
            if batch.reset_sequence {
                sequence = 0;
            }
            let frames = (batch.frames)(capacity, sequence);
            sequence = sequence.wrapping_add(1);
            let multi = frames.len() > 1;
            for frame in frames {
                if writer.send(&frame).await.is_err() {
                    return;
                }
                if multi && !batch.inter_fragment_delay.is_zero() {
                    tokio::time::sleep(batch.inter_fragment_delay).await;
                }
            }
            if !batch.after_batch_delay.is_zero() {
                tokio::time::sleep(batch.after_batch_delay).await;
            }
        }
    };
    tokio::select! {
        biased;
        _ = lifetime.stopped() => {},
        _ = lifetime.connection_stopped(&id) => {},
        _ = cancelled.changed() => {},
        _ = writer.closed() => {},
        _ = send => {},
    }
    drop(lease);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn request(id: &GattConnectionId) -> GattNotification {
        GattNotification {
            service_uuid: 1,
            characteristic_uuid: 2,
            target: GattNotificationTarget::Connection(id.clone()),
            reset_sequence: false,
            frames: Arc::new(|_, _| vec![vec![1]]),
            inter_fragment_delay: Duration::ZERO,
            after_batch_delay: Duration::ZERO,
        }
    }

    #[test]
    fn independent_subscriptions_and_replacement_do_not_share_messages() {
        let slot = Arc::new(SubscriptionSlot::default());
        let slots = HashMap::from([((1, 2), slot.clone())]);
        let a = GattConnectionId("fixture-a".into());
        let b = GattConnectionId("fixture-b".into());
        let (old_a, mut old_rx, cancelled) = slot.subscribe(a.clone(), 1);
        let (_b, mut rx_b, _) = slot.subscribe(b.clone(), 1);
        queue_notifications(&slots, vec![request(&a)]).unwrap();
        assert!(rx_b.try_recv().is_err());
        assert!(old_rx.try_recv().is_ok());
        let (_new_a, mut new_rx, _) = slot.subscribe(a.clone(), 1);
        assert!(cancelled.has_changed().is_err());
        drop(old_a);
        queue_notifications(&slots, vec![request(&a)]).unwrap();
        assert!(new_rx.try_recv().is_ok());
        assert!(old_rx.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());
        queue_notifications(&slots, vec![request(&b)]).unwrap();
        assert_eq!(
            queue_notifications(&slots, vec![request(&a), request(&b)]),
            Err(GattRequestError::Failed)
        );
        assert!(new_rx.try_recv().is_err());
        assert!(rx_b.try_recv().is_ok());
        assert_eq!(
            queue_notifications(
                &slots,
                vec![request(&GattConnectionId("fixture-missing".into()))]
            ),
            Err(GattRequestError::Disconnected)
        );
    }
}
