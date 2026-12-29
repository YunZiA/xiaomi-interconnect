//! 使用三份独立测试证书和回环端口，不接触真实账号、剪贴板和无线网络。

use super::*;
use crate::host::device_profile::LanReceiverState;
use crate::runtime::device_profile::{
    enrolment::{IndependentIdentity, Preparation}, lan_receiver::{root, DEVICE_TYPE},
};
use crate::services::clipboard::history::OutboundClipboardHistory;

fn prepare_receiver(fixture: &Fixture, runtime: &Arc<Runtime>) -> ShortDeviceId {
    let generation = runtime.account_session_generation();
    // 直接写入已签发的待发布档案，不在调用正式申请流程前短暂持有申请锁。
    // 这样夹具只模拟“云端签发已完成”的状态，不把文件锁生命周期引入回环测试。
    let pending = root(&fixture.root, ACCOUNT).join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let paths = BootstrapPaths::for_data_dir(&pending);
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, DEVICE_TYPE);
    profile.save(&paths.profile).unwrap();
    identity.save(&paths.identity).unwrap();
    let owner = runtime.clone();
    crate::host::async_rt::block_on(async move { owner.enrol_lan_receiver(generation).await }).unwrap();
    ShortDeviceId::from_cert_did(&identity.did).unwrap()
}

