//! Selects a LAN-reachable IPv4 address for Xiaomi TrustedDeviceInfo records.
//!
//! The desktop may have a VPN/TUN interface that hijacks the route to public
//! resolvers.  Selecting an address by connecting a UDP socket to `8.8.8.8`
//! can therefore advertise the tunnel address to a phone on the local WLAN.
//! Xiaomi's channel layer uses this field as a direct KCP endpoint, so choose
//! an active physical LAN interface instead.

use std::net::Ipv4Addr;

/// Best available IPv4 address that a nearby LAN peer can use to reach this
/// host. The result contains no interface name and is not logged.
pub fn preferred_lan_ipv4() -> Option<String> {
    #[cfg(unix)]
    {
        return preferred_lan_ipv4_unix().map(|ip| ip.to_string());
    }

    #[cfg(not(unix))]
    {
        None
    }
}

/// Best available Wi-Fi SSID for the active local interface, used by Xiaomi's
/// `DeviceInfoProcessor::UpdateDeviceInfo` (`0x68f254` in `libmicontinuity.so`)
/// to validate that a peer discovered over BLE is on the same WLAN.
pub fn preferred_lan_ssid() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let iface = entry.file_name();
                let iface_str = iface.to_string_lossy();
                if !entry.path().join("wireless").exists() {
                    continue;
                }
                if let Ok(output) = std::process::Command::new("iw")
                    .args(["dev", &iface_str, "link"])
                    .output()
                {
                    if output.status.success() {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        for line in stdout.lines() {
                            if let Some(ssid) = line.trim().strip_prefix("SSID:") {
                                let ssid = ssid.trim();
                                if !ssid.is_empty() {
                                    return Some(ssid.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Ok(output) = std::process::Command::new("nmcli")
            .env("LC_ALL", "C")
            .args(["-t", "-f", "active,ssid", "dev", "wifi"])
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    if let Some(ssid) = line.strip_prefix("yes:") {
                        let ssid = ssid.trim();
                        if !ssid.is_empty() {
                            return Some(ssid.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(unix)]
fn preferred_lan_ipv4_unix() -> Option<Ipv4Addr> {
    let mut head = std::ptr::null_mut::<libc::ifaddrs>();
    // SAFETY: `getifaddrs` initializes `head` on success, and the linked list
    // remains valid until the corresponding `freeifaddrs` call below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }

    let mut candidates = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` is either null or one node in the list returned by
        // `getifaddrs`; all fields are readable until `freeifaddrs`.
        let interface = unsafe { &*current };
        if !interface.ifa_addr.is_null()
            && unsafe { (*interface.ifa_addr).sa_family as i32 } == libc::AF_INET
            && interface.ifa_flags & (libc::IFF_UP as u32) != 0
            && interface.ifa_flags & (libc::IFF_RUNNING as u32) != 0
            && interface.ifa_flags & (libc::IFF_LOOPBACK as u32) == 0
            && interface.ifa_flags & (libc::IFF_POINTOPOINT as u32) == 0
        {
            // SAFETY: `ifa_name` comes from `getifaddrs` and is a NUL-
            // terminated interface name for the lifetime of this list.
            let name = unsafe { std::ffi::CStr::from_ptr(interface.ifa_name) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `sa_family` was checked as AF_INET immediately above,
            // so this pointer is a valid `sockaddr_in`.
            let sockaddr = unsafe { &*(interface.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sockaddr.sin_addr.s_addr));
            if is_lan_candidate(ip) {
                candidates.push((candidate_rank(&name, ip), ip));
            }
        }
        // SAFETY: advancing through the list returned by `getifaddrs`.
        current = unsafe { (*current).ifa_next };
    }

    // SAFETY: `head` is the allocation returned by a successful getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    candidates
        .into_iter()
        .min_by_key(|(rank, ip)| (*rank, u32::from(*ip)))
        .map(|(_, ip)| ip)
}

fn is_lan_candidate(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
}

/// Order private RFC1918 LAN addresses ahead of CGNAT/proxy ranges, then prefer
/// physical WLAN/Ethernet interfaces. Interface names are only used locally for
/// ranking and never persisted or emitted in diagnostics.
fn candidate_rank(name: &str, ip: Ipv4Addr) -> (usize, usize, [u8; 4]) {
    let lower = name.to_ascii_lowercase();
    let interface_rank = if lower.starts_with("wl") || lower.starts_with("wifi") {
        0 // WLAN: most likely to share the phone's local segment.
    } else if lower.starts_with("en") || lower.starts_with("eth") {
        1 // Ethernet physical LAN.
    } else {
        2 // VPN/TUN/containers and unknown interfaces are last-resort only.
    };
    let address_rank = usize::from(!is_rfc1918(ip));
    (address_rank, interface_rank, ip.octets())
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_private_address_outranks_proxy_tunnel_address() {
        let wifi = Ipv4Addr::new(192, 168, 0, 132);
        let proxy = Ipv4Addr::new(198, 18, 0, 1);
        let cgnat = Ipv4Addr::new(100, 64, 0, 1);

        assert!(candidate_rank("wlo1", wifi) < candidate_rank("Meta", proxy));
        assert!(candidate_rank("br0", wifi) < candidate_rank("en0", cgnat));
    }

    #[test]
    fn rejects_non_lan_address_classes() {
        assert!(!is_lan_candidate(Ipv4Addr::UNSPECIFIED));
        assert!(!is_lan_candidate(Ipv4Addr::LOCALHOST));
        assert!(!is_lan_candidate(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(!is_lan_candidate(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(is_lan_candidate(Ipv4Addr::new(192, 168, 0, 132)));
    }

    #[test]
    fn ranks_private_physical_lan_over_unknown_private_interface() {
        let ip = Ipv4Addr::new(10, 0, 0, 2);
        assert!(candidate_rank("enp3s0", ip) < candidate_rank("docker0", ip));
    }
}
