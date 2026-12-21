use interconnect_core::sdk::{
    config::EngineConfig,
    host_adapter::{
        AccountIdentity, HostAdapter, HostSnapshot, LocalCapabilities, LocalDeviceDescriptor,
        LocalInterfaceInfo, LocalNetworkIdentity,
    },
    identity_provider::{DeviceIdentity, IdentityProvider, ServiceToken},
    protocol::channel_rpc::{ChannelRpcClient, ChannelRpcServer},
    AuthenticatedTrust, ChannelContext, ChannelDirection, ChannelProfile, ChannelSendError,
    CloseReason, DriverSet, EngineEvent, EngineState, HardwareDescriptor, InterconnectEngine,
    MediumKind, MediumPolicy, PeerIdentity, RpcChannelHandler, ServiceSpec, ShortDeviceId,
    TrustPolicy,
};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const SERVICE: &str = "fixture.service:rpc";

struct FixtureHost(Mutex<HostSnapshot>);

impl FixtureHost {
    fn new(short_id: [u8; 4], name: &str) -> Self {
        Self(Mutex::new(HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: name.into(),
                device_name: name.into(),
                device_type: 4,
                local_ble_short_id: ShortDeviceId::from_bytes(short_id),
                model_name: "测试机".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: None,
        }))
    }
}

impl HostAdapter for FixtureHost {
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

struct NoAccount;
impl IdentityProvider for NoAccount {
    fn enrolled_identity(&self, _: &AccountIdentity) -> anyhow::Result<DeviceIdentity> {
        anyhow::bail!("该测试不使用外部账号证书")
    }
    fn enrollment_credential(&self, _: &AccountIdentity) -> anyhow::Result<ServiceToken> {
        anyhow::bail!("该测试不访问账号服务")
    }
}

struct Recorder {
    submitted: mpsc::Sender<(Vec<u8>, bool)>,
    received: mpsc::Sender<Vec<u8>>,
    closed: mpsc::Sender<CloseReason>,
    responder: bool,
}

impl RpcChannelHandler for Recorder {
    fn on_send_result(&self, _: &ChannelContext, payload: &[u8], submitted: bool) {
        let _ = self.submitted.send((payload.to_vec(), submitted));
    }
    fn on_open(&self, ctx: &ChannelContext) {
        if self.responder {
            ctx.sender.send(b"fixture-ready".to_vec()).unwrap();
        }
    }
    fn on_message(&self, _: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        self.received.send(payload.to_vec())?;
        Ok(if self.responder {
            vec![b"fixture-reply".to_vec()]
        } else {
            Vec::new()
        })
    }
    fn on_close(&self, _: &ChannelContext, reason: CloseReason) {
        let _ = self.closed.send(reason);
    }
}

fn spec() -> ServiceSpec {
    ServiceSpec {
        canonical_name: SERVICE.into(),
        aliases: vec!["rpc".into()],
        capability_mask: 1,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::Authenticated,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(5),
        },
        mdns_extensions: Vec::new(),
    }
}

fn engine(
    host: Arc<FixtureHost>,
    responder: bool,
) -> (
    InterconnectEngine,
    mpsc::Receiver<Vec<u8>>,
    mpsc::Receiver<CloseReason>,
    mpsc::Receiver<(Vec<u8>, bool)>,
) {
    let mut config = EngineConfig::new(
        std::env::temp_dir().join(format!("sdk-fixture-{}", uuid::Uuid::new_v4())),
    );
    config.network.discovery_enabled = false;
    config.network.manage_wlan = false;
    config.network.bind_port = 0;
    let engine =
        InterconnectEngine::new(config, host, Arc::new(NoAccount), DriverSet::default()).unwrap();
    let (received, received_rx) = mpsc::channel();
    let (closed, closed_rx) = mpsc::channel();
    let (submitted, submitted_rx) = mpsc::channel();
    engine
        .register_rpc(
            spec(),
            Arc::new(Recorder {
                submitted,
                received,
                closed,
                responder,
            }),
        )
        .unwrap();
    (engine, received_rx, closed_rx, submitted_rx)
}

