use super::*;
use crate::continuity::{
    auth::adv_key_store::AdvKeyStore,
    identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority},
    wire::{adv_crypto::AdvertisingEncryptor, message_center::decode_static_topic_message},
};
use crate::services::clipboard::topic_payload::MessageDataPayload;
use interconnect_core::{
    driver_api::{
        BleAdapterInfo, BleAddress, BleAdvConfig, BleAdvertiseSession, BleCapabilities, BleDriver,
        BleEndpoint, BleScanConfig, BleScanSession, BoxFuture, ConnectionAdmission, GattConnection,
        GattConnector, GattPeripheralSession, GattServiceConfig,
    },
    sdk::{
        EngineConfig,
        ble::{BleDriverFactory, XiaomiBleAdvertisement},
    },
};
use std::{
    net::{Ipv4Addr, UdpSocket},
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

struct AdvertisingDriver(mpsc::Sender<Vec<u8>>);

impl BleDriverFactory for AdvertisingDriver {
    fn open(&self) -> BoxFuture<'_, anyhow::Result<Arc<dyn BleDriver>>> {
        Box::pin(async { Ok(Arc::new(Self(self.0.clone())) as Arc<dyn BleDriver>) })
    }
}

impl GattConnector for AdvertisingDriver {
    fn endpoint_for_address(&self, _: BleAddress) -> Option<BleEndpoint> {
        None
    }
    fn owns_endpoint(&self, _: &BleEndpoint) -> bool {
        false
    }
    fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn open<'a>(
        &'a self,
        _: BleEndpoint,
        _: ConnectionAdmission<'a>,
        _: &'a dyn interconnect_core::driver_api::BlePeerPolicy,
    ) -> BoxFuture<'a, anyhow::Result<GattConnection>> {
        Box::pin(async { anyhow::bail!("模拟驱动没有中心端连接") })
    }
}

