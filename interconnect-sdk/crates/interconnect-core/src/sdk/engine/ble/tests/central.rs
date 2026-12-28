//! 两个 Engine 使用独立证书/数据目录和真实公共 ATT 分片，通过内存驱动模拟双向蓝牙链路。

use super::*;
use crate::driver_api::{GattLink, GattNotifications};
use crate::identity::{cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile};

struct LoopbackCentralDriver {
    scope: BleEndpointScope,
    remote: Arc<MockDriver>,
}

struct LoopbackScanner;
impl BleScanSession for LoopbackScanner {
    fn stop(&mut self) -> BoxFuture<'_, ()> { Box::pin(async {}) }
}

struct LoopbackLink {
    peripheral: Arc<MockPeripheral>,
    connection: GattConnectionContext,
}

impl GattLink for LoopbackLink {
    fn frame_payload_capacity(&self, requested: usize, _overhead: usize) -> usize { requested.min(240) }
    fn fragment_capacity(&self, requested: usize) -> usize { requested.min(248) }
    fn invalidate(&self) {
        self.peripheral.lifetime.disconnect(&self.connection.id);
        self.peripheral.subscriptions.lock().unwrap().remove(&self.connection.id);
    }
    fn write_fragment<'a>(&'a self, data: &'a [u8], with_response: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let service = self.peripheral.service();
            let context = GattWriteContext { connection: self.connection.clone(), service_uuid: service.uuid,
                characteristic_uuid: GATT_CHAR_FCC0_WRITE_UUID.as_u128(),
                kind: if with_response { GattWriteKind::WithResponse } else { GattWriteKind::WithoutResponse },
                offset: 0, notifier: self.peripheral.lifetime.notifier(&self.connection.id) };
            self.peripheral.lifetime.write(service.handler.as_ref(), &context, data).await
                .map_err(|error| anyhow::anyhow!("模拟 ATT 写入失败：{error:?}"))
        })
    }
    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
        Box::pin(async {
            ensure!(self.peripheral.lifetime.connection_endpoint(&self.connection.id).is_some(), "模拟 GATT 已断开");
            let (tx, rx) = mpsc::channel(256);
            self.peripheral.subscriptions.lock().unwrap().insert(self.connection.id.clone(), tx);
            Ok(GattNotifications::new(rx, None))
        })
    }
}

impl Drop for LoopbackLink {
    fn drop(&mut self) { self.invalidate(); }
}

impl GattConnector for LoopbackCentralDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> { Some(self.scope.address_endpoint(address, BleAddressKind::Unknown)) }
    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool { self.scope.native_id(endpoint).is_some() }
    fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> { Box::pin(async { false }) }
    fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>, _: &'a dyn crate::driver_api::BlePeerPolicy) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            ensure!(self.owns_endpoint(&endpoint) && admission(), "模拟端点准入失效");
            let peripheral = self.remote.peripheral.lock().unwrap().clone().context("模拟对端尚未启动外设")?;
            let remote_view = self.remote.scope.issue(b"fixture-central".to_vec(), None, BleAddressKind::Unknown);
            let connection = peripheral.connect(remote_view);
            let link = LoopbackLink { peripheral, connection };
            Ok(GattConnection { endpoint, profile_index: 0, link: Box::new(link) })
        })
    }
}

impl BleDriver for LoopbackCentralDriver {
    fn capabilities(&self) -> BleCapabilities { BleCapabilities { connect: true, observe: true, ..Default::default() } }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            let bytes = self.remote.adv_config.lock().unwrap().as_ref().context("模拟对端尚未开始广播")?.manufacturer_data.clone();
            // 此驱动没有六字节物理地址，观察仍必须交付本驱动签发的 opaque endpoint。
            let advertisement = crate::driver_api::BleScanObservation {
                rssi: Some(-40), endpoint: Some(self.scope.issue(b"fixture-server".to_vec(), None, BleAddressKind::Unknown)),
                manufacturer_data: [(crate::wire::ble_constants::XIAOMI_MANUFACTURER_ID, bytes)].into_iter().collect(),
                ..Default::default()
            };
            config.observations.send(advertisement).await?;
            let scanner: Box<dyn BleScanSession> = Box::new(LoopbackScanner);
            Ok(scanner)
        })
    }
    fn start_advertiser(&self, _: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async { anyhow::bail!("模拟中心驱动不需要广播") })
    }
    fn start_peripheral(&self, _: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async { anyhow::bail!("模拟中心驱动不需要外设") })
    }
}

