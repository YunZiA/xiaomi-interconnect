//! CoreBluetooth GATT 客户端链路：外设连接、服务/特征发现、分片写入与通知订阅。

use super::objc_util::{
    CB_CHARACTERISTIC_WRITE_WITH_RESPONSE, CB_CHARACTERISTIC_WRITE_WITHOUT_RESPONSE, SendObj,
    cbuuid_from_uuid, cbuuid_to_uuid, nsarray_from_objects, nsdata_from_bytes, nsdata_to_vec,
    nserror_description,
};
use super::scanner::CentralContext;
use anyhow::{Context, Result, bail};
use interconnect_core::driver_api::{
    BleEndpoint, BleEndpointScope, BlePeerPolicy, BoxFuture, ConnectionAdmission,
    GattClientProfile, GattConnection, GattLink, GattNotifications,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use std::collections::HashMap;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const GATT_OP_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_ATT_PAYLOAD: usize = 20;

/// 单个外设 GATT 链路与 `PeripheralDelegate` 共享的异步等待及通知通道状态。
pub(crate) struct PeripheralLinkState {
    invalidated: AtomicBool,
    inner: Mutex<LinkStateInner>,
}

struct LinkStateInner {
    services_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    chars_waiters: HashMap<Uuid, oneshot::Sender<std::result::Result<(), String>>>,
    write_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    write_ready_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    notify_state_waiter: Option<oneshot::Sender<std::result::Result<(), String>>>,
    notify_tx: Option<mpsc::Sender<Vec<u8>>>,
}

impl PeripheralLinkState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            invalidated: AtomicBool::new(false),
            inner: Mutex::new(LinkStateInner {
                services_waiter: None,
                chars_waiters: HashMap::new(),
                write_waiter: None,
                write_ready_waiter: None,
                notify_state_waiter: None,
                notify_tx: None,
            }),
        })
    }

    fn is_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    /// 外设断开或主动失效时唤醒全部等待中的操作并关闭通知通道。
    pub(crate) fn on_disconnected(&self, reason: String) {
        self.invalidated.store(true, Ordering::Release);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.services_waiter.take() {
            let _ = tx.send(Err(reason.clone()));
        }
        for (_, tx) in guard.chars_waiters.drain() {
            let _ = tx.send(Err(reason.clone()));
        }
        if let Some(tx) = guard.write_waiter.take() {
            let _ = tx.send(Err(reason.clone()));
        }
        if let Some(tx) = guard.write_ready_waiter.take() {
            let _ = tx.send(Err(reason.clone()));
        }
        if let Some(tx) = guard.notify_state_waiter.take() {
            let _ = tx.send(Err(reason));
        }
        guard.notify_tx = None;
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Arc<PeripheralLinkState>]
    struct PeripheralDelegate;

    impl PeripheralDelegate {
        #[unsafe(method(peripheral:didDiscoverServices:))]
        fn did_discover_services(&self, _peripheral: *mut AnyObject, error: *mut AnyObject) {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .services_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheral:didDiscoverCharacteristicsForService:error:))]
        fn did_discover_characteristics(
            &self,
            _peripheral: *mut AnyObject,
            service: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            if service.is_null() {
                return;
            }
            let cbuuid: *const AnyObject = unsafe { msg_send![service, UUID] };
            let Some(service_uuid) = (unsafe { cbuuid_to_uuid(cbuuid) }) else {
                return;
            };
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .chars_waiters
                .remove(&service_uuid);
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheral:didWriteValueForCharacteristic:error:))]
        fn did_write_value(
            &self,
            _peripheral: *mut AnyObject,
            _characteristic: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheralIsReadyToSendWriteWithoutResponse:))]
        fn is_ready_to_send_write_without_response(&self, _peripheral: *mut AnyObject) {
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_ready_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(Ok(()));
            }
        }

        #[unsafe(method(peripheral:didUpdateNotificationStateForCharacteristic:error:))]
        fn did_update_notification_state(
            &self,
            _peripheral: *mut AnyObject,
            _characteristic: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { nserror_description(error) })
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .notify_state_waiter
                .take();
            if let Some(tx) = waiter {
                let _ = tx.send(result);
            }
        }

        #[unsafe(method(peripheral:didUpdateValueForCharacteristic:error:))]
        fn did_update_value(
            &self,
            _peripheral: *mut AnyObject,
            characteristic: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            if !error.is_null() || characteristic.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let value: *const AnyObject = unsafe { msg_send![characteristic, value] };
                if value.is_null() {
                    return;
                }
                let bytes = unsafe { nsdata_to_vec(value) };
                let tx = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .notify_tx
                    .clone();
                if let Some(tx) = tx {
                    let _ = tx.try_send(bytes);
                }
            });
        }
    }
);

