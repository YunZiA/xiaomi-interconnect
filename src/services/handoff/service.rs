//! 应用接续（Handoff）执行服务，实现 [`InterconnectService`]。
//!
//! 对齐 `ho_MessageBus`（`miHandoff` 通道）以及
//! `ho_HandoffExecProcessManager` / `ho_CastProcess`：
//! - 入站 `MessagePacket{path, messageData}` 帧按 `path` 路由；
//! - `start_task` / `start_cast` 驱动 `(session_id, task_id)` 状态机，完成后通过
//!   `/handoff_exec/notify_cast_on_result` 回传 `CastResultMessage`；
//! - 出站报文按对端设备入队，由传输层调用 `drain_outbound_for` 取出发送。

use crate::host::lock_policy::{CriticalMutex, LatchMutex};
use anyhow::{Context, Result};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tracing::{debug, info, warn};

use prost::Message;

use crate::services::messenger::{
    packet_type, Packet as MessengerPacket, CATEGORY_PREFIX, CROSS_DEVICE_PROTO_VERSION,
};
use crate::services::InterconnectService;

use super::proto::{
    path, CastResultMessage, LinkInfoRequest, LinkInfoResponse, MessagePacket,
    SessionTransferResultMessage, StartCastMessage, StartTaskMessage, StateDataRequest,
    StateDataResponse,
};

/// `ho_MessageBus` 使用的 `CrossDeviceMessenger` 分类键。
pub const HANDOFF_MESSENGER_CATEGORY: &str = "CATEG:com.xiaomi.dist.service:handoff:message";
/// 本地接续任务生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffTaskState {
    /// 已受理任务，准备开始执行。
#[cfg(target_os = "linux")]
    Starting,
    /// 任务正在本机运行。
    Running,
    /// 执行完成并已上报结果。
    Completed,
    /// 执行失败并已上报错误结果。
    Failed,
}

/// 接续结果码（来自 `com.xiaomi.dist.common.DistCodes`，`DistCodes.isSucc(code)` 为 `code == 1`）。
pub mod result_code {
    pub const SUCCESS: i32 = 1;
    pub const NOT_SUPPORT: i32 = 16;

    pub const ERR_UNSUPPORTED: i32 = NOT_SUPPORT;
}

/// 传递给 [`HandoffExecutor`] 的执行请求事件。
#[derive(Debug, Clone)]
pub enum HandoffExecRequest {
    StartTask,
    StartCast,
}

/// 实际执行接续动作的可插拔执行器抽象（如拉起应用或发起投屏）。
pub trait HandoffExecutor: Send + Sync {
    /// 执行请求并返回 `(result_code, result_msg)`。
    fn execute(&self, request: &HandoffExecRequest) -> (i32, String);
}

/// 默认执行器：当前平台无可用应用接续启动器，对所有执行请求按 fail-closed 返回不支持。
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

/// 按对端与任务维度的接续任务状态记录。
#[derive(Debug, Clone)]
pub struct HandoffTask {
    pub session_id: i32,
    pub state: HandoffTaskState,
    pub last_result_code: i32,
}

/// `miHandoff` 服务：接续任务执行与结果回传。
pub struct HandoffService {
    local_device_id: LatchMutex<String>,
    executor: Arc<dyn HandoffExecutor>,
    tasks: CriticalMutex<HashMap<(String, i32), HandoffTask>>,
    outbound: LatchMutex<HashMap<String, VecDeque<MessengerPacket>>>,
}

impl HandoffService {
    /// 保留已知接续请求的协议应答，不宣告尚未实现的本地任务执行能力。
    pub fn new(local_device_id: impl Into<String>) -> Self {
        Self::with_executor(local_device_id, Arc::new(UnsupportedExecutor))
    }

    pub fn with_executor(local_device_id: impl Into<String>, executor: Arc<dyn HandoffExecutor>) -> Self {
        Self {
            local_device_id: LatchMutex::new(local_device_id.into()),
            executor,
            tasks: CriticalMutex::new(HashMap::new(), "接续任务状态"),
            outbound: LatchMutex::default(),
        }
    }

    /// 旧身份发起的接续任务和回包不得进入新会话。
    pub(crate) fn replace_local_id(&self, id: &str) {
        self.tasks.teardown(|tasks| tasks.clear());
        self.outbound.with(|outbound| outbound.clear());
        self.local_device_id.with(|local| *local = id.to_owned());
    }

    /// 将包装在 `CrossDeviceData.Packet`（`MESSAGE` 类型）中的出站 `MessagePacket` 入队。
    fn enqueue(&self, peer: &str, packet: MessagePacket) {
        let local_id = self.local_device_id.with(|id| id.clone());
        let env = MessengerPacket::message(
            HANDOFF_MESSENGER_CATEGORY,
            &local_id,
            packet.encode_to_vec(),
        );
        self.enqueue_envelope(peer, env);
    }

