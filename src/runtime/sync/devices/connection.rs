//! 设备连接状态与可见设备聚合：只保留当前实时发现或存在活跃认证路由的设备，
//! 不再把离线端点缓存合成为可见设备卡片。

use crate::continuity::discovery::endpoint_cache::{
    automatic_cached_type, device_id_key, same_device_id,
};
use crate::continuity::discovery::mdns::{
    ConnectionState, DiscoveredXiaomiDevice, DiscoveryProtocol, TrustState,
    lyra_device_type_label,
};
use serde_json::{Map, Value};
use std::collections::HashSet;

fn has_route(routes: &HashSet<String>, id_upper: &str) -> bool {
    routes.contains(id_upper) || routes.iter().any(|entry| same_device_id(entry, id_upper))
}

fn non_empty_str<'a>(meta: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    meta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// 副身份可能先通过入站认证看到手机。只补全本次展示所需的属性，不将它的端点、
/// 自报别名或断线后的历史记录写到主身份，避免主身份据此发起连接。
pub(super) fn add_authenticated_names(
    meta: &mut Map<String, Value>,
    snapshot: &interconnect_core::sdk::EngineSnapshot,
) {
    for entry in &snapshot.peer_metadata {
        if !snapshot.message_center_peers.iter().any(|active| {
            active.medium == entry.medium && active.peer.short_id == entry.peer.short_id
                && active.peer.cert_did == entry.peer.cert_did
        }) {
            continue;
        }
        let id = entry.peer.short_id.to_string().to_ascii_uppercase();
        let device = &entry.metadata;
        meta.entry(id).or_insert_with(|| serde_json::json!({
            "device_type": device.device_type,
            "device_name": device.device_name,
            "model_name": device.model_name,
            "market_name": device.market_name,
        }));
    }
}

