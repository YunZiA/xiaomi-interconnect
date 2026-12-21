//! RingFind service (`com.miui.circulate.ringfind`) on the shared channel.
//!
//! Phone-side layering, ported 1:1 where Linux can honor it:
//!
//! - `RingFindServiceImpl4Sharechannel` — the ring state machine. It answers
//!   start/stop/getStatus, runs the auto-stop timer (HyperOS default ring
//!   timeout), and posts status notifications (`ring_state::*`) that would
//!   travel back as `[1, method, status]` response packets.
//! - `RingFindService` — the `InterconnectService` face. Raw ringfind bytes
//!   arriving via `on_payload_received` are decoded and handed to the impl;
//!   as a `SharedChannelHandler` it is also mountable inside
//!   `shared_channel`'s router.
//! - `RingFindServiceImpl4Sharechannel`'s *registration* role ("attach the
//!   ringfind caller to the shared channel") maps to `SharedChannelRegistration`
//!   below: it registers `RingFindService` into a `SharedChannelService`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tracing::{debug, info, warn};

use super::packet::{direction, method, packets, ring_state, RingFindPacket};
use crate::services::shared_channel::{
    ChannelDataSender, SharedChannelHandler, SharedChannelService,
};
use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

/// HyperOS ring auto-timeout (`RingFindServiceImpl4Sharechannel.mRingTimeOut`,
/// 0L placeholder in the decompiled ctor — the platform fills 30 s).
pub const DEFAULT_RING_TIMEOUT_MS: u64 = 30_000;

/// Host hook fired when the ring should audibly play. Receives the peer
/// device name for display; returns nothing — the service keeps state.
pub type RingHook = Arc<dyn Fn(&str) + Send + Sync>;

/// `RingFindServiceImpl4Sharechannel` — ring state machine plus notification
/// bookkeeping (`serverNotify` becomes `notify_log`).
pub struct RingFindShareChannelImpl {
    /// Whether this device is currently ringing.
    ringing: AtomicBool,
    /// Host ring trigger (default: `info!` placeholder log).
    ring_hook: RingHook,
    /// Status codes posted since construction (`n.a(status)` calls).
    notify_log: Mutex<Vec<i32>>,
    /// Milliseconds after which an auto-stop would fire. Kept for parity with
    /// the Java ctor arg; the Linux impl stops via `stop_ring`/`stop_all`.
    ring_timeout_ms: u64,
}

impl Default for RingFindShareChannelImpl {
    fn default() -> Self {
        Self::new(Arc::new(|device| {
            info!(device, "RingFind: ring requested (no host audio hook)");
        }))
    }
}

impl RingFindShareChannelImpl {
    pub fn new(ring_hook: RingHook) -> Self {
        Self {
            ringing: AtomicBool::new(false),
            ring_hook,
            notify_log: Mutex::new(Vec::new()),
            ring_timeout_ms: DEFAULT_RING_TIMEOUT_MS,
        }
    }

    pub fn with_ring_timeout(mut self, timeout_ms: u64) -> Self {
        self.ring_timeout_ms = timeout_ms;
        self
    }

    /// Java `z()` — `F.d() ? 100 : 101`.
    pub fn status(&self) -> i32 {
        if self.ringing.load(Ordering::SeqCst) {
            ring_state::RINGING
        } else {
            ring_state::IDLE
        }
    }

    pub fn is_ringing(&self) -> bool {
        self.ringing.load(Ordering::SeqCst)
    }

    /// Java `g0(userName, deviceName)` — begin ringing.
    /// Returns the status placed into the `[1, 1, status]` response.
    pub fn start_ring(&self, user_name: &str, device_name: &str) -> i32 {
        debug!(user_name, device_name, "RingFind: start ring");
        self.ringing.store(true, Ordering::SeqCst);
        (self.ring_hook)(device_name);
        self.push_notify(ring_state::STARTED);
        ring_state::RINGING
    }

    /// Tracks remote phone ringing state in the UI without triggering local PC audio.
    pub fn set_remote_ringing(&self, active: bool) -> i32 {
        self.ringing.store(active, Ordering::SeqCst);
        if active {
            ring_state::RINGING
        } else {
            ring_state::IDLE
        }
    }

    /// Java `I()` — stop ringing.
    /// Returns the status placed into the `[1, 2, status]` response.
    pub fn stop_ring(&self) -> i32 {
        debug!("RingFind: stop ring");
        self.ringing.store(false, Ordering::SeqCst);
        self.push_notify(ring_state::STOPPED);
        ring_state::IDLE
    }

