//! 一次 GATT 外设注册内的连接身份和回调、通知生命周期。

use super::{
    BleEndpoint, BlePeripheralId, GattConnectionContext, GattConnectionId, GattNotification,
    GattNotificationTarget, GattPeripheralHandler, GattReadContext, GattRequestError,
    GattResult, GattWriteContext,
};
use crate::util::lock_policy::CriticalMutex;
use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Weak},
};
use tokio::sync::watch;

type NotificationSink = dyn Fn(Vec<GattNotification>) -> GattResult<()> + Send + Sync;

struct ConnectionEntry {
    context: GattConnectionContext,
    active: watch::Sender<bool>,
    handlers: CriticalMutex<Vec<HandlerEntry>>,
}

struct HandlerEntry {
    handler: Arc<dyn GattPeripheralHandler>,
    // 待完成的连接回调由发起者负责补偿断开，避免 close 在 on_connected 返回前发送断开事件。
    connected: bool,
}

fn disconnected(handler: &dyn GattPeripheralHandler, id: &GattConnectionId) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.on_disconnected(id))).is_err() {
        tracing::error!("GATT 断开回调异常，继续释放连接");
    }
}

impl ConnectionEntry {
    fn attach_handler(&self, handler: Arc<dyn GattPeripheralHandler>) -> GattResult<()> {
        {
            let mut handlers = self.handlers.lock().map_err(|_| GattRequestError::Failed)?;
            if !*self.active.borrow() { return Err(GattRequestError::Disconnected); }
            if let Some(known) = handlers.iter().find(|known| Arc::ptr_eq(&known.handler, &handler)) {
                // 回调正在运行时不能重入或阻塞等待自己；上层可稍后再次发起请求。
                return if known.connected { Ok(()) } else { Err(GattRequestError::Failed) };
            }
            handlers.push(HandlerEntry { handler: handler.clone(), connected: false });
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.on_connected(&self.context)));
        {
            let mut handlers = match self.handlers.lock() {
                Ok(handlers) => handlers,
                Err(error) => {
                    drop(error);
                    self.close();
                    disconnected(handler.as_ref(), &self.context.id);
                    return Err(GattRequestError::Failed);
                }
            };
            if result.is_ok() && *self.active.borrow() {
                if let Some(slot) = handlers.iter_mut().find(|slot| Arc::ptr_eq(&slot.handler, &handler)) {
                    slot.connected = true;
                    return Ok(());
                }
            }
            // close 已移除的待完成项仍由此调用者收尾；不会和 close 重复通知。
            handlers.retain(|slot| !Arc::ptr_eq(&slot.handler, &handler));
        }
        if result.is_err() {
            tracing::error!("GATT 连接回调异常，撤销当前连接");
            self.close();
            disconnected(handler.as_ref(), &self.context.id);
            return Err(GattRequestError::Failed);
        }
        disconnected(handler.as_ref(), &self.context.id);
        Err(GattRequestError::Disconnected)
    }

    fn close(&self) {
        self.active.send_replace(false);
        // 只取出并释放资源，不把毒化状态重新投入使用；业务回调始终在锁外。
        let mut handlers = Vec::new();
        self.handlers.teardown(|slot| handlers = std::mem::take(slot));
        for entry in handlers {
            if entry.connected { disconnected(entry.handler.as_ref(), &self.context.id); }
        }
    }
}

struct Registration {
    active: watch::Sender<bool>,
    connections: CriticalMutex<HashMap<BlePeripheralId, Arc<ConnectionEntry>>>,
    notifications: CriticalMutex<Option<Arc<NotificationSink>>>,
}

impl Registration {
    fn entry(&self, id: &GattConnectionId) -> Option<Arc<ConnectionEntry>> {
        if !*self.active.borrow() { return None; }
        self.connections.lock().ok()?.values().find(|entry|
            entry.context.id == *id && *entry.active.borrow()
        ).cloned()
    }
}

