//! WinRT 原始 GATT 外设映射：从通用定义创建服务、特征、事件和通知线程。
//! 请求的 deferral 归相应队列消息所有；注销时未消费的消息也会解除 deferral。

use anyhow::{bail, Context, Result};
use interconnect_core::driver_api::{
    compute_notification_capacity, BleEndpointScope, GattCharacteristicDefinition,
    GattConnectionId, GattNotification, GattNotificationTarget, GattNotifyMode, GattPeripheralLifetime,
    GattPeripheralNotifier, GattReadContext, GattReadMode, GattRequestError, GattResult,
    GattServiceConfig, GattServiceDefinition, GattUuid, GattWriteContext, GattWriteKind,
};
use std::{collections::{HashMap, HashSet}, sync::{Arc, mpsc}, thread::JoinHandle, time::Duration};
use windows::core::{GUID, Ref};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattLocalService, GattReadRequestedEventArgs, GattServiceProvider,
    GattServiceProviderAdvertisingParameters, GattSubscribedClient,
    GattWriteOption, GattWriteRequestedEventArgs,
};
use windows::Foundation::{Deferral, TypedEventHandler};
use super::{adapter::Adapter, winrt};
use super::connection_watch::{self, ConnectionTracker};

type CharacteristicKey = (GattUuid, GattUuid);

/// 基于 WinRT `GattServiceProvider` 的外设（服务端）会话。
pub struct GattServer {
    providers: Vec<GattServiceProvider>,
    event_tokens: Vec<(GattLocalCharacteristic, EventToken)>,
    workers: Vec<JoinHandle<()>>,
    lifetime: GattPeripheralLifetime,
    tracker: ConnectionTracker,
    notifications: HashMap<CharacteristicKey, GattLocalCharacteristic>,
    notify_tx: Option<mpsc::SyncSender<Vec<GattNotification>>>,
    advertising: bool,
}

enum EventToken {
    Read(i64),
    Write(i64),
}

