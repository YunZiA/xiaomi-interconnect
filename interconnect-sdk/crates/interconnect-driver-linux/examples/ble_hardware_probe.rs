//! Linux BLE 手动真机验收探针，仅在人工接入本机 BlueZ 硬件时按需运行。
//!
//! 用法（在 `interconnect-sdk/` 目录执行）：
//! - `cargo run -p interconnect-driver-linux --example ble_hardware_probe -- adapter`
//! - `cargo run -p interconnect-driver-linux --example ble_hardware_probe -- roles`
//! - `cargo run -p interconnect-driver-linux --example ble_hardware_probe -- discovery`
//! - `cargo run -p interconnect-driver-linux --example ble_hardware_probe -- acquire-notify`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("ble_hardware_probe 仅支持在 Linux 宿主上运行");
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use interconnect_core::driver_api::{
        BleAdvConfig, BleDriver, BleScanConfig, BleScanMode, BoxFuture,
        GattCharacteristicDefinition, GattConnectionId, GattNotification, GattNotificationTarget,
        GattNotifyMode, GattPeripheralHandler, GattRequestError, GattResult, GattServiceConfig,
        GattServiceDefinition, GattWriteContext,
    };
    use interconnect_driver_linux::ble::{
        probe_adapter_info, LinuxBleDriver, LinuxNotificationMode,
    };
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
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
                    .unwrap_or_else(|err| err.into_inner())
                    .insert(ctx.connection.id.clone());
                println!("测试标签 {} 已入对应订阅队列", char::from(label));
                Ok(())
            })
        }
    }

    fn probe_service_config(handler: Arc<ProbeHandler>) -> GattServiceConfig {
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

    fn probe_adv_config() -> BleAdvConfig {
        BleAdvConfig {
            // 与驱动测试共用虚构厂商标识，探针不携带真实设备或账号数据。
            manufacturer_id: 0xffff,
            manufacturer_data: vec![0],
            legacy_service_uuid: uuid::Uuid::from_u128(SERVICE_UUID),
            extended_service_data: None,
            local_name: Some("SDK".into()),
        }
    }

    let mode = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "adapter".to_owned());

    match mode.as_str() {
        "adapter" => {
            let info = probe_adapter_info().await?;
            anyhow::ensure!(info.address.is_some(), "本机缺少有效控制器地址");
            println!("BlueZ 适配器属性读取通过: {info:?}");
        }
        "roles" => {
            for notify_mode in [
                LinuxNotificationMode::CompatibleBroadcast,
                LinuxNotificationMode::VerifiedAcquireNotify,
            ] {
                let driver = LinuxBleDriver::with_notification_mode(notify_mode).await?;
                let mut server = driver
                    .start_peripheral(probe_service_config(Arc::new(ProbeHandler::default())))
                    .await?;
                let mut adv = driver.start_advertiser(probe_adv_config()).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                adv.stop().await;
                server.stop().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            println!("兼容通知与 AcquireNotify 两种 GATT 注册及广播启动通过");
        }
        "discovery" => {
            let driver = LinuxBleDriver::new().await?;
            for _ in 0..2 {
                let (observations, mut rx) = tokio::sync::mpsc::channel(1);
                let mut scanner = driver
                    .start_scanner(BleScanConfig {
                        mode: BleScanMode::LowPower,
                        filter: Default::default(),
                        observations,
                    })
                    .await?;
                // 只验证发现租约，持续消费观察结果以免阻塞扫描任务，不要求附近有设备。
                let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
                while let Ok(Some(_)) = tokio::time::timeout_at(deadline, rx.recv()).await {}
                scanner.stop().await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            println!("LE 发现租约连续开启与释放通过");
        }
        "acquire-notify" => {
            let driver = LinuxBleDriver::with_notification_mode(
                LinuxNotificationMode::VerifiedAcquireNotify,
            )
            .await?;
            let handler = Arc::new(ProbeHandler::default());
            let mut server = driver
                .start_peripheral(probe_service_config(handler.clone()))
                .await?;
            let mut adv = driver.start_advertiser(probe_adv_config()).await?;
            println!("测试服务已注册，等待 120 秒；两台客户端订阅后分别写入 ASCII A/B。");
            tokio::time::sleep(Duration::from_secs(120)).await;
            adv.stop().await;
            server.stop().await;
            let count = handler
                .accepted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .len();
            anyhow::ensure!(count >= 2, "未观察到至少两个成功投递的连接（实际 {count}）");
            println!("已观察到多个订阅连接；请人工确认两个客户端各自只收到自己的标签及数据。");
        }
        other => {
            anyhow::bail!(
                "未知探针模式 {other}，可选: adapter | roles | discovery | acquire-notify"
            );
        }
    }

    Ok(())
}
