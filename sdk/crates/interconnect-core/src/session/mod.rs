//! 通用物理同步、逻辑认证与会话信任状态。
pub mod constants;
pub mod identity;
pub mod route_validation;
pub mod protocol;
pub mod physical;
pub mod client_auth;
pub mod server_auth;
pub mod quick_auth;
pub mod ble_auth;
pub mod ble_central;
pub(crate) mod ble_topic;
pub mod ble_identity_refresh;
pub mod wlan_auth;
pub mod wlan_rpc;
mod wlan_topic;
pub(crate) use wlan_topic::NetworkingUpdate;
pub mod shared_routes;
