//! BlueZ 原始 GATT 外设映射。

use super::backend::{
    LocalCharacteristic, LocalNotify, LocalService, LocalWrite, NotificationSink, PlatformAdapter,
    ReadHandler, Registration, release_registration,
};
use super::connection_watch::ConnectionTracker;
use super::{
    LinuxNotificationMode,
    notify_io::{self, IoNotifications, SubscriptionSlot},
};
use anyhow::{Context, Result};
use interconnect_core::driver_api::{
    BleEndpointScope, BoxFuture, GattCharacteristicDefinition, GattConnectionId, GattNotification,
    GattNotificationTarget, GattNotifyMode, GattPeripheralLifetime, GattPeripheralNotifier,
    GattReadContext, GattReadMode, GattRequestError, GattResult, GattServiceConfig,
    GattServiceDefinition, GattUuid, GattWriteContext,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use uuid::Uuid;

type NotificationSlot = Arc<Mutex<Option<mpsc::Sender<GattNotification>>>>;

/// 基于 BlueZ GATT Application 的外设（服务端）会话。
pub struct GattServer {
    handle: Option<Box<dyn Registration>>,
    lifetime: GattPeripheralLifetime,
    notifications: HashMap<(GattUuid, GattUuid), NotificationSlot>,
    io_notifications: IoNotifications,
    notification_mode: LinuxNotificationMode,
    tracker: ConnectionTracker,
}

impl GattServer {
    /// 将同一通用定义映射到 BlueZ 的 ATT 服务和特征。
    pub async fn start(
        adapter: Arc<dyn PlatformAdapter>,
        endpoints: BleEndpointScope,
        config: GattServiceConfig,
        notification_mode: LinuxNotificationMode,
    ) -> Result<Self> {
        config.validate()?;
        let lifetime = GattPeripheralLifetime::default();
        let mut server = Self {
            handle: None,
            tracker: ConnectionTracker::new(adapter.clone(), endpoints, lifetime.clone()),
            lifetime,
            notifications: HashMap::new(),
            io_notifications: HashMap::new(),
            notification_mode,
        };
        let services = config
            .services
            .iter()
            .map(|definition| LocalService {
                uuid: Uuid::from_u128(definition.uuid),
                primary: definition.primary,
                characteristics: definition
                    .characteristics
                    .iter()
                    .map(|characteristic| server.characteristic(definition, characteristic))
                    .collect(),
            })
            .collect();

        if notification_mode == LinuxNotificationMode::VerifiedAcquireNotify {
            let slots = server.io_notifications.clone();
            server
                .lifetime
                .install_notification_sink(Arc::new(move |notifications| {
                    notify_io::queue_notifications(&slots, notifications)
                }))?;
        }

        server.handle = Some(
            adapter
                .register_application(services)
                .await
                .context("Failed to register GATT application with BlueZ")?,
        );
        Ok(server)
    }

    fn characteristic(
        &mut self,
        definition: &GattServiceDefinition,
        ch: &GattCharacteristicDefinition,
    ) -> LocalCharacteristic {
        let service_uuid = definition.uuid;
        let characteristic_uuid = ch.uuid;
        let read = (ch.read != GattReadMode::None).then(|| {
            Box::new({
                let handler = definition.handler.clone();
                let lifetime = self.lifetime.clone();
                let tracker = self.tracker.clone();
                move |address, offset| -> BoxFuture<'static, GattResult<Vec<u8>>> {
                    let handler = handler.clone();
                    let lifetime = lifetime.clone();
                    let tracker = tracker.clone();
                    Box::pin(async move {
                        let connection = tracker.observe(address, handler.clone())?;
                        let ctx = GattReadContext {
                            connection: Some(connection),
                            service_uuid,
                            characteristic_uuid,
                            offset,
                        };
                        lifetime.read(handler.as_ref(), &ctx)
                    })
                }
            }) as ReadHandler
        });
        let write = (ch.write || ch.write_without_response).then(|| LocalWrite {
            with_response: ch.write,
            without_response: ch.write_without_response,
            handler: Box::new({
                let handler = definition.handler.clone();
                let lifetime = self.lifetime.clone();
                let tracker = self.tracker.clone();
                move |data, address, offset, kind| -> BoxFuture<'static, GattResult<()>> {
                    let handler = handler.clone();
                    let lifetime = lifetime.clone();
                    let tracker = tracker.clone();
                    Box::pin(async move {
                        let connection = tracker.observe(address, handler.clone())?;
                        let ctx = GattWriteContext {
                            notifier: lifetime.notifier(&connection.id),
                            connection,
                            service_uuid,
                            characteristic_uuid,
                            kind,
                            offset,
                        };
                        lifetime.write(handler.as_ref(), &ctx, &data).await
                    })
                }
            }),
        });
        let notify = match ch.notify {
            GattNotifyMode::None => None,
            mode if mode == GattNotifyMode::Io
                || self.notification_mode == LinuxNotificationMode::VerifiedAcquireNotify =>
            {
                let slot = if mode == GattNotifyMode::Managed {
                    let slot = Arc::new(SubscriptionSlot::default());
                    self.io_notifications
                        .insert((service_uuid, characteristic_uuid), slot.clone());
                    Some(slot)
                } else {
                    None
                };
                let capacity = ch.notification_queue_capacity;
                let lifetime = self.lifetime.clone();
                let tracker = self.tracker.clone();
                let handler = definition.handler.clone();
                Some(LocalNotify::Io(Box::new(move |control| {
                    Box::pin(notify_io::control_loop(
                        control, slot, capacity, lifetime, tracker, handler,
                    ))
                })))
            }
            GattNotifyMode::Managed => {
                let slot: NotificationSlot = Default::default();
                self.notifications
                    .insert((service_uuid, characteristic_uuid), slot.clone());
                let lifetime = self.lifetime.clone();
                let capacity = ch.notification_capacity_hint.max(20);
                let queue_capacity = ch.notification_queue_capacity.max(1);
                Some(LocalNotify::Managed(Box::new(move |notifier| {
                    let (tx, rx) = mpsc::channel(queue_capacity);
                    *slot.lock().unwrap() = Some(tx);
                    let lifetime = lifetime.clone();
                    Box::pin(notify_loop(lifetime, notifier, rx, capacity))
                })))
            }
            GattNotifyMode::Io => unreachable!("Io 模式已由前置分支处理"),
        };
        LocalCharacteristic {
            uuid: Uuid::from_u128(characteristic_uuid),
            read,
            write,
            notify,
        }
    }

    /// 立即使本次外设注册失效，拒绝后续 ATT 回调与定向通知。
    pub fn deactivate(&self) {
        self.lifetime.invalidate();
    }

    /// 撤销准入、注销 BlueZ GATT Application 并停止连接状态监视任务。
    pub async fn stop(&mut self) {
        self.deactivate();
        self.notifications.clear();
        self.io_notifications.clear();
        release_registration(&mut self.handle).await;
        self.tracker.shutdown().await;
    }
}

