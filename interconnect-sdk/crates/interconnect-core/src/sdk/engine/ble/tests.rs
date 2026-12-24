use super::*;
use crate::ble_proto::XiaomiBleAdvertisement;
use super::super::{tests::{TestHost, TestIdentity}, DriverSet, EngineConfig, InterconnectEngine};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    ble_proto::GattFrameReassembler,
    driver_api::{
        BleAdapterInfo, BleAddress, BleAddressKind, BleAdvConfig, BleAdvertiseSession, BleCapabilities, BleDriver,
        BleEndpoint, BleEndpointScope, BleScanConfig, BleScanSession, BoxFuture, ConnectionAdmission,
        GattConnection, GattConnectionContext, GattConnectionId, GattConnector, GattNotification,
        GattNotificationTarget, GattPeripheralLifetime, GattPeripheralNotifier, GattPeripheralSession,
        GattRequestError, GattResult, GattWriteContext, GattWriteKind, encode_ble_0x55aa_fragments,
    },
    wire::ble_constants::{GATT_CHAR_FCC0_NOTIFY_UUID, GATT_CHAR_FCC0_WRITE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0},
    identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority,
        profile::account_hash_for_uid, x509::{decode_pem_certificate, verify_xiaomi_leaf}},
    message_center::{decode_compatible_topic_sync_records, TopicContext, TopicHandler, TopicKey},
    netbus::peer::ShortDeviceId,
    sdk::host_adapter::{AccountIdentity, LocalCapabilities, LocalDeviceDescriptor},
    session::{ble_business::{encrypted_sync_info, message_center_request, physical_sync_request}, ble_auth::tests::GattTestPeer, constants::MESSAGE_CENTER_SYNC_SERVICE, identity::IdentityStores},
    wire::{
        logical_channel::{decode_protocol_logical_frame, decode_typed_module_payload, encode_protocol_miconnect_frame},
        netbus_frame::{build_miconnect_physical_sync_request, decode_miconnect_frame, decode_phys_reuse_payload_v2,
            encode_logi_conn_inner_frame, encode_phys_reuse_payload_v2, logi_conn_inner_frame::Frame, sync_info_inner_frame, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL},
        sync_frame::build_same_account_certificate_credential,
        trans_packet::decode_trans_packet,
    },
};
use std::{sync::{atomic::{AtomicBool, Ordering}, mpsc as std_mpsc, Mutex}, time::Instant};

mod central;
mod extensions;

struct MockPeripheral {
    lifetime: GattPeripheralLifetime,
    config: GattServiceConfig,
    notifications: std_mpsc::Sender<Vec<u8>>,
    subscriptions: Mutex<HashMap<GattConnectionId, mpsc::Sender<Vec<u8>>>>,
}

impl MockPeripheral {
    fn service(&self) -> &crate::driver_api::GattServiceDefinition {
        self.config.services.iter().find(|definition| definition.uuid == XIAOMI_BLE_SERVICE_UUID_FCC0.as_u128()).unwrap()
    }

    fn connect(&self, endpoint: BleEndpoint) -> GattConnectionContext {
        self.lifetime.observe_connection(endpoint, self.service().handler.clone()).unwrap().0
    }

    fn write(&self, connection: &GattConnectionContext, packet: &[u8]) -> GattResult<()> {
        let context = GattWriteContext { connection: connection.clone(), service_uuid: self.service().uuid,
            characteristic_uuid: GATT_CHAR_FCC0_WRITE_UUID.as_u128(), kind: GattWriteKind::WithResponse,
            offset: 0, notifier: self.lifetime.notifier(&connection.id) };
        for fragment in encode_ble_0x55aa_fragments(packet, 1, 40) {
            crate::util::async_rt::block_on_borrowed(self.lifetime.write(self.service().handler.as_ref(), &context, &fragment))?;
        }
        Ok(())
    }
}

struct PeripheralSession(Arc<MockPeripheral>);

