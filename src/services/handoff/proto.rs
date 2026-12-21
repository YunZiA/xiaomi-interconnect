//! 应用接续（Handoff）protobuf 报文定义，对齐 `com.milink.service` 中的
//! `com.xiaomi.dist.handoff.proto`。
//!
//! 线缆布局：`miHandoff` 通道上的每帧均为 [`MessagePacket`] 信封，
//! 其中 `path` 指定 RPC 端点，`messageData` 承载对应端点的 protobuf 载荷。

use prost::Message;

/// `ho_MessageBus` / `ho_HandoffExecProcessManager` 注册的 RPC 路径常量。
pub mod path {
    /// 对端请求本机开始执行接续任务（载荷为 `StartTaskMessage`）。
    pub const START_TASK: &str = "/handoff_exec/start_task";
    /// 对端请求本机开始投射应用任务（载荷为 `StartCastMessage`）。
    pub const START_CAST: &str = "/handoff_exec/start_cast";
    /// 任务执行结果回传（载荷为 `CastResultMessage`）。
    pub const NOTIFY_CAST_ON_RESULT: &str = "/handoff_exec/notify_cast_on_result";
    /// 请求会话的 deep link / app link（`LinkInfoRequest` → `LinkInfoResponse`）。
    pub const LINK_INFO: &str = "/handoff_session/link_info";
    /// 通知会话迁移结果（载荷为 `SessionTransferResultMessage`）。
    pub const NOTIFY_TRANSFER_RESULT: &str = "/handoff_session/notify_transfer_result";
    /// 远端任务列表变更通知。
    pub const TASK_CHANGE: &str = "/handoff_remote/task_change";
}

/// 通用接续 RPC 信封（对应 `HandoffMessageData.MessagePacket`）。
#[derive(Clone, PartialEq, Message)]
pub struct MessagePacket {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(bytes = "vec", tag = "2")]
    pub message_data: Vec<u8>,
}

/// 请求对端按 `task_id` 恢复任务（对应 `HandoffExecProto.StartTaskMessage`）。
#[derive(Clone, PartialEq, Message)]
pub struct StartTaskMessage {
    #[prost(int32, tag = "1")]
    pub task_id: i32,
}

/// 请求对端投射应用任务（对应 `HandoffExecProto.StartCastMessage`）。
#[derive(Clone, PartialEq, Message)]
pub struct StartCastMessage {
    #[prost(int32, tag = "1")]
    pub task_id: i32,
    #[prost(int32, tag = "2")]
    pub session_id: i32,
    #[prost(string, tag = "3")]
    pub app_name: String,
}

/// 汇报给发起 `start_cast` / `start_task` 对端的执行结果（对应 `HandoffExecProto.CastResultMessage`）。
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
