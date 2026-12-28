//! CoreBluetooth 中心角色管理（`CBCentralManager`）与 BLE 广播扫描会话。

use super::gatt_client::PeripheralLinkState;
use super::objc_util::{
    CB_MANAGER_STATE_RESETTING, CB_MANAGER_STATE_UNKNOWN, CB_PERIPHERAL_STATE_CONNECTED,
    KEY_ADV_LOCAL_NAME, KEY_ADV_MANUFACTURER_DATA, KEY_ADV_SERVICE_DATA, SendObj,
    cb_central_cancel_connection, cb_central_connect_peripheral, cb_central_retrieve_peripheral,
    cb_central_scan_for_peripherals, cb_central_stop_scan, cb_init_central_manager,
    cb_peer_identifier_bytes, cb_set_delegate, cb_state, cbuuid_to_uuid, nsarray_count,
    nsarray_object_at, nsdata_to_vec, nsdict_all_keys, nsdict_object_for_key, nserror_description,
    nsnumber_to_rssi, nsstring, nsstring_to_rust, parse_manufacturer_data,
};
use anyhow::{Result, bail};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use interconnect_core::driver_api::{
    BleAddress, BleAddressKind, BleEndpointScope, BleScanConfig, BleScanFilter, BleScanMode,
    BleScanObservation, BleScanSession, BoxFuture,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// 外设对象缓存上限，防止长时间扫描导致无界增长。
const MAX_CACHED_PERIPHERALS: usize = 128;
/// 未连接且无待连接等待者的缓存外设空闲淘汰时间。
const PERIPHERAL_CACHE_TTL: Duration = Duration::from_secs(300);

struct ActiveScan {
    filter: BleScanFilter,
    observations: mpsc::Sender<BleScanObservation>,
    endpoints: BleEndpointScope,
}

/// 带最近活跃时间的外设缓存条目，用于空闲 TTL 与 LRU 淘汰。
struct CachedPeripheral<P = SendObj> {
    peripheral: P,
    last_seen: Instant,
}

/// 由 `CentralDelegate` 与异步 Rust 调用方共享的中心角色状态。
pub(crate) struct CentralSharedState {
    state_tx: watch::Sender<isize>,
    inner: Mutex<CentralInner>,
}

/// 仅在等待 didConnect 的阶段区分无错误断开与明确的连接失败。
pub(super) enum ConnectEvent {
    Connected,
    Interrupted,
    Failed(String),
}

struct CentralInner<P = SendObj> {
    peripherals: HashMap<[u8; 16], CachedPeripheral<P>>,
    active_scan: Option<ActiveScan>,
    connect_waiters: HashMap<[u8; 16], oneshot::Sender<ConnectEvent>>,
    links: HashMap<[u8; 16], Arc<PeripheralLinkState>>,
}

impl<P> CentralInner<P> {
    fn new() -> Self {
        Self {
            peripherals: HashMap::new(),
            active_scan: None,
            connect_waiters: HashMap::new(),
            links: HashMap::new(),
        }
    }

    /// 判断外设是否正在连接或处于活跃 GATT 链路中；受保护条目绝不可被淘汰。
    fn is_protected(&self, uuid: &[u8; 16]) -> bool {
        self.links.contains_key(uuid) || self.connect_waiters.contains_key(uuid)
    }

    /// 同一外设交接时，上一轮取消的回调可能到达新一轮的建连窗口。
    /// 此时尚未发现服务，交给等待者决定是否重连。已建链的断开始终终止通知流。
    fn disconnected(
        &mut self,
        uuid: &[u8; 16],
        error: Option<&str>,
    ) -> Option<Arc<PeripheralLinkState>> {
        if let Some(waiter) = self.connect_waiters.remove(uuid) {
            if let Some(reason) = error {
                let _ = waiter.send(ConnectEvent::Failed(reason.to_owned()));
            } else {
                let _ = waiter.send(ConnectEvent::Interrupted);
                return None;
            }
        }
        self.links.remove(uuid)
    }

    /// 清理超过空闲 TTL 且未受活跃链路/连接等待保护的缓存条目。
    fn prune_expired_peripherals(&mut self, now: Instant) {
        let Self {
            peripherals,
            links,
            connect_waiters,
            ..
        } = self;
        peripherals.retain(|uuid, entry| {
            links.contains_key(uuid)
                || connect_waiters.contains_key(uuid)
                || now.saturating_duration_since(entry.last_seen) < PERIPHERAL_CACHE_TTL
        });
    }

    /// 写入或刷新外设缓存；先清理过期条目，达到容量上限时按 LRU 淘汰未受保护的条目。
    fn cache_peripheral(&mut self, uuid: [u8; 16], peripheral: P, now: Instant) {
        self.prune_expired_peripherals(now);
        if let Some(existing) = self.peripherals.get_mut(&uuid) {
            existing.peripheral = peripheral;
            existing.last_seen = now;
            return;
        }
        while self.peripherals.len() >= MAX_CACHED_PERIPHERALS {
            let Some(lru_uuid) = self
                .peripherals
                .iter()
                .filter(|(k, _)| !self.is_protected(k))
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| *k)
            else {
                break;
            };
            self.peripherals.remove(&lru_uuid);
        }
        self.peripherals.insert(
            uuid,
            CachedPeripheral {
                peripheral,
                last_seen: now,
            },
        );
    }

    /// 先校验活跃扫描与过滤器，匹配后才签发端点并写入外设缓存。
    fn handle_discovered_peripheral(
        &mut self,
        uuid_bytes: [u8; 16],
        peripheral: P,
        mut obs: BleScanObservation,
        now: Instant,
    ) -> Option<(BleScanObservation, mpsc::Sender<BleScanObservation>)> {
        let tx = {
            let active = self.active_scan.as_ref()?;
            if !active.filter.matches(&obs) {
                return None;
            }
            let endpoint =
                active
                    .endpoints
                    .issue(uuid_bytes.to_vec(), None, BleAddressKind::Unknown);
            obs.endpoint = Some(endpoint);
            active.observations.clone()
        };
        self.cache_peripheral(uuid_bytes, peripheral, now);
        Some((obs, tx))
    }
}

