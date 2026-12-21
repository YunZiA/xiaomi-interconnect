//! 通用剪贴板业务模块（`com.milink.service:universalClipboard`）。

pub mod history;
pub(crate) mod channel_adapter;
pub(crate) mod topic_payload;
pub(crate) mod topic_wire;
pub(crate) mod topic_handler;
pub(crate) mod publication;
#[cfg(target_os = "linux")]
pub mod paste_event;
#[cfg(target_os = "linux")]
pub mod thumbnail_sync;
pub(crate) mod ble_gatt;
pub(crate) mod ble_coordination;
pub(crate) mod ble_priority;
