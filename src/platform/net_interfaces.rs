//! 平台网络枚举入口，具体实现由 SDK 驱动提供。

#[cfg(target_os = "linux")]
pub use interconnect_driver_linux::network::*;
#[cfg(target_os = "macos")]
pub use interconnect_driver_macos::network::*;
#[cfg(target_os = "windows")]
pub use interconnect_driver_windows::network::*;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn ipv4_interfaces() -> anyhow::Result<Vec<interconnect_core::driver_api::network::LocalInterfaceInfo>> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn network_interfaces() -> anyhow::Result<Vec<interconnect_core::driver_api::network::NetworkInterfaceInfo>> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn preferred_lan_ssid() -> Option<String> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn connect_wifi_network(
    _request: &interconnect_core::driver_api::network::WifiJoinRequest,
    _is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<()> {
    anyhow::bail!("当前平台暂不支持自动连接热点 Wi-Fi")
}
