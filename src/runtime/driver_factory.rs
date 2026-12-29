//! 应用选择目标平台驱动；SDK 本身不依赖任何具体硬件库。

use interconnect_core::driver_api::{BleAdapterInfo, BleDriver, BoxFuture, wifi_p2p::WifiP2pDriver};
use interconnect_core::sdk::{InterconnectEngine, ble::BleDriverFactory};
use std::sync::Arc;

struct PlatformBleDriverFactory;

impl BleDriverFactory for PlatformBleDriverFactory {
    fn open(&self) -> BoxFuture<'_, anyhow::Result<Arc<dyn BleDriver>>> {
        Box::pin(open_ble_driver())
    }
}

/// 业务只注入驱动工厂和额外 GATT 服务定义；不注册或启停任何原生 BLE 角色。
pub(super) fn register_ble_extensions(
    engine: &InterconnectEngine,
    wifi: Arc<dyn WifiP2pDriver>,
    host: Arc<dyn interconnect_core::sdk::host_adapter::HostAdapter>,
) -> anyhow::Result<()> {
    engine.register_ble_driver_factory(Arc::new(PlatformBleDriverFactory))?;
    engine.register_ble_peripheral_factory(Arc::new(move || {
        // 旧 GATT 扩展只公布电脑兼容的 Express 监听端口；Mac 保留 SDK 的认证 GATT 服务。
        if crate::host::device_profile::DeviceMode::from_device_type(host.snapshot().local_device.device_type)
            .is_some_and(crate::host::device_profile::DeviceMode::is_independent) {
            return Vec::new();
        }
        let wifi = wifi.clone();
        let host = host.clone();
        crate::services::file_transfer::ble_peripheral::peripheral_services(
            move || host.snapshot().local_device.device_name,
            move || {
                let info = wifi.passive_wifi_info().unwrap_or_default();
                (info.mac_addr, info.frequency_mhz)
            },
        )
    }))?;
    Ok(())
}

pub(super) async fn open_ble_driver() -> anyhow::Result<Arc<dyn BleDriver>> {
    #[cfg(target_os = "linux")]
    {
        use interconnect_driver_linux::ble::{LinuxBleDriver, LinuxNotificationMode};
        let mode = if cfg!(feature = "linux-acquire-notify") {
            LinuxNotificationMode::VerifiedAcquireNotify
        } else {
            LinuxNotificationMode::CompatibleBroadcast
        };
        Ok(Arc::new(LinuxBleDriver::with_notification_mode(mode).await?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(interconnect_driver_macos::ble::MacosBleDriver::new().await?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(interconnect_driver_windows::ble::WindowsBleDriver::new().await?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        anyhow::bail!("该平台未实现 BLE 驱动")
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn subscribe_ble_adapter_info()
-> anyhow::Result<(BleAdapterInfo, tokio::sync::watch::Receiver<BleAdapterInfo>)> {
    interconnect_driver_macos::ble::subscribe_adapter_info().await
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(super) async fn probe_ble_adapter() -> anyhow::Result<BleAdapterInfo> {
    #[cfg(target_os = "linux")]
    {
        interconnect_driver_linux::ble::probe_adapter_info().await
    }
    #[cfg(target_os = "macos")]
    {
        interconnect_driver_macos::ble::probe_adapter_info().await
    }
    #[cfg(target_os = "windows")]
    {
        interconnect_driver_windows::ble::probe_adapter_info().await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        anyhow::bail!("该平台未实现 BLE 驱动")
    }
}
