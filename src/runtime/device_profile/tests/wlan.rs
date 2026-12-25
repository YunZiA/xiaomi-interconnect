//! 模拟手机仅替换硬件和证书颁发方。物理握手、同账号校验、业务协商和文件流均走正式实现。

use super::*;
use crate::continuity::identity::{cert_enrol::DeviceIdentity, profile::account_hash_for_uid};
use crate::services::file_transfer::{channel_adapter, FileTransferEngine};
use crate::services::clipboard::channel_adapter::ClipboardChannelAdapter;
use interconnect_core::sdk::{
    host_adapter::{AccountIdentity, LocalCapabilities, LocalDeviceDescriptor, LocalInterfaceInfo, LocalNetworkIdentity},
    ConnectionState, DriverSet, HardwareDescriptor, InterconnectEngine, MediumKind, RoutePolicy,
    ServiceRegistry, ShortDeviceId,
};
use std::{net::{Ipv4Addr, SocketAddr}, time::Duration};

mod clipboard;

struct Phone(HostSnapshot, DeviceIdentity);

impl HostAdapter for Phone {
    fn snapshot(&self) -> HostSnapshot { self.0.clone() }
    fn hardware_descriptor(&self) -> HardwareDescriptor {
        ["fixture"; 4].map(String::from).into()
    }
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { Vec::new() }
    fn local_network_identity(&self) -> LocalNetworkIdentity { Default::default() }
}

impl IdentityProvider for Phone {
    fn enrolled_identity(&self, account: &AccountIdentity) -> Result<DeviceIdentity> {
        ensure!(account.user_id == self.1.uid, "测试账号不匹配");
        Ok(self.1.clone())
    }
    fn enrollment_credential(&self, _: &AccountIdentity) -> Result<ServiceToken> {
        panic!("回环测试禁止在线引导")
    }
}

fn phone(fixture: &Fixture) -> (
    InterconnectEngine,
    Arc<FileTransferEngine>,
    ShortDeviceId,
    Arc<ClipboardChannelAdapter>,
) {
    let root = fixture.root.join("phone");
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, 1);
    profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
    let id = ShortDeviceId::from_cert_did(&identity.did).unwrap();
    let host = Arc::new(Phone(HostSnapshot {
        revision: 1,
        identity_revision: 1,
        local_device: LocalDeviceDescriptor {
            device_id: profile.did().into(),
            device_name: "示例手机".into(),
            device_type: 1,
            local_ble_short_id: id,
            model_name: "示例型号".into(),
            capabilities: LocalCapabilities { business_services: Vec::new(), mdns_extensions: Vec::new() },
        },
        account: Some(AccountIdentity { user_id: ACCOUNT.into(), account_hash: account_hash_for_uid(ACCOUNT) }),
    }, identity));
    let mut config = EngineConfig::new(root.clone());
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    let transfer = Arc::new(FileTransferEngine::new(root.join("received"), &root));
    transfer.set_inbound_enabled(true);
    let services = Arc::new(ServiceRegistry::default());
    channel_adapter::register(&services, transfer.clone(), false).unwrap();
    let clipboard = ClipboardChannelAdapter::register(&services).unwrap();
    let engine = InterconnectEngine::with_registry(
        config, host.clone(), host, DriverSet::default(), services, Arc::new(RoutePolicy::default()),
    ).unwrap();
    (engine, transfer, id, clipboard)
}

fn connect(sender: &InterconnectEngine, receiver: &InterconnectEngine, id: ShortDeviceId) {
    let port = receiver.snapshot().wlan_endpoint.unwrap().port();
    let endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let task = sender.connect_verified_endpoint(id, endpoint).unwrap();
    let state = task.wait_ready(Duration::from_secs(12));
    assert_eq!(state.state, ConnectionState::Ready, "{:?}", state.failure);
    assert!(sender.snapshot().message_center_peers.iter().any(|p|
        p.peer.short_id == id && p.medium == MediumKind::Wlan));
}

