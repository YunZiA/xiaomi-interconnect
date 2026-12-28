//! Linux BLE 驱动：独立持有 BlueZ 适配器，所有平台句柄留在此 crate。

mod advertiser;
mod backend;
mod connection_watch;
mod gatt_client;
mod gatt_server;
mod local_identity;
mod notify_io;
mod scanner;

// zbus 仅实现原生 D-Bus 绑定；角色与注册生命周期在共同 backend 契约层管理。
#[cfg(feature = "zbus-backend")]
mod zbus_backend;
#[cfg(not(any(feature = "bluer-backend", feature = "zbus-backend")))]
compile_error!("Linux BLE 驱动必须选择 bluer-backend 或 zbus-backend");

pub use local_identity::LocalBluetoothIdentity;

use anyhow::Result;
use backend::Backend;
use interconnect_core::driver_api::{
    BleAdapterInfo, BleAddress, BleAddressKind, BleAdvConfig, BleAdvertiseSession, BleCapabilities,
    BleDriver, BleEndpoint, BleEndpointScope, BleScanConfig, BleScanSession, BoxFuture,
    ConnectionAdmission, GattConnection, GattConnector, GattLink, GattPeripheralSession,
    GattServiceConfig,
};

/// 基于 BlueZ D-Bus 会话的 Linux BLE 硬件驱动。
pub struct LinuxBleDriver {
    backend: Backend,
    backend_kind: LinuxBleBackend,
    capabilities: BleCapabilities,
    info: BleAdapterInfo,
    endpoints: BleEndpointScope,
    notification_mode: LinuxNotificationMode,
    /// 控制器一次只发起一条 LE 建链。等待者离开时仍由同一适配器管理尚未返回的请求。
    connector: tokio::sync::Mutex<gatt_client::Connector>,
}

/// 明确选择同一 BlueZ 守护进程的 D-Bus 绑定；每个驱动实例独立持有其会话。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxBleBackend {
    Bluer,
    Zbus,
}

impl Default for LinuxBleBackend {
    fn default() -> Self {
        if cfg!(feature = "bluer-backend") {
            Self::Bluer
        } else {
            Self::Zbus
        }
    }
}

impl LinuxBleBackend {
    pub fn is_available(self) -> bool {
        match self {
            Self::Bluer => cfg!(feature = "bluer-backend"),
            Self::Zbus => cfg!(feature = "zbus-backend"),
        }
    }
}

/// Linux 外设通知策略。只有部署环境完成双设备隔离验收后才可启用 AcquireNotify 定向模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinuxNotificationMode {
    #[default]
    CompatibleBroadcast,
    VerifiedAcquireNotify,
}

/// 诊断探测不打开或关闭蓝牙，也不启动扫描角色。
pub async fn probe_adapter_info() -> Result<BleAdapterInfo> {
    probe_adapter_info_with_backend(LinuxBleBackend::default()).await
}

pub async fn probe_adapter_info_with_backend(kind: LinuxBleBackend) -> Result<BleAdapterInfo> {
    let backend = Backend::connect(kind, "查询默认蓝牙适配器失败").await?;
    backend.adapter().info().await
}

impl LinuxBleDriver {
    /// 获取并开启默认适配器，但不改写系统的可发现与配对策略。
    pub async fn new() -> Result<Self> {
        Self::with_notification_mode(LinuxNotificationMode::default()).await
    }

    /// 主动选择通知策略。默认广播路径不会因 BlueZ 版本或一次订阅自动宣称支持定向。
    pub async fn with_notification_mode(notification_mode: LinuxNotificationMode) -> Result<Self> {
        Self::with_backend_and_notification_mode(LinuxBleBackend::default(), notification_mode)
            .await
    }

    /// 不会因另一后端也已编译而隐式替换选择；未编译的后端明确返回错误。
    pub async fn with_backend(kind: LinuxBleBackend) -> Result<Self> {
        Self::with_backend_and_notification_mode(kind, LinuxNotificationMode::default()).await
    }

    pub async fn with_backend_and_notification_mode(
        kind: LinuxBleBackend,
        notification_mode: LinuxNotificationMode,
    ) -> Result<Self> {
        let backend = Backend::connect(kind, "获取默认蓝牙适配器失败").await?;
        let adapter = backend.adapter();
        adapter.power_on_if_needed().await?;
        let advertise_manufacturer = adapter.manufacturer_advertising_supported().await;
        let info = adapter.info().await?;
        let connector = tokio::sync::Mutex::new(gatt_client::Connector::new(adapter.clone()));
        Ok(Self {
            backend,
            backend_kind: kind,
            capabilities: BleCapabilities {
                observe: true,
                connect: true,
                serve: true,
                advertise_manufacturer,
                advertise_connectable: true,
                extended_advertising: false,
                mtu_hint: None,
            },
            info,
            endpoints: BleEndpointScope::default(),
            notification_mode,
            connector,
        })
    }