struct TopicProbe {
    direction: ChannelDirection,
    received: std_mpsc::Sender<TopicEnvelope>,
    respond: bool,
}

impl TopicHandler for TopicProbe {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
        assert_eq!(ctx.route.medium, MediumKind::Ble);
        assert_eq!(ctx.route.direction, self.direction);
        assert_eq!(ctx.route.trust, AuthenticatedTrust::SameAccount);
        self.received.send(payload.clone())?;
        if self.respond { ctx.reply(payload.base_data, b"fixture-reply".to_vec())?; }
        Ok(())
    }
}

fn fixture_engine(root: std::path::PathBuf, profile: &LinuxDeviceProfile, identity: DeviceIdentity,
    driver: Arc<dyn BleDriver>, direction: ChannelDirection, respond: bool, manage_wlan: bool,
) -> (InterconnectEngine, std_mpsc::Receiver<TopicEnvelope>) {
    profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
    let short_id = ShortDeviceId::from_cert_did(&identity.did).unwrap();
    let host = TestHost(HostSnapshot {
        revision: 1, identity_revision: 1,
        local_device: LocalDeviceDescriptor {
            device_id: profile.did().into(), device_name: "fixture-device".into(), device_type: identity.device_type,
            local_ble_short_id: short_id, model_name: "测试设备".into(),
            capabilities: LocalCapabilities { business_services: vec![], mdns_extensions: vec![] },
        },
        account: Some(AccountIdentity { user_id: identity.uid.clone(), account_hash: account_hash_for_uid(&identity.uid) }),
    });
    let mut config = EngineConfig::new(root);
    config.network.discovery_enabled = false;
    config.network.manage_wlan = manage_wlan;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(50);
    let engine = InterconnectEngine::new(config, Arc::new(host), Arc::new(TestIdentity(identity)), DriverSet { ble: Some(driver), wifi_p2p: None }).unwrap();
    let (tx, rx) = std_mpsc::channel();
    let handler = Arc::new(TopicProbe { direction, received: tx, respond });
    engine.register_topic(TopicKey::Static(42), handler.clone()).unwrap();
    engine.register_topic(TopicKey::Dynamic("fixture.topic".into()), handler).unwrap();
    (engine, rx)
}

fn authenticated(events: &std_mpsc::Receiver<EngineEvent>) -> PeerIdentity {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let EngineEvent::PeerAuthenticated { peer } = events.recv_timeout(deadline.checked_duration_since(Instant::now()).unwrap()).unwrap() { return peer; }
    }
}

