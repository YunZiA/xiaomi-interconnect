//! WinRT（Windows）GATT 服务端：把 PC 当成 BLE 外设，向小米手机提供
//! 0xFCC0（HyperOS 4）、0xFDAA（MIUI / 老 HyperOS）与 MiShare 0x9955/0x3331 服务。
//!
//! 与 BlueZ 实现的对应关系：
//! - `GattServiceProvider` ↔ BlueZ `Application`（每个 provider 一个 service）；
//! - `GattLocalCharacteristic.WriteRequested` ↔ `CharacteristicWriteMethod::Fun`；
//! - `GattLocalCharacteristic.NotifyValueAsync` ↔ `CharacteristicNotifyMethod::Fun`；
//! - `StartAdvertisingWithParameters(IsConnectable)` ↔ `adapter.serve_gatt_application`。
//!
//! Windows 的 GATT 写入事件回调运行在 WinRT 线程池线程上，不能直接 `await`，
//! 因此每个写特征配一个专职线程：回调只把事件投递进队列，线程里取请求、
//! 上报数据、回 ATT 响应并解除 deferral。

use anyhow::{bail, Context, Result};
use std::sync::Arc;

use windows::core::{GUID, Ref};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattServiceProvider, GattServiceProviderAdvertisingParameters, GattWriteRequestedEventArgs,
};
use windows::Devices::Bluetooth::BluetoothAdapter;
use windows::Foundation::TypedEventHandler;
use tokio::sync::mpsc;

use crate::bluetooth::ble_advertiser::{build_spki_public_key_b64, MiShareP2pInfo};
use crate::bluetooth::bluez_adapter::Adapter;
use crate::bluetooth::constants::{
    GATT_CHAR_FCC0_NOTIFY_UUID, GATT_CHAR_FCC0_WRITE_UUID, GATT_CHAR_NOTIFY_UUID,
    GATT_CHAR_PRIMARY_UUID, MISHARE_BLE_SERVICE_UUID, MISHARE_GATT_CHAR_P2P_UUID,
    MISHARE_GATT_CHAR_STATUS_UUID, MISHARE_GATT_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0,
};
use crate::bluetooth::gatt_client::{
    encode_ble_data_formatter, encode_fdaa_payload, GattFrameReassembler,
};
use crate::bluetooth::winrt;

/// WinRT 版 GATT 服务端句柄。
pub struct GattServer {
    providers: Vec<GattServiceProvider>,
    /// 通知队列（`(payload, reset_seq)`），由专职线程消费后发 `NotifyValueAsync`。
    notify_tx: Option<std::sync::mpsc::Sender<(Vec<u8>, bool)>>,
    /// 各写特征的投递端；保留它们让写线程随 server 一起退出。
    write_txs: Vec<std::sync::mpsc::Sender<GattWriteRequestedEventArgs>>,
    advertising: bool,
}

/// 写事件的消费方式：分帧的连续性通道，或 MiShare 的单包 JSON。
enum WriteMode {
    /// `0x55AA` / `0xFDAA` 分帧，重组后再交给上层。
    Framed(GattFrameReassembler),
    /// MiShare P2P 信息：单次写入即完整 JSON。
    RawJson(Arc<p256::SecretKey>),
}

impl GattServer {
    pub fn send_notify_opt(&self, payload: &[u8], reset_seq: bool) {
        if let Some(tx) = &self.notify_tx {
            let _ = tx.send((payload.to_vec(), reset_seq));
        }
    }