impl GattServer {
    /// 创建 WinRT GATT 服务提供者、注册特征回调并启动定向通知及请求处理工作线程。
    pub async fn start(adapter: &Adapter, endpoints: BleEndpointScope, config: GattServiceConfig) -> Result<Self> {
        config.validate()?;
        crate::com::ensure_com_initialized();
        if !adapter.winrt().IsPeripheralRoleSupported().unwrap_or(false) {
            bail!("本机蓝牙适配器不支持外设角色（GATT Server）");
        }
        let lifetime = GattPeripheralLifetime::default();
        let mut server = Self {
            providers: Vec::new(), event_tokens: Vec::new(), workers: Vec::new(),
            tracker: ConnectionTracker::new(endpoints, lifetime.clone()),
            lifetime,
            notifications: HashMap::new(), notify_tx: None, advertising: false,
        };
        let mut advertised = None;
        for definition in &config.services {
            anyhow::ensure!(definition.primary, "WinRT 不支持注册独立的次要 GATT 服务");
            let provider = create_provider(definition.uuid).await?;
            let service = provider.Service()?;
            for ch in &definition.characteristics {
                server.characteristic(definition, ch, &service).await?;
            }
            if definition.advertise_connectable {
                advertised = Some(provider.clone());
            }
            server.providers.push(provider);
        }
        if let Some(provider) = advertised {
            let params = GattServiceProviderAdvertisingParameters::new()?;
            params.SetIsConnectable(true)?;
            params.SetIsDiscoverable(true)?;
            server.advertising = match provider.StartAdvertisingWithParameters(&params) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(?error, "GATT 服务端广播启动失败");
                    false
                }
            };
        }

        let (notify_tx, notify_rx) = mpsc::sync_channel(32);
        let notifications = server.notifications.clone();
        let known: HashSet<_> = notifications.keys().copied().collect();
        let lifetime = server.lifetime.clone();
        let tracker = server.tracker.clone();
        server.workers.push(std::thread::Builder::new()
            .name("ble-gatt-notify".into())
            .spawn(move || notify_loop(lifetime, tracker, notify_rx, notifications))
            .context("启动 GATT 通知工作线程失败")?);
        let sender = notify_tx.clone();
        server.lifetime.install_notification_sink(Arc::new(move |notifications| {
            if notifications.iter().any(|notification|
                !known.contains(&(notification.service_uuid, notification.characteristic_uuid))) {
                return Err(GattRequestError::NotSupported);
            }
            queue(&sender, notifications)
        })).map_err(|error| anyhow::anyhow!("安装 GATT 定向通知入口失败：{error:?}"))?;
        server.notify_tx = Some(notify_tx);
        Ok(server)
    }

    async fn characteristic(
        &mut self, definition: &GattServiceDefinition, ch: &GattCharacteristicDefinition, service: &GattLocalService,
    ) -> Result<()> {
        let mut properties = GattCharacteristicProperties::None;
        if ch.read != GattReadMode::None {
            properties |= GattCharacteristicProperties::Read;
        }
        if ch.write {
            properties |= GattCharacteristicProperties::Write;
        }
        if ch.write_without_response {
            properties |= GattCharacteristicProperties::WriteWithoutResponse;
        }
        // WinRT 没有 BlueZ 的 AcquireNotify 文件描述符模式。
        if ch.notify == GattNotifyMode::Managed {
            properties |= GattCharacteristicProperties::Notify;
        }
        let snapshot = if ch.read == GattReadMode::CacheAllowed {
            Some(self.lifetime.read(definition.handler.as_ref(), &GattReadContext {
                connection: None, service_uuid: definition.uuid, characteristic_uuid: ch.uuid, offset: 0,
            }).map_err(|error| anyhow::anyhow!("计算 GATT 只读特征缓存失败：{error:?}"))?)
        } else { None };
        let characteristic = create_characteristic(service, ch.uuid, properties, snapshot).await?;
        if ch.notify == GattNotifyMode::Managed {
            self.notifications.insert((definition.uuid, ch.uuid), characteristic.clone());
        }

        let read = ch.read == GattReadMode::Dynamic;
        let write = ch.write || ch.write_without_response;
        if read || write {
            // 每个可写特征保持独立处理顺序；WinRT 回调仅投递请求，
            // 不在系统回调线程等待 Core 的有界入站队列。
            let (tx, rx) = mpsc::sync_channel(64);
            if read {
                let tx = tx.clone();
                let token = characteristic.ReadRequested(&TypedEventHandler::new(
                    move |_, args: Ref<GattReadRequestedEventArgs>| {
                        if let Some(args) = args.as_ref() {
                            let _ = tx.try_send(RequestEvent::Read(args.clone(), DeferralGuard(args.GetDeferral().ok())));
                        }
                        Ok(())
                    },
                ))?;
                self.event_tokens.push((characteristic.clone(), EventToken::Read(token)));
            }
            if write {
                let token = characteristic.WriteRequested(&TypedEventHandler::new(
                    move |_, args: Ref<GattWriteRequestedEventArgs>| {
                        if let Some(args) = args.as_ref() {
                            let _ = tx.try_send(RequestEvent::Write(args.clone(), DeferralGuard(args.GetDeferral().ok())));
                        }
                        Ok(())
                    },
                ))?;
                self.event_tokens.push((characteristic.clone(), EventToken::Write(token)));
            }
            let lifetime = self.lifetime.clone();
            let tracker = self.tracker.clone();
            let handler = definition.handler.clone();
            let key = (definition.uuid, ch.uuid);
            let runtime = tokio::runtime::Handle::current();
            self.workers.push(std::thread::Builder::new()
                .name("ble-gatt-request".into())
                .spawn(move || request_loop(lifetime, tracker, runtime, handler, key, rx))
                .context("启动 GATT 请求工作线程失败")?);
        }
        Ok(())
    }

    /// 立即使本次外设注册失效，拒绝后续读写回调与定向通知。
    pub fn deactivate(&self) {
        self.lifetime.invalidate();
    }

    fn unregister(&mut self) {
        crate::com::ensure_com_initialized();
        self.deactivate();
        self.tracker.clear();
        for (characteristic, token) in self.event_tokens.drain(..) {
            match token {
                EventToken::Read(token) => { let _ = characteristic.RemoveReadRequested(token); }
                EventToken::Write(token) => { let _ = characteristic.RemoveWriteRequested(token); }
            }
        }
        if self.advertising {
            for provider in &self.providers { let _ = provider.StopAdvertising(); }
            self.advertising = false;
        }
        self.notify_tx = None;
        self.notifications.clear();
        self.providers.clear();
    }

    /// 撤销准入、注销事件与服务广播，并在最多 2 秒超时内等待内部工作线程退出。
    pub async fn stop(&mut self) {
        self.unregister();
        let workers = std::mem::take(&mut self.workers);
        // 外部原生 API 可能迟迟不返回，注销不能无限阻塞调用方；已失效的旧线程
        // 即使稍后返回也不会再执行上层回调或发送下一条通知。
        let join = tokio::task::spawn_blocking(move || {
            for worker in workers { let _ = worker.join(); }
        });
        if tokio::time::timeout(Duration::from_secs(2), join).await.is_err() {
            tracing::warn!("GATT 原生工作线程未在注销等待时间内退出");
        }
    }
}

impl Drop for GattServer {
    fn drop(&mut self) { self.unregister(); }
}