/// 按有响应与无响应两类写入上限的较小值计算单次分片容量，防止任一路径超出平台 ATT 上限。
fn compute_fragment_capacity(max_with: usize, max_without: usize, requested: usize) -> usize {
    let cap = max_with.min(max_without).max(MIN_ATT_PAYLOAD);
    if requested == 0 {
        cap
    } else {
        cap.min(requested)
    }
}

/// 在中心角色串行 GCD 队列上查询外设当前协商后的有响应/无响应单次最大写入长度（不低于 20 字节）。
fn query_write_limits(central: &Arc<CentralContext>, peripheral: &SendObj) -> (usize, usize) {
    let p = peripheral.clone();
    central.exec_on_queue(move |_| {
        let with_resp: usize = unsafe {
            msg_send![
                p.as_ref(),
                maximumWriteValueLengthForType: CB_CHARACTERISTIC_WRITE_WITH_RESPONSE
            ]
        };
        let without_resp: usize = unsafe {
            msg_send![
                p.as_ref(),
                maximumWriteValueLengthForType: CB_CHARACTERISTIC_WRITE_WITHOUT_RESPONSE
            ]
        };
        (
            with_resp.max(MIN_ATT_PAYLOAD),
            without_resp.max(MIN_ATT_PAYLOAD),
        )
    })
}

/// 已建立的 CoreBluetooth GATT 客户端链路。
pub(crate) struct MacosGattLink {
    central: Arc<CentralContext>,
    uuid_bytes: [u8; 16],
    peripheral: SendObj,
    _delegate: SendObj,
    write_char: SendObj,
    notify_char: SendObj,
    state: Arc<PeripheralLinkState>,
    cleaned_up: AtomicBool,
    max_write_with_response: AtomicUsize,
    max_write_without_response: AtomicUsize,
}

impl MacosGattLink {
    /// 幂等断开物理连接、注销链路并清除外设 delegate，避免对端先断开时残留悬空委托。
    fn disconnect_and_cleanup(&self) {
        if self.cleaned_up.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.on_disconnected("GATT 链路已关闭".to_string());
        self.central.unregister_link(self.uuid_bytes, &self.state);
        let peripheral = self.peripheral.clone();
        self.central.exec_on_queue(move |_| {
            let nil: *const AnyObject = ptr::null();
            let _: () = unsafe { msg_send![peripheral.as_ref(), setDelegate: nil] };
        });
        self.central
            .cancel_peripheral_connection(self.uuid_bytes, &self.peripheral);
    }
}

impl GattLink for MacosGattLink {
    fn frame_payload_capacity(&self, requested: usize, overhead: usize) -> usize {
        self.fragment_capacity(requested).saturating_sub(overhead)
    }

    fn fragment_capacity(&self, requested: usize) -> usize {
        compute_fragment_capacity(
            self.max_write_with_response.load(Ordering::Acquire),
            self.max_write_without_response.load(Ordering::Acquire),
            requested,
        )
    }

    fn invalidate(&self) {
        self.disconnect_and_cleanup();
    }

