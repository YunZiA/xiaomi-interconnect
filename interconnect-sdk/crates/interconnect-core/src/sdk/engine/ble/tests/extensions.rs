//! 验证宿主 BLE 扩展和原生角色绑定在同一 SDK 代次。

use super::*;
use crate::{driver_api::{GattCharacteristicDefinition, GattPeripheralHandler, GattServiceDefinition}, sdk::ble::BleDriverFactory};
use crate::{sdk::{host_adapter::HostAdapter, EngineState}, identity::cert_enrol::DeviceIdentity};
use std::sync::atomic::AtomicUsize;

struct DriverFactory {
    driver: Arc<MockDriver>,
    calls: AtomicUsize,
}

impl BleDriverFactory for DriverFactory {
    fn open(&self) -> BoxFuture<'_, Result<Arc<dyn BleDriver>>> {
        Box::pin(async {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.driver.clone() as Arc<dyn BleDriver>)
        })
    }
}

struct ExtensionHandler;
impl GattPeripheralHandler for ExtensionHandler {}

#[test]
fn extension_services_and_a2_follow_native_generation() {
    let authority = TestAuthority::new();
    let (profile, identity) = authority.identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-ble-extensions-{}", uuid::Uuid::new_v4()));
    profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
    let short_id = ShortDeviceId::from_cert_did(&identity.did).unwrap();
    let account_hash = account_hash_for_uid(&identity.uid);
    let host = TestHost(HostSnapshot { revision: 1, identity_revision: 1,
        local_device: LocalDeviceDescriptor { device_id: profile.did().into(), device_name: "fixture-extension".into(),
            device_type: identity.device_type, local_ble_short_id: short_id, model_name: "测试设备".into(),
            capabilities: LocalCapabilities { business_services: vec![], mdns_extensions: vec![] } },
        account: Some(AccountIdentity { user_id: identity.uid.clone(), account_hash }) });
    let (notifications, _recv) = std_mpsc::channel();
    let driver = Arc::new(MockDriver {
        scope: BleEndpointScope::default(), peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)), advertiser_stopped: Arc::new(AtomicBool::new(false)), notifications,
    });
    let factory = Arc::new(DriverFactory { driver: driver.clone(), calls: AtomicUsize::new(0) });
    let mut config = EngineConfig::new(root.clone());
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(50);
    let engine = InterconnectEngine::new(config, Arc::new(host), Arc::new(TestIdentity(identity)), DriverSet::default()).unwrap();
    engine.register_ble_driver_factory(factory.clone()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let custom_service = 0x9f9f9f9f_aabb_4def_8abc_121212121212u128;
    engine.register_ble_peripheral_factory(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        vec![GattServiceDefinition { uuid: custom_service, primary: true, advertise_connectable: false,
            characteristics: vec![GattCharacteristicDefinition { uuid: custom_service + 1, write: true, ..Default::default() }],
            handler: Arc::new(ExtensionHandler) }]
    })).unwrap();
    engine.start().unwrap();
    assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let peripheral = driver.peripheral.lock().unwrap().clone().unwrap();
    assert_eq!(peripheral.config.services.iter().filter(|service| service.uuid == custom_service).count(), 1);
    assert_eq!(peripheral.service().uuid, XIAOMI_BLE_SERVICE_UUID_FCC0.as_u128());
    assert!(engine.register_ble_peripheral_factory(Arc::new(Vec::new)).is_err());
    let publisher = engine.ble_advertisement_publisher().unwrap();
    let payload = vec![1, 2, 3, 4, 5, 6, 7, 8];
    let default_payload = driver.adv_config.lock().unwrap().clone().unwrap().extended_service_data;
    assert!(publisher.publish_a2(vec![1; 7]).is_err());
    assert!(publisher.publish_a2(vec![0; 256]).is_err());
    publisher.publish_a2(payload.clone()).unwrap();
    let parse = || {
        let bytes = driver.adv_config.lock().unwrap().as_ref().unwrap().extended_service_data.clone().unwrap().1;
        XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let advertisement = parse();
        assert_eq!(advertisement.id_hash, Some(short_id.to_bytes().to_vec()));
        assert_eq!(advertisement.uid_hash, Some(account_hash));
        if advertisement.fcc0_a2_payload == Some(payload.clone()) { break; }
        assert!(Instant::now() < deadline, "广播工作者未消费扩展数据");
        std::thread::sleep(Duration::from_millis(10));
    }
    publisher.refresh().unwrap();
    assert_eq!(parse().fcc0_a2_payload, Some(payload.clone()));
    engine.stop().unwrap();
    assert_eq!(publisher.publish_a2(payload.clone()).unwrap_err().code(), crate::sdk::SdkErrorCode::Disconnected);
    assert!(engine.ble_advertisement_publisher().is_none());
    engine.start().unwrap();
    assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_ne!(engine.ble_advertisement_publisher().unwrap().generation(), publisher.generation());
    assert_eq!(driver.adv_config.lock().unwrap().as_ref().unwrap().extended_service_data, default_payload);
    assert_eq!(publisher.publish_a2(payload).unwrap_err().code(), crate::sdk::SdkErrorCode::Disconnected);
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

