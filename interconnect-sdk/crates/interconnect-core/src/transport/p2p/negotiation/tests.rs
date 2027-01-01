use super::*;
use crate::driver_api::{
    wifi_p2p::{P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState},
    StopToken,
};
use crate::wire::netbus_frame::{
    LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame, LogiConnServerQueryFrame,
};
use std::net::SocketAddr;
use std::sync::Mutex;

struct MockDriver(WifiConnectionState);

impl WifiP2pDriver for MockDriver {
    fn capabilities(&self) -> P2pCapabilities {
        P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
            host_autonomous_go: false,
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(WifiInterfaceInfo {
            state: self.0,
            ..Default::default()
        })
    }

    fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
        anyhow::bail!("mock only tests negotiation")
    }
}

struct SoftApRoleDriver;

impl WifiP2pDriver for SoftApRoleDriver {
    fn capabilities(&self) -> P2pCapabilities {
        P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
            host_autonomous_go: false,
        }
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        WifiConcurrencyCapabilities {
            sta_gc: CapabilityState::Advertised,
            ..Default::default()
        }
    }

    fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
        matches!(role_pair_type, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP)
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(WifiInterfaceInfo {
            state: WifiConnectionState::Connected,
            ..Default::default()
        })
    }

    fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
        anyhow::bail!("mock only tests role action selection")
    }
}

struct ConcurrentOnlyHost;

impl crate::host_api::HostAdapter for ConcurrentOnlyHost {
    fn snapshot(&self) -> crate::host_api::HostSnapshot {
        unreachable!()
    }

    fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
        unreachable!()
    }

    fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
        Vec::new()
    }

    fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
        Default::default()
    }

    fn wifi_direct_mode(&self) -> WifiDirectMode {
        WifiDirectMode::ConcurrentOnly
    }
}

/// 将测试用地址文本解析为 `SocketAddr`；非法字面量会使测试失败。
fn addr(value: &str) -> SocketAddr {
    value.parse().expect("socket address")
}

/// 确认 RFC 1918 私网、RFC 6598 CGNAT 与同子网直连被视为局域网，而 P2P、外网、链路本地与 IPv6 不计入。
#[test]
fn lan_addresses_are_recognised() {
    use crate::host_api::LocalInterfaceInfo;

    assert!(addr_is_lan(addr("192.168.2.131:44523")));
    assert!(addr_is_lan(addr("10.1.2.3:1234")));
    assert!(addr_is_lan(addr("100.64.0.1:44523")));
    assert!(addr_is_lan(addr("100.127.255.254:44523")));
    assert!(!addr_is_lan(addr("100.63.255.254:44523")));
    assert!(!addr_is_lan(addr("100.128.0.1:44523")));
    assert!(!addr_is_lan(addr("192.168.49.1:44523")));
    assert!(!addr_is_lan(addr("8.8.8.8:53")));
    assert!(!addr_is_lan(addr("169.254.10.1:1234")));
    assert!(!addr_is_lan(addr("[fe80::1]:1234")));
    assert!(is_wifi_p2p_go_addr(addr("192.168.49.1:44523")));
    assert!(is_wifi_p2p_go_addr(addr("192.168.49.88:52117")));
    assert!(!is_wifi_p2p_go_addr(addr("192.168.43.1:52117")));
    assert!(!is_wifi_p2p_go_addr(addr("192.168.1.1:52117")));
    assert!(!is_wifi_p2p_go_addr(addr("127.0.0.1:52117")));
    assert!(!is_wifi_p2p_go_addr(addr("192.0.2.1:52117")));

    let campus_ifaces = [
        LocalInterfaceInfo {
            name: "eth0".into(),
            address: "198.51.100.10".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        },
        LocalInterfaceInfo {
            name: "wlan0".into(),
            address: "10.1.10.5".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        },
    ];
    // 校园网公网段同子网直连 -> 局域网；非同子网公网 -> 非局域网。
    assert!(endpoint_on_local_lan(
        addr("198.51.100.20:52117"),
        &campus_ifaces
    ));
    assert!(!endpoint_on_local_lan(
        addr("8.8.8.8:52117"),
        &campus_ifaces
    ));
    // 企业/校园网有线与无线跨 VLAN 内网（RFC1918 / CGNAT）仍视为局域网，避免误触发 P2P 切网。
    assert!(endpoint_on_local_lan(
        addr("10.2.20.9:52117"),
        &campus_ifaces
    ));
    assert!(endpoint_on_local_lan(
        addr("100.64.10.20:52117"),
        &campus_ifaces
    ));
    // 手机 P2P GO 网段即使网卡列表包含 192.168.49.x 也绝不判为常规局域网。
    let joined_p2p = [LocalInterfaceInfo {
        name: "wlan0".into(),
        address: "192.168.49.2".parse().unwrap(),
        netmask: "255.255.255.0".parse().unwrap(),
        running: true,
        point_to_point: false,
    }];
    assert!(!endpoint_on_local_lan(
        addr("192.168.49.1:52117"),
        &joined_p2p
    ));
}

