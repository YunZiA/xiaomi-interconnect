//! Higher-level distributed interconnect service implementations.
//!
//! Modules:
//! - File Transfer / MiShare (`file_transfer`)
//! - Synergy Cross-screen Keyboard & Mouse (`synergy`)
//! - Screen Mirror / Cast (`mirror`)

pub mod clipboard;
pub mod file_transfer;
pub mod micloud;
pub mod mirror;
pub mod messenger;
pub mod notify_trans;
pub mod ringfind;
pub mod shared_channel;
pub mod synergy;
pub mod aiot_action;
pub mod deviceprofile;
pub mod handoff;
pub mod hotspot;
pub mod kv_sync;
pub mod remote_file;

pub mod service_mask {
// Universal Clipboard (topic 2)
    pub const FILE_TRANSFER: u32 = 1 << 1; // MiShare / CrossFileShare
// Cross-screen Keyboard & Mouse
    pub const MIRROR: u32 = 1 << 3; // Screen Mirroring & Cast (miplayService)
// Audio & Camera Relay
    pub const SHARED_CHANNEL: u32 = 1 << 5; // shared_channel common channel
    pub const DEVICE_PROFILE: u32 = 1 << 6; // deviceprofile sync
    pub const NOTIFY_TRANS: u32 = 1 << 7; // notifi_trans topic
    pub const MESSENGER: u32 = 1 << 8; // CrossDeviceMessenger
    pub const HANDOFF: u32 = 1 << 9; // app handoff/接续
    pub const AIOT_ACTION: u32 = 1 << 10; // aiot-spec AI action endpoints
    pub const HOTSPOT: u32 = 1 << 11; // LyraAccountApService 一键手机热点
    pub const REMOTE_FILE: u32 = 1 << 12; // DistributedFile + MiDFS/SMB + Mirror 65538
}

/// Modular contract implemented by every interconnect service plugin.
pub trait InterconnectService: Send + Sync {
    /// Service unique name identifier (e.g. "universalClipboard", "CrossFileShare")
    fn service_name(&self) -> &'static str;

    /// Capability bitmask representing this service
    fn service_mask(&self) -> u32;





}
