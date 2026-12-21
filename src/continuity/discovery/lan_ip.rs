//! 应用提供平台接口快照，复用 SDK 的局域网端点选择规则。

pub fn preferred_lan_ipv4() -> Option<String> {
    interconnect_core::sdk::protocol::lan_ip::preferred_lan_ipv4(
        crate::platform::net_interfaces::ipv4_interfaces().ok()?,
    ).map(|address| address.to_string())
}

pub use crate::platform::net_interfaces::preferred_lan_ssid;

/// 与当前本机首选 IPv4 使用相同的线路网段规则。
pub(crate) fn is_same_lan_subnet(ip: &str) -> bool {
    let local = preferred_lan_ipv4().and_then(|address| address.parse().ok());
    super::endpoint_cache::is_same_ipv4_subnet(local, ip, false)
}