#[test]
fn active_local_subnet_filters_stale_off_subnet_and_allows_joined_p2p_or_router() {
    use crate::host_api::LocalInterfaceInfo;
    let home_wifi = [LocalInterfaceInfo {
        name: "wlan0".into(),
        address: "192.168.1.15".parse().unwrap(),
        netmask: "255.255.255.0".parse().unwrap(),
        running: true,
        point_to_point: false,
    }];
    assert!(!is_on_active_local_subnet(
        addr("192.168.49.1:52117"),
        &home_wifi
    ));
    assert!(is_on_active_local_subnet(
        addr("192.168.1.20:52117"),
        &home_wifi
    ));
    assert!(is_on_active_local_subnet(
        addr("127.0.0.1:52117"),
        &home_wifi
    ));

    let joined_p2p = [LocalInterfaceInfo {
        name: "wlan0".into(),
        address: "192.168.49.2".parse().unwrap(),
        netmask: "255.255.255.0".parse().unwrap(),
        running: true,
        point_to_point: false,
    }];
    assert!(is_on_active_local_subnet(
        addr("192.168.49.1:52117"),
        &joined_p2p
    ));
    assert!(is_on_active_local_subnet(addr("192.0.2.10:52117"), &[]));
}

#[test]
fn p2p_policy_tracks_handshake_and_association_lifetimes() {
    struct DummyGuard;
    impl P2pJoinGuard for DummyGuard {}

    let policy = P2pPolicy::default();
    assert!(!policy.is_p2p_handshaking());
    assert!(!policy.has_active_p2p_association());

    let hs = policy.begin_p2p_handshake();
    let assoc =
        policy.track_association_for_action(P2pAction::JoinLegacySwitchSta, Box::new(DummyGuard));
    assert!(policy.is_p2p_handshaking());
    assert!(policy.has_active_p2p_association());

    drop(hs);
    assert!(!policy.is_p2p_handshaking());
    assert!(policy.has_active_p2p_association());

    drop(assoc);
    assert!(!policy.has_active_p2p_association());
}

/// 确认缺少可用 P2P 后端时不会声明或允许 Wi-Fi Direct 升级。
#[test]
fn platforms_without_p2p_never_offer_upgrade() {
    let policy = P2pPolicy::default();
    assert!(!policy.p2p_advertise_medium());
    assert!(!policy.p2p_upgrade_allowed(true));
    assert!(!policy.p2p_upgrade_allowed(false));
    // 不能入组时连“拒绝”都不回：手机把任何 upgrade 帧都当成正在接入。
    assert!(policy.p2p_query_response(true, None, "", true).is_none());
    // 能力位里也不能出现 Wi-Fi Direct 标志，否则手机会先问升级。
    assert_eq!(
        policy.wifi_capabilities(None) & crate::wire::netbus_frame::WIFI_CAPABILITIES_P2P_BITS,
        0
    );
}

/// 通用业务（如剪贴板）在同网时保持 WLAN，而互传（`pcmanager:miLyraShareTransfer`）
/// 因手机端 `J1/q.java` 无 WLAN 回退分支，在平台支持 P2P 时必须允许升级且设备信息持续声明 P2P。
#[test]
fn auto_keeps_wlan_for_clipboard_but_allows_mishare_p2p_on_lan() {
    for state in [
        WifiConnectionState::Connected,
        WifiConnectionState::Disconnected,
        WifiConnectionState::Unknown,
    ] {
        let policy = P2pPolicy::new(Arc::new(MockDriver(state)), P2pPreference::Auto);
        // 已证实对端同网即不升级；本机 Wi-Fi 状态未知不应改变此规则。
        assert!(!policy.p2p_upgrade_allowed(true));
        assert!(policy.p2p_upgrade_allowed(false));
        assert!(!policy.p2p_upgrade_allowed_for_service(false, true));
        assert!(policy.p2p_upgrade_allowed_for_service(true, true));
        assert!(policy.p2p_upgrade_allowed_for_service(true, false));
        policy.note_lan_peer_visible();
        assert!(policy.lan_peer_visible());
        assert!(policy.p2p_advertise_medium());
        assert_eq!(policy.wifi_capabilities(Some(true)), 0x0078_BCEF);
        assert_eq!(policy.local_wifi_info().state, state);
    }
}

