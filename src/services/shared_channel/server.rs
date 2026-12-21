//! `shared_channel` `InterconnectService` — the Linux equivalent of
//! `com.miui.circulate.channel.SharedChannelImpl` / `SharedChannelService`.
//!
//! One `shared_channel` service (`ServerChannelOptions(48)`) hosts every
//! circulate business that needs a lightweight peer channel — RingFind,
//! DeviceProfile, and friends — instead of giving each its own NetBus stream.
//!
//! Framing belongs to `com.xiaomi.continuity.channel`: the SDK decrypts and
//! decodes the `0x0101ffff` envelope, then hands the business its raw
//! `EXTRA_SHARE_CHANNEL_DATA` bytes with `deviceId` + `channelId` metadata.
//! This service therefore routes opaque payloads and never wraps them in a
//! second frame.

use std::sync::Arc;

use tracing::warn;

use super::protocol::{
    MAX_SHARED_CHANNEL_FRAME_LEN, SHARED_CHANNEL_SERVICE_NAME,
};
use super::router::{SharedChannelHandler, SharedChannelRouter};
use crate::services::{service_mask, InterconnectService};

/// `SharedChannelImpl` service port.
pub struct SharedChannelService {
    router: SharedChannelRouter,
}

impl Default for SharedChannelService {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedChannelService {
    pub fn new() -> Self {
        Self {
            router: SharedChannelRouter::new(),
        }
    }

    /// Attach a business handler (ringfind, deviceprofile, ...).
    pub fn register_handler(&mut self, handler: Arc<dyn SharedChannelHandler>) {
        self.router.register(handler);
    }

    /// Number of attached businesses (ringfind, deviceprofile, …).
    pub fn handler_count(&self) -> usize {
        self.router.handler_count()
    }

    /// Entry point mirroring `SharedChannelReceiver.onReceive`: hand the raw
    /// `EXTRA_SHARE_CHANNEL_DATA` bytes to the router.
    pub fn handle_channel_data(
        &self,
        peer_id: &str,
        channel_id: i32,
        data: &[u8],
    ) -> Option<Vec<u8>> {
        if data.len() > MAX_SHARED_CHANNEL_FRAME_LEN {
            warn!(
                peer_id,
                channel_id,
                len = data.len(),
                "shared_channel payload exceeds the frame limit"
            );
            return None;
        }
        self.router.dispatch(peer_id, channel_id, data)
    }
}

impl InterconnectService for SharedChannelService {
    fn service_name(&self) -> &'static str {
        SHARED_CHANNEL_SERVICE_NAME
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }





}

