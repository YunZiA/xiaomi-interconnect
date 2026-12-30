//! Windows 硬件驱动，只通过 SDK 的 `interconnect_core::driver_api` 契约向引擎提供硬件能力。

#![cfg(target_os = "windows")]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// 基于 WinRT 的 BLE 扫描、广播、GATT 客户端与外设服务端驱动。
pub mod ble;
/// 基于 `if_addrs` 的本地网络接口观察。
pub mod network;
/// WinRT 调用线程 COM（MTA）初始化辅助。
pub mod com;
/// 基于 `wlanapi.dll` 与 WinRT 诊断的 Wi-Fi Direct 临时入组驱动。
pub mod wifi_p2p;
/// 基于 ACM 事件通知与无位置权限接口的 WLAN 状态与频率读取。
mod wlan_acm;