fn wait_endpoint(engine: &InterconnectEngine, peer: ShortDeviceId) -> BleEndpoint {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(endpoint) = engine.discovered_ble_endpoint(peer) { return endpoint; }
        assert!(Instant::now() < deadline, "模拟广播未产生端点候选");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn two_engines_use_native_ble_central_certificate_and_quick_topic_routes() {
    exercise_native_ble_topic_routes(true);
}

#[test]
fn native_ble_authentication_and_topics_do_not_require_wlan() {
    exercise_native_ble_topic_routes(false);
}

fn exercise_native_ble_topic_routes(manage_wlan: bool) {
    let authority = TestAuthority::new();
    let (client_profile, client_identity) = authority.identity("fixture-account");
    let (server_profile, server_identity) = authority.identity("fixture-account");
    let client_short = ShortDeviceId::from_cert_did(&client_identity.did).unwrap();
    let server_short = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
    let server_did = server_identity.did.clone();
    let negative_identity = client_identity.clone();
    let server_store_identity = server_identity.clone();
    let root = std::env::temp_dir().join(format!("sdk-ble-central-fixture-{}", uuid::Uuid::new_v4()));
    let (notifications, _probe) = std_mpsc::channel();
    let server_driver = Arc::new(MockDriver { scope: BleEndpointScope::default(), peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)), advertiser_stopped: Arc::new(AtomicBool::new(false)), notifications });
    let client_driver = Arc::new(LoopbackCentralDriver { scope: BleEndpointScope::default(), remote: server_driver.clone() });
    let endpoint = client_driver.scope.issue(b"fixture-server".to_vec(), None, BleAddressKind::Unknown);
    let (client, client_rx) = fixture_engine(root.join("client"), &client_profile, client_identity, client_driver.clone(), ChannelDirection::Outbound, false, manage_wlan);
    let (server, server_rx) = fixture_engine(root.join("server"), &server_profile, server_identity, server_driver.clone(), ChannelDirection::Inbound, true, manage_wlan);
    let client_events = client.subscribe(64);
    let server_events = server.subscribe(64);
    let mut observations = client.subscribe_ble_observations(2);
    let mut second_observations = client.subscribe_ble_observations(2);
    server.start().unwrap();
    client.start().unwrap();
    for engine in [&client, &server] {
        assert_eq!(engine.snapshot().wlan_endpoint.is_some(), manage_wlan);
        assert!(engine.snapshot().wlan_listener_error.is_none());
        assert!(engine.sessions().is_none());
        assert_eq!(engine.restart_transport_sessions().err().unwrap().code(), crate::sdk::SdkErrorCode::NotSupported);
        let lifecycle = engine.inner.lifecycle.lock().unwrap();
        let run = lifecycle.run.as_ref().unwrap();
        let info = run.authenticated.as_ref().unwrap().published.lock().unwrap();
        assert_eq!(info.1.kcp_port != 0, manage_wlan);
    }
    assert_eq!(wait_endpoint(&client, server_short), endpoint);
    // 端点缓存与观察订阅由同一工作者先后发布，不能假设缓存可见时通知已经入队。
    let first = crate::util::async_rt::block_on_borrowed(async {
        tokio::time::timeout(Duration::from_secs(2), observations.recv()).await.unwrap().unwrap()
    });
    let second = crate::util::async_rt::block_on_borrowed(async {
        tokio::time::timeout(Duration::from_secs(2), second_observations.recv()).await.unwrap().unwrap()
    });
    assert_eq!(first.generation, second.generation);
    assert_eq!(first.observed_at, second.observed_at);
    assert_eq!(first.advertisement.endpoint, Some(endpoint.clone()));
    let replay = client.subscribe_ble_observations(2).try_recv().unwrap();
    assert_eq!(replay.observed_at, first.observed_at);
    // 实际 GATT 连接和同账号证书握手也不能绕过预期证书身份绑定。
    let mut wrong = server_short.to_bytes();
    wrong[0] ^= 0x80;
    let negative_stop = StopToken::default();
    let mut negative_stores = IdentityStores::load_for_generation(BootstrapPaths::for_data_dir(&root.join("client")), &negative_identity, negative_stop.clone()).unwrap();
    let negative_info = crate::session::ble_auth::tests::fixture_local_info(&client_profile, &negative_identity);
    let rejected = crate::util::async_rt::block_on_borrowed(crate::sdk::ble::connect_authenticated_ble(
        &client.ble_sessions().unwrap(), endpoint.clone(), &negative_identity, &negative_info,
        &mut negative_stores, &crate::transport::p2p::P2pPolicy::default(), &negative_stop,
        Some(ShortDeviceId::from_bytes(wrong)), Duration::from_secs(8),
    ));
    let Err(error) = rejected else { panic!("错误预期证书身份不应开通 BLE 主题线路"); };
    assert!(format!("{error:#}").contains("预期对端不一致"));
    assert!(client.snapshot().authenticated_peers.is_empty());
    assert!(server.snapshot().authenticated_peers.is_empty());
    let static_key = TopicKey::Static(42);
    let dynamic_key = TopicKey::Dynamic("fixture.topic".into());
    let task = client.connect_ble_peer(server_short).unwrap();
    let ready = task.wait_ready(Duration::from_secs(15));
    assert_eq!(ready.state, crate::sdk::ConnectionTaskState::Ready);
    assert_eq!(ready.medium, crate::sdk::MediumKind::Ble);
    assert_eq!(ready.peer.unwrap().short_id, server_short);
    assert_eq!(authenticated(&client_events).short_id, server_short);
    assert_eq!(authenticated(&server_events).short_id, client_short);
    for key in [static_key.clone(), dynamic_key.clone()] {
        let base = if matches!(&key, TopicKey::Static(_)) { vec![7] } else { Vec::new() };
        client.publish_topic(server_short, key.clone(), base.clone(), b"fixture-publication".to_vec()).unwrap();
        let request = server_rx.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(request.key, key);
        assert_eq!(request.base_data, base);
        assert_eq!(request.extend_data, b"fixture-publication");
        let reply = client_rx.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(reply.key, key);
        assert_eq!(reply.extend_data, b"fixture-reply");
    }
    server.publish_topic(client_short, dynamic_key.clone(), vec![], b"fixture-server-push".to_vec()).unwrap();
    assert_eq!(client_rx.recv_timeout(Duration::from_secs(8)).unwrap().extend_data, b"fixture-server-push");
    // 真实 Networking 同步由两端认证路由消费者记录，不依赖广播或设备展示字段自报身份。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let client_stores = IdentityStores::load(BootstrapPaths::for_data_dir(&root.join("client")), &negative_identity).unwrap();
        let server_stores = IdentityStores::load(BootstrapPaths::for_data_dir(&root.join("server")), &server_store_identity).unwrap();
        let client_keys = client_stores.adv_keys.authenticated_remote_keys(&client_stores.trusted_peers);
        let server_keys = server_stores.adv_keys.authenticated_remote_keys(&server_stores.trusted_peers);
        if client_keys.iter().any(|(key, peer)| key == server_stores.adv_keys.local_key() && peer.did == server_did)
            && server_keys.iter().any(|(key, peer)| key == client_stores.adv_keys.local_key() && peer.did == negative_identity.did) { break; }
        assert!(Instant::now() < deadline, "认证 BLE Networking 未将双方 AdvKey 绑定证书落盘");
        std::thread::sleep(Duration::from_millis(20));
    }
    let path = BootstrapPaths::for_data_dir(&root.join("client")).d2d_keys;
    let saved = crate::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&path, &server_did).unwrap();
    let old_manager = client.ble_sessions().unwrap();
    client.stop().unwrap();
    assert!(client.subscribe_ble_observations(2).try_recv().is_err());
    assert!(!old_manager.is_active());
    assert!(client.discovered_ble_endpoint(server_short).is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.snapshot().authenticated_peers.contains(&client_short) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    server.stop().unwrap();

    server.start().unwrap();
    client.start().unwrap();
    assert_eq!(wait_endpoint(&client, server_short), endpoint);
    client.connect_ble_peer(server_short).unwrap();
    assert_eq!(authenticated(&client_events).short_id, server_short);
    assert_eq!(authenticated(&server_events).short_id, client_short);
    // 若悄悄回退到完整证书握手，持久化会生成新 D2D 记录；这里要求真正复用已认证记录。
    assert_eq!(crate::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&path, &server_did), Some(saved));
    client.publish_topic(server_short, dynamic_key.clone(), vec![], b"fixture-reconnected".to_vec()).unwrap();
    assert_eq!(server_rx.recv_timeout(Duration::from_secs(8)).unwrap().extend_data, b"fixture-reconnected");
    assert_eq!(client_rx.recv_timeout(Duration::from_secs(8)).unwrap().extend_data, b"fixture-reply");
    client.stop().unwrap();
    server.stop().unwrap();

    // 对端遗失原快连记录后，仍使用相同预期 DID 约束完成真实证书回退，而非接受明文拒绝作为认证。
    std::fs::remove_file(BootstrapPaths::for_data_dir(&root.join("server")).d2d_keys).unwrap();
    server.start().unwrap();
    client.start().unwrap();
    client.connect_ble_endpoint(endpoint, Some(server_short)).unwrap();
    assert_eq!(authenticated(&client_events).short_id, server_short);
    assert_eq!(authenticated(&server_events).short_id, client_short);
    assert_ne!(crate::auth::d2d_store::D2dKeyStore::load_newest_for_peer(&path, &server_did), Some(saved));
    client.publish_topic(server_short, dynamic_key, vec![], b"fixture-fallback".to_vec()).unwrap();
    assert_eq!(server_rx.recv_timeout(Duration::from_secs(8)).unwrap().extend_data, b"fixture-fallback");
    client.stop().unwrap();
    server.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[derive(Clone, Copy)]
