//! Linux 硬件驱动，只通过 SDK 的 [`interconnect_core::driver_api`] 契约向引擎提供硬件能力。

#![cfg(target_os = "linux")]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// 基于 BlueZ 的 BLE 扫描、广播、GATT 客户端与外设服务端驱动。
pub mod ble;
/// 基于 `getifaddrs`、`iw` 与 `nmcli` 的本地网络接口与 SSID 观察。
pub mod network;
/// 基于 NetworkManager (`nmcli`) 的 Wi-Fi Direct 临时入组驱动。
pub mod wifi_p2p;
