//! Basic 通道按手机上报的无线状态选路。开通控制帧与文件业务帧分别校验。

use crate::continuity::{
    channel_rpc::{
        ChannelRpcClient, DecodedChannelProtocol, ResponseOfCreateProxyChannel,
        CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    },
    wire::{
        netbus_frame::{
            decode_phys_reuse_payload_v2, logi_conn_inner_frame::Frame, LogiConnFrame,
            LogiConnInnerFrame, LogiConnServerQueryFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        },
        sync_frame::DeviceInfoExchange,
        trans_packet::decode_trans_packet,
    },
};
use anyhow::{ensure, Result};
use interconnect_core::sdk::{PeerIdentity, ShortDeviceId};
use prost::Message;
use tracing::debug;

pub(super) const LOCAL: u8 = 2;

/// 出站直连只能交给用户选定的设备。已有完整认证标识时，同短 ID 的其他证书也不能替代它。
pub(crate) struct DirectTarget<'a> {
    pub id: ShortDeviceId,
    pub cert_did: Option<&'a str>,
}

impl DirectTarget<'_> {
    pub(super) fn verify(
        &self,
        auth: &super::BleAuthentication,
        initial: Option<&super::DirectionalD2dKeys>,
    ) -> Result<()> {
        let cached = self.cert_did.map(|did| PeerIdentity {
            short_id: self.id, cert_did: did.into(), endpoint: None,
        });
        let peer = auth.verified_route_peer(initial, cached.as_ref());
        ensure!(peer.is_some_and(|peer| peer.short_id == self.id
            && self.cert_did.is_none_or(|did| did == peer.cert_did)), "直连认证设备与所选目标不匹配");
        Ok(())
    }
}

/// 只采信认证设备交换中的明确关闭状态，保留仍报告网络地址的对端。
pub(super) fn wifi_off(exchange: &DeviceInfoExchange) -> bool {
    let peer = match exchange {
        DeviceInfoExchange::Request { device } => device,
        DeviceInfoExchange::Reply { result: 0, device: Some(device) } => device,
        _ => return false,
    };
    peer.wifi_switch == 2 && peer.ip.trim().is_empty()
}

/// 小米互传 5.5.1 在手机 WLAN 关闭时仍能协商 GC:GO，但随后启动 GO 会失败。
/// 仅在发出首个 Basic 请求前撤掉不可用的升级，保留本轮认证与代理协商数据。
pub(super) fn use_ble_if_wifi_off(
    request: &mut LogiConnInnerFrame,
    exchange: &DeviceInfoExchange,
) -> bool {
    if request.upgrade.is_none() || !wifi_off(exchange) {
        return false;
    }
    let Some(Frame::Request(open)) = request.frame.as_mut() else { return false };
    open.request_conn_type = 2;
    request.upgrade = None;
    true
}

/// 记录本轮实际构造的角色声明，避免重新查询策略时网卡状态已经变化。
pub(super) fn log_requested_roles(query: &LogiConnServerQueryFrame) {
    match (query.can_be_client, query.can_be_server == Some(true)) {
        (true, true) => debug!("互传 P2P 协商：本机声明可建组或以客户端入组"),
        (false, true) => debug!("互传 P2P 协商：本机仅声明建组角色"),
        (true, false) => debug!("互传 P2P 协商：本机仅声明客户端角色"),
        (false, false) => debug!("互传 P2P 协商：本机未声明可用角色"),
    }
}

/// 手机要求自己建组时，在原逻辑连接上回复客户端角色，随后等待手机下发入组参数。
pub(super) fn client_reply(
    policy: &interconnect_core::sdk::P2pPolicy,
    service: &str,
    query: &LogiConnServerQueryFrame,
    peer_on_lan: bool,
) -> Result<LogiConnInnerFrame> {
    if query.can_be_server == Some(false) {
        debug!("互传 P2P 协商：本机未建组，手机明确不提供建组角色");
        anyhow::bail!(super::DirectUnavailable);
    }
    let Some(upgrade) = policy.p2p_query_response_for_named_service(
        service, true, true, Some(query), "", peer_on_lan,
    ) else {
        if !query.can_be_client && query.can_be_server == Some(true) {
            debug!("互传 P2P 协商：手机仅声明建组角色，本机客户端角色不可用");
        } else {
            debug!("互传 P2P 协商：本机未建组，客户端角色不可用");
        }
        anyhow::bail!(super::DirectUnavailable);
    };
    if let Some(roles) = upgrade.server_query.as_ref().and_then(|query| query.p2p_role_pair.as_ref()) {
        if roles.role_pairs.is_empty() {
            debug!("互传 P2P 协商：本机客户端与手机建组的角色组合无交集");
            anyhow::bail!(super::DirectUnavailable);
        }
    }
    let mut ack = crate::continuity::netbus::routes::accepted_response_ack();
    ack.upgrade = Some(upgrade);
    Ok(ack)
}