enum PhoneSyncQuirk {
    /// 模拟手机端在 SyncDeviceInfoResponse 中返回空 conn_private_data，
    /// 且不消费客户端 SyncDeviceInfoRequest 中携带的 conn_private_data。
    EmptyPrivateData,
    /// 模拟手机端处于 InitialConnectedState，静默忽略 SyncDeviceInfoRequest。
    IgnorePhysicalSync,
}

struct QuirkCentralDriver {
    scope: BleEndpointScope,
    remote: Arc<MockDriver>,
    quirk: PhoneSyncQuirk,
    saw_separate_logical_opening: Arc<AtomicBool>,
    saw_physical_sync: Arc<AtomicBool>,
}

struct QuirkLink {
    inner: LoopbackLink,
    quirk: PhoneSyncQuirk,
    reassembler: Mutex<GattFrameReassembler>,
    saw_separate_logical_opening: Arc<AtomicBool>,
    saw_physical_sync: Arc<AtomicBool>,
}

impl GattLink for QuirkLink {
    fn frame_payload_capacity(&self, requested: usize, overhead: usize) -> usize {
        self.inner.frame_payload_capacity(requested, overhead)
    }
    fn fragment_capacity(&self, requested: usize) -> usize {
        self.inner.fragment_capacity(requested)
    }
    fn invalidate(&self) {
        self.inner.invalidate();
    }
    fn write_fragment<'a>(&'a self, data: &'a [u8], with_response: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let packet = {
                let mut reassembler = self.reassembler.lock().unwrap();
                reassembler.feed(data)
            };
            let Some(packet) = packet else {
                return Ok(());
            };
            let mut forward_packet = Some(packet.clone());
            if let Ok(tp) = decode_trans_packet(&packet) {
                match tp.data_type {
                    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                        if let Ok(mut frame) = decode_miconnect_frame(tp.payload) {
                            let is_sync_req = frame
                                .frame_v0
                                .as_ref()
                                .and_then(|v0| v0.phys_conn_frame.as_ref())
                                .and_then(|phys| phys.frame.as_ref())
                                .is_some_and(|f| {
                                    matches!(
                                        f,
                                        crate::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoRequest(_)
                                    )
                                });
                            if is_sync_req {
                                self.saw_physical_sync.store(true, Ordering::Release);
                                match self.quirk {
                                    PhoneSyncQuirk::EmptyPrivateData => {
                                        if let Some(crate::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoRequest(ref mut req)) = frame
                                            .frame_v0
                                            .as_mut()
                                            .and_then(|v0| v0.phys_conn_frame.as_mut())
                                            .and_then(|phys| phys.frame.as_mut())
                                        {
                                            req.conn_private_data.clear();
                                        }
                                        let encoded = prost::Message::encode_to_vec(&frame);
                                        forward_packet = Some(crate::wire::trans_packet::encode_trans_packet(
                                            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                                            &encoded,
                                        )?);
                                    }
                                    PhoneSyncQuirk::IgnorePhysicalSync => {
                                        forward_packet = None;
                                    }
                                }
                            }
                        }
                    }
                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                        self.saw_separate_logical_opening.store(true, Ordering::Release);
                    }
                    _ => {}
                }
            }
            if let Some(pkt) = forward_packet {
                for fragment in encode_ble_0x55aa_fragments(&pkt, 1, 240) {
                    self.inner.write_fragment(&fragment, with_response).await?;
                }
            }
            Ok(())
        })
    }
    fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
        self.inner.subscribe()
    }
}

