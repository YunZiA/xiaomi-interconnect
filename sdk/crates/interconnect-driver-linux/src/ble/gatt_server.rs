//! BlueZ 原始 GATT 外设映射。

use anyhow::{Context, Result};
use bluer::gatt::{
    WriteOp,
    local::{
        Application, ApplicationHandle, Characteristic, CharacteristicNotifier, CharacteristicNotify,
        CharacteristicNotifyMethod, CharacteristicRead, CharacteristicWrite, CharacteristicWriteMethod,
        ReqError, Service,
    },
};
use interconnect_core::driver_api::{
    BleEndpointScope, GattCharacteristicDefinition, GattConnectionId,
    GattNotification, GattNotificationTarget, GattNotifyMode, GattPeripheralLifetime,
    GattPeripheralNotifier, GattReadContext, GattReadMode, GattRequestError, GattResult,
    GattServiceConfig, GattServiceDefinition, GattUuid, GattWriteContext, GattWriteKind,
};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use tokio::sync::mpsc;
use uuid::Uuid;
use bluer::Adapter;
use super::connection_watch::ConnectionTracker;

type NotificationSlot = Arc<Mutex<Option<mpsc::Sender<GattNotification>>>>;

/// 基于 BlueZ GATT Application 的外设（服务端）会话。
pub struct GattServer {
    handle: Option<ApplicationHandle>,
    lifetime: GattPeripheralLifetime,
    notifications: HashMap<(GattUuid, GattUuid), NotificationSlot>,
    tracker: ConnectionTracker,
}

impl GattServer {
    /// 将同一通用定义映射到 BlueZ 的 ATT 服务和特征。
    pub async fn start(adapter: Arc<Adapter>, endpoints: BleEndpointScope, config: GattServiceConfig) -> Result<Self> {
        config.validate()?;
        let lifetime = GattPeripheralLifetime::default();
        let mut server = Self {
            handle: None,
            tracker: ConnectionTracker::new(adapter.clone(), endpoints, lifetime.clone()),
            lifetime,
            notifications: HashMap::new(),
        };
        let services = config.services.iter().map(|definition| Service {
            uuid: Uuid::from_u128(definition.uuid),
            primary: definition.primary,
            characteristics: definition.characteristics.iter().map(|characteristic| {
                server.characteristic(definition, characteristic)
            }).collect(),
            ..Default::default()
        }).collect();

        server.handle = Some(adapter.serve_gatt_application(Application {
            services, ..Default::default()
        }).await.context("Failed to register GATT application with BlueZ")?);
        Ok(server)
    }

