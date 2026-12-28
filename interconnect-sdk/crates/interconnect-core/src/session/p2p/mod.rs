//! Wi-Fi Direct 上的专用逻辑会话，共用传输层的介质策略、控制帧及网络关联。

mod data;
mod dial;
mod handoff;
mod inbound;
mod routes;
mod server;
#[cfg(test)]
mod tests;

pub use data::P2pDataChannel;
pub use dial::{P2pDial, P2pOpening};
pub use handoff::{P2pHandoff, P2pLocal};
pub use inbound::{server_endpoint, P2pClient, P2pServices, P2pSocket};
pub(crate) use inbound::{run_wlan_upgrade, WlanP2pUpgradeRun};
pub use server::PreparedOutboundLocalGo;
pub(crate) use server::{run_wlan_server_upgrade, LocalP2pGoGuard, WlanP2pServerUpgradeRun};