/// 同一帧可以同时携带拒绝状态和直连参数。先判断拒绝，避免提前操作网卡。
pub(super) fn check_response(
    route: &LogiConnFrame,
    inner: &LogiConnInnerFrame,
    basic_id: u32,
    direct_before_wlan: bool,
) -> Result<()> {
    match &inner.frame {
        Some(Frame::Response(response)) => {
            let matched = direct_before_wlan && route.encrypt && route.logi_conn_id == basic_id
                && route.remote_id == u32::from(LOCAL);
            match response.status {
                0 if matched && inner.upgrade.is_none() => {
                    debug!("互传 P2P 协商：手机基础通道应答未附带直连参数");
                }
                0 => {}
                status @ (52020 | 36018 | 36021) if matched => {
                    match status {
                        52020 => debug!(status = status, "互传 P2P 协商：手机不支持请求的通道类型"),
                        36018 => debug!(status = status, "互传 P2P 协商：手机拒绝 Wi-Fi 能力协商"),
                        _ => debug!(status = status, "互传 P2P 协商：手机拒绝角色协商"),
                    }
                    anyhow::bail!(super::DirectUnavailable);
                }
                _ => {
                    if matched {
                        debug!("互传 P2P 协商：手机拒绝逻辑通道，不适用介质回退");
                    }
                    anyhow::bail!("手机拒绝了互传逻辑通道 (status={})", response.status);
                }
            }
            Ok(())
        }
        Some(Frame::Disconnect(disconnect)) if route.logi_conn_id == basic_id || inner.upgrade.is_some() => {
            anyhow::bail!("手机关闭了蓝牙互传通道 (status={})", disconnect.status);
        }
        _ => Ok(()),
    }
}

/// 只在当前 GATT 会话内生效。远端地址必须来自本轮已解密、状态成功的逻辑应答。
#[derive(Default)]
pub(super) struct BasicRoute {
    peer: Option<u8>,
}

impl BasicRoute {
    pub(super) fn confirm(&mut self, frame: &LogiConnFrame, expected: u32) -> Result<u8> {
        ensure!(
            frame.encrypt && frame.remote_id == u32::from(LOCAL) && frame.logi_conn_id == expected,
            "互传基础通道认证应答与请求不匹配"
        );
        let peer = u8::try_from(frame.local_id)?;
        ensure!(peer != 0 && self.peer.is_none_or(|id| id == peer), "互传基础通道路由已变化");
        self.peer = Some(peer);
        Ok(peer)
    }

