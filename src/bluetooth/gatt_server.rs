//! BlueZ GATT Server implementation for Xiaomi HyperOS Continuity.
//!
//! Exposes:
//! - Service UUID: 0000fdaa-0000-1000-8000-00805f9b34fb (0xFDAA)
//! - Primary Characteristic: 00000007-09da-4bed-9652-f507366fcfc5 (Write / WriteWithoutResponse)
//! - Notify Characteristic:  00000009-09da-4bed-9652-f507366fcfc5 (Notify)

#[cfg(not(target_os = "windows"))]
use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(not(target_os = "windows"))]
use super::bluez_adapter::Adapter;
#[cfg(target_os = "linux")]
use bluer::gatt::local::{
    Application, ApplicationHandle, Characteristic, CharacteristicNotify,
    CharacteristicNotifyMethod, CharacteristicRead, CharacteristicWrite,
    CharacteristicWriteMethod, Service,
};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(not(target_os = "windows"))]
use tokio::sync::mpsc;
#[cfg(target_os = "linux")]
use tokio::sync::Mutex;
#[cfg(target_os = "linux")]
use tracing::info;

#[cfg(target_os = "linux")]
use super::ble_advertiser::{build_spki_public_key_b64, MiShareP2pInfo};
#[cfg(target_os = "linux")]
use super::constants::{
    GATT_CHAR_FCC0_NOTIFY_UUID, GATT_CHAR_FCC0_WRITE_UUID, GATT_CHAR_NOTIFY_UUID,
    GATT_CHAR_PRIMARY_UUID, MISHARE_BLE_SERVICE_UUID, MISHARE_GATT_CHAR_P2P_UUID,
    MISHARE_GATT_CHAR_STATUS_UUID, MISHARE_GATT_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0,
};
#[cfg(target_os = "linux")]
use super::gatt_client::{encode_fdaa_payload, GattFrameReassembler};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU16, Ordering};

/// Active GATT Server handle serving the Xiaomi Continuity service.
#[cfg(target_os = "linux")]
pub struct GattServer {
    handle: Option<ApplicationHandle>,
    active_notify_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<(Vec<u8>, bool)>>>>,
    fdaa_notify_tx: tokio::sync::broadcast::Sender<Vec<u8>>,
}

