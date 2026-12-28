//! CoreBluetooth 外设角色（`CBPeripheralManager`）与 GATT 服务端门面。
//!
//! 按 FFI 边界拆分为：
//! - [`objc_delegate`]：`CBPeripheralManagerDelegate` ObjC 回调桥接与 ATT 请求解析；
//! - [`central_table`]：中央设备注册表、订阅追踪、单连接串行写队列与空闲/LRU 淘汰；
//! - [`notify_queue`]：按连接定向发送、背压续传与就绪唤醒协调；
//! - 本模块：共享 `CBPeripheralManager` 协调、`MacosGattServer` 对外门面与服务注册生命周期。

mod central_table;
mod notify_queue;
mod objc_delegate;
#[cfg(test)]
mod tests;

use super::objc_util::{
    CB_MANAGER_STATE_POWERED_OFF, CB_MANAGER_STATE_POWERED_ON, CB_MANAGER_STATE_RESETTING,
    CB_MANAGER_STATE_UNAUTHORIZED, CB_MANAGER_STATE_UNKNOWN, CB_MANAGER_STATE_UNSUPPORTED,
    CB_PERM_READABLE, CB_PERM_WRITEABLE, CB_PROP_NOTIFY, CB_PROP_READ, CB_PROP_WRITE,
    CB_PROP_WRITE_WITHOUT_RESPONSE, SendObj, cb_create_mutable_characteristic,
    cb_create_mutable_service, cb_init_peripheral_manager, cb_pm_add_service,
    cb_pm_remove_all_services, cb_pm_start_advertising, cb_pm_stop_advertising, cb_set_delegate,
};
use anyhow::{Result, bail};
use central_table::{CharKey, RegisteredCharacteristic, ServerRegistration};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use interconnect_core::driver_api::{
    BleEndpointScope, BoxFuture, GattConnectionId, GattNotification, GattNotifyMode,
    GattPeripheralLifetime, GattPeripheralNotifier, GattPeripheralSession, GattReadMode,
    GattRequestError, GattResult, GattServiceConfig,
};
use notify_queue::run_notification_loop;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc_delegate::{PeripheralManagerShared, create_delegate};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

const PM_STATE_TIMEOUT: Duration = Duration::from_secs(5);
const PM_OP_TIMEOUT: Duration = Duration::from_secs(10);

/// 共享的 CoreBluetooth 外设角色上下文（供广播会话与 GATT 服务端共用）。
pub(crate) struct PeripheralManagerContext {
    queue: DispatchRetained<DispatchQueue>,
    manager: SendObj,
    _delegate: SendObj,
    pub(super) shared: Arc<PeripheralManagerShared>,
}

impl PeripheralManagerContext {
    /// 创建独立 GCD 串行队列并初始化 `CBPeripheralManager`。
    pub(crate) fn new() -> Result<Arc<Self>> {
        let shared = Arc::new(PeripheralManagerShared::new());
        let queue = DispatchQueue::new(
            "com.xiaomi.interconnect.ble.peripheral",
            DispatchQueueAttr::SERIAL,
        );

        let (manager, delegate) = autoreleasepool(|_| -> Result<(SendObj, SendObj)> {
            let delegate_obj = create_delegate(shared.clone());
            let manager = cb_init_peripheral_manager(&delegate_obj, &queue)?;
            Ok((manager, delegate_obj))
        })?;

        let ctx = Arc::new(Self {
            queue,
            manager,
            _delegate: delegate,
            shared,
        });
        let _ = ctx.shared.context.set(Arc::downgrade(&ctx));
        Ok(ctx)
    }