    /// 注册全部 Xiaomi GATT 服务并开启可连接广播。
    pub async fn start(
        adapter: &Adapter,
        inbound_payload_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<Self> {
        let winrt_adapter: &BluetoothAdapter = adapter.winrt();
        winrt::ensure_com_initialized();
        if !winrt_adapter.IsPeripheralRoleSupported().unwrap_or(false) {
            bail!("本机蓝牙适配器不支持外设角色（GATT Server）");
        }

        use rand::Rng;
        let mut secret_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut secret_bytes);
        let mishare_secret =
            Arc::new(p256::SecretKey::from_slice(&secret_bytes).context("生成 MiShare 密钥失败")?);
        let mut write_txs = Vec::new();
        let mut write_threads = Vec::new();

        // 1. 0xFCC0：HyperOS 4 主通道
        let fcc0_provider = create_provider(XIAOMI_BLE_SERVICE_UUID_FCC0)?;
        let fcc0_service = fcc0_provider.Service()?;
        let (fcc0_write_tx, fcc0_write_rx) = std::sync::mpsc::channel();
        let fcc0_write = create_characteristic(
            &fcc0_service,
            GATT_CHAR_FCC0_WRITE_UUID,
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
            None,
        )?;
        fcc0_write.WriteRequested(&write_handler(fcc0_write_tx.clone()))?;
        write_txs.push(fcc0_write_tx);
        write_threads.push(spawn_write_worker(
            "fcc0-primary",
            fcc0_write_rx,
            WriteMode::Framed(GattFrameReassembler::new()),
            inbound_payload_tx.clone(),
        ));
        let fcc0_notify = create_characteristic(
            &fcc0_service,
            GATT_CHAR_FCC0_NOTIFY_UUID,
            GattCharacteristicProperties::Notify,
            None,
        )?;

        // 2. 0xFDAA：MIUI / 老 HyperOS
        let fdaa_provider = create_provider(XIAOMI_BLE_SERVICE_UUID)?;
        let fdaa_service = fdaa_provider.Service()?;
        let (fdaa_write_tx, fdaa_write_rx) = std::sync::mpsc::channel();
        let fdaa_write = create_characteristic(
            &fdaa_service,
            GATT_CHAR_PRIMARY_UUID,
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
            None,
        )?;
        fdaa_write.WriteRequested(&write_handler(fdaa_write_tx.clone()))?;
        write_txs.push(fdaa_write_tx);
        write_threads.push(spawn_write_worker(
            "fdaa-primary",
            fdaa_write_rx,
            WriteMode::Framed(GattFrameReassembler::new()),
            inbound_payload_tx.clone(),
        ));
        let fdaa_notify = create_characteristic(
            &fdaa_service,
            GATT_CHAR_NOTIFY_UUID,
            GattCharacteristicProperties::Notify,
            None,
        )?;

        // 3. MiShare：0x3331 + 0x9955（读状态 / 写 P2P 信息）
        let mishare_spki_b64 = build_spki_public_key_b64(&mishare_secret);
        let mishare_status = mishare_status_json(&mishare_spki_b64);
        let mishare_provider = create_provider(MISHARE_BLE_SERVICE_UUID)?;
        let mishare_service = mishare_provider.Service()?;
        create_characteristic(
            &mishare_service,
            MISHARE_GATT_SERVICE_UUID,
            GattCharacteristicProperties::Read,
            Some(
                serde_json::json!({
                    "name": crate::paths::default_device_name(),
                    "port": crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                    "state": 0,
                })
                .to_string()
                .into_bytes(),
            ),
        )?;
        create_characteristic(
            &mishare_service,
            MISHARE_GATT_CHAR_STATUS_UUID,
            GattCharacteristicProperties::Read,
            Some(mishare_status.clone().into_bytes()),
        )?;
        let (mishare_write_tx, mishare_write_rx) = std::sync::mpsc::channel();
        let mishare_p2p = create_characteristic(
            &mishare_service,
            MISHARE_GATT_CHAR_P2P_UUID,
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
            None,
        )?;
        mishare_p2p.WriteRequested(&write_handler(mishare_write_tx.clone()))?;
        write_txs.push(mishare_write_tx);
        write_threads.push(spawn_write_worker(
            "mishare-p2p",
            mishare_write_rx,
            WriteMode::RawJson(Arc::clone(&mishare_secret)),
            inbound_payload_tx.clone(),
        ));

        let mishare_gatt_provider = create_provider(MISHARE_GATT_SERVICE_UUID)?;
        let mishare_gatt_service = mishare_gatt_provider.Service()?;
        create_characteristic(
            &mishare_gatt_service,
            MISHARE_GATT_CHAR_STATUS_UUID,
            GattCharacteristicProperties::Read,
            Some(mishare_status.into_bytes()),
        )?;
        let (mishare_gatt_write_tx, mishare_gatt_write_rx) = std::sync::mpsc::channel();
        let mishare_gatt_p2p = create_characteristic(
            &mishare_gatt_service,
            MISHARE_GATT_CHAR_P2P_UUID,
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
            None,
        )?;
        mishare_gatt_p2p.WriteRequested(&write_handler(mishare_gatt_write_tx.clone()))?;
        write_txs.push(mishare_gatt_write_tx);
        write_threads.push(spawn_write_worker(
            "mishare-p2p-9955",
            mishare_gatt_write_rx,
            WriteMode::RawJson(Arc::clone(&mishare_secret)),
            inbound_payload_tx.clone(),
        ));

        // 4. 可连接广播：手机连上来才能发现上面这些服务。
        let params = GattServiceProviderAdvertisingParameters::new()?;
        params.SetIsConnectable(true)?;
        params.SetIsDiscoverable(true)?;
        let advertising = match fcc0_provider.StartAdvertisingWithParameters(&params) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(?err, "GATT 服务端广播启动失败");
                false
            }
        };

        // 5. 通知消费者线程
        let (notify_tx, notify_rx) = std::sync::mpsc::channel::<(Vec<u8>, bool)>();
        let notify_thread = std::thread::Builder::new()
            .name("ble-gatt-notify".to_string())
            .spawn({
                let fcc0_notify = fcc0_notify.clone();
                let fdaa_notify = fdaa_notify.clone();
                move || notify_loop(notify_rx, fcc0_notify, fdaa_notify)
            })
            .context("failed to spawn BLE notify thread")?;
        // 线程随通道关闭退出；句柄无需 join。
        drop(notify_thread);
        for thread in write_threads {
            drop(thread);
        }

        tracing::info!(
            advertising,
            "已注册 Xiaomi 0xFCC0 / 0xFDAA / MiShare GATT 服务（WinRT）"
        );

        Ok(Self {
            providers: vec![
                fcc0_provider,
                fdaa_provider,
                mishare_provider,
                mishare_gatt_provider,
            ],
            notify_tx: Some(notify_tx),
            write_txs,
            advertising,
        })
    }

    pub async fn stop(&mut self) {
        if self.advertising {
            for provider in &self.providers {
                let _ = provider.StopAdvertising();
            }
            self.advertising = false;
        }
        self.notify_tx = None;
        self.write_txs.clear();
        self.providers.clear();
        tracing::info!("已注销 Xiaomi GATT 服务（WinRT）");
    }
}