impl CentralSharedState {
    fn new() -> Self {
        let (state_tx, _) = watch::channel(CB_MANAGER_STATE_UNKNOWN);
        Self {
            state_tx,
            inner: Mutex::new(CentralInner::new()),
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Arc<CentralSharedState>]
    struct CentralDelegate;

    impl CentralDelegate {
        #[unsafe(method(centralManagerDidUpdateState:))]
        fn central_manager_did_update_state(&self, central: *mut AnyObject) {
            if central.is_null() {
                return;
            }
            // SAFETY: CoreBluetooth 在中心角色专属 GCD 串行队列回调此方法，`central` 非空有效。
            let state = unsafe { cb_state(central) };
            self.ivars().state_tx.send_if_modified(|current| {
                if *current != state {
                    *current = state;
                    true
                } else {
                    false
                }
            });
            super::notify_shared_adapter_state_if_initialized(state);
        }

        #[unsafe(method(centralManager:didDiscoverPeripheral:advertisementData:RSSI:))]
        fn did_discover_peripheral(
            &self,
            _central: *mut AnyObject,
            peripheral: *mut AnyObject,
            advertisement_data: *mut AnyObject,
            rssi: *mut AnyObject,
        ) {
            if peripheral.is_null() {
                return;
            }
            autoreleasepool(|_| {
                // 先确认存在活跃扫描再解析广播与 retain 外设，避免非扫描期污染缓存。
                {
                    let guard = self
                        .ivars()
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if guard.active_scan.is_none() {
                        return;
                    }
                }

                // SAFETY: `peripheral` 非空且由 CoreBluetooth 在中心角色串行队列回调传入。
                let Some(uuid_bytes) = (unsafe { cb_peer_identifier_bytes(peripheral) }) else {
                    return;
                };

                let mut manufacturer_data = BTreeMap::new();
                let mut service_data = BTreeMap::new();
                let mut local_name = None;

                if !advertisement_data.is_null() {
                    // 解析厂商数据（前 2 字节小端 u16 公司 ID + 载荷）。
                    let mfg_key = nsstring(KEY_ADV_MANUFACTURER_DATA);
                    // SAFETY: `advertisement_data` 为有效 `NSDictionary`，`mfg_key` 为有效 `NSString`。
                    let mfg_obj = unsafe { nsdict_object_for_key(advertisement_data, &*mfg_key) };
                    if !mfg_obj.is_null() {
                        // SAFETY: `kCBAdvDataManufacturerData` 对应值为有效 `NSData`。
                        let raw = unsafe { nsdata_to_vec(mfg_obj) };
                        if let Some((company_id, payload)) = parse_manufacturer_data(&raw) {
                            manufacturer_data.insert(company_id, payload);
                        }
                    }

                    // 解析服务数据字典（CBUUID -> NSData）。
                    let svc_key = nsstring(KEY_ADV_SERVICE_DATA);
                    // SAFETY: `advertisement_data` 为有效 `NSDictionary`，`svc_key` 为有效 `NSString`。
                    let svc_dict = unsafe { nsdict_object_for_key(advertisement_data, &*svc_key) };
                    if !svc_dict.is_null() {
                        // SAFETY: `svc_dict` 为有效 `NSDictionary<CBUUID, NSData>`，且位于 `autoreleasepool` 内。
                        let keys = unsafe { nsdict_all_keys(svc_dict) };
                        // SAFETY: `keys` 为空或有效 `NSArray<CBUUID>`。
                        let count = unsafe { nsarray_count(keys) };
                        for idx in 0..count {
                            // SAFETY: `idx < count`，在数组边界内。
                            let cbuuid = unsafe { nsarray_object_at(keys, idx) };
                            // SAFETY: `cbuuid` 为有效 `CBUUID`，且位于 `autoreleasepool` 内。
                            if let Some(uuid) = unsafe { cbuuid_to_uuid(cbuuid) } {
                                // SAFETY: `svc_dict` 与 `cbuuid` 均有效。
                                let data_obj = unsafe { nsdict_object_for_key(svc_dict, cbuuid) };
                                // SAFETY: `data_obj` 为空或有效 `NSData`。
                                let bytes = unsafe { nsdata_to_vec(data_obj) };
                                service_data.insert(uuid, bytes);
                            }
                        }
                    }

                    // 解析本地名称。
                    let name_key = nsstring(KEY_ADV_LOCAL_NAME);
                    // SAFETY: `advertisement_data` 为有效 `NSDictionary`，`name_key` 为有效 `NSString`。
                    let name_obj = unsafe { nsdict_object_for_key(advertisement_data, &*name_key) };
                    if !name_obj.is_null() {
                        // SAFETY: `name_obj` 为有效 `NSString`，且位于 `autoreleasepool` 内。
                        let parsed_name = unsafe { nsstring_to_rust(name_obj) };
                        local_name = parsed_name.filter(|name| !name.is_empty());
                    }
                }

                // SAFETY: `rssi` 为空或 CoreBluetooth 传入的有效 `NSNumber`。
                let rssi_val = unsafe { nsnumber_to_rssi(rssi) };
                let obs = BleScanObservation {
                    address: BleAddress::default(),
                    endpoint: None,
                    rssi: rssi_val,
                    local_name,
                    manufacturer_data,
                    service_data,
                };

                // SAFETY: `peripheral` 非空有效，按 Get Rule retain 后封装为 `SendObj`。
                let Some(retained_peripheral) = (unsafe { SendObj::retain_ptr(peripheral) }) else {
                    return;
                };

                let dispatched = {
                    let mut guard = self
                        .ivars()
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.handle_discovered_peripheral(
                        uuid_bytes,
                        retained_peripheral,
                        obs,
                        Instant::now(),
                    )
                };

                if let Some((observation, tx)) = dispatched {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        let mfg_ids: Vec<String> = observation
                            .manufacturer_data
                            .iter()
                            .map(|(k, v)| format!("{k:04X}:{}", v.len()))
                            .collect();
                        let svc_data: Vec<String> = observation
                            .service_data
                            .iter()
                            .map(|(u, v)| format!("{}:{}", &u.to_string()[4..8], v.len()))
                            .collect();
                        tracing::debug!(
                            ?mfg_ids,
                            ?svc_data,
                            has_local_name = observation.local_name.is_some(),
                            rssi = observation.rssi,
                            "CoreBluetooth 扫描到匹配广播"
                        );
                    }
                    let _ = tx.try_send(observation);
                }
            });
        }

        #[unsafe(method(centralManager:didConnectPeripheral:))]
        fn did_connect_peripheral(&self, _central: *mut AnyObject, peripheral: *mut AnyObject) {
            if peripheral.is_null() {
                return;
            }
            // SAFETY: `peripheral` 非空且由 CoreBluetooth 在中心角色串行队列回调传入。
            let Some(uuid_bytes) = (unsafe { cb_peer_identifier_bytes(peripheral) }) else {
                return;
            };
            let waiter = self
                .ivars()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .connect_waiters
                .remove(&uuid_bytes);
            if let Some(tx) = waiter {
                let _ = tx.send(ConnectEvent::Connected);
            }
        }

        #[unsafe(method(centralManager:didFailToConnectPeripheral:error:))]
        fn did_fail_to_connect_peripheral(
            &self,
            _central: *mut AnyObject,
            peripheral: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            if peripheral.is_null() {
                return;
            }
            autoreleasepool(|_| {
                // SAFETY: `peripheral` 非空且由 CoreBluetooth 回调传入。
                let Some(uuid_bytes) = (unsafe { cb_peer_identifier_bytes(peripheral) }) else {
                    return;
                };
                // SAFETY: `error` 为空或有效 `NSError`，且位于 `autoreleasepool` 内。
                let desc = unsafe { nserror_description(error) };
                let waiter = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .connect_waiters
                    .remove(&uuid_bytes);
                if let Some(tx) = waiter {
                    let _ = tx.send(ConnectEvent::Failed(desc));
                }
            });
        }

        #[unsafe(method(centralManager:didDisconnectPeripheral:error:))]
        fn did_disconnect_peripheral(
            &self,
            _central: *mut AnyObject,
            peripheral: *mut AnyObject,
            error: *mut AnyObject,
        ) {
            if peripheral.is_null() {
                return;
            }
            autoreleasepool(|_| {
                // SAFETY: `peripheral` 非空且由 CoreBluetooth 回调传入。
                let Some(uuid_bytes) = (unsafe { cb_peer_identifier_bytes(peripheral) }) else {
                    return;
                };
                let reason = if error.is_null() {
                    None
                } else {
                    // SAFETY: `error` 非空有效 `NSError`，且位于 `autoreleasepool` 内。
                    Some(unsafe { nserror_description(error) })
                };
                let link = self
                    .ivars()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .disconnected(&uuid_bytes, reason.as_deref());
                if let Some(link) = link {
                    link.on_disconnected(reason.unwrap_or_else(|| "外设已断开连接".to_owned()));
                }
            });
        }
    }
);

