//! Host-side cross-screen input injection (no APK wire protocol confirmed).

#[cfg(target_os = "linux")]
pub mod capabilities;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod session_manager;

