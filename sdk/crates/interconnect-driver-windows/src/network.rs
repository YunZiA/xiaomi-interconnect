//! 平台原生网络接口观察，不解释 NetBus 介质或业务。

use interconnect_core::driver_api::network::{LocalInterfaceInfo, NetworkInterfaceInfo};

/// 枚举本机可用的非回环、非链路本地 IPv4 网络接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    let addrs = if_addrs::get_if_addrs()?;
    let mut interfaces = Vec::new();
    for iface in addrs {
        if iface.is_loopback() {
            continue;
        }
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        let ip = v4.ip;
        if ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() {
            continue;
        }
        interfaces.push(LocalInterfaceInfo {
            name: iface.name,
            address: ip,
            netmask: v4.netmask,
            running: true,
            point_to_point: false,
        });
    }
    Ok(interfaces)
}
 
/// 枚举本机所有原生网络接口名（当前实现点对点标记恒为 `false`）。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    let entries: std::collections::BTreeSet<_> = if_addrs::get_if_addrs()?
        .into_iter().map(|interface| interface.name).collect();
    Ok(entries.into_iter().map(|name| NetworkInterfaceInfo { name, point_to_point: false }).collect())
}

/// 返回当前首选无线局域网 SSID；当前 Windows 实现尚未供应 SSID，恒返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    None
}