/// 共享的 CoreBluetooth 中心角色上下文，在独立 GCD 串行队列上驱动扫描与 GATT 客户端。
pub(crate) struct CentralContext {
    queue: DispatchRetained<DispatchQueue>,
    manager: SendObj,
    _delegate: SendObj,
    shared: Arc<CentralSharedState>,
}

impl CentralContext {
    /// 创建独立 GCD 串行队列并初始化 `CBCentralManager`（不弹出系统电源提示窗）。
    pub(crate) fn new() -> Result<Arc<Self>> {
        let shared = Arc::new(CentralSharedState::new());
        let queue = DispatchQueue::new("com.xiaomi.interconnect.ble.central", DispatchQueueAttr::SERIAL);

        let (manager, delegate) = autoreleasepool(|_| -> Result<(SendObj, SendObj)> {
            let this = CentralDelegate::alloc().set_ivars(shared.clone());
            // SAFETY: `this` 为已设置 ivars 的有效 `Allocated<CentralDelegate>`，调用父类 `init` 遵循 Create Rule。
            let delegate: Retained<CentralDelegate> = unsafe { msg_send![super(this), init] };
            // SAFETY: `CentralDelegate` 继承自 `NSObject`，可安全向上转型为 `AnyObject`。
            let erased = unsafe { Retained::cast_unchecked(delegate) };
            let delegate_obj = SendObj::new(erased);
            let manager = cb_init_central_manager(&delegate_obj, &queue)?;
            Ok((manager, delegate_obj))
        })?;

        Ok(Arc::new(Self {
            queue,
            manager,
            _delegate: delegate,
            shared,
        }))
    }

