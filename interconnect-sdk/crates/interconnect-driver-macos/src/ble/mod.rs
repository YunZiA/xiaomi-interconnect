//! macOS CoreBluetooth BLE 驱动：统一管理中心角色（扫描/GATT 客户端）与外设角色（广播/GATT 服务端）。

mod advertiser;
mod gatt_client;
mod gatt_server;
mod objc_util;
mod scanner;

use anyhow::{Result, bail};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use interconnect_core::driver_api::{
    BleAdapterInfo, BleAddress, BleAdvConfig, BleAdvertiseSession, BleCapabilities, BleDriver,
    BleEndpoint, BleEndpointScope, BlePeerPolicy, BleScanConfig, BleScanSession, BoxFuture,
    ConnectionAdmission, GattConnection, GattConnector, GattPeripheralSession, GattServiceConfig,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc_util::{
    CB_MANAGER_STATE_POWERED_OFF, CB_MANAGER_STATE_POWERED_ON, CB_MANAGER_STATE_RESETTING,
    CB_MANAGER_STATE_UNAUTHORIZED, CB_MANAGER_STATE_UNKNOWN, CB_MANAGER_STATE_UNSUPPORTED,
    KEY_INIT_SHOW_POWER_ALERT, SendObj, nsdictionary_from_pairs, nsnumber_from_bool, nsstring,
};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{OnceCell, watch};

const ADAPTER_STATE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_STATE_TIMEOUT: Duration = Duration::from_secs(3);

/// 根据 CoreBluetooth `CBManagerState` 实时派生标准适配器诊断信息。
pub(crate) fn adapter_info_from_state(state: isize) -> BleAdapterInfo {
    BleAdapterInfo {
        name: "CoreBluetooth".to_string(),
        address: None,
        powered: state == CB_MANAGER_STATE_POWERED_ON,
        discoverable: false,
        pairable: false,
    }
}

fn is_settled_cb_state(state: isize) -> bool {
    state != CB_MANAGER_STATE_UNKNOWN && state != CB_MANAGER_STATE_RESETTING
}

struct AdapterStateShared {
    raw_state_tx: watch::Sender<isize>,
    info_tx: watch::Sender<BleAdapterInfo>,
}

impl AdapterStateShared {
    /// 先更新已稳定态的 `info_tx`，再发布 `raw_state_tx`，
    /// 确保被 `raw_state_tx` 唤醒的等待者读取 `info_tx` 时永远看到同步后的最新值。
    fn publish_state(&self, state: isize) {
        if is_settled_cb_state(state) {
            let next_info = adapter_info_from_state(state);
            self.info_tx.send_if_modified(|current| {
                if *current != next_info {
                    *current = next_info;
                    true
                } else {
                    false
                }
            });
        }
        self.raw_state_tx.send_if_modified(|current| {
            if *current != state {
                *current = state;
                true
            } else {
                false
            }
        });
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Arc<AdapterStateShared>]
    struct AdapterStateDelegate;

    impl AdapterStateDelegate {
        #[unsafe(method(centralManagerDidUpdateState:))]
        fn central_manager_did_update_state(&self, central: *mut AnyObject) {
            if central.is_null() {
                return;
            }
            let state: isize = unsafe { msg_send![central, state] };
            self.ivars().publish_state(state);
        }
    }
);

/// 进程级只读 CoreBluetooth 状态观察器。
///
/// 仅监听 `centralManagerDidUpdateState:`，不启动扫描、不缓存外设；
/// 整个守护进程生命周期内最多创建 1 次 `CBCentralManager`，彻底消除周期性重建与 XPC 唤醒。
struct AdapterStateObserver {
    queue: DispatchRetained<DispatchQueue>,
    manager: SendObj,
    _delegate: SendObj,
    shared: Arc<AdapterStateShared>,
}

impl AdapterStateObserver {
    fn new() -> Result<Arc<Self>> {
        let (raw_state_tx, _) = watch::channel(CB_MANAGER_STATE_UNKNOWN);
        let (info_tx, _) = watch::channel(adapter_info_from_state(CB_MANAGER_STATE_UNKNOWN));
        let shared = Arc::new(AdapterStateShared {
            raw_state_tx,
            info_tx,
        });
        let queue = DispatchQueue::new(
            "com.xiaomi.interconnect.ble.state-observer",
            DispatchQueueAttr::SERIAL,
        );

        let (manager, delegate) = autoreleasepool(|_| -> Result<(SendObj, SendObj)> {
            let this = AdapterStateDelegate::alloc().set_ivars(shared.clone());
            let delegate: Retained<AdapterStateDelegate> = unsafe { msg_send![super(this), init] };
            let delegate_obj = SendObj::new(unsafe { Retained::cast_unchecked(delegate) });

            let key = nsstring(KEY_INIT_SHOW_POWER_ALERT);
            let value = nsnumber_from_bool(false);
            let options = nsdictionary_from_pairs(&[(&*key, &*value)]);

            let cls = AnyClass::get(c"CBCentralManager")
                .ok_or_else(|| anyhow::anyhow!("CoreBluetooth CBCentralManager 类不可用"))?;
            let manager: Option<Retained<AnyObject>> = unsafe {
                let alloc: *mut AnyObject = msg_send![cls, alloc];
                let raw: *mut AnyObject = msg_send![
                    alloc,
                    initWithDelegate: delegate_obj.as_ref(),
                    queue: &*queue,
                    options: &*options
                ];
                Retained::from_raw(raw)
            };
            let manager =
                manager.ok_or_else(|| anyhow::anyhow!("初始化只读 CBCentralManager 失败"))?;
            Ok((SendObj::new(manager), delegate_obj))
        })?;

        Ok(Arc::new(Self {
            queue,
            manager,
            _delegate: delegate,
            shared,
        }))
    }

    async fn wait_for_settled_info(&self, timeout: Duration) -> BleAdapterInfo {
        let mut rx = self.shared.raw_state_tx.subscribe();
        let current = *rx.borrow_and_update();
        if is_settled_cb_state(current) {
            return adapter_info_from_state(current);
        }
        let _ = tokio::time::timeout(timeout, rx.wait_for(|&s| is_settled_cb_state(s))).await;
        let state = *rx.borrow();
        adapter_info_from_state(state)
    }

    fn subscribe_info(&self) -> watch::Receiver<BleAdapterInfo> {
        self.shared.info_tx.subscribe()
    }

    fn current_settled_info(&self) -> Option<BleAdapterInfo> {
        let state = *self.shared.raw_state_tx.borrow();
        is_settled_cb_state(state).then(|| self.shared.info_tx.borrow().clone())
    }
}

impl Drop for AdapterStateObserver {
    fn drop(&mut self) {
        let manager = self.manager.clone();
        self.queue.exec_sync(move || {
            autoreleasepool(|_| {
                let nil: *const AnyObject = ptr::null();
                let _: () = unsafe { msg_send![manager.as_ref(), setDelegate: nil] };
            });
        });
    }
}

static ADAPTER_STATE_OBSERVER: OnceLock<std::result::Result<Arc<AdapterStateObserver>, String>> =
    OnceLock::new();

fn shared_adapter_state_observer() -> Result<Arc<AdapterStateObserver>> {
    match ADAPTER_STATE_OBSERVER.get_or_init(|| {
        AdapterStateObserver::new().map_err(|err| err.to_string())
    }) {
        Ok(observer) => Ok(Arc::clone(observer)),
        Err(reason) => bail!("{reason}"),
    }
}

/// 当 `MacosBleDriver` 内部的中心角色队列收到状态更新时，同步汇入共享观察器（若已初始化），
/// 消除双 `CBCentralManager` 队列回调时序差导致的旧值读取或漏通知。
pub(crate) fn notify_shared_adapter_state_if_initialized(state: isize) {
    if let Some(Ok(observer)) = ADAPTER_STATE_OBSERVER.get() {
        observer.shared.publish_state(state);
    }
}

/// macOS 本机蓝牙地址探测占位；CoreBluetooth 不向应用暴露本机蓝牙 MAC 地址。
#[derive(Default)]
pub struct LocalBluetoothIdentity;

impl LocalBluetoothIdentity {
    /// macOS 不向应用暴露本机蓝牙硬件地址，固定返回空字符串。
    pub fn address(&self) -> String {
        String::new()
    }
}

/// 返回 macOS CoreBluetooth 平台真实能力边界。
pub(crate) const fn macos_ble_capabilities() -> BleCapabilities {
    BleCapabilities {
        observe: true,
        connect: true,
        serve: true,
        advertise_manufacturer: false,
        advertise_connectable: true,
        extended_advertising: false,
        mtu_hint: Some(512),
    }
}

/// 诊断探测本机 CoreBluetooth 适配器状态，复用进程级只读观察器且不反复重建 `CBCentralManager`。
pub async fn probe_adapter_info() -> Result<BleAdapterInfo> {
    let observer = shared_adapter_state_observer()?;
    Ok(observer.wait_for_settled_info(PROBE_STATE_TIMEOUT).await)
}

/// 订阅本机 CoreBluetooth 适配器状态事件流；无蓝牙开关变化时零唤醒、零 XPC。
pub async fn subscribe_adapter_info() -> Result<(BleAdapterInfo, watch::Receiver<BleAdapterInfo>)> {
    let observer = shared_adapter_state_observer()?;
    // 先订阅再等待稳定态，随后通过 `borrow_and_update()` 取初值，消除两步间状态翻转丢边沿窗口。
    let mut rx = observer.subscribe_info();
    let _ = observer.wait_for_settled_info(PROBE_STATE_TIMEOUT).await;
    let initial = rx.borrow_and_update().clone();
    Ok((initial, rx))
}

/// 基于 Apple CoreBluetooth 的 macOS BLE 硬件驱动。
pub struct MacosBleDriver {
    central: Arc<scanner::CentralContext>,
    peripheral_mgr: OnceCell<Arc<gatt_server::PeripheralManagerContext>>,
    capabilities: BleCapabilities,
    endpoints: BleEndpointScope,
}

impl MacosBleDriver {
    /// 初始化 CoreBluetooth 中心角色并确认本机蓝牙处于已授权且开启状态。
    pub async fn new() -> Result<Self> {
        let central = scanner::CentralContext::new()?;
        let state = central.wait_for_settled_state(ADAPTER_STATE_TIMEOUT).await;
        match state {
            CB_MANAGER_STATE_POWERED_ON => {}
            CB_MANAGER_STATE_UNSUPPORTED => bail!("本机不支持 BLE"),
            CB_MANAGER_STATE_UNAUTHORIZED => bail!("应用未获得 macOS 蓝牙权限"),
            CB_MANAGER_STATE_POWERED_OFF => bail!("蓝牙无线电已关闭"),
            other => bail!("CoreBluetooth 适配器未就绪（state={other}）"),
        }
        Ok(Self {
            central,
            peripheral_mgr: OnceCell::new(),
            capabilities: macos_ble_capabilities(),
            endpoints: BleEndpointScope::default(),
        })
    }

    async fn peripheral_manager(&self) -> Result<Arc<gatt_server::PeripheralManagerContext>> {
        let pm = self
            .peripheral_mgr
            .get_or_try_init(|| async { gatt_server::PeripheralManagerContext::new() })
            .await?;
        Ok(pm.clone())
    }
}

impl GattConnector for MacosBleDriver {
    fn endpoint_for_address(&self, _address: BleAddress) -> Option<BleEndpoint> {
        // CoreBluetooth 使用系统生成的不透明外设 UUID，不支持通过 6 字节 MAC 地址构造端点。
        None
    }

    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.endpoints
            .native_id(endpoint)
            .is_some_and(|raw| raw.len() == 16)
    }

    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let Some(raw) = self.endpoints.native_id(endpoint) else {
                return false;
            };
            let Ok(uuid_bytes) = <[u8; 16]>::try_from(raw) else {
                return false;
            };
            self.central.is_peripheral_connected(&uuid_bytes)
        })
    }

    fn open<'a>(
        &'a self,
        endpoint: BleEndpoint,
        admission: ConnectionAdmission<'a>,
        policy: &'a dyn BlePeerPolicy,
    ) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            gatt_client::open_gatt_link(&self.central, &self.endpoints, endpoint, admission, policy)
                .await
        })
    }
}

