//! 类型 21 主身份沿用已认证互传，切换后必须撤销本次身份的线路限制。

use super::*;

#[test]
fn other_pc_mishare_uses_only_verified_wlan_and_restores_pc_routes() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let other = fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let other_id = ShortDeviceId::from_hex(&other.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    let registry = &runtime.plugin_host.registry;
    let mobile = DeviceMode::OtherPc.mishare().target;
    let desktop = "pcmanager:miLyraShareTransfer";
    let original = registry.wlan_profile(mobile).unwrap();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    runtime.start_unified_service().unwrap();
    let profile = registry.wlan_profile(mobile).unwrap();
    assert_eq!(profile.allowed_wire_services, [mobile, desktop]);
    assert_eq!(profile.allowed_wire_trust_levels, [0x30]);
    assert!(!profile.allow_p2p_upgrade && !profile.accept_p2p_upgrade_fallback);
    assert!(!registry.is_enabled("CrossFileShare"));

    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&phone, &runtime.engine, other_id);
    let routes = runtime.engine.routing_handle().unwrap();
    for service in ["miLyraShareTransfer", "fixture:miLyraShareTransfer", "miShareBasic"] {
        assert!(routes.open_stream_channel_with_trust(phone_id, service, Some(0x30)).is_err());
    }
    assert!(routes.open_stream_channel_with_trust(phone_id, mobile, Some(0x10)).is_err());
    let revision = runtime.sdk_host.snapshot().identity_revision;
    assert!(runtime.prepare_mishare_direct(&phone_id.to_string(), DeviceMode::OtherPc, revision).is_err());
    let plain = fixture.root.join("plain.bin");
    std::fs::write(&plain, b"fixture").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&plain, "plain").unwrap();
    let failure = runtime.send_mishare_to_device(&plain, &meta, "192.0.2.1", None).unwrap_err();
    assert!(failure.to_string().contains("同一局域网"), "{failure:#}");

    transfer.set_express_enabled(false);
    send(&phone, &transfer, &runtime.file_transfer, other_id, desktop, "desktop.bin", &fixture.root);
    transfer.set_express_enabled(true);
    send(&phone, &transfer, &runtime.file_transfer, other_id, mobile, "mobile.bin", &fixture.root);
    send(&runtime.engine, &runtime.file_transfer, &transfer, phone_id, mobile, "out.bin", &fixture.root);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.stop().unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(registry.wlan_profile(mobile).unwrap(), original);
    assert!(registry.is_enabled("CrossFileShare"));
    runtime.shutdown_daemon_runtime();
}