#[test]
fn diagnostics_skip_frequency_probes_but_direct_negotiation_measures_the_channel() {
    #[derive(Default)]
    struct CountingDriver(AtomicUsize);

    impl WifiP2pDriver for CountingDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                ..Default::default()
            }
        }

        fn passive_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "示例地址".into(),
                ..Default::default()
            })
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Some(WifiInterfaceInfo {
                frequency_mhz: 5955,
                ..self.passive_wifi_info()?
            })
        }

        fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
            unreachable!()
        }
    }

    let driver = Arc::new(CountingDriver::default());
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    for _ in 0..3 {
        let (wifi, _) = policy.wifi_diagnostics();
        assert_eq!(wifi.mac_addr, "示例地址");
        assert_eq!(wifi.frequency_mhz, 0);
        assert!(policy.p2p_advertise_medium());
    }
    assert_eq!(driver.0.load(Ordering::Relaxed), 0);
    let query = policy.build_p2p_upgrade_query_frame().server_query.unwrap();
    assert_eq!(query.client_config.unwrap().frequency, 5955);
    assert_eq!(driver.0.load(Ordering::Relaxed), 1);
}

#[test]
fn concurrent_only_offer_excludes_soft_ap_even_when_driver_supports_both_roles() {
    let service = "fixture:transfer";
    let policy = P2pPolicy::new(Arc::new(SoftApRoleDriver), P2pPreference::Auto)
        .with_host(Arc::new(ConcurrentOnlyHost));
    let frame = policy
        .build_p2p_upgrade_query_frame_for_service(service, false)
        .unwrap();
    let query = frame.server_query.as_ref().unwrap();
    assert!(query.can_be_client_enabled() && !query.can_be_server);
    assert_eq!(
        P2pPolicy::client_role_pair_types_in_reply(&frame),
        [ROLE_PAIR_GC_GO]
    );
    assert_eq!(query.p2p_role_pair.as_ref().unwrap().role_pairs.len(), 1);
    assert!(policy.allow_client_join_for_service_with_role(service, false, ROLE_PAIR_GC_GO));
    assert!(!policy.allow_client_join_for_service_with_role(service, false, ROLE_PAIR_STA_SOFT_AP));
}

