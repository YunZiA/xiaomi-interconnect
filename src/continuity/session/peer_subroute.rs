//! 对端主动打开的 WLAN 逻辑子路由。两种主连接方向共享通道服务器与 P2P 回退状态。

use super::bindings::SessionBindings;
use crate::continuity::{
    auth::{
        chain::SameAccountServerHandshake, d2d_cipher::DirectionalD2dKeys,
        trusted_auth::TrustedPeerCredential,
    },
    channel_rpc::{ChannelBusinessContext, ChannelRpcServer},
    identity::cert_enrol::DeviceIdentity,
    netbus::{
        peer::PeerIdentity,
        routes::{matches_logical_route, LogicalRouteMatch, PeerRoutePhase},
        service::SupportedLogicalService,
    },
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::{encode_connected_payload, encode_connected_payload_v2},
        netbus_frame::{
            LogiConnFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        },
        trans_packet::encode_trans_packet,
    },
};
use anyhow::bail;
use std::time::{Duration, Instant};

pub(super) struct PeerSubroute {
    /// 路由所属运行时目录；升级传输和重新认证不得切换到其他目录。
    pub(super) data_dir: std::path::PathBuf,
    pub(super) local_id: u8,
    pub(super) peer_id: u8,
    pub(super) logi_conn_id: u32,
    pub(super) phase: PeerRoutePhase,
    pub(super) service: SupportedLogicalService,
    pub(super) service_name: String,
    pub(super) opened_at: Instant,
    pub(super) channel_server: Option<ChannelRpcServer>,
    pub(super) channel_server_opened: bool,
    pub(super) identity: DeviceIdentity,
    pub(super) peer_candidates: Vec<TrustedPeerCredential>,
    pub(super) auth_local_key_index: u32,
    pub(super) server_handshake: Option<SameAccountServerHandshake>,
    pub(super) derived_keys: Option<DirectionalD2dKeys>,
    pub(super) business_peer: Option<PeerIdentity>,
    /// 来自物理连接已验证证书的原始账号证明，不从本机凭据推断。
    pub(super) business_account: Option<String>,
}

impl PeerSubroute {
    pub(super) fn matches_route(&self, logical: &LogiConnFrame) -> bool {
        matches_logical_route(
            logical,
            self.local_id,
            Some(self.peer_id),
            self.logi_conn_id,
            LogicalRouteMatch::PeerInitiated,
        )
    }

    pub(super) fn is_connected(&self) -> bool {
        self.phase == PeerRoutePhase::Connected
    }

    /// 未完成逻辑握手的路由不能无限持有 ChannelRpcServer 套接字。
    pub(super) fn is_stale_unopened(&self, now: Instant) -> bool {
        !self.is_connected()
            && now.saturating_duration_since(self.opened_at) >= Duration::from_secs(30)
    }

    pub(super) fn send_connected(
        &self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        bytes: &[u8],
        root: &DirectionalD2dKeys,
    ) -> anyhow::Result<()> {
        let keys = self.derived_keys.as_ref().unwrap_or(root);
        let connected = match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => encode_connected_payload(self.peer_id, bytes, keys),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                encode_connected_payload_v2(self.peer_id, bytes, keys)
            }
            _ => bail!("不支持的逻辑负载类型"),
        }?;
        let packet = encode_trans_packet(trans_data_type, &connected)?;
        session.send_message(&packet)
    }

    /// 打开响应发送成功后才启动本地数据通道，确保同一路由只启动一个 worker。
    pub(super) fn open_channel(
        &mut self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        bindings: &SessionBindings,
    ) -> anyhow::Result<()> {
        if self.channel_server_opened {
            return Ok(());
        }
        let Some(server) = self.channel_server.as_ref() else {
            return Ok(());
        };
        let response = server.open_response()?;
        self.send_connected(session, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &response, keys)?;
        let business = self
            .business_peer
            .clone()
            .map(|peer| ChannelBusinessContext {
                peer,
                service_name: self.service_name.clone(),
                authenticated_account: self.business_account.clone().unwrap_or_default(),
                stop: bindings.p2p.stop.clone(),
                medium: interconnect_core::sdk::MediumKind::Wlan,
            });
        self.channel_server
            .as_mut()
            .expect("已检查通道服务器")
            .start_socket_worker_for(bindings.socket_worker.clone(), business)?;
        self.channel_server_opened = true;
        Ok(())
    }

    /// P2P 升级失败时收回尚未开放的服务器，调用方通过原 WLAN 路由重新打开。
    pub(super) fn reclaim_failed_upgrade(&mut self, bindings: &SessionBindings) -> bool {
        let Some(key) = self.business_peer.as_ref().map(|peer| crate::continuity::transport::p2p::P2pHandoffKey::wlan(peer, self.logi_conn_id)) else { return false; };
        let Some(server) = bindings.p2p.handoff.take_failed_p2p_channel_server(&key)
        else {
            return false;
        };
        self.channel_server = Some(server);
        self.channel_server_opened = false;
        tracing::warn!(
            logi_conn_id = self.logi_conn_id,
            "P2P upgrade failed before channel open; reopening MiShare over WLAN"
        );
        true
    }
}
