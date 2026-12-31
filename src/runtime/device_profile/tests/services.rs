//! 核对业务声明、通知关联和热点操作在身份切换与重连时的边界。

use super::*;
use crate::services::hotspot::{HotspotMessage, HotspotPhase, OpenHotspotSuccessPayload};

#[test]
fn incoming_cast_upgrades_only_off_lan_for_enabled_pc_across_identity_changes() {
    use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME as CAST;

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_mirror_relay_enabled(true).unwrap();
    let registry = &runtime.plugin_host.registry;
    let profile = registry.wlan_profile(CAST).unwrap();
    assert!(profile.allow_p2p_upgrade && profile.accept_p2p_upgrade_fallback);
    assert_eq!(profile.lan_fallback_wire_service.as_deref(), Some(CAST));
    assert!(profile.lan_fallback_probe_wire_service.is_none());
    for service in ["miplayService", "RecentApps"] {
        assert!(!registry.wlan_profile(service).unwrap().allow_p2p_upgrade);
    }
    for mode in [
        DeviceMode::XiaomiPc,
        DeviceMode::MacBook,
        DeviceMode::XiaomiPc,
        DeviceMode::XiaomiPad,
    ] {
        runtime.set_device_mode(mode).unwrap();
        let host = &runtime.sdk_host;
        let cast_profile = registry.wlan_profile(CAST).unwrap();
        if mode == DeviceMode::XiaomiPc {
            assert_eq!(cast_profile.lan_fallback_wire_service.as_deref(), Some(CAST));
            assert!(cast_profile.accept_p2p_upgrade_fallback);
            assert!(cast_profile.allow_p2p_upgrade);
        } else if mode == DeviceMode::MacBook {
            assert!(cast_profile.lan_fallback_wire_service.is_none());
            assert!(!cast_profile.allow_p2p_upgrade);
            assert!(!cast_profile.accept_p2p_upgrade_fallback);
        }
        // 默认 ConcurrentOnly + prefer_lan_when_concurrent = true：同网恒拒绝 P2P 升级以便 52020 反向接管。
        assert!(!host.allow_p2p_upgrade(CAST, true));
        for same_lan in [true, false] {
            for alias in ["cast", "car-cast", "com.xiaomi.mirror:car-cast", "fixture:cast"] {
                assert!(!host.allow_p2p_upgrade(alias, same_lan));
            }
        }
        runtime.set_mirror_relay_enabled(false).unwrap();
        assert!(!host.allow_p2p_upgrade(CAST, false));
        runtime.set_mirror_relay_enabled(true).unwrap();
    }
    // 验证小米电脑身份下投屏与文件互传共用同一套单源网络设置；
    // WlanChannelProfile.allow_p2p_upgrade 固定表达协议契约能力（true），运行时准入收口于 HostAdapter。
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    let prefer_lan_only = TransferPreferences {
        prefer_lan: true,
        prevent_wifi_switch: false,
        allow_cross_network: true,
    };
    runtime
        .set_transfer_preferences(DeviceMode::XiaomiPc, prefer_lan_only)
        .unwrap();
    let cast_profile = registry.wlan_profile(CAST).unwrap();
    assert!(cast_profile.allow_p2p_upgrade && cast_profile.accept_p2p_upgrade_fallback);
    assert_eq!(cast_profile.lan_fallback_wire_service.as_deref(), Some(CAST));
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, true));
    assert!(runtime.sdk_host.allow_p2p_upgrade(CAST, false));

    let no_switch = TransferPreferences {
        prefer_lan: true,
        prevent_wifi_switch: true,
        allow_cross_network: false,
    };
    runtime
        .set_transfer_preferences(DeviceMode::XiaomiPc, no_switch)
        .unwrap();
    let cast_profile = registry.wlan_profile(CAST).unwrap();
    assert!(cast_profile.allow_p2p_upgrade);
    assert!(cast_profile.accept_p2p_upgrade_fallback);
    assert_eq!(cast_profile.lan_fallback_wire_service.as_deref(), Some(CAST));
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, true));
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, false));
    assert!(!runtime.sdk_host.authorize_p2p_join(CAST, &|| true));

    let allow_same_lan_p2p = TransferPreferences {
        prefer_lan: false,
        prevent_wifi_switch: false,
        allow_cross_network: true,
    };
    runtime
        .set_transfer_preferences(DeviceMode::XiaomiPc, allow_same_lan_p2p)
        .unwrap();
    let cast_profile = registry.wlan_profile(CAST).unwrap();
    assert!(cast_profile.allow_p2p_upgrade && cast_profile.accept_p2p_upgrade_fallback);
    assert!(cast_profile.lan_fallback_wire_service.is_none());
    assert!(runtime.sdk_host.allow_p2p_upgrade(CAST, true));
    assert!(runtime.sdk_host.allow_p2p_upgrade(CAST, false));

    // MacBook 身份即使放开切网开关，投屏仍保持纯局域网，不登记 P2P 升级或 52020 回落。
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime
        .set_transfer_preferences(DeviceMode::MacBook, allow_same_lan_p2p)
        .unwrap();
    let cast_profile = registry.wlan_profile(CAST).unwrap();
    assert!(!cast_profile.allow_p2p_upgrade && !cast_profile.accept_p2p_upgrade_fallback);
    assert!(cast_profile.lan_fallback_wire_service.is_none());
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, true));
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, false));

    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    runtime.set_cross_device_flow_enabled(false).unwrap();
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, false));
    runtime.shutdown_daemon_runtime();
}

