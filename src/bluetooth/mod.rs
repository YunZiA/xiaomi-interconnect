//! 迁移中的应用兼容入口；蓝牙协议和驱动实现均由 SDK 提供。

pub mod ble_advertiser {
    pub use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiAdvPayloadBuilder};
}
pub mod ble_scanner {
    pub use interconnect_core::sdk::ble::XiaomiBleAdvertisement;
}
pub mod capabilities;
pub mod constants;
pub use interconnect_core::driver_api;
pub(crate) mod local_identity {
    #[cfg(target_os = "linux")]
    pub(crate) use interconnect_driver_linux::ble::LocalBluetoothIdentity;
    #[cfg(target_os = "windows")]
    pub(crate) use interconnect_driver_windows::ble::LocalBluetoothIdentity;
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    #[derive(Default)]
    pub(crate) struct LocalBluetoothIdentity;
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    impl LocalBluetoothIdentity {
        pub(crate) fn address(&self) -> String { String::new() }
    }
}