impl Drop for GattServer {
    fn drop(&mut self) {
        if self.advertising {
            for provider in &self.providers {
                let _ = provider.StopAdvertising();
            }
        }
        self.notify_tx = None;
        self.write_txs.clear();
    }
}

fn create_provider(uuid: uuid::Uuid) -> Result<GattServiceProvider> {
    let guid = GUID::from_u128(uuid.as_u128());
    let result = GattServiceProvider::CreateAsync(guid)
        .context("GattServiceProvider::CreateAsync failed")?
        .join()
        .context("creating GATT service provider failed")?;
    if result.Error().is_err() {
        bail!("创建 GATT 服务 {uuid} 失败");
    }
    Ok(result.ServiceProvider()?)
}

fn create_characteristic(
    service: &windows::Devices::Bluetooth::GenericAttributeProfile::GattLocalService,
    uuid: uuid::Uuid,
    properties: GattCharacteristicProperties,
    static_value: Option<Vec<u8>>,
) -> Result<GattLocalCharacteristic> {
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(properties)?;
    if let Some(value) = static_value {
        let buffer = winrt::vec_to_buffer(&value)?;
        params.SetStaticValue(&buffer)?;
    }
    let result = service
        .CreateCharacteristicAsync(GUID::from_u128(uuid.as_u128()), &params)
        .context("CreateCharacteristicAsync failed")?
        .join()
        .context("creating GATT characteristic failed")?;
    if result.Error().is_err() {
        bail!("创建 GATT 特征 {uuid} 失败");
    }
    Ok(result.Characteristic()?)
}

fn write_handler(
    tx: std::sync::mpsc::Sender<GattWriteRequestedEventArgs>,
) -> TypedEventHandler<
    GattLocalCharacteristic,
    GattWriteRequestedEventArgs,
> {
    TypedEventHandler::new(
        move |_sender, args: Ref<GattWriteRequestedEventArgs>| {
            if let Some(args) = args.as_ref() {
                let _ = tx.send(args.clone());
            }
            Ok(())
        },
    )
}

fn spawn_write_worker(
    label: &str,
    rx: std::sync::mpsc::Receiver<GattWriteRequestedEventArgs>,
    mode: WriteMode,
    inbound: mpsc::Sender<Vec<u8>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name(format!("ble-gatt-{label}"))
        .spawn(move || {
            winrt::ensure_com_initialized();
            let mut mode = mode;
            while let Ok(args) = rx.recv() {
                let deferral = args.GetDeferral().ok();
                if let Ok(operation) = args.GetRequestAsync() {
                    if let Ok(request) = operation.join() {
                        if let Ok(buffer) = request.Value() {
                            if let Ok(bytes) = winrt::buffer_to_vec(&buffer) {
                                let payload = match &mut mode {
                                    WriteMode::Framed(reassembler) => reassembler.feed(&bytes),
                                    WriteMode::RawJson(secret) => {
                                        Some(decode_mishare_p2p(&bytes, secret))
                                    }
                                };
                                if let Some(payload) = payload {
                                    let _ = inbound.blocking_send(payload);
                                }
                            }
                        }
                        let _ = request.Respond();
                    }
                }
                if let Some(deferral) = deferral {
                    let _ = deferral.Complete();
                }
            }
        })
        .expect("failed to spawn BLE write worker")
}