fn send(
    engine: &InterconnectEngine, source: &FileTransferEngine, destination: &FileTransferEngine,
    peer: ShortDeviceId, service: &str, name: &str, root: &Path,
) {
    destination.install_confirmation_handler(Arc::new(|request| {
        assert!(!request.network_switch);
        assert!(request.reply.unwrap().decide(true));
    }));
    let bytes: Vec<_> = (0..150_000u32).map(|n| (n % 251) as u8).collect();
    let path = root.join(name);
    std::fs::write(&path, &bytes).unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&path, name).unwrap();
    let progress = source.send_file_via_native_wlan(
        &engine.routing_handle().unwrap(), peer, &path, meta, "示例发送端", service,
    ).unwrap();
    assert!(progress.is_complete && !progress.failed);
    assert_eq!(progress.transferred_bytes, bytes.len() as i64);
    assert_eq!(std::fs::read(destination.download_dir().join(name)).unwrap(), bytes);
    let received: Vec<_> = destination.list_transfers().into_iter().filter(|p| p.file_name == name).collect();
    assert_eq!(received.len(), 1);
    assert!(received[0].is_complete && !received[0].failed);
}

#[test]
fn discovered_phone_reconnects_without_an_explicit_dial_after_service_restart() {
    use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};
    use std::time::Instant;

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    let (phone, transfer, id, _) = phone(&fixture);
    for file in ["discovered.bin", "rediscovered.bin"] {
        runtime.start_unified_service().unwrap();
        phone.start().unwrap();
        let events = runtime.engine.subscribe(64);
        let port = phone.snapshot().wlan_endpoint.unwrap().port();
        let mut data = build_fcc0_service_data(id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
        data[2] = 1;
        let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
        let mut candidate = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
        // 给被动发现实例一条带 WLAN 端点的观察，不调用 connect 或向后台预置可信身份。
        candidate.ip_addresses = vec![Ipv4Addr::LOCALHOST.to_string()];
        candidate.kcp_port = Some(port);
        let discovery = runtime.engine.discovery().unwrap();
        discovery.record_ble_device(candidate.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !runtime.engine.snapshot().message_center_peers.iter().any(|entry| {
            entry.medium == MediumKind::Wlan && entry.peer.short_id == id
        }) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "发现手机后未自动完成同账号认证");
            let _ = events.recv_timeout(remaining.min(Duration::from_millis(100)));
        }
        send(&runtime.engine, &runtime.file_transfer, &transfer, id,
            DeviceMode::MacBook.mishare().target, file, &fixture.root);
        assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
        runtime.stop_unified_service();
        phone.stop().unwrap();
        discovery.record_ble_device(candidate);
        assert!(discovery.get_discovered().is_empty());
    }
    runtime.shutdown_daemon_runtime();
}