/// 外设注册有效期及连接表。每次物理连接使用独立连接 ID；断开或旧代次停止后，
/// 即使同一原生设备重新连接，也不能继续使用之前的通知句柄。
#[derive(Clone)]
pub struct GattPeripheralLifetime(Arc<Registration>);

impl Default for GattPeripheralLifetime {
    fn default() -> Self {
        Self(Arc::new(Registration {
            active: watch::channel(true).0,
            connections: CriticalMutex::new(HashMap::new(), "GATT 外设连接表"),
            notifications: CriticalMutex::new(None, "GATT 外设通知出口"),
        }))
    }
}

impl GattPeripheralLifetime {
    /// 返回本次 GATT 外设注册是否仍处于活动状态（未被 `invalidate`）。
    pub fn is_active(&self) -> bool { *self.0.active.borrow() }

    /// 原生驱动在首次观察到该连接（例如首个 ATT 请求）时调用。
    /// 返回 `(连接上下文, 是否新建立)`；当第二个元素为 `true` 时驱动必须为该连接安装原生断开监视器。
    /// 单次注册最多保留 128 个并发连接，超出时返回 `Failed`。
    pub fn observe_connection(
        &self,
        endpoint: BleEndpoint,
        handler: Arc<dyn GattPeripheralHandler>,
    ) -> GattResult<(GattConnectionContext, bool)> {
        let (entry, new) = {
            let mut connections = self.0.connections.lock().map_err(|_| GattRequestError::Failed)?;
            if !self.is_active() { return Err(GattRequestError::Disconnected); }
            if let Some(entry) = connections.get(&endpoint.peripheral_id) {
                (entry.clone(), false)
            } else {
                if connections.len() >= 128 { return Err(GattRequestError::Failed); }
                let context = GattConnectionContext {
                    id: GattConnectionId(uuid::Uuid::new_v4().to_string()),
                    endpoint,
                };
                let entry = Arc::new(ConnectionEntry {
                    context,
                    active: watch::channel(true).0,
                    handlers: CriticalMutex::new(Vec::new(), "GATT 连接处理器列表"),
                });
                connections.insert(entry.context.endpoint.peripheral_id.clone(), entry.clone());
                (entry, true)
            }
        };
        if let Err(error) = entry.attach_handler(handler) {
            let inactive = !*entry.active.borrow();
            if inactive { self.disconnect(&entry.context.id); }
            return Err(error);
        }
        if !self.is_active() || !*entry.active.borrow() {
            return Err(GattRequestError::Disconnected);
        }
        Ok((entry.context.clone(), new))
    }

    /// 驱动上报原生断开事件；迟到事件只影响原连接 ID。
    pub fn disconnect(&self, id: &GattConnectionId) {
        let entry = {
            let mut connections = match self.0.connections.lock() {
                Ok(connections) => connections,
                Err(error) => { drop(error); self.invalidate(); return; }
            };
            let key = connections.iter().find(|(_, entry)| entry.context.id == *id)
                .map(|(key, _)| key.clone());
            key.and_then(|key| connections.remove(&key))
        };
        if let Some(entry) = entry { entry.close(); }
    }

    /// 查询指定连接 ID 仍有效时的物理端点；注册失效或连接已断开时返回 `None`。
    pub fn connection_endpoint(&self, id: &GattConnectionId) -> Option<BleEndpoint> {
        self.0.entry(id).map(|entry| entry.context.endpoint.clone())
    }

    /// 等待指定连接撤销；已经失效的连接立即返回，不等待同设备重新连接。
    pub async fn connection_stopped(&self, id: &GattConnectionId) {
        let Some(entry) = self.0.entry(id) else { return; };
        let mut active = entry.active.subscribe();
        let _ = active.wait_for(|value| !*value).await;
    }

