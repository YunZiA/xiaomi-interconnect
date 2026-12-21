//! 已认证的手机系统分享优先使用现有局域网。
//!
//! MiShare 的 q$a$a.onChannelCreateFailed 会为该服务立即重试 WLAN。
//! 仅在请求已通过认证、物理网卡证明双方同网且用户未强制 P2P 时拒绝 P2P 子路由，
//! 避免切换 Wi-Fi 和等待手机直连超时。

use crate::bluetooth::constants::netbus_medium;
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame;
use crate::continuity::wire::netbus_frame::{
    response_inner_frame, LogiConnInnerFrame, LogiConnResponseFrame,
    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::continuity::transport::p2p::P2pPreference;
use crate::continuity::transport::local_medium::{local_interfaces, LocalInterface};
use std::net::{IpAddr, Ipv4Addr};

const MISHARE_TRANSFER_SERVICE: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";
const CHANNEL_NOT_SUPPORTED: u32 = 52020;
const LAN_MEDIA: u32 = netbus_medium::WIFI_LAN
    | netbus_medium::WIFI_LAN_ALT1
    | netbus_medium::WIFI_LAN_ALT2
    | netbus_medium::ETHERNET;

pub(super) fn try_request_mishare_lan_fallback(
    session: &mut XiaomiKcpSession,
    service_name: &str,
    requested_medium: u32,
    device: &TrustedDeviceInfoFrame,
    route: (u8, u8, u32),
    keys: &DirectionalD2dKeys,
    preference: P2pPreference,
) -> anyhow::Result<bool> {
    if service_name != MISHARE_TRANSFER_SERVICE || requested_medium != 32 {
        return Ok(false);
    }
    let (Ok(local), Ok(peer), Ok(interfaces)) = (
        session.local_addr(),
        session.peer_addr(),
        local_interfaces(),
    ) else {
        return Ok(false);
    };
    let Some(response) = lan_fallback_response(
        service_name,
        requested_medium,
        device,
        local.ip(),
        peer.ip(),
        &interfaces,
        preference,
    ) else {
        return Ok(false);
    };
    let outer = encode_protocol_miconnect_frame(route.0, route.1, route.2, &response, Some(keys))?;
    session.send_message(&encode_trans_packet(
        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        &outer,
    )?)?;
    tracing::info!(
        logi_conn_id = route.2,
        "Requested immediate MiShare LAN fallback on authenticated LAN session"
    );
    Ok(true)
}

fn lan_fallback_response(
    service_name: &str,
    requested_medium: u32,
    device: &TrustedDeviceInfoFrame,
    local: IpAddr,
    peer: IpAddr,
    interfaces: &[LocalInterface],
    preference: P2pPreference,
) -> Option<LogiConnInnerFrame> {
    if service_name != MISHARE_TRANSFER_SERVICE
        || requested_medium != 32
        || !(1..=u16::MAX as u32).contains(&device.kcp_port)
        || preference == P2pPreference::Always
    {
        return None;
    }
    let (IpAddr::V4(local), IpAddr::V4(peer), Ok(advertised)) =
        (local, peer, device.ip.parse::<Ipv4Addr>())
    else {
        return None;
    };
    // 同时核对控制连接与通告端点；双网卡场景中它们可能属于不同的本机接口。
    if !interfaces
        .iter()
        .any(|iface| covers_peer(iface, local, peer))
        || !interfaces
            .iter()
            .any(|iface| covers_peer(iface, advertised, peer))
    {
        return None;
    }
    Some(response_inner_frame(LogiConnResponseFrame {
        status: CHANNEL_NOT_SUPPORTED,
        private_data: Vec::new(),
        field3_enabled: false,
        tunnel_capacity: None,
        description: String::new(),
    }))
}

fn covers_peer(iface: &LocalInterface, local: Ipv4Addr, peer: Ipv4Addr) -> bool {
    let mask = u32::from(iface.netmask);
    iface.medium & LAN_MEDIA != 0
        && iface.address == local
        && mask != 0
        && mask.leading_ones() == mask.count_ones()
        && local != peer
        && !peer.is_loopback()
        && !peer.is_multicast()
        && !peer.is_unspecified()
        && !peer.is_broadcast()
        && u32::from(local) & mask == u32::from(peer) & mask
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::wire::netbus_frame::logi_conn_inner_frame;

    fn device(ip: &str) -> TrustedDeviceInfoFrame {
        TrustedDeviceInfoFrame {
            ip: ip.into(),
            kcp_port: 41000,
            ..Default::default()
        }
    }
    fn interface(ip: &str, netmask: &str, medium: u32) -> LocalInterface {
        LocalInterface {
            name: "test".into(),
            address: ip.parse().unwrap(),
            netmask: netmask.parse().unwrap(),
            medium,
        }
    }
    fn reply(
        device: &TrustedDeviceInfoFrame,
        interfaces: &[LocalInterface],
    ) -> Option<LogiConnInnerFrame> {
        lan_fallback_response(
            MISHARE_TRANSFER_SERVICE,
            32,
            device,
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            interfaces,
            P2pPreference::Auto,
        )
    }

    #[test]
    fn dual_interface_lan_requests_immediate_supported_error_without_upgrade() {
        let interfaces = [
            interface("192.0.2.10", "255.255.255.0", netbus_medium::ETHERNET),
            interface("192.0.2.30", "255.255.255.0", netbus_medium::WIFI_LAN),
        ];
        let response = reply(&device("192.0.2.30"), &interfaces).unwrap();
        assert!(response.upgrade.is_none());
        let Some(logi_conn_inner_frame::Frame::Response(response)) = response.frame else {
            panic!("expected Response")
        };
        assert_eq!(response.status, CHANNEL_NOT_SUPPORTED);
        assert!(response.private_data.is_empty());
    }

    #[test]
    fn advertised_endpoint_must_also_be_on_the_peers_lan() {
        let interfaces = [
            interface("192.0.2.10", "255.255.255.0", netbus_medium::ETHERNET),
            interface("198.51.100.30", "255.255.255.0", netbus_medium::WIFI_LAN),
        ];
        assert!(reply(&device("198.51.100.30"), &interfaces).is_none());
        assert!(reply(&device("192.0.2.99"), &interfaces).is_none());
        assert!(reply(&device("invalid"), &interfaces).is_none());
    }

    #[test]
    fn uses_real_netmask_and_excludes_unknown_or_overlay_interfaces() {
        let mut iface = interface("198.18.2.10", "255.255.255.0", netbus_medium::ETHERNET);
        assert!(covers_peer(
            &iface,
            iface.address,
            "198.18.2.20".parse().unwrap()
        ));
        assert!(!covers_peer(
            &iface,
            iface.address,
            "198.18.3.20".parse().unwrap()
        ));
        iface.netmask = "255.255.0.0".parse().unwrap();
        assert!(covers_peer(
            &iface,
            iface.address,
            "198.18.3.20".parse().unwrap()
        ));
        for mask in ["0.0.0.0", "255.0.255.0"] {
            iface.netmask = mask.parse().unwrap();
            assert!(!covers_peer(
                &iface,
                iface.address,
                "198.18.2.20".parse().unwrap()
            ));
        }
        iface.netmask = "255.255.255.0".parse().unwrap();
        iface.medium = netbus_medium::REMOTE;
        assert!(!covers_peer(
            &iface,
            iface.address,
            "198.18.2.20".parse().unwrap()
        ));
    }

    #[test]
    fn other_services_mediums_and_missing_endpoints_keep_existing_negotiation() {
        let interfaces = [interface(
            "192.0.2.10",
            "255.255.255.0",
            netbus_medium::ETHERNET,
        )];
        let mut device = device("192.0.2.10");
        for (service, medium) in [
            (MISHARE_TRANSFER_SERVICE, 128),
            ("pcmanager:miLyraShareTransfer", 32),
            ("com.xiaomi.mirror:CrossFileShare", 32),
            ("pcmanager:universalClipboard", 32),
            ("com.xiaomi.mirror:CrossFileShare", 32),
        ] {
            assert!(lan_fallback_response(
                service,
                medium,
                &device,
                "192.0.2.10".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
                &interfaces,
                P2pPreference::Auto,
            )
            .is_none());
        }
        for port in [0, 65536] {
            device.kcp_port = port;
            assert!(reply(&device, &interfaces).is_none());
        }
        device.kcp_port = 41000;
        assert!(reply(&device, &[]).is_none());
    }

    #[test]
    fn explicit_p2p_preference_keeps_the_requested_upgrade() {
        let interfaces = [interface(
            "192.0.2.10",
            "255.255.255.0",
            netbus_medium::ETHERNET,
        )];
        assert!(lan_fallback_response(
            MISHARE_TRANSFER_SERVICE,
            32,
            &device("192.0.2.10"),
            "192.0.2.10".parse().unwrap(),
            "192.0.2.20".parse().unwrap(),
            &interfaces,
            P2pPreference::Always
        )
        .is_none());
    }
}
