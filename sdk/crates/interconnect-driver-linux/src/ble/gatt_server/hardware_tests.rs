//! 仅用于手工真机验收的独立测试服务，不使用宿主身份或任何业务载荷。

use super::super::LinuxBleBackend;
use super::super::backend::{Advertisement, Backend, release_registration};
use super::*;
use interconnect_core::driver_api::{BoxFuture, GattPeripheralHandler};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    time::Duration,
};

const SERVICE_UUID: u128 = 0x12345678_9abc_4def_8000_000000000001;
const CHARACTERISTIC_UUID: u128 = 0x12345678_9abc_4def_8000_000000000002;

#[derive(Default)]
struct ProbeHandler {
    accepted: Mutex<HashSet<GattConnectionId>>,
}

impl GattPeripheralHandler for ProbeHandler {
    fn on_write<'a>(
        &'a self,
        ctx: &'a GattWriteContext,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, GattResult<()>> {
        Box::pin(async move {
            let [label @ (b'A' | b'B')] = bytes else {
                return Err(GattRequestError::Failed);
            };
            let label = *label;
            ctx.notifier.notify(vec![GattNotification {
                service_uuid: SERVICE_UUID,
                characteristic_uuid: CHARACTERISTIC_UUID,
                target: GattNotificationTarget::Connection(ctx.connection.id.clone()),
                reset_sequence: false,
                frames: Arc::new(move |capacity, seq| {
                    // 第一帧为标签、实际可写容量、连接级序号；第二帧占满可写容量以检查协商结果。
                    let capacity = capacity.min(u16::MAX as usize);
                    let mut summary = vec![label];
                    summary.extend_from_slice(&(capacity as u16).to_be_bytes());
                    summary.extend_from_slice(&seq.to_be_bytes());
                    vec![summary, vec![label; capacity]]
                }),
                inter_fragment_delay: Duration::from_millis(15),
                after_batch_delay: Duration::ZERO,
            }])?;
            self.accepted
                .lock()
                .unwrap()
                .insert(ctx.connection.id.clone());
            println!("测试标签 {} 已入对应订阅队列", char::from(label));
            Ok(())
        })
    }
}

fn probe_config(handler: Arc<ProbeHandler>) -> GattServiceConfig {
    GattServiceConfig {
        services: vec![GattServiceDefinition {
            uuid: SERVICE_UUID,
            primary: true,
            advertise_connectable: true,
            characteristics: vec![GattCharacteristicDefinition {
                uuid: CHARACTERISTIC_UUID,
                write: true,
                notify: GattNotifyMode::Managed,
                notification_queue_capacity: 8,
                ..Default::default()
            }],
            handler,
        }],
    }
}

fn probe_advertisement() -> Advertisement {
    Advertisement {
        service_uuids: BTreeSet::from([Uuid::from_u128(SERVICE_UUID)]),
        local_name: Some("SDK".into()),
        discoverable: Some(true),
        service_data: BTreeMap::new(),
        manufacturer_data: BTreeMap::new(),
        timeout: None,
        min_interval: None,
        max_interval: None,
    }
}

#[tokio::test]
#[ignore = "须由两台自有 BLE 客户端同时订阅并人工核验收包"]
async fn manual_acquire_notify_two_devices() {
    let backend = Backend::connect(LinuxBleBackend::default(), "获取测试适配器失败")
        .await
        .unwrap();
    let adapter = backend.adapter().clone();
    assert!(adapter.info().await.unwrap().powered, "请先开启蓝牙适配器");
    let handler = Arc::new(ProbeHandler::default());
    let config = probe_config(handler.clone());
    let mut server = GattServer::start(
        adapter.clone(),
        BleEndpointScope::default(),
        config,
        LinuxNotificationMode::VerifiedAcquireNotify,
    )
    .await
    .unwrap();
    let mut advertisement = Some(
        adapter
            .register_broadcast(probe_advertisement())
            .await
            .unwrap(),
    );
    println!("测试服务已注册，等待 120 秒；两台客户端订阅后分别写入 ASCII A/B。");
    tokio::time::sleep(Duration::from_secs(120)).await;
    release_registration(&mut advertisement).await;
    server.stop().await;
    assert!(
        handler.accepted.lock().unwrap().len() >= 2,
        "未观察到至少两个成功投递的连接"
    );
    println!("已观察到多个订阅连接；必须另外人工确认两个客户端各自只收到自己的标签及数据。");
}

#[tokio::test]
#[ignore = "需要本机 BlueZ 系统总线，仅执行只读探测"]
async fn manual_adapter_probe() {
    let info = super::super::probe_adapter_info().await.unwrap();
    assert!(info.address.is_some(), "本机缺少有效控制器地址");
    println!("BlueZ 适配器属性读取通过");
}

#[tokio::test]
#[ignore = "需要本机蓝牙适配器，短暂注册虚构 GATT 服务及广播"]
async fn manual_role_registration_probe() {
    let backend = Backend::connect(LinuxBleBackend::default(), "获取测试适配器失败")
        .await
        .unwrap();
    let adapter = backend.adapter().clone();
    assert!(adapter.info().await.unwrap().powered, "请先开启蓝牙适配器");
    for mode in [
        LinuxNotificationMode::CompatibleBroadcast,
        LinuxNotificationMode::VerifiedAcquireNotify,
    ] {
        let mut server = GattServer::start(
            adapter.clone(),
            BleEndpointScope::default(),
            probe_config(Arc::new(ProbeHandler::default())),
            mode,
        )
        .await
        .unwrap();
        let mut advertisement = Some(
            adapter
                .register_broadcast(probe_advertisement())
                .await
                .unwrap(),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        release_registration(&mut advertisement).await;
        server.stop().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("兼容通知与 AcquireNotify 两种 GATT 注册及广播启动通过");
}

#[tokio::test]
#[ignore = "需要本机蓝牙适配器，短暂开启并撤销自己的 LE 发现租约"]
async fn manual_discovery_probe() {
    let backend = Backend::connect(LinuxBleBackend::default(), "获取测试适配器失败")
        .await
        .unwrap();
    let adapter = backend.adapter();
    assert!(adapter.info().await.unwrap().powered, "请先开启蓝牙适配器");
    adapter.set_discovery_filter(false).await.unwrap();
    for _ in 0..2 {
        let stream = tokio::time::timeout(Duration::from_secs(10), adapter.discover_devices())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(stream);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    println!("LE 发现租约连续开启与释放通过");
}