    /// 使整个外设注册失效，清空通知接收入口并关闭全部现存连接（触发 `on_disconnected`）。
    pub fn invalidate(&self) {
        self.0.active.send_replace(false);
        let mut notifications = None;
        self.0.notifications.teardown(|slot| notifications = slot.take());
        drop(notifications);
        let mut connections = HashMap::new();
        self.0.connections.teardown(|slot| connections = std::mem::take(slot));
        for entry in connections.into_values() { entry.close(); }
    }

    /// 异步等待本次外设注册变为失效状态。
    pub async fn stopped(&self) {
        let mut state = self.0.active.subscribe();
        while *state.borrow_and_update() {
            if state.changed().await.is_err() { break; }
        }
    }

    /// 仅原生驱动确实支持单连接定向时安装此入口。通知回调不得反向持有注册强引用。
    pub fn install_notification_sink(&self, sink: Arc<NotificationSink>) -> GattResult<()> {
        let mut slot = self.0.notifications.lock().map_err(|_| GattRequestError::Failed)?;
        if !self.is_active() { return Err(GattRequestError::Disconnected); }
        if slot.is_some() { return Err(GattRequestError::Failed); }
        *slot = Some(sink);
        Ok(())
    }

    /// 为指定连接生成弱引用的定向通知句柄。
    pub fn notifier(&self, id: &GattConnectionId) -> GattNotifier {
        GattNotifier { registration: Arc::downgrade(&self.0), connection: id.clone() }
    }

    /// 在确认注册及关联连接仍有效的前提下同步转发 ATT Read 请求；处理期间若连接失效则返回 `Disconnected`。
    pub fn read(
        &self, handler: &dyn GattPeripheralHandler, ctx: &GattReadContext,
    ) -> GattResult<Vec<u8>> {
        if !self.is_active() || ctx.connection.as_ref().is_some_and(|ctx| self.0.entry(&ctx.id).is_none()) {
            return Err(GattRequestError::Disconnected);
        }
        let value = handler.on_read(ctx)?;
        if !self.is_active() || ctx.connection.as_ref().is_some_and(|ctx| self.0.entry(&ctx.id).is_none()) {
            return Err(GattRequestError::Disconnected);
        }
        Ok(value)
    }

    /// 转发 ATT Write 请求给处理器；若等待期间连接断开或外设注册失效，立即取消并返回 `Disconnected`。
    pub async fn write(
        &self, handler: &dyn GattPeripheralHandler, ctx: &GattWriteContext, data: &[u8],
    ) -> GattResult<()> {
        let entry = self.0.entry(&ctx.connection.id).ok_or(GattRequestError::Disconnected)?;
        let mut active = entry.active.subscribe();
        tokio::select! {
            biased;
            _ = self.stopped() => Err(GattRequestError::Disconnected),
            _ = active.wait_for(|value| !*value) => Err(GattRequestError::Disconnected),
            result = handler.on_write(ctx, data) => result,
        }
    }
}

/// 绑定单连接及注册有效期的通知入口。没有原生定向能力时明确返回 NotSupported。
#[derive(Clone)]
pub struct GattNotifier {
    registration: Weak<Registration>,
    connection: GattConnectionId,
}

impl fmt::Debug for GattNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GattNotifier").field("connection", &self.connection).finish()
    }
}

impl GattNotifier {
    /// 返回关联的物理连接与外设注册是否均仍存活。
    pub fn is_active(&self) -> bool {
        self.registration.upgrade().is_some_and(|registration| registration.entry(&self.connection).is_some())
    }