impl BleDriver for MacosBleDriver {
    fn capabilities(&self) -> BleCapabilities {
        self.capabilities
    }

    fn local_adapter_info(&self) -> Option<BleAdapterInfo> {
        if let Some(Ok(observer)) = ADAPTER_STATE_OBSERVER.get() {
            if let Some(info) = observer.current_settled_info() {
                return Some(info);
            }
        }
        Some(adapter_info_from_state(self.central.current_state()))
    }

    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            let session =
                scanner::MacosBleScanSession::start(self.central.clone(), self.endpoints.clone(), config)?;
            Ok(Box::new(session) as Box<dyn BleScanSession>)
        })
    }

    fn start_advertiser(
        &self,
        config: BleAdvConfig,
    ) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async move {
            let pm = self.peripheral_manager().await?;
            let session = advertiser::MacosBleAdvertiseSession::start(pm, config).await?;
            Ok(Box::new(session) as Box<dyn BleAdvertiseSession>)
        })
    }

    fn start_peripheral(
        &self,
        config: GattServiceConfig,
    ) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async move {
            let pm = self.peripheral_manager().await?;
            let session =
                gatt_server::MacosGattServer::start(pm, self.endpoints.clone(), config).await?;
            Ok(Box::new(session) as Box<dyn GattPeripheralSession>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::objc_util::{
        cbuuid_str_to_uuid, parse_manufacturer_data, slice_read_offset, uuid_to_cbuuid_str,
    };
    use interconnect_core::driver_api::{BleAddressKind, GattRequestError};
    use uuid::Uuid;

    #[test]
    fn cbuuid_16_32_128_bit_round_trip() {
        // 16-bit SIG UUID（虚构测试用短码 180D）
        let u16_uuid = cbuuid_str_to_uuid("180D").expect("16-bit CBUUID 应解析成功");
        assert_eq!(
            u16_uuid,
            Uuid::parse_str("0000180d-0000-1000-8000-00805f9b34fb").unwrap()
        );
        assert_eq!(uuid_to_cbuuid_str(u16_uuid), "180D");

        // 32-bit SIG UUID（虚构测试用 8 位十六进制）
        let u32_uuid = cbuuid_str_to_uuid("12345678").expect("32-bit CBUUID 应解析成功");
        assert_eq!(
            u32_uuid,
            Uuid::parse_str("12345678-0000-1000-8000-00805f9b34fb").unwrap()
        );
        assert_eq!(uuid_to_cbuuid_str(u32_uuid), "12345678");

        // 128-bit 自定义 UUID（虚构占位）
        let custom_str = "A1B2C3D4-E5F6-47A8-9B0C-1D2E3F4A5B6C";
        let u128_uuid = cbuuid_str_to_uuid(custom_str).expect("128-bit CBUUID 应解析成功");
        assert_eq!(uuid_to_cbuuid_str(u128_uuid), custom_str);

        // 非法字符串应返回 None
        assert!(cbuuid_str_to_uuid("ZZZZ").is_none());
        assert!(cbuuid_str_to_uuid("not-a-uuid").is_none());
    }

    #[test]
    fn manufacturer_data_splits_little_endian_company_id() {
        assert_eq!(parse_manufacturer_data(&[]), None);
        assert_eq!(parse_manufacturer_data(&[0x34]), None);
        assert_eq!(
            parse_manufacturer_data(&[0x34, 0x12]),
            Some((0x1234, Vec::new()))
        );
        assert_eq!(
            parse_manufacturer_data(&[0xAB, 0xCD, 0x01, 0x02, 0x03]),
            Some((0xCDAB, vec![0x01, 0x02, 0x03]))
        );
    }

    #[test]
    fn capabilities_reflect_apple_platform_boundaries() {
        let caps = macos_ble_capabilities();
        assert!(caps.observe);
        assert!(caps.connect);
        assert!(caps.serve);
        assert!(!caps.advertise_manufacturer);
        assert!(caps.advertise_connectable);
        assert!(!caps.extended_advertising);
        assert_eq!(caps.mtu_hint, Some(512));
    }

    #[test]
    fn endpoint_scope_isolates_instances_for_opaque_uuids() {
        let scope_a = BleEndpointScope::default();
        let scope_b = BleEndpointScope::default();
        let fixture_uuid = [0x11u8; 16];

        let ep_a = scope_a.issue(fixture_uuid.to_vec(), None, BleAddressKind::Unknown);
        let ep_b = scope_b.issue(fixture_uuid.to_vec(), None, BleAddressKind::Unknown);

        assert_eq!(scope_a.native_id(&ep_a), Some(fixture_uuid.as_slice()));
        assert_eq!(scope_b.native_id(&ep_a), None);
        assert_eq!(scope_a.native_id(&ep_b), None);
        assert_ne!(ep_a.peripheral_id, ep_b.peripheral_id);
        assert!(scope_a.resolve_address(&ep_a).is_none());
    }

    #[test]
    fn gatt_read_offset_slicing_boundaries() {
        let data = b"abcdef";
        assert_eq!(slice_read_offset(data, 0), Ok(b"abcdef".to_vec()));
        assert_eq!(slice_read_offset(data, 3), Ok(b"def".to_vec()));
        assert_eq!(slice_read_offset(data, 6), Ok(Vec::new()));
        assert_eq!(
            slice_read_offset(data, 7),
            Err(GattRequestError::InvalidOffset)
        );
    }

    #[test]
    fn local_bluetooth_identity_returns_empty_on_macos() {
        assert_eq!(LocalBluetoothIdentity::default().address(), "");
    }
}
