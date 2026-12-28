//! 按目标平台条件重导出本机蓝牙身份查询实现。

#[cfg(target_os = "linux")]
pub(crate) use interconnect_driver_linux::ble::LocalBluetoothIdentity;
#[cfg(target_os = "macos")]
pub(crate) use interconnect_driver_macos::ble::LocalBluetoothIdentity;
#[cfg(target_os = "windows")]
pub(crate) use interconnect_driver_windows::ble::LocalBluetoothIdentity;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
#[derive(Default)]
pub(crate) struct LocalBluetoothIdentity;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
impl LocalBluetoothIdentity {
    pub(crate) fn address(&self) -> String {
        String::new()
    }
}
