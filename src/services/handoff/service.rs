//! Handoff (接续) execution service implementing `InterconnectService`.
//!
//! Mirrors `ho_MessageBus` (`miHandoff` channel) +
//! `ho_HandoffExecProcessManager` / `ho_CastProcess`:
//! - Inbound `MessagePacket{path, messageData}` frames are routed by `path`.
//! - `start_task` / `start_cast` activate a `(session_id, task_id)` state
//!   machine; completion is reported back with `CastResultMessage` on
//!   `/handoff_exec/notify_cast_on_result`.
//! - Outbound frames are queued on `outbound()` for the runtime to send.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use prost::Message;

use crate::services::messenger::{
    packet_type, Packet as MessengerPacket, CATEGORY_PREFIX, CROSS_DEVICE_PROTO_VERSION,
};
use crate::services::{service_mask, InterconnectService};

use super::proto::{
    path, CastResultMessage, LinkInfoRequest, LinkInfoResponse, MessagePacket,
    SessionTransferResultMessage, StartCastMessage, StartTaskMessage, StateDataRequest,
    StateDataResponse,
};

/// `CrossDeviceMessenger` category used by `ho_MessageBus` (`b0.java:43, 315`).
pub const HANDOFF_MESSENGER_CATEGORY: &str = "CATEG:com.xiaomi.dist.service:handoff:message";
/// Local lifecycle of a handoff task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffTaskState {
    /// Task accepted, execution starting.
#[cfg(target_os = "linux")]
    Starting,
    /// Task actively running on this device.
    Running,
    /// Execution finished, result reported.
    Completed,
    /// Execution failed, error result reported.
    Failed,
}

/// Result code values from `com.xiaomi.dist.common.DistCodes` (`DistCodes.java:5-40`).
/// `DistCodes.isSucc(code)` is `code == 1`.
pub mod result_code {
    pub const SUCCESS: i32 = 1;
    pub const NOT_SUPPORT: i32 = 16;

    pub const ERR_UNSUPPORTED: i32 = NOT_SUPPORT;
}

/// Event handed to the [`HandoffExecutor`] implementation.
#[derive(Debug, Clone)]
pub enum HandoffExecRequest {
    StartTask,
    StartCast,
}

/// Pluggable executor that actually performs the handoff action
/// (e.g. launching the app, starting a mirror cast).
pub trait HandoffExecutor: Send + Sync {
    /// Execute the request; return `(result_code, result_msg)`.
    fn execute(&self, request: &HandoffExecRequest) -> (i32, String);
}

/// Default executor: no real app launcher is available, so every exec
/// request is answered as unsupported (fail-closed).
pub struct UnsupportedExecutor;

impl HandoffExecutor for UnsupportedExecutor {
    fn execute(&self, request: &HandoffExecRequest) -> (i32, String) {
        warn!(?request, "handoff exec unsupported on this platform");
        (
            result_code::ERR_UNSUPPORTED,
            "handoff exec not supported".to_string(),
        )
    }
}

/// Per-peer handoff task tracking record.
#[derive(Debug, Clone)]
pub struct HandoffTask {
    pub session_id: i32,
    pub state: HandoffTaskState,
    pub last_result_code: i32,
}

/// `miHandoff` service: handoff task execution + result reporting.
pub struct HandoffService {
    local_device_id: String,
    executor: Arc<dyn HandoffExecutor>,
    tasks: Mutex<HashMap<i32, HandoffTask>>,
    outbound_tx: mpsc::UnboundedSender<MessengerPacket>,
    outbound_rx: Mutex<mpsc::UnboundedReceiver<MessengerPacket>>,
}

impl Default for HandoffService {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoffService {
    pub fn new() -> Self {
        Self::with_executor(Arc::new(UnsupportedExecutor))
    }

    pub fn with_executor(executor: Arc<dyn HandoffExecutor>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            local_device_id: String::new(),
            executor,
            tasks: Mutex::new(HashMap::new()),
            outbound_tx: tx,
            outbound_rx: Mutex::new(rx),
        }
    }

