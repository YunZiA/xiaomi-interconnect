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
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::services::messenger::{
    packet_type, Packet as MessengerPacket, CATEGORY_PREFIX, CROSS_DEVICE_PROTO_VERSION,
};
use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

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
    pub const UNKNOWN: i32 = 0;
    pub const SUCCESS: i32 = 1;
    pub const BUSY_SERVICE: i32 = 6;
    pub const UNCONFIRMED: i32 = 8;
    pub const NOT_AVAILABLE: i32 = 9;
    pub const UNABLE_PROCESS: i32 = 12;
    pub const NOT_SUPPORT: i32 = 16;

    pub const ERR_UNSUPPORTED: i32 = NOT_SUPPORT;
    pub const ERR_EXECUTION: i32 = UNABLE_PROCESS;
    pub const ERR_NO_SUCH_TASK: i32 = NOT_AVAILABLE;
}

/// Event handed to the [`HandoffExecutor`] implementation.
#[derive(Debug, Clone)]
pub enum HandoffExecRequest {
    StartTask { task_id: i32 },
    StartCast {
        task_id: i32,
        session_id: i32,
        app_name: String,
    },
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
    pub task_id: i32,
    pub state: HandoffTaskState,
    pub last_result_code: i32,
}

/// `miHandoff` service: handoff task execution + result reporting.
pub struct HandoffService {
    local_device_id: String,
    executor: Arc<dyn HandoffExecutor>,
    tasks: Mutex<HashMap<i32, HandoffTask>>,
    seq_gen: AtomicI32,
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
            seq_gen: AtomicI32::new(1),
            outbound_tx: tx,
            outbound_rx: Mutex::new(rx),
        }
    }

    /// Current state of a tracked task (`task_id` key).
    pub fn task_state(&self, task_id: i32) -> Option<HandoffTaskState> {
        self.tasks.lock().unwrap().get(&task_id).map(|t| t.state)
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

    /// Ask the peer to execute `task_id` (`start_task` RPC).
    pub fn request_start_task(&self, task_id: i32) {
        self.enqueue(MessagePacket {
            path: path::START_TASK.into(),
            message_data: StartTaskMessage { task_id }.encode_to_vec(),
        });
        self.upsert_task(0, task_id, HandoffTaskState::Starting, 0);
    }

    /// Ask the peer to cast `task_id` in `session_id` (`start_cast` RPC).
    pub fn request_start_cast(&self, session_id: i32, task_id: i32, app_name: &str) {
        self.enqueue(MessagePacket {
            path: path::START_CAST.into(),
            message_data: StartCastMessage {
                task_id,
                session_id,
                app_name: app_name.to_string(),
            }
            .encode_to_vec(),
        });
        self.upsert_task(session_id, task_id, HandoffTaskState::Starting, 0);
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

    /// Request link info for a session (`/handoff_session/link_info` RPC).
    pub fn request_link_info(&self, session_id: i32) {
        let seq_id = self.seq_gen.fetch_add(1, Ordering::Relaxed);
        let body = MessagePacket {
            path: path::LINK_INFO.into(),
            message_data: LinkInfoRequest { session_id }.encode_to_vec(),
        }
        .encode_to_vec();
        self.enqueue_envelope(MessengerPacket::request(
            HANDOFF_MESSENGER_CATEGORY,
            seq_id,
            &self.local_device_id,
            body,
        ));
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
            task_id,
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
            .execute(&HandoffExecRequest::StartTask { task_id: msg.task_id });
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
        let (code, text) = self.executor.execute(&HandoffExecRequest::StartCast {
            task_id: msg.task_id,
            session_id: msg.session_id,
            app_name: msg.app_name.clone(),
        });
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
                let inner = MessagePacket::decode(&env.content)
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

    async fn on_start(&self) -> Result<()> {
        info!("Handoff service started (miHandoff)");
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        _transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(peer_id, "Transport ready for handoff channel");
        Ok(())
    }


    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        self.handle_payload(peer_id, payload)
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        debug!(peer_id, "Handoff peer connection closed");
        self.tasks.lock().unwrap().clear();
    }

    async fn on_stop(&self) -> Result<()> {
        info!("Handoff service stopped");
        self.tasks.lock().unwrap().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingExecutor {
        calls: AtomicUsize,
        result: (i32, String),
    }

    impl HandoffExecutor for RecordingExecutor {
        fn execute(&self, _request: &HandoffExecRequest) -> (i32, String) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }
    }

    fn frame(p: &str, data: Vec<u8>) -> Vec<u8> {
        let inner = MessagePacket {
            path: p.to_string(),
            message_data: data,
        }
        .encode_to_vec();
        MessengerPacket::message(HANDOFF_MESSENGER_CATEGORY, "peerA", inner).encode_to_vec()
    }

    #[tokio::test]
    async fn start_cast_executes_and_reports_result() {
        let exec = Arc::new(RecordingExecutor {
            calls: AtomicUsize::new(0),
            result: (result_code::SUCCESS, "cast started".into()),
        });
        let svc = HandoffService::with_executor(exec.clone());

        let req = frame(
            path::START_CAST,
            StartCastMessage {
                task_id: 7,
                session_id: 9,
                app_name: "com.miui.gallery".into(),
            }
            .encode_to_vec(),
        );
        svc.on_payload_received("peerA", &req).await.unwrap();

        assert_eq!(exec.calls.load(Ordering::Relaxed), 1);
        assert_eq!(svc.task_state(7), Some(HandoffTaskState::Completed));

        let out = svc.drain_outbound();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].category, HANDOFF_MESSENGER_CATEGORY);
        let inner = MessagePacket::decode(&out[0].content).unwrap();
        assert_eq!(inner.path, path::NOTIFY_CAST_ON_RESULT);
        let res = CastResultMessage::decode(&inner.message_data).unwrap();
        assert_eq!(res.task_id, 7);
        assert_eq!(res.session_id, 9);
        assert_eq!(res.result_code, result_code::SUCCESS);
    }

    #[tokio::test]
    async fn start_task_failure_marks_failed_and_notifies_transfer_result() {
        let exec = Arc::new(RecordingExecutor {
            calls: AtomicUsize::new(0),
            result: (result_code::ERR_EXECUTION, "boom".into()),
        });
        let svc = HandoffService::with_executor(exec);

        let req = frame(
            path::START_TASK,
            StartTaskMessage { task_id: 3 }.encode_to_vec(),
        );
        svc.on_payload_received("peerA", &req).await.unwrap();
        assert_eq!(svc.task_state(3), Some(HandoffTaskState::Failed));
        let out = svc.drain_outbound();
        assert_eq!(out.len(), 1);
        let inner = MessagePacket::decode(&out[0].content).unwrap();
        assert_eq!(inner.path, path::NOTIFY_TRANSFER_RESULT);
        let tr = SessionTransferResultMessage::decode(&inner.message_data).unwrap();
        assert_eq!(tr.session_id, 3);
        assert_eq!(tr.code, result_code::ERR_EXECUTION);
    }

    #[tokio::test]
    async fn outbound_requests_and_inbound_result() {
        let svc = HandoffService::new();
        svc.request_start_cast(2, 4, "com.x.app");
        svc.request_start_task(4);
        let out = svc.drain_outbound();
        assert_eq!(out.len(), 2);
        let pkt0 = MessagePacket::decode(&out[0].content).unwrap();
        let pkt1 = MessagePacket::decode(&out[1].content).unwrap();
        assert_eq!(pkt0.path, path::START_CAST);
        assert_eq!(pkt1.path, path::START_TASK);
        assert_eq!(svc.task_state(4), Some(HandoffTaskState::Starting));

        // Peer reports completion (`result_code = 1`, `DistCodes.SUCC`).
        let res = frame(
            path::NOTIFY_CAST_ON_RESULT,
            CastResultMessage {
                session_id: 2,
                task_id: 4,
                result_code: result_code::SUCCESS,
                result_msg: "ok".into(),
            }
            .encode_to_vec(),
        );
        svc.on_payload_received("peerA", &res).await.unwrap();
        assert_eq!(svc.task_state(4), Some(HandoffTaskState::Completed));
    }

    #[tokio::test]
    async fn link_info_reply_is_empty_response() {
        let svc = HandoffService::new();
        let req_inner = MessagePacket {
            path: path::LINK_INFO.into(),
            message_data: LinkInfoRequest { session_id: 5 }.encode_to_vec(),
        }
        .encode_to_vec();
        let req = MessengerPacket::request(HANDOFF_MESSENGER_CATEGORY, 17, "peerA", req_inner)
            .encode_to_vec();
        svc.on_payload_received("peerA", &req).await.unwrap();
        let out = svc.drain_outbound();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].r#type, packet_type::RESPONSE);
        assert_eq!(out[0].seq_id, 17);
        assert_eq!(out[0].response_code, result_code::SUCCESS);
        let resp = LinkInfoResponse::decode(&out[0].content).unwrap();
        assert!(resp.deeplink.is_empty() && resp.applink.is_empty());
    }
}