impl BleDriver for AdvertisingDriver {
    fn capabilities(&self) -> BleCapabilities {
        BleCapabilities {
            advertise_manufacturer: true,
            extended_advertising: true,
            ..Default::default()
        }
    }
    fn local_adapter_info(&self) -> Option<BleAdapterInfo> {
        None
    }
    fn start_scanner(
        &self,
        _: BleScanConfig,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn BleScanSession>>> {
        Box::pin(async { anyhow::bail!("模拟驱动没有扫描器") })
    }
    fn start_advertiser(
        &self,
        config: BleAdvConfig,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn BleAdvertiseSession>>> {
        Box::pin(async move {
            let mut session = Self(self.0.clone());
            session.update(config).await?;
            Ok(Box::new(session) as Box<dyn BleAdvertiseSession>)
        })
    }
    fn start_peripheral(
        &self,
        _: GattServiceConfig,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn GattPeripheralSession>>> {
        Box::pin(async { anyhow::bail!("模拟驱动没有 GATT 外设") })
    }
}

impl BleAdvertiseSession for AdvertisingDriver {
    fn extended_supported(&self) -> bool {
        true
    }
    fn update(&mut self, config: BleAdvConfig) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let Some((_, bytes)) = config.extended_service_data {
                let adv = XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes)
                    .unwrap();
                // 空业务广播的 A2 使用恰好 8 字节的协议占位。
                if let Some(payload) = adv.fcc0_a2_payload.filter(|payload| payload.len() > 8) {
                    self.0.send(payload)?;
                }
            }
            Ok(())
        })
    }
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct Fixture {
    runtime: Arc<Runtime>,
    root: PathBuf,
    blocker: Option<UdpSocket>,
    packets: mpsc::Receiver<Vec<u8>>,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "runtime-clipboard-fixture-{}",
            uuid::Uuid::new_v4()
        ));
        let (profile, identity) = TestAuthority::new().identity("fixture-clipboard-account");
        let paths = BootstrapPaths::for_data_dir(&root);
        profile.save(&paths.profile).unwrap();
        identity.save(&paths.identity).unwrap();
        let mut config = crate::host::config::AppConfig::load_readonly(&root);
        config.cross_device_flow_enabled = true;
        config.clipboard_sync_enabled = true;
        let db = Arc::new(crate::host::storage::Database::open(&config.db_path()).unwrap());
        let blocker = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let mut engine_config = EngineConfig::new(root.clone());
        engine_config.network.manage_wlan = true;
        engine_config.network.discovery_enabled = false;
        engine_config.network.bind_port = blocker.local_addr().unwrap().port();
        let (tx, packets) = mpsc::channel();
        let runtime = Runtime::from_parts_with_engine(
            config,
            db,
            Some(profile.device_id_short_hex()),
            engine_config,
            Some(Arc::new(AdvertisingDriver(tx))),
        )
        .unwrap();
        runtime
            .sdk_host
            .replace_account(Some(&identity.uid))
            .unwrap();
        Self {
            runtime,
            root,
            blocker: Some(blocker),
            packets,
        }
    }

    fn enroll(&self) {
        self.runtime.sdk_host.identity_ready(None).unwrap();
        self.runtime.engine.notify_host_changed().unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn occupied_wlan_does_not_block_desktop_ble_clipboard_publication() {
    let mut fixture = Fixture::new();
    let runtime = &fixture.runtime;
    fixture.enroll();
    runtime.start_unified_service().unwrap();
    let snapshot = runtime.engine.snapshot();
    assert!(snapshot.wlan_endpoint.is_none());
    assert!(snapshot.wlan_listener_error.is_some());
    assert!(runtime.engine.ble_advertisement_publisher().is_some());
    let service = runtime.service_api_snapshot_typed();
    assert!(service.service_requested && service.service_running);
    assert!(!service.listener_running);
    assert!(!service.transport_ready);

    let text = "fixture short clipboard";
    assert_eq!(runtime.send_xiaomi_text(text), Ok(()));
    let packet = fixture
        .packets
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let key =
        AdvKeyStore::read_local_key(&BootstrapPaths::for_data_dir(&fixture.root).adv_keys).unwrap();
    let clear = AdvertisingEncryptor::new(&key, 1)
        .decrypt_fcc0_payload(&packet)
        .unwrap();
    let mut frame = vec![0];
    frame.extend_from_slice(&clear);
    let record = decode_static_topic_message(&frame).unwrap().pop().unwrap();
    assert_eq!(
        record.topic_id,
        crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID
    );
    let message = TopicMessage::from_message_data(&MessageDataPayload {
        base_data: record.base_data,
        extend_data: record.extend_data,
    })
    .unwrap();
    assert_eq!(message.get_text(), Some(text));
    {
        let publications = runtime.clipboard.outbound.snapshots();
        assert_eq!(publications.len(), 1);
        assert_eq!(publications[0].sequence, message.base.sequence_id);
        assert!(publications[0].peers.is_empty());
        assert!(publications[0].ble_advertisement_submitted);
    }

    let old = runtime.engine.ble_advertisement_publisher().unwrap();
    let long_text =
        "x".repeat(crate::services::clipboard::topic_payload::INLINE_TEXT_LIMIT_BYTES + 1);
    assert_eq!(runtime.send_xiaomi_text(&long_text), Err(-2));
    let file = fixture.root.join("fixture-file.bin");
    std::fs::write(&file, b"fixture contents").unwrap();
    assert_eq!(
        runtime.send_xiaomi_file(file.to_str().unwrap(), None),
        Err(-2)
    );
    assert!(fixture.packets.try_recv().is_err());

    runtime.stop_unified_service();
    assert_eq!(runtime.send_xiaomi_text(text), Err(-2));
    assert!(old.publish_a2(packet).is_err());
    assert!(!runtime.service_api_snapshot_typed().service_running);
    drop(fixture.blocker.take());
    runtime.start_unified_service().unwrap();
    assert!(runtime.service_api_snapshot_typed().listener_running);
    assert_eq!(runtime.send_xiaomi_text(&long_text), Ok(()));
    assert!(fixture.packets.recv_timeout(Duration::from_secs(2)).is_ok());
    assert_eq!(
        runtime.send_xiaomi_file(file.to_str().unwrap(), None),
        Ok(())
    );
    assert!(fixture.packets.recv_timeout(Duration::from_secs(2)).is_ok());
}

#[test]
fn discovery_and_account_replacement_cannot_publish_with_disk_key() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    fixture.enroll();
    runtime.start_unified_service().unwrap();
    let old = runtime.engine.ble_advertisement_publisher().unwrap();
    runtime
        .sdk_host
        .replace_account(Some("fixture-replacement-account"))
        .unwrap();
    runtime.engine.notify_host_changed().unwrap();
    runtime.ensure_realtime_service().unwrap();
    assert!(!runtime.engine.snapshot().local_identity_ready);
    assert!(
        BootstrapPaths::for_data_dir(&fixture.root)
            .adv_keys
            .exists()
    );
    assert_eq!(runtime.send_xiaomi_text("fixture private text"), Err(-2));
    assert!(old.publish_a2(vec![1; 8]).is_err());
    assert!(runtime.clipboard.outbound.snapshots().is_empty());
    assert!(fixture.packets.try_recv().is_err());
}