impl GattPeripheralNotifier for GattServer {
    fn supports_connection_target(&self) -> bool { true }
    fn connection_active(&self, connection: &GattConnectionId) -> bool {
        self.lifetime.connection_endpoint(connection).is_some()
    }

    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        if !self.lifetime.is_active() { return Err(GattRequestError::Disconnected); }
        if notifications.iter().any(|notification|
            !self.notifications.contains_key(&(notification.service_uuid, notification.characteristic_uuid))) {
            return Err(GattRequestError::NotSupported);
        }
        if notifications.iter().any(|notification| match &notification.target {
            GattNotificationTarget::Connection(id) => !self.connection_active(id),
            _ => false,
        }) { return Err(GattRequestError::Disconnected); }
        queue(self.notify_tx.as_ref().ok_or(GattRequestError::Disconnected)?, notifications)
    }
}

fn queue(sender: &mpsc::SyncSender<Vec<GattNotification>>, notifications: Vec<GattNotification>) -> GattResult<()> {
    sender.try_send(notifications).map_err(|error| match error {
        mpsc::TrySendError::Full(_) => GattRequestError::Failed,
        mpsc::TrySendError::Disconnected(_) => GattRequestError::Disconnected,
    })
}

async fn create_provider(uuid: GattUuid) -> Result<GattServiceProvider> {
    crate::com::ensure_com_initialized();
    let result = winrt::wait_operation(
        GattServiceProvider::CreateAsync(GUID::from_u128(uuid))
            .context("GattServiceProvider::CreateAsync failed")?,
        |op| { let _ = op.Cancel(); },
    ).await
        .context("creating GATT service provider failed")?;
    if result.Error().is_err() { bail!("创建 GATT 服务 {uuid:032x} 失败"); }
    Ok(result.ServiceProvider()?)
}

async fn create_characteristic(
    service: &GattLocalService, uuid: GattUuid, properties: GattCharacteristicProperties,
    static_value: Option<Vec<u8>>,
) -> Result<GattLocalCharacteristic> {
    crate::com::ensure_com_initialized();
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(properties)?;
    if let Some(value) = static_value {
        params.SetStaticValue(&winrt::vec_to_buffer(&value)?)?;
    }
    let result = winrt::wait_operation(
        service.CreateCharacteristicAsync(GUID::from_u128(uuid), &params)
            .context("CreateCharacteristicAsync failed")?,
        |op| { let _ = op.Cancel(); },
    ).await
        .context("creating GATT characteristic failed")?;
    if result.Error().is_err() { bail!("创建 GATT 特征 {uuid:032x} 失败"); }
    Ok(result.Characteristic()?)
}

struct DeferralGuard(Option<Deferral>);
impl Drop for DeferralGuard {
    fn drop(&mut self) {
        if let Some(deferral) = self.0.take() { let _ = deferral.Complete(); }
    }
}

enum RequestEvent {
    Read(GattReadRequestedEventArgs, DeferralGuard),
    Write(GattWriteRequestedEventArgs, DeferralGuard),
}

fn request_error(error: GattRequestError) -> u8 {
    match error {
        GattRequestError::NotSupported => 0x06,
        GattRequestError::InvalidOffset => 0x07,
        GattRequestError::Failed | GattRequestError::Disconnected => 0x0e,
    }
}

// GATT 请求与通知工作线程是独立 OS 线程；在这里同步等待原生请求，
// 保留每个特征的请求顺序与 deferral 生命周期，不会占用 Tokio worker。
fn request_loop(
    lifetime: GattPeripheralLifetime, tracker: ConnectionTracker, runtime: tokio::runtime::Handle,
    handler: Arc<dyn interconnect_core::driver_api::GattPeripheralHandler>,
    key: CharacteristicKey, rx: mpsc::Receiver<RequestEvent>,
) {
    crate::com::ensure_com_initialized();
    while lifetime.is_active() {
        let event = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => event, Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            RequestEvent::Read(args, _deferral) => {
                if let Ok(request) = args.GetRequestAsync().and_then(|op| op.join()) {
                    let connection = match tracker.observe(args.Session(), handler.clone()) {
                        Ok(connection) => connection,
                        Err(error) => { let _ = request.RespondWithProtocolError(request_error(error)); continue; }
                    };
                    let ctx = GattReadContext {
                        connection: Some(connection),
                        service_uuid: key.0, characteristic_uuid: key.1,
                        offset: request.Offset().unwrap_or(0) as usize,
                    };
                    let result = lifetime.read(handler.as_ref(), &ctx)
                        .and_then(|bytes| {
                            let rest = bytes.get(ctx.offset..).ok_or(GattRequestError::InvalidOffset)?;
                            let length = request.Length().unwrap_or(rest.len() as u32) as usize;
                            winrt::vec_to_buffer(&rest[..rest.len().min(length)]).map_err(|_| GattRequestError::Failed)
                        });
                    match result {
                        Ok(value) => { let _ = request.RespondWithValue(&value); }
                        Err(error) => { let _ = request.RespondWithProtocolError(request_error(error)); }
                    }
                }
            }
            RequestEvent::Write(args, _deferral) => {
                if let Ok(request) = args.GetRequestAsync().and_then(|op| op.join()) {
                    let ctx = tracker.observe(args.Session(), handler.clone()).map(|connection| GattWriteContext {
                        notifier: lifetime.notifier(&connection.id), connection, service_uuid: key.0, characteristic_uuid: key.1,
                        kind: match request.Option() {
                            Ok(GattWriteOption::WriteWithResponse) => GattWriteKind::WithResponse,
                            Ok(GattWriteOption::WriteWithoutResponse) => GattWriteKind::WithoutResponse,
                            _ => GattWriteKind::Unknown,
                        },
                        offset: request.Offset().unwrap_or(0) as usize,
                    });
                    let data = request.Value().ok().and_then(|value| winrt::buffer_to_vec(&value).ok());
                    let result = match (ctx, data) {
                        (Ok(ctx), Some(data)) => runtime.block_on(lifetime.write(handler.as_ref(), &ctx, &data)),
                        (Err(error), _) => Err(error),
                        _ => Err(GattRequestError::Failed),
                    };
                    match result {
                        Ok(()) => { let _ = request.Respond(); }
                        Err(error) => { let _ = request.RespondWithProtocolError(request_error(error)); }
                    }
                }
            }
        }
    }
}

