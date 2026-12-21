//! 应用 P2P 路由交接适配。通用资源所有权与过期策略由 SDK 管理。

use crate::continuity::{channel_rpc::ChannelRpcServer, netbus::peer::PeerIdentity};
use interconnect_core::{
    driver_api::{BlePeripheralId, StopToken},
    sdk::protocol::p2p::P2pHandoffStore,
};

#[derive(Clone, PartialEq, Eq, Hash)]
enum Owner {
    Wlan(String),
    BleInbound(String),
    BleOutbound(BlePeripheralId),
}

/// 同一逻辑 ID 可同时存在于不同已认证设备或 BLE 物理链路上。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct P2pHandoffKey {
    owner: Owner,
    conn_id: u32,
}

impl P2pHandoffKey {
    pub(crate) fn wlan(peer: &PeerIdentity, conn_id: u32) -> Self {
        Self { owner: Owner::Wlan(peer.cert_did.clone()), conn_id }
    }

    pub(crate) fn ble_inbound(connection: &str, conn_id: u32) -> Self {
        Self { owner: Owner::BleInbound(connection.into()), conn_id }
    }

    pub(crate) fn ble_outbound(peripheral: BlePeripheralId, conn_id: u32) -> Self {
        Self { owner: Owner::BleOutbound(peripheral), conn_id }
    }
}

pub(crate) struct PendingP2pRoute {
    pub(crate) service_name: String,
    pub(crate) server: Option<ChannelRpcServer>,
}

pub(crate) struct P2pChannelHandoff {
    store: P2pHandoffStore<P2pHandoffKey, PendingP2pRoute, ChannelRpcServer>,
}

impl P2pChannelHandoff {
    pub(super) fn new(stop: StopToken) -> Self {
        Self { store: P2pHandoffStore::new(stop) }
    }

    pub(super) fn clear(&self) {
        self.store.clear();
    }

    pub(super) fn remember_failed_p2p_channel_server(&self, key: P2pHandoffKey, server: ChannelRpcServer) {
        self.store.remember_failed(key, server);
    }

    pub fn take_failed_p2p_channel_server(&self, key: &P2pHandoffKey) -> Option<ChannelRpcServer> {
        self.store.take_failed(key)
    }

    pub fn register_pending_p2p_channel_server(&self, key: P2pHandoffKey, private_data: &[u8], service_name: &str) {
        use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService};
        let Some(service) = supported_logical_service(service_name) else { return; };
        let is_mishare = matches!(service, SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare);
        // 某些已验证互传路由的 private_data 是业务 JSON，而非 ChannelUserInfo。
        // 即使尚未出现端口请求，也保存精确的已协商服务名供 P2P 后续建链使用。
        let server = (!private_data.is_empty()).then(|| {
            ChannelRpcServer::from_connection_private_data_for_service(private_data, is_mishare).ok()
        }).flatten();
        self.store.register_pending(key, PendingP2pRoute {
            service_name: service_name.into(),
            server,
        });
    }

    pub(super) fn take_pending_route(&self, key: &P2pHandoffKey) -> Option<PendingP2pRoute> {
        self.store.take_pending(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::channel_rpc::ChannelRpcClient;

    #[test]
    fn pending_service_binding_survives_non_channel_private_data_and_is_peer_scoped() {
        let handoff = P2pChannelHandoff::new(Default::default());
        let first = P2pHandoffKey::ble_inbound("fixture-a", 123);
        let second = P2pHandoffKey::ble_inbound("fixture-b", 123);
        handoff.register_pending_p2p_channel_server(first.clone(), b"{}", "pcmanager:miLyraShareTransfer");
        let private = ChannelRpcClient::new().connection_private_data();
        handoff.register_pending_p2p_channel_server(second.clone(), &private, "com.milink.service:universalClipboard");
        let a = handoff.take_pending_route(&first).unwrap();
        assert_eq!(a.service_name, "pcmanager:miLyraShareTransfer");
        assert!(a.server.is_none());
        let b = handoff.take_pending_route(&second).unwrap();
        assert_eq!(b.service_name, "com.milink.service:universalClipboard");
        assert!(b.server.is_some());
        assert!(handoff.take_pending_route(&first).is_none());
    }
}