    /// 等待 `CBPeripheralManager` 进入 `PoweredOn` 状态。
    pub(crate) async fn wait_powered_on(&self) -> Result<()> {
        let mut rx = self.shared.state_tx.subscribe();
        let settled = |s: isize| s != CB_MANAGER_STATE_UNKNOWN && s != CB_MANAGER_STATE_RESETTING;
        let state = {
            let current = *rx.borrow_and_update();
            if settled(current) {
                current
            } else {
                let _ = tokio::time::timeout(PM_STATE_TIMEOUT, rx.wait_for(|&s| settled(s))).await;
                *rx.borrow()
            }
        };
        match state {
            CB_MANAGER_STATE_POWERED_ON => Ok(()),
            CB_MANAGER_STATE_UNSUPPORTED => bail!("本机不支持 BLE 外设角色"),
            CB_MANAGER_STATE_UNAUTHORIZED => bail!("应用未获得 macOS 蓝牙外设权限"),
            CB_MANAGER_STATE_POWERED_OFF => bail!("蓝牙无线电已关闭"),
            other => bail!("CBPeripheralManager 状态未就绪: {other}"),
        }
    }

    /// 在外设角色专属 GCD 串行队列上同步执行闭包。
    pub(crate) fn exec_on_queue<R: Send>(&self, f: impl FnOnce(&AnyObject) -> R + Send) -> R {
        let manager = self.manager.clone();
        let mut out = None;
        self.queue.exec_sync(|| {
            out = Some(autoreleasepool(|_| f(manager.as_ref())));
        });
        out.expect("GCD 同步队列回调应执行完成")
    }

    /// 在外设角色专属 GCD 串行队列上异步派发闭包，避免在 Tokio worker 上直接操作 CoreBluetooth 对象。
    pub(crate) fn exec_async_on_queue(&self, f: impl FnOnce(&AnyObject) + Send + 'static) {
        let manager = self.manager.clone();
        self.queue.exec_async(move || {
            autoreleasepool(|_| f(manager.as_ref()));
        });
    }

    /// 启动仅包含服务 UUID（与可选本地名）的可连接广播。
    pub(crate) async fn start_advertising(
        &self,
        service_uuids: &[Uuid],
        local_name: Option<&str>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = guard.adv_waiter.replace(tx) {
                let _ = old.send(Err("已被新的广播请求取代".to_string()));
            }
        }
        let uuids = service_uuids.to_vec();
        let name = local_name.map(str::to_owned);
        self.exec_on_queue(move |manager| {
            // SAFETY: 当前闭包在外设角色专属 GCD 串行队列的 `autoreleasepool` 内执行，`manager` 有效。
            unsafe { cb_pm_start_advertising(manager, &uuids, name.as_deref()) };
        });
        match tokio::time::timeout(PM_OP_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => bail!("CoreBluetooth 启动广播失败: {err}"),
            Ok(Err(_)) => bail!("CoreBluetooth 启动广播等待通道已关闭"),
            Err(_) => bail!("CoreBluetooth 启动广播超时"),
        }
    }

    /// 停止当前外设广播。
    pub(crate) fn stop_advertising(&self) {
        self.exec_on_queue(|manager| {
            // SAFETY: 当前闭包在外设角色专属 GCD 串行队列内执行，`manager` 有效。
            unsafe { cb_pm_stop_advertising(manager) };
        });
    }

    async fn add_service(&self, service: SendObj) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.add_service_waiter = Some(tx);
        }
        self.exec_on_queue(move |manager| {
            // SAFETY: 当前闭包在外设角色专属 GCD 串行队列内执行，`manager` 与 `service` 均有效。
            unsafe { cb_pm_add_service(manager, service.as_ref()) };
        });
        match tokio::time::timeout(PM_OP_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => bail!("CoreBluetooth 注册 GATT 服务失败: {err}"),
            Ok(Err(_)) => bail!("CoreBluetooth 注册 GATT 服务等待通道已关闭"),
            Err(_) => bail!("CoreBluetooth 注册 GATT 服务超时"),
        }
    }
}

impl Drop for PeripheralManagerContext {
    fn drop(&mut self) {
        // 析构前在外设专属串行队列内先摘除委托，消除销毁窗口期的回调竞态。
        let manager = self.manager.clone();
        self.queue.exec_sync(move || {
            autoreleasepool(|_| {
                // SAFETY: 当前闭包在外设角色专属 GCD 串行队列的 `autoreleasepool` 内执行，`manager` 有效。
                unsafe { cb_set_delegate(manager.as_ref(), None) };
            });
        });
    }
}

