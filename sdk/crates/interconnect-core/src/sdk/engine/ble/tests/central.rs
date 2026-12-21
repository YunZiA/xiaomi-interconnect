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
