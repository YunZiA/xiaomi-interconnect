use super::*;
use crate::{
    identity::{
        account::ServiceToken,
        bootstrap::BootstrapPaths,
        cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity},
        profile::{account_hash_for_uid, LinuxDeviceProfile, HardwareDescriptor},
    },
    sdk::{
        host_adapter::{
            AccountIdentity, LocalCapabilities, LocalDeviceDescriptor, LocalInterfaceInfo,
            LocalNetworkIdentity,
        },
        ChannelContext, ChannelProfile, ChannelSender, MediumPolicy, TrustPolicy,
    },
};
use std::sync::mpsc;
use std::time::Duration;

pub(super) struct TestHost(pub(super) HostSnapshot);

impl HostAdapter for TestHost {
    fn snapshot(&self) -> HostSnapshot {
        self.0.clone()
    }
    fn hardware_descriptor(&self) -> HardwareDescriptor {
        ["fixture", "fixture", "fixture", "fixture"]
            .map(String::from)
            .into()
    }
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
        Vec::new()
    }
    fn local_network_identity(&self) -> LocalNetworkIdentity {
        LocalNetworkIdentity::default()
    }
}

#[test]
fn startup_host_callback_does_not_hold_lifecycle_lock() {
    struct BlockingHost {
        inner: TestHost,
        block: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }
    impl HostAdapter for BlockingHost {
        fn snapshot(&self) -> HostSnapshot {
            if let Some((entered, release)) = self.block.lock().unwrap().take() {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            self.inner.snapshot()
        }
        fn hardware_descriptor(&self) -> HardwareDescriptor { self.inner.hardware_descriptor() }
        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { Vec::new() }
        fn local_network_identity(&self) -> LocalNetworkIdentity { LocalNetworkIdentity::default() }
    }
    let authority = TestAuthority::new();
    let (_, identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-start-fixture-{}", uuid::Uuid::new_v4()));
    let host = Arc::new(BlockingHost {
        inner: TestHost(HostSnapshot {
            revision: 1, identity_revision: 1, account: None,
            local_device: LocalDeviceDescriptor {
                device_id: "fixture-device".into(), device_name: "测试设备".into(), device_type: 4,
                local_ble_short_id: ShortDeviceId::from_bytes([1, 2, 3, 4]), model_name: "fixture".into(),
                capabilities: LocalCapabilities { business_services: Vec::new(), mdns_extensions: Vec::new() },
            },
        }),
        block: Mutex::new(None),
    });
    let mut config = EngineConfig::new(root);
    config.network.discovery_enabled = false;
    let engine = Arc::new(InterconnectEngine::new(config, host.clone(), Arc::new(TestIdentity(identity)), DriverSet::default()).unwrap());
    let (entered, entered_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *host.block.lock().unwrap() = Some((entered, release_rx));
    let starter = engine.clone();
    let task = std::thread::spawn(move || starter.start());
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let observer = engine.clone();
    let (observed, observed_rx) = mpsc::channel();
    let observation = std::thread::spawn(move || {
        let state = observer.snapshot().state;
        observer.request_stop();
        let _ = observed.send(state);
    });
    let state = observed_rx.recv_timeout(Duration::from_secs(1));
    release.send(()).unwrap();
    observation.join().unwrap();
    assert_eq!(state.unwrap(), EngineState::Starting);
    assert_eq!(task.join().unwrap().unwrap_err().code(), SdkErrorCode::Cancelled);
    assert_eq!(engine.snapshot().state, EngineState::Stopped);
    engine.start().unwrap();
    engine.stop().unwrap();
}

#[test]
fn startup_worker_exits_when_gate_is_closed_or_stop_is_signalled() {
    for signal_stop in [true, false] {
        let stop = StopToken::default();
        let (gate, ready) = tokio::sync::watch::channel(false);
        let (done, result) = mpsc::channel();
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || { let _ = done.send(wait_for_start(ready, &worker_stop)); });
        let mut gate = Some(gate);
        if signal_stop { stop.signal_stop(); } else { drop(gate.take()); }
        assert!(!result.recv_timeout(Duration::from_secs(1)).unwrap());
        worker.join().unwrap();
    }
}

pub(super) struct TestIdentity(pub(super) DeviceIdentity);

impl IdentityProvider for TestIdentity {
    fn enrolled_identity(&self, account: &AccountIdentity) -> Result<DeviceIdentity> {
        ensure!(account.user_id == self.0.uid, "测试账号不匹配");
        Ok(self.0.clone())
    }
    fn enrollment_credential(&self, _: &AccountIdentity) -> Result<ServiceToken> {
        anyhow::bail!("本地证书测试不访问云服务")
    }
}

struct TestRpc {
    messages: mpsc::Sender<Vec<u8>>,
    senders: mpsc::Sender<ChannelSender>,
    respond: bool,
}

impl RpcChannelHandler for TestRpc {
    fn on_open(&self, ctx: &ChannelContext) {
        self.senders.send(ctx.sender.clone()).unwrap();
        if self.respond {
            ctx.sender.send(b"fixture-active-message".to_vec()).unwrap();
        }
    }
    fn on_message(&self, _: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        self.messages.send(payload.to_vec())?;
        Ok(if self.respond {
            vec![b"fixture-response".to_vec()]
        } else {
            Vec::new()
        })
    }
}

fn create_engine(
    root: std::path::PathBuf,
    profile: LinuxDeviceProfile,
    identity: DeviceIdentity,
    name: &str,
    respond: bool,
) -> (
    InterconnectEngine,
    mpsc::Receiver<Vec<u8>>,
    mpsc::Receiver<ChannelSender>,
) {
    profile
        .save(&BootstrapPaths::for_data_dir(&root).profile)
        .unwrap();
    let snapshot = HostSnapshot {
        revision: 1,
        identity_revision: 1,
        local_device: LocalDeviceDescriptor {
            device_id: profile.did().into(),
            device_name: name.into(),
            device_type: identity.device_type,
            local_ble_short_id: ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap(),
            model_name: "测试设备".into(),
            capabilities: LocalCapabilities {
                business_services: Vec::new(),
                mdns_extensions: Vec::new(),
            },
        },
        account: Some(AccountIdentity {
            user_id: identity.uid.clone(),
            account_hash: account_hash_for_uid(&identity.uid),
        }),
    };
    let mut config = EngineConfig::new(root);
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(100);
    let engine = InterconnectEngine::new(
        config,
        Arc::new(TestHost(snapshot)),
        Arc::new(TestIdentity(identity)),
        DriverSet::default(),
    )
    .unwrap();
    let (messages, recv) = mpsc::channel();
    let (senders, send_recv) = mpsc::channel();
    engine
        .register_rpc(
            ServiceSpec {
                canonical_name: "fixture.service:authenticated_rpc".into(),
                aliases: vec!["authenticated_rpc".into()],
                capability_mask: 1,
                profile: ChannelProfile {
                    trust_policy: TrustPolicy::SameAccount,
                    medium_policy: MediumPolicy::WlanOnly,
                    idle_timeout: Duration::from_secs(30),
                },
                mdns_extensions: Vec::new(),
            },
            Arc::new(TestRpc {
                messages,
                senders,
                respond,
            }),
        )
        .unwrap();
    (engine, recv, send_recv)
}

fn wait_authenticated(events: &mpsc::Receiver<EngineEvent>) -> PeerIdentity {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("认证等待超时");
        if let EngineEvent::PeerAuthenticated { peer } = events.recv_timeout(remaining).unwrap() {
            return peer;
        }
    }
}

fn wait_wlan_ready(events: &mpsc::Receiver<EngineEvent>) -> PeerIdentity {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now()).expect("WLAN MessageCenter 就绪等待超时");
        if let EngineEvent::MessageCenterReady { peer, medium: MediumKind::Wlan } = events.recv_timeout(remaining).unwrap() {
            return peer;
        }
    }
}