/// 正在运行的 macOS CoreBluetooth GATT 服务端会话。
pub(crate) struct MacosGattServer {
    pm: Arc<PeripheralManagerContext>,
    lifetime: GattPeripheralLifetime,
    known_notify_chars: HashSet<CharKey>,
    notify_tx: Option<mpsc::Sender<Vec<GattNotification>>>,
    worker: Option<JoinHandle<()>>,
    advertising_started: bool,
}

impl MacosGattServer {
    /// 校验配置、构建并注册 CoreBluetooth GATT 服务，同时启动定向通知发送循环。
    pub(crate) async fn start(
        pm: Arc<PeripheralManagerContext>,
        endpoints: BleEndpointScope,
        config: GattServiceConfig,
    ) -> Result<Self> {
        config.validate()?;
        pm.wait_powered_on().await?;

        let lifetime = GattPeripheralLifetime::default();
        let runtime = Handle::current();
        let mut characteristics = HashMap::new();
        let mut known_notify_chars = HashSet::new();
        let mut services_to_add = Vec::new();
        let mut advertise_service_uuid = None;
        let mut queue_capacity: usize = 32;

        for service_def in &config.services {
            let mut char_objs = Vec::with_capacity(service_def.characteristics.len());
            for ch_def in &service_def.characteristics {
                let mut props: usize = 0;
                let mut perms: usize = 0;
                if ch_def.read != GattReadMode::None {
                    props |= CB_PROP_READ;
                    perms |= CB_PERM_READABLE;
                }
                if ch_def.write {
                    props |= CB_PROP_WRITE;
                    perms |= CB_PERM_WRITEABLE;
                }
                if ch_def.write_without_response {
                    props |= CB_PROP_WRITE_WITHOUT_RESPONSE;
                    perms |= CB_PERM_WRITEABLE;
                }
                if ch_def.notify != GattNotifyMode::None {
                    props |= CB_PROP_NOTIFY;
                }
                if ch_def.notify == GattNotifyMode::Managed {
                    known_notify_chars.insert((service_def.uuid, ch_def.uuid));
                    queue_capacity = queue_capacity.max(ch_def.notification_queue_capacity);
                }

                let ch_obj = cb_create_mutable_characteristic(ch_def.uuid, props, perms)?;
                characteristics.insert(
                    (service_def.uuid, ch_def.uuid),
                    RegisteredCharacteristic {
                        obj: ch_obj.clone(),
                        handler: service_def.handler.clone(),
                        write_only_without_response: ch_def.write_without_response && !ch_def.write,
                        notification_capacity_hint: ch_def.notification_capacity_hint,
                    },
                );
                char_objs.push(ch_obj);
            }
            let svc_obj =
                cb_create_mutable_service(service_def.uuid, service_def.primary, &char_objs)?;
            services_to_add.push(svc_obj);
            if service_def.advertise_connectable {
                advertise_service_uuid = Some(Uuid::from_u128(service_def.uuid));
            }
        }

        let registration = Arc::new(Mutex::new(ServerRegistration {
            lifetime: lifetime.clone(),
            endpoints,
            runtime,
            characteristics,
            subscriptions: HashMap::new(),
            centrals: HashMap::new(),
            conn_to_central: HashMap::new(),
        }));

        {
            let mut guard = pm.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.server.is_some() {
                bail!("CoreBluetooth GATT 服务端已在运行");
            }
            guard.server = Some(registration.clone());
        }

        for svc_obj in services_to_add {
            if let Err(err) = pm.add_service(svc_obj).await {
                pm.shared
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .server = None;
                pm.exec_on_queue(|manager| {
                    // SAFETY: 当前闭包在外设角色专属 GCD 串行队列内执行，`manager` 有效。
                    unsafe { cb_pm_remove_all_services(manager) };
                });
                return Err(err);
            }
        }

        let mut advertising_started = false;
        if let Some(svc_uuid) = advertise_service_uuid {
            match pm.start_advertising(&[svc_uuid], None).await {
                Ok(()) => advertising_started = true,
                Err(err) => {
                    tracing::warn!(?err, "CoreBluetooth GATT 服务端可连接广播启动失败");
                }
            }
        }

        let (notify_tx, notify_rx) = mpsc::channel(queue_capacity);
        let sink_tx = notify_tx.clone();
        let sink_known = known_notify_chars.clone();
        lifetime
            .install_notification_sink(Arc::new(move |notifications| {
                if notifications
                    .iter()
                    .any(|n| !sink_known.contains(&(n.service_uuid, n.characteristic_uuid)))
                {
                    return Err(GattRequestError::NotSupported);
                }
                sink_tx
                    .try_send(notifications)
                    .map_err(|_| GattRequestError::Failed)
            }))
            .map_err(|err| anyhow::anyhow!("安装 GATT 定向通知入口失败: {err:?}"))?;

        let worker = tokio::spawn(run_notification_loop(
            pm.clone(),
            registration,
            lifetime.clone(),
            notify_rx,
        ));

        Ok(Self {
            pm,
            lifetime,
            known_notify_chars,
            notify_tx: Some(notify_tx),
            worker: Some(worker),
            advertising_started,
        })
    }
}

