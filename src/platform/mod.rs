//! 平台相关子系统。
//!
//! | 模块 | 平台 | 职责 |
//! | --- | --- | --- |
//! | `wifi_p2p` | 全平台 | Wi-Fi Direct 介质声明策略、`ServerQuery` 应答、加入结果记录、P2P 升级 worker |
//! | `wifi_p2p_windows` | Windows | 用 `wlanapi.dll` 以 legacy 站点身份加入手机的 GO 组 |
//! | `uinput` | 全平台（Windows 为空实现） | 虚拟输入设备 |
//! | `audio_pipewire` / `video_vaapi` / `v4l2_camera` | Linux | 投屏所需的音频/视频/摄像头后端 |

pub mod audio_pipewire;
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod v4l2_camera;
#[cfg(target_os = "linux")]
pub mod video_vaapi;
pub mod wifi_p2p;
#[cfg(target_os = "windows")]
pub mod wifi_p2p_windows;
