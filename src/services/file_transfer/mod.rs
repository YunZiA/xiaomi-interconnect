//! CrossFileShare / MiShare 文件传输服务与协议栈。

pub mod engine;
pub(crate) mod confirmation;
mod receive_gate;
pub(crate) mod channel_inbound;
pub(crate) mod channel_socket;
pub(crate) mod channel_adapter;
mod channel_wire;
pub mod media_converter;
pub mod pc_http;
pub mod protocol;

pub use engine::FileTransferEngine;
pub use media_converter::postprocess_received_file;
pub use pc_http::PcPushClient;
pub(crate) mod ble_gatt;
mod ble_upgrade;
pub(crate) mod ble_peripheral;