impl GattPeripheralNotifier for MacosGattServer {
    fn supports_connection_target(&self) -> bool {
        true
    }

    fn connection_active(&self, connection: &GattConnectionId) -> bool {
        self.lifetime.connection_endpoint(connection).is_some()
    }

    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        if !self.lifetime.is_active() {
            return Err(GattRequestError::Disconnected);
        }
        if notifications.iter().any(|n| {
            !self
                .known_notify_chars
                .contains(&(n.service_uuid, n.characteristic_uuid))
        }) {
            return Err(GattRequestError::NotSupported);
        }
        let Some(tx) = self.notify_tx.as_ref() else {
            return Err(GattRequestError::Disconnected);
        };
        tx.try_send(notifications)
            .map_err(|_| GattRequestError::Failed)
    }
}

/// 卸下当前服务端注册表并释放全部连接的写队列发送端，促使写消费任务退出。
fn detach_server_registration(pm: &PeripheralManagerContext) {
    let server = pm
        .shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .server
        .take();
    if let Some(reg_arc) = server {
        let retired = {
            let mut reg = reg_arc.lock().unwrap_or_else(|e| e.into_inner());
            reg.clear_centrals()
        };
        drop(retired);
    }
}

impl GattPeripheralSession for MacosGattServer {
    fn deactivate(&self) {
        self.lifetime.invalidate();
    }

    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.lifetime.invalidate();
            self.notify_tx = None;
            if let Some(handle) = self.worker.take() {
                let _ = handle.await;
            }
            if self.advertising_started {
                self.advertising_started = false;
                self.pm.stop_advertising();
            }
            detach_server_registration(&self.pm);
            self.pm.exec_on_queue(|manager| {
                // SAFETY: 当前闭包在外设角色专属 GCD 串行队列内执行，`manager` 有效。
                unsafe { cb_pm_remove_all_services(manager) };
            });
        })
    }
}

impl Drop for MacosGattServer {
    fn drop(&mut self) {
        self.lifetime.invalidate();
        self.notify_tx = None;
        if let Some(handle) = self.worker.take() {
            handle.abort();
        }
        if self.advertising_started {
            self.advertising_started = false;
            self.pm.stop_advertising();
        }
        detach_server_registration(&self.pm);
        self.pm.exec_on_queue(|manager| {
            // SAFETY: 当前闭包在外设角色专属 GCD 串行队列内执行，`manager` 有效。
            unsafe { cb_pm_remove_all_services(manager) };
        });
    }
}