    /// 将通知定向发送至该句柄绑定的连接；注册或连接失效返回 `Disconnected`，底层不支持定向时返回 `NotSupported`。
    pub fn notify(&self, mut notifications: Vec<GattNotification>) -> GattResult<()> {
        let registration = self.registration.upgrade().ok_or(GattRequestError::Disconnected)?;
        if registration.entry(&self.connection).is_none() { return Err(GattRequestError::Disconnected); }
        let sink = registration.notifications.lock().map_err(|_| GattRequestError::Failed)?.clone().ok_or(GattRequestError::NotSupported)?;
        for notification in &mut notifications {
            notification.target = GattNotificationTarget::Connection(self.connection.clone());
        }
        sink(notifications)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{BleAddressKind, BleEndpointScope, GattWriteKind};
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn connected_callback_can_disconnect_reentrantly_without_locking_itself() {
        struct Reentrant { lifetime: GattPeripheralLifetime, calls: Arc<Mutex<Vec<&'static str>>> }
        impl GattPeripheralHandler for Reentrant {
            fn on_connected(&self, ctx: &GattConnectionContext) {
                self.calls.lock().unwrap().push("connect");
                self.lifetime.disconnect(&ctx.id);
                self.calls.lock().unwrap().push("returned");
            }
            fn on_disconnected(&self, _: &GattConnectionId) { self.calls.lock().unwrap().push("disconnect"); }
        }
        let lifetime = GattPeripheralLifetime::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(Reentrant { lifetime: lifetime.clone(), calls: calls.clone() });
        let endpoint = BleEndpointScope::default().issue(b"fixture-reentrant".to_vec(), None, BleAddressKind::Unknown);
        let (done, result) = std::sync::mpsc::channel();
        let worker = lifetime.clone();
        std::thread::spawn(move || { let _ = done.send(worker.observe_connection(endpoint, handler).err()); });
        assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), Some(GattRequestError::Disconnected));
        assert_eq!(*calls.lock().unwrap(), vec!["connect", "returned", "disconnect"]);
        lifetime.invalidate();
    }

    #[test]
    fn panicking_connection_and_disconnect_callbacks_do_not_poison_lifetime() {
        struct Panicking(std::sync::atomic::AtomicUsize);
        impl GattPeripheralHandler for Panicking {
            fn on_connected(&self, _: &GattConnectionContext) { panic!("模拟连接回调异常"); }
            fn on_disconnected(&self, _: &GattConnectionId) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                panic!("模拟断开回调异常");
            }
        }
        let lifetime = GattPeripheralLifetime::default();
        let endpoint = BleEndpointScope::default().issue(b"fixture-panic".to_vec(), None, BleAddressKind::Unknown);
        let handler = Arc::new(Panicking(std::sync::atomic::AtomicUsize::new(0)));
        assert_eq!(lifetime.observe_connection(endpoint.clone(), handler.clone()).err(), Some(GattRequestError::Failed));
        assert_eq!(handler.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        let observer = Arc::new(Observer::default());
        assert!(lifetime.observe_connection(endpoint, observer).is_ok());
        lifetime.invalidate();
        assert_eq!(handler.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn invalidation_continues_after_one_disconnect_callback_panics() {
        struct PanickingDisconnect;
        impl GattPeripheralHandler for PanickingDisconnect {
            fn on_disconnected(&self, _: &GattConnectionId) { panic!("模拟断开回调异常"); }
        }
        let lifetime = GattPeripheralLifetime::default();
        let endpoint = BleEndpointScope::default().issue(b"fixture-invalidation".to_vec(), None, BleAddressKind::Unknown);
        lifetime.observe_connection(endpoint.clone(), Arc::new(PanickingDisconnect)).unwrap();
        let observer = Arc::new(Observer::default());
        let (connection, _) = lifetime.observe_connection(endpoint, observer.clone()).unwrap();
        lifetime.invalidate();
        assert_eq!(*observer.0.lock().unwrap(), vec![(true, connection.id.clone()), (false, connection.id)]);
        assert!(!lifetime.is_active());
    }

    #[derive(Default)]
    struct Observer(Mutex<Vec<(bool, GattConnectionId)>>);
    impl GattPeripheralHandler for Observer {
        fn on_connected(&self, ctx: &GattConnectionContext) {
            self.0.lock().unwrap().push((true, ctx.id.clone()));
        }
        fn on_disconnected(&self, id: &GattConnectionId) {
            self.0.lock().unwrap().push((false, id.clone()));
        }
        fn on_write<'a>(
            &'a self, _: &'a GattWriteContext, _: &'a [u8],
        ) -> super::super::BoxFuture<'a, GattResult<()>> {
            Box::pin(std::future::pending())
        }
    }

