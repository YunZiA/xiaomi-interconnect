//! 桌面驱动和独立入组程序之间的单次请求。凭据只经过匿名管道，双方均校验字段。

use std::net::Ipv4Addr;

/// 仅允许主接口名，不接受路径、通配符或控制命令。
pub(super) fn valid_interface(name: &str) -> bool {
    (1..libc::IFNAMSIZ).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

pub(super) fn valid_bssid(value: &str) -> bool {
    let mut bytes = [0u8; 6];
    let mut parts = value.split(':');
    for octet in &mut bytes {
        let Some(part) = parts.next().filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit())) else { return false };
        *octet = u8::from_str_radix(part, 16).unwrap();
    }
    parts.next().is_none() && bytes[0] & 1 == 0 && bytes != [0; 6]
}

/// 地址只用于独立接口的点对点路由，禁止把组主地址同时设给本机。
pub(super) struct Request<'a> {
    pub primary: &'a str,
    pub ssid: &'a str,
    pub password: &'a str,
    pub bssid: &'a str,
    /// MHz，0 表示没有可用的信道提示。
    pub frequency: u32,
    pub local: Ipv4Addr,
    pub peer: Ipv4Addr,
}

impl Request<'_> {
    pub fn valid(&self) -> bool {
        let valid_ip = |ip: Ipv4Addr| ip.is_private() && !matches!(ip.octets()[3], 0 | 255);
        valid_interface(self.primary) && !self.primary.starts_with("p2p-")
            && self.ssid.starts_with("DIRECT-") && (8..=32).contains(&self.ssid.len())
            && !self.ssid.chars().any(char::is_control)
            && ((8..=63).contains(&self.password.len()) && self.password.bytes().all(|c| (32..127).contains(&c))
                || self.password.len() == 64 && self.password.bytes().all(|c| c.is_ascii_hexdigit()))
            && (self.bssid.is_empty() || valid_bssid(self.bssid))
            && matches!(self.frequency, 0 | 2412..=2484 | 5180..=5885)
            && valid_ip(self.local) && valid_ip(self.peer) && self.local != self.peer
            && self.local.octets()[..3] == self.peer.octets()[..3]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_interface_credentials_and_endpoint_conflicts_are_rejected() {
        let request = Request { primary: "wifi-test", ssid: "DIRECT-fixture", password: "fixture-pass",
            bssid: "02:00:00:00:00:01", frequency: 2412, local: [10, 99, 10, 2].into(), peer: [10, 99, 10, 1].into() };
        assert!(request.valid());
        for primary in ["", "../wifi", "p2p-dev-wifi", "-x", "*", "lo\n"] {
            assert!(!Request { primary, ..request }.valid());
        }
        for password in ["", "short", "fixture\nSET_NETWORK", "fixture\0more"] {
            assert!(!Request { password, ..request }.valid());
        }
        assert!(!Request { ssid: "home", ..request }.valid());
        assert!(!Request { bssid: "01:00:00:00:00:01", ..request }.valid());
        for local in [request.peer, [10, 99, 11, 2].into(), [10, 99, 10, 255].into(), Ipv4Addr::LOCALHOST] {
            assert!(!Request { local, ..request }.valid());
        }
    }
}