    pub fn backend_kind(&self) -> LinuxBleBackend {
        self.backend_kind
    }
}

impl GattConnector for LinuxBleDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        (address != BleAddress::default()).then(|| {
            self.endpoints
                .address_endpoint(address, BleAddressKind::Unknown)
        })
    }

    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.endpoints
            .resolve_address(endpoint)
            .is_some_and(|address| address != BleAddress::default())
    }

    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let Some(address) = self.endpoints.resolve_address(endpoint) else {
                return false;
            };
            self.backend.adapter().connected(address).await
        })
    }

    fn open<'a>(
        &'a self,
        endpoint: BleEndpoint,
        admission: ConnectionAdmission<'a>,
        policy: &'a dyn interconnect_core::driver_api::BlePeerPolicy,
    ) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            anyhow::ensure!(admission(), "BLE 候选端点已失效");
            let address = self
                .endpoints
                .resolve_address(&endpoint)
                .filter(|address| *address != BleAddress::default())
                .ok_or_else(|| anyhow::anyhow!("BLE 端点不属于此 BlueZ 驱动"))?;
            let (link, address, profile_index) = {
                let mut connector = self.connector.lock().await;
                anyhow::ensure!(admission(), "BLE 候选端点在排队建链期间已失效");
                gatt_client::Link::open(
                    &mut connector,
                    address,
                    admission,
                    policy,
                )
                .await?
            };
            if !admission() {
                link.invalidate();
                anyhow::bail!("BLE 连接期间准入已撤销");
            }
            let actual = if endpoint.address == Some(address) {
                endpoint
            } else {
                self.endpoints
                    .address_endpoint(address, BleAddressKind::Unknown)
            };
            Ok(GattConnection {
                endpoint: actual,
                profile_index,
                link: Box::new(link),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_binding_preserves_bluer_priority_when_both_are_enabled() {
        let default = LinuxBleBackend::default();
        assert!(default.is_available());
        assert_eq!(
            LinuxBleBackend::Bluer.is_available(),
            cfg!(feature = "bluer-backend")
        );
        assert_eq!(
            LinuxBleBackend::Zbus.is_available(),
            cfg!(feature = "zbus-backend")
        );
        if cfg!(feature = "bluer-backend") {
            assert_eq!(default, LinuxBleBackend::Bluer);
        } else {
            assert_eq!(default, LinuxBleBackend::Zbus);
        }
    }

    #[tokio::test]
    async fn unavailable_binding_is_rejected_before_system_bus_access() {
        for kind in [LinuxBleBackend::Bluer, LinuxBleBackend::Zbus] {
            if !kind.is_available() {
                let error = probe_adapter_info_with_backend(kind)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("构建未包含"));
            }
        }
    }
}

impl BleDriver for LinuxBleDriver {
    fn capabilities(&self) -> BleCapabilities {
        self.capabilities
    }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> {
        Some(self.info.clone())
    }

    fn start_scanner(
        &self,
        config: BleScanConfig,
    ) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            Ok(Box::new(
                scanner::BleScanner::start(
                    self.backend.adapter().clone(),
                    config,
                    self.endpoints.clone(),
                )
                .await?,
            ) as Box<dyn BleScanSession>)
        })
    }
    fn start_advertiser(
        &self,
        config: BleAdvConfig,
    ) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async move {
            let adapter = self.backend.adapter().clone();
            let advertiser = advertiser::BleAdvertiser::start(adapter.as_ref(), &config).await?;
            Ok(Box::new(advertiser::AdvertiseSession {
                adapter,
                advertiser,
            }) as Box<dyn BleAdvertiseSession>)
        })
    }
    fn start_peripheral(
        &self,
        config: GattServiceConfig,
    ) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async move {
            Ok(Box::new(
                gatt_server::GattServer::start(
                    self.backend.adapter().clone(),
                    self.endpoints.clone(),
                    config,
                    self.notification_mode,
                )
                .await?,
            ) as Box<dyn GattPeripheralSession>)
        })
    }
}