    /// Auto-timeout / disconnect path (`c.i()` / `b.i()`).
    pub fn stop_for_timeout(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::TIMEOUT);
        }
    }

    /// Hard teardown used when the peer disconnects or asks us to stop.
    pub fn stop_all(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::FAILED);
        }
    }

    /// Java `A.a(status)` — status notifications delivered to the caller.
    pub fn push_notify(&self, status: i32) {
        self.notify_log.lock().unwrap().push(status);
    }

    /// Snapshot of posted status codes (test / diagnostics).
    pub fn notifications(&self) -> Vec<i32> {
        self.notify_log.lock().unwrap().clone()
    }

    /// Build the wire response for one decoded request packet.
    /// Mirrors `RequestHandlerService.c`.
    pub fn handle_request(&self, packet: &RingFindPacket) -> Option<Vec<u8>> {
        match packet {
            RingFindPacket::StartRing {
                user_name,
                device_name,
                ..
            } => Some(packets::response(
                method::START_RING,
                self.start_ring(user_name, device_name),
            )),
            RingFindPacket::StopRing { .. } => Some(packets::response(
                method::STOP_RING,
                self.stop_ring(),
            )),
            RingFindPacket::GetStatus => {
                let status = self.status();
                self.push_notify(status);
                Some(packets::response(method::GET_STATUS, status))
            }
            RingFindPacket::StopServiceRequest => {
                self.stop_all();
                None
            }
            RingFindPacket::Response { .. } => None,
        }
    }
}

/// `RingFindService` — `InterconnectService` + `SharedChannelHandler`.
///
/// On Android ringfind lives exclusively inside `shared_channel`; the Rust
/// side keeps a standalone `InterconnectService` impl so the runtime can
/// mount it directly too, and implements `SharedChannelHandler` so the same
/// instance can be registered into `SharedChannelService`.
pub struct RingFindService {
    impl_: Arc<RingFindShareChannelImpl>,
    /// Response sink injected by the shared-channel runtime.
    sender: Mutex<Option<ChannelDataSender>>,
    /// Set once a peer asks us to stop (`STOP_SERVICE` path).
    stopped: AtomicBool,
}

impl Default for RingFindService {
    fn default() -> Self {
        Self::new(Arc::new(RingFindShareChannelImpl::default()))
    }
}

impl RingFindService {
    /// Build a standalone ring-find service around a shared state machine.
    pub fn new(impl_: Arc<RingFindShareChannelImpl>) -> Self {
        Self {
            impl_,
            sender: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }

    /// `RingFindServiceImpl4Sharechannel` wiring: register this service as the
    /// `ringfind` shared-channel handler. Responses flow back through
    /// `SharedChannelService`'s own outbound sink (handler return value), so
    /// no extra plumbing is needed here.
    pub fn attach_to_shared_channel(
        service: &Arc<RingFindService>,
        channel: &mut SharedChannelService,
    ) {
        channel.register_handler(service.clone());
    }

    /// Register a response sink used for `[1, method, status]` replies when
    /// the service is mounted standalone.
    pub fn set_reply_sender(&self, sender: ChannelDataSender) {
        *self.sender.lock().unwrap() = Some(sender);
    }

    fn reply(&self, peer_id: &str, bytes: Vec<u8>) {
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            sender(peer_id, bytes);
        }
    }

    /// The shared state machine (`RingFindServiceImpl4Sharechannel`).
    pub fn impl_handle(&self) -> Arc<RingFindShareChannelImpl> {
        self.impl_.clone()
    }

    /// Core dispatch used by both `on_payload_received` and the
    /// `SharedChannelHandler` face. Returns the response bytes, if any.
    pub fn handle_ringfind_bytes(&self, peer_id: &str, data: &[u8]) -> Option<Vec<u8>> {
        match RingFindPacket::decode(data) {
            Ok(packet) => {
                if packet.is_stop_service_signal() {
                    self.stopped.store(true, Ordering::SeqCst);
                    self.impl_.stop_all();
                    return None;
                }
                if self.stopped.load(Ordering::SeqCst) {
                    warn!(peer_id, "ringfind packet after stop signal, ignoring");
                    return None;
                }
                self.impl_.handle_request(&packet)
            }
            Err(error) => {
                debug!(peer_id, %error, "ringfind undecodable payload ignored");
                None
            }
        }
    }
}

impl SharedChannelHandler for RingFindService {
    fn handler_name(&self) -> &'static str {
        "ringfind"
    }

    fn handle_data(&self, device_id: &str, _channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
        self.handle_ringfind_bytes(device_id, data)
    }
}