    /// Queue an outbound `MessagePacket` wrapped in a `CrossDeviceData.Packet` (`MESSAGE`).
    fn enqueue(&self, packet: MessagePacket) {
        let env = MessengerPacket::message(
            HANDOFF_MESSENGER_CATEGORY,
            &self.local_device_id,
            packet.encode_to_vec(),
        );
        self.enqueue_envelope(env);
    }

    fn enqueue_envelope(&self, packet: MessengerPacket) {
        if let Err(err) = self.outbound_tx.send(packet) {
            warn!(?err, "handoff outbound queue closed");
        }
    }

    /// Report a completed local execution back to the requester
    /// (`/handoff_exec/notify_cast_on_result`).
    pub fn report_result(&self, session_id: i32, task_id: i32, code: i32, msg: &str) {
        self.enqueue(MessagePacket {
            path: path::NOTIFY_CAST_ON_RESULT.into(),
            message_data: CastResultMessage {
                session_id,
                task_id,
                result_code: code,
                result_msg: msg.to_string(),
            }
            .encode_to_vec(),
        });
        let state = if code == result_code::SUCCESS {
            HandoffTaskState::Completed
        } else {
            HandoffTaskState::Failed
        };
        self.upsert_task(session_id, task_id, state, code);
    }

    /// Notify the peer that a session transfer completed (`notify_transfer_result`).
    pub fn notify_transfer_result(&self, session_id: i32, code: i32, message: &str) {
        self.enqueue(MessagePacket {
            path: path::NOTIFY_TRANSFER_RESULT.into(),
            message_data: SessionTransferResultMessage {
                session_id,
                code,
                message: message.to_string(),
            }
            .encode_to_vec(),
        });
    }

    /// Drain queued outbound `CrossDeviceData.Packet` envelopes for the transport layer.
    pub fn drain_outbound(&self) -> Vec<MessengerPacket> {
        let mut out = Vec::new();
        let mut rx = self.outbound_rx.lock().unwrap_or_else(|e| e.into_inner());
        while let Ok(pkt) = rx.try_recv() {
            out.push(pkt);
        }
        out
    }
    fn upsert_task(&self, session_id: i32, task_id: i32, state: HandoffTaskState, code: i32) {
        let mut tasks = self.tasks.lock().unwrap();
        let entry = tasks.entry(task_id).or_insert(HandoffTask {
            session_id,
            state,
            last_result_code: code,
        });
        if session_id != 0 {
            entry.session_id = session_id;
        }
        entry.state = state;
        entry.last_result_code = code;
    }

    fn handle_start_task(&self, peer_id: &str, body: &[u8]) -> Result<()> {
        let msg = StartTaskMessage::decode(body)?;
        info!(peer_id, task_id = msg.task_id, "handoff start_task");
        self.upsert_task(0, msg.task_id, HandoffTaskState::Running, 0);
        let (code, text) = self
            .executor
            .execute(&HandoffExecRequest::StartTask);
        let state = if code == result_code::SUCCESS {
            HandoffTaskState::Completed
        } else {
            HandoffTaskState::Failed
        };
        self.upsert_task(0, msg.task_id, state, code);
        self.notify_transfer_result(msg.task_id, code, &text);
        Ok(())
    }

    fn handle_start_cast(&self, peer_id: &str, body: &[u8]) -> Result<()> {
        let msg = StartCastMessage::decode(body)?;
        info!(
            peer_id,
            task_id = msg.task_id,
            session_id = msg.session_id,
            "handoff start_cast"
        );
        self.upsert_task(msg.session_id, msg.task_id, HandoffTaskState::Running, 0);
        let (code, text) = self.executor.execute(&HandoffExecRequest::StartCast);
        self.report_result(msg.session_id, msg.task_id, code, &text);
        Ok(())
    }

    fn handle_cast_result(&self, peer_id: &str, body: &[u8]) -> Result<()> {
        let msg = CastResultMessage::decode(body)?;
        info!(
            peer_id,
            session_id = msg.session_id,
            task_id = msg.task_id,
            code = msg.result_code,
            "handoff cast result received"
        );
        let state = if msg.result_code == result_code::SUCCESS {
            HandoffTaskState::Completed
        } else {
            HandoffTaskState::Failed
        };
        self.upsert_task(msg.session_id, msg.task_id, state, msg.result_code);
        Ok(())
    }