#[test]
fn active_macbook_keeps_service_switches_and_protocol_roles_independent() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    let revision = runtime.sdk_host.snapshot().identity_revision;
    for enabled in [false, true, false] {
        runtime.set_clipboard_sync_enabled(enabled).unwrap();
        runtime.set_notification_relay_enabled(enabled).unwrap();
        runtime.set_mirror_relay_enabled(enabled).unwrap();
        let snapshot = runtime.sdk_host.snapshot();
        assert_eq!(snapshot.identity_revision, revision);
        let services = snapshot.local_device.capabilities.business_services;
        for name in ["universalClipboard", "cast", "miplayService", "notifi_trans", "NotificationTrans"] {
            assert_eq!(services.iter().any(|service| service.service_name == name), enabled, "{name}");
        }
        for name in ["miLyraShareTransfer", "LyraAccountApService"] {
            assert!(services.iter().any(|service| service.service_name == name));
        }
        let registry = &runtime.plugin_host.registry;
        assert_eq!(registry.is_enabled("universalClipboard"), enabled);
        let wire = DeviceMode::MacBook.mishare();
        assert_eq!(wire.target, "com.miui.mishare.connectivity:miLyraShareTransfer");
        let share = registry.wlan_profile(wire.target).unwrap();
        assert_eq!(share.app_id.as_deref(), Some("com.xiaomi.hyperConnect"));
        assert_eq!((share.platform_type, share.default_wire_trust, share.wire_timeout_ms), (5, 48, 15_000));
        assert_eq!(share.outbound_open_timeout, std::time::Duration::from_secs(15));
        assert!(!share.further_confirm && share.allow_p2p_upgrade && !share.accept_p2p_upgrade_fallback);
        assert!(share.lan_fallback_probe_wire_service.is_none() && share.lan_fallback_wire_service.is_none());
        assert_eq!(registry.wlan_profile("miShareBasic"), Some(share));
        assert_eq!(registry.wlan_profile("DistributedFile").unwrap().platform_type, 2);
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn notification_routes_and_persisted_material_follow_the_selected_identity() {
    use crate::services::notify_trans::{ClientPhase, NotifyTransService};
    use std::time::Instant;
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_notification_relay_enabled(true).unwrap();
    let notify = &runtime.plugin_host.notify_trans;
    let peer = "fixture-peer";
    notify.install_peer_encryption_key(peer, [1; 32], 1);
    let old = notify.attach_client_route(peer);
    assert_eq!(notify.client_statuses()[0].phase, ClientPhase::Subscribing);
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert!(notify.client_statuses().is_empty());
    assert!(notify.candidate_keys(peer, None).is_empty());
    let first = notify.attach_client_route(peer);
    drop(old);
    assert_eq!(notify.client_statuses()[0].phase, ClientPhase::ExchangingKey);
    assert_eq!(notify.poll_client(peer, Instant::now()).len(), 1);
    notify.install_peer_encryption_key(peer, [2; 32], 2);
    drop(first);
    let restored = notify.attach_client_route(peer);
    // 重连仅能用本身份的材料重新发起订阅，收到确认前不能显示已就绪。
    let packets = notify.poll_client(peer, Instant::now());
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[1], NotifyTransService::build_client_subscribe_packet());
    assert_eq!(notify.client_statuses()[0].phase, ClientPhase::Subscribing);
    runtime.set_notification_relay_enabled(false).unwrap();
    assert_eq!(notify.poll_client(peer, Instant::now()), [NotifyTransService::build_client_unsubscribe_packet()]);
    assert!(notify.poll_client(peer, Instant::now()).is_empty());
    drop(restored);
    runtime.set_notification_relay_enabled(true).unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(notify.candidate_keys(peer, None), [[1; 32]]);
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert_eq!(notify.candidate_keys(peer, None), [[2; 32]]);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn macbook_hotspot_waits_for_manual_join_and_keeps_the_connection_details() {
    use crate::services::hotspot::remote_state::HotspotAction;
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let peer = "fixture-peer";
    for mode in [DeviceMode::XiaomiPc, DeviceMode::MacBook, DeviceMode::XiaomiPad] {
        runtime.set_device_mode(mode).unwrap();
        let hotspot = &runtime.plugin_host.hotspot;
        hotspot.begin_open(peer, peer, 0, 1);
        let response = HotspotMessage::OpenSuccess(OpenHotspotSuccessPayload {
            auto_type: 0, battery: 70, encrypt_type: 1, frequency_band: 1,
            ssid: "sample-hotspot".into(), password: String::new(),
        }).encode();
        hotspot.handle_payload(peer, &response).unwrap();
        let (actions, _) = runtime.automatic_hotspot_actions();
        if mode == DeviceMode::MacBook {
            assert!(actions.is_empty());
        } else {
            assert!(matches!(actions.as_slice(), [HotspotAction::AutoConnectWifi { .. }]));
        }
        assert_eq!(hotspot.current_active_wifi_target(peer).unwrap().2, "sample-hotspot");
        assert!(runtime.automatic_hotspot_actions().0.is_empty());
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn late_close_does_not_reset_a_reopened_hotspot_or_permit_stale_wifi_restore() {
    use crate::services::hotspot::HotspotWifiState;
    let hotspot = crate::services::hotspot::HotspotService::new();
    let peer = "fixture-peer";
    let response = HotspotMessage::OpenSuccess(OpenHotspotSuccessPayload {
        auto_type: 0,
        battery: 70,
        encrypt_type: 1,
        frequency_band: 1,
        ssid: "sample-hotspot".into(),
        password: String::new(),
    }).encode();
    hotspot.begin_open(peer, peer, 0, 1);
    hotspot.handle_payload(peer, &response).unwrap();
    let (_, token, ssid, ..) = hotspot.current_active_wifi_target(peer).unwrap();
    assert_eq!(hotspot.wifi_session(peer), None);
    assert!(hotspot.mark_wifi_connecting(peer, token));
    assert_eq!(hotspot.wifi_session(peer), Some((token, HotspotWifiState::Connecting)));
    hotspot.mark_wifi_connected(peer, token, &ssid);
    assert_eq!(hotspot.wifi_session(peer), Some((token, HotspotWifiState::Connected)));
    assert_eq!(hotspot.wifi_session("fixture-other"), None);
    let (close, _, _) = hotspot.begin_close(peer, peer);
    assert_eq!(hotspot.wifi_session(peer), None);
    assert!(!hotspot.closed_for_return(&close));
    hotspot.mark_close_finished(&close);
    assert!(hotspot.closed_for_return(&close));
    hotspot.begin_open(peer, peer, 0, 1);
    hotspot.mark_close_finished(&close);
    assert!(!hotspot.closed_for_return(&close));
    assert_eq!(hotspot.device_state(peer).unwrap().phase, HotspotPhase::Opening);
    hotspot.handle_payload(peer, &response).unwrap();
    let (_, next, ..) = hotspot.current_active_wifi_target(peer).unwrap();
    assert_ne!(next, token);
    hotspot.mark_wifi_connected(peer, token, &ssid);
    assert_eq!(hotspot.wifi_session(peer), None);
    assert!(hotspot.mark_wifi_connecting(peer, next));
    hotspot.mark_wifi_failed(peer, next, "测试取消".into());
    assert_eq!(hotspot.wifi_session(peer), None);
}

#[test]
fn advertised_business_services_match_registry_profiles_and_no_p2p_invariants() {
    use crate::continuity::netbus::service::supported_logical_service;
    use crate::runtime::service_registration::linux_pc_business_services_for;
    use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME as CAST;

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let pc_identity_path = BootstrapPaths::for_data_dir(&fixture.root).identity;
    let pc_identity_bytes = std::fs::read(&pc_identity_path).unwrap();

    let runtime = fixture.open();
    runtime.set_cross_device_flow_enabled(true).unwrap();
    runtime.set_notification_relay_enabled(true).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    runtime.set_clipboard_sync_enabled(true).unwrap();

    let registry = &runtime.plugin_host.registry;
    let advertised = linux_pc_business_services_for(true, true, true);
    for entry in &advertised {
        let full = format!("{}:{}", entry.package_name, entry.service_name);
        assert!(
            registry.contains(&entry.service_name),
            "对外宣告服务未在 ServiceRegistry 注册: {full}"
        );
        assert!(
            supported_logical_service(&entry.service_name).is_some(),
            "对外宣告服务缺席 supported_logical_service: {full}"
        );
        let profile = registry
            .wlan_profile(&entry.service_name)
            .unwrap_or_else(|| panic!("对外宣告服务缺少 WlanChannelProfile: {full}"));
        assert!(
            profile.compatible_socket_response,
            "对外宣告服务应启用 compatible_socket_response: {full}"
        );
        assert!(
            profile.allowed_wire_trust_levels.contains(&0x10)
                && profile.allowed_wire_trust_levels.contains(&0x30),
            "对外宣告服务应同时放行 0x10 与 0x30 信任等级: {full}"
        );
    }

    // 全部官方辅助线路严格允许 [0x10, 0x28, 0x30] 且禁止 P2P 入组。
    for service in crate::services::OFFICIAL_AUXILIARY_SERVICES {
        assert!(registry.contains(service), "缺少辅助线路注册: {service}");
        assert!(registry.is_enabled(service), "辅助线路在全开状态下应启用: {service}");
        let profile = registry.wlan_profile(service).unwrap();
        assert_eq!(
            profile.allowed_wire_trust_levels,
            vec![0x10, 0x28, 0x30],
            "辅助线路信任等级不完整: {service}"
        );
        assert!(profile.compatible_socket_response, "{service}");
        assert!(!profile.allow_p2p_upgrade, "辅助线路不得允许 P2P 入组: {service}");
        assert!(
            profile.lan_fallback_wire_service.is_none(),
            "辅助线路不得配置 P2P 同网回落: {service}"
        );
        for same_lan in [true, false] {
            assert!(
                !runtime.sdk_host.allow_p2p_upgrade(service, same_lan),
                "HostAdapter 必须拒绝辅助线路 P2P 升级: {service}"
            );
        }
        assert!(
            !runtime.sdk_host.authorize_p2p_join(service, &|| true),
            "HostAdapter 必须拒绝辅助线路 P2P 入组: {service}"
        );
    }

    // 全量已注册服务（含未对外宣告能力的 miHandoff / aiAction 及按身份启停的兼容端点）
    // 均须显式配置 WlanChannelProfile，禁止漏配而回落到仅放行 0x10 的默认配置。
    let all_registered = registry.registered_specifications();
    assert!(
        all_registered
            .iter()
            .any(|spec| spec.canonical_name == "com.milink.service:miHandoff")
            && all_registered
                .iter()
                .any(|spec| spec.canonical_name == "com.milink.service:aiAction"),
        "注册表应包含 miHandoff 与 aiAction 兼容端点"
    );
    let default_profile = interconnect_core::sdk::WlanChannelProfile::default();
    for spec in &all_registered {
        let profile = registry
            .wlan_profile(&spec.canonical_name)
            .unwrap_or_else(|| panic!("已注册服务缺少 WlanChannelProfile: {}", spec.canonical_name));
        assert_ne!(
            profile, default_profile,
            "已注册服务漏配 set_wlan_profile，仍停留在默认值: {}",
            spec.canonical_name
        );
        if registry.channel_kind(&spec.canonical_name)
            == Some(interconnect_core::sdk::ServiceChannelKind::Rpc)
        {
            assert!(
                profile.compatible_socket_response,
                "RPC 服务应启用 compatible_socket_response: {}",
                spec.canonical_name
            );
            assert!(
                profile.allowed_wire_trust_levels.contains(&0x10)
                    && profile.allowed_wire_trust_levels.contains(&0x30),
                "RPC 服务应同时放行 0x10 与 0x30 信任等级: {}",
                spec.canonical_name
            );
        }
    }
    for compat_service in ["com.milink.service:miHandoff", "com.milink.service:aiAction"] {
        let profile = registry.wlan_profile(compat_service).unwrap();
        assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
        assert!(profile.compatible_socket_response);
        assert!(profile.allow_unwrapped_rpc);
        assert!(profile.accept_p2p_upgrade_fallback);
        assert!(!profile.allow_p2p_upgrade);
    }

    // 身份在 XiaomiPc (4) <-> MacBook (14) <-> XiaomiPad (2) <-> XiaomiPc (4) 之间切换后，
    // 类型 4 证书文件、mitrustservice 跨端解锁服务（MacBook/平板/小米电脑均启用且仍忽略 MRM）与 cast 同网 52020 回落不变量保持不变。
    assert!(registry.is_enabled(crate::services::trust_service::SERVICE));
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert!(registry.is_enabled(crate::services::trust_service::SERVICE));
    assert!(registry.is_enabled(crate::services::upgrade_continuity::SERVICE));
    runtime.set_device_mode(DeviceMode::XiaomiPad).unwrap();
    assert!(registry.is_enabled(crate::services::trust_service::SERVICE));
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(registry.is_enabled(crate::services::trust_service::SERVICE));
    assert_eq!(std::fs::read(&pc_identity_path).unwrap(), pc_identity_bytes);
    let (_, identity) = BootstrapPaths::for_data_dir(&fixture.root)
        .load_bound_identity(ACCOUNT, 4)
        .unwrap();
    assert_eq!(identity.device_type, 4);
    let cast_profile = registry.wlan_profile(CAST).unwrap();
    assert_eq!(cast_profile.lan_fallback_wire_service.as_deref(), Some(CAST));
    assert!(!runtime.sdk_host.allow_p2p_upgrade(CAST, true));
    runtime.shutdown_daemon_runtime();
}

#[test]
fn mirror_cast_local_device_mode_and_unlock_compatibility_track_pc_pad_switches() {
    use crate::services::mirror::protocol::{
        MirrorCastMessage, ProtoAuthMethod, ProtoAuthStatus, ProtoStatusEvent, ProtoTrust,
        UnlockWaitOutcome, UNLOCK_CODE_UNSUPPORTED,
    };

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    let mirror = &runtime.plugin_host.mirror_cast;

    let make_compat_4_status = |session_id| {
        MirrorCastMessage::Trust(ProtoTrust {
            message_type: 1,
            session_id,
            status_action: None,
            status_event: Some(ProtoStatusEvent {
                code: 0,
                local_keyguard_status: 0,
                remote_keyguard_status: 0,
                auth: Some(ProtoAuthStatus {
                    features: vec![1],
                    support_version: 2,
                    compatibility: 4,
                    enable_status: 1,
                    bind_status: 0,
                    local_risk: 0,
                    remote_risk: 0,
                    methods: vec![ProtoAuthMethod {
                        method: 4,
                        strength: 2,
                    }],
                    support_unbind: 0,
                    remote_finger_locked: false,
                }),
                password: None,
            }),
            bind_action: None,
            bind_event: None,
            auth_action: None,
            auth_event: None,
            verify_action: None,
            verify_event: None,
        })
    };

    // 初始为 XiaomiPc：同步为电脑模式并放行纯 compatibility == 4。
    assert_eq!(mirror.local_device_mode(), DeviceMode::XiaomiPc);
    assert!(mirror.allows_remote_untested_unlock_compatibility());

    // 通过 set_device_mode 切换至 XiaomiPad：同步为平板模式，compatibility == 4 被拒绝。
    runtime.set_device_mode(DeviceMode::XiaomiPad).unwrap();
    assert_eq!(mirror.local_device_mode(), DeviceMode::XiaomiPad);
    assert!(!mirror.allows_remote_untested_unlock_compatibility());
    assert!(mirror.begin_unlock_request_with_status_sent("PEER_FIXTURE_PAD", 100, true));
    mirror
        .handle_message("PEER_FIXTURE_PAD", make_compat_4_status(101))
        .unwrap();
    assert!(mirror.drain_outbound_for("PEER_FIXTURE_PAD").is_empty());
    assert_eq!(
        mirror.wait_unlock_request("PEER_FIXTURE_PAD", std::time::Duration::ZERO, || false),
        UnlockWaitOutcome::Completed(UNLOCK_CODE_UNSUPPORTED)
    );
    mirror.clear_unlock_request("PEER_FIXTURE_PAD");

    // 切回 XiaomiPc：同步为电脑模式，compatibility == 4 正常下发 AuthAction。
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(mirror.local_device_mode(), DeviceMode::XiaomiPc);
    assert!(mirror.allows_remote_untested_unlock_compatibility());
    assert!(mirror.begin_unlock_request_with_status_sent("PEER_FIXTURE_PC", 200, true));
    mirror
        .handle_message("PEER_FIXTURE_PC", make_compat_4_status(201))
        .unwrap();
    let pc_out = mirror.drain_outbound_for("PEER_FIXTURE_PC");
    assert_eq!(pc_out.len(), 1);
    assert!(matches!(
        MirrorCastMessage::decode(&pc_out[0]).unwrap(),
        MirrorCastMessage::Trust(ProtoTrust {
            message_type: 4,
            auth_action: Some(_),
            ..
        })
    ));
    mirror.clear_unlock_request("PEER_FIXTURE_PC");

    // 通过 set_spoof_as_pad 往返切换同样同步投屏通道身份与兼容性策略。
    runtime.set_spoof_as_pad(true).unwrap();
    assert_eq!(mirror.local_device_mode(), DeviceMode::XiaomiPad);
    assert!(!mirror.allows_remote_untested_unlock_compatibility());
    runtime.set_spoof_as_pad(false).unwrap();
    assert_eq!(mirror.local_device_mode(), DeviceMode::XiaomiPc);
    assert!(mirror.allows_remote_untested_unlock_compatibility());

    runtime.shutdown_daemon_runtime();
}
