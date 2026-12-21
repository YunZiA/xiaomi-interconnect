//! 设备连接状态只反映当前认证路由，不把发现协议或缓存端点当作在线证据。

use crate::continuity::discovery::mdns::{ConnectionState, DiscoveredXiaomiDevice, TrustState};

pub(super) fn apply_live_routes(device: &mut DiscoveredXiaomiDevice, wlan: bool, ble: bool) {
    let (transport, medium) = match (wlan, ble) {
        (true, true) => ("wlan + ble", Some(256 | 2)),
        (true, false) => ("wlan", Some(256)),
        (false, true) => ("ble", Some(2)),
        (false, false) => ("", None),
    };
    device.transport = transport.into();
    device.medium_type = medium;
    device.sync_capable = wlan || ble;
    device.connection_state = if device.sync_capable {
        device.trust_state = TrustState::Authenticated;
        ConnectionState::Connected
    } else {
        ConnectionState::NotConnected
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached_device() -> DiscoveredXiaomiDevice {
        serde_json::from_value(serde_json::json!({
            "device_id": "AABBCCDD", "device_name": "示例手机",
            "name_source": "ble_MessageCenter", "device_type": "phone",
            "ip_addresses": ["192.0.2.10"], "hostname": "example.local.",
            "discovery_port": 0, "kcp_port": 12345,
            "service_type": "_xiaomi-ble._ble.local.", "service_fullname": "example",
            "protocol": "xiaomi_ble", "transport": "wlan + ble",
            "observed_at_ms": 1700000000000i64, "trust_state": "authenticated",
            "connection_state": "connected", "sync_capable": true
        }))
        .unwrap()
    }

    #[test]
    fn cached_address_and_previous_ble_discovery_do_not_prove_connection() {
        let mut device = cached_device();
        apply_live_routes(&mut device, false, false);
        assert_eq!(device.connection_state, ConnectionState::NotConnected);
        assert!(!device.sync_capable);
        assert_eq!(device.medium_type, None);
        assert!(device.transport.is_empty());
    }

    #[test]
    fn disconnecting_each_route_updates_connection_and_transport() {
        let mut device = cached_device();
        for (wlan, ble, label) in [
            (true, true, "wlan + ble"),
            (true, false, "wlan"),
            (false, true, "ble"),
        ] {
            apply_live_routes(&mut device, wlan, ble);
            assert_eq!(device.connection_state, ConnectionState::Connected);
            assert!(device.sync_capable);
            assert_eq!(device.transport, label);
        }
        apply_live_routes(&mut device, false, false);
        assert_eq!(device.connection_state, ConnectionState::NotConnected);
        apply_live_routes(&mut device, true, false);
        assert!(device.sync_capable);
    }
}