impl GattConnector for QuirkCentralDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        Some(self.scope.address_endpoint(address, BleAddressKind::Unknown))
    }
    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.scope.native_id(endpoint).is_some()
    }
    fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn open<'a>(
        &'a self,
        endpoint: BleEndpoint,
        admission: ConnectionAdmission<'a>,
        _: &'a dyn crate::driver_api::BlePeerPolicy,
    ) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async move {
            ensure!(self.owns_endpoint(&endpoint) && admission(), "模拟端点准入失效");
            let peripheral = self
                .remote
                .peripheral
                .lock()
                .unwrap()
                .clone()
                .context("模拟对端尚未启动外设")?;
            let remote_view = self
                .remote
                .scope
                .issue(b"fixture-central-quirk".to_vec(), None, BleAddressKind::Unknown);
            let connection = peripheral.connect(remote_view);
            let link = QuirkLink {
                inner: LoopbackLink { peripheral, connection },
                quirk: self.quirk,
                reassembler: Mutex::new(GattFrameReassembler::new()),
                saw_separate_logical_opening: self.saw_separate_logical_opening.clone(),
                saw_physical_sync: self.saw_physical_sync.clone(),
            };
            Ok(GattConnection {
                endpoint,
                profile_index: 0,
                link: Box::new(link),
            })
        })
    }
}