    pub(super) fn accepts(
        &self,
        raw: &[u8],
        verified: Option<u8>,
        channel: &ChannelRpcClient,
        proto: &DecodedChannelProtocol<'_>,
        opened: bool,
    ) -> bool {
        if self.peer.is_none() || !channel.matches_proxy_destination(proto) {
            tracing::warn!("互传代理帧缺少认证路由或不属于当前客户端");
            return false;
        }
        match proto.protocol_type {
            CHANNEL_PROTOCOL_EXTERNAL_DATA => opened && verified == Some(LOCAL),
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT => !opened && verified == Some(LOCAL),
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL if !opened => {
                // 小米互传 5.5.1 在加密的逻辑应答之后，单独用 V2 复用头传递代理开通结果。
                // 只接受本轮代理的开通通知，不能把它视为手机已同意文件或允许切网。
                if verified == Some(LOCAL) {
                    return true;
                }
                let Ok(packet) = decode_trans_packet(raw) else { return false };
                packet.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2
                    && matches!(decode_phys_reuse_payload_v2(packet.payload), Ok((LOCAL, false, _)))
                    && ResponseOfCreateProxyChannel::decode(proto.payload)
                        .is_ok_and(|r| r.server_channel_id != 0 && r.user_security_key.len() == 32)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::{
        channel_rpc::{decode_channel_protocol, encode_channel_protocol},
        wire::{netbus_frame::encode_phys_reuse_payload_v2, trans_packet::encode_trans_packet},
    };

    #[test]
    fn direct_target_requires_fresh_authentication_or_the_selected_peers_reusable_key() {
        use super::super::{BleAuthentication, DirectionalD2dKeys};
        let target = DirectTarget { id: ShortDeviceId::from_bytes([1, 2, 3, 4]), cert_did: Some("fixture-did") };
        let keys = DirectionalD2dKeys::from_shared_session_key([7; 32]);
        let other = DirectionalD2dKeys::from_shared_session_key([8; 32]);
        let auth = BleAuthentication::new(None, Some(&keys), Some(1));
        assert!(target.verify(&auth, Some(&keys)).is_ok());
        assert!(target.verify(&auth, Some(&other)).is_err());
        assert!(target.verify(&auth, None).is_err());
        let unverified = DirectTarget { id: target.id, cert_did: None };
        assert!(unverified.verify(&auth, Some(&keys)).is_err());
    }

    #[test]
    fn client_reply_only_accepts_a_compatible_phone_group_and_never_opens_a_second_route() {
        use super::super::DirectUnavailable;
        use interconnect_core::{driver_api::{wifi_p2p::*, StopToken}, sdk::{P2pPolicy, P2pPreference}};
        use std::sync::Arc;
        struct Station;
        impl WifiP2pDriver for Station {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities { join_legacy_ap: true, ..Default::default() }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> { None }
            fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> Result<P2pAssociation> {
                panic!("协商阶段不能切网")
            }
        }
        let policy = P2pPolicy::new(Arc::new(Station), P2pPreference::Auto);
        let service = crate::host::device_profile::DeviceMode::XiaomiPc.mishare().target;
        let mut query = policy.build_p2p_upgrade_query_frame().server_query.unwrap();
        assert!(client_reply(&policy, service, &query, false).unwrap_err().is::<DirectUnavailable>());
        query.can_be_server = Some(true);
        query.role_select_type = 3;
        assert!(client_reply(&policy, service, &query, false).unwrap_err().is::<DirectUnavailable>());
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].can_be_server = true;
        let response = client_reply(&policy, service, &query, false).unwrap();
        assert!(matches!(response.frame, Some(Frame::ResponseAck(_))));
        let reply = response.upgrade.unwrap().server_query.unwrap();
        assert!(reply.can_be_client && reply.can_be_server == Some(false));
        assert_eq!(reply.role_select_type, 3);
        let blocked = P2pPolicy::new(Arc::new(Station), P2pPreference::Never);
        assert!(client_reply(&blocked, service, &query, false).unwrap_err().is::<DirectUnavailable>());
        query.can_be_client = false;
        query.p2p_role_pair = None;
        assert!(client_reply(&blocked, service, &query, false).unwrap_err().is::<DirectUnavailable>());
        query.can_be_server = None;
        let legacy = client_reply(&policy, service, &query, false).unwrap();
        assert!(legacy.upgrade.unwrap().server_query.unwrap().p2p_role_pair.is_none());
    }

    fn confirmation() -> LogiConnFrame {
        LogiConnFrame {
            local_id: 7,
            remote_id: u32::from(LOCAL),
            logi_conn_id: 42,
            encrypt: true,
            data: Vec::new(),
        }
    }

    fn envelope(local: u8, message: &[u8]) -> Vec<u8> {
        let payload = encode_phys_reuse_payload_v2(local, false, message).unwrap();
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap()
    }

    #[test]
    fn rejection_overrides_upgrade_and_is_bound_to_the_authenticated_request() {
        use crate::continuity::wire::netbus_frame::{response_inner_frame, LogiConnResponseFrame};
        let response = |status| {
            let mut frame = response_inner_frame(LogiConnResponseFrame { status, ..Default::default() });
            frame.upgrade = Some(Default::default());
            frame
        };
        let route = confirmation();
        for status in [52020, 36018, 36021] {
            let rejected = response(status);
            assert!(check_response(&route, &rejected, 42, true).unwrap_err().is::<super::super::DirectUnavailable>());
            for (route, id, eligible) in [
                (confirmation(), 41, true), (confirmation(), 42, false),
                (LogiConnFrame { encrypt: false, ..confirmation() }, 42, true),
                (LogiConnFrame { remote_id: 1, ..confirmation() }, 42, true),
            ] {
                assert!(!check_response(&route, &rejected, id, eligible).unwrap_err().is::<super::super::DirectUnavailable>());
            }
        }
        assert!(!check_response(&route, &response(1), 42, true).unwrap_err().is::<super::super::DirectUnavailable>());
        assert!(check_response(&route, &response(0), 42, true).is_ok());
    }

    #[test]
    fn disabled_wifi_moves_the_first_request_to_ble_without_changing_the_client() {
        use crate::continuity::{
            netbus::ble_session::business_request,
            wire::netbus_frame::request_inner_frame,
        };
        let mut initial = request_inner_frame(business_request(
            false, "fixture:miShareBasic".into(), vec![1, 2, 3], 48, 15_000, 32,
        ));
        initial.upgrade = Some(Default::default());
        let mut expected = initial.clone();
        expected.upgrade = None;
        let Some(Frame::Request(open)) = &mut expected.frame else { panic!() };
        open.request_conn_type = 2;
        for (switch, ip, status, use_ble) in [
            (2, "", 0, true),
            (2, "192.0.2.1", 0, false),
            (1, "", 0, false),
            (0, "", 0, false),
            (2, "", 1, false),
        ] {
            let device = crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
                wifi_switch: switch,
                ip: ip.into(),
                ..Default::default()
            };
            let exchange = DeviceInfoExchange::Reply { result: status, device: Some(device.clone()) };
            let mut request = initial.clone();
            assert_eq!(use_ble_if_wifi_off(&mut request, &exchange), use_ble);
            assert_eq!(&request, if use_ble { &expected } else { &initial });
            if use_ble {
                let incoming = DeviceInfoExchange::Request { device };
                assert!(!use_ble_if_wifi_off(&mut request, &incoming));
                assert!(use_ble_if_wifi_off(&mut initial.clone(), &incoming));
            }
        }
    }

    #[test]
    fn basic_response_is_bound_to_one_accepted_logical_connection() {
        let mut route = BasicRoute::default();
        for frame in [
            LogiConnFrame { encrypt: false, ..confirmation() },
            LogiConnFrame { remote_id: 1, ..confirmation() },
            LogiConnFrame { logi_conn_id: 41, ..confirmation() },
            LogiConnFrame { local_id: 0, ..confirmation() },
            LogiConnFrame { local_id: 256, ..confirmation() },
        ] {
            assert!(route.confirm(&frame, 42).is_err());
            assert!(route.peer.is_none());
        }
        assert_eq!(route.confirm(&confirmation(), 42).unwrap(), 7);
        assert!(route.confirm(&LogiConnFrame { local_id: 8, ..confirmation() }, 42).is_err());
        assert_eq!(route.peer, Some(7));
    }

    #[test]
    fn v2_open_is_correlated_and_does_not_authorize_plain_file_data() {
        let client = ChannelRpcClient::new();
        let mut route = BasicRoute::default();
        let response = ResponseOfCreateProxyChannel {
            client_channel_id: client.client_channel_id(),
            server_channel_id: 9,
            user_security_key: vec![1; 32],
            ..Default::default()
        };
        let body = encode_channel_protocol(
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, 0, &response.encode_to_vec(),
        ).unwrap();
        let open = decode_channel_protocol(&body).unwrap();
        let raw = envelope(LOCAL, &body);
        assert!(!route.accepts(&raw, None, &client, &open, false));
        route.confirm(&confirmation(), 42).unwrap();
        assert!(!route.accepts(&envelope(1, &body), None, &client, &open, false));
        for invalid in [
            ResponseOfCreateProxyChannel {
                client_channel_id: client.client_channel_id() ^ 1,
                ..response.clone()
            },
            ResponseOfCreateProxyChannel { server_channel_id: 0, ..response.clone() },
            ResponseOfCreateProxyChannel { user_security_key: vec![1; 31], ..response.clone() },
            ResponseOfCreateProxyChannel { user_security_key: vec![1; 33], ..response },
        ] {
            let invalid_body = encode_channel_protocol(
                CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, 0, &invalid.encode_to_vec(),
            ).unwrap();
            let invalid_open = decode_channel_protocol(&invalid_body).unwrap();
            assert!(!route.accepts(&envelope(LOCAL, &invalid_body), None, &client, &invalid_open, false));
        }
        assert!(route.accepts(&raw, None, &client, &open, false));
        assert!(!route.accepts(&raw, None, &client, &open, true));
        let external = encode_channel_protocol(
            CHANNEL_PROTOCOL_EXTERNAL_DATA, 0, &client.client_channel_id().to_be_bytes(),
        ).unwrap();
        let data = decode_channel_protocol(&external).unwrap();
        let raw = envelope(LOCAL, &external);
        assert!(!route.accepts(&raw, None, &client, &data, true));
        assert!(!route.accepts(&raw, Some(LOCAL), &client, &data, false));
        assert!(route.accepts(&raw, Some(LOCAL), &client, &data, true));
    }
}
