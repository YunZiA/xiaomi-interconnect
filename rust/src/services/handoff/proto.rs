//! Handoff (app 接续) protobuf messages aligned with
//! `com.xiaomi.dist.handoff.proto` in `com.milink.service`.
//!
//! Wire layout: every frame on the `miHandoff` channel is a
//! [`MessagePacket`] envelope; `path` selects the RPC endpoint and
//! `messageData` carries the endpoint-specific proto body.

use anyhow::{Context, Result};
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

macro_rules! impl_codec {
    ($t:ty) => {
        impl $t {
            pub fn encode_to_vec(&self) -> Vec<u8> {
                <Self as Message>::encode_to_vec(self)
            }
            pub fn decode(bytes: &[u8]) -> Result<Self> {
                <Self as Message>::decode(bytes)
                    .context(concat!("failed to decode ", stringify!($t)))
            }
        }
    };
}

impl_codec!(MessagePacket);
impl_codec!(StartTaskMessage);
impl_codec!(StartCastMessage);
impl_codec!(CastResultMessage);
impl_codec!(LinkInfoRequest);
impl_codec!(LinkInfoResponse);
impl_codec!(SessionTransferResultMessage);
impl_codec!(StateDataRequest);
impl_codec!(StateDataResponse);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_packet_roundtrip() {
        let pkt = MessagePacket {
            path: path::START_CAST.into(),
            message_data: StartCastMessage {
                task_id: 11,
                session_id: 22,
                app_name: "com.miui.notes".into(),
            }
            .encode_to_vec(),
        };
        let back = MessagePacket::decode(&pkt.encode_to_vec()).unwrap();
        assert_eq!(back, pkt);
        let inner = StartCastMessage::decode(&back.message_data).unwrap();
        assert_eq!(inner.task_id, 11);
        assert_eq!(inner.session_id, 22);
        assert_eq!(inner.app_name, "com.miui.notes");
    }

    #[test]
    fn exec_messages_roundtrip() {
        let start = StartTaskMessage { task_id: -3 };
        assert_eq!(StartTaskMessage::decode(&start.encode_to_vec()).unwrap(), start);

        let result = CastResultMessage {
            session_id: 5,
            task_id: 6,
            result_code: -9,
            result_msg: "cast failed".into(),
        };
        assert_eq!(
            CastResultMessage::decode(&result.encode_to_vec()).unwrap(),
            result
        );
    }

    #[test]
    fn session_messages_roundtrip() {
        let req = LinkInfoRequest { session_id: 77 };
        assert_eq!(LinkInfoRequest::decode(&req.encode_to_vec()).unwrap(), req);

        let resp = LinkInfoResponse {
            deeplink: "mixin://notes/1".into(),
            applink: "https://i.mi.com/notes/1".into(),
        };
        assert_eq!(LinkInfoResponse::decode(&resp.encode_to_vec()).unwrap(), resp);

        let tr = SessionTransferResultMessage {
            session_id: 3,
            code: 0,
            message: "ok".into(),
        };
        assert_eq!(
            SessionTransferResultMessage::decode(&tr.encode_to_vec()).unwrap(),
            tr
        );

        let sd = StateDataResponse {
            state_data: vec![1, 2, 3, 4],
        };
        assert_eq!(StateDataResponse::decode(&sd.encode_to_vec()).unwrap(), sd);
    }
}