    fn write_fragment<'a>(
        &'a self,
        chunk: &'a [u8],
        with_response: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.state.is_invalidated() {
                bail!("GATT 链路已失效");
            }
            let payload = chunk.to_vec();
            let peripheral = self.peripheral.clone();
            let write_char = self.write_char.clone();
            if with_response {
                let (tx, rx) = oneshot::channel();
                {
                    let mut guard = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if self.state.is_invalidated() {
                        bail!("GATT 链路已失效");
                    }
                    guard.write_waiter = Some(tx);
                }
                self.central.exec_on_queue(move |_| {
                    let data = nsdata_from_bytes(&payload);
                    let _: () = unsafe {
                        msg_send![
                            peripheral.as_ref(),
                            writeValue: &*data,
                            forCharacteristic: write_char.as_ref(),
                            type: CB_CHARACTERISTIC_WRITE_WITH_RESPONSE
                        ]
                    };
                });
                match tokio::time::timeout(GATT_OP_TIMEOUT, rx).await {
                    Ok(Ok(Ok(()))) => Ok(()),
                    Ok(Ok(Err(err))) => bail!("CoreBluetooth GATT 写入失败: {err}"),
                    Ok(Err(_)) => bail!("CoreBluetooth GATT 写入等待通道已关闭"),
                    Err(_) => bail!("CoreBluetooth GATT 写入超时"),
                }
            } else {
                enum WithoutResponseStep {
                    Sent,
                    WaitReady,
                    Invalidated,
                }

                let deadline = tokio::time::Instant::now() + GATT_OP_TIMEOUT;
                loop {
                    if self.state.is_invalidated() {
                        bail!("GATT 链路已失效");
                    }
                    // 先在锁内安装就绪唤醒通道并立即释放锁，避免持锁调用 exec_on_queue 与 GCD 回调死锁。
                    let (tx, rx) = oneshot::channel();
                    {
                        let mut guard = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if self.state.is_invalidated() {
                            bail!("GATT 链路已失效");
                        }
                        guard.write_ready_waiter = Some(tx);
                    }

                    let p = peripheral.clone();
                    let ch = write_char.clone();
                    let st = self.state.clone();
                    let data_bytes = payload.clone();
                    let step = self.central.exec_on_queue(move |_| {
                        if st.is_invalidated() {
                            return WithoutResponseStep::Invalidated;
                        }
                        let can_send: Bool =
                            unsafe { msg_send![p.as_ref(), canSendWriteWithoutResponse] };
                        if can_send.as_bool() {
                            let data = nsdata_from_bytes(&data_bytes);
                            let _: () = unsafe {
                                msg_send![
                                    p.as_ref(),
                                    writeValue: &*data,
                                    forCharacteristic: ch.as_ref(),
                                    type: CB_CHARACTERISTIC_WRITE_WITHOUT_RESPONSE
                                ]
                            };
                            WithoutResponseStep::Sent
                        } else {
                            WithoutResponseStep::WaitReady
                        }
                    });

                    match step {
                        WithoutResponseStep::Sent => {
                            self.state
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .write_ready_waiter = None;
                            return Ok(());
                        }
                        WithoutResponseStep::Invalidated => {
                            self.state
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .write_ready_waiter = None;
                            bail!("GATT 链路已失效");
                        }
                        WithoutResponseStep::WaitReady => {
                            match tokio::time::timeout_at(deadline, rx).await {
                                Ok(Ok(Ok(()))) => continue,
                                Ok(Ok(Err(err))) => bail!("CoreBluetooth GATT 写入失败: {err}"),
                                Ok(Err(_)) => bail!("CoreBluetooth GATT 写入等待通道已关闭"),
                                Err(_) => {
                                    self.state
                                        .inner
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .write_ready_waiter = None;
                                    bail!("CoreBluetooth GATT 写入超时");
                                }
                            }
                        }
                    }
                }
            }
        })
    }

    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
        Box::pin(async move {
            if self.state.is_invalidated() {
                bail!("GATT 链路已失效");
            }
            let (notify_tx, notify_rx) = mpsc::channel(64);
            let (state_tx, state_rx) = oneshot::channel();
            {
                let mut guard = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.notify_tx.is_some() {
                    bail!("当前 GATT 链路已订阅通知");
                }
                guard.notify_tx = Some(notify_tx);
                guard.notify_state_waiter = Some(state_tx);
            }
            let peripheral = self.peripheral.clone();
            let notify_char = self.notify_char.clone();
            self.central.exec_on_queue(move |_| {
                let _: () = unsafe {
                    msg_send![
                        peripheral.as_ref(),
                        setNotifyValue: Bool::YES,
                        forCharacteristic: notify_char.as_ref()
                    ]
                };
            });
            match tokio::time::timeout(GATT_OP_TIMEOUT, state_rx).await {
                Ok(Ok(Ok(()))) => {
                    // 部分外设在订阅 CCCD 前后才完成 ATT MTU 协商，订阅成功后重查并刷新写入上限。
                    let (new_with, new_without) =
                        query_write_limits(&self.central, &self.peripheral);
                    let old_with = self
                        .max_write_with_response
                        .swap(new_with, Ordering::Release);
                    let old_without = self
                        .max_write_without_response
                        .swap(new_without, Ordering::Release);
                    if new_with > old_with || new_without > old_without {
                        tracing::debug!(
                            old_with,
                            new_with,
                            old_without,
                            new_without,
                            "CoreBluetooth GATT 订阅后写入容量已提升"
                        );
                    }
                    Ok(GattNotifications::new(notify_rx, None))
                }
                Ok(Ok(Err(err))) => {
                    self.state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .notify_tx = None;
                    bail!("CoreBluetooth 开启通知失败: {err}")
                }
                Ok(Err(_)) => {
                    self.state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .notify_tx = None;
                    bail!("CoreBluetooth 开启通知等待通道已关闭")
                }
                Err(_) => {
                    self.state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .notify_tx = None;
                    bail!("CoreBluetooth 开启通知超时")
                }
            }
        })
    }

    fn close(self: Box<Self>) {
        self.disconnect_and_cleanup();
    }
}

