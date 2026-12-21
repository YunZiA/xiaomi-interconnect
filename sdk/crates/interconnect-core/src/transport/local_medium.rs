//! 通用 NetBus 介质分类和选择策略，平台通过接口快照注入观察数据。

use std::net::Ipv4Addr;

use crate::{wire::ble_constants::netbus_medium, driver_api::network::LocalInterfaceInfo};

/// 已归入 NetBus 介质的一个可用 IPv4 接口。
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

/// 按 HyperOS 的介质分组判定接口。
pub fn classify_interface(name: &str) -> u32 {
    let name = name.to_ascii_lowercase();
    if name.starts_with("p2p") || name.starts_with("wfd") || name.contains("direct") {
        netbus_medium::WIFI_P2P
    } else if name.starts_with("wlan")
        || name.starts_with("wlp")
        || name.starts_with("wl")
        || name.starts_with("wifi")
        || name.contains("wi-fi")
        || name.contains("wlan")
        || name.contains("无线")
    {
        netbus_medium::WIFI_LAN
    } else if name.starts_with("usb") || name.starts_with("rndis") || name.starts_with("enx") {
        netbus_medium::USB
    } else if name.starts_with("eth") || name.contains("以太网") || name.contains("ethernet") {
        netbus_medium::ETHERNET
    } else if name.starts_with("en") {
        // Linux 上的 `en*`（如 enp0s3/enp1s0）为有线以太网，而 macOS 将 Wi-Fi 接口命名为
        // `en0`/`en1`，因此相同前缀在不同操作系统上对应不同介质。
        #[cfg(target_os = "macos")]
        {
            netbus_medium::WIFI_LAN
        }
        #[cfg(not(target_os = "macos"))]
        {
            netbus_medium::ETHERNET
        }
    } else if name.starts_with("rmnet") || name.starts_with("wwan") || name.starts_with("ccmni") {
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

/// 未识别的介质返回 0。
pub const NONE_MARKER: u32 = 0;

/// 平台接口映射到 NetBus 介质；保留原有 Unix 未知介质过滤与 Windows 回退规则。
pub fn local_interfaces(interfaces: impl IntoIterator<Item = LocalInterfaceInfo>) -> Vec<LocalInterface> {
    interfaces.into_iter()
        .filter_map(|iface| {
            let medium = classify_interface(&iface.name);
            #[cfg(unix)]
            if medium == NONE_MARKER {
                return None;
            }
            #[cfg(not(unix))]
            let medium = if medium == NONE_MARKER {
                netbus_medium::WIFI_LAN
            } else {
                medium
            };
            Some(LocalInterface {
                name: iface.name,
                address: iface.address,
                netmask: iface.netmask,
                medium,
            })
        })
        .collect()
}

/// 当前可用于实时连接的介质位图。
pub fn available_mediums(interfaces: &[LocalInterface]) -> u32 {
    interfaces.iter().fold(0, |mask, interface| mask | interface.medium)
        & netbus_medium::IMPLEMENTED
}

/// 实时 KCP/TCP 介质优先级：有线/WLAN、Wi-Fi Direct、USB 共享、覆盖网络。
pub fn preferred_interface(mut interfaces: Vec<LocalInterface>) -> Option<LocalInterface> {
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
