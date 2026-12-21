//! CrossDeviceMessenger request/response envelope and category-routing service.
//!
//! Mirrors `com.xiaomi.dist.messenger` from HyperOS (`com.milink.service`):
//! - `Packet` proto from `dist/messenger/proto/CrossDeviceData.java`
//! - Category registry dispatching like `impl/CrossDeviceMessageManager.java`
//!   (`CATEG:<service>:<channel>` keys routing MESSAGE/REQUEST/RESPONSE packets).
//!
//! Outbound packets are queued in an internal `mpsc` channel; the runtime
//! drains `outbound()` and forwards frames over the peer channel
//! (`send_length_prefixed`), mirroring `LyraCrossDeviceSession`'s channel send.

use anyhow::{bail, Context, Result};
use prost::Message;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::warn;

use crate::services::{service_mask, InterconnectService};

/// Wire packet protocol version used by `CrossDeviceProto.toPacket` (protoVersion = 1).
pub const CROSS_DEVICE_PROTO_VERSION: i32 = 1;

/// `CATEG:` prefix required by `createCrossDeviceClient`.
pub const CATEGORY_PREFIX: &str = "CATEG:";
/// Maximum category body length (`Pattern.matches("CATEG:[\\S]{1,120}")`).
pub const MAX_CATEGORY_BODY_LEN: usize = 120;


/// `com.xiaomi.dist.common.DistCodes` response codes used by
/// `CrossDeviceMessageManager`.
pub const DIST_CODE_UNKNOWN: i32 = 0;
pub const DIST_CODE_SUCC: i32 = 1;
/// Cross-device packet type values (`CrossDeviceData.PacketType`).
pub mod packet_type {
    pub const MESSAGE: i32 = 0;
    pub const REQUEST: i32 = 1;
    pub const RESPONSE: i32 = 2;
}

/// Envelope of every cross-device message, aligned with
/// `com.xiaomi.dist.messenger.proto.CrossDeviceData.Packet`.
#[derive(Clone, PartialEq, Message)]
pub struct Packet {
    #[prost(int32, tag = "1")]
    pub proto_version: i32,
    #[prost(string, tag = "2")]
    pub from_device: String,
    #[prost(int64, tag = "3")]
    pub timestamp: i64,
    #[prost(string, tag = "4")]
    pub category: String,
    #[prost(int32, tag = "5")]
    pub seq_id: i32,
    #[prost(int32, tag = "6")]
    pub r#type: i32,
    #[prost(int32, tag = "7")]
    pub response_code: i32,
    #[prost(bytes = "vec", tag = "8")]
    pub content: Vec<u8>,
}

impl Packet {
    /// Shared builder mirroring `CrossDeviceProto.toPacket`.
    fn build(
        packet_type: i32,
        seq_id: i32,
        category: &str,
        response_code: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self {
            proto_version: CROSS_DEVICE_PROTO_VERSION,
            from_device: local_device_id.to_string(),
            timestamp: now_millis(),
            category: category.to_string(),
            seq_id,
            r#type: packet_type,
            response_code,
            content,
        }
    }

    /// One-way MESSAGE packet (`toMessagePacket`).
    pub fn message(category: &str, local_device_id: &str, content: Vec<u8>) -> Self {
        Self::build(
            packet_type::MESSAGE,
            0,
            category,
            0,
            local_device_id,
            content,
        )
    }

    /// REQUEST packet carrying an auto-increment seq id (`toRequestPacket`).
#[cfg(target_os = "linux")]
    pub fn request(
        category: &str,
        seq_id: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self::build(
            packet_type::REQUEST,
            seq_id,
            category,
            0,
            local_device_id,
            content,
        )
    }

    /// RESPONSE packet echoing the request seq id (`toResponsePacket`).
    pub fn response(
        seq_id: i32,
        category: &str,
        response_code: i32,
        local_device_id: &str,
        content: Vec<u8>,
    ) -> Self {
        Self::build(
            packet_type::RESPONSE,
            seq_id,
            category,
            response_code,
            local_device_id,
            content,
        )
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    /// Parse a packet; returns `Err` on malformed data
    /// (`parseFrom` logs and returns null upstream).
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("failed to decode CrossDeviceData.Packet")
    }

