//! BlueZ GATT Server implementation for Xiaomi HyperOS Continuity.
//!
//! Exposes:
//! - Service UUID: 0000fdaa-0000-1000-8000-00805f9b34fb (0xFDAA)
//! - Primary Characteristic: 00000007-09da-4bed-9652-f507366fcfc5 (Write / WriteWithoutResponse)
//! - Notify Characteristic:  00000009-09da-4bed-9652-f507366fcfc5 (Notify)
#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use anyhow::{Context, Result};
use super::bluez_adapter::Adapter;
#[cfg(target_os = "linux")]
use bluer::gatt::local::{
    Application, ApplicationHandle, Characteristic, CharacteristicNotify,
    CharacteristicNotifyMethod, CharacteristicRead, CharacteristicWrite,
    CharacteristicWriteMethod, Service,
};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tracing::info;

use super::ble_advertiser::{build_spki_public_key_b64, MiShareP2pInfo};
use super::constants::{
    GATT_CHAR_FCC0_NOTIFY_UUID, GATT_CHAR_FCC0_WRITE_UUID, GATT_CHAR_NOTIFY_UUID,
    GATT_CHAR_PRIMARY_UUID, MISHARE_BLE_SERVICE_UUID, MISHARE_GATT_CHAR_P2P_UUID,
    MISHARE_GATT_CHAR_STATUS_UUID, MISHARE_GATT_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0,
};
use super::gatt_client::GattFrameReassembler;
/// Active GATT Server handle serving the Xiaomi Continuity service.
#[cfg(target_os = "linux")]
pub struct GattServer {
    handle: Option<ApplicationHandle>,
}

#[cfg(target_os = "linux")]
impl GattServer {
    /// Register the Xiaomi GATT application with BlueZ.
    pub async fn start(
        adapter: &Adapter,
        inbound_payload_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<Self> {
        let fcc0_reassembler = Arc::new(Mutex::new(GattFrameReassembler::new()));
        let fdaa_reassembler = Arc::new(Mutex::new(GattFrameReassembler::new()));
        let mishare_secret = Arc::new(p256::SecretKey::random(&mut rand::rngs::OsRng));
        let mishare_spki_b64 = Arc::new(build_spki_public_key_b64(&mishare_secret));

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
                            ..Default::default()
                        },
                        Characteristic {
                            uuid: GATT_CHAR_FCC0_NOTIFY_UUID,
                            notify: Some(CharacteristicNotify {
                                notify: true,
                                method: CharacteristicNotifyMethod::Io,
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
                                method: CharacteristicNotifyMethod::Io,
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
                                            "name": "Linux PC",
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
                                            let status = serde_json::json!({
                                                "state": 0,
                                                "mac": "02:00:00:00:00:01",
                                                "frequency": 5240,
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
                                            let status = serde_json::json!({
                                                "state": 0,
                                                "mac": "02:00:00:00:00:01",
                                                "frequency": 5240,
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

#[cfg(not(target_os = "linux"))]
pub struct GattServer;

#[cfg(not(target_os = "linux"))]
impl GattServer {
    pub async fn start(
        _adapter: &Adapter,
        _inbound_payload_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<Self> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn stop(&mut self) {}
}
