//! 从驱动/宿主提供的网卡快照选择 KCP 局域网端点，不探测公网路由。

use crate::driver_api::network::LocalInterfaceInfo;
use std::net::Ipv4Addr;

/// 选择运行中的非点对点 LAN IPv4；不选回环、组播、广播或 link-local 地址。
pub fn preferred_lan_ipv4(interfaces: impl IntoIterator<Item = LocalInterfaceInfo>) -> Option<Ipv4Addr> {
    interfaces.into_iter()
        .filter(|interface| interface.running && !interface.point_to_point && is_lan_candidate(interface.address))
        .min_by_key(|interface| candidate_rank(&interface.name, interface.address))
        .map(|interface| interface.address)
}

fn is_lan_candidate(ip: Ipv4Addr) -> bool {
    crate::transport::p2p::is_usable_lan_unicast_ipv4(ip)
}

/// RFC1918 私有地址优先于 RFC6598 CGNAT 与其他单播地址，同级再优先 WLAN/以太网；接口名仅用于排序。
fn candidate_rank(name: &str, ip: Ipv4Addr) -> (usize, usize, [u8; 4]) {
    let lower = name.to_ascii_lowercase();
    let interface_rank = if lower.starts_with("wl")
        || lower.starts_with("wifi")
        || lower.contains("wi-fi")
        || lower.contains("wlan")
        || lower.contains("无线")
    {
        0 // WLAN 优先，适合同网段互联。
    } else if lower.starts_with("en")
        || lower.starts_with("eth")
        || lower.contains("以太网")
        || lower.contains("ethernet")
    {
        1 // 有线局域网。
    } else {
        2 // VPN/TUN、容器及未知接口用于兜底。
    };
    let address_rank = if is_rfc1918(ip) {
        0
    } else if crate::transport::p2p::is_rfc6598_cgnat(ip) {
        1
    } else {
        2
    };
    (address_rank, interface_rank, ip.octets())
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, address: [u8;4], running: bool, point_to_point: bool) -> LocalInterfaceInfo {
        LocalInterfaceInfo { name: name.into(), address: Ipv4Addr::from(address), netmask: Ipv4Addr::new(255,255,255,0), running, point_to_point }
    }

    #[test]
    fn ranking_preserves_private_wlan_before_other_interfaces() {
        let chosen = preferred_lan_ipv4([
            interface("wlan-fixture", [192,0,2,11], true, false),
            interface("eth-fixture", [10,0,0,3], true, false),
            interface("wlan-test", [10,0,0,4], true, false),
            interface("wlan-down", [10,0,0,1], false, false),
            interface("tun-fixture", [10,0,0,2], true, true),
        ]);
        assert_eq!(chosen, Some(Ipv4Addr::new(10,0,0,4)));

        // 排除手机 Wi-Fi Direct GO 临时网段 192.168.49.0/24，并优先选择 CGNAT 而非公网兜底地址。
        let chosen_cgnat = preferred_lan_ipv4([
            interface("wlan0", [192, 168, 49, 2], true, false),
            interface("eth0", [198, 51, 100, 10], true, false),
            interface("wlan1", [100, 64, 10, 20], true, false),
        ]);
        assert_eq!(chosen_cgnat, Some(Ipv4Addr::new(100, 64, 10, 20)));
        assert_eq!(
            preferred_lan_ipv4([interface("wlan0", [192, 168, 49, 2], true, false)]),
            None
        );
    }
}
