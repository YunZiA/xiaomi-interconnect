//! 小米互联协议内核。
//!
//! 对外公开两个核心入口：
//! - [`sdk`]：面向宿主应用与业务层的 SDK 引擎、服务注册表、主题消息与会话契约。
//! - [`driver_api`]：平台无关的 BLE、Wi-Fi P2P 与网络接口硬件驱动抽象。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod ble_proto;
mod gatt_wire;
mod message_center;
mod channel_rpc;
mod wire;
mod netbus;
mod delivery;
mod networking;
mod auth;
mod identity;
mod device_type;
mod discovery;
mod session;
mod util;
mod transport;
mod domain;
mod host_api;
mod service_contract;
mod events;
mod errors;
pub mod driver_api;
pub mod sdk;