    fn characteristic(
        &mut self,
        definition: &GattServiceDefinition,
        ch: &GattCharacteristicDefinition,
    ) -> Characteristic {
        let service_uuid = definition.uuid;
        let characteristic_uuid = ch.uuid;
        let read = (ch.read != GattReadMode::None).then(|| CharacteristicRead {
            read: true,
            fun: Box::new({
                let handler = definition.handler.clone();
                let lifetime = self.lifetime.clone();
                let tracker = self.tracker.clone();
                move |request| {
                    let handler = handler.clone();
                    let lifetime = lifetime.clone();
                    let tracker = tracker.clone();
                    Box::pin(async move {
                        let connection = tracker.observe(request.device_address, handler.clone()).map_err(request_error)?;
                        let ctx = GattReadContext {
                            connection: Some(connection),
                            service_uuid,
                            characteristic_uuid,
                            offset: request.offset as usize,
                        };
                        lifetime.read(handler.as_ref(), &ctx).map_err(request_error)
                    })
                }
            }),
            ..Default::default()
        });
        let write = (ch.write || ch.write_without_response).then(|| CharacteristicWrite {
            write: ch.write,
            write_without_response: ch.write_without_response,
            method: CharacteristicWriteMethod::Fun(Box::new({
                let handler = definition.handler.clone();
                let lifetime = self.lifetime.clone();
                let tracker = self.tracker.clone();
                move |data, request| {
                    let handler = handler.clone();
                    let lifetime = lifetime.clone();
                    let tracker = tracker.clone();
                    Box::pin(async move {
                        let connection = tracker.observe(request.device_address, handler.clone()).map_err(request_error)?;
                        let ctx = GattWriteContext {
                            notifier: lifetime.notifier(&connection.id),
                            connection,
                            service_uuid,
                            characteristic_uuid,
                            kind: match request.op_type {
                                WriteOp::Request => GattWriteKind::WithResponse,
                                WriteOp::Command => GattWriteKind::WithoutResponse,
                                WriteOp::Reliable => GattWriteKind::Reliable,
                            },
                            offset: request.offset as usize,
                        };
                        lifetime.write(handler.as_ref(), &ctx, &data).await.map_err(request_error)
                    })
                }
            })),
            ..Default::default()
        });
        let notify = match ch.notify {
            GattNotifyMode::None => None,
            GattNotifyMode::Io => Some(CharacteristicNotify {
                notify: true, method: CharacteristicNotifyMethod::Io, ..Default::default()
            }),
            GattNotifyMode::Managed => {
                let slot: NotificationSlot = Default::default();
                self.notifications.insert((service_uuid, characteristic_uuid), slot.clone());
                let lifetime = self.lifetime.clone();
                let capacity = ch.notification_capacity_hint.max(20);
                let queue_capacity = ch.notification_queue_capacity.max(1);
                Some(CharacteristicNotify {
                    notify: true,
                    method: CharacteristicNotifyMethod::Fun(Box::new(move |notifier| {
                        let (tx, rx) = mpsc::channel(queue_capacity);
                        *slot.lock().unwrap() = Some(tx);
                        let lifetime = lifetime.clone();
                        Box::pin(notify_loop(lifetime, notifier, rx, capacity))
                    })),
                    ..Default::default()
                })
            }
        };
        Characteristic {
            uuid: Uuid::from_u128(characteristic_uuid),
            read, write, notify, ..Default::default()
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
        drop(self.handle.take());
        self.tracker.shutdown().await;
    }
}

impl Drop for GattServer {
    fn drop(&mut self) {
        self.deactivate();
    }
}

impl GattPeripheralNotifier for GattServer {
    // BlueZ CharacteristicNotifier 没有对端标识；不能冒充定向通知能力。
    fn supports_connection_target(&self) -> bool { false }
    fn connection_active(&self, connection: &GattConnectionId) -> bool {
        self.lifetime.connection_endpoint(connection).is_some()
    }

    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        if !self.lifetime.is_active() {
            return Err(GattRequestError::Disconnected);
        }
        if notifications.iter().any(|notification| notification.target != GattNotificationTarget::AllSubscribers ||
            !self.notifications.contains_key(&(notification.service_uuid, notification.characteristic_uuid))) {
            return Err(GattRequestError::NotSupported);
        }
        let mut result = Ok(());
        for notification in notifications {
            let slot = &self.notifications[&(notification.service_uuid, notification.characteristic_uuid)];
            if let Some(tx) = slot.lock().unwrap().as_ref() {
                if matches!(tx.try_send(notification), Err(mpsc::error::TrySendError::Full(_))) {
                    result = Err(GattRequestError::Failed);
                }
            }
        }
        result
    }
}

fn request_error(error: GattRequestError) -> ReqError {
    match error {
        GattRequestError::NotSupported => ReqError::NotSupported,
        GattRequestError::InvalidOffset => ReqError::InvalidOffset,
        GattRequestError::Failed | GattRequestError::Disconnected => ReqError::Failed,
    }
}

async fn notify_loop(
    lifetime: GattPeripheralLifetime,
    mut notifier: CharacteristicNotifier,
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
        if batch.reset_sequence { seq = 0; }
        let frames = (batch.frames)(capacity, seq);
        seq = seq.wrapping_add(1);
        let multi = frames.len() > 1;
        for frame in frames {
            let sent = tokio::select! {
                biased;
                _ = lifetime.stopped() => return,
                result = notifier.notify(frame) => result,
            };
            if sent.is_err() { return; }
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
    fn deactivate(&self) { GattServer::deactivate(self); }
    fn stop(&mut self) -> interconnect_core::driver_api::BoxFuture<'_, ()> {
        Box::pin(GattServer::stop(self))
    }
}