impl Drop for MacosGattLink {
    fn drop(&mut self) {
        self.disconnect_and_cleanup();
    }
}

/// 抽象连接守卫的清理操作，便于在离线单元测试中验证取消安全行为。
trait ConnectCleanupOps {
    type Peripheral: Clone + Send + 'static;

    fn unregister_link(&self, uuid_bytes: [u8; 16], state: &Arc<PeripheralLinkState>);
    fn remove_connect_waiter(&self, uuid_bytes: &[u8; 16]);
    fn cancel_pending_async(&self, peripheral: Self::Peripheral);
}

impl ConnectCleanupOps for Arc<CentralContext> {
    type Peripheral = SendObj;

    fn unregister_link(&self, uuid_bytes: [u8; 16], state: &Arc<PeripheralLinkState>) {
        CentralContext::unregister_link(self, uuid_bytes, state);
    }

    fn remove_connect_waiter(&self, uuid_bytes: &[u8; 16]) {
        CentralContext::remove_connect_waiter(self, uuid_bytes);
    }

    fn cancel_pending_async(&self, peripheral: SendObj) {
        self.exec_async_on_queue(move |manager| {
            let nil: *const AnyObject = ptr::null();
            let _: () = unsafe { msg_send![peripheral.as_ref(), setDelegate: nil] };
            let _: () =
                unsafe { msg_send![manager, cancelPeripheralConnection: peripheral.as_ref()] };
        });
    }
}

/// 连接与服务发现阶段的取消安全守卫。
///
/// 当异步任务提前取消或任意阶段出错返回时，在 `Drop` 中同步清理状态/注册表，
/// 并通过异步 GCD 派发清除外设 delegate 及取消物理连接，避免阻塞 Tokio 工作线程。
struct PendingConnectGuard<C: ConnectCleanupOps = Arc<CentralContext>> {
    central: C,
    uuid_bytes: [u8; 16],
    peripheral: C::Peripheral,
    state: Arc<PeripheralLinkState>,
    armed: bool,
}

