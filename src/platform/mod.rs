//! 平台相关子系统。
//!
//! | 模块 | 平台 | 职责 |
//! | --- | --- | --- |
//! | `firewall` | 全平台（Windows 使用 COM 探测与提权配置） | 当前可执行文件的入站防火墙规则检查与一键放行 |
//! | `wifi_p2p` | 全平台 | 按目标平台重导出 `PlatformWifiP2pDriver`（原生 Linux/Windows 驱动已迁至 `interconnect-driver-{linux,windows}`） |
//! | `uinput` | 全平台（Windows 为空实现） | 虚拟输入设备 |
//! 投屏媒体解码及音频输出由 `services::mirror` 持有。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub(crate) mod net_interfaces;
pub(crate) mod battery;
pub(crate) mod bluetooth_identity;
#[cfg(target_os = "windows")]
pub(crate) use interconnect_driver_windows::com;
pub mod firewall;
pub mod uinput;
pub mod wifi_p2p;
