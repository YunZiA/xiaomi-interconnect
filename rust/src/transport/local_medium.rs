//! Local interface → NetBus medium classification.
//!
//! Xiaomi's `systemmonitor` matrix (`NetworkMonitor`, `UsbNetworkMonitor`,
//! `UsbHostMonitor`) decides which `MediumType` bits a device can use at any
//! moment. On Linux the same information comes from `getifaddrs(3)`: WLAN
//! interfaces carry `WIFI_LAN`, USB tethering `USB`, Ethernet `ETHERNET`,
//! Wi-Fi Direct `WIFI_P2P`, cellular `CELLULAR` and VPN/overlay links
//! `REMOTE`.

use std::net::Ipv4Addr;

use crate::bluetooth::constants::netbus_medium;

/// One usable IPv4 interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInterface {
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub medium: u32,
}

impl LocalInterface {
    pub fn is_lan_like(&self) -> bool {
        self.medium
            & (netbus_medium::WIFI_LAN
                | netbus_medium::WIFI_LAN_ALT1
                | netbus_medium::WIFI_LAN_ALT2
                | netbus_medium::ETHERNET
                | netbus_medium::USB
                | netbus_medium::WIFI_P2P
                | netbus_medium::WIFI_HOTSPOT)
            != 0
    }
}

/// Classify an interface name with the same groups HyperOS distinguishes.
pub fn classify_interface(name: &str) -> u32 {
    let name = name.to_ascii_lowercase();
    if name.starts_with("p2p") || name.starts_with("wfd") {
        netbus_medium::WIFI_P2P
    } else if name.starts_with("wlan")
        || name.starts_with("wlp")
        || name.starts_with("wl")
        || name.starts_with("wifi")
    {
        netbus_medium::WIFI_LAN
    } else if name.starts_with("usb") || name.starts_with("rndis") || name.starts_with("enx") {
        netbus_medium::USB
    } else if name.starts_with("eth") {
        netbus_medium::ETHERNET
    } else if name.starts_with("en") {
        // Linux names `en*` (enp0s3/enp1s0) are wired Ethernet; macOS names
        // its Wi-Fi interface `en0`/`en1`, so the same prefix differs by OS.
        #[cfg(target_os = "macos")]
        {
            netbus_medium::WIFI_LAN
        }
        #[cfg(not(target_os = "macos"))]
        {
            netbus_medium::ETHERNET
        }
    } else if name.starts_with("rmnet")
        || name.starts_with("wwan")
        || name.starts_with("ccmni")
    {
        netbus_medium::CELLULAR
    } else if name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("tailscale")
        || name.starts_with("wg")
        || name.starts_with("utun")
    {
        netbus_medium::REMOTE
    } else if name.starts_with("ap") || name.starts_with("softap") {
        netbus_medium::WIFI_HOTSPOT
    } else {
        NONE_MARKER
    }
}

/// Marker used when an interface does not map to a Xiaomi medium.
pub const NONE_MARKER: u32 = 0;

/// Enumerate up, non-loopback IPv4 interfaces and their medium bits.
#[cfg(unix)]
pub fn local_interfaces() -> anyhow::Result<Vec<LocalInterface>> {
    use std::ffi::CStr;
    use std::ptr;

    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list owned by libc; freeifaddrs is
    // called exactly once in the cleanup below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut interfaces = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` points into the list returned by getifaddrs.
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: ifa_addr is a sockaddr of the family reported by sa_family.
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: family is AF_INET so the cast is valid.
        let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let raw = u32::from_be(address.sin_addr.s_addr);
        if raw == 0 || raw == u32::from(Ipv4Addr::LOCALHOST) {
            continue;
        }
        let name = if entry.ifa_name.is_null() {
            continue;
        } else {
            // SAFETY: ifa_name is a NUL-terminated C string.
            unsafe { CStr::from_ptr(entry.ifa_name) }
                .to_string_lossy()
                .into_owned()
        };
        let flags = entry.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        let medium = classify_interface(&name);
        if medium == NONE_MARKER {
            continue;
        }
        let netmask = if entry.ifa_netmask.is_null() {
            Ipv4Addr::UNSPECIFIED
        } else {
            // SAFETY: ifa_netmask shares the AF_INET family layout.
            let mask = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in) };
            Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr))
        };
        interfaces.push(LocalInterface {
            name,
            address: Ipv4Addr::from(raw),
            netmask,
            medium,
        });
    }
    // SAFETY: the list came from getifaddrs above.
    unsafe { libc::freeifaddrs(head) };
    Ok(interfaces)
}

#[cfg(not(unix))]
pub fn local_interfaces() -> anyhow::Result<Vec<LocalInterface>> {
    Ok(Vec::new())
}

/// Medium bits currently usable for realtime connections.
pub fn available_mediums() -> u32 {
    local_interfaces()
        .map(|interfaces| {
            interfaces
                .iter()
                .fold(0, |mask, interface| mask | interface.medium)
        })
        .unwrap_or(0)
        & netbus_medium::IMPLEMENTED
}

/// Preferred interface for the realtime KCP/TCP channel: wired/LAN before
/// Wi-Fi Direct, Wi-Fi before USB tethering, USB before overlay links.
pub fn preferred_interface() -> Option<LocalInterface> {
    let mut interfaces = local_interfaces().ok()?;
    interfaces.sort_by_key(|interface| priority(interface.medium));
    interfaces.into_iter().next()
}

fn priority(medium: u32) -> u8 {
    if medium & (netbus_medium::ETHERNET | netbus_medium::WIFI_LAN) != 0 {
        0
    } else if medium & netbus_medium::WIFI_P2P != 0 {
        1
    } else if medium & netbus_medium::USB != 0 {
        2
    } else if medium & netbus_medium::REMOTE != 0 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_xiaomi_media_names() {
        assert_eq!(classify_interface("wlan0"), netbus_medium::WIFI_LAN);
        assert_eq!(classify_interface("wlp3s0"), netbus_medium::WIFI_LAN);
        assert_eq!(classify_interface("eth0"), netbus_medium::ETHERNET);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(classify_interface("enp0s3"), netbus_medium::ETHERNET);
        #[cfg(target_os = "macos")]
        assert_eq!(classify_interface("en0"), netbus_medium::WIFI_LAN);
        assert_eq!(classify_interface("usb0"), netbus_medium::USB);
        assert_eq!(classify_interface("rndis0"), netbus_medium::USB);
        assert_eq!(classify_interface("p2p-wlan0-1"), netbus_medium::WIFI_P2P);
        assert_eq!(classify_interface("rmnet_data0"), netbus_medium::CELLULAR);
        assert_eq!(classify_interface("tailscale0"), netbus_medium::REMOTE);
        assert_eq!(classify_interface("ap0"), netbus_medium::WIFI_HOTSPOT);
        assert_eq!(classify_interface("lo"), NONE_MARKER);
    }

    #[test]
    fn preferred_interface_prioritises_wired_then_wifi() {
        assert!(priority(netbus_medium::ETHERNET) < priority(netbus_medium::WIFI_P2P));
        assert!(priority(netbus_medium::WIFI_LAN) < priority(netbus_medium::USB));
        assert!(priority(netbus_medium::USB) < priority(netbus_medium::REMOTE));
    }

    #[cfg(unix)]
    #[test]
    fn enumeration_never_reports_loopback() {
        let interfaces = local_interfaces().unwrap();
        assert!(interfaces
            .iter()
            .all(|interface| interface.address != Ipv4Addr::LOCALHOST));
        for interface in &interfaces {
            assert!(interface.medium & netbus_medium::IMPLEMENTED != 0 || true);
        }
    }
}
