//! Handoff (app 接续) protobuf messages aligned with
//! `com.xiaomi.dist.handoff.proto` in `com.milink.service`.
//!
//! Wire layout: every frame on the `miHandoff` channel is a
//! [`MessagePacket`] envelope; `path` selects the RPC endpoint and
//! `messageData` carries the endpoint-specific proto body.

use prost::Message;

/// RPC paths registered by `ho_MessageBus` / `ho_HandoffExecProcessManager`.
pub mod path {
    /// Remote asks us to start executing a handoff task (`StartTaskMessage`).
    pub const START_TASK: &str = "/handoff_exec/start_task";
    /// Remote asks us to start casting a task (`StartCastMessage`).
    pub const START_CAST: &str = "/handoff_exec/start_cast";
    /// Execution result report (`CastResultMessage`).
    pub const NOTIFY_CAST_ON_RESULT: &str = "/handoff_exec/notify_cast_on_result";
    /// Request deep/app link for a session (`LinkInfoRequest` → `LinkInfoResponse`).
    pub const LINK_INFO: &str = "/handoff_session/link_info";
    /// Notify session transfer result (`SessionTransferResultMessage`).
    pub const NOTIFY_TRANSFER_RESULT: &str = "/handoff_session/notify_transfer_result";
    /// Remote task list change notification (opaque bundle bytes).
    pub const TASK_CHANGE: &str = "/handoff_remote/task_change";
}

/// `HandoffMessageData.MessagePacket` — universal handoff RPC envelope.
#[derive(Clone, PartialEq, Message)]
pub struct MessagePacket {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(bytes = "vec", tag = "2")]
    pub message_data: Vec<u8>,
}

/// `HandoffExecProto.StartTaskMessage` — ask the peer to resume task by id.
#[derive(Clone, PartialEq, Message)]
pub struct StartTaskMessage {
    #[prost(int32, tag = "1")]
    pub task_id: i32,
}

/// `HandoffExecProto.StartCastMessage` — ask the peer to cast an app task.
#[derive(Clone, PartialEq, Message)]
pub struct StartCastMessage {
    #[prost(int32, tag = "1")]
    pub task_id: i32,
    #[prost(int32, tag = "2")]
    pub session_id: i32,
    #[prost(string, tag = "3")]
    pub app_name: String,
}

/// `HandoffExecProto.CastResultMessage` — execution result reported back
/// to the device that issued start_cast/start_task.
#[derive(Clone, PartialEq, Message)]
pub struct CastResultMessage {
    #[prost(int32, tag = "1")]
    pub session_id: i32,
    #[prost(int32, tag = "2")]
    pub task_id: i32,
    #[prost(int32, tag = "3")]
    pub result_code: i32,
    #[prost(string, tag = "4")]
    pub result_msg: String,
}

/// `HandoffSessionProto.LinkInfoRequest`.
#[derive(Clone, PartialEq, Message)]
pub struct LinkInfoRequest {
    #[prost(int32, tag = "1")]
    pub session_id: i32,
}

/// `HandoffSessionProto.LinkInfoResponse`.
#[derive(Clone, PartialEq, Message)]
pub struct LinkInfoResponse {
    #[prost(string, tag = "1")]
    pub deeplink: String,
    #[prost(string, tag = "2")]
    pub applink: String,
}

/// `HandoffSessionProto.SessionTransferResultMessage`.
#[derive(Clone, PartialEq, Message)]
pub struct SessionTransferResultMessage {
    #[prost(int32, tag = "1")]
    pub session_id: i32,
    #[prost(int32, tag = "2")]
    pub code: i32,
    #[prost(string, tag = "3")]
    pub message: String,
}

/// `HandoffSessionProto.StateDataRequest`.
#[derive(Clone, PartialEq, Message)]
pub struct StateDataRequest {
    #[prost(int32, tag = "1")]
    pub session_id: i32,
}

/// `HandoffSessionProto.StateDataResponse`.
#[derive(Clone, PartialEq, Message)]
pub struct StateDataResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub state_data: Vec<u8>,
}
