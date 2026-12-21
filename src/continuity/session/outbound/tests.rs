use super::*;

fn endpoint_candidate(
    id: &str,
    port: Option<u16>,
    live: bool,
) -> discovery::DiscoveredXiaomiDevice {
    discovery::DiscoveredXiaomiDevice {
        device_id: id.into(),
        account_hash: Some([0xa8, 0x6e]),
        device_name: "Test phone".into(),
        name_source: "test".into(),
        device_type: "phone".into(),
        model_name: String::new(),
        market_name: String::new(),
        ip_addresses: vec!["192.0.2.10".into()],
        hostname: "test.local".into(),
        discovery_port: 5353,
        kcp_port: port,
        kcp_endpoint_source: None,
        service_type: discovery::LYRA_SERVICE.into(),
        service_fullname: String::new(),
        protocol: if live {
            discovery::DiscoveryProtocol::XiaomiLyraMdns
        } else {
            discovery::DiscoveryProtocol::XiaomiBle
        },
        transport: String::new(),
        medium_type: Some(256),
        wifi_channel: None,
        advertised_at_ms: None,
        observed_at_ms: 0,
        app_data_len: None,
        app_data_sha256: None,
        trust_state: discovery::TrustState::Unknown,
        connection_state: discovery::ConnectionState::NotConnected,
        sync_capable: false,
    }
}

#[test]
fn kcp_endpoints_live_port_supersedes_stale_cache_in_either_order() {
    let cached = endpoint_candidate("aabbccdd", Some(41001), false);
    let live = endpoint_candidate("AABBCCDD", Some(41002), true);
    for candidates in [
        vec![cached.clone(), live.clone()],
        vec![live.clone(), cached.clone()],
    ] {
        assert_eq!(
            unique_kcp_endpoints(&candidates, None),
            vec!["192.0.2.10:41002".parse::<SocketAddr>().unwrap()]
        );
    }
}

#[test]
fn kcp_endpoints_cache_remains_fallback_without_usable_live_address() {
    let cached = endpoint_candidate("aabbccdd", Some(41001), false);
    let mut live = endpoint_candidate("AABBCCDD", Some(41002), true);
    live.ip_addresses = vec!["2001:db8::1".into()];
    assert_eq!(
        unique_kcp_endpoints(&[cached.clone(), live], None),
        vec!["192.0.2.10:41001".parse::<SocketAddr>().unwrap()]
    );
    let live = endpoint_candidate("aabbccdd", None, true);
    assert_eq!(
        unique_kcp_endpoints(&[cached, live], None),
        vec!["192.0.2.10:41001".parse::<SocketAddr>().unwrap()]
    );
}

#[test]
fn kcp_endpoints_live_device_does_not_hide_another_devices_cache() {
    let live = endpoint_candidate("AABBCCDD", Some(41002), true);
    let cached = endpoint_candidate("11223344", Some(41001), false);
    let endpoints = unique_kcp_endpoints(&[cached, live], None);
    assert!(endpoints.contains(&"192.0.2.10:41002".parse().unwrap()));
    assert!(endpoints.contains(&"192.0.2.10:41001".parse().unwrap()));
}

#[test]
fn kcp_endpoints_unusable_live_port_does_not_hide_cache() {
    let cached = endpoint_candidate("aabbccdd", Some(41001), false);
    let live = endpoint_candidate("AABBCCDD", Some(0), true);
    assert_eq!(
        unique_kcp_endpoints(&[live, cached], None),
        vec!["192.0.2.10:41001".parse::<SocketAddr>().unwrap()]
    );
}