impl<C: ConnectCleanupOps> PendingConnectGuard<C> {
    fn new(
        central: C,
        uuid_bytes: [u8; 16],
        peripheral: C::Peripheral,
        state: Arc<PeripheralLinkState>,
    ) -> Self {
        Self {
            central,
            uuid_bytes,
            peripheral,
            state,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<C: ConnectCleanupOps> Drop for PendingConnectGuard<C> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.state.on_disconnected("连接中止".to_string());
        self.central.unregister_link(self.uuid_bytes, &self.state);
        self.central.remove_connect_waiter(&self.uuid_bytes);
        self.central.cancel_pending_async(self.peripheral.clone());
    }
}

/// 连接目标 `BleEndpoint`，发现匹配的 GATT 服务/特征并构造 [`GattConnection`]。
pub(crate) async fn open_gatt_link(
    central: &Arc<CentralContext>,
    endpoints: &BleEndpointScope,
    endpoint: BleEndpoint,
    admission: ConnectionAdmission<'_>,
    policy: &dyn BlePeerPolicy,
) -> Result<GattConnection> {
    anyhow::ensure!(admission(), "BLE 候选端点在连接前已失效");
    let raw_id = endpoints
        .native_id(&endpoint)
        .ok_or_else(|| anyhow::anyhow!("BLE 端点不属于当前 macOS CoreBluetooth 驱动"))?;
    let uuid_bytes: [u8; 16] = raw_id
        .try_into()
        .map_err(|_| anyhow::anyhow!("BLE 端点原生标识长度无效"))?;
    let peripheral = central
        .retrieve_peripheral(&uuid_bytes)
        .context("未在 CoreBluetooth 缓存或系统中找到目标外设")?;

    let state = PeripheralLinkState::new();
    let delegate_obj = autoreleasepool(|_| {
        let this = PeripheralDelegate::alloc().set_ivars(state.clone());
        let delegate: Retained<PeripheralDelegate> = unsafe { msg_send![super(this), init] };
        SendObj::new(unsafe { Retained::cast_unchecked(delegate) })
    });

    central.register_link(uuid_bytes, state.clone());
    {
        let p = peripheral.clone();
        let d = delegate_obj.clone();
        central.exec_on_queue(move |_| {
            let _: () = unsafe { msg_send![p.as_ref(), setDelegate: d.as_ref()] };
        });
    }

    // 使用取消安全守卫确保任意阶段失败、准入撤销或 Future 被取消时自动清理委托与连接。
    let mut guard =
        PendingConnectGuard::new(central.clone(), uuid_bytes, peripheral.clone(), state.clone());

    // 1. 发起物理连接
    if !central.is_peripheral_connected(&uuid_bytes) {
        let rx = central.connect_peripheral(uuid_bytes, &peripheral);
        match wait_with_admission(rx, CONNECT_TIMEOUT, admission).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                bail!("CoreBluetooth 连接外设失败: {err}");
            }
            Err(err) => {
                return Err(err);
            }
        }
    }

    if !admission() {
        bail!("BLE 连接后准入已撤销");
    }

    // 2. 发现候选 GATT 服务
    let profiles = policy.gatt_profiles();
    if profiles.is_empty() {
        bail!("未提供任何候选 GATT 特征组");
    }
    let service_uuids: Vec<Uuid> = profiles.iter().map(|p| p.service_uuid).collect();
    let (svc_tx, svc_rx) = oneshot::channel();
    state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services_waiter = Some(svc_tx);
    {
        let p = peripheral.clone();
        let uuids = service_uuids.clone();
        central.exec_on_queue(move |_| {
            let cbuuids: Vec<Retained<AnyObject>> =
                uuids.iter().map(|u| cbuuid_from_uuid(*u)).collect();
            let refs: Vec<&AnyObject> = cbuuids.iter().map(|u| &**u).collect();
            let array = nsarray_from_objects(&refs);
            let _: () = unsafe { msg_send![p.as_ref(), discoverServices: &*array] };
        });
    }
    match wait_with_admission(svc_rx, GATT_OP_TIMEOUT, admission).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            bail!("CoreBluetooth 发现服务失败: {err}");
        }
        Err(err) => {
            return Err(err);
        }
    }

    // 3. 按策略优先级依次匹配服务与写/通知特征
    let matched = match discover_matching_profile(central, &peripheral, &state, profiles, admission)
        .await
    {
        Ok(Some(m)) => m,
        Ok(None) => {
            bail!("未在外设上找到匹配的 GATT 特征组");
        }
        Err(err) => {
            return Err(err);
        }
    };

    if !admission() {
        bail!("BLE 发现特征后准入已撤销");
    }

    // 4. 查询当前连接支持的单次最大写入长度
    let (max_with, max_without) = query_write_limits(central, &peripheral);

    let (profile_index, write_char, notify_char) = matched;
    tracing::debug!(
        profile_index,
        max_with,
        max_without,
        "CoreBluetooth GATT 链路已就绪"
    );
    // 仅在即将移交所有权给 MacosGattLink 前解除守卫。
    guard.disarm();
    let link = MacosGattLink {
        central: central.clone(),
        uuid_bytes,
        peripheral,
        _delegate: delegate_obj,
        write_char,
        notify_char,
        state,
        cleaned_up: AtomicBool::new(false),
        max_write_with_response: AtomicUsize::new(max_with),
        max_write_without_response: AtomicUsize::new(max_without),
    };

    Ok(GattConnection {
        endpoint,
        profile_index,
        link: Box::new(link),
    })
}