impl GattPeripheralNotifier for PeripheralSession {
    fn supports_connection_target(&self) -> bool { true }
    fn connection_active(&self, id: &GattConnectionId) -> bool { self.0.lifetime.connection_endpoint(id).is_some() }
    fn queue_notifications(&self, notifications: Vec<GattNotification>) -> GattResult<()> {
        for notification in notifications {
            // 模拟对端只订阅 FCC0 通知特征，仍实际执行对应 ATT 分片函数。
            if notification.characteristic_uuid != GATT_CHAR_FCC0_NOTIFY_UUID.as_u128() { continue; }
            let GattNotificationTarget::Connection(connection) = notification.target else { return Err(GattRequestError::NotSupported); };
            if !self.connection_active(&connection) { return Err(GattRequestError::Disconnected); }
            if let Some(subscription) = self.0.subscriptions.lock().unwrap().get(&connection) {
                for fragment in (notification.frames)(248, 2) {
                    subscription.try_send(fragment).map_err(|_| GattRequestError::Failed)?;
                }
                continue;
            }
            let mut reassembler = GattFrameReassembler::new();
            let payload = (notification.frames)(48, 2).iter().find_map(|fragment| reassembler.feed(fragment)).unwrap();
            self.0.notifications.send(payload).map_err(|_| GattRequestError::Disconnected)?;
        }
        Ok(())
    }
}

impl GattPeripheralSession for PeripheralSession {
    fn deactivate(&self) { self.0.lifetime.invalidate(); self.0.subscriptions.lock().unwrap().clear(); }
    fn stop(&mut self) -> BoxFuture<'_, ()> { Box::pin(async { self.deactivate(); }) }
}

struct MockAdvertiser {
    config: Arc<Mutex<Option<BleAdvConfig>>>,
    stopped: Arc<AtomicBool>,
}

impl BleAdvertiseSession for MockAdvertiser {
    fn extended_supported(&self) -> bool { true }
    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { *self.config.lock().unwrap() = Some(config); Ok(()) })
    }
    fn stop(&mut self) -> BoxFuture<'_, ()> { Box::pin(async { self.stopped.store(true, Ordering::Release); }) }
}

struct MockDriver {
    scope: BleEndpointScope,
    peripheral: Mutex<Option<Arc<MockPeripheral>>>,
    adv_config: Arc<Mutex<Option<BleAdvConfig>>>,
    advertiser_stopped: Arc<AtomicBool>,
    notifications: std_mpsc::Sender<Vec<u8>>,
}

impl GattConnector for MockDriver {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> { Some(self.scope.address_endpoint(address, BleAddressKind::Unknown)) }
    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool { self.scope.native_id(endpoint).is_some() }
    fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> { Box::pin(async { false }) }
    fn open<'a>(&'a self, _: BleEndpoint, _: ConnectionAdmission<'a>, _: &'a dyn crate::driver_api::BlePeerPolicy) -> BoxFuture<'a, Result<GattConnection>> {
        Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
    }
}

impl BleDriver for MockDriver {
    fn capabilities(&self) -> BleCapabilities {
        BleCapabilities { serve: true, advertise_manufacturer: true, advertise_connectable: true, ..Default::default() }
    }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
    fn start_scanner(&self, _: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
        Box::pin(async { anyhow::bail!("测试仅使用外设和广播角色") })
    }
    fn start_advertiser(&self, config: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async move {
            *self.adv_config.lock().unwrap() = Some(config);
            self.advertiser_stopped.store(false, Ordering::Release);
            let session: Box<dyn BleAdvertiseSession> = Box::new(MockAdvertiser { config: self.adv_config.clone(), stopped: self.advertiser_stopped.clone() });
            Ok(session)
        })
    }
    fn start_peripheral(&self, config: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async move {
            config.validate()?;
            let state = Arc::new(MockPeripheral { lifetime: GattPeripheralLifetime::default(), config, notifications: self.notifications.clone(), subscriptions: Mutex::new(HashMap::new()) });
            *self.peripheral.lock().unwrap() = Some(state.clone());
            let session: Box<dyn GattPeripheralSession> = Box::new(PeripheralSession(state));
            Ok(session)
        })
    }
}