    fn enqueue_envelope(&self, peer: &str, packet: MessengerPacket) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            outbound.entry(peer).or_default().push_back(packet);
        });
    }

    /// 向请求方回传本地执行完成结果（`/handoff_exec/notify_cast_on_result`）；
    /// 当同一 `(session_id, task_id)` 无法唯一确定对端路由时返回 `false`。
    pub fn report_result(&self, session_id: i32, task_id: i32, code: i32, msg: &str) -> bool {
        let Ok(tasks) = self.tasks.lock() else {
            return false;
        };
        let peers = tasks
            .iter()
            .filter(|((_, id), task)| *id == task_id && task.session_id == session_id)
            .map(|((peer, _), _)| peer.clone())
            .collect::<Vec<_>>();
        drop(tasks);
        if let [peer] = peers.as_slice() {
            self.report_result_for(peer, session_id, task_id, code, msg);
            true
        } else {
            warn!(session_id, task_id, "handoff result has no unique peer route");
            false
        }
    }

    pub fn report_result_for(&self, peer: &str, session_id: i32, task_id: i32, code: i32, msg: &str) {
        self.enqueue(peer, MessagePacket {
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
        self.upsert_task(peer, session_id, task_id, state, code);
    }

    /// 通知对端会话迁移结果（`/handoff_session/notify_transfer_result`）。
    pub fn notify_transfer_result(&self, peer: &str, session_id: i32, code: i32, message: &str) {
        self.enqueue(peer, MessagePacket {
            path: path::NOTIFY_TRANSFER_RESULT.into(),
            message_data: SessionTransferResultMessage {
                session_id,
                code,
                message: message.to_string(),
            }
            .encode_to_vec(),
        });
    }

    /// 取出待发往指定对端的出站 `CrossDeviceData.Packet` 信封。
    pub fn drain_outbound_for(&self, peer: &str) -> Vec<MessengerPacket> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            outbound
                .remove(&peer)
                .map_or_else(Vec::new, |queue| queue.into_iter().collect())
        })
    }

    pub(crate) fn requeue_outbound_for(&self, peer: &str, packets: Vec<MessengerPacket>) {
        if packets.is_empty() { return; }
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            let queue = outbound.entry(peer).or_default();
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }
    fn upsert_task(&self, peer: &str, session_id: i32, task_id: i32, state: HandoffTaskState, code: i32) {
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        let entry = tasks.entry((peer, task_id)).or_insert(HandoffTask {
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
        self.upsert_task(peer_id, 0, msg.task_id, HandoffTaskState::Running, 0);
        let (code, text) = self
            .executor
            .execute(&HandoffExecRequest::StartTask);
        let state = if code == result_code::SUCCESS {
            HandoffTaskState::Completed
        } else {
            HandoffTaskState::Failed
        };
        self.upsert_task(peer_id, 0, msg.task_id, state, code);
        self.notify_transfer_result(peer_id, msg.task_id, code, &text);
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
        self.upsert_task(peer_id, msg.session_id, msg.task_id, HandoffTaskState::Running, 0);
        let (code, text) = self.executor.execute(&HandoffExecRequest::StartCast);
        self.report_result_for(peer_id, msg.session_id, msg.task_id, code, &text);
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
        self.upsert_task(peer_id, msg.session_id, msg.task_id, state, msg.result_code);
        Ok(())
    }

    fn handle_link_info(&self, peer_id: &str, seq_id: i32, body: &[u8]) -> Result<()> {
        let msg = LinkInfoRequest::decode(body)?;
        debug!(peer_id, session_id = msg.session_id, "handoff link_info request");
        // 尚无真实会话链接，明确应答不支持，不以空链接冒充成功。
        let local_id = self.local_device_id.with(|id| id.clone());
        self.enqueue_envelope(peer_id, MessengerPacket::response(
            seq_id,
            HANDOFF_MESSENGER_CATEGORY,
            result_code::NOT_SUPPORT,
            &local_id,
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
        let local_id = self.local_device_id.with(|id| id.clone());
        self.enqueue_envelope(peer_id, MessengerPacket::response(
            seq_id,
            HANDOFF_MESSENGER_CATEGORY,
            result_code::NOT_SUPPORT,
            &local_id,
            StateDataResponse::default().encode_to_vec(),
        ));
        Ok(())
    }

    /// 会话分派器调用的同步入站入口：同时兼容 `CrossDeviceData.Packet` 封装帧与裸 `MessagePacket` 帧。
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
    /// 对应 `ho_MessageBus.f23805i = "miHandoff"`。
    fn service_name(&self) -> &'static str {
        "miHandoff"
    }

    fn service_mask(&self) -> u32 {
        0
    }






}

#[cfg(test)]
mod outbound_tests {
    use super::*;

    #[test]
    fn identical_task_ids_from_two_peers_keep_separate_replies() {
        let service = HandoffService::new("fixture-local");
        service.report_result_for("ABCDEF01", 10, 1, 0, "first");
        service.report_result_for("ABCDEF02", 10, 1, 0, "second");
        // 同一任务 ID 无法唯一确定对端时，不应向任意设备追加回复。
        service.report_result(10, 1, 0, "ambiguous");
        let a = service.drain_outbound_for("abcdef01");
        let b = service.drain_outbound_for("ABCDEF02");
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_ne!(a[0].content, b[0].content);
    }
}