    /// O(1) 读取最近一次回调上报的 `CBManagerState`，不触发 XPC 或队列切换。
    pub(crate) fn current_state(&self) -> isize {
        *self.shared.state_tx.borrow()
    }

    /// 订阅 `CBManagerState` 变更通知通道。
    #[allow(dead_code)]
    pub(crate) fn subscribe_state(&self) -> watch::Receiver<isize> {
        self.shared.state_tx.subscribe()
    }

    /// 等待 `CBManagerState` 离开 `Unknown`/`Resetting` 瞬态，超时后返回当前状态。
    pub(crate) async fn wait_for_settled_state(&self, timeout: Duration) -> isize {
        let mut rx = self.shared.state_tx.subscribe();
        let settled = |state: isize| {
            state != CB_MANAGER_STATE_UNKNOWN && state != CB_MANAGER_STATE_RESETTING
        };
        let current = *rx.borrow_and_update();
        if settled(current) {
            return current;
        }
        let _ = tokio::time::timeout(timeout, rx.wait_for(|&s| settled(s))).await;
        let state = *rx.borrow();
        state
    }

    /// 在中心角色专属 GCD 串行队列上同步执行闭包。
    pub(crate) fn exec_on_queue<R: Send>(&self, f: impl FnOnce(&AnyObject) -> R + Send) -> R {
        let manager = self.manager.clone();
        let mut out = None;
        self.queue.exec_sync(|| {
            out = Some(autoreleasepool(|_| f(manager.as_ref())));
        });
        out.expect("GCD 同步队列回调应执行完成")
    }

