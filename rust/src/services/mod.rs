//! Higher-level distributed interconnect service implementations.
//!
//! Modules:
//! - File Transfer / MiShare (`file_transfer`)
//! - Synergy Cross-screen Keyboard & Mouse (`synergy`)
//! - Screen Mirror / Cast (`mirror`)

pub mod clipboard;
pub mod file_transfer;
pub mod mirror;
pub mod messenger;
pub mod notify_trans;
pub mod ringfind;
pub mod shared_channel;
pub mod synergy;
pub mod aiot_action;
pub mod deviceprofile;
pub mod dfs;
pub mod handoff;
pub mod kv_sync;

use std::future::Future;
use crate::transport::TransportConnection;

pub mod service_mask {
    pub const CLIPBOARD: u32 = 1 << 0; // Universal Clipboard (topic 2)
    pub const FILE_TRANSFER: u32 = 1 << 1; // MiShare / CrossFileShare
    pub const SYNERGY: u32 = 1 << 2; // Cross-screen Keyboard & Mouse
    pub const MIRROR_CAST: u32 = 1 << 3; // Screen Mirroring & Cast
    pub const MEDIA_RELAY: u32 = 1 << 4; // Audio & Camera Relay
    pub const SHARED_CHANNEL: u32 = 1 << 5; // shared_channel common channel
    pub const DEVICE_PROFILE: u32 = 1 << 6; // deviceprofile sync
    pub const NOTIFY_TRANS: u32 = 1 << 7; // notifi_trans topic
    pub const MESSENGER: u32 = 1 << 8; // CrossDeviceMessenger
    pub const HANDOFF: u32 = 1 << 9; // app handoff/接续
    pub const AIOT_ACTION: u32 = 1 << 10; // aiot-spec AI action endpoints
}

/// Modular contract implemented by every interconnect service plugin.
pub trait InterconnectService: Send + Sync {
    /// Service unique name identifier (e.g. "universalClipboard", "CrossFileShare")
    fn service_name(&self) -> &'static str;

    /// Capability bitmask representing this service
    fn service_mask(&self) -> u32;

    /// Lifecycle hook: Invoked when the service is started by the runtime
    fn on_start(&self) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Lifecycle hook: Invoked when a physical/logical transport connection with a peer is established
    fn on_connection_ready(
        &self,
        peer_id: &str,
        transport: &dyn TransportConnection,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Inbound data hook: Invoked when an application payload targeted to this service arrives
    fn on_payload_received(
        &self,
        peer_id: &str,
        payload: &[u8],
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Lifecycle hook: Invoked when peer connection is closed or drops
    fn on_connection_closed(&self, peer_id: &str) -> impl Future<Output = ()> + Send;

    /// Lifecycle hook: Invoked when the service is stopped
    fn on_stop(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
}
