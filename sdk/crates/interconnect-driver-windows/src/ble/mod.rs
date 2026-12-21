//! Windows BLE 驱动：独立持有 WinRT 适配器、连接缓存与各角色的原生会话。

mod adapter;
mod advertiser;
mod connection_watch;
mod gatt_client;
mod gatt_server;
mod local_identity;
mod scanner;
mod winrt;

pub use local_identity::LocalBluetoothIdentity;

use anyhow::Result;
use interconnect_core::driver_api::{
    BleAdapterInfo, BleAddress, BleAddressKind, BleEndpoint, BleEndpointScope, BleAdvConfig, BleAdvertiseSession, BleCapabilities,
    BleDriver, BleScanConfig, BleScanSession, BoxFuture, ConnectionAdmission,
    GattConnection, GattConnector, GattLink, GattPeripheralSession, GattServiceConfig,
};
use std::sync::Arc;
use windows::Devices::Bluetooth::BluetoothAdapter;

/// 基于 WinRT `Windows.Devices.Bluetooth` API 的 Windows BLE 硬件驱动。
pub struct WindowsBleDriver {
    adapter: Arc<adapter::Adapter>,
    capabilities: BleCapabilities,
    info: BleAdapterInfo,
    endpoints: BleEndpointScope,
}

async fn adapter_info(adapter: &BluetoothAdapter) -> BleAdapterInfo {
    let (name, powered) = match winrt::adapter_name_and_powered(adapter).await {
        Some((name, powered)) if !name.is_empty() => (name, powered),
        Some((_, powered)) => ("Bluetooth".into(), powered),
        None => ("Bluetooth".into(), false),
    };
    BleAdapterInfo {
        name, address: winrt::local_address(adapter), powered,
        discoverable: false, pairable: false,
    }
}

/// 诊断探测本机默认蓝牙适配器信息与射频开关状态，不启动任何 BLE 角色。
pub async fn probe_adapter_info() -> Result<BleAdapterInfo> {
    Ok(adapter_info(&winrt::default_adapter().await?).await)
}

impl WindowsBleDriver {
    /// WinRT 不允许应用开启无线电；无硬件或射频关闭时报告不可用。
    pub async fn new() -> Result<Self> {
        let adapter = winrt::default_adapter().await?;
        anyhow::ensure!(adapter.IsLowEnergySupported().unwrap_or(false), "本机不支持 BLE");
        anyhow::ensure!(winrt::radio_is_on(&adapter).await, "蓝牙无线电已关闭");
        let info = adapter_info(&adapter).await;
        let peripheral = adapter.IsPeripheralRoleSupported().unwrap_or(false);
        let extended = adapter.IsExtendedAdvertisingSupported().unwrap_or(false);
        Ok(Self {
            adapter: Arc::new(adapter::Adapter::new(adapter)),
            capabilities: BleCapabilities {
                observe: true, connect: true, serve: peripheral,
                advertise_manufacturer: true, advertise_connectable: peripheral,
                extended_advertising: extended, mtu_hint: None,
            },
            info,
            endpoints: BleEndpointScope::default(),
        })
    }
}

impl GattConnector for WindowsBleDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        (address != BleAddress::default())
            .then(|| self.endpoints.address_endpoint(address, BleAddressKind::Unknown))
    }

    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.endpoints.resolve_address(endpoint).is_some_and(|address| address != BleAddress::default())
    }

    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.endpoints.resolve_address(endpoint)
                .is_some_and(|address| self.adapter.cache.is_connected(address))
        })
    }
    fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>, policy: &'a dyn interconnect_core::driver_api::BlePeerPolicy) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            anyhow::ensure!(admission(), "BLE 候选端点已失效");
            let address = self.endpoints.resolve_address(&endpoint)
                .filter(|address| *address != BleAddress::default())
                .ok_or_else(|| anyhow::anyhow!("BLE 端点不属于此 WinRT 驱动"))?;
            let (link, address, profile_index) = gatt_client::Link::open(&self.adapter, address, admission, policy.gatt_profiles()).await?;
            if !admission() {
                link.invalidate();
                anyhow::bail!("BLE 连接期间准入已撤销");
            }
            let actual = if endpoint.address == Some(address) { endpoint }
                else { self.endpoints.address_endpoint(address, BleAddressKind::Unknown) };
            Ok(GattConnection { endpoint: actual, profile_index, link: Box::new(link) })
        })
    }
}

impl BleDriver for WindowsBleDriver {
    fn capabilities(&self) -> BleCapabilities { self.capabilities }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> { Some(self.info.clone()) }
    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            Ok(Box::new(scanner::BleScanner::start(config, self.endpoints.clone()).await?) as Box<dyn BleScanSession>)
        })
    }
    fn start_advertiser(&self, config: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async move {
            let advertiser = advertiser::BleAdvertiser::start(&self.adapter, &config).await?;
            Ok(Box::new(advertiser::AdvertiseSession { adapter: self.adapter.clone(), advertiser }) as Box<dyn BleAdvertiseSession>)
        })
    }
    fn start_peripheral(&self, config: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async move {
            Ok(Box::new(gatt_server::GattServer::start(&self.adapter, self.endpoints.clone(), config).await?) as Box<dyn GattPeripheralSession>)
        })
    }
}