impl InterconnectService for RingFindService {
    fn service_name(&self) -> &'static str {
        "ringfind"
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }

    async fn on_start(&self) -> Result<()> {
        info!("ringfind service started");
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        _transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(peer_id, "ringfind transport ready");
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        if let Some(response) = self.handle_ringfind_bytes(peer_id, payload) {
            self.reply(peer_id, response);
        }
        Ok(())
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        // Java `c.a()`: remote disconnect → stop ring, notify 300.
        self.impl_.stop_all();
        self.stopped.store(false, Ordering::SeqCst);
        debug!(peer_id, "ringfind peer disconnected");
    }

    async fn on_stop(&self) -> Result<()> {
        self.impl_.stop_all();
        info!("ringfind service stopped");
        Ok(())
    }
}

/// `RequestHandlerService` glue: the byte `[direction::REQUEST]`-first
/// filter Android applies before starting the handler service.
pub fn is_request_direction(data: &[u8]) -> bool {
    data.first() == Some(&direction::REQUEST)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn service_with_sink() -> (RingFindService, Arc<AtomicUsize>, Arc<Mutex<Vec<Vec<u8>>>>) {
        let ring_calls = Arc::new(AtomicUsize::new(0));
        let calls = ring_calls.clone();
        let impl_ = RingFindShareChannelImpl::new(Arc::new(move |dev| {
            assert_eq!(dev, "mi phone");
            calls.fetch_add(1, Ordering::SeqCst);
        }));
        let service = RingFindService::new(Arc::new(impl_));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = sent.clone();
        service.set_reply_sender(Arc::new(move |peer, bytes| {
            assert_eq!(peer, "peer-1");
            sink.lock().unwrap().push(bytes);
        }));
        (service, ring_calls, sent)
    }

    #[tokio::test]
    async fn start_ring_triggers_hook_and_response() {
        let (service, ring_calls, sent) = service_with_sink();
        let req = packets::start_ring_request("alice", "mi phone", 1_710_000_000_000);
        service.on_payload_received("peer-1", &req).await.unwrap();

        assert_eq!(ring_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.impl_.status(), ring_state::RINGING);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        match RingFindPacket::decode(&sent[0]).unwrap() {
            RingFindPacket::Response { method: m, status } => {
                assert_eq!(m, method::START_RING);
                assert_eq!(status, ring_state::RINGING);
            }
            _ => panic!("expected response packet"),
        }
    }

    #[tokio::test]
    async fn get_status_then_stop_flow() {
        let (service, _calls, sent) = service_with_sink();
        // Idle before anything.
        service
            .on_payload_received("peer-1", &RingFindPacket::GetStatus.encode())
            .await
            .unwrap();
        service
            .on_payload_received("peer-1", &packets::start_ring_request("u", "mi phone", 7))
            .await
            .unwrap();
        service
            .on_payload_received("peer-1", &RingFindPacket::GetStatus.encode())
            .await
            .unwrap();
        service
            .on_payload_received("peer-1", &packets::stop_ring_request(8))
            .await
            .unwrap();
        service
            .on_payload_received("peer-1", &RingFindPacket::GetStatus.encode())
            .await
            .unwrap();

        let sent = sent.lock().unwrap();
        let statuses: Vec<i32> = sent
            .iter()
            .filter_map(|b| match RingFindPacket::decode(b) {
                Ok(RingFindPacket::Response { status, .. }) => Some(status),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                ring_state::IDLE,
                ring_state::RINGING,
                ring_state::RINGING,
                ring_state::IDLE,
                ring_state::IDLE
            ]
        );
    }

    #[tokio::test]
    async fn stop_service_signal_halts_service() {
        let (service, _calls, sent) = service_with_sink();
        service
            .on_payload_received("peer-1", &packets::stop_service_notify())
            .await
            .unwrap();
        assert!(service.stopped.load(Ordering::SeqCst));
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(
            service.handle_ringfind_bytes("peer-1", &RingFindPacket::GetStatus.encode()),
            None
        );
        service.on_connection_closed("peer-1").await;
        assert!(!service.stopped.load(Ordering::SeqCst));
        assert!(service
            .handle_ringfind_bytes("peer-1", &RingFindPacket::GetStatus.encode())
            .is_some());
    }

    #[test]
    fn notify_log_records_transitions() {
        let impl_ = RingFindShareChannelImpl::default();
        impl_.start_ring("u", "d");
        impl_.stop_for_timeout();
        impl_.stop_all();
        assert_eq!(
            impl_.notifications(),
            vec![ring_state::STARTED, ring_state::TIMEOUT]
        );
    }

    #[test]
    fn handler_claims_only_valid_packets() {
        let service = RingFindService::default();
        assert!(SharedChannelHandler::handle_data(&service, "p", 0, &[0, 3]).is_some());
        assert!(SharedChannelHandler::handle_data(&service, "p", 0, &[0xff]).is_none());
    }
}