/// 使用仅编译在测试中的证书颁发机构，复用生产物理同步、证书认证和真实加密逻辑通道。
#[test]
fn two_engines_use_certificate_authentication_and_registered_rpc() {
    let authority = TestAuthority::new();
    let (left_profile, left_identity) = authority.identity("fixture-account");
    let (right_profile, right_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-engines-{}", uuid::Uuid::new_v4()));
    let (left, left_rx, left_senders) = create_engine(
        root.join("left"),
        left_profile,
        left_identity,
        "fixture-left",
        false,
    );
    let (right, right_rx, _right_senders) = create_engine(
        root.join("right"),
        right_profile,
        right_identity,
        "fixture-right",
        true,
    );
    let overflowed_events = left.subscribe(1);
    let left_events = left.subscribe(64);
    let right_events = right.subscribe(64);
    left.start().unwrap();
    right.start().unwrap();
    let endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    let connection = left.connect_endpoint(endpoint).unwrap();
    let ready = connection.wait_ready(Duration::from_secs(15));
    assert_eq!(ready.state, crate::sdk::ConnectionTaskState::Ready);
    let peer = ready.peer.unwrap();
    assert!(left.snapshot().message_center_peers.iter().any(|p| {
        p.medium == MediumKind::Wlan && p.peer.cert_did == peer.cert_did
    }));
    let right_peer = wait_wlan_ready(&left_events);
    assert_eq!(peer.cert_did, right_peer.cert_did);
    let left_peer = wait_wlan_ready(&right_events);
    assert_ne!(left_peer.cert_did, right_peer.cert_did);
    let (lease, delivery) = left.send_or_open_tracked(
        right_peer.short_id,
        "authenticated_rpc",
        b"fixture-request".to_vec(),
        None,
    )
    .unwrap();
    let sender = left_senders.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(lease.wait_open(Duration::from_secs(10)).state, crate::sdk::ChannelState::Open);
    assert_eq!(delivery.wait_terminal(Duration::from_secs(10)).state, crate::sdk::DeliveryState::Submitted);
    assert_eq!(overflowed_events.try_iter().count(), 1);
    assert_eq!(
        right_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        b"fixture-request"
    );
    let messages = [
        left_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        left_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
    ];
    assert!(messages.contains(&b"fixture-active-message".to_vec()));
    assert!(messages.contains(&b"fixture-response".to_vec()));
    let d2d_path = BootstrapPaths::for_data_dir(&root.join("left")).d2d_keys;
    let saved_key =
        crate::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&d2d_path, &right_peer.cert_did)
            .unwrap();
    left.stop().unwrap();
    assert!(!sender.is_open());
    assert_eq!(connection.snapshot().state, crate::sdk::ConnectionTaskState::Closed);
    assert_eq!(right.snapshot().state, EngineState::Running);
    right.stop().unwrap();
    left.start().unwrap();
    right.start().unwrap();
    let endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    let local = SocketAddr::from(([127, 0, 0, 1], left.snapshot().wlan_endpoint.unwrap().port()));
    assert_eq!(
        left.connect_endpoint(local).err().unwrap().code(),
        SdkErrorCode::InvalidArgument
    );
    left.connect_expected_endpoints([local, endpoint], Some(right_peer.short_id))
        .unwrap();
    assert_eq!(
        wait_wlan_ready(&left_events).cert_did,
        right_peer.cert_did
    );
    assert_eq!(
        wait_wlan_ready(&right_events).cert_did,
        left_peer.cert_did
    );
    // 快速重连必须实际复用原 D2D 凭据，完整证书回退会生成新密钥。
    assert_eq!(
        crate::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&d2d_path, &right_peer.cert_did),
        Some(saved_key)
    );
    left.send_or_open(
        right_peer.short_id,
        "authenticated_rpc",
        b"fixture-reconnected".to_vec(),
    )
    .unwrap();
    let replacement = left_senders.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(
        right_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        b"fixture-reconnected"
    );
    assert!(replacement.is_open());
    assert!(!sender.is_open());
    left.stop().unwrap();
    right.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