/// MiShare P2P 信息：能解析就解密 ssid/psk/mac，否则原样透传。
fn decode_mishare_p2p(bytes: &[u8], secret: &p256::SecretKey) -> Vec<u8> {
    match serde_json::from_slice::<MiShareP2pInfo>(bytes) {
        Ok(mut info) => {
            if !info.key.trim().is_empty() {
                if let Err(err) = info.decrypt(secret) {
                    tracing::warn!(?err, "MiShare P2P 信息解密失败");
                }
            }
            tracing::info!(
                id = %info.id,
                port = info.port,
                freq = info.freq,
                "收到 MiShare P2P 信息（WinRT GATT）"
            );
            serde_json::to_vec(&info).unwrap_or_else(|_| bytes.to_vec())
        }
        Err(_) => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                tracing::info!(p2p_info = %text, "收到 MiShare P2P 信息（未加密 JSON）");
            }
            bytes.to_vec()
        }
    }
}

fn notify_loop(
    rx: std::sync::mpsc::Receiver<(Vec<u8>, bool)>,
    fcc0: GattLocalCharacteristic,
    fdaa: GattLocalCharacteristic,
) {
    let mut seq: u16 = 0;
    winrt::ensure_com_initialized();
    while let Ok((payload, reset_seq)) = rx.recv() {
        if reset_seq {
            seq = 0;
        }
        if let Err(err) = notify_fcc0(&fcc0, &payload, seq) {
            tracing::debug!(?err, "0xFCC0 通知发送失败");
        }
        if let Err(err) = notify_fdaa(&fdaa, &payload) {
            tracing::debug!(?err, "0xFDAA 通知发送失败");
        }
        seq = seq.wrapping_add(1);
    }
}

fn notify_fcc0(characteristic: &GattLocalCharacteristic, payload: &[u8], seq: u16) -> Result<()> {
    let capacity = notification_capacity(characteristic).saturating_sub(8).max(1);
    if payload.len() <= capacity {
        return notify_once(characteristic, &encode_ble_data_formatter(payload, seq));
    }
    let chunks: Vec<&[u8]> = payload.chunks(capacity).collect();
    let total = chunks.len();
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let mut flags = 0u8;
        if idx == 0 {
            flags |= 0x80;
        }
        if idx + 1 == total {
            flags |= 0x40;
        }
        let total_len = 8 + chunk.len();
        let mut frame = Vec::with_capacity(total_len);
        frame.push(0x55);
        frame.push(0xAA);
        frame.push(((total_len >> 4) & 0xFF) as u8);
        frame.push((((total_len & 0x0F) << 4) | 0x08) as u8);
        frame.push((seq >> 8) as u8);
        frame.push((seq & 0xFF) as u8);
        frame.push(idx as u8);
        frame.push(flags);
        frame.extend_from_slice(chunk);
        notify_once(characteristic, &frame)?;
    }
    Ok(())
}

fn notify_fdaa(characteristic: &GattLocalCharacteristic, payload: &[u8]) -> Result<()> {
    let capacity = notification_capacity(characteristic).max(1);
    let framed = encode_fdaa_payload(payload);
    for chunk in framed.chunks(capacity) {
        notify_once(characteristic, chunk)?;
    }
    Ok(())
}

fn notify_once(characteristic: &GattLocalCharacteristic, value: &[u8]) -> Result<()> {
    if subscriber_count(characteristic) == 0 {
        return Ok(());
    }
    let buffer = winrt::vec_to_buffer(value)?;
    characteristic
        .NotifyValueAsync(&buffer)
        .context("NotifyValueAsync failed")?
        .join()
        .context("notification did not complete")?;
    Ok(())
}

fn subscriber_count(characteristic: &GattLocalCharacteristic) -> usize {
    characteristic
        .SubscribedClients()
        .map(|clients| clients.Size().unwrap_or(0) as usize)
        .unwrap_or(0)
}

/// 单个通知能承载的字节数（取所有订阅者的最小值，默认 ATT 20 字节）。
fn notification_capacity(characteristic: &GattLocalCharacteristic) -> usize {
    let mut capacity = 20usize;
    if let Ok(clients) = characteristic.SubscribedClients() {
        for index in 0..clients.Size().unwrap_or(0) {
            if let Ok(client) = clients.GetAt(index) {
                if let Ok(size) = client.MaxNotificationSize() {
                    if size > 0 {
                        capacity = capacity.min(size as usize);
                    }
                }
            }
        }
    }
    capacity
}

/// MiShare 状态 JSON（读特征 0x9954 / 0x9955 的静态值）。
fn mishare_status_json(spki_b64: &str) -> String {
    let (wifi_mac, wifi_freq) = crate::platform::wifi_p2p::local_wifi_mac_and_freq();
    serde_json::json!({
        "state": 0,
        "mac": wifi_mac,
        "frequency": wifi_freq,
        "port": crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
        "key": spki_b64,
    })
    .to_string()
}
