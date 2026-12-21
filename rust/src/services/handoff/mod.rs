//! Handoff (app 接续) service: `miHandoff` channel task execution & results.

pub mod proto;
pub mod service;

pub use proto::{
    path, CastResultMessage, LinkInfoRequest, LinkInfoResponse, MessagePacket,
    SessionTransferResultMessage, StartCastMessage, StartTaskMessage,
    StateDataRequest, StateDataResponse,
};
pub use service::{
    HandoffExecRequest, HandoffExecutor, HandoffService, HandoffTask, HandoffTaskState,
    UnsupportedExecutor,
};
