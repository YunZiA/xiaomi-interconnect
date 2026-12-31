//! 桌面宿主集成能力层，封装本机剪贴板、配置与密钥保险库、通知、文件管理、缓存及本地持久化存储。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod local_clipboard;
pub mod autostart;
pub mod app_icon_cache;
pub mod ble_capabilities;
pub(crate) use interconnect_core::sdk::util::{async_rt, atomic_file, clock, framed_io, tls};
pub(crate) mod desktop_session;
pub use self::local_clipboard as clipboard;
pub mod config;
pub mod device_profile;
pub mod credential_vault;
#[cfg(target_os = "linux")]
pub mod desktop_scope;
pub mod device_image_cache;
pub(crate) mod device_descriptor;
pub mod file_manager;
pub(crate) mod finder_send;
pub(crate) mod memory;
pub(crate) mod notification_preferences;
pub mod notify;
pub mod ring_audio;
pub(crate) mod slow_io;
pub mod storage;
pub(crate) mod ui_prefs;
pub mod updater;
pub(crate) mod windows_context_menu;
pub(crate) mod lock_policy;
pub(crate) mod legacy_digest;
pub(crate) mod legacy_stream;
pub(crate) mod logging;