fn extract_wlan_endpoint(
    meta: &Map<String, Value>,
    same_subnet: &impl Fn(&str) -> bool,
) -> (Option<String>, Option<u16>) {
    let Some(ip) = non_empty_str(meta, "ip").filter(|s| same_subnet(s)) else {
        return (None, None);
    };
    let port = meta
        .get("kcp_port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0);
    (Some(ip.to_string()), port)
}

/// 聚合当前可见设备列表：仅保留实时发现或具备活跃认证路由的设备，并用端点缓存补全元数据。
pub(super) fn assemble_visible_devices(
    mut devices: Vec<DiscoveredXiaomiDevice>,
    local_device_id: Option<&str>,
    same_account_hash: Option<[u8; 2]>,
    persisted_meta: &Map<String, Value>,
    connected: &HashSet<String>,
    ble_authenticated: &HashSet<String>,
    same_subnet: impl Fn(&str) -> bool,
) -> Vec<DiscoveredXiaomiDevice> {
    let local_id_upper = local_device_id.and_then(device_id_key).unwrap_or_default();

    // 仅当设备当前存在活跃认证路由且未出现在实时发现中时，才从缓存元数据补回条目。
    for (meta_id, value) in persisted_meta {
        let Some(id_upper) = device_id_key(meta_id) else {
            continue;
        };
        if id_upper.is_empty() || id_upper == local_id_upper {
            continue;
        }
        let has_wlan_route = has_route(connected, &id_upper);
        let has_ble_route = has_route(ble_authenticated, &id_upper);
        if !has_wlan_route && !has_ble_route {
            continue;
        }
        if devices.iter().any(|d| same_device_id(&d.device_id, &id_upper)) {
            continue;
        }
        let Some(meta) = value.as_object() else {
            continue;
        };
        let device_type = meta
            .get("device_type")
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(0);
        let saved_name = non_empty_str(meta, "device_name").unwrap_or("Xiaomi Device");
        let saved_model = non_empty_str(meta, "model_name").unwrap_or("");
        let saved_market = non_empty_str(meta, "market_name").unwrap_or("");
        let updated_at = meta
            .get("updated_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let (ip_addresses, kcp_port, kcp_endpoint_source) = if has_wlan_route {
            let (ip, port) = extract_wlan_endpoint(meta, &same_subnet);
            let ips = ip.into_iter().collect();
            let source = port.map(|_| "ble_MessageCenter".to_string());
            (ips, port, source)
        } else {
            (Vec::new(), None, None)
        };

        let (protocol, hostname, service_type, service_fullname) = if has_ble_route {
            (
                DiscoveryProtocol::XiaomiBle,
                format!("{id_upper}.ble.local."),
                "_xiaomi-ble._ble.local.".to_string(),
                format!("{id_upper}._xiaomi-ble._ble.local."),
            )
        } else {
            (
                DiscoveryProtocol::XiaomiLyraMdns,
                format!("{id_upper}.local."),
                "_lyra-mdns._udp.local.".to_string(),
                format!("{id_upper}._lyra-mdns._udp.local."),
            )
        };

        devices.push(DiscoveredXiaomiDevice {
            device_id: id_upper,
            account_hash: same_account_hash,
            device_name: saved_name.to_string(),
            name_source: "ble_MessageCenter".to_string(),
            device_type: lyra_device_type_label(device_type),
            model_name: saved_model.to_string(),
            market_name: saved_market.to_string(),
            ip_addresses,
            hostname,
            discovery_port: 0,
            kcp_port,
            kcp_endpoint_source,
            service_type,
            service_fullname,
            protocol,
            transport: String::new(),
            medium_type: None,
            wifi_channel: None,
            advertised_at_ms: None,
            observed_at_ms: updated_at,
            app_data_len: None,
            app_data_sha256: None,
            trust_state: TrustState::Unknown,
            connection_state: ConnectionState::NotConnected,
            sync_capable: false,
        });
    }

    for device in &mut devices {
        let Some(id_upper) = device_id_key(&device.device_id) else {
            continue;
        };
        let has_wlan_route = has_route(connected, &id_upper);
        let has_ble_route = has_route(ble_authenticated, &id_upper);

        if let Some(meta) = persisted_meta.get(&id_upper).and_then(Value::as_object) {
            if device.device_name.is_empty()
                || device.device_name.starts_with("Xiaomi Device")
                || device.name_source == "ble_advertisement"
            {
                if let Some(saved_name) = non_empty_str(meta, "device_name") {
                    device.device_name = saved_name.to_string();
                }
            }
            if device.model_name.is_empty() {
                if let Some(saved_model) = non_empty_str(meta, "model_name") {
                    device.model_name = saved_model.to_string();
                }
            }
            if device.market_name.is_empty() {
                if let Some(saved_market) = non_empty_str(meta, "market_name") {
                    device.market_name = saved_market.to_string();
                }
            }
            if device.device_type.is_empty() || device.device_type == "xiaomi_unknown" {
                if let Some(saved_type) = meta
                    .get("device_type")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .filter(|&v| v > 0)
                {
                    device.device_type = lyra_device_type_label(saved_type);
                }
            }

            let matching_type = automatic_cached_type(persisted_meta.get(&id_upper).unwrap())
                .is_some_and(|kind| lyra_device_type_label(kind) == device.device_type);
            if has_wlan_route && matching_type {
                let (ip, port) = extract_wlan_endpoint(meta, &same_subnet);
                if let Some(ip) = ip {
                    if !device.ip_addresses.iter().any(|existing| existing == &ip) {
                        device.ip_addresses.push(ip);
                    }
                    if device.kcp_port.is_none() {
                        device.kcp_port = port;
                    }
                }
            }
        }

        device.ip_addresses.retain(|ip| same_subnet(ip));
        if !has_wlan_route {
            device.ip_addresses.clear();
            device.kcp_port = None;
        }
        apply_live_routes(device, has_wlan_route, has_ble_route);
    }

    // 尚无稳定 Lyra 短 ID 的旧广播不作为业务设备；名称补全不得影响去重身份。
    devices.retain(|d| {
        let Some(id_up) = device_id_key(&d.device_id) else {
            return false;
        };
        id_up.len() == 8
            || has_route(connected, &id_up)
            || has_route(ble_authenticated, &id_up)
            || persisted_meta.contains_key(&id_up)
    });

    devices
}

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

    fn ble_discovered_device(id: &str, name: &str) -> DiscoveredXiaomiDevice {
        serde_json::from_value(serde_json::json!({
            "device_id": id, "device_name": name,
            "name_source": "ble_advertisement", "device_type": "xiaomi_phone",
            "ip_addresses": [], "hostname": format!("{id}.ble.local."),
            "discovery_port": 0, "kcp_port": null,
            "service_type": "_xiaomi-ble._ble.local.",
            "service_fullname": format!("{id}._xiaomi-ble._ble.local."),
            "protocol": "xiaomi_ble", "transport": "ble",
            "observed_at_ms": 1700000000000i64, "trust_state": "unknown",
            "connection_state": "not_connected", "sync_capable": false
        }))
        .unwrap()
    }

    fn persisted_phone_entry(id: &str, name: &str, ip: &str, port: u16) -> Value {
        serde_json::json!({
            "device_id": id,
            "device_type": 1,
            "device_name": name,
            "model_name": "example_model",
            "market_name": "Example Phone",
            "ip": ip,
            "kcp_port": port,
            "updated_at_ms": 1700000000000i64
        })
    }

    #[test]
    fn offline_cached_endpoint_is_hidden_even_when_fresh_and_same_subnet() {
        let mut persisted = Map::new();
        persisted.insert(
            "AABBCCDD".into(),
            persisted_phone_entry("AABBCCDD", "示例离线手机", "192.0.2.10", 52117),
        );
        let visible = assemble_visible_devices(
            Vec::new(),
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &HashSet::new(),
            &HashSet::new(),
            |_| true,
        );
        assert!(visible.is_empty());
    }

    #[test]
    fn connected_peers_without_live_discovery_remain_visible_by_active_route() {
        let mut persisted = Map::new();
        persisted.insert(
            "AA11BB22".into(),
            persisted_phone_entry("AA11BB22", "在线WLAN手机", "192.0.2.11", 52117),
        );
        persisted.insert(
            "CC33DD44".into(),
            persisted_phone_entry("CC33DD44", "在线BLE手机", "192.0.2.12", 52118),
        );
        persisted.insert(
            "EE55FF66".into(),
            persisted_phone_entry("EE55FF66", "离线缓存手机", "192.0.2.13", 52119),
        );

        let connected = HashSet::from(["AA11BB22".to_string()]);
        let ble_authenticated = HashSet::from(["CC33DD44".to_string()]);
        let visible = assemble_visible_devices(
            Vec::new(),
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &connected,
            &ble_authenticated,
            |ip| ip.starts_with("192.0.2."),
        );
        assert_eq!(visible.len(), 2);

        let wlan_dev = visible.iter().find(|d| d.device_id == "AA11BB22").unwrap();
        assert_eq!(wlan_dev.connection_state, ConnectionState::Connected);
        assert_eq!(wlan_dev.transport, "wlan");
        assert_eq!(wlan_dev.ip_addresses, vec!["192.0.2.11".to_string()]);
        assert_eq!(wlan_dev.kcp_port, Some(52117));
        assert!(!wlan_dev.has_ble());

        let ble_dev = visible.iter().find(|d| d.device_id == "CC33DD44").unwrap();
        assert_eq!(ble_dev.connection_state, ConnectionState::Connected);
        assert_eq!(ble_dev.transport, "ble");
        assert!(ble_dev.ip_addresses.is_empty());
        assert_eq!(ble_dev.kcp_port, None);
        assert!(ble_dev.has_ble());

        assert!(visible.iter().all(|d| d.device_id != "EE55FF66"));
    }

    #[test]
    fn live_discovered_peer_stays_visible_and_enriched_without_claiming_connected() {
        let mut persisted = Map::new();
        persisted.insert(
            "AABBCCDD".into(),
            persisted_phone_entry("AABBCCDD", "测试手机名称", "192.0.2.20", 52117),
        );
        let live = vec![ble_discovered_device("AABBCCDD", "Xiaomi Device (AABBCCDD)")];
        let visible = assemble_visible_devices(
            live,
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &HashSet::new(),
            &HashSet::new(),
            |_| true,
        );
        assert_eq!(visible.len(), 1);
        let dev = &visible[0];
        assert_eq!(dev.device_name, "测试手机名称");
        assert_eq!(dev.model_name, "example_model");
        assert_eq!(dev.market_name, "Example Phone");
        assert_eq!(dev.connection_state, ConnectionState::NotConnected);
        assert!(!dev.sync_capable);
        assert!(dev.ip_addresses.is_empty());
        assert_eq!(dev.kcp_port, None);
    }

    #[test]
    fn disconnecting_peer_without_live_discovery_removes_it_from_visible_list() {
        let mut persisted = Map::new();
        persisted.insert(
            "AABBCCDD".into(),
            persisted_phone_entry("AABBCCDD", "示例手机", "192.0.2.30", 52117),
        );
        let connected = HashSet::from(["AABBCCDD".to_string()]);
        let online = assemble_visible_devices(
            Vec::new(),
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &connected,
            &HashSet::new(),
            |_| true,
        );
        assert_eq!(online.len(), 1);

        let offline = assemble_visible_devices(
            Vec::new(),
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &HashSet::new(),
            &HashSet::new(),
            |_| true,
        );
        assert!(offline.is_empty());
    }

    #[test]
    fn live_unknown_discovery_restores_device_type_from_persisted_metadata() {
        let mut persisted = Map::new();
        persisted.insert(
            "AABBCCDD".into(),
            serde_json::json!({
                "device_id": "AABBCCDD",
                "device_type": 4,
                "device_name": "示例电脑",
                "updated_at_ms": 1700000000000i64
            }),
        );
        let mut live_pc = ble_discovered_device("AABBCCDD", "Xiaomi Device (AABBCCDD)");
        live_pc.device_type = "xiaomi_unknown".into();

        let visible = assemble_visible_devices(
            vec![live_pc],
            Some("11223344"),
            Some([1, 2]),
            &persisted,
            &HashSet::new(),
            &HashSet::new(),
            |_| true,
        );
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].device_type, "xiaomi_pc");
        assert!(visible[0].capabilities().automatic_session);
        assert!(visible[0].capabilities().ringfind);
        assert!(!visible[0].capabilities().notification_relay);
        assert!(!visible[0].capabilities().screen_mirror);
    }
}