impl BleDriver for QuirkCentralDriver {
    fn capabilities(&self) -> BleCapabilities {
        BleCapabilities { connect: true, observe: true, ..Default::default() }
    }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
    fn start_scanner(&self, config: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async move {
            let bytes = self
                .remote
                .adv_config
                .lock()
                .unwrap()
                .as_ref()
                .context("模拟对端尚未开始广播")?
                .manufacturer_data
                .clone();
            let advertisement = crate::driver_api::BleScanObservation {
                rssi: Some(-40),
                endpoint: Some(self.scope.issue(b"fixture-server".to_vec(), None, BleAddressKind::Unknown)),
                manufacturer_data: [(crate::wire::ble_constants::XIAOMI_MANUFACTURER_ID, bytes)]
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            config.observations.send(advertisement).await?;
            let scanner: Box<dyn BleScanSession> = Box::new(LoopbackScanner);
            Ok(scanner)
        })
    }
    fn start_advertiser(&self, _: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async { anyhow::bail!("模拟中心驱动不需要广播") })
    }
    fn start_peripheral(&self, _: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async { anyhow::bail!("模拟中心驱动不需要外设") })
    }
}

fn exercise_phone_sync_quirk(quirk: PhoneSyncQuirk) {
    let authority = TestAuthority::new();
    let (client_profile, client_identity) = authority.identity("fixture-phone-quirk");
    let (server_profile, server_identity) = authority.identity("fixture-phone-quirk");
    let server_short = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
    let root = std::env::temp_dir().join(format!("sdk-ble-quirk-{}", uuid::Uuid::new_v4()));
    let (notifications, _probe) = std_mpsc::channel();
    let server_driver = Arc::new(MockDriver {
        scope: BleEndpointScope::default(),
        peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)),
        advertiser_stopped: Arc::new(AtomicBool::new(false)),
        notifications,
    });
    let saw_separate_logical_opening = Arc::new(AtomicBool::new(false));
    let saw_physical_sync = Arc::new(AtomicBool::new(false));
    let client_driver = Arc::new(QuirkCentralDriver {
        scope: BleEndpointScope::default(),
        remote: server_driver.clone(),
        quirk,
        saw_separate_logical_opening: saw_separate_logical_opening.clone(),
        saw_physical_sync: saw_physical_sync.clone(),
    });
    let (client, client_rx) = fixture_engine(
        root.join("client"),
        &client_profile,
        client_identity,
        client_driver,
        ChannelDirection::Outbound,
        false,
        false,
    );
    let (server, server_rx) = fixture_engine(
        root.join("server"),
        &server_profile,
        server_identity,
        server_driver,
        ChannelDirection::Inbound,
        true,
        false,
    );
    server.start().unwrap();
    client.start().unwrap();
    let _endpoint = wait_endpoint(&client, server_short);
    let task = client.connect_ble_peer(server_short).unwrap();
    let ready = task.wait_ready(Duration::from_secs(12));
    assert_eq!(ready.state, crate::sdk::ConnectionTaskState::Ready);
    assert!(saw_physical_sync.load(Ordering::Acquire), "应先尝试发送物理同步请求");
    assert!(
        saw_separate_logical_opening.load(Ordering::Acquire),
        "在手机未消费物理私有字段或忽略物理同步时，应独立发送逻辑握手帧"
    );

    client
        .publish_topic(server_short, TopicKey::Static(42), vec![3], b"fixture-quirk".to_vec())
        .unwrap();
    assert_eq!(
        server_rx.recv_timeout(Duration::from_secs(6)).unwrap().extend_data,
        b"fixture-quirk"
    );
    assert_eq!(
        client_rx.recv_timeout(Duration::from_secs(6)).unwrap().extend_data,
        b"fixture-reply"
    );

    client.stop().unwrap();
    server.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn real_phone_physical_sync_empty_private_data_and_initial_connected_state() {
    exercise_phone_sync_quirk(PhoneSyncQuirk::EmptyPrivateData);
    exercise_phone_sync_quirk(PhoneSyncQuirk::IgnorePhysicalSync);
}