async fn discover_matching_profile(
    central: &Arc<CentralContext>,
    peripheral: &SendObj,
    state: &Arc<PeripheralLinkState>,
    profiles: &[GattClientProfile],
    admission: ConnectionAdmission<'_>,
) -> Result<Option<(usize, SendObj, SendObj)>> {
    // 提取外设上所有已发现服务的 (Uuid, SendObj)
    let discovered_services: HashMap<Uuid, SendObj> = {
        let p = peripheral.clone();
        central.exec_on_queue(move |_| {
            let mut map = HashMap::new();
            let services: *const AnyObject = unsafe { msg_send![p.as_ref(), services] };
            if services.is_null() {
                return map;
            }
            let count: usize = unsafe { msg_send![services, count] };
            for idx in 0..count {
                let svc: *mut AnyObject = unsafe { msg_send![services, objectAtIndex: idx] };
                if svc.is_null() {
                    continue;
                }
                let cbuuid: *const AnyObject = unsafe { msg_send![svc, UUID] };
                if let (Some(uuid), Some(obj)) =
                    (unsafe { cbuuid_to_uuid(cbuuid) }, unsafe { SendObj::retain_ptr(svc) })
                {
                    map.insert(uuid, obj);
                }
            }
            map
        })
    };

    for (index, profile) in profiles.iter().enumerate() {
        anyhow::ensure!(admission(), "BLE 特征发现期间准入已撤销");
        let Some(service_obj) = discovered_services.get(&profile.service_uuid).cloned() else {
            continue;
        };

        let (tx, rx) = oneshot::channel();
        state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chars_waiters
            .insert(profile.service_uuid, tx);
        {
            let p = peripheral.clone();
            let svc = service_obj.clone();
            let write_uuid = profile.write_uuid;
            let notify_uuid = profile.notify_uuid;
            central.exec_on_queue(move |_| {
                let w = cbuuid_from_uuid(write_uuid);
                let n = cbuuid_from_uuid(notify_uuid);
                let arr = nsarray_from_objects(&[&*w, &*n]);
                let _: () = unsafe {
                    msg_send![p.as_ref(), discoverCharacteristics: &*arr, forService: svc.as_ref()]
                };
            });
        }
        match wait_with_admission(rx, GATT_OP_TIMEOUT, admission).await? {
            Ok(()) => {}
            Err(_) => continue,
        }

        let pair = {
            let svc = service_obj.clone();
            let write_uuid = profile.write_uuid;
            let notify_uuid = profile.notify_uuid;
            central.exec_on_queue(move |_| {
                let chars: *const AnyObject = unsafe { msg_send![svc.as_ref(), characteristics] };
                if chars.is_null() {
                    return None;
                }
                let count: usize = unsafe { msg_send![chars, count] };
                let mut write_obj = None;
                let mut notify_obj = None;
                for idx in 0..count {
                    let ch: *mut AnyObject = unsafe { msg_send![chars, objectAtIndex: idx] };
                    if ch.is_null() {
                        continue;
                    }
                    let cbuuid: *const AnyObject = unsafe { msg_send![ch, UUID] };
                    let Some(uuid) = (unsafe { cbuuid_to_uuid(cbuuid) }) else {
                        continue;
                    };
                    if uuid == write_uuid {
                        write_obj = unsafe { SendObj::retain_ptr(ch) };
                    }
                    if uuid == notify_uuid {
                        notify_obj = unsafe { SendObj::retain_ptr(ch) };
                    }
                }
                match (write_obj, notify_obj) {
                    (Some(w), Some(n)) => Some((w, n)),
                    _ => None,
                }
            })
        };

        if let Some((write_char, notify_char)) = pair {
            return Ok(Some((index, write_char, notify_char)));
        }
    }
    Ok(None)
}

