//! 小米互传线路模型和控制分发入口。
//!
//! 数据帧、Protobuf 控制模型和 Express 封装各自独立；控制分发器负责传输实例的业务状态。

mod control;
mod data;
mod express;
mod messages;
pub(crate) mod wlan_express;

pub(crate) use control::{handle_mishare_control_frame_with_decision, socket_confirmation_alive};
pub use control::{
    DefaultTransferPolicy, MishareControlSession, TransferPolicy,
    try_handle_mishare_control_frame_for_peer,
};
pub use data::*;
pub use express::*;
pub use messages::*;