    /// 在中心角色专属 GCD 串行队列上异步派发闭包，避免在 `Drop` 路径阻塞 Tokio 工作线程。
    pub(crate) fn exec_async_on_queue(&self, f: impl FnOnce(&AnyObject) + Send + 'static) {
        let manager = self.manager.clone();
        self.queue.exec_async(move || {
            autoreleasepool(|_| f(manager.as_ref()));
        });
    }

    /// 从缓存或 `retrievePeripheralsWithIdentifiers:` 查找对应的 `CBPeripheral`。
    pub(crate) fn retrieve_peripheral(&self, uuid_bytes: &[u8; 16]) -> Option<SendObj> {
        {
            let mut guard = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.peripherals.get_mut(uuid_bytes) {
                cached.last_seen = Instant::now();
                return Some(cached.peripheral.clone());
            }
        }
        let target = *uuid_bytes;
        let retrieved = self.exec_on_queue(move |manager| {
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列的 `autoreleasepool` 内执行，`manager` 有效。
            unsafe { cb_central_retrieve_peripheral(manager, &target) }
        });
        if let Some(ref found) = retrieved {
            self.shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cache_peripheral(*uuid_bytes, found.clone(), Instant::now());
        }
        retrieved
    }

    /// 查询指定外设 UUID 当前是否处于 `CBPeripheralStateConnected`。
    pub(crate) fn is_peripheral_connected(&self, uuid_bytes: &[u8; 16]) -> bool {
        let Some(peripheral) = self.retrieve_peripheral(uuid_bytes) else {
            return false;
        };
        self.exec_on_queue(move |_| {
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列内执行，`peripheral` 为已 retain 的有效 `CBPeripheral`。
            let state = unsafe { cb_state(peripheral.as_ref()) };
            state == CB_PERIPHERAL_STATE_CONNECTED
        })
    }

    /// 发起外设物理连接并返回连接结果通知通道。
    pub(super) fn connect_peripheral(
        &self,
        uuid_bytes: [u8; 16],
        peripheral: &SendObj,
        link: Arc<PeripheralLinkState>,
    ) -> oneshot::Receiver<ConnectEvent> {
        let (tx, rx) = oneshot::channel();
        let peripheral = peripheral.clone();
        let shared = self.shared.clone();
        self.exec_on_queue(move |manager| {
            // 状态检查、登记等待者和提交连接与系统回调共用串行队列。
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列内执行，`peripheral` 有效。
            let state = unsafe { cb_state(peripheral.as_ref()) };
            shared.inner.lock().unwrap_or_else(|e| e.into_inner())
                .links.insert(uuid_bytes, link);
            if state == CB_PERIPHERAL_STATE_CONNECTED {
                let _ = tx.send(ConnectEvent::Connected);
                return;
            }
            let old = shared.inner.lock().unwrap_or_else(|e| e.into_inner())
                .connect_waiters.insert(uuid_bytes, tx);
            if let Some(old) = old {
                let _ = old.send(ConnectEvent::Failed("已被新的连接请求取代".to_owned()));
            }
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列内执行，`manager` 与 `peripheral` 均有效。
            unsafe { cb_central_connect_peripheral(manager, peripheral.as_ref()) };
        });
        rx
    }