/// 等待 CoreBluetooth 异步回调，同时周期性检查 `admission()` 并在撤销或超时时立即退出。
async fn wait_with_admission<T>(
    mut rx: oneshot::Receiver<T>,
    timeout: Duration,
    admission: ConnectionAdmission<'_>,
) -> Result<T> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if !admission() {
            bail!("BLE 连接准入已撤销");
        }
        tokio::select! {
            biased;
            res = &mut rx => {
                return res.map_err(|_| anyhow::anyhow!("CoreBluetooth 回调通道提前关闭"));
            }
            _ = tokio::time::sleep_until(deadline) => {
                bail!("CoreBluetooth 操作超时");
            }
            _ = tick.tick() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_capacity_uses_min_of_write_modes_and_respects_bounds() {
        assert_eq!(compute_fragment_capacity(512, 182, 400), 182);
        assert_eq!(compute_fragment_capacity(512, 20, 400), 20);
        assert_eq!(compute_fragment_capacity(512, 182, 0), 182);
        assert_eq!(compute_fragment_capacity(512, 182, 100), 100);
        assert_eq!(compute_fragment_capacity(10, 10, 400), 20);
        let payload = compute_fragment_capacity(512, 182, 400).saturating_sub(8);
        assert_eq!(payload, 174);
        assert!(payload + 8 <= 182);

        // 模拟 ATT MTU 协商后由 20 提升到 244：分片容量与帧载荷容量同步提升。
        let before_frag = compute_fragment_capacity(512, 20, 400);
        let after_frag = compute_fragment_capacity(512, 244, 400);
        assert_eq!(before_frag, 20);
        assert_eq!(after_frag, 244);
        let overhead = 8;
        assert_eq!(before_frag.saturating_sub(overhead), 12);
        assert_eq!(after_frag.saturating_sub(overhead), 236);
        assert!(after_frag.saturating_sub(overhead) > before_frag.saturating_sub(overhead));
    }

    #[derive(Clone, Default)]
    struct MockCleanupOps {
        unregistered: Arc<Mutex<Vec<[u8; 16]>>>,
        removed_waiters: Arc<Mutex<Vec<[u8; 16]>>>,
        canceled_peripherals: Arc<Mutex<Vec<u32>>>,
    }

    impl ConnectCleanupOps for MockCleanupOps {
        type Peripheral = u32;

        fn unregister_link(&self, uuid_bytes: [u8; 16], _state: &Arc<PeripheralLinkState>) {
            self.unregistered.lock().unwrap().push(uuid_bytes);
        }

        fn remove_connect_waiter(&self, uuid_bytes: &[u8; 16]) {
            self.removed_waiters.lock().unwrap().push(*uuid_bytes);
        }

        fn cancel_pending_async(&self, peripheral: u32) {
            self.canceled_peripherals.lock().unwrap().push(peripheral);
        }
    }

    #[test]
    fn pending_connect_guard_cleans_up_when_armed_and_skips_when_disarmed() {
        let uuid = [0x42u8; 16];

        // 1. 处于 armed 状态释放时，应使链路失效并执行全部清理动作。
        let mock = MockCleanupOps::default();
        let state = PeripheralLinkState::new();
        let (svc_tx, mut svc_rx) = oneshot::channel();
        state.inner.lock().unwrap().services_waiter = Some(svc_tx);
        {
            let _guard = PendingConnectGuard::new(mock.clone(), uuid, 7, state.clone());
        }
        assert!(state.is_invalidated());
        assert_eq!(svc_rx.try_recv().unwrap(), Err("连接中止".to_string()));
        assert_eq!(*mock.unregistered.lock().unwrap(), vec![uuid]);
        assert_eq!(*mock.removed_waiters.lock().unwrap(), vec![uuid]);
        assert_eq!(*mock.canceled_peripherals.lock().unwrap(), vec![7]);

        // 2. 调用 disarm() 后释放，不应触发任何清理或使链路失效。
        let mock_disarmed = MockCleanupOps::default();
        let state_disarmed = PeripheralLinkState::new();
        {
            let mut guard = PendingConnectGuard::new(
                mock_disarmed.clone(),
                uuid,
                9,
                state_disarmed.clone(),
            );
            guard.disarm();
        }
        assert!(!state_disarmed.is_invalidated());
        assert!(mock_disarmed.unregistered.lock().unwrap().is_empty());
        assert!(mock_disarmed.removed_waiters.lock().unwrap().is_empty());
        assert!(mock_disarmed.canceled_peripherals.lock().unwrap().is_empty());
    }
}
