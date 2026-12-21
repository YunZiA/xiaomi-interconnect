//! 宿主侧跨屏输入注入与协同会话管理（尚未确认对应的 APK 线缆协议）。

#[cfg(target_os = "linux")]
pub mod capabilities;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod session_manager;

