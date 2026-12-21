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

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use tracing::{debug, info, warn};

use super::protocol::{
    wrap_caller_payload, MAX_SHARED_CHANNEL_FRAME_LEN, SHARED_CHANNEL_SERVICE_NAME,
    SHARED_CHANNEL_TRUST_LEVEL,
};
use super::router::{SharedChannelHandler, SharedChannelRouter};
use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

/// Outbound business-data sink: `(peer_id, raw business bytes)`. The channel
/// layer adds the node-TLV envelope and encryption.
pub type ChannelDataSender = Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>;

/// `SharedChannelImpl` service port.
pub struct SharedChannelService {
    router: SharedChannelRouter,
    /// Outbound hook wired by the runtime when a peer transport is up.
    sender: RwLock<Option<ChannelDataSender>>,
    /// `(peer_id, channel_id)` → `ConnectionStates` value reported by the
    /// channel layer (`onConnectionStateChange`).
    channel_states: RwLock<HashMap<(String, i32), i32>>,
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
            sender: RwLock::new(None),
            channel_states: RwLock::new(HashMap::new()),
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

    /// Wire the outbound data sink used to deliver handler responses.
    pub fn set_data_sender(&self, sender: ChannelDataSender) {
        *self.sender.write().unwrap() = Some(sender);
    }

    /// Record a channel state observed by the channel layer.
    pub fn note_channel_state(&self, peer_id: &str, channel_id: i32, state: i32) {
        self.channel_states
            .write()
            .unwrap()
            .insert((peer_id.to_owned(), channel_id), state);
    }

    /// State of a previously seen logical channel, if any.
    pub fn channel_state(&self, peer_id: &str, channel_id: i32) -> Option<i32> {
        self.channel_states
            .read()
            .unwrap()
            .get(&(peer_id.to_string(), channel_id))
            .copied()
    }

    /// Push raw business bytes to the peer on `channel_id`.
    pub fn send_data(&self, peer_id: &str, _channel_id: i32, data: &[u8]) -> Result<()> {
        if data.len() > MAX_SHARED_CHANNEL_FRAME_LEN {
            anyhow::bail!(
                "shared_channel payload {} exceeds the {} byte limit",
                data.len(),
                MAX_SHARED_CHANNEL_FRAME_LEN
            );
        }
        let guard = self.sender.read().unwrap();
        if let Some(sender) = guard.as_ref() {
            sender(peer_id, data.to_vec());
        } else {
            warn!(peer_id, "shared_channel send dropped: no outbound sender wired");
        }
        Ok(())
    }

    /// Push business bytes prefixed with `caller_id` (`SharedChannelImpl.resolvePacket`).
    pub fn send_caller_data(
        &self,
        peer_id: &str,
        channel_id: i32,
        caller_id: u8,
        data: &[u8],
    ) -> Result<()> {
        let wrapped = wrap_caller_payload(caller_id, data);
        self.send_data(peer_id, channel_id, &wrapped)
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

    async fn on_start(&self) -> Result<()> {
        info!(
            trust_level = SHARED_CHANNEL_TRUST_LEVEL,
            "shared_channel service started"
        );
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(
            peer_id,
            medium = transport.medium_type(),
            "shared_channel transport ready"
        );
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        // Channel metadata is not part of this payload; the runtime passes the
        // channel id through `handle_channel_data` on the normal path. A
        // direct service delivery uses the implicit channel 0.
        if let Some(response) = self.handle_channel_data(peer_id, 0, payload) {
            self.send_data(peer_id, 0, &response)?;
        }
        Ok(())
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        self.channel_states
            .write()
            .unwrap()
            .retain(|(peer, _), _| peer != peer_id);
        debug!(peer_id, "shared_channel peer disconnected, channels released");
    }

    async fn on_stop(&self) -> Result<()> {
        self.channel_states.write().unwrap().clear();
        info!("shared_channel service stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn service_with_capture() -> (SharedChannelService, Arc<Mutex<Vec<Vec<u8>>>>) {
        let service = SharedChannelService::new();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink = captured.clone();
        service.set_data_sender(Arc::new(move |_peer, bytes| {
            sink.lock().unwrap().push(bytes);
        }));
        (service, captured)
    }

    #[test]
    fn channel_states_are_tracked_per_peer() {
        let service = SharedChannelService::new();
        service.note_channel_state("peer-a", 11, 3);
        assert_eq!(service.channel_state("peer-a", 11), Some(3));
        assert_eq!(service.channel_state("peer-b", 11), None);
    }

    #[tokio::test]
    async fn raw_business_payload_is_routed_and_answered() {
        let (mut service, captured) = service_with_capture();
        service.register_handler(Arc::new(EchoHandler));
        service.register_handler(Arc::new(EchoHandler));
        assert_eq!(service.handler_count(), 2);

        service
            .on_payload_received("peer-b", &[0x42, 0x01])
            .await
            .unwrap();
        let sent = captured.lock().unwrap();
        assert_eq!(sent.as_slice(), &[vec![0x42, 0x01]]);
    }

    #[test]
    fn oversized_payloads_are_dropped_and_sends_rejected() {
        let (service, _captured) = service_with_capture();
        let oversized = vec![0u8; MAX_SHARED_CHANNEL_FRAME_LEN + 1];
        assert!(service.handle_channel_data("peer", 1, &oversized).is_none());
        assert!(service.send_data("peer", 1, &oversized).is_err());
        assert!(service.handle_channel_data("peer", 1, b"ok").is_none());
    }

    struct EchoHandler;

    impl SharedChannelHandler for EchoHandler {
        fn handler_name(&self) -> &'static str {
            "echo"
        }

        fn handle_data(&self, _device_id: &str, _channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
            (data.first() == Some(&0x42)).then(|| data.to_vec())
        }
    }
}
