//! 组合验收枚举全部主副方向。每个账号均使用临时签发的独立测试档案。

use super::*;
use crate::host::device_profile::{Business, IdentityPlan, LanReceiverState};

const PC: DeviceMode = DeviceMode::XiaomiPc;
const MAC: DeviceMode = DeviceMode::MacBook;
const OTHER: DeviceMode = DeviceMode::OtherPc;
const MODES: [DeviceMode; 3] = [PC, MAC, OTHER];

fn fixture() -> Fixture {
    let f = Fixture::new();
    for mode in MODES { f.prepare(mode, ACCOUNT, mode.device_type()); }
    f
}

#[test]
fn all_six_pairs_isolate_services_stores_and_ports_and_restore_each_primary() {
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    for main in MODES {
        runtime.set_device_mode(main).unwrap();
        for auxiliary in MODES.into_iter().filter(|mode| *mode != main) {
            let mut plan = IdentityPlan::pair(main, auxiliary);
            for business in Business::ALL {
                if IdentityPlan::supports(auxiliary, business) { plan.assign(business, auxiliary); }
            }
            runtime.set_identity_plan(generation, main, Some(plan)).unwrap();
            let state = runtime.device_profile_state();
            assert_eq!(state.identity_plan, plan);
            assert!(state.secondary_ready && state.custom_identities);
            let engine = runtime.secondary_engine().unwrap();
            assert!(runtime.lan_receiver.engine().is_none());
            assert_eq!(engine.config().data_dir, identity_root(&fixture.root, auxiliary, ACCOUNT));
            assert_ne!(engine.config().data_dir, runtime.identity_data_dir());
            assert_ne!(engine.snapshot().wlan_endpoint, runtime.engine.snapshot().wlan_endpoint);
            assert!(!engine.p2p_policy().p2p_advertise_medium());
            assert!(engine.ble_sessions().is_none());
            let descriptor = runtime.assigned_descriptor(auxiliary).unwrap();
            let primary = runtime.sdk_host.snapshot().local_device;
            assert_eq!(descriptor.device_type, auxiliary.device_type());
            assert_ne!(descriptor.local_ble_short_id, primary.local_ble_short_id);
            assert_eq!(runtime.plugin_host.remote_file.local_device_id(), descriptor.local_ble_short_id.to_string());
            assert!(!primary.capabilities.business_services.iter().any(|s|
                s.service_name.eq_ignore_ascii_case("universalClipboard") || s.service_name == "miLyraShare"));
            assert!(descriptor.capabilities.business_services.iter().any(|s|
                s.service_name.eq_ignore_ascii_case("universalClipboard")));
            runtime.set_clipboard_sync_enabled(false).unwrap();
            assert!(!engine.registry().is_enabled("universalClipboard"));
            assert!(!runtime.assigned_descriptor(auxiliary).unwrap().capabilities.business_services.iter()
                .any(|s| s.service_name.eq_ignore_ascii_case("universalClipboard")));
            runtime.set_clipboard_sync_enabled(true).unwrap();
            for (business, service) in [
                (Business::Clipboard, "universalClipboard"),
                (Business::RemoteFile, "DistributedFile"),
                (Business::RemoteFile, "com.milink.service:DistributedFileServer"),
                (Business::Ring, "com.milink.service:shared_channel"),
                (Business::Hotspot, "com.xiaomi.hyperConnect:LyraAccountApService"),
            ] {
                let owner = plan.owner(main, business).unwrap();
                assert_eq!(runtime.engine.registry().is_enabled(service), owner == main, "{business:?}");
                assert_eq!(engine.registry().is_enabled(service), owner == auxiliary, "{business:?}");
                assert!(runtime.business_engine(business).unwrap().registry().is_enabled(service));
            }
            runtime.set_mirror_relay_enabled(true).unwrap();
            runtime.set_notification_relay_enabled(true).unwrap();
            let capabilities = |method| runtime.dispatch_daemon_value(method, serde_json::json!({})).result.unwrap();
            let services = capabilities("plugin.capabilities");
            let names = services["services"].as_array().unwrap();
            assert_eq!(names.iter().filter(|name| name.as_str().unwrap().ends_with(":universalClipboard")).count(), 1);
            assert!(names.iter().any(|name| name.as_str().unwrap().ends_with(":shared_channel")));
            assert!(capabilities("service.capabilities")["features"].as_array().unwrap()
                .iter().any(|name| name == "screen_mirror_cast"));
            for (business, service) in [(Business::Mirror, "cast"), (Business::Notification, "NotificationTrans")] {
                let owner = plan.owner(main, business).unwrap();
                assert_eq!(runtime.engine.registry().is_enabled(service), owner == main);
                assert_eq!(engine.registry().is_enabled(service), owner == auxiliary);
            }
            assert_eq!(runtime.plugin_host.notification_id(),
                if auxiliary == OTHER { primary.local_ble_short_id } else { descriptor.local_ble_short_id }.to_string());
            runtime.set_mirror_relay_enabled(false).unwrap();
            runtime.set_notification_relay_enabled(false).unwrap();
            for service in ["cast", "NotificationTrans"] {
                assert!(!runtime.engine.registry().is_enabled(service) && !engine.registry().is_enabled(service));
            }
            runtime.set_cross_device_flow_enabled(false).unwrap();
            assert!(engine.stop_token().is_none());
            assert!(!runtime.device_profile_state().secondary_ready);
            runtime.set_cross_device_flow_enabled(true).unwrap();
            assert!(runtime.device_profile_state().secondary_ready);
        }
    }
    for main in MODES {
        runtime.set_device_mode(main).unwrap();
        assert_eq!(runtime.identity_plan().secondary, MODES.into_iter().rev().find(|m| *m != main));
        assert!(runtime.device_profile_state().secondary_ready);
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn primary_network_policy_changes_only_primary_and_keeps_receiver_on_lan() {
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    let mut plan = IdentityPlan::pair(PC, OTHER);
    plan.assign(Business::Receive, OTHER);
    runtime.set_identity_plan(generation, PC, Some(plan)).unwrap();
    let receiver = runtime.business_engine(Business::Receive).unwrap();
    let advanced = NetworkAdvancedSettings {
        prefer_lan_when_concurrent: false,
        adaptive_rate_limit: false,
        prioritize_mirror: false,
    };
    runtime.set_network_advanced_settings(PC, advanced).unwrap();
    let original = AppConfig::load_readonly(&fixture.root).network_direct;
    for expected in [
        WifiDirectMode::AllowSwitch,
        WifiDirectMode::LanOnly,
        WifiDirectMode::ConcurrentOnly,
    ] {
        runtime.set_wifi_direct_mode(PC, expected).unwrap();
        let saved = AppConfig::load_readonly(&fixture.root).network_direct;
        assert_eq!(saved.wifi_direct_mode(PC), expected);
        assert_eq!(saved.network_advanced(PC), advanced);
        for other in [MAC, OTHER, DeviceMode::XiaomiPad] {
            assert_eq!(saved.explicit(other), original.explicit(other));
        }
        assert_eq!(runtime.load_assignment(PC, ACCOUNT).unwrap(), Some(plan));
        assert!(Arc::ptr_eq(&receiver, &runtime.business_engine(Business::Receive).unwrap()));
        assert_eq!(receiver.p2p_policy().effective_wifi_direct_mode(), WifiDirectMode::LanOnly);
        assert!(!receiver.p2p_policy().p2p_advertise_medium());
    }
    runtime.set_wifi_direct_mode(PC, WifiDirectMode::LanOnly).unwrap();
    runtime.set_device_mode(MAC).unwrap();
    assert!(runtime.set_wifi_direct_mode(PC, WifiDirectMode::ConcurrentOnly).is_err());
    assert_eq!(runtime.wifi_direct_mode(), original.wifi_direct_mode(MAC));
    runtime.set_device_mode(PC).unwrap();
    assert_eq!(runtime.wifi_direct_mode(), WifiDirectMode::LanOnly);
    assert_eq!(runtime.identity_plan(), plan);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn legacy_receiver_survives_custom_assignment_restart_and_account_change() {
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    runtime.set_lan_receiver(generation, true).unwrap();
    let old = runtime.lan_receiver.engine().unwrap();
    let mut plan = IdentityPlan::pair(PC, MAC);
    plan.assign(Business::Receive, MAC);
    runtime.set_identity_plan(generation, PC, Some(plan)).unwrap();
    assert!(old.stop_token().is_none());
    assert!(runtime.lan_receiver.engine().is_none());
    runtime.shutdown_daemon_runtime();
    drop(runtime);

    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    assert_eq!(runtime.identity_plan(), plan);
    let custom = runtime.secondary_engine().unwrap();
    let old_id = runtime.assigned_descriptor(MAC).unwrap().local_ble_short_id;
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Waiting);
    assert!(runtime.set_lan_receiver(generation, false).is_err());
    runtime.set_identity_plan(generation, PC, Some(IdentityPlan::default())).unwrap();
    assert!(runtime.secondary_engine().is_none() && runtime.lan_receiver.engine().is_none());
    assert!(runtime.is_local_identity(&old_id.to_string()));
    assert!(runtime.device_profile_state().custom_identities);
    assert_eq!(runtime.load_assignment(PC, ACCOUNT).unwrap(), Some(IdentityPlan::default()));
    runtime.set_identity_plan(generation, PC, None).unwrap();
    assert!(custom.stop_token().is_none());
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Listening);
    runtime.set_identity_plan(generation, PC, Some(plan)).unwrap();
    let previous = runtime.secondary_engine().unwrap();
    runtime.install_credential(token("example-different-account"), false).unwrap();
    assert!(previous.stop_token().is_none());
    assert!(runtime.sdk_host.assignment().is_none());
    assert!(runtime.secondary_engine().is_none());
    assert!(runtime.set_identity_plan(generation, PC, None).is_err());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn failed_persistence_restores_legacy_listener_and_primary_services() {
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    runtime.set_lan_receiver(generation, true).unwrap();
    let first = runtime.lan_receiver.engine().unwrap();
    // 用普通文件占据目录位置，在各平台稳定模拟原子写入失败。
    std::fs::write(fixture.root.join("identities").join("plans"), b"blocked").unwrap();
    let mut plan = IdentityPlan::pair(PC, OTHER);
    plan.assign(Business::Receive, OTHER);
    plan.assign(Business::Clipboard, OTHER);
    assert!(runtime.set_identity_plan(generation, PC, Some(plan)).is_err());
    assert!(first.stop_token().is_none());
    assert!(!runtime.device_profile_state().custom_identities);
    assert!(runtime.engine.registry().is_enabled("universalClipboard"));
    assert!(runtime.owns_business(Business::Receive));
    assert!(runtime.secondary_engine().is_none());
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Listening);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn handoff_replies_follow_the_mirror_owner_and_switch_back_to_primary() {
    use crate::services::{handoff::proto, messenger};
    use interconnect_core::sdk::{
        AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind, PeerIdentity,
        protocol::session_registry::PluginRoutes,
    };
    use prost::Message;

    let fixture = fixture();
    let runtime = fixture.open();
    runtime.set_mirror_relay_enabled(true).unwrap();
    runtime.start_unified_service().unwrap();
    let primary = runtime.local_application_id();
    let mut plan = IdentityPlan::pair(PC, MAC);
    let generation = runtime.account_session_generation();
    for owner in [MAC, PC] {
        plan.assign(Business::Mirror, owner);
        runtime.set_identity_plan(generation, PC, Some(plan)).unwrap();
        let auxiliary = runtime.assigned_descriptor(MAC).unwrap().device_id;
        assert_ne!(primary, auxiliary);
        let expected = if owner == MAC { &auxiliary } else { &primary };
        let engine = runtime.business_engine(Business::Mirror).unwrap();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "example-peer", None).unwrap();
        let service = "com.milink.service:miHandoff";
        let routes = PluginRoutes::default();
        let sender = routes.register(&peer.short_id.to_string(), service);
        let channel = engine.registry().attach_authenticated_rpc(ChannelContext {
            peer,
            service_name: service.into(),
            channel_id: 1,
            medium: MediumKind::Wlan,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: sender.sender(),
        }).unwrap();
        let request = proto::MessagePacket {
            path: proto::path::LINK_INFO.into(),
            message_data: proto::LinkInfoRequest { session_id: 2 }.encode_to_vec(),
        };
        let replies = channel.on_message(&request.encode_to_vec()).unwrap();
        assert_eq!(replies.len(), 1);
        let reply = messenger::Packet::decode(replies[0].as_slice()).unwrap();
        assert_eq!(&reply.from_device, expected);
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn logout_after_switching_back_clears_only_the_current_accounts_other_pc_endpoints() {
    use crate::continuity::discovery::endpoint_cache;
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.set_device_mode(OTHER).unwrap();
    let root = runtime.identity_data_dir();
    let other_uid = "example-unrelated-account";
    let unrelated = identity_root(&fixture.root, OTHER, other_uid);
    endpoint_cache::set_account_cache_owner(&unrelated, other_uid).unwrap();
    for (dir, uid) in [(&root, ACCOUNT), (&unrelated, other_uid)] {
        assert!(endpoint_cache::upsert_endpoint_entry(dir, Some(uid), "F1F2F3F4", |entry| {
            entry.insert("device_type".into(), serde_json::json!(1));
        }).unwrap());
    }
    runtime.set_device_mode(PC).unwrap();
    assert!(endpoint_cache::load_account_endpoints(&root, Some(ACCOUNT)).is_some());
    assert_eq!(runtime.logout(), 0);
    assert_eq!(endpoint_cache::account_cache_owner(&root), None);
    assert!(endpoint_cache::load_account_endpoints(&root, Some(ACCOUNT)).is_none());
    assert!(endpoint_cache::load_account_endpoints(&unrelated, Some(other_uid)).is_some());
    assert!(runtime.existing_profile(OTHER, ACCOUNT).is_ok());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn logout_clears_previous_notification_owners_but_keeps_other_accounts() {
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let mut plan = IdentityPlan::pair(PC, MAC);
    plan.assign(Business::Notification, MAC);
    plan.assign(Business::RemoteFile, MAC);
    runtime.set_identity_plan(runtime.account_session_generation(), PC, Some(plan)).unwrap();
    let primary = runtime.sdk_host.snapshot().local_device.local_ble_short_id.to_string();
    assert_ne!(runtime.plugin_host.notification_id(), primary);
    let cache = |mode, uid| {
        let dir = identity_root(&fixture.root, mode, uid).join("xiaomi");
        std::fs::create_dir_all(&dir).unwrap();
        ["notify_trans_keys.json", "mipush_state.json"].map(|name| {
            let path = dir.join(name);
            std::fs::write(&path, b"{}").unwrap();
            path
        })
    };
    let stored = [cache(PC, ACCOUNT), cache(MAC, ACCOUNT)];
    let unrelated = cache(MAC, "unrelated-account");
    runtime.set_device_mode(DeviceMode::XiaomiPad).unwrap();
    assert_eq!(runtime.plugin_host.notification_id(), primary);
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), primary);
    assert!(stored.iter().flatten().all(|p| p.exists()));
    assert_eq!(runtime.logout(), 0);
    assert!(stored.iter().flatten().all(|p| !p.exists()));
    assert!(unrelated.iter().all(|p| p.exists()));
    runtime.shutdown_daemon_runtime();
}

#[test]
fn corrupt_plan_for_another_account_does_not_revoke_the_current_session() {
    use sha2::{Digest, Sha256};
    let fixture = fixture();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    let next = "example-damaged-plan";
    let dir = fixture.root.join("identities").join("plans")
        .join(hex::encode(Sha256::digest(next.as_bytes())));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("4.json"), b"{").unwrap();
    let stop = runtime.engine.stop_token().unwrap();
    assert!(runtime.install_credential(token(next), false).is_err());
    assert_eq!(runtime.current_credential().unwrap().user_id, ACCOUNT);
    assert_eq!(runtime.account_session_generation(), generation);
    assert!(!stop.is_stopped());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn invalid_plans_and_missing_credentials_leave_the_live_generation_intact() {
    let fixture = Fixture::new();
    fixture.prepare(PC, ACCOUNT, 4);
    fixture.prepare(OTHER, ACCOUNT, 21);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    let mut unsupported = IdentityPlan::pair(PC, OTHER);
    unsupported.assign(Business::Notification, OTHER);
    let mut absent = IdentityPlan::pair(PC, OTHER);
    absent.assign(Business::Clipboard, MAC);
    let stop = runtime.engine.stop_token().unwrap();
    for plan in [unsupported, absent, IdentityPlan::pair(PC, PC),
        IdentityPlan::pair(PC, DeviceMode::XiaomiPad), IdentityPlan::pair(PC, MAC)] {
        assert!(runtime.set_identity_plan(generation, PC, Some(plan)).is_err());
        assert!(!stop.is_stopped());
        assert!(runtime.sdk_host.assignment().is_none());
    }
    assert!(runtime.set_identity_plan(generation + 1, PC, Some(IdentityPlan::default())).is_err());
    assert!(runtime.set_identity_plan(generation, OTHER, None).is_err());
    assert!(!stop.is_stopped());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn remote_upload_rejects_the_original_batch_after_reassigning_back_to_the_same_identity() {
    let fixture = fixture();
    let runtime = fixture.open();
    let generation = runtime.account_session_generation();
    let original = runtime.device_profile_state().identity_revision;
    let local = fixture.root.join("sample.txt");
    let mount = fixture.root.join("example-mount");
    let peer = "example-phone";
    std::fs::write(&local, b"example").unwrap();
    let upload = |revision| runtime.remote_file_upload(peer, &local, "/sdcard", revision);

    let mut plan = IdentityPlan::pair(PC, OTHER);
    plan.assign(Business::RemoteFile, OTHER);
    runtime.set_identity_plan(generation, PC, Some(plan)).unwrap();
    assert_eq!(upload(original).unwrap_err().code, "cancelled");
    runtime.set_identity_plan(generation, PC, None).unwrap();
    assert_eq!(runtime.account_session_generation(), generation);
    runtime.plugin_host.remote_file.bind_test_mount(peer, &mount);
    assert_eq!(upload(original).unwrap_err().code, "cancelled");
    assert!(!mount.exists());

    let current = runtime.device_profile_state().identity_revision;
    assert_eq!(upload(current).unwrap(), "/sdcard/sample.txt");
    assert_eq!(std::fs::read(mount.join("sample.txt")).unwrap(), b"example");
    runtime.shutdown_daemon_runtime();
}
