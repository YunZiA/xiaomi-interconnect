//! 电脑主动投屏的 WLAN 拨号顺序和 BLE 刷新端点选择。

use crate::continuity::transport::p2p::{
    is_on_active_local_subnet, is_usable_lan_unicast_ipv4, P2pPreference,
};
use interconnect_core::driver_api::network::LocalInterfaceInfo;
use std::net::{IpAddr, SocketAddr};

/// 仅在 WLAN 拨号失败后才会带着 `DialFirst` 进入 BLE 协商。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MirrorLanRoute {
    /// 先尝试原生 WLAN。`None` 表示没有备用端点，由 SDK 按发现记录拨号。
    DialFirst(Option<SocketAddr>),
    /// 未拨号的缓存地址不能排除，手机可能通过 BLE 再次确认同一端点。
    RefreshOverBle,
    ForceP2p,
}

impl MirrorLanRoute {
    /// 仅实时发现可证明同网。异网且有 BLE 路由时跳过盲拨，保留回环连接用于本地测试。
    pub(crate) fn before_ble(
        same_lan: bool,
        has_ble_route: bool,
        candidate: Option<SocketAddr>,
    ) -> Self {
        if same_lan || !has_ble_route || candidate.is_some_and(|addr| addr.ip().is_loopback()) {
            Self::DialFirst(candidate)
        } else {
            Self::RefreshOverBle
        }
    }

    /// 手机报告新端口时可以重新尝试同一 IP。接口快照取自本次 BLE 应答，避免沿用切网前的判断。
    pub(crate) fn accepts_ble_endpoint(
        self,
        candidate: SocketAddr,
        interfaces: &[LocalInterfaceInfo],
        preference: P2pPreference,
    ) -> bool {
        if preference == P2pPreference::Always
            || self == Self::ForceP2p
            || self == Self::DialFirst(Some(candidate))
        {
            return false;
        }
        let IpAddr::V4(ip) = candidate.ip() else {
            return false;
        };
        // SDK 为离线模拟放行空快照和回环地址，这两种情况都不能证明手机与本机同网。
        is_usable_lan_unicast_ipv4(ip)
            && !interfaces.is_empty()
            && !interfaces.iter().any(|iface| iface.address == ip)
            && is_on_active_local_subnet(candidate, interfaces)
    }
}

#[cfg(test)]
mod tests {
    use super::MirrorLanRoute::{DialFirst, ForceP2p, RefreshOverBle};
    use super::*;

    fn interface(address: &str, netmask: &str) -> LocalInterfaceInfo {
        LocalInterfaceInfo {
            name: "fixture".into(),
            address: address.parse().unwrap(),
            netmask: netmask.parse().unwrap(),
            running: true,
            point_to_point: false,
        }
    }

    fn accepts(addr: &str, interfaces: &[LocalInterfaceInfo]) -> bool {
        let endpoint = addr.parse().unwrap();
        RefreshOverBle.accepts_ble_endpoint(endpoint, interfaces, P2pPreference::Auto)
    }

    #[test]
    fn ble_can_confirm_the_exact_cached_endpoint_skipped_before_dial() {
        let cached = "192.0.2.20:12345".parse().unwrap();
        let route = MirrorLanRoute::before_ble(false, true, Some(cached));
        assert_eq!(route, RefreshOverBle);
        let interfaces = [interface("192.0.2.10", "255.255.255.0")];
        assert!(route.accepts_ble_endpoint(cached, &interfaces, P2pPreference::Auto));
    }

    #[test]
    fn wlan_is_tried_first_for_live_lan_missing_ble_or_loopback() {
        let lan = Some("192.0.2.20:12345".parse().unwrap());
        let local = Some("127.0.0.1:12345".parse().unwrap());
        assert_eq!(MirrorLanRoute::before_ble(true, true, lan), DialFirst(lan));
        assert_eq!(
            MirrorLanRoute::before_ble(false, false, lan),
            DialFirst(lan)
        );
        assert_eq!(
            MirrorLanRoute::before_ble(false, true, local),
            DialFirst(local)
        );
        assert_eq!(
            MirrorLanRoute::before_ble(false, true, None),
            RefreshOverBle
        );
    }

    #[test]
    fn failed_wlan_dial_only_excludes_the_exact_endpoint() {
        let interfaces = [interface("192.0.2.10", "255.255.255.0")];
        let failed = "192.0.2.20:12345".parse().unwrap();
        let new_port = "192.0.2.20:12346".parse().unwrap();
        let route = DialFirst(Some(failed));
        assert!(!route.accepts_ble_endpoint(failed, &interfaces, P2pPreference::Auto));
        assert!(route.accepts_ble_endpoint(new_port, &interfaces, P2pPreference::Auto));
    }

    #[test]
    fn ble_checks_every_active_interface_with_its_own_prefix() {
        let mut interfaces = [
            interface("192.0.2.10", "255.255.255.128"),
            interface("198.18.0.10", "255.255.254.0"),
        ];
        assert!(accepts("198.18.1.20:12345", &interfaces));
        assert!(!accepts("198.18.2.20:12345", &interfaces));
        assert!(!accepts("192.0.2.140:12345", &interfaces));
        assert!(accepts("192.0.2.20:12345", &interfaces));

        interfaces[1].running = false;
        assert!(!accepts("198.18.1.20:12345", &interfaces));
        interfaces[1].running = true;
        interfaces[1].point_to_point = true;
        assert!(!accepts("198.18.1.20:12345", &interfaces));
    }

    #[test]
    fn ble_requires_a_known_subnet_and_a_remote_lan_unicast_address() {
        assert!(!accepts("192.0.2.20:12345", &[]));
        assert!(!accepts(
            "192.0.2.20:12345",
            &[interface("192.0.2.10", "0.0.0.0")]
        ));
        let interfaces = [
            interface("192.0.2.10", "255.255.255.0"),
            interface("192.0.2.11", "255.255.255.0"),
            interface("192.168.49.2", "255.255.255.0"),
        ];
        for addr in [
            "192.0.2.10:12345",
            "192.168.49.1:12345",
            "127.0.0.1:12345",
            "[::1]:12345",
        ] {
            assert!(!accepts(addr, &interfaces), "{addr}");
        }
    }

    #[test]
    fn same_subnet_cgnat_and_public_endpoints_respect_forced_p2p() {
        for (local, peer) in [
            ("100.64.0.10", "100.64.0.20:12345"),
            ("198.51.100.10", "198.51.100.20:12345"),
        ] {
            let peer: SocketAddr = peer.parse().unwrap();
            let interfaces = [interface(local, "255.255.255.0")];
            assert!(RefreshOverBle.accepts_ble_endpoint(peer, &interfaces, P2pPreference::Auto));
            assert!(!RefreshOverBle.accepts_ble_endpoint(peer, &[], P2pPreference::Auto));
            assert!(!ForceP2p.accepts_ble_endpoint(peer, &interfaces, P2pPreference::Auto));
            assert!(!RefreshOverBle.accepts_ble_endpoint(peer, &interfaces, P2pPreference::Always));
        }
    }
}