    /// Validate basic envelope sanity before dispatch.
    pub fn validate(&self) -> Result<()> {
        if self.proto_version != CROSS_DEVICE_PROTO_VERSION {
            bail!("unsupported proto_version {}", self.proto_version);
        }
        let body = self
            .category
            .strip_prefix(CATEGORY_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("category must start with {CATEGORY_PREFIX}"))?;
        if body.is_empty()
            || body.len() > MAX_CATEGORY_BODY_LEN
            || body.chars().any(char::is_whitespace)
        {
            bail!("invalid category body {:?}", body);
        }
        if self.r#type < packet_type::MESSAGE || self.r#type > packet_type::RESPONSE {
            bail!("unknown packet type {}", self.r#type);
        }
        Ok(())
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Handler registered per packet category, equivalent to the
/// `CrossDeviceMessenger` client registered via `createCrossDeviceClient`.
///
/// `on_message` handles `PacketType.MESSAGE`; `on_request` handles
/// `PacketType.REQUEST` and returns the response payload bytes plus a
/// response code (`DIST_CODE_SUCC = 1` per `DistCodes.isSucc`).
pub trait CategoryHandler: Send + Sync {
    fn on_message(&self, from_device: &str, content: &[u8]);
    fn on_request(&self, from_device: &str, content: &[u8]) -> (i32, Vec<u8>);
}

/// Inbound packet routed to a registered category or to the outbound queue
/// if the frame is a RESPONSE to a request we issued.
#[derive(Debug)]
pub enum InboundEvent {
    /// RESPONSE packet correlated with a request we sent.
    Response,
    /// Unrouted packet (no category handler registered).
    Unhandled,
}

/// `CrossDeviceMessenger` category router implementing `InterconnectService`.
///
/// On Android the lyra service name is passed by callers into
/// `new CrossDeviceMessageManager(serviceName, ...)` /
/// `new LyraCrossDeviceSession(serviceName, ...)`. The first-party
/// CrossDeviceMessenger endpoint uses `miMessenger` (matching the `miHandoff`
/// naming convention used by the handoff bus); peers may override via
/// [`MessengerService::with_service_name`].
pub struct MessengerService {
    service_name: &'static str,
    local_device_id: String,
    handlers: Mutex<HashMap<String, Arc<dyn CategoryHandler>>>,
    pending_requests: Mutex<HashMap<i32, String>>,
    outbound_tx: mpsc::UnboundedSender<Vec<u8>>,
    outbound_rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    inbound: Mutex<std::collections::VecDeque<InboundEvent>>,
}

impl Default for MessengerService {
    fn default() -> Self {
        Self::new("")
    }
}

impl MessengerService {
    /// Create the router; `local_device_id` fills `Packet.fromDevice`.
    pub fn new(local_device_id: impl Into<String>) -> Self {
        Self::with_service_name("miMessenger", local_device_id)
    }

    /// Create the router with an explicit lyra service name, matching
    /// `LyraCrossDeviceSession(serviceName, ...)` semantics.
    pub fn with_service_name(
        service_name: &'static str,
        local_device_id: impl Into<String>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            service_name,
            local_device_id: local_device_id.into(),
            handlers: Mutex::new(HashMap::new()),
            pending_requests: Mutex::new(HashMap::new()),
            outbound_tx: tx,
            outbound_rx: Mutex::new(rx),
            inbound: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// Queue a one-way MESSAGE frame (`sendMessage`).
    pub fn send_message(&self, category: &str, content: &[u8]) -> Result<()> {
        let packet = Packet::message(category, &self.local_device_id, content.to_vec());
        packet.validate()?;
        self.outbound_tx.send(packet.encode_to_vec())?;
        Ok(())
    }

    /// Drain encoded frames that must be written to the peer channel.
    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut rx = self.outbound_rx.lock().unwrap();
        while let Ok(bytes) = rx.try_recv() {
            out.push(bytes);
        }
        out
    }

    /// Synchronous inbound entry used by the session dispatcher, mirroring
    /// `on_payload_received` without an async context.
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> anyhow::Result<()> {
        let packet = Packet::decode(payload)
            .map_err(|error| anyhow::anyhow!("invalid messenger packet: {error}"))?;
        if let Err(err) = packet.validate() {
            warn!(?err, %peer_id, "dropping invalid messenger packet");
            return Ok(());
        }
        self.dispatch(packet);
        Ok(())
    }

    fn dispatch(&self, packet: Packet) {
        match packet.r#type {
            packet_type::MESSAGE => {
                let handler = {
                    self.handlers
                        .lock()
                        .unwrap()
                        .get(&packet.category)
                        .cloned()
                };
                match handler {
                    Some(h) => h.on_message(&packet.from_device, &packet.content),
                    None => {
                        warn!(category = %packet.category, "no client to handle message");
                        self.inbound
                            .lock()
                            .unwrap()
                            .push_back(InboundEvent::Unhandled);
                    }
                }
            }
            packet_type::REQUEST => {
                let handler = {
                    self.handlers
                        .lock()
                        .unwrap()
                        .get(&packet.category)
                        .cloned()
                };
                match handler {
                    Some(h) => {
                        let (raw_code, body) =
                            h.on_request(&packet.from_device, &packet.content);
                        let code = if raw_code == DIST_CODE_UNKNOWN {
                            DIST_CODE_SUCC
                        } else {
                            raw_code
                        };
                        let resp = Packet::response(
                            packet.seq_id,
                            &packet.category,
                            code,
                            &self.local_device_id,
                            body,
                        );
                        if let Err(err) = self.outbound_tx.send(resp.encode_to_vec()) {
                            warn!(?err, "failed to queue messenger response");
                        }
                    }
                    None => {
                        warn!(category = %packet.category, "no client to handle request");
                        self.inbound
                            .lock()
                            .unwrap()
                            .push_back(InboundEvent::Unhandled);
                    }
                }
            }
            packet_type::RESPONSE => {
                let known = self
                    .pending_requests
                    .lock()
                    .unwrap()
                    .remove(&packet.seq_id)
                    .is_some();
                if known {
                    self.inbound
                        .lock()
                        .unwrap()
                        .push_back(InboundEvent::Response);
                } else {
                    warn!(
                        seq = packet.seq_id,
                        category = %packet.category,
                        "response handler not found for request"
                    );
                    self.inbound
                        .lock()
                        .unwrap()
                        .push_back(InboundEvent::Unhandled);
                }
            }
            _ => {}
        }
    }
}

impl InterconnectService for MessengerService {
    fn service_name(&self) -> &'static str {
        self.service_name
    }

    fn service_mask(&self) -> u32 {
        service_mask::MESSENGER
    }





}