/// 角色 4 即使具备并发 GC 能力也必须走传统 STA 入组，让驱动按 DHCP 获取地址。
#[test]
fn soft_ap_role_forces_legacy_sta_action() {
    let policy = P2pPolicy::new(Arc::new(SoftApRoleDriver), P2pPreference::Auto);

    assert_eq!(
        policy.preferred_client_join_action_for_wire(true),
        Some(P2pAction::JoinConcurrentGc)
    );
    assert_eq!(
        policy.preferred_client_join_action_for_role(ROLE_PAIR_STA_SOFT_AP, true),
        Some(P2pAction::JoinLegacySwitchSta)
    );
    // 旧帧没有角色字段时仍沿用 role 1 的并发优先策略。
    assert_eq!(
        policy.preferred_client_join_action_for_role(0, true),
        Some(P2pAction::JoinConcurrentGc)
    );

    let query = LogiConnServerQueryFrame {
        p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
            role_pairs: vec![LogiConnP2pRolePairInfo {
                role_pair_type: ROLE_PAIR_STA_SOFT_AP,
                can_be_server: true,
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let constrained = policy.with_host(Arc::new(ConcurrentOnlyHost));
    let reply = constrained.build_p2p_upgrade_reply_for_service(
        "pcmanager:miNfcShare",
        true,
        Some(&query),
        "",
        true,
    );
    assert!(P2pPolicy::client_role_pair_types_in_reply(&reply).is_empty());
}

#[test]
fn different_instances_keep_preference_and_lan_observation_independent() {
    let first = P2pPolicy::new(
        Arc::new(MockDriver(WifiConnectionState::Unknown)),
        P2pPreference::Always,
    );
    let second = P2pPolicy::new(
        Arc::new(MockDriver(WifiConnectionState::Unknown)),
        P2pPreference::Never,
    );
    first.note_lan_peer_visible();
    assert!(first.observed_lan.lock().is_some());
    assert!(second.observed_lan.lock().is_none());
    assert!(first.p2p_upgrade_allowed(true));
    assert!(!second.p2p_upgrade_allowed(false));
}

#[test]
fn lan_peer_visible_expires_and_renews_on_note_lan_peer_visible() {
    let mut policy = P2pPolicy::default();
    // 启动宽限期（30s）过期且未收到局域网观测时，lan_peer_visible 应为 false。
    if let Some(past_grace) = Instant::now().checked_sub(Duration::from_secs(31)) {
        policy.created = past_grace;
        assert!(!policy.lan_peer_visible());
    }
    // 超过 120s 的历史观测应过期，调用 note_lan_peer_visible 后应立即续期。
    if let Some(expired_obs) = Instant::now().checked_sub(Duration::from_secs(121)) {
        *policy.observed_lan.lock() = Some(expired_obs);
        assert!(!policy.lan_peer_visible());
        policy.note_lan_peer_visible();
        assert!(policy.lan_peer_visible());
        let renewed = policy.observed_lan.lock().unwrap();
        assert!(renewed > expired_obs);
    }
}

#[test]
fn policy_persists_history_via_host_and_tracks_shared_peer_leases() {
    use crate::driver_api::wifi_p2p::{
        AdapterCompatibilityRecord, AdapterVerificationLevel, NetworkInterfaceId,
        PrimaryNetworkSnapshot, WifiBusType, WifiVendor,
    };

    struct HistoryHost {
        mode: Mutex<WifiDirectMode>,
        saved: Mutex<Vec<AdapterCompatibilityRecord>>,
    }

    impl crate::host_api::HostAdapter for HistoryHost {
        fn snapshot(&self) -> crate::host_api::HostSnapshot {
            unreachable!()
        }
        fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
            unreachable!()
        }
        fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
            Default::default()
        }
        fn wifi_direct_mode(&self) -> WifiDirectMode {
            *self.mode.lock().unwrap()
        }
        fn load_wifi_compatibility_records(&self) -> Vec<AdapterCompatibilityRecord> {
            self.saved.lock().unwrap().clone()
        }
        fn save_wifi_compatibility_records(&self, records: &[AdapterCompatibilityRecord]) {
            *self.saved.lock().unwrap() = records.to_vec();
        }
    }

    struct VirtualGoDriver;
    impl WifiP2pDriver for VirtualGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }
        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                vendor: WifiVendor::Intel,
                bus_type: WifiBusType::Pcie,
                driver_version: Some("23.50.0.1".into()),
                os_version: Some("Windows 11".into()),
                adapter_fingerprint: "fixture-fp-intel".into(),
                sta_go: CapabilityState::Advertised,
                sta_gc: CapabilityState::Unsupported,
                same_channel: CapabilityState::Advertised,
                multi_channel: CapabilityState::Unsupported,
                bands: vec![WifiBand::Band5Ghz],
                ..Default::default()
            }
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                frequency_mhz: 5745,
                interface: Some(NetworkInterfaceId("wlan0".into())),
                ..Default::default()
            })
        }
        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            Some(PrimaryNetworkSnapshot {
                connected: true,
                interface: NetworkInterfaceId("wlan0".into()),
                network_fingerprint: [0x33; 32],
                local_addresses: vec!["192.0.2.10".parse().unwrap()],
                default_route: None,
                frequency_mhz: Some(5745),
                connectivity: crate::driver_api::wifi_p2p::ConnectivityState::Online,
            })
        }
        fn join_group(
            &self,
            _: &P2pJoinConfig,
            _: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("unused")
        }
    }

    let host = Arc::new(HistoryHost {
        mode: Mutex::new(WifiDirectMode::ConcurrentOnly),
        saved: Mutex::new(Vec::new()),
    });
    let policy = P2pPolicy::new(Arc::new(VirtualGoDriver), P2pPreference::Auto)
        .with_host(host.clone());

    assert!(policy.allow_host_autonomous_go("pcmanager:miLyraShareTransfer", true));
    assert_eq!(
        policy.preferred_client_join_action(),
        Some(P2pAction::JoinLegacySwitchSta)
    );

    // 信道规划与实测回填：绝不伪填期望频率。
    let mut plan = policy.plan_go_channel(Some(2437)).unwrap();
    assert_eq!(plan.preferred_frequency_mhz, Some(5745));
    assert_eq!(plan.actual_go_frequency_mhz, None);
    policy.finalize_go_channel(&mut plan, Some(5745));
    assert_eq!(plan.concurrency, ChannelConcurrency::SameChannel);
    assert_eq!(
        policy.last_channel_plan().unwrap().actual_go_frequency_mhz,
        Some(5745)
    );

    // 本地自检仅记 LocalGoVerified，不直接晋升为 Verified。
    policy.record_local_go_self_test_verified();
    assert_eq!(
        host.saved.lock().unwrap()[0].verification_level,
        AdapterVerificationLevel::LocalGoVerified
    );
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Advertised
    );

    // 真实业务闭环后晋升为 Verified。
    policy.record_concurrent_session_verified(P2pAction::HostAutonomousGo);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Verified
    );

    // 主网断开触发 Unstable 熔断并累计主网中断计数。
    policy.record_concurrent_session_unstable(
        P2pAction::HostAutonomousGo,
        NetworkAnomaly::PrimaryWifiDisconnected,
    );
    assert_eq!(policy.primary_interruption_count(), 1);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Unstable
    );
    assert!(!policy.allow_host_autonomous_go("pcmanager:miLyraShareTransfer", true));

    // LanOnly 强制拒绝一切 P2P。
    *host.mode.lock().unwrap() = WifiDirectMode::LanOnly;
    assert!(!policy.allow_client_join_for_service("pcmanager:miLyraShareTransfer", false));

    // 同对端共享物理直连引用计数租约。
    let peer_id = ShortDeviceId::from_bytes([1, 2, 3, 4]);
    let endpoint = addr("192.0.2.88:52117");
    let g1 = policy.acquire_peer_link_lease(peer_id, endpoint);
    let g2 = policy.acquire_peer_link_lease(peer_id, endpoint);
    assert_eq!(policy.active_shared_peer_endpoint(&peer_id), Some(endpoint));
    assert!(policy.has_shared_peer_lease(None, endpoint));
    drop(g1);
    // 第一个业务（如互传）结束，投屏租约仍在 -> 物理链路保持活跃。
    assert_eq!(policy.active_shared_peer_endpoint(&peer_id), Some(endpoint));
    drop(g2);
    assert_eq!(policy.active_shared_peer_endpoint(&peer_id), None);
    assert!(!policy.has_shared_peer_lease(None, endpoint));
}

