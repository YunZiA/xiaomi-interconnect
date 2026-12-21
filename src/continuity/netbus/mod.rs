//! 小米 NetBus 的设备标识、发现模型与公共会话协议。

pub use interconnect_core::sdk::protocol::ble_session;
pub use interconnect_core::sdk::protocol::{options, peer};
pub mod routes;
pub mod service;
pub(crate) use interconnect_core::sdk::protocol::session_registry;
pub(crate) mod lifecycle;
