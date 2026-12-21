//! 平台相关子系统。
//!
//! | 模块 | 平台 | 职责 |
//! | --- | --- | --- |
//! | `wifi_p2p` | 全平台 | 按目标平台重导出 `PlatformWifiP2pDriver`（原生 Linux/Windows 驱动已迁至 `interconnect-driver-{linux,windows}`） |
//! | `uinput` | 全平台（Windows 为空实现） | 虚拟输入设备 |
//! | `audio_pipewire` / `video_vaapi` / `v4l2_camera` | Linux | 投屏所需的音频/视频/摄像头后端 |

pub mod audio_pipewire;
pub(crate) mod net_interfaces;
#[cfg(target_os = "windows")]
pub(crate) use interconnect_driver_windows::com;
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod v4l2_camera;
#[cfg(target_os = "linux")]
pub mod video_vaapi;
pub mod wifi_p2p;
