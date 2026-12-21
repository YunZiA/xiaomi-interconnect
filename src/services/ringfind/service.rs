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

use tracing::{debug, info, warn};

use super::packet::{method, packets, ring_state, RingFindPacket};
use crate::services::shared_channel::{
    SharedChannelHandler, SharedChannelService,
};
use crate::services::{service_mask, InterconnectService};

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
    /// Most recent remote terminal/error response and its UI event sequence.
    last_peer_status: Mutex<Option<(u64, i32)>>,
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
            last_peer_status: Mutex::new(None),
        }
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
        self.push_notify(ring_state::RINGING);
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
        self.push_notify(ring_state::IDLE);
        ring_state::IDLE
    }

    /// Auto-timeout / disconnect path (`c.i()` / `b.i()`).
    pub fn stop_for_timeout(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::RING_TIMEOUT);
        }
    }

    /// Hard teardown used when the peer disconnects or asks us to stop.
    pub fn stop_all(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::RING_INTERRUPT);
        }
    }

    /// Java `A.a(status)` — status notifications delivered to the caller.
    pub fn push_notify(&self, status: i32) {
        self.notify_log.lock().unwrap().push(status);
    }
    /// Record a response received from the remote RingFind peer.
    pub fn record_peer_response(&self, method: u8, status: i32) {
        match status {
            ring_state::RINGING => self.ringing.store(true, Ordering::SeqCst),
            ring_state::IDLE
            | ring_state::ERROR
            | ring_state::NOT_SUPPORT
            | ring_state::RING_INTERRUPT
            | ring_state::LOSS_AUDIO_FOCUS
            | ring_state::RING_TIMEOUT
            | ring_state::STOP_RING_BY_USER
            | ring_state::STOP_SERVICE_STATUS => self.ringing.store(false, Ordering::SeqCst),

            _ => {}
        }

        if let Some(message) = ring_state::user_message(status) {
            let mut last = self.last_peer_status.lock().unwrap();
            let sequence = last
                .as_ref()
                .map_or(1, |(sequence, _)| sequence.wrapping_add(1).max(1));
            *last = Some((sequence, status));
            info!(method, status, message, "Remote RingFind status received");
        }
    }

    /// Latest terminal/error status for snapshot-driven UI notifications.
    pub fn latest_peer_status(&self) -> Option<(u64, i32)> {
        *self.last_peer_status.lock().unwrap()
    }

    /// Snapshot of posted status codes (test / diagnostics).
#[cfg(target_os = "linux")]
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
            RingFindPacket::Response { method, status } => {
                self.record_peer_response(*method, *status);
                None
            }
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





}


#[cfg(test)]
mod tests {
    use super::{method, ring_state, RingFindPacket, RingFindShareChannelImpl};
    use std::sync::Arc;

    #[test]
    fn remote_errors_clear_ring_state_and_publish_sequenced_messages() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.set_remote_ringing(true);

        assert!(service
            .handle_request(&RingFindPacket::Response {
                method: method::START_RING,
                status: ring_state::NOT_SUPPORT,
            })
            .is_none());
        assert!(!service.is_ringing());
        assert_eq!(
            ring_state::user_message(ring_state::NOT_SUPPORT),
            Some("对方设备不支持响铃查找")
        );
        assert_eq!(
            service.latest_peer_status(),
            Some((1, ring_state::NOT_SUPPORT))
        );

        for (sequence, status, message) in [
            (2, ring_state::ERROR, "对方响铃查找失败"),
            (3, ring_state::RING_INTERRUPT, "对方响铃已中断"),
            (
                4,
                ring_state::LOSS_AUDIO_FOCUS,
                "对方因音频焦点丢失停止响铃",
            ),
            (5, ring_state::RING_TIMEOUT, "对方响铃查找超时"),
            (6, ring_state::STOP_RING_BY_USER, "对方已手动停止响铃"),
        ] {
            service.record_peer_response(method::START_RING, status);
            assert_eq!(service.latest_peer_status(), Some((sequence, status)));
            assert_eq!(ring_state::user_message(status), Some(message));
        }
    }

    /// 304 停止服务哨兵清除响铃状态，但不生成面向用户的提示事件。
    #[test]
    fn stop_service_sentinel_clears_remote_ringing_without_toast() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.set_remote_ringing(true);

        service.record_peer_response(method::STOP_SERVICE, ring_state::STOP_SERVICE_STATUS);

        assert!(!service.is_ringing());
        assert_eq!(service.latest_peer_status(), None);
    }
}