impl Drop for GattServer {
    fn drop(&mut self) {
        self.deactivate();
    }
}

impl GattPeripheralNotifier for GattServer {
    // 兼容通知 API 不提供对端标识；定向模式必须由部署环境显式选择。
    fn supports_connection_target(&self) -> bool {
        self.notification_mode == LinuxNotificationMode::VerifiedAcquireNotify
    }
    fn connection_active(&self, connection: &GattConnectionId) -> bool {
        self.lifetime.connection_endpoint(connection).is_some()
    }

    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        if !self.lifetime.is_active() {
            return Err(GattRequestError::Disconnected);
        }
        if self.supports_connection_target() {
            if notifications.iter().any(|request| matches!(&request.target, GattNotificationTarget::Connection(id) if !self.connection_active(id))) {
                return Err(GattRequestError::Disconnected);
            }
            return notify_io::queue_notifications(&self.io_notifications, notifications);
        }
        if notifications.iter().any(|notification| {
            notification.target != GattNotificationTarget::AllSubscribers
                || !self
                    .notifications
                    .contains_key(&(notification.service_uuid, notification.characteristic_uuid))
        }) {
            return Err(GattRequestError::NotSupported);
        }
        let mut result = Ok(());
        for notification in notifications {
            let slot =
                &self.notifications[&(notification.service_uuid, notification.characteristic_uuid)];
            if let Some(tx) = slot.lock().unwrap().as_ref() {
                if matches!(
                    tx.try_send(notification),
                    Err(mpsc::error::TrySendError::Full(_))
                ) {
                    result = Err(GattRequestError::Failed);
                }
            }
        }
        result
    }
}

async fn notify_loop(
    lifetime: GattPeripheralLifetime,
    mut notifier: Box<dyn NotificationSink>,
    mut rx: mpsc::Receiver<GattNotification>,
    capacity: usize,
) {
    let mut seq = 0u16;
    loop {
        let batch = tokio::select! {
            biased;
            _ = lifetime.stopped() => break,
            _ = notifier.stopped() => break,
            batch = rx.recv() => match batch { Some(batch) => batch, None => break },
        };
        if batch.reset_sequence {
            seq = 0;
        }
        let frames = (batch.frames)(capacity, seq);
        seq = seq.wrapping_add(1);
        let multi = frames.len() > 1;
        for frame in frames {
            let sent = tokio::select! {
                biased;
                _ = lifetime.stopped() => return,
                result = notifier.notify(frame) => result,
            };
            if sent.is_err() {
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
}
impl interconnect_core::driver_api::GattPeripheralSession for GattServer {
    fn deactivate(&self) {
        GattServer::deactivate(self);
    }
    fn stop(&mut self) -> interconnect_core::driver_api::BoxFuture<'_, ()> {
        Box::pin(GattServer::stop(self))
    }
}

#[cfg(test)]
mod hardware_tests;