struct StartupHost {
    state: Mutex<HostSnapshot>,
    panic_next: AtomicBool,
}

impl HostAdapter for StartupHost {
    fn snapshot(&self) -> HostSnapshot {
        if self.panic_next.swap(false, Ordering::SeqCst) { panic!("模拟宿主快照异常"); }
        self.state.lock().unwrap().clone()
    }
    fn hardware_descriptor(&self) -> crate::sdk::HardwareDescriptor {
        ["fixture", "fixture", "fixture", "fixture"].map(String::from).into()
    }
    fn local_interfaces(&self) -> Vec<crate::sdk::host_adapter::LocalInterfaceInfo> { Vec::new() }
    fn local_network_identity(&self) -> crate::sdk::host_adapter::LocalNetworkIdentity { Default::default() }
}

fn startup_fixture() -> (std::path::PathBuf, Arc<StartupHost>, DeviceIdentity) {
    let (profile, identity) = TestAuthority::new().identity("fixture-account");
    let root = std::env::temp_dir().join(format!("sdk-start-regression-{}", uuid::Uuid::new_v4()));
    profile.save(&BootstrapPaths::for_data_dir(&root).profile).unwrap();
    let host = Arc::new(StartupHost {
        state: Mutex::new(HostSnapshot { revision: 1, identity_revision: 1,
            local_device: LocalDeviceDescriptor { device_id: profile.did().into(), device_name: "initial".into(),
                device_type: identity.device_type, local_ble_short_id: ShortDeviceId::from_cert_did(&identity.did).unwrap(),
                model_name: "fixture".into(), capabilities: LocalCapabilities { business_services: vec![], mdns_extensions: vec![] } },
            account: Some(AccountIdentity { user_id: identity.uid.clone(), account_hash: account_hash_for_uid(&identity.uid) }) }),
        panic_next: AtomicBool::new(false),
    });
    (root, host, identity)
}

fn startup_config(root: &std::path::Path) -> EngineConfig {
    let mut config = EngineConfig::new(root.to_path_buf());
    config.network.discovery_enabled = false;
    config.network.bind_port = 0;
    config.network.accept_timeout = Duration::from_millis(50);
    config
}

fn startup_driver() -> Arc<MockDriver> {
    let (notifications, _) = std_mpsc::channel();
    Arc::new(MockDriver { scope: BleEndpointScope::default(), peripheral: Mutex::new(None),
        adv_config: Arc::new(Mutex::new(None)), advertiser_stopped: Arc::new(AtomicBool::new(false)), notifications })
}

struct GatedFactory {
    entered: std_mpsc::Sender<()>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    driver: Option<Arc<MockDriver>>,
}

impl BleDriverFactory for GatedFactory {
    fn open(&self) -> BoxFuture<'_, Result<Arc<dyn BleDriver>>> {
        let release = self.release.lock().unwrap().take();
        Box::pin(async move {
            let _ = self.entered.send(());
            if let Some(release) = release { release.await?; }
            self.driver.clone().map(|driver| driver as Arc<dyn BleDriver>).context("模拟适配器不可用")
        })
    }
}

