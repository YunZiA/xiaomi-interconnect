//! 主副身份在同一台模拟手机上建立独立认证会话，验证互传按方向分配，且不交叉回退。

use super::*;
use crate::host::device_profile::{Business, IdentityPlan};

#[test]
fn secondary_macbook_sends_over_its_own_wlan_and_primary_pc_keeps_receiving() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::MacBook);
    plan.assign(Business::Send, DeviceMode::MacBook);
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::XiaomiPc, Some(plan),
    ).unwrap();
    runtime.start_unified_service().unwrap();
    let secondary = runtime.business_engine(Business::Send).unwrap();
    assert!(!Arc::ptr_eq(&secondary, &runtime.engine));
    assert!(runtime.owns_business(Business::Receive));
    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&secondary, &phone, phone_id);
    let target = phone_id.to_string();
    let revision = runtime.sdk_host.snapshot().identity_revision;
    assert!(!runtime.sdk_host.allow_explicit_direct_send(DeviceMode::XiaomiPc.mishare().target, revision));
    let denied = runtime.prepare_mishare_direct(&target, DeviceMode::XiaomiPc, revision);
    assert!(denied.err().unwrap().contains("副身份"));
    transfer.install_confirmation_handler(Arc::new(|request| {
        assert!(!request.network_switch);
        assert!(request.sender_name.ends_with("（MacBook）"));
        assert!(request.reply.unwrap().decide(true));
    }));
    let path = fixture.root.join("macbook-send.bin");
    std::fs::write(&path, b"secondary").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&path, "macbook-send").unwrap();
    let (_, route) = runtime.send_mishare_to_device(&path, &meta, &target, None).unwrap();
    assert_eq!(route, "continuity_kcp");
    assert_eq!(std::fs::read(transfer.download_dir().join("macbook-send.bin")).unwrap(), b"secondary");

    connect(&phone, &runtime.engine, pc_id);
    send(
        &phone, &transfer, &runtime.file_transfer, pc_id,
        DeviceMode::XiaomiPc.mishare().target, "pc-receive.bin", &fixture.root,
    );
    // 主身份仍有到同一手机的 WLAN 通道，但已入队和新建的发送都不能改用该通道。
    let queued = runtime.mishare_sender().unwrap();
    secondary.stop().unwrap();
    assert!(queued.revoked(&runtime));
    assert!(runtime.resolve_sdk_peer(&target).is_some());
    let offline = fixture.root.join("offline.bin");
    std::fs::write(&offline, b"offline").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&offline, "offline").unwrap();
    assert!(runtime.send_mishare_to_device(&offline, &meta, &target, None).is_err());
    assert!(!transfer.download_dir().join("offline.bin").exists());
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn only_assigned_receiver_accepts_files_while_primary_can_still_send() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    let other = fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let other_id = ShortDeviceId::from_hex(&other.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::OtherPc);
    plan.assign(Business::Receive, DeviceMode::OtherPc);
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::XiaomiPc, Some(plan),
    ).unwrap();
    runtime.start_unified_service().unwrap();
    assert!(runtime.owns_business(Business::Send));
    assert!(runtime.plugin_host.registry.is_enabled("miShareBasic"));
    assert!(!runtime.plugin_host.registry.is_enabled("CrossFileShare"));
    let profile = runtime.plugin_host.registry.wlan_profile("miShareBasic").unwrap();
    assert!(!profile.allow_p2p_upgrade && !profile.accept_p2p_upgrade_fallback);
    assert!(!runtime.sdk_host.allow_p2p_upgrade("pcmanager:miLyraShareTransfer", false));
    let revision = runtime.sdk_host.snapshot().identity_revision;
    assert!(runtime.sdk_host.allow_explicit_direct_send(DeviceMode::XiaomiPc.mishare().target, revision));
    let receiver = runtime.business_engine(Business::Receive).unwrap();
    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&phone, &receiver, other_id);
    connect(&phone, &runtime.engine, pc_id);
    send(
        &phone, &transfer, &runtime.file_transfer, other_id,
        "pcmanager:miLyraShareTransfer", "other-receive.bin", &fixture.root,
    );
    let service = DeviceMode::XiaomiPc.mishare().target;
    let path = fixture.root.join("unassigned.bin");
    std::fs::write(&path, b"wrong-owner").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&path, "unassigned").unwrap();
    assert!(transfer.send_file_via_native_wlan(
        &phone.routing_handle().unwrap(), pc_id, &path, meta, "示例手机", service,
    ).is_err());
    assert!(!runtime.file_transfer.download_dir().join("unassigned.bin").exists());
    send(
        &runtime.engine, &runtime.file_transfer, &transfer, phone_id,
        service, "pc-send.bin", &fixture.root,
    );
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn secondary_receivers_advertise_only_registered_wlan_channels_and_discovery_markers() {
    let fixture = Fixture::new();
    let primary = DeviceMode::OtherPc;
    for mode in [primary, DeviceMode::XiaomiPc, DeviceMode::MacBook] {
        fixture.prepare(mode, ACCOUNT, mode.device_type());
    }
    let runtime = fixture.open();
    runtime.set_device_mode(primary).unwrap();
    runtime.start_unified_service().unwrap();
    for mode in [DeviceMode::XiaomiPc, DeviceMode::MacBook] {
        let mut plan = IdentityPlan::pair(primary, mode);
        plan.assign(Business::Receive, mode);
        runtime.set_identity_plan(runtime.account_session_generation(), primary, Some(plan)).unwrap();
        let receiver = runtime.business_engine(Business::Receive).unwrap();
        assert!(!receiver.p2p_policy().p2p_advertise_medium());
        let local = runtime.assigned_descriptor(mode).unwrap();
        let services = &local.capabilities.business_services;
        assert!(services.iter().any(|s| s.service_name == "miLyraShare"));
        assert!(services.iter().any(|s| s.service_name == "miLyraShareTransfer"));
        for service in services {
            match service.service_name.as_str() {
                "miShareBasic" | "miLyraShareTransfer" => {
                    let wire = format!("{}:{}", service.package_name, service.service_name);
                    let profile = receiver.registry().wlan_profile(&wire).unwrap();
                    assert!(profile.allowed_wire_services.contains(&wire));
                }
                "CrossFileShare" | "com.miui.mishare.connectivity.ExpressChannel" | "00270525"
                | "miOneHopShareBasic" | "miOneHopShareAdvance" => {
                    panic!("副身份不能宣告未开放的互传入口 {}", service.service_name);
                }
                _ => {}
            }
        }
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn secondary_pc_gets_both_directions_without_enabling_legacy_transports() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    let mut plan = IdentityPlan::pair(DeviceMode::OtherPc, DeviceMode::XiaomiPc);
    plan.assign(Business::Send, DeviceMode::XiaomiPc);
    plan.assign(Business::Receive, DeviceMode::XiaomiPc);
    runtime.set_identity_plan(
        runtime.account_session_generation(), DeviceMode::OtherPc, Some(plan),
    ).unwrap();
    runtime.start_unified_service().unwrap();
    assert!(!runtime.plugin_host.registry.is_enabled("miShareBasic"));
    let sender = runtime.business_engine(Business::Send).unwrap();
    assert!(Arc::ptr_eq(&sender, &runtime.business_engine(Business::Receive).unwrap()));
    assert!(runtime.mishare_sender().unwrap().wlan_only());
    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&phone, &sender, pc_id);
    let service = DeviceMode::XiaomiPc.mishare().target;
    let routes = sender.routing_handle().unwrap();
    assert!(routes.open_stream_channel_with_trust(phone_id, service, Some(0x10)).is_err());
    assert!(routes.open_stream_channel_with_trust(phone_id, "miShareBasic", Some(0x30)).is_err());
    send(
        &phone, &transfer, &runtime.file_transfer, pc_id,
        "pcmanager:miLyraShareTransfer", "secondary-receive.bin", &fixture.root,
    );
    send(
        &phone, &transfer, &runtime.file_transfer, pc_id,
        "com.miui.mishare.connectivity:miLyraShareTransfer", "secondary-mobile.bin", &fixture.root,
    );
    send(
        &sender, &runtime.file_transfer, &transfer, phone_id,
        service, "secondary-send.bin", &fixture.root,
    );
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}
