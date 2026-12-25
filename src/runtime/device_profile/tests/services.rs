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
        } else if mode == DeviceMode::MacBook {
            assert!(cast_profile.lan_fallback_wire_service.is_none());
            assert!(!cast_profile.allow_p2p_upgrade);
            assert!(!cast_profile.accept_p2p_upgrade_fallback);
        }
        for same_lan in [true, false] {
            assert_eq!(host.allow_p2p_upgrade(CAST, same_lan), !same_lan && mode == DeviceMode::XiaomiPc);
            for alias in ["cast", "car-cast", "com.xiaomi.mirror:car-cast", "fixture:cast"] {
                assert!(!host.allow_p2p_upgrade(alias, same_lan));
            }
        }
        runtime.set_mirror_relay_enabled(false).unwrap();
        assert!(!host.allow_p2p_upgrade(CAST, false));
        runtime.set_mirror_relay_enabled(true).unwrap();
    }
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
        assert!(!share.further_confirm && !share.allow_p2p_upgrade && !share.accept_p2p_upgrade_fallback);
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