#[test]
fn interactive_preemption_and_explicit_close_release_ble_central_slot() {
    use crate::sdk::{ConnectionTaskState, MediumKind};

    let authority = TestAuthority::new();
    let (client_profile, client_identity) = authority.identity("fixture-preempt");
    let (server_profile, server_identity) = authority.identity("fixture-preempt");
    let client_short = ShortDeviceId::from_cert_did(&client_identity.did).unwrap();
    let server_short = ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
    let root = std::env::temp_dir().join(format!("sdk-ble-preempt-{}", uuid::Uuid::new_v4()));
    let (notifications, _probe) = std_mpsc::channel();
    let server_driver = Arc::new(MockDriver {
        scope: BleEndpointScope::default(),
        peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)),
        advertiser_stopped: Arc::new(AtomicBool::new(false)),
        notifications,
    });
    let client_driver = Arc::new(LoopbackCentralDriver {
        scope: BleEndpointScope::default(),
        remote: server_driver.clone(),
    });
    let (client, _client_rx) = fixture_engine(
        root.join("client"),
        &client_profile,
        client_identity,
        client_driver,
        ChannelDirection::Outbound,
        false,
        false,
    );
    let (server, _server_rx) = fixture_engine(
        root.join("server"),
        &server_profile,
        server_identity,
        server_driver,
        ChannelDirection::Inbound,
        true,
        false,
    );
    server.start().unwrap();
    client.start().unwrap();
    let endpoint = wait_endpoint(&client, server_short);

    let has_ble_peer = || {
        client.snapshot().message_center_peers.iter().any(|p| {
            p.medium == MediumKind::Ble && p.peer.short_id == server_short
        })
    };

    // 1. 交互任务 enter_interactive() 必须抢占后台 BLE Central 会话并释放 GATT 锁。
    let task = client.connect_ble_peer(server_short).unwrap();
    let ready = task.wait_ready(Duration::from_secs(12));
    assert_eq!(ready.state, ConnectionTaskState::Ready);
    assert!(has_ble_peer());

    let manager = client.ble_sessions().unwrap();
    let interactive_guard = manager.enter_interactive();
    let closed = task.wait_for_change(ready.revision, Duration::from_secs(3));
    assert_eq!(closed.state, ConnectionTaskState::Closed);
    assert!(!has_ble_peer());
    let acquired = crate::util::async_rt::block_on_borrowed(async {
        tokio::time::timeout(Duration::from_secs(2), manager.acquire_endpoint(&endpoint)).await
    });
    let session = acquired.expect("抢占后获取端点不应死锁超时").expect("抢占后应成功获取端点");
    drop(session);
    drop(interactive_guard);

    // 2. 宿主显式调用 task.close() 必须关闭已就绪会话并清理双方路由表。
    let task2 = client.connect_ble_peer(server_short).unwrap();
    let ready = task2.wait_ready(Duration::from_secs(12));
    assert_eq!(ready.state, ConnectionTaskState::Ready);
    assert!(has_ble_peer());
    assert!(task2.close());
    assert!(!task2.close());

    let deadline = Instant::now() + Duration::from_secs(3);
    let closed = task2.wait_for_change(ready.revision, Duration::from_secs(3));
    assert_eq!(closed.state, ConnectionTaskState::Closed);
    assert!(client.snapshot().message_center_peers.is_empty());
    while server.snapshot().authenticated_peers.contains(&client_short) {
        assert!(Instant::now() < deadline, "显式 close 未清理 BLE Central 会话与对端路由");
        std::thread::sleep(Duration::from_millis(15));
    }
    let acquired2 = crate::util::async_rt::block_on_borrowed(async {
        tokio::time::timeout(Duration::from_secs(2), manager.acquire_endpoint(&endpoint)).await
    });
    assert!(acquired2.expect("关闭后获取端点不应超时").is_ok());

    client.stop().unwrap();
    server.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}
