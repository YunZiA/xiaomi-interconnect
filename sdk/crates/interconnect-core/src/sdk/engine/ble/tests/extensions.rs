//! 验证宿主 BLE 扩展和原生角色绑定在同一 SDK 代次。

use super::*;
use crate::{driver_api::{GattCharacteristicDefinition, GattPeripheralHandler, GattServiceDefinition}, sdk::ble::BleDriverFactory};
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
    let default_payload = driver.adv_config.lock().unwrap().clone().unwrap().fcc0_service_data;
    assert!(publisher.publish_a2(vec![1; 7]).is_err());
    assert!(publisher.publish_a2(vec![0; 256]).is_err());
    publisher.publish_a2(payload.clone()).unwrap();
    let parse = || {
        let bytes = driver.adv_config.lock().unwrap().as_ref().unwrap().fcc0_service_data.clone().unwrap();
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
    assert!(publisher.publish_a2(payload.clone()).is_err());
    assert!(engine.ble_advertisement_publisher().is_none());
    engine.start().unwrap();
    assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_ne!(engine.ble_advertisement_publisher().unwrap().generation(), publisher.generation());
    assert_eq!(driver.adv_config.lock().unwrap().as_ref().unwrap().fcc0_service_data, default_payload);
    assert!(publisher.publish_a2(payload).is_err());
    engine.stop().unwrap();
    let _ = std::fs::remove_dir_all(root);
}