    fn handle_link_info(&self, peer_id: &str, seq_id: i32, body: &[u8]) -> Result<()> {
        let msg = LinkInfoRequest::decode(body)?;
        debug!(peer_id, session_id = msg.session_id, "handoff link_info request");
        // `b0.java:112-117, 271-291` & `s.java:237-268`: return `LinkInfoResponse`
        // inside a `CrossDeviceData.Packet` (`PacketType::RESPONSE`, `response_code = 1`).
        self.enqueue_envelope(MessengerPacket::response(
            seq_id,
            HANDOFF_MESSENGER_CATEGORY,
            result_code::SUCCESS,
            &self.local_device_id,
            LinkInfoResponse::default().encode_to_vec(),
        ));
        Ok(())
    }

    fn handle_transfer_result(&self, peer_id: &str, body: &[u8]) -> Result<()> {
        let msg = SessionTransferResultMessage::decode(body)?;
        info!(
            peer_id,
            session_id = msg.session_id,
            code = msg.code,
            "handoff transfer result received"
        );
        Ok(())
    }

    fn handle_state_data(&self, peer_id: &str, seq_id: i32, body: &[u8]) -> Result<()> {
        let req = StateDataRequest::decode(body)?;
        debug!(peer_id, session_id = req.session_id, "handoff state_data request");
        self.enqueue_envelope(MessengerPacket::response(
            seq_id,
            HANDOFF_MESSENGER_CATEGORY,
            result_code::SUCCESS,
            &self.local_device_id,
            StateDataResponse::default().encode_to_vec(),
        ));
        Ok(())
    }

    /// Synchronous inbound entry used by the session dispatcher.
    /// Accepts both `CrossDeviceData.Packet`-wrapped frames (`b0.java`) and bare
    /// `MessagePacket` frames as a fallback.
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        let (seq_id, packet) = match MessengerPacket::decode(payload) {
            Ok(env)
                if env.proto_version == CROSS_DEVICE_PROTO_VERSION
                    && env.category.starts_with(CATEGORY_PREFIX)
                    && !env.content.is_empty() =>
            {
                if env.r#type == packet_type::RESPONSE {
                    debug!(peer_id, seq_id = env.seq_id, "handoff RPC response received");
                    return Ok(());
                }
                let inner = MessagePacket::decode(env.content.as_slice())
                    .context("bad inner handoff MessagePacket")?;
                (env.seq_id, inner)
            }
            _ => (
                0,
                MessagePacket::decode(payload).context("bad handoff envelope")?,
            ),
        };
        debug!(peer_id, path = %packet.path, "handoff packet received");
        match packet.path.as_str() {
            path::START_TASK => self.handle_start_task(peer_id, &packet.message_data),
            path::START_CAST => self.handle_start_cast(peer_id, &packet.message_data),
            path::NOTIFY_CAST_ON_RESULT => {
                self.handle_cast_result(peer_id, &packet.message_data)
            }
            path::LINK_INFO => self.handle_link_info(peer_id, seq_id, &packet.message_data),
            path::NOTIFY_TRANSFER_RESULT => {
                self.handle_transfer_result(peer_id, &packet.message_data)
            }
            "/handoff_session/state_data" => {
                self.handle_state_data(peer_id, seq_id, &packet.message_data)
            }
            path::TASK_CHANGE => {
                debug!(peer_id, "handoff remote task change");
                Ok(())
            }
            other => {
                warn!(peer_id, path = %other, "unknown handoff path");
                Ok(())
            }
        }
    }
}



impl InterconnectService for HandoffService {
    /// `ho_MessageBus.f23805i = "miHandoff"`.
    fn service_name(&self) -> &'static str {
        "miHandoff"
    }

    fn service_mask(&self) -> u32 {
        service_mask::HANDOFF
    }






}