#[test]
fn startup_panics_release_lifecycle_and_allow_restart() {
    let (root, host, identity) = startup_fixture();
    let driver = startup_driver();
    let engine = InterconnectEngine::new(startup_config(&root), host.clone(), Arc::new(TestIdentity(identity)),
        DriverSet { ble: Some(driver), wifi_p2p: None }).unwrap();
    let panic_factory = Arc::new(AtomicBool::new(true));
    let flag = panic_factory.clone();
    engine.register_ble_peripheral_factory(Arc::new(move || {
        if flag.swap(false, Ordering::SeqCst) { panic!("模拟外设工厂异常"); }
        Vec::new()
    })).unwrap();
    host.panic_next.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.start())).is_err());
        assert_eq!(engine.snapshot().state, EngineState::Stopped);
        assert!(engine.inner.lifecycle.lock().unwrap().worker_ids.is_empty());
        assert!(engine.ble_sessions().is_none());
    }
    engine.start().unwrap();
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn stop_cancels_pending_ble_factory_without_waiting_for_native_open() {
    let (root, host, identity) = startup_fixture();
    let engine = Arc::new(InterconnectEngine::new(startup_config(&root), host, Arc::new(TestIdentity(identity)), DriverSet::default()).unwrap());
    let (entered, observed) = std_mpsc::channel();
    let (_release, waiting) = tokio::sync::oneshot::channel();
    engine.register_ble_driver_factory(Arc::new(GatedFactory { entered, release: Mutex::new(Some(waiting)), driver: None })).unwrap();
    let starter = engine.clone();
    let (complete, result) = std_mpsc::channel();
    let worker = std::thread::spawn(move || { let _ = complete.send(starter.start()); });
    observed.recv_timeout(Duration::from_secs(2)).unwrap();
    engine.request_stop();
    assert_eq!(result.recv_timeout(Duration::from_secs(2)).unwrap().unwrap_err().code(), crate::sdk::SdkErrorCode::Cancelled);
    worker.join().unwrap();
    assert_eq!(engine.snapshot().state, EngineState::Stopped);
    assert!(engine.inner.lifecycle.lock().unwrap().worker_ids.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn startup_applies_name_changed_while_ble_factory_is_pending() {
    let (root, host, identity) = startup_fixture();
    let driver = startup_driver();
    let engine = Arc::new(InterconnectEngine::new(startup_config(&root), host.clone(), Arc::new(TestIdentity(identity)), DriverSet::default()).unwrap());
    let (entered, observed) = std_mpsc::channel();
    let (release, waiting) = tokio::sync::oneshot::channel();
    engine.register_ble_driver_factory(Arc::new(GatedFactory { entered, release: Mutex::new(Some(waiting)), driver: Some(driver.clone()) })).unwrap();
    let starter = engine.clone();
    let worker = std::thread::spawn(move || starter.start());
    observed.recv_timeout(Duration::from_secs(2)).unwrap();
    {
        let mut state = host.state.lock().unwrap();
        state.revision += 1;
        state.local_device.device_name = "renamed".into();
    }
    engine.notify_host_changed().unwrap();
    release.send(()).unwrap();
    worker.join().unwrap().unwrap();
    {
        let lifecycle = engine.inner.lifecycle.lock().unwrap();
        let auth = lifecycle.run.as_ref().unwrap().authenticated.as_ref().unwrap();
        assert_eq!(auth.published.lock().unwrap().1.device_name, "renamed");
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let config = driver.adv_config.lock().unwrap().clone().unwrap();
        let encoded = config.extended_service_data.as_ref().unwrap();
        // FCC0 的兼容发现解析器只识别特定名称形状；直接检查实际发送的名称字段。
        if encoded.1.windows(b"renamed".len()).any(|bytes| bytes == b"renamed") { break; }
        assert!(Instant::now() < deadline, "启动期间改名未刷新 BLE 广播");
        std::thread::sleep(Duration::from_millis(10));
    }
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn occupied_wlan_and_failed_ble_factory_never_report_running() {
    let (root, host, identity) = startup_fixture();
    let blocker = std::net::UdpSocket::bind(std::net::SocketAddr::from(([0, 0, 0, 0], 0))).unwrap();
    let mut config = startup_config(&root);
    config.network.bind_port = blocker.local_addr().unwrap().port();
    let engine = InterconnectEngine::new(config, host, Arc::new(TestIdentity(identity)), DriverSet::default()).unwrap();
    let (entered, _) = std_mpsc::channel();
    engine.register_ble_driver_factory(Arc::new(GatedFactory { entered, release: Mutex::new(None), driver: None })).unwrap();
    assert_eq!(engine.start().unwrap_err().code(), crate::sdk::SdkErrorCode::Transport);
    assert_eq!(engine.snapshot().state, EngineState::Stopped);
    assert!(engine.inner.lifecycle.lock().unwrap().worker_ids.is_empty());
    drop(blocker);
    engine.start().unwrap();
    assert!(engine.snapshot().wlan_endpoint.is_some());
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}