#[cfg(target_os = "linux")]
impl GattServer {
    /// Send a raw `TransPacket` / `MiConnectFrame` payload to the currently subscribed phone over GATT Notify
    /// (`0xFCC0` `0x55AA` fragments and `0xFDAA` fragments).
    pub fn send_notify_opt(&self, payload: &[u8], reset_seq: bool) {
        let _ = self.fdaa_notify_tx.send(payload.to_vec());
        let guard = self.active_notify_tx.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send((payload.to_vec(), reset_seq));
        }
    }
    /// Register the Xiaomi GATT application with BlueZ.
    pub async fn start(
        adapter: &Adapter,
        inbound_payload_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<Self> {
        let fcc0_reassembler = Arc::new(Mutex::new(GattFrameReassembler::new()));
        let fdaa_reassembler = Arc::new(Mutex::new(GattFrameReassembler::new()));
        let mishare_secret = Arc::new(p256::SecretKey::random(&mut rand::rng()));
        let mishare_spki_b64 = Arc::new(build_spki_public_key_b64(&mishare_secret));
        let active_notify_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<(Vec<u8>, bool)>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (fdaa_notify_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(16);
        let app = Application {
            services: vec![
                // Service 0xFCC0 for HyperOS 4.0
                Service {
                    uuid: XIAOMI_BLE_SERVICE_UUID_FCC0,
                    primary: true,
                    characteristics: vec![
                        Characteristic {
                            uuid: GATT_CHAR_FCC0_WRITE_UUID,
                            write: Some(CharacteristicWrite {
                                write: true,
                                write_without_response: true,
                                method: CharacteristicWriteMethod::Fun(Box::new({
                                    let tx = inbound_payload_tx.clone();
                                    let reasm = Arc::clone(&fcc0_reassembler);
                                    move |new_value, _req| {
                                        let tx = tx.clone();
                                        let reasm = Arc::clone(&reasm);
                                        Box::pin(async move {
                                            let hdr_hex = hex::encode(&new_value[..new_value.len().min(8)]);
                                            let completed = {
                                                let mut guard = reasm.lock().await;
                                                guard.feed(&new_value)
                                            };
                                            info!(
                                                chunk_len = new_value.len(),
                                                %hdr_hex,
                                                completed_len = completed.as_ref().map(|v| v.len()).unwrap_or(0),
                                                "Received 0xFCC0 GATT write chunk"
                                            );
                                            if let Some(payload) = completed {
                                                let _ = tx.send(payload).await;
                                            }
                                            Ok(())
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Characteristic {
                            uuid: GATT_CHAR_FCC0_NOTIFY_UUID,
                            notify: Some(CharacteristicNotify {
                                notify: true,
                                method: CharacteristicNotifyMethod::Fun(Box::new({
                                    let active_slot = Arc::clone(&active_notify_tx);
                                    move |mut notifier| {
                                        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, bool)>(32);
                                        {
                                            let mut guard = active_slot.lock().unwrap();
                                            *guard = Some(tx);
                                        }
                                        Box::pin(async move {
                                            let mut local_seq: u16 = 0;
                                            while let Some((payload, reset_seq)) = rx.recv().await {
                                                if reset_seq {
                                                    local_seq = 0;
                                                }
                                                let seq = local_seq;
                                                local_seq = local_seq.wrapping_add(1);
                                                let chunks: Vec<&[u8]> = payload.chunks(400).collect();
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
                                                    let mut buf = Vec::with_capacity(total_len);
                                                    buf.push(0x55);
                                                    buf.push(0xAA);
                                                    buf.push(((total_len >> 4) & 0xFF) as u8);
                                                    buf.push((((total_len & 0x0F) << 4) | 0x08) as u8);
                                                    buf.push((seq >> 8) as u8);
                                                    buf.push((seq & 0xFF) as u8);
                                                    buf.push(idx as u8);
                                                    buf.push(flags);
                                                    buf.extend_from_slice(chunk);
                                                    if notifier.notify(buf).await.is_err() {
                                                        return;
                                                    }
                                                    if total > 1 {
                                                        tokio::time::sleep(std::time::Duration::from_millis(12)).await;
                                                    }
                                                }
                                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                            }
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                // Service 0xFDAA for legacy MIUI / HyperOS
                Service {
                    uuid: XIAOMI_BLE_SERVICE_UUID,
                    primary: true,
                    characteristics: vec![
                        Characteristic {
                            uuid: GATT_CHAR_PRIMARY_UUID,
                            write: Some(CharacteristicWrite {
                                write: true,
                                write_without_response: true,
                                method: CharacteristicWriteMethod::Fun(Box::new({
                                    let tx = inbound_payload_tx.clone();
                                    let reasm = Arc::clone(&fdaa_reassembler);
                                    move |new_value, _req| {
                                        let tx = tx.clone();
                                        let reasm = Arc::clone(&reasm);
                                        Box::pin(async move {
                                            let completed = {
                                                let mut guard = reasm.lock().await;
                                                guard.feed(&new_value)
                                            };
                                            if let Some(payload) = completed {
                                                let _ = tx.send(payload).await;
                                            }
                                            Ok(())
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            notify: Some(CharacteristicNotify {
                                notify: true,
                                method: CharacteristicNotifyMethod::Io,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Characteristic {
                            uuid: GATT_CHAR_NOTIFY_UUID,
                            notify: Some(CharacteristicNotify {
                                notify: true,
                                method: CharacteristicNotifyMethod::Fun(Box::new({
                                    let notify_tx = fdaa_notify_tx.clone();
                                    move |mut notifier| {
                                        let mut rx = notify_tx.subscribe();
                                        Box::pin(async move {
                                            while let Ok(payload) = rx.recv().await {
                                                let framed = encode_fdaa_payload(&payload);
                                                for chunk in framed.chunks(400) {
                                                    if notifier.notify(chunk.to_vec()).await.is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                // Service 0x3331 & 0x9955 for Xiaomi MiShare PC (互传联盟 `Lh1/d;`)
                Service {
                    uuid: MISHARE_BLE_SERVICE_UUID,
                    primary: true,
                    characteristics: vec![
                        Characteristic {
                            uuid: MISHARE_GATT_SERVICE_UUID,
                            read: Some(CharacteristicRead {
                                read: true,
                                fun: Box::new(|_req| {
                                    Box::pin(async move {
                                        let info = serde_json::json!({
                                            "name": crate::paths::default_device_name(),
                                            "port": crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                                            "state": 0,
                                        });
                                        Ok(info.to_string().into_bytes())
                                    })
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Characteristic {
                            uuid: MISHARE_GATT_CHAR_STATUS_UUID,
                            read: Some(CharacteristicRead {
                                read: true,
                                fun: Box::new({
                                    let spki_b64 = Arc::clone(&mishare_spki_b64);
                                    move |_req| {
                                        let spki_b64 = Arc::clone(&spki_b64);
                                        Box::pin(async move {
                                            let (wifi_mac, wifi_freq) =
                                                crate::platform::wifi_p2p::local_wifi_mac_and_freq();
                                            let status = serde_json::json!({
                                                "state": 0,
                                                "mac": wifi_mac,
                                                "frequency": wifi_freq,
                                                "port": crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                                                "key": spki_b64.as_str(),
                                            });
                                            Ok(status.to_string().into_bytes())
                                        })
                                    }
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Characteristic {
                            uuid: MISHARE_GATT_CHAR_P2P_UUID,
                            write: Some(CharacteristicWrite {
                                write: true,
                                write_without_response: true,
                                method: CharacteristicWriteMethod::Fun(Box::new({
                                    let tx = inbound_payload_tx.clone();
                                    let secret_key = Arc::clone(&mishare_secret);
                                    move |new_value, _req| {
                                        let tx = tx.clone();
                                        let secret_key = Arc::clone(&secret_key);
                                        Box::pin(async move {
                                            let payload = match serde_json::from_slice::<MiShareP2pInfo>(&new_value) {
                                                Ok(mut info) => {
                                                    if !info.key.trim().is_empty() {
                                                        let _ = info.decrypt(&secret_key);
                                                    }
                                                    tracing::info!(id = %info.id, port = info.port, freq = info.freq, "Decoded MiShare P2pInfo on GATT 0x3331/0x9953");
                                                    serde_json::to_vec(&info).unwrap_or(new_value)
                                                }
                                                Err(_) => new_value,
                                            };
                                            let _ = tx.send(payload).await;
                                            Ok(())
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                Service {
                    uuid: MISHARE_GATT_SERVICE_UUID,
                    primary: true,
                    characteristics: vec![
                        // Characteristic 0x9954: Read device status
                        Characteristic {
                            uuid: MISHARE_GATT_CHAR_STATUS_UUID,
                            read: Some(CharacteristicRead {
                                read: true,
                                fun: Box::new({
                                    let spki_b64 = Arc::clone(&mishare_spki_b64);
                                    move |_req| {
                                        let spki_b64 = Arc::clone(&spki_b64);
                                        Box::pin(async move {
                                            let (wifi_mac, wifi_freq) =
                                                crate::platform::wifi_p2p::local_wifi_mac_and_freq();
                                            let status = serde_json::json!({
                                                "state": 0,
                                                "mac": wifi_mac,
                                                "frequency": wifi_freq,
                                                "port": crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                                                "key": spki_b64.as_str(),
                                            });
                                            Ok(status.to_string().into_bytes())
                                        })
                                    }
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        // Characteristic 0x9953: Write P2P info
                        Characteristic {
                            uuid: MISHARE_GATT_CHAR_P2P_UUID,
                            write: Some(CharacteristicWrite {
                                write: true,
                                write_without_response: true,
                                method: CharacteristicWriteMethod::Fun(Box::new({
                                    let tx = inbound_payload_tx.clone();
                                    let secret_key = Arc::clone(&mishare_secret);
                                    move |new_value, _req| {
                                        let tx = tx.clone();
                                        let secret_key = Arc::clone(&secret_key);
                                        Box::pin(async move {
                                            let payload = match serde_json::from_slice::<MiShareP2pInfo>(&new_value) {
                                                Ok(mut info) => {
                                                    if !info.key.trim().is_empty() {
                                                        let _ = info.decrypt(&secret_key);
                                                    }
                                                    tracing::info!(id = %info.id, port = info.port, freq = info.freq, "Received MiShare P2P Info on GATT 0x9953");
                                                    serde_json::to_vec(&info).unwrap_or(new_value)
                                                }
                                                Err(_) => {
                                                    if let Ok(s) = std::str::from_utf8(&new_value) {
                                                        tracing::info!(p2p_info = %s, "Received MiShare P2P Info on GATT 0x9953");
                                                    }
                                                    new_value
                                                }
                                            };
                                            let _ = tx.send(payload).await;
                                            Ok(())
                                        })
                                    }
                                })),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        info!("Registering Xiaomi 0xFCC0, 0xFDAA & MiShare 0x9955 GATT Application with BlueZ");

        let handle = adapter
            .serve_gatt_application(app)
            .await
            .context("Failed to register GATT application with BlueZ")?;

        Ok(Self {
            handle: Some(handle),
            active_notify_tx,
            fdaa_notify_tx,
        })
    }

    /// Stop and unregister the GATT server application.
    pub async fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            info!("Unregistering Xiaomi GATT application");
            drop(handle);
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for GattServer {
    fn drop(&mut self) {
        drop(self.handle.take());
    }
}

#[cfg(target_os = "windows")]
#[path = "gatt_server_winrt.rs"]
mod winrt_impl;
#[cfg(target_os = "windows")]
pub use winrt_impl::GattServer;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct GattServer;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl GattServer {
    pub async fn start(
        _adapter: &Adapter,
        _inbound_payload_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<Self> {
        anyhow::bail!("BLE GATT server is not supported on this platform")
    }
    pub fn send_notify(&self, _payload: &[u8]) {}
    pub fn send_notify_opt(&self, _payload: &[u8], _reset_seq: bool) {}
    pub async fn stop(&mut self) {}
}