    fn notification() -> GattNotification {
        GattNotification {
            service_uuid: 1, characteristic_uuid: 2, reset_sequence: false,
            target: GattNotificationTarget::AllSubscribers,
            frames: Arc::new(|_, _| vec![vec![1]]),
            inter_fragment_delay: Duration::ZERO, after_batch_delay: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn reconnect_gets_new_id_and_old_notifier_is_revoked() {
        let lifetime = GattPeripheralLifetime::default();
        let observer = Arc::new(Observer::default());
        let endpoint = BleEndpointScope::default().issue(b"fixture".to_vec(), None, BleAddressKind::Unknown);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let received = sent.clone();
        lifetime.install_notification_sink(Arc::new(move |requests| {
            received.lock().unwrap().extend(requests.into_iter().map(|request| request.target));
            Ok(())
        })).unwrap();
        let (first, new) = lifetime.observe_connection(endpoint.clone(), observer.clone()).unwrap();
        assert!(new);
        let (same, new) = lifetime.observe_connection(endpoint.clone(), observer.clone()).unwrap();
        assert!(!new);
        assert_eq!(first.id, same.id);
        assert_eq!(observer.0.lock().unwrap().len(), 1);

        let old_notifier = lifetime.notifier(&first.id);
        old_notifier.notify(vec![notification()]).unwrap();
        assert_eq!(sent.lock().unwrap().as_slice(), &[GattNotificationTarget::Connection(first.id.clone())]);
        let ctx = GattWriteContext {
            notifier: old_notifier.clone(), connection: first.clone(), service_uuid: 1,
            characteristic_uuid: 2, kind: GattWriteKind::WithResponse, offset: 0,
        };
        let mut pending = Box::pin(lifetime.write(observer.as_ref(), &ctx, &[1]));
        tokio::select! {
            _ = &mut pending => panic!("写入应保持等待"),
            _ = std::future::ready(()) => {}
        }
        lifetime.disconnect(&first.id);
        assert_eq!(pending.await, Err(GattRequestError::Disconnected));
        assert_eq!(old_notifier.notify(vec![notification()]), Err(GattRequestError::Disconnected));

        let (next, new) = lifetime.observe_connection(endpoint, observer.clone()).unwrap();
        assert!(new);
        assert_ne!(first.id, next.id);
        lifetime.disconnect(&first.id);
        let new_notifier = lifetime.notifier(&next.id);
        assert!(new_notifier.is_active());
        new_notifier.notify(vec![notification()]).unwrap();
        lifetime.invalidate();
        assert_eq!(new_notifier.notify(vec![notification()]), Err(GattRequestError::Disconnected));
        assert_eq!(observer.0.lock().unwrap().as_slice(), &[
            (true, first.id.clone()), (false, first.id), (true, next.id.clone()), (false, next.id),
        ]);
    }

    #[test]
    fn unsupported_direct_notification_does_not_broadcast() {
        let lifetime = GattPeripheralLifetime::default();
        let endpoint = BleEndpointScope::default().issue(b"fixture".to_vec(), None, BleAddressKind::Unknown);
        let (connected, _) = lifetime.observe_connection(endpoint, Arc::new(Observer::default())).unwrap();
        let notifier = lifetime.notifier(&connected.id);
        assert_eq!(notifier.notify(vec![notification()]), Err(GattRequestError::NotSupported));
        lifetime.invalidate();
        assert_eq!(notifier.notify(vec![notification()]), Err(GattRequestError::Disconnected));
    }
}
