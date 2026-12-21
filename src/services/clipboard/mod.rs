//! Universal Clipboard (`com.milink.service:universalClipboard`) service module.

pub mod history;
pub mod message_center;
#[cfg(target_os = "linux")]
pub mod paste_event;
#[cfg(target_os = "linux")]
pub mod thumbnail_sync;
pub mod topic_payload;
