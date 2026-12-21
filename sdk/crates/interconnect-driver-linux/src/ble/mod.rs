//! Linux BLE 驱动：独立持有 BlueZ 适配器，所有平台句柄留在此 crate。

mod advertiser;
mod connection_watch;
mod gatt_client;
mod gatt_server;
mod local_identity;
mod scanner;

pub use local_identity::LocalBluetoothIdentity;

use anyhow::{Context, Result};
use bluer::{Adapter, Session};
use interconnect_core::driver_api::{
    BleAdapterInfo, BleAddress, BleAddressKind, BleEndpoint, BleEndpointScope, BleAdvConfig, BleAdvertiseSession, BleCapabilities,
    BleDriver, BleScanConfig, BleScanSession, BoxFuture, ConnectionAdmission,
    GattConnection, GattConnector, GattLink, GattPeripheralSession, GattServiceConfig,
};
use std::sync::Arc;

/// 基于 BlueZ D-Bus 会话的 Linux BLE 硬件驱动。
pub struct LinuxBleDriver {
    _session: Session,
    adapter: Arc<Adapter>,
    capabilities: BleCapabilities,
    info: BleAdapterInfo,
    endpoints: BleEndpointScope,
}

async fn adapter_info(adapter: &Adapter) -> Result<BleAdapterInfo> {
    let address = BleAddress(adapter.address().await.context("读取蓝牙地址失败")?.0);
    Ok(BleAdapterInfo {
        name: adapter.name().into(),
        address: (address != BleAddress::default()).then_some(address),
        powered: adapter.is_powered().await.unwrap_or(false),
        discoverable: adapter.is_discoverable().await.unwrap_or(false),
        pairable: adapter.is_pairable().await.unwrap_or(false),
    })
}

/// 诊断探测不打开或关闭蓝牙，也不启动扫描角色。
pub async fn probe_adapter_info() -> Result<BleAdapterInfo> {
    let session = Session::new().await.context("连接 BlueZ D-Bus 失败")?;
    adapter_info(&session.default_adapter().await.context("查询默认蓝牙适配器失败")?).await
}

impl LinuxBleDriver {
    /// 获取并开启默认适配器，但不改写系统的可发现与配对策略。
    pub async fn new() -> Result<Self> {
        let session = Session::new().await.context("连接 BlueZ D-Bus 失败")?;
        let adapter = session.default_adapter().await.context("获取默认蓝牙适配器失败")?;
        if !adapter.is_powered().await.unwrap_or(false) {
            adapter.set_powered(true).await.context("开启蓝牙适配器失败")?;
        }
        let advertise_manufacturer = adapter.active_advertising_instances().await.is_ok();
        let info = adapter_info(&adapter).await?;
        Ok(Self {
            _session: session,
            adapter: Arc::new(adapter),
            capabilities: BleCapabilities {
                observe: true, connect: true, serve: true, advertise_manufacturer,
                advertise_connectable: true, extended_advertising: false, mtu_hint: None,
            },
            info,
            endpoints: BleEndpointScope::default(),
        })
    }
}

impl GattConnector for LinuxBleDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        (address != BleAddress::default())
            .then(|| self.endpoints.address_endpoint(address, BleAddressKind::Unknown))
    }

    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.endpoints.resolve_address(endpoint).is_some_and(|address| address != BleAddress::default())
    }

    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let Some(address) = self.endpoints.resolve_address(endpoint) else { return false; };
            match self.adapter.device(bluer::Address(address.0)) {
                Ok(device) => device.is_connected().await.unwrap_or(false),
                Err(_) => false,
            }
        })
    }

    fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            anyhow::ensure!(admission(), "BLE 候选端点已失效");
            let address = self.endpoints.resolve_address(&endpoint)
                .filter(|address| *address != BleAddress::default())
                .ok_or_else(|| anyhow::anyhow!("BLE 端点不属于此 BlueZ 驱动"))?;
            let (link, address, is_fdaa) = gatt_client::Link::open(&self.adapter, address, admission).await?;
            if !admission() {
                link.invalidate();
                anyhow::bail!("BLE 连接期间准入已撤销");
            }
            let actual = if endpoint.address == Some(address) {
                endpoint
            } else {
                self.endpoints.address_endpoint(address, BleAddressKind::Unknown)
            };
            Ok(GattConnection { endpoint: actual, is_fdaa, link: Box::new(link) })
        })
    }
}

impl BleDriver for LinuxBleDriver {
    fn capabilities(&self) -> BleCapabilities { self.capabilities }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> { Some(self.info.clone()) }

    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            Ok(Box::new(scanner::BleScanner::start(self.adapter.clone(), config, self.endpoints.clone()).await?) as Box<dyn BleScanSession>)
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
            Ok(Box::new(gatt_server::GattServer::start(self.adapter.clone(), self.endpoints.clone(), config).await?) as Box<dyn GattPeripheralSession>)
        })
    }
}