struct TestTopic(mpsc::Sender<crate::message_center::TopicEnvelope>);

impl crate::message_center::TopicHandler for TestTopic {
    fn on_payload(
        &self,
        _: &crate::message_center::TopicContext,
        payload: crate::message_center::TopicEnvelope,
    ) -> Result<()> {
        self.0.send(payload)?;
        Ok(())
    }
}

#[test]
fn two_certificate_authenticated_engines_publish_static_and_dynamic_topics() {
    use crate::message_center::TopicKey;
    let authority = TestAuthority::new();
    let (left_profile, left_identity) = authority.identity("fixture-account");
    let (right_profile, right_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-topics-{}", uuid::Uuid::new_v4()));
    let (left, _, _) = create_engine(
        root.join("left"),
        left_profile,
        left_identity,
        "fixture-left",
        false,
    );
    let (right, _, _) = create_engine(
        root.join("right"),
        right_profile,
        right_identity,
        "fixture-right",
        false,
    );
    let static_key = TopicKey::Static(42);
    let dynamic_key = TopicKey::Dynamic("fixture-topic".into());
    let (left_topic_tx, left_topic_rx) = mpsc::channel();
    let (right_topic_tx, right_topic_rx) = mpsc::channel();
    for key in [static_key.clone(), dynamic_key.clone()] {
        left.register_topic(key.clone(), Arc::new(TestTopic(left_topic_tx.clone())))
            .unwrap();
        right
            .register_topic(key, Arc::new(TestTopic(right_topic_tx.clone())))
            .unwrap();
    }
    let left_events = left.subscribe(64);
    let right_events = right.subscribe(64);
    left.start().unwrap();
    right.start().unwrap();
    let endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    left.connect_endpoint(endpoint).unwrap();
    let right_peer = wait_wlan_ready(&left_events);
    let left_peer = wait_wlan_ready(&right_events);
    left.publish_topic(
        right_peer.short_id,
        static_key.clone(),
        vec![1, 2],
        b"fixture-static".to_vec(),
    )
    .unwrap();
    right
        .publish_topic(
            left_peer.short_id,
            dynamic_key.clone(),
            Vec::new(),
            b"fixture-dynamic".to_vec(),
        )
        .unwrap();
    let received = right_topic_rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    assert_eq!(received.key, static_key);
    assert_eq!(received.sequence, 0);
    assert_eq!(received.base_data, [1, 2]);
    assert_eq!(received.extend_data, b"fixture-static");
    let received = left_topic_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(received.key, dynamic_key);
    assert_eq!(received.sequence, 0);
    assert_eq!(received.extend_data, b"fixture-dynamic");
    right.set_topic_enabled(&dynamic_key, false).unwrap();
    assert!(right
        .publish_topic(
            left_peer.short_id,
            dynamic_key,
            Vec::new(),
            b"disabled".to_vec()
        )
        .is_err());
    left.stop().unwrap();
    right.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

struct TestStream {
    sent: Vec<u8>,
    completed: mpsc::Sender<Vec<u8>>,
}

impl crate::sdk::StreamChannelHandler for TestStream {
    fn on_stream(
        &self,
        ctx: crate::sdk::StreamContext,
        mut stream: crate::sdk::EncryptedChannelStream<'_>,
    ) -> Result<()> {
        use crate::channel_rpc::{
            parse_packet_file_metadata, wrap_file_stream_state, wrap_packet_file_metadata,
        };
        let timeout = Duration::from_secs(10);
        assert_eq!(ctx.trust, AuthenticatedTrust::SameAccount);
        assert_eq!(
            ctx.authenticated_account.as_deref(),
            Some("fixture-account")
        );
        match ctx.direction {
            ChannelDirection::Outbound => {
                stream.send_packet(&wrap_packet_file_metadata(
                    self.sent.len(),
                    "application/octet-stream",
                    "fixture.bin",
                )?)?;
                let control = stream.receive_packet(timeout)?;
                let count = stream.send_from_reader(
                    &mut std::io::Cursor::new(&self.sent),
                    self.sent.len(),
                    &control,
                    timeout,
                    |_, _| true,
                )?;
                ensure!(count == self.sent.len(), "发送数据不完整");
                self.completed.send(self.sent.clone())?;
            }
            ChannelDirection::Inbound => {
                let metadata = parse_packet_file_metadata(&stream.receive_packet(timeout)?)?;
                stream.send_packet(&wrap_file_stream_state(metadata.packet_id, 2, 0xffff))?;
                let mut received = Vec::new();
                stream.receive_to_writer(
                    metadata.packet_id,
                    metadata.content_len,
                    &mut received,
                    |_, _| true,
                )?;
                self.completed.send(received)?;
            }
        }
        Ok(())
    }
}

#[test]
fn two_certificate_authenticated_engines_transfer_multiblock_stream() {
    let authority = TestAuthority::new();
    let (left_profile, left_identity) = authority.identity("fixture-account");
    let (right_profile, right_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-stream-{}", uuid::Uuid::new_v4()));
    let (left, _, _) = create_engine(
        root.join("left"),
        left_profile,
        left_identity,
        "fixture-left",
        false,
    );
    let (right, _, _) = create_engine(
        root.join("right"),
        right_profile,
        right_identity,
        "fixture-right",
        false,
    );
    let payload: Vec<u8> = (0..150_000u32).map(|value| (value % 251) as u8).collect();
    let spec = ServiceSpec {
        canonical_name: "fixture.service:stream".into(),
        aliases: vec!["stream".into()],
        capability_mask: 2,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(30),
        },
        mdns_extensions: Vec::new(),
    };
    let (left_tx, left_rx) = mpsc::channel();
    let (right_tx, right_rx) = mpsc::channel();
    left.register_stream(
        spec.clone(),
        Arc::new(TestStream {
            sent: payload.clone(),
            completed: left_tx,
        }),
    )
    .unwrap();
    right
        .register_stream(
            spec,
            Arc::new(TestStream {
                sent: Vec::new(),
                completed: right_tx,
            }),
        )
        .unwrap();
    let left_events = left.subscribe(64);
    let right_events = right.subscribe(64);
    left.start().unwrap();
    right.start().unwrap();
    let endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    left.connect_endpoint(endpoint).unwrap();
    let right_peer = wait_wlan_ready(&left_events);
    let _left_peer = wait_wlan_ready(&right_events);
    assert!(left
        .send_or_open(right_peer.short_id, "stream", vec![1])
        .is_err());
    assert!(left
        .open_stream_channel(right_peer.short_id, "authenticated_rpc")
        .is_err());
    let handle = left
        .open_stream_channel(right_peer.short_id, "stream")
        .unwrap();
    assert!(left
        .open_stream_channel(right_peer.short_id, "stream")
        .is_err());
    assert_eq!(
        right_rx.recv_timeout(Duration::from_secs(15)).unwrap(),
        payload
    );
    assert_eq!(
        left_rx.recv_timeout(Duration::from_secs(15)).unwrap(),
        payload
    );
    left.stop().unwrap();
    assert!(!handle.is_open());
    right.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn simultaneous_inbound_and_outbound_authentication_does_not_hold_store_lock() {
    let authority = TestAuthority::new();
    let (left_profile, left_identity) = authority.identity("fixture-account");
    let (right_profile, right_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-bidirectional-{}", uuid::Uuid::new_v4()));
    let (left, _, _) = create_engine(
        root.join("left"),
        left_profile,
        left_identity,
        "fixture-left",
        false,
    );
    let (right, _, _) = create_engine(
        root.join("right"),
        right_profile,
        right_identity,
        "fixture-right",
        false,
    );
    let left_events = left.subscribe(64);
    let right_events = right.subscribe(64);
    left.start().unwrap();
    right.start().unwrap();
    let left_endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        left.snapshot().wlan_endpoint.unwrap().port(),
    ));
    let right_endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    left.connect_endpoint(right_endpoint).unwrap();
    right.connect_endpoint(left_endpoint).unwrap();
    let first = wait_authenticated(&left_events);
    assert_eq!(wait_authenticated(&left_events).cert_did, first.cert_did);
    let first = wait_authenticated(&right_events);
    assert_eq!(wait_authenticated(&right_events).cert_did, first.cert_did);
    left.stop().unwrap();
    right.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn discovered_wlan_candidates_skip_own_interfaces_but_keep_remote_on_same_port() {
    let bound = Some(SocketAddr::from(([0, 0, 0, 0], 4242)));
    let local = SocketAddr::from(([192, 0, 2, 1], 4242));
    let phone = SocketAddr::from(([192, 0, 2, 2], 4242));
    let interfaces = || vec![LocalInterfaceInfo {
        name: "fixture".into(),
        address: [192, 0, 2, 1].into(),
        netmask: [255, 255, 255, 0].into(),
        running: true,
        point_to_point: false,
    }];
    assert_eq!(first_remote_wlan_endpoint([local, phone], bound, interfaces).unwrap(), phone);
    assert_eq!(first_remote_wlan_endpoint([local], bound, interfaces).unwrap_err().code(), SdkErrorCode::InvalidArgument);
    assert_eq!(first_remote_wlan_endpoint([], bound, interfaces).unwrap_err().code(), SdkErrorCode::NotFound);
}

struct ChangingHost(Mutex<HostSnapshot>);

impl HostAdapter for ChangingHost {
    fn snapshot(&self) -> HostSnapshot {
        self.0.lock().unwrap().clone()
    }
    fn hardware_descriptor(&self) -> HardwareDescriptor {
        ["fixture", "fixture", "fixture", "fixture"]
            .map(String::from)
            .into()
    }
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
        Vec::new()
    }
    fn local_network_identity(&self) -> LocalNetworkIdentity {
        LocalNetworkIdentity::default()
    }
}

#[test]
fn host_identity_revision_invalidates_generation_but_name_change_does_not() {
    let authority = TestAuthority::new();
    let (profile, identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-revision-{}", uuid::Uuid::new_v4()));
    profile
        .save(&BootstrapPaths::for_data_dir(&root).profile)
        .unwrap();
    let host = Arc::new(ChangingHost(Mutex::new(HostSnapshot {
        revision: 1,
        identity_revision: 1,
        local_device: LocalDeviceDescriptor {
            device_id: profile.did().into(),
            device_name: "fixture-name".into(),
            device_type: identity.device_type,
            local_ble_short_id: ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap(),
            model_name: "fixture-model".into(),
            capabilities: LocalCapabilities {
                business_services: Vec::new(),
                mdns_extensions: Vec::new(),
            },
        },
        account: None,
    })));
    let mut config = EngineConfig::new(root.clone());
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(50);
    let engine = InterconnectEngine::new(
        config,
        host.clone(),
        Arc::new(TestIdentity(identity.clone())),
        DriverSet::default(),
    )
    .unwrap();
    engine.start().unwrap();
    let initial_generation = engine.snapshot().generation;
    let old_sessions = engine.current_sessions().unwrap();
    assert!(engine.snapshot().wlan_endpoint.is_none());
    {
        let mut snapshot = host.0.lock().unwrap();
        snapshot.revision += 1;
        snapshot.local_device.device_name = "fixture-renamed".into();
    }
    engine.notify_host_changed().unwrap();
    assert_eq!(engine.snapshot().generation, initial_generation);
    assert!(old_sessions.is_active());
    {
        let mut snapshot = host.0.lock().unwrap();
        snapshot.revision += 1;
        snapshot.identity_revision += 1;
        snapshot.account = Some(AccountIdentity {
            user_id: identity.uid.clone(),
            account_hash: account_hash_for_uid(&identity.uid),
        });
    }
    engine.notify_host_changed().unwrap();
    assert!(!old_sessions.is_active());
    engine.stop().unwrap();
    engine.start().unwrap();
    assert!(engine.snapshot().wlan_endpoint.is_some());
    assert_ne!(engine.snapshot().generation, initial_generation);
    let account_sessions = engine.current_sessions().unwrap();
    {
        let mut snapshot = host.0.lock().unwrap();
        snapshot.revision += 1;
        snapshot.identity_revision += 1;
        snapshot.local_device.device_type = 2;
    }
    engine.notify_host_changed().unwrap();
    assert!(!account_sessions.is_active());
    engine.stop().unwrap();
    engine.start().unwrap();
    let old = engine.current_sessions().unwrap();
    {
        let mut snapshot = host.0.lock().unwrap();
        snapshot.revision += 1;
        snapshot.account = None;
        // 违反身份版本契约的宿主变更也必须使旧会话失效。
    }
    assert!(engine.notify_host_changed().is_err());
    assert!(!old.is_active());
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

struct StopOnMessage {
    engine: std::sync::Weak<InterconnectEngine>,
    outcome: mpsc::Sender<bool>,
}

impl RpcChannelHandler for StopOnMessage {
    fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("测试引擎已释放"))?;
        engine.request_stop();
        // 工作线程只能请求停止，不能阻塞等待自身退出。
        self.outcome.send(engine.stop().is_err())?;
        Ok(Vec::new())
    }
}

#[test]
fn authenticated_handler_can_request_stop_without_joining_itself() {
    let authority = TestAuthority::new();
    let (left_profile, left_identity) = authority.identity("fixture-account");
    let (right_profile, right_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-handler-stop-{}", uuid::Uuid::new_v4()));
    let (left, _, _) = create_engine(
        root.join("left"),
        left_profile,
        left_identity,
        "fixture-left",
        false,
    );
    let (right, _, _) = create_engine(
        root.join("right"),
        right_profile,
        right_identity,
        "fixture-right",
        false,
    );
    let right = Arc::new(right);
    let spec = ServiceSpec {
        canonical_name: "fixture.service:stop".into(),
        aliases: vec!["stop".into()],
        capability_mask: 0,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::SameAccount,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(30),
        },
        mdns_extensions: Vec::new(),
    };
    let (messages, _rx) = mpsc::channel();
    let (senders, _sender_rx) = mpsc::channel();
    left.register_rpc(
        spec.clone(),
        Arc::new(TestRpc {
            messages,
            senders,
            respond: false,
        }),
    )
    .unwrap();
    let (outcome, outcome_rx) = mpsc::channel();
    right
        .register_rpc(
            spec,
            Arc::new(StopOnMessage {
                engine: Arc::downgrade(&right),
                outcome,
            }),
        )
        .unwrap();
    let events = left.subscribe(32);
    left.start().unwrap();
    right.start().unwrap();
    let endpoint = SocketAddr::from((
        [127, 0, 0, 1],
        right.snapshot().wlan_endpoint.unwrap().port(),
    ));
    left.connect_endpoint(endpoint).unwrap();
    let peer = wait_wlan_ready(&events);
    left.send_or_open(peer.short_id, "stop", vec![1]).unwrap();
    assert!(outcome_rx.recv_timeout(Duration::from_secs(10)).unwrap());
    right.stop().unwrap();
    assert_eq!(right.snapshot().state, EngineState::Stopped);
    assert_eq!(left.snapshot().state, EngineState::Running);
    left.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn shutdown_timeout_does_not_allow_old_workers_to_overlap_restart() {
    let authority = TestAuthority::new();
    let (profile, identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-stop-timeout-{}", uuid::Uuid::new_v4()));
    let (mut engine, _, _) =
        create_engine(root.clone(), profile, identity, "fixture-device", false);
    Arc::get_mut(&mut engine.inner)
        .unwrap()
        .config
        .shutdown_timeout = Duration::from_millis(100);
    engine.start().unwrap();
    let generation = engine.snapshot().generation;
    let (release, wait) = mpsc::channel();
    engine
        .inner
        .spawn_worker(generation, "fixture-slow-worker", move || {
            let _ = wait.recv();
        })
        .unwrap();
    assert_eq!(engine.stop().unwrap_err().code(), SdkErrorCode::Timeout);
    assert_eq!(engine.snapshot().state, EngineState::Stopping);
    assert_eq!(engine.start().unwrap_err().code(), SdkErrorCode::InvalidState);
    release.send(()).unwrap();
    engine.stop().unwrap();
    engine.start().unwrap();
    assert_ne!(engine.snapshot().generation, generation);
    // 测试监听周期为 100ms，旧代次任务不再占用新代次。
    engine.request_stop();
    let deadline = Instant::now() + Duration::from_secs(2);
    while engine.snapshot().state == EngineState::Stopping && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(engine.snapshot().state, EngineState::Stopped);
    let _ = std::fs::remove_dir_all(root);
}

mod mock_ble {
    use super::*;
    use crate::{
        ble_proto::XiaomiAdvPayloadBuilder,
        driver_api::{
            BleAdapterInfo, BleAddress, BleAddressKind, BleAdvConfig, BleAdvertiseSession,
            BleCapabilities, BleDriver, BleEndpoint, BleEndpointScope, BleScanConfig,
            BleScanSession, BoxFuture, ConnectionAdmission, GattConnection, GattConnector,
            GattPeripheralSession, GattServiceConfig,
        },
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockScanner(Arc<AtomicBool>);
    impl BleScanSession for MockScanner {
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async {
                self.0.store(true, Ordering::Release);
            })
        }
    }

    struct MockDriver {
        scope: BleEndpointScope,
        stopped: Arc<AtomicBool>,
    }

    impl GattConnector for MockDriver {
        fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
            Some(
                self.scope
                    .address_endpoint(address, BleAddressKind::Unknown),
            )
        }
        fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
            self.scope.native_id(endpoint).is_some()
        }
        fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn open<'a>(
            &'a self,
            _: BleEndpoint,
            _: ConnectionAdmission<'a>,
            _: &'a dyn crate::driver_api::BlePeerPolicy,
        ) -> BoxFuture<'a, Result<GattConnection>> {
            Box::pin(async { anyhow::bail!("模拟驱动没有远端 GATT 链路") })
        }
    }

    impl BleDriver for MockDriver {
        fn capabilities(&self) -> BleCapabilities {
            BleCapabilities {
                observe: true,
                connect: true,
                ..Default::default()
            }
        }
        fn local_adapter_info(&self) -> Option<BleAdapterInfo> {
            None
        }
        fn start_scanner(
            &self,
            config: BleScanConfig,
        ) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
            Box::pin(async move {
                self.stopped.store(false, Ordering::Release);
                let address = BleAddress([2, 0, 0, 0, 0, 1]);
                let bytes = XiaomiAdvPayloadBuilder::new(2, [1, 2, 3, 4])
                    .with_device_name("测试手机")
                    .build();
                let advertisement = crate::driver_api::BleScanObservation {
                    address, rssi: Some(-42), endpoint: self.endpoint_for_address(address),
                    manufacturer_data: [(crate::wire::ble_constants::XIAOMI_MANUFACTURER_ID, bytes)].into_iter().collect(),
                    ..Default::default()
                };
                config.observations.send(advertisement).await?;
                let scanner: Box<dyn BleScanSession> = Box::new(MockScanner(self.stopped.clone()));
                Ok(scanner)
            })
        }
        fn start_advertiser(
            &self,
            _: BleAdvConfig,
        ) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
            Box::pin(async { anyhow::bail!("模拟驱动不具备广播能力") })
        }
        fn start_peripheral(
            &self,
            _: GattServiceConfig,
        ) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
            Box::pin(async { anyhow::bail!("模拟驱动不具备外设能力") })
        }
    }

    #[test]
    fn engine_observes_driver_and_invalidates_old_manager_on_stop() {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("fixture-account");
        let short = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
        let host = TestHost(HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: profile.did().into(),
                device_name: "测试电脑".into(),
                device_type: 4,
                local_ble_short_id: short,
                model_name: "测试设备".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: None,
        });
        let root = std::env::temp_dir().join(format!("sdk-ble-fixture-{}", uuid::Uuid::new_v4()));
        let mut config = EngineConfig::new(root);
        config.network.discovery_enabled = false;
        let stopped = Arc::new(AtomicBool::new(false));
        let driver = Arc::new(MockDriver {
            scope: BleEndpointScope::default(),
            stopped: stopped.clone(),
        });
        let engine = InterconnectEngine::new(
            config,
            Arc::new(host),
            Arc::new(TestIdentity(identity)),
            DriverSet {
                ble: Some(driver),
                wifi_p2p: None,
            },
        )
        .unwrap();
        let events = engine.subscribe(16);
        engine.start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("等待模拟设备发现超时");
            if let EngineEvent::PeerDiscovered { device_id } =
                events.recv_timeout(remaining).unwrap()
            {
                assert_eq!(device_id, "01020304");
                break;
            }
        }
        assert!(engine
            .snapshot()
            .peers
            .iter()
            .any(|peer| peer.device_id == "01020304"));
        let old = engine.ble_sessions().unwrap();
        assert!(old.is_active());
        engine.stop().unwrap();
        assert!(stopped.load(Ordering::Acquire));
        assert!(!old.is_active());
        engine.start().unwrap();
        let new = engine.ble_sessions().unwrap();
        assert!(new.is_active());
        assert!(!old.is_active());
        engine.stop().unwrap();
    }

    #[test]
    fn occupied_wlan_port_preserves_ble_generation_without_advertising_a_listener() {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-degraded-fixture-{}", uuid::Uuid::new_v4()));
        profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
        let blocker = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let mut config = EngineConfig::new(root.clone());
        config.network.manage_wlan = true;
        config.network.discovery_enabled = false;
        config.network.bind_port = blocker.local_addr().unwrap().port();
        let host = Arc::new(TestHost(HostSnapshot {
            revision: 1, identity_revision: 1,
            local_device: LocalDeviceDescriptor { device_id: profile.did().into(), device_name: "测试设备".into(), device_type: identity.device_type,
                local_ble_short_id: ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap(), model_name: "fixture".into(),
                capabilities: LocalCapabilities { business_services: Vec::new(), mdns_extensions: Vec::new() } },
            account: Some(AccountIdentity { user_id: identity.uid.clone(), account_hash: account_hash_for_uid(&identity.uid) }),
        }));
        let engine = InterconnectEngine::new(config, host, Arc::new(TestIdentity(identity)), DriverSet {
            ble: Some(Arc::new(MockDriver { scope: BleEndpointScope::default(), stopped: Arc::new(AtomicBool::new(false)) })), wifi_p2p: None,
        }).unwrap();
        engine.start().unwrap();
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.state, EngineState::Running);
        assert!(snapshot.wlan_endpoint.is_none());
        assert!(snapshot.wlan_listener_error.is_some());
        assert!(snapshot.wlan_connect_ready);
        assert!(engine.ble_sessions().is_some());
        let (remote_profile, remote_identity) = authority.identity("fixture-account");
        let (remote, _, _) = create_engine(root.join("peer"), remote_profile, remote_identity, "fixture-peer", false);
        remote.start().unwrap();
        let endpoint = SocketAddr::from(([127, 0, 0, 1], remote.snapshot().wlan_endpoint.unwrap().port()));
        let task = engine.connect_endpoint(endpoint).unwrap();
        assert_eq!(task.wait_ready(Duration::from_secs(15)).state, crate::sdk::ConnectionState::Ready);
        remote.stop().unwrap();
        engine.stop().unwrap();
        drop(blocker);
        engine.start().unwrap();
        assert!(engine.snapshot().wlan_endpoint.is_some());
        engine.stop().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn connect_rejects_local_identity_and_local_listener_without_blocking_peer_loopback() {
        let authority = TestAuthority::new();
        let (left_profile, left_identity) = authority.identity("fixture-account");
        let (right_profile, right_identity) = authority.identity("fixture-account");
        let left_short_id = ShortDeviceId::from_cert_did(&left_identity.did).unwrap();
        let right_short_id = ShortDeviceId::from_cert_did(&right_identity.did).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-no-self-dial-{}", uuid::Uuid::new_v4()));
        let (left, _, _) = create_engine(root.join("left"), left_profile, left_identity, "fixture-left", false);
        let (right, _, _) = create_engine(root.join("right"), right_profile, right_identity, "fixture-right", false);
        left.start().unwrap();
        right.start().unwrap();
        let left_port = left.snapshot().wlan_endpoint.unwrap().port();
        let right_port = right.snapshot().wlan_endpoint.unwrap().port();
        assert_ne!(left_port, right_port);

        // 拨向本机监听地址或本机证书短 ID 必须被直接拒绝。
        let self_ep = SocketAddr::from(([127, 0, 0, 1], left_port));
        assert!(left.connect_verified_endpoint(right_short_id, self_ep).is_err());
        let remote_ep = SocketAddr::from(([127, 0, 0, 1], right_port));
        assert!(left.connect_verified_endpoint(left_short_id, remote_ep).is_err());

        // 同机不同端口的两个独立引擎经 127.0.0.1 互连仍应成功。
        let task = left.connect_verified_endpoint(right_short_id, remote_ep).unwrap();
        assert_eq!(task.wait_ready(Duration::from_secs(15)).state, crate::sdk::ConnectionState::Ready);

        left.stop().unwrap();
        right.stop().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discovered_connect_skips_stale_off_subnet_p2p_endpoint_but_allows_active_subnet() {
        struct DynamicInterfaceHost {
            snapshot: HostSnapshot,
            interfaces: Mutex<Vec<LocalInterfaceInfo>>,
        }
        impl HostAdapter for DynamicInterfaceHost {
            fn snapshot(&self) -> HostSnapshot {
                self.snapshot.clone()
            }
            fn hardware_descriptor(&self) -> HardwareDescriptor {
                ["fixture"; 4].map(String::from).into()
            }
            fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
                self.interfaces.lock().unwrap().clone()
            }
            fn local_network_identity(&self) -> LocalNetworkIdentity {
                LocalNetworkIdentity::default()
            }
        }

        let authority = TestAuthority::new();
        let (left_profile, left_identity) = authority.identity("fixture-account");
        let (_, peer_identity) = authority.identity("fixture-account");
        let left_short_id = ShortDeviceId::from_cert_did(&left_identity.did).unwrap();
        let peer_short_id = ShortDeviceId::from_cert_did(&peer_identity.did).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-active-subnet-{}", uuid::Uuid::new_v4()));
        left_profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();

        let host = Arc::new(DynamicInterfaceHost {
            snapshot: HostSnapshot {
                revision: 1,
                identity_revision: 1,
                account: Some(AccountIdentity {
                    user_id: "fixture-account".into(),
                    account_hash: account_hash_for_uid("fixture-account"),
                }),
                local_device: LocalDeviceDescriptor {
                    device_id: left_profile.did().into(),
                    device_name: "fixture-left".into(),
                    device_type: 4,
                    local_ble_short_id: left_short_id,
                    model_name: "fixture".into(),
                    capabilities: LocalCapabilities {
                        business_services: Vec::new(),
                        mdns_extensions: Vec::new(),
                    },
                },
            },
            interfaces: Mutex::new(vec![LocalInterfaceInfo {
                name: "wlan0".into(),
                address: "192.168.1.15".parse().unwrap(),
                netmask: "255.255.255.0".parse().unwrap(),
                running: true,
                point_to_point: false,
            }]),
        });
        let mut config = EngineConfig::new(root.clone());
        config.network.discovery_enabled = false;
        config.network.bind_port = 0;
        let engine = InterconnectEngine::new(
            config,
            host.clone(),
            Arc::new(TestIdentity(left_identity)),
            DriverSet::default(),
        )
        .unwrap();
        engine.start().unwrap();

        // 向被动发现写入退组后残留的 192.168.49.1:52117 记录。
        let mut adv = crate::ble_proto::build_fcc0_service_data(
            peer_short_id.to_bytes(),
            account_hash_for_uid("fixture-account"),
            "示例手机",
            &[],
        );
        adv[2] = 1;
        let parsed = crate::ble_proto::XiaomiBleAdvertisement::parse_fcc0(
            Default::default(),
            None,
            &adv,
        )
        .unwrap();
        let mut candidate =
            crate::discovery::mdns::DiscoveredXiaomiDevice::from_ble_advertisement(&parsed)
                .unwrap();
        candidate.ip_addresses = vec!["192.168.49.1".into()];
        candidate.kcp_port = Some(52117);
        engine.discovery().unwrap().record_ble_device(candidate);

        // 本机活动网卡在 192.168.1.0/24 时，残留的 192.168.49.1 被立即跳过，不发起 20s 盲拨。
        assert_eq!(
            engine
                .connect_discovered_peer(&peer_short_id.to_string())
                .err()
                .unwrap()
                .code(),
            crate::sdk::SdkErrorCode::NotFound
        );

        // 当本机网卡切入 192.168.49.0/24（已入组 P2P 或真实路由器网段）时允许建立连接任务。
        *host.interfaces.lock().unwrap() = vec![LocalInterfaceInfo {
            name: "wlan0".into(),
            address: "192.168.49.2".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            running: true,
            point_to_point: false,
        }];
        let task = engine
            .connect_discovered_peer(&peer_short_id.to_string())
            .unwrap();
        task.cancel();

        engine.stop().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
