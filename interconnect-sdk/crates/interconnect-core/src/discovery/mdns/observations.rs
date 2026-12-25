//! 合并当前仍有效的发现记录。原始缓存按介质各自保留，跨介质不转移信任或已连接状态。

use super::{DiscoveredXiaomiDevice as Device, DiscoveryProtocol, LYRA_MEDIUM_TYPE_WIFI_LAN};
use crate::domain::peer::discovery_key;
use crate::wire::ble_constants::medium_type::BLE;
use std::collections::BTreeMap;

pub(super) fn merge(devices: impl Iterator<Item = Device>) -> Vec<Device> {
    let mut entries = BTreeMap::new();
    for device in devices {
        let Some(id) = discovery_key(&device.device_id) else { continue };
        let ble = device.protocol == DiscoveryProtocol::XiaomiBle;
        // 没有账号摘要时，短标识不足以合并两个来源。先在各自来源内选出最新记录，
        // 避免新旧 mDNS 实例交叠时用 BLE 时间戳掩盖较新的 WLAN 地址。
        let key = (id, device.account_hash, device.account_hash.is_none() && ble);
        let pair = entries.entry(key).or_insert([None::<Device>, None]);
        let slot = &mut pair[usize::from(ble)];
        if slot.as_ref().is_none_or(|old| old.observed_at_ms < device.observed_at_ms) {
            *slot = Some(device);
        }
    }
    entries.into_values().filter_map(|[wlan, ble]| {
        let Some(mut current) = wlan else { return ble };
        let Some(device) = ble else { return Some(current) };
        current.observed_at_ms = current.observed_at_ms.max(device.observed_at_ms);
        if (current.kcp_port.is_none() || current.ip_addresses.is_empty())
            && device.kcp_port.is_some() && !device.ip_addresses.is_empty()
        {
            current.kcp_port = device.kcp_port;
            current.kcp_endpoint_source = device.kcp_endpoint_source;
            current.ip_addresses = device.ip_addresses;
        }
        if current.device_name.is_empty() || matches!(current.name_source.as_str(), "instance" | "mdns_instance") {
            current.device_name = device.device_name;
            current.name_source = device.name_source;
        }
        if current.device_type == "xiaomi_unknown" {
            current.device_type = device.device_type;
        }
        if current.market_name.is_empty() {
            current.market_name = device.market_name;
        }
        if current.model_name.is_empty() {
            current.model_name = device.model_name;
        }
        // 组合位图只用于本地展示。mDNS TXT 继续发布单枚举 256。
        current.medium_type = Some(LYRA_MEDIUM_TYPE_WIFI_LAN | BLE);
        current.transport = "wlan + ble".into();
        Some(current)
    }).collect()
}

#[cfg(test)]
mod tests {
    use crate::identity::cert_enrol::local_test_identity::TestAuthority;

    #[test]
    fn macbook_certificate_discovery_type_account_and_endpoint_round_trip() {
        let (profile, identity) = TestAuthority::new().identity_with_device_type("fixture", 14);
        let config = super::super::LyraAdvertisementConfig::from_profile_and_enrolled_identity(
            &profile, &identity, "示例 MacBook", 1, 43210, 1,
        ).unwrap();
        let bytes = super::super::build_lyra_app_data(&config).unwrap();
        let info = super::super::parse_lyra_app_data(&bytes).unwrap();
        assert_eq!(info.device_type, 14);
        assert_eq!(info.short_device_id, profile.device_id_short_hex());
        assert_eq!(info.account_hash, Some(config.account_hash));
        assert_eq!(info.kcp_port, Some(43210));
        assert_eq!(info.device_name.as_deref(), Some("示例 MacBook"));
    }
}