#[test]
fn macbook_prefers_authenticated_wlan_over_ble_and_never_sends_to_a_stale_identity() {
    use crate::continuity::{auth::peer_store::TrustedPeerStore, discovery::mdns::DiscoveredXiaomiDevice};
    use crate::runtime::cloud_peer::trusted_target;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.start_unified_service().unwrap();
    let (phone, transfer, phone_id, _) = phone(&fixture);
    let id = phone_id.to_string();
    let discovery = runtime.engine.discovery().unwrap();
    let mut data = build_fcc0_service_data(phone_id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
    data[2] = 1;
    let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    discovery.record_ble_device(DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap());
    let path = fixture.root.join("fixture.bin");
    std::fs::write(&path, b"fixture").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&path, "fixture-task").unwrap();
    let error = runtime.send_mishare_to_device(&path, &meta, &id).unwrap_err();
    assert!(error.to_string().contains("同一局域网"), "{error:#}");
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.start().unwrap();
    connect(&runtime.engine, &phone, phone_id);
    transfer.install_confirmation_handler(Arc::new(|request| {
        assert!(!request.network_switch);
        assert!(request.reply.unwrap().decide(true));
    }));
    let (_, route) = runtime.send_mishare_to_device(&path, &meta, &id).unwrap();
    assert_eq!(route, "continuity_kcp");
    assert_eq!(std::fs::read(transfer.download_dir().join("fixture.bin")).unwrap(), b"fixture");
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    let paths = BootstrapPaths::for_data_dir(&runtime.identity_data_dir());
    let (_, identity) = paths.load_bound_identity(ACCOUNT, 14).unwrap();
    let trusted = TrustedPeerStore::load(&paths.trusted_peers, &identity).unwrap();
    let mut peer = runtime.resolve_sdk_identity(&id).unwrap();
    let pin = trusted_target(&trusted, &id, Some(peer.clone())).unwrap();
    assert_eq!(pin, (phone_id, peer.cert_did.clone()));
    assert_eq!(trusted_target(&trusted, &id, None).unwrap(), pin);
    peer.cert_did = "fixture-wrong-cert".into();
    assert!(trusted_target(&trusted, &id, Some(peer)).is_err());
    let serial = runtime.mishare_send_lock.lock().unwrap();
    let pending = runtime.send_mishare_files(&[path], &id).unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(runtime.file_transfer.is_cancelled(&pending.transfer_id));
    drop(serial);
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn file_rejection_and_sender_cancellation_leave_no_file_and_allow_retry() {
    use crate::services::file_transfer::engine::TransferPhase;
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.start_unified_service().unwrap();
    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&runtime.engine, &phone, phone_id);
    let service = runtime.device_mode().mishare().target;
    for (name, cancel) in [("reject.bin", false), ("cancel.bin", true)] {
        let sender = runtime.file_transfer.clone();
        transfer.install_confirmation_handler(Arc::new(move |request| {
            assert!(!request.network_switch);
            if cancel { sender.request_cancel(name); }
            let _ = request.reply.unwrap().decide(cancel);
        }));
        let path = fixture.root.join(name);
        std::fs::write(&path, b"fixture").unwrap();
        let meta = FileTransferEngine::prepare_outbound_meta(&path, name).unwrap();
        let result = runtime.file_transfer.send_file_via_native_wlan(
            &runtime.engine.routing_handle().unwrap(), phone_id, &path, meta, "示例发送端", service,
        );
        assert!(result.is_err());
        let progress = runtime.file_transfer.get_progress(name).unwrap();
        assert_eq!(progress.phase, if cancel { TransferPhase::Cancelled } else { TransferPhase::Failed });
        assert_eq!(progress.rejected, !cancel);
        assert!(!progress.is_complete && progress.transferred_bytes == 0);
        assert!(!transfer.download_dir().join(name).exists());
    }
    send(&runtime.engine, &runtime.file_transfer, &transfer, phone_id, service, "retry.bin", &fixture.root);
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn phone_and_macbook_exchange_files_over_authenticated_wlan_in_both_directions() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.start_unified_service().unwrap();
    let mac_id = ShortDeviceId::from_hex(&mac.device_id_short_hex()).unwrap();
    let (phone, transfer, phone_id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&runtime.engine, &phone, phone_id);
    send(&runtime.engine, &runtime.file_transfer, &transfer, phone_id,
        runtime.device_mode().mishare().target, "fixture-out.bin", &fixture.root);
    let paths = BootstrapPaths::for_data_dir(&runtime.identity_data_dir());
    assert!(paths.d2d_keys.is_file() && paths.trusted_peers.is_file());
    assert!(!BootstrapPaths::for_data_dir(&fixture.root).d2d_keys.is_file());
    phone.stop().unwrap();
    runtime.stop_unified_service();
    runtime.start_unified_service().unwrap();
    phone.start().unwrap();
    connect(&phone, &runtime.engine, mac_id);
    send(&phone, &transfer, &runtime.file_transfer, mac_id,
        "com.xiaomi.hyperConnect:miLyraShareTransfer", "a", &fixture.root);
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}
