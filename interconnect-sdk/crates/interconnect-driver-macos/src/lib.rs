//! macOS 硬件驱动，只通过 SDK 的 [`interconnect_core::driver_api`] 契约向引擎提供硬件能力。

#![cfg(target_os = "macos")]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// 基于 Apple `CoreWLAN` 的统一安全收口层（供 `network` 与 `wifi_p2p` 共用）。
mod corewlan;

/// 基于 CoreBluetooth 的 BLE 扫描、广播、GATT 客户端与外设服务端驱动。
pub mod ble;
/// 基于 `getifaddrs` 与 `CoreWLAN` 的本地网络接口与 SSID 观察。
pub mod network;
/// 基于 `CoreWLAN` 的 Wi-Fi Direct（P2P）临时热点关联与恢复驱动。
pub mod wifi_p2p;