/// 用模拟对端身份进入已认证会话边界，再通过真实 KCP 协商和加密 RPC 数据通道收发。
/// 本测试不替换生产身份认证，也不宣称覆盖线上证书链验证。
#[test]
fn two_engines_exchange_registered_rpc_and_stop_independently() {
    let left_host = Arc::new(FixtureHost::new([1, 2, 3, 4], "fixture-left"));
    let right_host = Arc::new(FixtureHost::new([5, 6, 7, 8], "fixture-right"));
    let (left, left_rx, left_closed, left_tx) = engine(left_host, false);
    let (right, right_rx, right_closed, right_tx) = engine(right_host, true);
    let events = left.subscribe(32);
    left.start().unwrap();
    right.start().unwrap();
    let left_peer =
        PeerIdentity::from_authenticated(Some("01020304"), "fixture-cert-left", None).unwrap();
    let right_peer =
        PeerIdentity::from_authenticated(Some("05060708"), "fixture-cert-right", None).unwrap();
    let left_registration = left.register_authenticated_peer(&right_peer).unwrap();
    let _right_registration = right.register_authenticated_peer(&left_peer).unwrap();
    left.send_or_open(right_peer.short_id, SERVICE, b"fixture-request".to_vec())
        .unwrap();
    let mut pending = left_registration.take_open_requests();
    assert_eq!(pending.len(), 1);
    let left_route = pending.pop().unwrap().sender;
    let old_sender = left_route.sender();
    let right_route = right
        .sessions()
        .unwrap()
        .routes
        .register(&left_peer.short_id.to_string(), SERVICE);
    let client = ChannelRpcClient::new();
    let mut server = ChannelRpcServer::from_connection_private_data(
        &client.connection_private_data(SERVICE, 1, 2),
    )
    .unwrap();
    let response = server.open_response().unwrap();
    let job = server.take_socket_job().unwrap();
    let accept = std::thread::spawn(move || job.accept().unwrap());
    let left_connection = client
        .connect_socket("127.0.0.1".parse().unwrap(), &response)
        .unwrap();
    let right_connection = accept.join().unwrap();
    right
        .attach_authenticated_rpc_connection(
            right_connection,
            left_peer,
            SERVICE,
            ChannelDirection::Inbound,
            MediumKind::Wlan,
            AuthenticatedTrust::D2d,
            right_route,
        )
        .unwrap();
    left.attach_authenticated_rpc_connection(
        left_connection,
        right_peer.clone(),
        SERVICE,
        ChannelDirection::Outbound,
        MediumKind::Wlan,
        AuthenticatedTrust::D2d,
        left_route,
    )
    .unwrap();
    assert_eq!(
        right_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        b"fixture-request"
    );
    let messages = [
        left_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        left_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
    ];
    assert!(messages.contains(&b"fixture-ready".to_vec()));
    assert!(messages.contains(&b"fixture-reply".to_vec()));
    assert_eq!(
        left_tx.recv_timeout(Duration::from_secs(1)).unwrap(),
        (b"fixture-request".to_vec(), true)
    );
    assert_eq!(
        right_tx.recv_timeout(Duration::from_secs(1)).unwrap(),
        (b"fixture-ready".to_vec(), true)
    );
    assert_eq!(
        right_tx.recv_timeout(Duration::from_secs(1)).unwrap(),
        (b"fixture-reply".to_vec(), true)
    );
    let old_generation = left.snapshot().generation;
    left.stop().unwrap();
    assert_eq!(left.snapshot().state, EngineState::Stopped);
    assert_eq!(
        left_closed.recv_timeout(Duration::from_secs(1)).unwrap(),
        CloseReason::GenerationStopped
    );
    assert_eq!(right.snapshot().state, EngineState::Running);
    assert_eq!(
        old_sender.send(vec![1]),
        Err(ChannelSendError::Closed(vec![1]))
    );
    assert!(events
        .try_iter()
        .any(|event| matches!(event, EngineEvent::ChannelOpened { .. })));
    left.start().unwrap();
    assert_ne!(left.snapshot().generation, old_generation);
    assert!(left.snapshot().authenticated_peers.is_empty());
    assert!(!old_sender.is_open());
    left.stop().unwrap();
    right.stop().unwrap();
    assert_eq!(
        right_closed.recv_timeout(Duration::from_secs(1)).unwrap(),
        CloseReason::GenerationStopped
    );
}

struct NoopTopic;
impl interconnect_core::sdk::TopicHandler for NoopTopic {
    fn on_payload(
        &self,
        _: &interconnect_core::sdk::TopicContext,
        _: interconnect_core::sdk::TopicEnvelope,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn legacy_prepared_topic_keeps_history_sequence_and_current_generation() {
    use interconnect_core::sdk::{TopicEnvelope, TopicKey};
    let host = Arc::new(FixtureHost::new([1, 2, 3, 4], "fixture-host"));
    let (engine, _, _, _) = engine(host, false);
    let key = TopicKey::Static(42);
    engine
        .register_topic(key.clone(), Arc::new(NoopTopic))
        .unwrap();
    engine.start().unwrap();
    let sessions = engine.sessions().unwrap();
    let peer = PeerIdentity::from_authenticated(Some("05060708"), "fixture-peer", None).unwrap();
    let preferred = sessions.register_preferred_topics(&peer).unwrap();
    let alternate = sessions.register(&peer).unwrap();
    let topic = TopicEnvelope {
        key,
        sequence: 13,
        base_data: vec![1],
        extend_data: vec![2],
    };
    assert_eq!(
        engine
            .broadcast_prepared_topic(&sessions, topic.clone())
            .unwrap(),
        1
    );
    assert!(alternate.take_topics().is_empty());
    assert_eq!(preferred.take_topics(), vec![topic.clone()]);
    let replacement = engine.restart_transport_sessions().unwrap();
    let current = replacement.register(&peer).unwrap();
    assert!(engine
        .broadcast_prepared_topic(&sessions, topic.clone())
        .is_err());
    assert!(current.take_topics().is_empty());
    assert_eq!(
        engine
            .broadcast_prepared_topic(&replacement, topic.clone())
            .unwrap(),
        1
    );
    assert_eq!(current.take_topics(), vec![topic]);
    engine.stop().unwrap();
}
