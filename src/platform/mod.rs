//! 平台相关子系统。
//!
//! | 模块 | 平台 | 职责 |
//! | --- | --- | --- |
//! | `wifi_p2p` | 全平台 | 按目标平台重导出 `PlatformWifiP2pDriver`（原生 Linux/Windows 驱动已迁至 `interconnect-driver-{linux,windows}`） |
//! | `uinput` | 全平台（Windows 为空实现） | 虚拟输入设备 |
//! 投屏媒体解码及音频输出由 `services::mirror` 持有。

pub(crate) mod net_interfaces;
pub(crate) mod battery;
#[cfg(target_os = "windows")]
pub(crate) use interconnect_driver_windows::com;
pub mod uinput;
pub mod wifi_p2p;