    /// 移除指定外设的待连接等待者（若存在）。
    pub(crate) fn remove_connect_waiter(&self, uuid_bytes: &[u8; 16]) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connect_waiters
            .remove(uuid_bytes);
    }

    /// 取消或断开指定外设的物理连接。
    pub(crate) fn cancel_peripheral_connection(&self, uuid_bytes: [u8; 16], peripheral: &SendObj) {
        self.remove_connect_waiter(&uuid_bytes);
        let peripheral = peripheral.clone();
        self.exec_on_queue(move |manager| {
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列内执行，`manager` 与 `peripheral` 均有效。
            unsafe { cb_central_cancel_connection(manager, peripheral.as_ref()) };
        });
    }

    /// 注销 GATT 客户端链路状态（仅当映射中仍是同一链路实例时移除）。
    pub(crate) fn unregister_link(&self, uuid_bytes: [u8; 16], state: &Arc<PeripheralLinkState>) {
        let mut guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.links.get(&uuid_bytes) {
            if Arc::ptr_eq(existing, state) {
                guard.links.remove(&uuid_bytes);
            }
        }
    }
}

impl Drop for CentralContext {
    fn drop(&mut self) {
        // 析构前在中心角色专属串行队列内先摘除委托，消除销毁窗口期的回调竞态。
        let manager = self.manager.clone();
        self.queue.exec_sync(move || {
            autoreleasepool(|_| {
                // SAFETY: 当前闭包在中心角色专属 GCD 串行队列的 `autoreleasepool` 内执行，`manager` 有效。
                unsafe { cb_set_delegate(manager.as_ref(), None) };
            });
        });
    }
}

/// 正在运行的 macOS CoreBluetooth 扫描会话。
pub(crate) struct MacosBleScanSession {
    central: Arc<CentralContext>,
    stopped: bool,
}

impl MacosBleScanSession {
    /// 启动 CoreBluetooth 扫描并向 `config.observations` 发送匹配的广播观察。
    pub(crate) fn start(
        central: Arc<CentralContext>,
        endpoints: BleEndpointScope,
        config: BleScanConfig,
    ) -> Result<Self> {
        {
            let mut guard = central
                .shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.active_scan.is_some() {
                bail!("CoreBluetooth 扫描会话已在运行");
            }
            guard.prune_expired_peripherals(Instant::now());
            guard.active_scan = Some(ActiveScan {
                filter: config.filter,
                observations: config.observations,
                endpoints,
            });
        }
        let allow_duplicates = !matches!(config.mode, BleScanMode::LowPower);
        central.exec_on_queue(move |manager| {
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列的 `autoreleasepool` 内执行，`manager` 有效。
            unsafe { cb_central_scan_for_peripherals(manager, allow_duplicates) };
        });
        Ok(Self {
            central,
            stopped: false,
        })
    }

    fn stop_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        {
            let mut guard = self
                .central
                .shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.active_scan = None;
            guard.prune_expired_peripherals(Instant::now());
        }
        self.central.exec_on_queue(|manager| {
            // SAFETY: 当前闭包在中心角色专属 GCD 串行队列内执行，`manager` 有效。
            unsafe { cb_central_stop_scan(manager) };
        });
    }
}

impl BleScanSession for MacosBleScanSession {
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.stop_inner();
        })
    }
}