struct Probe(std_mpsc::Sender<TopicEnvelope>);
impl TopicHandler for Probe {
    fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
        assert_eq!(ctx.route.medium, MediumKind::Ble);
        assert_eq!(ctx.route.trust, AuthenticatedTrust::SameAccount);
        self.0.send(payload.clone())?;
        ctx.reply(vec![8], b"fixture-reply".to_vec())
    }
}

fn receive_until<T>(notifications: &std_mpsc::Receiver<Vec<u8>>, mut inspect: impl FnMut(&[u8]) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let bytes = notifications.recv_timeout(deadline.checked_duration_since(Instant::now()).unwrap()).unwrap();
        if let Some(output) = inspect(&bytes) { return output; }
    }
}

#[test]
fn native_ble_mock_peripheral_authenticates_and_routes_topics() {
    run_native_ble_mock(true);
}

#[test]
fn native_ble_mock_peripheral_reuses_authenticated_d2d_credentials() {
    run_native_ble_mock(false);
}

fn run_native_ble_mock(fresh: bool) {
    let authority = TestAuthority::new();
    let (profile, identity) = authority.identity("fixture-account");
    let (peer_profile, peer_identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-ble-native-{}", uuid::Uuid::new_v4()));
    let paths = BootstrapPaths::for_data_dir(&root);
    profile.save(&paths.profile).unwrap();
    let peer = verify_xiaomi_leaf(
        &decode_pem_certificate(peer_identity.level3_cert_pem.as_ref().unwrap()).unwrap(),
        &decode_pem_certificate(identity.level2_cert_pem.as_ref().unwrap()).unwrap(),
    ).unwrap();
    // 模拟此前已完成证书认证并合法保存的快连凭据。
    let key = [0x42; 32];
    if !fresh {
        IdentityStores::load(paths, &identity).unwrap().record_device_auth(&identity, &peer, 13, 14, key).unwrap();
    }
    let keys = DirectionalD2dKeys::from_shared_session_key(key);
    let account_hash = account_hash_for_uid(&identity.uid);
    let local_short_id = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
    let peer_short_id = ShortDeviceId::from_cert_did(&peer_identity.did).unwrap();
    let host = TestHost(HostSnapshot { revision: 1, identity_revision: 1, local_device: LocalDeviceDescriptor {
        device_id: profile.did().into(), device_name: "fixture-native-ble".into(), device_type: identity.device_type,
        local_ble_short_id: local_short_id, model_name: "测试设备".into(),
        capabilities: LocalCapabilities { business_services: vec![], mdns_extensions: vec![] },
    }, account: Some(AccountIdentity { user_id: identity.uid.clone(), account_hash }) });
    let (notifications, recv) = std_mpsc::channel();
    let driver = Arc::new(MockDriver { scope: BleEndpointScope::default(), peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)), advertiser_stopped: Arc::new(AtomicBool::new(false)), notifications });
    let mut config = EngineConfig::new(root.clone());
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(50);
    let engine = InterconnectEngine::new(config, Arc::new(host), Arc::new(TestIdentity(identity)),
        DriverSet { ble: Some(driver.clone()), wifi_p2p: None }).unwrap();
    let topic_key = TopicKey::Static(42);
    let (tx, messages) = std_mpsc::channel();
    engine.register_topic(topic_key.clone(), Arc::new(Probe(tx))).unwrap();
    let events = engine.subscribe(64);
    engine.start().unwrap();
    assert!(matches!(engine.snapshot().ble, BleStatus::Running { capabilities, .. } if capabilities.serve && capabilities.advertise_manufacturer));
    let advertisement = driver.adv_config.lock().unwrap().clone().unwrap();
    let parsed = XiaomiBleAdvertisement::parse(BleAddress::default(), None, &advertisement.manufacturer_data).unwrap();
    assert_eq!(parsed.id_hash, Some(local_short_id.to_bytes().to_vec()));
    assert_eq!(parsed.uid_hash, Some(account_hash));

    let peripheral = driver.peripheral.lock().unwrap().clone().unwrap();
    let connection = peripheral.connect(driver.scope.issue(b"fixture-peer".to_vec(), None, BleAddressKind::Unknown));
    let publish = TopicEnvelope { key: topic_key.clone(), sequence: 4, base_data: vec![7], extend_data: b"fixture-data".to_vec() };
    let sync = publish.encode_sync(&peer_short_id.to_string(), &[local_short_id.to_string()]).unwrap();
    let module = encode_typed_module_payload(PayloadModule::MessageCenter, &sync).unwrap();
    let early = encode_connected_module_payload_v2(1, &module, &keys).unwrap();
    peripheral.write(&connection, &encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &early).unwrap()).unwrap();
    assert!(messages.recv_timeout(Duration::from_millis(100)).is_err());

    let start_physical = |logical| {
        let physical = physical_sync_request(peer_profile.device_id_short_hex(), "fixture-peer", hex::encode_upper(account_hash),
            logical, false, crate::wire::netbus_frame::WIFI_CAPABILITIES_BASE);
        let physical = build_miconnect_physical_sync_request(1, physical).unwrap();
        peripheral.write(&connection, &encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &physical).unwrap()).unwrap();
    };
    let (local_id, remote_id, keys) = if fresh {
        let mut phone = GattTestPeer::new(peer_identity.clone(), true);
        let initial = phone.initial_packet();
        let logical = decode_trans_packet(&initial).unwrap().payload.to_vec();
        let remote_id = decode_miconnect_frame(&logical).unwrap().frame_v0.unwrap().logi_conn_frames[0].local_id as u8;
        start_physical(logical);
        while !phone.connected() {
            let notification = recv.recv_timeout(Duration::from_secs(5)).unwrap();
            for response in phone.consume_notification(&notification) {
                peripheral.write(&connection, &response).unwrap();
            }
        }
        (phone.server_route_id().unwrap(), remote_id, phone.keys().unwrap().clone())
    } else {
        let credential = build_same_account_certificate_credential(&peer_identity).unwrap();
        let request = encode_logi_conn_inner_frame(&message_center_request(false)).unwrap();
        let sync = encrypted_sync_info(10_000, 0x10, MESSAGE_CENTER_SYNC_SERVICE.into(), 13,
            &keys, &peer_identity.uid, &credential, &request).unwrap();
        let logical = encode_protocol_miconnect_frame(7, 0, 41, &sync_info_inner_frame(sync), None).unwrap();
        start_physical(logical);
        let local_id = receive_until(&recv, |bytes| {
            let packet = decode_trans_packet(bytes).ok()?;
            if packet.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL { return None; }
            decode_miconnect_frame(packet.payload).ok()?.frame_v0?.logi_conn_frames.into_iter().find_map(|logical| {
                if logical.remote_id != 7 || logical.logi_conn_id != 41 { return None; }
                let inner = decode_protocol_logical_frame(&logical, Some(&keys)).ok()?;
                matches!(inner.frame, Some(Frame::Response(response)) if response.status == 0 && logical.encrypt)
                    .then_some(logical.local_id as u8)
            })
        });
        (local_id, 7, keys)
    };
    let authenticated = loop {
        if let EngineEvent::PeerAuthenticated { peer } = events.recv_timeout(Duration::from_secs(5)).unwrap() { break peer; }
    };
    assert_eq!(authenticated.short_id, peer_short_id);
    assert_eq!(authenticated.cert_did, peer_identity.did);
    let connected = encode_connected_module_payload_v2(local_id, &module, &keys).unwrap();
    let plaintext = encode_phys_reuse_payload_v2(local_id, false, &module).unwrap();
    peripheral.write(&connection, &encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &plaintext).unwrap()).unwrap();
    let other_connection = peripheral.connect(driver.scope.issue(b"fixture-other".to_vec(), None, BleAddressKind::Unknown));
    peripheral.write(&other_connection, &encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected).unwrap()).unwrap();
    assert!(messages.recv_timeout(Duration::from_millis(100)).is_err());
    peripheral.lifetime.disconnect(&other_connection.id);
    peripheral.write(&connection, &encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected).unwrap()).unwrap();
    assert_eq!(messages.recv_timeout(Duration::from_secs(5)).unwrap(), publish);

    let read_topic = |bytes: &[u8]| {
        let packet = decode_trans_packet(bytes).ok()?;
        if packet.data_type != TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 { return None; }
        let (destination, true, body) = decode_phys_reuse_payload_v2(packet.payload).ok()? else { return None; };
        if destination != remote_id { return None; }
        let clear = keys.open_inbound(body).ok()?;
        let (PayloadModule::MessageCenter, sync) = decode_typed_module_payload(&clear).ok()? else { return None; };
        decode_compatible_topic_sync_records(sync).ok()?.into_iter().next().map(TopicEnvelope::from)
    };
    let reply = receive_until(&recv, read_topic);
    assert_eq!(reply.extend_data, b"fixture-reply");
    assert_eq!(reply.sequence, 5);
    engine.publish_topic(peer_short_id, topic_key.clone(), vec![2], b"fixture-publication".to_vec()).unwrap();
    assert_eq!(receive_until(&recv, read_topic).extend_data, b"fixture-publication");

    engine.set_topic_enabled(&topic_key, false).unwrap();
    peripheral.write(&connection, &encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected).unwrap()).unwrap();
    assert!(messages.recv_timeout(Duration::from_millis(100)).is_err());
    assert!(engine.publish_topic(peer_short_id, topic_key.clone(), vec![2], vec![9]).is_err());
    engine.set_topic_enabled(&topic_key, true).unwrap();

    peripheral.lifetime.disconnect(&connection.id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.snapshot().authenticated_peers.contains(&peer_short_id) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(engine.publish_topic(peer_short_id, topic_key, vec![2], vec![9]).is_err());
    assert_eq!(peripheral.write(&connection, &connected), Err(GattRequestError::Disconnected));
    engine.stop().unwrap();
    assert!(driver.advertiser_stopped.load(Ordering::Acquire));
    assert!(!peripheral.lifetime.is_active());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn stop_from_shared_tokio_worker_does_not_deadlock_on_peripheral_lifo_slot() {
    struct AsyncWorkerPeripheral {
        lifetime: GattPeripheralLifetime,
        worker: Option<tokio::task::JoinHandle<()>>,
    }

    impl GattPeripheralNotifier for AsyncWorkerPeripheral {
        fn supports_connection_target(&self) -> bool { true }
        fn connection_active(&self, id: &GattConnectionId) -> bool {
            self.lifetime.connection_endpoint(id).is_some()
        }
        fn queue_notifications(&self, _: Vec<GattNotification>) -> GattResult<()> { Ok(()) }
    }

    impl GattPeripheralSession for AsyncWorkerPeripheral {
        fn deactivate(&self) {
            self.lifetime.invalidate();
        }
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.lifetime.invalidate();
                if let Some(worker) = self.worker.take() {
                    let _ = worker.await;
                }
            })
        }
    }

    struct AsyncPeripheralDriver {
        ready_tx: Mutex<Option<std_mpsc::Sender<()>>>,
    }

    impl GattConnector for AsyncPeripheralDriver {
        fn endpoint_for_address(&self, _: BleAddress) -> Option<BleEndpoint> { None }
        fn owns_endpoint(&self, _: &BleEndpoint) -> bool { false }
        fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> { Box::pin(async { false }) }
        fn open<'a>(
            &'a self,
            _: BleEndpoint,
            _: ConnectionAdmission<'a>,
            _: &'a dyn crate::driver_api::BlePeerPolicy,
        ) -> BoxFuture<'a, Result<GattConnection>> {
            Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
        }
    }

    impl BleDriver for AsyncPeripheralDriver {
        fn capabilities(&self) -> BleCapabilities {
            BleCapabilities { serve: true, ..Default::default() }
        }
        fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
        fn start_scanner(&self, _: BleScanConfig) -> BoxFuture<'_, Result<Box<dyn BleScanSession>>> {
            Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
        }
        fn start_advertiser(&self, _: BleAdvConfig) -> BoxFuture<'_, Result<Box<dyn BleAdvertiseSession>>> {
            Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
        }
        fn start_peripheral(&self, config: GattServiceConfig) -> BoxFuture<'_, Result<Box<dyn GattPeripheralSession>>> {
            Box::pin(async move {
                config.validate()?;
                let lifetime = GattPeripheralLifetime::default();
                let worker_lifetime = lifetime.clone();
                let ready = self.ready_tx.lock().unwrap().take();
                let worker = tokio::spawn(async move {
                    if let Some(tx) = ready {
                        let _ = tx.send(());
                    }
                    worker_lifetime.stopped().await;
                });
                Ok(Box::new(AsyncWorkerPeripheral {
                    lifetime,
                    worker: Some(worker),
                }) as Box<dyn GattPeripheralSession>)
            })
        }
    }

    let authority = TestAuthority::new();
    let (_, identity) = authority.identity("fixture-lifo-account");
    let root = std::env::temp_dir().join(format!("sdk-ble-lifo-fixture-{}", uuid::Uuid::new_v4()));
    let host = Arc::new(TestHost(HostSnapshot {
        revision: 1,
        identity_revision: 1,
        account: None,
        local_device: LocalDeviceDescriptor {
            device_id: "fixture-lifo-device".into(),
            device_name: "测试设备".into(),
            device_type: 4,
            local_ble_short_id: ShortDeviceId::from_bytes([1, 2, 3, 4]),
            model_name: "fixture".into(),
            capabilities: LocalCapabilities {
                business_services: Vec::new(),
                mdns_extensions: Vec::new(),
            },
        },
    }));
    let driver = Arc::new(AsyncPeripheralDriver {
        ready_tx: Mutex::new(None),
    });
    let mut config = EngineConfig::new(root.clone());
    config.network.discovery_enabled = false;
    config.network.manage_wlan = false;
    config.shutdown_timeout = Duration::from_secs(2);
    let engine = Arc::new(
        InterconnectEngine::new(
            config,
            host,
            Arc::new(TestIdentity(identity)),
            DriverSet {
                ble: Some(driver.clone()),
                wifi_p2p: None,
            },
        )
        .unwrap(),
    );

    // 场景 1：先在共享 Tokio worker 上同步调用 request_stop()（模拟 notify_host_changed 将外设任务唤醒到 lifo_slot），
    // 再紧接着在同一 worker 上不 yield 直接调用 stop()，不得触发 2 秒关闭超时。
    // 场景 2：直接在共享 Tokio worker 上调用 stop()，同样不得触发关闭超时。
    for call_request_stop_first in [true, false] {
        let (ready_tx, ready_rx) = std_mpsc::channel();
        *driver.ready_tx.lock().unwrap() = Some(ready_tx);
        engine.start().unwrap();
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let engine_for_worker = Arc::clone(&engine);
        let outcome = crate::util::async_rt::block_on(async move {
            crate::util::async_rt::spawn(async move {
                if call_request_stop_first {
                    engine_for_worker.request_stop();
                }
                engine_for_worker.stop()
            })
            .await
            .unwrap()
        });
        assert!(
            outcome.is_ok(),
            "在共享 Tokio worker 上停止带异步外设任务的引擎不应超时: {outcome:?}"
        );
        assert_eq!(engine.snapshot().state, crate::sdk::EngineState::Stopped);
    }

    let _ = std::fs::remove_dir_all(root);
}
