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
mod lan_receiver;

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
    runtime
        .set_wifi_direct_mode(DeviceMode::MacBook, WifiDirectMode::LanOnly)
        .unwrap();
    let error = runtime.send_mishare_to_device(&path, &meta, &id, None).unwrap_err();
    assert!(error.to_string().contains("同一局域网"), "{error:#}");
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    phone.start().unwrap();
    connect(&runtime.engine, &phone, phone_id);
    transfer.install_confirmation_handler(Arc::new(|request| {
        assert!(!request.network_switch);
        assert!(request.reply.unwrap().decide(true));
    }));
    let (_, route) = runtime.send_mishare_to_device(&path, &meta, &id, None).unwrap();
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
    let pending = runtime.send_mishare_files(&[path], &id, Default::default()).unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(runtime.file_transfer.is_cancelled(&pending.transfer_id));
    drop(serial);
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn same_lan_without_a_ble_route_uses_wlan_once_and_never_switches_wifi() {
    use crate::services::file_transfer::engine::TransferPhase;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.set_network_advanced_settings(DeviceMode::XiaomiPc, NetworkAdvancedSettings {
        prefer_lan_when_concurrent: false, ..Default::default()
    }).unwrap();
    runtime.start_unified_service().unwrap();
    let (phone, transfer, id, _) = phone(&fixture);
    phone.start().unwrap();
    connect(&runtime.engine, &phone, id);
    // 发现与认证事件由不同线程消费，显式提供发现证据，不等待后台事件竞速。
    let mut data = interconnect_core::sdk::ble::build_fcc0_service_data(id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
    data[2] = 1;
    let advert = interconnect_core::sdk::ble::XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    runtime.engine.discovery().unwrap().record_ble_device(
        crate::continuity::discovery::mdns::DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap(),
    );
    let target = id.to_string();
    let confirmations = Arc::new(AtomicUsize::new(0));
    let seen = confirmations.clone();
    transfer.install_confirmation_handler(Arc::new(move |request| {
        assert!(!request.network_switch);
        let accept = seen.fetch_add(1, Ordering::SeqCst) == 0;
        assert!(request.reply.unwrap().decide(accept));
    }));
    // 同一手机已有真实 WLAN 会话，但没有获准的蓝牙端点。主动直连不能把文件交给 WLAN。
    let explicit = crate::host::device_profile::MiShareSendMode::P2pOnly {
        device_mode: DeviceMode::XiaomiPc, account_generation: runtime.account_session_generation(),
    };
    let direct_path = fixture.root.join("direct-only.bin");
    std::fs::write(&direct_path, b"fixture-direct").unwrap();
    let error = runtime.send_mishare_files(&[direct_path], &target, explicit).err().unwrap();
    assert_eq!(error.code, "mishare_direct_unavailable");
    assert!(error.message.contains("蓝牙"));
    assert_eq!(confirmations.load(Ordering::SeqCst), 0);
    assert!(!transfer.download_dir().join("direct-only.bin").exists());
    // 下一批普通发送仍能复用原会话，拒绝和取消不产生多余请求。
    for (name, expected) in [("accepted.bin", TransferPhase::Completed), ("rejected.bin", TransferPhase::Failed),
        ("cancelled.bin", TransferPhase::Cancelled)] {
        let path = fixture.root.join(name);
        std::fs::write(&path, b"fixture-wlan").unwrap();
        let meta = FileTransferEngine::prepare_outbound_meta(&path, name).unwrap();
        runtime.file_transfer.begin_outbound_progress(&meta);
        if expected == TransferPhase::Cancelled { runtime.file_transfer.request_cancel(name); }
        let result = runtime.send_mishare_to_device(&path, &meta, &target, None);
        if expected == TransferPhase::Completed {
            assert_eq!(result.unwrap().1, "continuity_kcp");
            assert_eq!(std::fs::read(transfer.download_dir().join(name)).unwrap(), b"fixture-wlan");
        } else {
            assert!(result.is_err());
            assert!(!transfer.download_dir().join(name).exists());
        }
        assert_eq!(runtime.file_transfer.get_progress(name).unwrap().phase, expected);
    }
    assert_eq!(confirmations.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.wifi_direct_mode(), WifiDirectMode::ConcurrentOnly);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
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

#[test]
fn type4_wlan_accepts_sequential_auxiliary_channels_across_trust_levels() {
    use interconnect_core::sdk::{
        ChannelContext, ChannelProfile, RpcChannelHandler, ServiceSpec, TrustPolicy,
    };
    use std::sync::mpsc;

    struct ReplyCollector {
        service: &'static str,
        tx: mpsc::Sender<(&'static str, Vec<u8>)>,
    }

    impl RpcChannelHandler for ReplyCollector {
        fn on_message(&self, _ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
            let _ = self.tx.send((self.service, payload.to_vec()));
            Ok(Vec::new())
        }
    }

    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.set_cross_device_flow_enabled(true).unwrap();
    runtime.set_notification_relay_enabled(true).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    runtime.start_unified_service().unwrap();
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();

    // 构造携带辅助线路客户端处理器的模拟手机（类型 1），连接至类型 4 小米电脑。
    let phone_root = fixture.root.join("phone-aux");
    let (phone_profile, phone_identity) = fixture.authority.identity_with_device_type(ACCOUNT, 1);
    phone_profile
        .save(&BootstrapPaths::for_data_dir(&phone_root).profile)
        .unwrap();
    let phone_id = ShortDeviceId::from_cert_did(&phone_identity.did).unwrap();
    let phone_host = Arc::new(Phone(
        HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: phone_profile.did().into(),
                device_name: "示例手机".into(),
                device_type: 1,
                local_ble_short_id: phone_id,
                model_name: "示例型号".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: Some(AccountIdentity {
                user_id: ACCOUNT.into(),
                account_hash: account_hash_for_uid(ACCOUNT),
            }),
        },
        phone_identity,
    ));
    let mut phone_config = EngineConfig::new(phone_root);
    phone_config.network.discovery_enabled = false;
    phone_config.network.bind_port = 0;
    let phone_services = Arc::new(ServiceRegistry::default());
    let (reply_tx, reply_rx) = mpsc::channel();
    for (service, default_trust) in [
        (crate::services::notify_trans::rpc_handler::SERVICE, 0x10),
        (crate::services::upgrade_continuity::SERVICE, 0x30),
        (crate::services::trust_service::SERVICE, 0x30),
    ] {
        phone_services
            .register_rpc(
                ServiceSpec {
                    canonical_name: service.into(),
                    aliases: Vec::new(),
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy: TrustPolicy::Authenticated,
                        medium_policy: interconnect_core::sdk::MediumPolicy::Any,
                        idle_timeout: Duration::from_secs(60),
                    },
                    mdns_extensions: Vec::new(),
                },
                Arc::new(ReplyCollector {
                    service,
                    tx: reply_tx.clone(),
                }),
            )
            .unwrap();
        phone_services
            .set_wlan_profile(
                service,
                crate::services::auxiliary_wlan_profile(default_trust, true),
            )
            .unwrap();
    }
    let phone_services_ctl = phone_services.clone();
    // 建链期间暂不接受 PC 侧自动回探的 NotificationTrans 入站，确保手机侧可主动发起出站验证。
    phone_services_ctl
        .set_enabled(crate::services::notify_trans::rpc_handler::SERVICE, false)
        .unwrap();
    let phone_engine = InterconnectEngine::with_registry(
        phone_config,
        phone_host.clone(),
        phone_host,
        DriverSet::default(),
        phone_services,
        Arc::new(RoutePolicy::default()),
    )
    .unwrap();
    phone_engine.start().unwrap();
    connect(&phone_engine, &runtime.engine, pc_id);

    // 在同一已认证 WLAN 会话上连续以 0x30 / 0x28 / 0x10 开通三条官方辅助线路，
    // 验证均被类型 4 桌面端正常受理并返回预期应答，无 52019/拒接且零 P2P 入组。
    phone_services_ctl
        .set_enabled(crate::services::notify_trans::rpc_handler::SERVICE, true)
        .unwrap();
    let notify_req = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "fixture.notifyPing"
    }))
    .unwrap();
    let _notify_ch = phone_engine
        .open_rpc_channel(
            pc_id,
            crate::services::notify_trans::rpc_handler::SERVICE,
            Some(notify_req),
            Some(0x30),
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let (svc, body) = reply_rx.recv_timeout(remaining).unwrap();
        assert_eq!(svc, crate::services::notify_trans::rpc_handler::SERVICE);
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if value.get("id") == Some(&serde_json::json!(101)) {
            assert!(value["result"].is_null());
            break;
        }
    }

    let upgrade_req = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 202,
        "method": "upgrade.query"
    }))
    .unwrap();
    let _upgrade_ch = phone_engine
        .open_rpc_channel(
            pc_id,
            crate::services::upgrade_continuity::SERVICE,
            Some(upgrade_req),
            Some(0x28),
        )
        .unwrap();
    let (svc, body) = reply_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(svc, crate::services::upgrade_continuity::SERVICE);
    let ack: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(ack["id"], 202);
    assert!(ack["result"].is_null());

    let trust_req = serde_json::to_vec(&serde_json::json!({
        "event_name": 16,
        "challenge": "fixture-wlan-challenge"
    }))
    .unwrap();
    let trust_ch = phone_engine
        .open_rpc_channel(
            pc_id,
            crate::services::trust_service::SERVICE,
            Some(trust_req),
            Some(0x10),
        )
        .unwrap();
    let open_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while trust_ch.snapshot().state != interconnect_core::sdk::ChannelState::Open {
        assert!(
            std::time::Instant::now() < open_deadline,
            "MiTrustService 通道未在时限内完成 WLAN 建链"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(trust_ch.is_open());
    // MiTrustService 仅受理开通并消费状态查询，不得回环或伪造证明响应。
    assert!(reply_rx.recv_timeout(Duration::from_millis(250)).is_err());

    // 确认整个过程保持类型 4 证书且未触发任何 Wi-Fi P2P 入组。
    let snapshot = runtime.sdk_host.snapshot();
    assert_eq!(snapshot.local_device.device_type, 4);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));

    phone_engine.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn type4_lan_p2p_cast_intercept_triggers_reverse_wlan_takeover_with_debounce() {
    use crate::services::mirror::protocol::{
        screen_action, MirrorCastMessage, MIRROR_CAST_FULL_SERVICE_NAME,
    };
    use interconnect_core::sdk::{
        ChannelContext, ChannelProfile, RpcChannelHandler, ServiceSpec, TrustPolicy,
        WlanChannelProfile,
    };
    use std::sync::mpsc;

    struct CastCollector {
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl RpcChannelHandler for CastCollector {
        fn on_message(&self, _ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
            let _ = self.tx.send(payload.to_vec());
            Ok(Vec::new())
        }
    }

    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_cross_device_flow_enabled(true).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    runtime
        .set_transfer_preferences(
            DeviceMode::XiaomiPc,
            TransferPreferences {
                prefer_lan: true,
                prevent_wifi_switch: true,
                allow_cross_network: false,
            },
        )
        .unwrap();
    runtime.start_unified_service().unwrap();
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();

    let phone_root = fixture.root.join("phone-cast-takeover");
    let (phone_profile, phone_identity) = fixture.authority.identity_with_device_type(ACCOUNT, 1);
    phone_profile
        .save(&BootstrapPaths::for_data_dir(&phone_root).profile)
        .unwrap();
    let phone_id = ShortDeviceId::from_cert_did(&phone_identity.did).unwrap();
    let phone_host = Arc::new(Phone(
        HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: phone_profile.did().into(),
                device_name: "示例手机".into(),
                device_type: 1,
                local_ble_short_id: phone_id,
                model_name: "示例型号".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: Some(AccountIdentity {
                user_id: ACCOUNT.into(),
                account_hash: account_hash_for_uid(ACCOUNT),
            }),
        },
        phone_identity,
    ));
    let mut phone_config = EngineConfig::new(phone_root);
    phone_config.network.discovery_enabled = false;
    phone_config.network.bind_port = 0;
    let phone_services = Arc::new(ServiceRegistry::default());
    let (cast_tx, cast_rx) = mpsc::channel();
    phone_services
        .register_rpc(
            ServiceSpec {
                canonical_name: MIRROR_CAST_FULL_SERVICE_NAME.into(),
                aliases: vec!["cast".into()],
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::Authenticated,
                    medium_policy: interconnect_core::sdk::MediumPolicy::Any,
                    idle_timeout: Duration::from_secs(60),
                },
                mdns_extensions: Vec::new(),
            },
            Arc::new(CastCollector { tx: cast_tx }),
        )
        .unwrap();
    phone_services
        .set_wlan_profile(
            MIRROR_CAST_FULL_SERVICE_NAME,
            WlanChannelProfile {
                allowed_wire_trust_levels: vec![0x10, 0x30],
                default_wire_trust: 0x30,
                compatible_socket_response: true,
                allow_unwrapped_rpc: true,
                ..Default::default()
            },
        )
        .unwrap();
    let phone_engine = InterconnectEngine::with_registry(
        phone_config,
        phone_host.clone(),
        phone_host,
        DriverSet::default(),
        phone_services,
        Arc::new(RoutePolicy::default()),
    )
    .unwrap();
    phone_engine.start().unwrap();
    connect(&phone_engine, &runtime.engine, pc_id);

    let peer_identity = runtime
        .engine
        .snapshot()
        .message_center_peers
        .into_iter()
        .find(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == phone_id)
        .expect("应存在已认证手机 WLAN 会话")
        .peer;

    // 连续触发两次同网拦截接管：第二次应命中活跃会话与防抖门禁，不重复打断首轮接管。
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity.clone());
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity.clone());

    let first_packet = cast_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("桌面端应在同网拦截后反向经 WLAN 发送 OPEN_MIRROR_SCREEN");
    let decoded = MirrorCastMessage::decode_all(&first_packet).unwrap();
    assert!(
        decoded.iter().any(|msg| matches!(
            msg,
            MirrorCastMessage::ScreenAction(action)
                if action.action == screen_action::OPEN_MIRROR_SCREEN
        )),
        "首帧应包含 OPEN_MIRROR_SCREEN，实际: {decoded:?}"
    );
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));

    // 停止本轮接管并放开同网 P2P 切网后，不应再触发反向 WLAN 接管。
    runtime.plugin_host.cast.stop_device(&phone_id.to_string());
    runtime
        .set_transfer_preferences(
            DeviceMode::XiaomiPc,
            TransferPreferences {
                prefer_lan: false,
                prevent_wifi_switch: false,
                allow_cross_network: true,
            },
        )
        .unwrap();
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity.clone());
    assert!(!runtime
        .plugin_host
        .cast
        .is_device_active(&phone_id.to_string()));

    // 切换到 MacBook 身份后，反向接管同样应直接忽略。
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity);
    assert!(!runtime
        .plugin_host
        .cast
        .is_device_active(&phone_id.to_string()));

    phone_engine.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn type4_lan_p2p_cast_takeover_recovers_after_peer_aborts_first_attempt_during_p2p_retry() {
    use crate::services::mirror::protocol::{
        screen_action, MirrorCastMessage, MIRROR_CAST_FULL_SERVICE_NAME,
    };
    use interconnect_core::sdk::{
        ChannelContext, ChannelProfile, RpcChannelHandler, ServiceSpec, TrustPolicy,
        WlanChannelProfile,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    struct FlakyRetryCastHandler {
        attempts: AtomicUsize,
        tx: mpsc::Sender<(usize, Vec<u8>)>,
    }

    impl RpcChannelHandler for FlakyRetryCastHandler {
        fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
            let decoded = MirrorCastMessage::decode_all(payload).unwrap_or_default();
            let has_open_screen = decoded.iter().any(|msg| {
                matches!(
                    msg,
                    MirrorCastMessage::ScreenAction(action)
                        if action.action == screen_action::OPEN_MIRROR_SCREEN
                )
            });
            if has_open_screen {
                let attempt = self.attempts.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.tx.send((attempt, payload.to_vec()));
                if attempt == 1 {
                    // 模拟手机在第 1 次与第 2 次 P2P 试探之间仍处于 CONNECTING，
                    // 未下发 ON_CREATE 即主动断开第 1 条反向 cast 逻辑路由。
                    ctx.sender.close();
                }
            }
            Ok(Vec::new())
        }
    }

    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.set_cross_device_flow_enabled(true).unwrap();
    runtime.set_mirror_relay_enabled(true).unwrap();
    runtime
        .set_transfer_preferences(
            DeviceMode::XiaomiPc,
            TransferPreferences {
                prefer_lan: true,
                prevent_wifi_switch: true,
                allow_cross_network: false,
            },
        )
        .unwrap();
    runtime.start_unified_service().unwrap();
    let pc_id = ShortDeviceId::from_hex(&pc.device_id_short_hex()).unwrap();

    let phone_root = fixture.root.join("phone-cast-takeover-retry");
    let (phone_profile, phone_identity) = fixture.authority.identity_with_device_type(ACCOUNT, 1);
    phone_profile
        .save(&BootstrapPaths::for_data_dir(&phone_root).profile)
        .unwrap();
    let phone_id = ShortDeviceId::from_cert_did(&phone_identity.did).unwrap();
    let phone_host = Arc::new(Phone(
        HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: phone_profile.did().into(),
                device_name: "示例手机".into(),
                device_type: 1,
                local_ble_short_id: phone_id,
                model_name: "示例型号".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: Some(AccountIdentity {
                user_id: ACCOUNT.into(),
                account_hash: account_hash_for_uid(ACCOUNT),
            }),
        },
        phone_identity,
    ));
    let mut phone_config = EngineConfig::new(phone_root);
    phone_config.network.discovery_enabled = false;
    phone_config.network.bind_port = 0;
    let phone_services = Arc::new(ServiceRegistry::default());
    let (cast_tx, cast_rx) = mpsc::channel();
    phone_services
        .register_rpc(
            ServiceSpec {
                canonical_name: MIRROR_CAST_FULL_SERVICE_NAME.into(),
                aliases: vec!["cast".into()],
                capability_mask: 0,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::Authenticated,
                    medium_policy: interconnect_core::sdk::MediumPolicy::Any,
                    idle_timeout: Duration::from_secs(60),
                },
                mdns_extensions: Vec::new(),
            },
            Arc::new(FlakyRetryCastHandler {
                attempts: AtomicUsize::new(0),
                tx: cast_tx,
            }),
        )
        .unwrap();
    phone_services
        .set_wlan_profile(
            MIRROR_CAST_FULL_SERVICE_NAME,
            WlanChannelProfile {
                allowed_wire_trust_levels: vec![0x10, 0x30],
                default_wire_trust: 0x30,
                compatible_socket_response: true,
                allow_unwrapped_rpc: true,
                ..Default::default()
            },
        )
        .unwrap();
    let phone_engine = InterconnectEngine::with_registry(
        phone_config,
        phone_host.clone(),
        phone_host,
        DriverSet::default(),
        phone_services,
        Arc::new(RoutePolicy::default()),
    )
    .unwrap();
    phone_engine.start().unwrap();
    connect(&phone_engine, &runtime.engine, pc_id);

    let peer_identity = runtime
        .engine
        .snapshot()
        .message_center_peers
        .into_iter()
        .find(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == phone_id)
        .expect("应存在已认证手机 WLAN 会话")
        .peer;

    // 1. 第 1 次同网 52020 拦截触发反向接管，手机拆掉首条反向通道。
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity.clone());
    let (first_attempt, _) = cast_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首轮反向接管应经 WLAN 发出 OPEN_MIRROR_SCREEN");
    assert_eq!(first_attempt, 1);

    // 2. 250ms 后（远小于原 2.5s 前沿防抖窗口）模拟手机发出第 2 次 conn_type=32 并被回复 52020。
    std::thread::sleep(Duration::from_millis(250));
    runtime.takeover_lan_mirror_cast_after_p2p_intercept(peer_identity);

    // 3. 桌面端不得吞掉第 2 次拦截，应在尾随静默后建立新 WLAN cast 通道重发 OPEN_MIRROR_SCREEN。
    let (second_attempt, second_packet) = cast_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|err| {
            panic!(
                "首轮被对端拆链后，第 2 次同网 52020 拦截必须触发第 2 轮反向 WLAN 接管: {err}; cast_state={:?}; last_error={:?}; live_lease={}",
                runtime.plugin_host.cast.current_state_for(&phone_id.to_string()),
                runtime.last_error.lock().clone(),
                runtime.plugin_host.mirror_cast.has_live_signaling_lease_for(&phone_id.to_string()),
            )
        });
    assert_eq!(second_attempt, 2);
    let decoded = MirrorCastMessage::decode_all(&second_packet).unwrap();
    assert!(
        decoded.iter().any(|msg| matches!(
            msg,
            MirrorCastMessage::ScreenAction(action)
                if action.action == screen_action::OPEN_MIRROR_SCREEN
        )),
        "第 2 轮首帧应包含 OPEN_MIRROR_SCREEN，实际: {decoded:?}"
    );
    assert!(
        cast_rx.recv_timeout(Duration::from_millis(700)).is_err(),
        "第 2 轮通道保持打开期间不应重复发出第 3 次 OPEN_MIRROR_SCREEN"
    );
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));

    runtime.plugin_host.cast.stop_device(&phone_id.to_string());
    phone_engine.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn lan_only_mode_blocks_p2p_and_ble_fallback_for_xiaomi_pc_outbound() {
    use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly)
        .unwrap();
    runtime.start_unified_service().unwrap();

    let (_, _, phone_id, _) = phone(&fixture);
    let id = phone_id.to_string();
    let discovery = runtime.engine.discovery().unwrap();
    let mut data = build_fcc0_service_data(
        phone_id.to_bytes(),
        account_hash_for_uid(ACCOUNT),
        "示例手机",
        &[],
    );
    data[2] = 1;
    let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    discovery.record_ble_device(DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap());

    let path = fixture.root.join("lan-only.bin");
    std::fs::write(&path, b"fixture-lan-only").unwrap();
    let meta = FileTransferEngine::prepare_outbound_meta(&path, "fixture-lan-only").unwrap();
    let err = runtime.send_mishare_to_device(&path, &meta, &id, None).unwrap_err();
    assert!(err.to_string().contains("仅使用局域网"), "{err:#}");
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));

    runtime.shutdown_daemon_runtime();
}