impl Drop for MacosBleScanSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_uuid(index: u32) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[12..16].copy_from_slice(&index.to_be_bytes());
        bytes
    }

    #[test]
    fn clean_disconnect_only_preserves_a_link_during_connect() {
        let mut inner = CentralInner::<u32>::new();
        let id = make_uuid(3);
        let link = PeripheralLinkState::new();
        inner.links.insert(id, link.clone());
        let (tx, mut rx) = oneshot::channel();
        inner.connect_waiters.insert(id, tx);
        assert!(inner.disconnected(&id, None).is_none());
        assert!(matches!(rx.try_recv(), Ok(ConnectEvent::Interrupted)));
        assert!(Arc::ptr_eq(&inner.disconnected(&id, None).unwrap(), &link));
        assert!(!inner.is_protected(&id));

        inner.links.insert(id, link.clone());
        let (tx, mut rx) = oneshot::channel();
        inner.connect_waiters.insert(id, tx);
        assert!(Arc::ptr_eq(&inner.disconnected(&id, Some("失败")).unwrap(), &link));
        assert!(matches!(rx.try_recv(), Ok(ConnectEvent::Failed(_))));
        assert!(!inner.is_protected(&id));
    }

    fn make_obs_with_mfg(company_id: u16) -> BleScanObservation {
        let mut manufacturer_data = BTreeMap::new();
        manufacturer_data.insert(company_id, vec![0x01, 0x02]);
        BleScanObservation {
            manufacturer_data,
            ..Default::default()
        }
    }

    #[test]
    fn filter_before_cache_rejects_inactive_and_unmatched_peripherals() {
        let mut inner = CentralInner::<u32>::new();
        let now = Instant::now();

        // 无活跃扫描时不写入缓存。
        let res = inner.handle_discovered_peripheral(make_uuid(1), 1, make_obs_with_mfg(0x1234), now);
        assert!(res.is_none());
        assert!(inner.peripherals.is_empty());

        // 启动带厂商 ID 过滤的扫描：不匹配的广播不得写入缓存，匹配的才写入。
        let (tx, _rx) = mpsc::channel(8);
        inner.active_scan = Some(ActiveScan {
            filter: BleScanFilter {
                manufacturer_ids: vec![0x1234],
                service_uuids: Vec::new(),
            },
            observations: tx,
            endpoints: BleEndpointScope::default(),
        });

        let unmatched =
            inner.handle_discovered_peripheral(make_uuid(2), 2, make_obs_with_mfg(0x9999), now);
        assert!(unmatched.is_none());
        assert!(inner.peripherals.is_empty());

        let matched =
            inner.handle_discovered_peripheral(make_uuid(3), 3, make_obs_with_mfg(0x1234), now);
        let (obs, _) = matched.expect("匹配过滤器的广播应返回观察结果");
        assert!(obs.endpoint.is_some());
        assert_eq!(inner.peripherals.len(), 1);
        assert!(inner.peripherals.contains_key(&make_uuid(3)));
    }

    #[test]
    fn peripheral_cache_evicts_lru_and_protects_links_and_waiters() {
        let mut inner = CentralInner::<u32>::new();
        let base = Instant::now();

        // 0 号由活跃链路保护，1 号由待连接等待者保护，2 号是最旧的非保护条目。
        let link_uuid = make_uuid(0);
        let waiter_uuid = make_uuid(1);
        let oldest_unprotected = make_uuid(2);

        inner.links.insert(link_uuid, PeripheralLinkState::new());
        let (tx, _rx) = oneshot::channel();
        inner.connect_waiters.insert(waiter_uuid, tx);

        for i in 0..MAX_CACHED_PERIPHERALS as u32 {
            inner.cache_peripheral(make_uuid(i), i, base + Duration::from_millis(i as u64));
        }
        assert_eq!(inner.peripherals.len(), MAX_CACHED_PERIPHERALS);

        // 插入第 129 个条目时，应淘汰 2 号（最旧未受保护），保留 0 号和 1 号。
        let new_uuid = make_uuid(1000);
        inner.cache_peripheral(
            new_uuid,
            1000,
            base + Duration::from_secs(1),
        );
        assert_eq!(inner.peripherals.len(), MAX_CACHED_PERIPHERALS);
        assert!(inner.peripherals.contains_key(&link_uuid));
        assert!(inner.peripherals.contains_key(&waiter_uuid));
        assert!(!inner.peripherals.contains_key(&oldest_unprotected));
        assert!(inner.peripherals.contains_key(&new_uuid));

        // 超过空闲 TTL 后清理：未受保护条目全部清除，活跃链路与待连接等待者仍保留。
        inner.prune_expired_peripherals(base + PERIPHERAL_CACHE_TTL + Duration::from_secs(2));
        assert_eq!(inner.peripherals.len(), 2);
        assert!(inner.peripherals.contains_key(&link_uuid));
        assert!(inner.peripherals.contains_key(&waiter_uuid));
    }
}