#[test]
fn lan_receiver_coexists_with_pc_clipboard_and_both_transfer_service_names() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let (sender, tx, phone_id, adapter) = phone(&fixture);
    sender.start().unwrap();
    connect(&sender, &runtime.engine, pc_id);
    let monitor = sender.subscribe(512);
    let rx_id = prepare_receiver(&fixture, &runtime);
    assert_ne!(rx_id, pc_id);
    let receiver = runtime.lan_receiver.engine().unwrap();
    assert_ne!(receiver.snapshot().wlan_endpoint, runtime.engine.snapshot().wlan_endpoint);
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Listening);
    assert_eq!(receiver.p2p_policy().effective_wifi_direct_mode(), WifiDirectMode::LanOnly);
    assert!(!receiver.p2p_policy().p2p_advertise_medium());
    connect(&sender, &receiver, rx_id);
    adapter.install_generation(Arc::new(OutboundClipboardHistory::new()), sender.stop_token().unwrap());
    let history = Arc::new(OutboundClipboardHistory::new());
    runtime.plugin_host.clipboard_stream.install_generation(history.clone(), runtime.engine.stop_token().unwrap());
    std::thread::scope(|scope| {
        scope.spawn(|| clipboard::verify_contents(&sender, &adapter, pc_id, &history));
        for (service, file, negotiate) in [
            ("pcmanager:miLyraShareTransfer", "pcmanager.bin", true),
            ("com.miui.mishare.connectivity:miLyraShareTransfer", "mishare.bin", false),
        ] {
            tx.set_express_enabled(!negotiate);
            send(&sender, &tx, &runtime.file_transfer, rx_id, service, file, &fixture.root);
        }
    });
    let snapshot = sender.snapshot();
    let meta = &snapshot.peer_metadata.iter().find(|p| p.peer.short_id == rx_id).unwrap().metadata;
    assert_eq!(meta.device_type, DEVICE_TYPE);
    assert_eq!(meta.business_services.len(), 1);
    let adv = &meta.business_services[0];
    assert_eq!(adv.package_name, "com.miui.mishare.connectivity");
    assert_eq!(adv.service_name, "miLyraShare");
    assert_eq!(adv.flag, 1);
    let generation = runtime.account_session_generation();
    runtime.set_lan_receiver(generation, false).unwrap();
    assert!(receiver.stop_token().is_none());
    assert!(runtime.lan_receiver.is_local(&rx_id.to_string()));
    tx.set_express_enabled(true);
    send(&runtime.engine, &runtime.file_transfer, &tx, phone_id,
        DeviceMode::XiaomiPc.mishare().target, "out.bin", &fixture.root);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
    assert!(!monitor.try_iter().any(|e| matches!(e,
        interconnect_core::sdk::EngineEvent::PeerDisconnected { peer } if peer.short_id == pc_id)));
    sender.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn lan_receiver_authenticates_discovered_phone_after_quick_restart() {
    use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};
    use std::time::Instant;

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    let generation = runtime.account_session_generation();
    prepare_receiver(&fixture, &runtime);
    runtime.start_unified_service().unwrap();
    let (sender, _, id, _) = phone(&fixture);
    sender.start().unwrap();
    // 发现缓存的测试入口接收通用设备记录，补齐 WLAN 端口即可，副引擎没有蓝牙驱动。
    let mut data = build_fcc0_service_data(id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
    data[2] = 1;
    let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    let mut candidate = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
    candidate.ip_addresses = vec![Ipv4Addr::LOCALHOST.to_string()];
    candidate.kcp_port = Some(sender.snapshot().wlan_endpoint.unwrap().port());
    for _ in 0..2 {
        runtime.set_lan_receiver(generation, true).unwrap();
        let receiver = runtime.lan_receiver.engine().unwrap();
        let events = receiver.subscribe(64);
        receiver.discovery().unwrap().record_ble_device(candidate.clone());
        let deadline = Instant::now() + Duration::from_secs(12);
        while !receiver.snapshot().message_center_peers.iter().any(|entry| {
            entry.medium == MediumKind::Wlan && entry.peer.short_id == id
        }) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "副身份没有自动建立同账号 WLAN 连接");
            let _ = events.recv_timeout(remaining.min(Duration::from_millis(100)));
        }
        runtime.set_lan_receiver(generation, false).unwrap();
        assert!(receiver.stop_token().is_none());
    }
    sender.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn lan_receiver_stop_timeout_blocks_replacement_until_cleanup_finishes() {
    use interconnect_core::sdk::{EngineState, SdkError, SdkErrorCode};
    use std::sync::mpsc;

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mut config = EngineConfig::new(fixture.root.clone());
    config.shutdown_timeout = Duration::from_millis(500);
    let runtime = fixture.open_with_engine(config);
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    let primary = runtime.engine.stop_token().unwrap();
    let id = prepare_receiver(&fixture, &runtime);
    let previous = runtime.lan_receiver.engine().unwrap();
    let stop = previous.stop_token().unwrap();

    // 占住旧代次的提交锁，模拟旧接收端仍在清理，主身份切换也不能提前接管同一档案。
    std::thread::scope(|scope| {
        let (entered, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        scope.spawn(move || {
            stop.with_running(|| {
                entered.send(())?;
                resume.recv_timeout(Duration::from_secs(10))?;
                Ok(())
            }).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let error = runtime.set_lan_receiver(generation, false).unwrap_err();
        assert_eq!(error.downcast_ref::<SdkError>().unwrap().code(), SdkErrorCode::Timeout);
        assert_eq!(error.downcast_ref::<crate::runtime::CommandError>().unwrap().code, "lan_receiver_stopping");
        assert_eq!(previous.snapshot().state, EngineState::Stopping);
        assert!(runtime.lan_receiver.engine().is_none());
        assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Disabled);
        assert!(runtime.set_lan_receiver(generation, true).is_err());
        assert!(runtime.lan_receiver.engine().is_none());
        assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Failed);
        assert!(runtime.set_device_mode(DeviceMode::OtherPc).is_err());
        assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
        assert!(runtime.lan_receiver.is_local(&id.to_string()));
        assert!(!primary.is_stopped());
        release.send(()).unwrap();
    });

    runtime.set_lan_receiver(generation, true).unwrap();
    assert_eq!(previous.snapshot().state, EngineState::Stopped);
    let next = runtime.lan_receiver.engine().unwrap();
    assert!(!Arc::ptr_eq(&previous, &next));
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Listening);
    assert!(!primary.is_stopped());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn lan_receiver_stays_account_scoped_across_restart_switch_and_logout() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let state = || runtime.device_profile_state().lan_receiver;
    let generation = runtime.account_session_generation();
    let pc = BootstrapPaths::for_data_dir(&fixture.root);
    let original = std::fs::read(&pc.identity).unwrap();
    assert_eq!(state(), LanReceiverState::Missing);
    assert!(runtime.set_lan_receiver(generation, true).is_err());
    assert!(!root(&fixture.root, ACCOUNT).exists());
    let id = prepare_receiver(&fixture, &runtime);
    assert_eq!(state(), LanReceiverState::Waiting);
    runtime.start_unified_service().unwrap();
    assert!(runtime.lan_receiver.is_local(&id.to_string()));
    let previous = runtime.lan_receiver.engine().unwrap();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert!(previous.stop_token().is_none());
    assert_eq!(state(), LanReceiverState::Waiting);
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(state(), LanReceiverState::Listening);
    runtime.stop_unified_service();
    assert_eq!(state(), LanReceiverState::Waiting);
    runtime.start_unified_service().unwrap();
    let previous = runtime.lan_receiver.engine().unwrap();
    runtime.install_credential(token("fixture-other"), false).unwrap();
    assert!(previous.stop_token().is_none());
    assert_eq!(state(), LanReceiverState::Missing);
    assert!(runtime.set_lan_receiver(generation, false).is_err());
    runtime.logout();
    assert_eq!(state(), LanReceiverState::SignedOut);
    runtime.shutdown_daemon_runtime();
    assert_eq!(std::fs::read(&pc.identity).unwrap(), original);
    let reopened = fixture.open();
    reopened.start_unified_service().unwrap();
    assert!(reopened.lan_receiver.is_local(&id.to_string()));
    reopened.shutdown_daemon_runtime();
}

#[test]
fn lan_receiver_rejects_wrong_certificate_without_stopping_primary() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    let stop = runtime.engine.stop_token().unwrap();
    let target = BootstrapPaths::for_data_dir(&root(&fixture.root, ACCOUNT));
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, 4);
    profile.save(&target.profile).unwrap();
    identity.save(&target.identity).unwrap();
    assert!(runtime.set_lan_receiver(generation, true).is_err());
    assert!(Preparation::begin(&runtime, ACCOUNT, generation, IndependentIdentity::LanReceiver).is_err());
    assert!(!stop.is_stopped());
    assert!(runtime.lan_receiver.engine().is_none());
    runtime.shutdown_daemon_runtime();
}