mod native_config_tests {
    use super::super::{client_role_pair_intersection, p2p_client_upgrade_reply, P2pPolicy};
    use crate::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnAvailableP2pRolePairFrame, LogiConnP2pRolePairInfo,
        LogiConnQueryP2pRolePairFrame, LogiConnServerAvailableFrame, LogiConnServerQueryFrame,
    };
    use prost::Message;

    #[test]
    fn group_channel_is_tag_five_and_never_encodes_mhz_or_device_type() {
        use crate::wire::netbus_frame::WifiP2pConfig;
        // 固定线路字节独立于本地结构声明，避免编码和解码同时写错字段仍能通过回环。
        let raw = [0x28, 0x24, 0x30, 0x04];
        let config = WifiP2pConfig::decode(&raw[..]).unwrap();
        assert_eq!((config.channel, config.device_type), (36, 4));
        assert_eq!(config.encode_to_vec(), raw);
        assert_eq!(WifiP2pConfig::decode(&[0x28, 0x0b][..]).unwrap().channel, 11);
        for (input, channel, band) in [
            (0, 0, 0), (6, 6, 1), (2437, 6, 1), (2484, 14, 1),
            (36, 36, 2), (5180, 36, 2), (5181, 0, 0), (5955, 0, 0),
        ] {
            assert_eq!(super::super::hosted_channel(input), (channel, band));
        }
    }

    fn phone_query() -> LogiConnServerQueryFrame {
        // 以原生解码结构构造 gc:go 查询：优先级 5、双方允许，网卡 0、链路模式 1。
        let roles = hex::decode("082010201a0c080110051801200130014001").unwrap();
        LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: 5805,
                ..Default::default()
            }),
            can_be_server: true,
            can_be_client: Some(true),
            role_select_type: 1,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame::decode(&roles[..]).unwrap()),
        }
    }

    #[test]
    fn server_query_uses_official_role_tags_and_client_default() {
        let client_only = LogiConnServerQueryFrame {
            can_be_client: Some(true),
            ..Default::default()
        };
        assert_eq!(client_only.encode_to_vec(), [0x18, 0x01]);

        let server_only = LogiConnServerQueryFrame {
            can_be_server: true,
            ..Default::default()
        };
        assert_eq!(server_only.encode_to_vec(), [0x10, 0x01]);

        let decoded_server_only = LogiConnServerQueryFrame::decode(&[0x10, 0x01][..]).unwrap();
        assert!(decoded_server_only.can_be_server);
        assert!(decoded_server_only.can_be_client.is_none());
        assert!(decoded_server_only.can_be_client_enabled());

        let decoded_client_disabled =
            LogiConnServerQueryFrame::decode(&[0x18, 0x00][..]).unwrap();
        assert!(!decoded_client_disabled.can_be_client_enabled());
    }

    #[test]
    fn p2p_reply_uses_native_card_and_transport_fields() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()),
            "192.0.2.10",
            "02:00:00:00:00:01",
            2437,
            0x0078_BCEF,
        );
        let query = reply.server_query.unwrap();
        assert_eq!(reply.frame_type, 2);
        assert!(query.can_be_client_enabled());
        assert!(!query.can_be_server);
        assert_eq!(query.role_select_type, 1);
        assert_eq!(query.client_config.unwrap().frequency, 5805);
        // 网卡字段 5/7 保持 0，链路模式字段 6/8 为 1，不得混入评分或频率。
        assert_eq!(
            hex::encode(query.p2p_role_pair.unwrap().encode_to_vec()),
            "082010201a0a08011005180130014001",
        );
    }

    #[test]
    fn p2p_reply_omits_unavailable_native_wlan_info() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()),
            "192.0.2.10",
            "02:00:00:00:00:01",
            2437,
            0x0078_BCEF,
        );
        let config = reply.server_query.unwrap().client_config.unwrap();
        assert_eq!(config.mac_addr, "02:00:00:00:00:01");
        assert!(config.wlan_info.is_empty());
        let wire = config.encode_to_vec();
        assert!(!wire
            .windows(b"192.0.2.10".len())
            .any(|part| part == b"192.0.2.10"));
    }

    #[test]
    fn p2p_reply_preserves_legacy_role_selection_without_inventing_pairs() {
        let query = LogiConnServerQueryFrame {
            can_be_server: true,
            can_be_client: Some(true),
            ..Default::default()
        };
        for peer in [None, Some(&query)] {
            let reply = p2p_client_upgrade_reply(peer, "192.0.2.10", "", 2437, 0x0078_BCEF);
            let query = reply.server_query.unwrap();
            assert_eq!(query.role_select_type, 0);
            assert!(query.p2p_role_pair.is_none());
        }
    }

    #[test]
    fn p2p_reply_does_not_offer_unsupported_roles_or_a_go_peer_cannot_host() {
        let mut query = phone_query();
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 2;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437, 0x0078_BCEF);
        assert!(reply
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs
            .is_empty());
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 1;
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].can_be_server = false;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437, 0x0078_BCEF);
        assert!(reply
            .server_query
            .unwrap()
            .p2p_role_pair
            .unwrap()
            .role_pairs
            .is_empty());
    }

    #[test]
    fn role_intersection_deduplicates_and_keeps_highest_peer_priority() {
        let query = LogiConnServerQueryFrame {
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                role_pairs: vec![
                    LogiConnP2pRolePairInfo {
                        role_pair_type: 1,
                        priority: 5,
                        can_be_server: true,
                        ..Default::default()
                    },
                    LogiConnP2pRolePairInfo {
                        role_pair_type: 1,
                        priority: 17,
                        can_be_server: true,
                        ..Default::default()
                    },
                    LogiConnP2pRolePairInfo {
                        role_pair_type: 4,
                        priority: 9,
                        can_be_server: true,
                        ..Default::default()
                    },
                    LogiConnP2pRolePairInfo {
                        role_pair_type: 2,
                        priority: 99,
                        can_be_server: true,
                        ..Default::default()
                    },
                    LogiConnP2pRolePairInfo {
                        role_pair_type: 4,
                        priority: 100,
                        can_be_server: false,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            client_role_pair_intersection(Some(&query), &[1, 4]),
            vec![(1, 17), (4, 9)]
        );
    }

    #[test]
    fn legacy_query_without_role_pairs_only_defaults_to_supported_gc_go() {
        assert_eq!(
            client_role_pair_intersection(None, &[4]),
            Vec::<(i32, u32)>::new()
        );
        assert_eq!(client_role_pair_intersection(None, &[1, 4]), vec![(1, 0)]);
    }

    #[test]
    fn local_go_requires_phone_client_role_when_role_pairs_are_explicit() {
        let soft_ap_only = LogiConnServerQueryFrame {
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                role_pairs: vec![LogiConnP2pRolePairInfo {
                    role_pair_type: 4,
                    can_be_client: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!P2pPolicy::local_go_role_pair_available(Some(&soft_ap_only)));
        assert!(P2pPolicy::local_go_role_pair_available(None));
    }

    #[test]
    fn server_available_role_defaults_to_gc_go_and_rejects_unknown_role() {
        let legacy = LogiConnServerAvailableFrame::default();
        assert_eq!(P2pPolicy::selected_server_role_pair_type(&legacy).unwrap(), 1);

        let soft_ap = LogiConnServerAvailableFrame {
            p2p_role_pair: Some(LogiConnAvailableP2pRolePairFrame {
                role_pair_info: Some(LogiConnP2pRolePairInfo {
                    role_pair_type: 4,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(P2pPolicy::selected_server_role_pair_type(&soft_ap).unwrap(), 4);

        let missing_info = LogiConnServerAvailableFrame {
            p2p_role_pair: Some(LogiConnAvailableP2pRolePairFrame::default()),
            ..Default::default()
        };
        assert!(P2pPolicy::selected_server_role_pair_type(&missing_info).is_err());

        let unknown = LogiConnServerAvailableFrame {
            p2p_role_pair: Some(LogiConnAvailableP2pRolePairFrame {
                role_pair_info: Some(LogiConnP2pRolePairInfo {
                    role_pair_type: 99,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(P2pPolicy::selected_server_role_pair_type(&unknown).is_err());
    }

    #[test]
    fn extract_server_offer_reads_role_and_falls_back_to_outer_kcp_config() {
        use super::super::ROLE_PAIR_STA_SOFT_AP;
        use crate::wire::netbus_frame::{ConnectMediumServerConfig, KcpConfig, WifiP2pConfig};

        let offer = LogiConnServerAvailableFrame {
            server_config: Some(ConnectMediumServerConfig {
                kcp_config: Some(KcpConfig {
                    ip_addr: "198.51.100.1".into(),
                    port: 52117,
                }),
                wifi_p2p_config: Some(WifiP2pConfig {
                    ssid: "DIRECT-fixture-softap".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            p2p_role_pair: Some(LogiConnAvailableP2pRolePairFrame {
                role_pair_info: Some(LogiConnP2pRolePairInfo {
                    role_pair_type: ROLE_PAIR_STA_SOFT_AP,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (cfg, role) = P2pPolicy::extract_server_offer(&offer).unwrap();
        assert_eq!(role, ROLE_PAIR_STA_SOFT_AP);
        assert_eq!(cfg.kcp_server.unwrap().ip_addr, "198.51.100.1");

        let missing_p2p = LogiConnServerAvailableFrame {
            server_config: Some(ConnectMediumServerConfig::default()),
            ..Default::default()
        };
        assert!(P2pPolicy::extract_server_offer(&missing_p2p).is_err());

        let unknown_role = LogiConnServerAvailableFrame {
            p2p_role_pair: Some(LogiConnAvailableP2pRolePairFrame {
                role_pair_info: Some(LogiConnP2pRolePairInfo {
                    role_pair_type: 99,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..offer
        };
        assert!(P2pPolicy::extract_server_offer(&unknown_role).is_err());
    }

    #[test]
    fn allow_client_join_for_service_with_role_rejects_soft_ap_under_concurrent_only() {
        use super::super::{P2pPreference, ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP};
        use crate::domain::peer::ShortDeviceId;
        use crate::driver_api::{
            wifi_p2p::{
                CapabilityState, P2pAction, P2pAssociation, P2pCapabilities, P2pJoinConfig,
                WifiConcurrencyCapabilities, WifiConnectionState, WifiDirectMode,
                WifiInterfaceInfo, WifiP2pDriver,
            },
            StopToken,
        };
        use crate::host_api::{
            HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor,
            LocalNetworkIdentity,
        };
        use crate::identity::profile::HardwareDescriptor;
        use std::sync::Arc;

        struct ConcurrentStaGcDriver;
        impl WifiP2pDriver for ConcurrentStaGcDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: false,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    sta_gc: CapabilityState::Verified,
                    ..Default::default()
                }
            }
            fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
                matches!(role_pair_type, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP)
            }
            fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
                action == P2pAction::JoinLegacySwitchSta
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Connected,
                    frequency_mhz: 5180,
                    ..Default::default()
                })
            }
            fn join_group(&self, _: &P2pJoinConfig, _: StopToken) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("测试仅验证策略裁决")
            }
        }

        struct ConcurrentOnlyHost;
        impl HostAdapter for ConcurrentOnlyHost {
            fn snapshot(&self) -> HostSnapshot {
                HostSnapshot {
                    revision: 1,
                    identity_revision: 1,
                    local_device: LocalDeviceDescriptor {
                        device_id: "fixture-device".into(),
                        device_name: "测试电脑".into(),
                        device_type: 4,
                        local_ble_short_id: ShortDeviceId::from_bytes([1, 2, 3, 4]),
                        model_name: "测试型号".into(),
                        capabilities: LocalCapabilities {
                            business_services: Vec::new(),
                            mdns_extensions: Vec::new(),
                        },
                    },
                    account: None,
                }
            }
            fn hardware_descriptor(&self) -> HardwareDescriptor {
                HardwareDescriptor::from([
                    "fixture".into(),
                    "fixture".into(),
                    "fixture".into(),
                    "fixture".into(),
                ])
            }
            fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> LocalNetworkIdentity {
                LocalNetworkIdentity::default()
            }
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
            fn allow_p2p_action_with_impact(
                &self,
                _service: &str,
                _peer_on_lan: bool,
                _action: P2pAction,
                switches_primary_wifi: bool,
            ) -> bool {
                !switches_primary_wifi
            }
        }

        let policy = P2pPolicy::new(Arc::new(ConcurrentStaGcDriver), P2pPreference::Auto)
            .with_host(Arc::new(ConcurrentOnlyHost));
        assert!(policy.allow_client_join_for_service_with_role(
            "com.miui.mishare.connectivity:miLyraShareTransfer",
            false,
            ROLE_PAIR_GC_GO,
        ));
        assert!(!policy.allow_client_join_for_service_with_role(
            "com.miui.mishare.connectivity:miLyraShareTransfer",
            false,
            ROLE_PAIR_STA_SOFT_AP,
        ));
    }

    #[test]
    fn outbound_query_frame_declares_server_only_when_only_go_is_permitted_and_resets_mcc_on_drop() {
        use super::super::{P2pPolicy, P2pPreference};
        use crate::domain::peer::ShortDeviceId;
        use crate::driver_api::{
            wifi_p2p::{
                CapabilityState, NetworkInterfaceId, P2pAction, P2pAssociation, P2pCapabilities,
                P2pHostConfig, P2pHostedGroup, P2pJoinConfig, P2pJoinGuard, PrimaryNetworkSnapshot,
                WifiBusType, WifiConcurrencyCapabilities, WifiConnectionState, WifiInterfaceInfo,
                WifiP2pDriver, WifiVendor,
            },
            StopToken,
        };
        use std::net::SocketAddr;
        use std::sync::Arc;

        struct DummyGuard;
        impl P2pJoinGuard for DummyGuard {}

        #[derive(Default)]
        struct GoOnlyWindowsLikeDriver {
            snapshots: std::sync::atomic::AtomicUsize,
        }
        impl WifiP2pDriver for GoOnlyWindowsLikeDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    vendor: WifiVendor::Intel,
                    bus_type: WifiBusType::Pcie,
                    driver_version: Some("23.50.0.1".into()),
                    os_version: Some("Windows 11".into()),
                    adapter_fingerprint: "fixture-win-go-only".into(),
                    sta_go: CapabilityState::Advertised,
                    sta_gc: CapabilityState::Unsupported,
                    same_channel: CapabilityState::Advertised,
                    multi_channel: CapabilityState::Advertised,
                    max_concurrent_channels: Some(2),
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Connected,
                    frequency_mhz: 5745,
                    ..Default::default()
                })
            }
            fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
                self.snapshots.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(PrimaryNetworkSnapshot {
                    connected: true,
                    interface: NetworkInterfaceId("wlan0".into()),
                    network_fingerprint: [0x11; 32],
                    local_addresses: vec!["192.0.2.10".parse().unwrap()],
                    default_route: None,
                    frequency_mhz: Some(5745),
                    connectivity: crate::driver_api::wifi_p2p::ConnectivityState::Online,
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn host_group(
                &self,
                _: &P2pHostConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pHostedGroup> {
                Ok(P2pHostedGroup {
                    ssid: "DIRECT-fixture".into(),
                    passphrase: "fixture-pass".into(),
                    local_addr: "192.0.2.1".parse().unwrap(),
                    interface: NetworkInterfaceId("p2p-go0".into()),
                    channel_or_freq: 2412,
                    mac_addr: "02:00:00:00:00:01".into(),
                    guard: Box::new(DummyGuard),
                })
            }
        }

        struct ConcurrentHost;
        impl crate::host_api::HostAdapter for ConcurrentHost {
            fn snapshot(&self) -> crate::host_api::HostSnapshot {
                unreachable!()
            }
            fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
                unreachable!()
            }
            fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
                Default::default()
            }
        }

        let driver = Arc::new(GoOnlyWindowsLikeDriver::default());
        let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto)
            .with_host(Arc::new(ConcurrentHost));
        let service = "com.miui.mishare.connectivity:miShareBasic";
        assert_eq!(policy.allowed_outbound_p2p_roles(service, false), (false, true));
        let query = policy
            .build_p2p_upgrade_query_frame_for_service(service, false)
            .expect("仅支持 GO 建组时应构造 server-only 查询帧")
            .server_query
            .unwrap();
        assert!(!query.can_be_client_enabled());
        assert!(query.can_be_server);
        let role = &query.p2p_role_pair.unwrap().role_pairs[0];
        assert!(!role.can_be_client);
        assert!(role.can_be_server);

        // MCC 建组触发限速后，释放 GO 守卫必须立即复位 MCC 限速，避免泄漏给后续局域网互传。
        let before = driver.snapshots.load(std::sync::atomic::Ordering::Relaxed);
        let hosted = policy
            .host_for_service(service, false, None, &StopToken::default())
            .unwrap();
        assert_eq!(driver.snapshots.load(std::sync::atomic::Ordering::Relaxed) - before, 2);
        assert_eq!(policy.last_channel_plan().unwrap().actual_go_frequency_mhz, Some(2412));
        assert!(policy.rate_coordinator().is_mcc_time_sliced());
        assert_eq!(policy.active_p2p_action(), Some(P2pAction::HostAutonomousGo));
        drop(hosted);
        assert!(!policy.rate_coordinator().is_mcc_time_sliced());
        assert_eq!(policy.active_p2p_action(), None);

        // 共享租约排除自身测试：仅持有 1 个自身租约时，has_other_shared_peer_lease(..., 1) 为 false。
        let peer_id = ShortDeviceId::from_bytes([9, 8, 7, 6]);
        let ep: SocketAddr = "192.0.2.55:52117".parse().unwrap();
        let g1 = policy.acquire_peer_link_lease(peer_id, ep);
        assert!(policy.has_shared_peer_lease(None, ep));
        assert!(!policy.has_other_shared_peer_lease(None, ep, 1));
        let g2 = policy.acquire_peer_link_lease(peer_id, ep);
        assert!(policy.has_other_shared_peer_lease(None, ep, 1));
        drop(g2);
        assert!(!policy.has_other_shared_peer_lease(None, ep, 1));
        drop(g1);
    }
}