fn notify_loop(
    lifetime: GattPeripheralLifetime, tracker: ConnectionTracker, rx: mpsc::Receiver<Vec<GattNotification>>,
    characteristics: HashMap<CharacteristicKey, GattLocalCharacteristic>,
) {
    crate::com::ensure_com_initialized();
    let mut sequences = HashMap::<(CharacteristicKey, GattNotificationTarget), u16>::new();
    while lifetime.is_active() {
        let batch = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(batch) => batch, Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        for request in batch {
            if !lifetime.is_active() { return; }
            let key = (request.service_uuid, request.characteristic_uuid);
            let Some(characteristic) = characteristics.get(&key) else { continue; };
            // 序列按特征和接收者分别维护；限制失联对端条目累积。
            if sequences.len() >= 128 && !sequences.contains_key(&(key, request.target.clone())) {
                sequences.retain(|(key, target), _| matches!(target, GattNotificationTarget::AllSubscribers)
                    || characteristics.get(key).is_some_and(|ch| !subscribers(ch, target, &tracker).is_empty()));
                if sequences.len() >= 128 { continue; }
            }
            let sequence = sequences.entry((key, request.target.clone())).or_default();
            if request.reset_sequence { *sequence = 0; }
            let clients = subscribers(characteristic, &request.target, &tracker);
            let capacity = compute_notification_capacity(clients.iter().filter_map(|client| client.MaxNotificationSize().ok().map(usize::from)));
            let frames = (request.frames)(capacity, *sequence);
            *sequence = sequence.wrapping_add(1);
            if clients.is_empty() { continue; }
            for frame in frames {
                if !lifetime.is_active() { return; }
                if matches!(&request.target, GattNotificationTarget::Connection(id) if tracker.native_id(id).is_none()) {
                    break;
                }
                let result = winrt::vec_to_buffer(&frame).and_then(|buffer| {
                    match &request.target {
                        GattNotificationTarget::AllSubscribers => {
                            characteristic.NotifyValueAsync(&buffer)?.join()?;
                        }
                        GattNotificationTarget::Connection(_) => {
                            for client in &clients {
                                characteristic.NotifyValueForSubscribedClientAsync(&buffer, client)?.join()?;
                            }
                        }
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    tracing::debug!(?error, "GATT 通知发送失败");
                    break;
                }
            }
        }
    }
}

fn subscribers(
    characteristic: &GattLocalCharacteristic, target: &GattNotificationTarget, tracker: &ConnectionTracker,
) -> Vec<GattSubscribedClient> {
    let mut result = Vec::new();
    let expected = match target {
        GattNotificationTarget::AllSubscribers => None,
        GattNotificationTarget::Connection(id) => match tracker.native_id(id) {
            Some(native) => Some(native),
            None => return result,
        },
    };
    if let Ok(clients) = characteristic.SubscribedClients() {
        for index in 0..clients.Size().unwrap_or(0) {
            if let Ok(client) = clients.GetAt(index) {
                let matches = expected.as_ref().is_none_or(|expected| client.Session().ok()
                    .and_then(|session| connection_watch::native_id(&session)).as_ref() == Some(expected));
                if matches { result.push(client); }
            }
        }
    }
    result
}
impl interconnect_core::driver_api::GattPeripheralSession for GattServer {
    fn deactivate(&self) { GattServer::deactivate(self); }
    fn stop(&mut self) -> interconnect_core::driver_api::BoxFuture<'_, ()> {
        Box::pin(GattServer::stop(self))
    }
}
