//! macOS CoreBluetooth BLE 驱动：统一管理中心角色（扫描/GATT 客户端）与外设角色（广播/GATT 服务端）。

mod advertiser;
mod gatt_client;
mod gatt_server;
mod objc_util;
mod scanner;

use anyhow::{Result, bail};
use interconnect_core::driver_api::{
    BleAdapterInfo, BleAddress, BleAdvConfig, BleAdvertiseSession, BleCapabilities, BleDriver,
    BleEndpoint, BleEndpointScope, BlePeerPolicy, BleScanConfig, BleScanSession, BoxFuture,
    ConnectionAdmission, GattConnection, GattConnector, GattPeripheralSession, GattServiceConfig,
};
use objc_util::{
    CB_MANAGER_STATE_POWERED_OFF, CB_MANAGER_STATE_POWERED_ON, CB_MANAGER_STATE_UNAUTHORIZED,
    CB_MANAGER_STATE_UNSUPPORTED,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

const ADAPTER_STATE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_STATE_TIMEOUT: Duration = Duration::from_secs(3);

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

/// 诊断探测本机 CoreBluetooth 适配器状态，不启动任何扫描、广播或外设会话。
pub async fn probe_adapter_info() -> Result<BleAdapterInfo> {
    let central = scanner::CentralContext::new()?;
    let state = central.wait_for_settled_state(PROBE_STATE_TIMEOUT).await;
    Ok(BleAdapterInfo {
        name: "CoreBluetooth".to_string(),
        address: None,
        powered: state == CB_MANAGER_STATE_POWERED_ON,
        discoverable: false,
        pairable: false,
    })
}

/// 基于 Apple CoreBluetooth 的 macOS BLE 硬件驱动。
pub struct MacosBleDriver {
    central: Arc<scanner::CentralContext>,
    peripheral_mgr: OnceCell<Arc<gatt_server::PeripheralManagerContext>>,
    capabilities: BleCapabilities,
    info: BleAdapterInfo,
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
        let info = BleAdapterInfo {
            name: "CoreBluetooth".to_string(),
            address: None,
            powered: true,
            discoverable: false,
            pairable: false,
        };
        Ok(Self {
            central,
            peripheral_mgr: OnceCell::new(),
            capabilities: macos_ble_capabilities(),
            info,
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
        Some(self.info.clone())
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
