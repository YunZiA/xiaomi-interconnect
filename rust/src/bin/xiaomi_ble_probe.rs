#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("xiaomi_ble_probe requires Linux BlueZ")
}

#[cfg(target_os = "linux")]
mod linux_probe {
//! Diagnostic and verification probe for Xiaomi HyperOS Bluetooth Interconnection.
//!
//! Usage:
//!   cargo run --bin xiaomi_ble_probe -- --info
//!   cargo run --bin xiaomi_ble_probe -- --scan
//!   cargo run --bin xiaomi_ble_probe -- --advertise
//!   cargo run --bin xiaomi_ble_probe -- --test

use anyhow::{Context, Result};
use sha2::Digest;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tokio_stream::StreamExt;

use clipboard_sync_native::bluetooth::ble_advertiser::{BleAdvertiser, XiaomiAdvPayloadBuilder};
use clipboard_sync_native::bluetooth::ble_clipboard_sync::{
    BleClipboardCoordinator, BleSyncStrategy,
};
use clipboard_sync_native::bluetooth::ble_scanner::BleScanner;
use clipboard_sync_native::bluetooth::bluez_adapter::BluezController;
use clipboard_sync_native::bluetooth::constants::XIAOMI_BLE_SERVICE_UUID;
use clipboard_sync_native::continuity::wire::ble_transport::BleTransport;

#[tokio::main]
pub async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("--info");

    println!("============================================================");
    println!(" Xiaomi HyperOS Bluetooth Interconnection Probe (Linux) ");
    println!(" Service UUID: {XIAOMI_BLE_SERVICE_UUID}");
    println!("============================================================");

    let controller = BluezController::new()
        .await
        .context("Failed to connect to BlueZ")?;
    let info = controller.adapter_info().await?;
    println!("\n[Bluetooth Adapter Info]");
    println!("  Name:         {}", info.name);
    println!("  Address:      {}", info.address);
    println!("  Powered:      {}", info.powered);
    println!("  Discoverable: {}", info.discoverable);
    println!("  Pairable:     {}", info.pairable);
    println!(
        "  LE Multi-Adv: {}",
        controller.supports_le_advertising().await
    );

    controller.ensure_powered().await?;

    match mode {
        "--advertise" => {
            println!("\n[Starting Xiaomi 0xFDAA BLE Advertisement]");
            let adapter = controller.adapter().await?;
            let builder = XiaomiAdvPayloadBuilder::new(0x04, [0x12, 0x34, 0x56, 0x78])
                .with_uid_hash([0xDE, 0xAD])
                .with_device_name("Linux-HyperOS-Sync");

            println!("  Payload bytes: {:02x?}", builder.build());
            let mut advertiser = BleAdvertiser::start(&adapter, &builder).await?;
            println!("  Advertising active! Broadcasting for 10 seconds (Ctrl-C to stop)...");
            sleep(Duration::from_secs(10)).await;
            advertiser.stop().await;
            println!("  Advertisement stopped.");
        }
        "--scan" => {
            println!("\n[Scanning for nearby Xiaomi HyperOS BLE Advertisements]");
            let adapter = Arc::new(controller.adapter().await?);
            let (tx, mut rx) = tokio::sync::mpsc::channel(32);
            let mut scanner = BleScanner::start(adapter, tx).await?;
            println!("  Listening for 10 seconds... (press Ctrl-C to abort)");

            let scan_timeout = sleep(Duration::from_secs(10));
            tokio::pin!(scan_timeout);

            let mut count = 0;
            loop {
                tokio::select! {
                    _ = &mut scan_timeout => {
                        break;
                    }
                    Some(adv) = rx.recv() => {
                        count += 1;
                        println!("  [Match #{count}] Address: {}, RSSI: {:?} dBm", adv.address, adv.rssi);
                        println!("    Raw ManufacturerData: {:02x?}", adv.raw_data);
                        if let Some((maj, min)) = adv.version {
                            println!("    Protocol Version: {maj}.{min}");
                        }
                        if let Some(id_hash) = adv.id_hash {
                            println!("    ID Hash: {:02x?}", id_hash);
                        }
                        if let Some(dev_type) = adv.device_type {
                            let type_str = match dev_type {
                                1 => "Phone",
                                2 => "Pad",
                                4 => "PC",
                                _ => "Unknown",
                            };
                            println!("    Device Type: {dev_type} ({type_str})");
                        }
                        if let Some(uid_hash) = adv.uid_hash {
                            println!("    Account Hash: {:02x?}", uid_hash);
                        }
                        if let Some(name) = adv.name {
                            println!("    Device Name: {name}");
                        }
                    }
                }
            }
            scanner.stop().await;
            println!("  Scan finished. Total Xiaomi BLE packets captured: {count}");
        }
        "--test" => {
            println!("\n[Running End-to-End Self Tests]");
            let coordinator = BleClipboardCoordinator::new();

            // 1. Test inline zero-channel sync for small text
            let text = "HyperOS Bluetooth clipboard sync test";
            println!("  1. Testing small text inline strategy...");
            match coordinator.evaluate_outbound(text, "text/plain", false) {
                BleSyncStrategy::InlineZeroChannel {
                    base_data,
                    extend_data,
                } => {
                    let decoded = coordinator
                        .process_inbound_inline(&base_data, &extend_data)?
                        .expect("text present");
                    assert_eq!(decoded, text);
                    println!("     PASS: Inline zero-channel roundtrip verified!");
                }
                _ => panic!("Expected InlineZeroChannel"),
            }

            // 2. Test large text BLE transport channel fallback
            println!("  2. Testing large text BLE channel fallback & fragmentation...");
            let large_text = "Lorem ipsum dolor sit amet. ".repeat(1000);
            match coordinator.evaluate_outbound(&large_text, "text/plain", false) {
                BleSyncStrategy::BleChannelFallback { full_text, .. } => {
                    let (client_transport, mut server_transport) = BleTransport::create_pair(256);
                    let coord_clone = BleClipboardCoordinator::new();
                    let send_text = full_text.clone();

                    let sender = tokio::spawn(async move {
                        coord_clone
                            .send_over_ble_channel(&client_transport, &send_text)
                            .await
                            .unwrap();
                    });

                    let received = coordinator
                        .receive_from_ble_channel(&mut server_transport)
                        .await?;
                    sender.await.unwrap();

                    assert_eq!(received, large_text);
                    println!(
                        "     PASS: BLE Transport fragmentation & reassembly ({} bytes) verified!",
                        received.len()
                    );
                }
                _ => panic!("Expected BleChannelFallback"),
            }

            // 3. Test image/file WLAN requirement gate
            println!("  3. Testing file/image WLAN gating...");
            match coordinator.evaluate_outbound("", "image/png", true) {
                BleSyncStrategy::RequiresWlan { reason } => {
                    println!("     PASS: File/image correctly intercepted: '{reason}'");
                }
                _ => panic!("Expected RequiresWlan"),
            }

            // 4. Test 0xFCC0 Extended Advertisement Parsing & Zero-Connection Decryption
            println!(
                "  4. Testing HyperOS 0xFCC0 extended BLE advertisement parsing & decryption..."
            );
            use base64::Engine;
            let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
            let key_bytes = base64::engine::general_purpose::STANDARD
                .decode(key_b64)
                .unwrap();
            let mut key = [0u8; 32];
            key.copy_from_slice(&key_bytes);
            let keys = vec![(key, "Xiaomi 17".to_string())];

            let raw_fcc0_hex = "03490101020304050600000000341107010110a3030001022f44656d6f44657631205869616f6d69a22c00002702e5f5387a4d2a5883edbc657e69bc5e7e383d4e718d80c36d4b6470633840e7a34495a19ed1ad35aca6060004c000020ab1020101bc050103203137";
            let raw_fcc0 = hex::decode(raw_fcc0_hex).unwrap();
            let fake_addr = clipboard_sync_native::bluetooth::bluez_adapter::Address::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);

            let parsed =
                clipboard_sync_native::bluetooth::ble_scanner::XiaomiBleAdvertisement::parse(
                    fake_addr,
                    Some(-48),
                    &raw_fcc0,
                )
                .expect("0xFCC0 parsed");
            assert!(parsed.is_fcc0);
            assert_eq!(
                parsed.id_hash.as_deref(),
                Some(&[0x01, 0x02, 0x03, 0x04][..])
            );
            println!(
                "     PASS: 0xFCC0 metadata parsed: ID={:?}, Name={:?}",
                parsed.id_hash, parsed.name
            );

            let decrypted = coordinator
                .try_decrypt_advertisement(&raw_fcc0, &keys)
                .expect("0xFCC0 decrypted");
            assert_eq!(decrypted.0, "BLE_ONLY_TEST_123");
            println!(
                "     PASS: Zero-connection air decryption succeeded! Content='{}' from '{}'",
                decrypted.0, decrypted.1
            );

            // 5. Test Unified TransportConnection
            println!("  5. Testing Unified TransportConnection abstraction...");
            let (mut client_conn, mut server_conn) =
                clipboard_sync_native::transport::DuplexTransportConnection::create_pair(
                    1024,
                    clipboard_sync_native::bluetooth::constants::medium_type::WLAN,
                );
            let test_msg = b"TransportConnection Test Frame";
            let send_task = tokio::spawn(async move {
                clipboard_sync_native::transport::send_length_prefixed(&mut client_conn, test_msg)
                    .await
                    .unwrap();
            });
            let recv_msg =
                clipboard_sync_native::transport::read_length_prefixed(&mut server_conn, 1024)
                    .await
                    .unwrap();
            send_task.await.unwrap();
            assert_eq!(recv_msg, test_msg);
            println!("     PASS: TransportConnection send/recv framing verified!");

            // 6. Test DevRepo / DeviceRegistry Topology Merging
            println!("  6. Testing DevRepo / DeviceRegistry Topology merging...");
            let registry =
                clipboard_sync_native::continuity::discovery::device_registry::DeviceRegistry::new();
            registry.merge_ble_advertisement(&parsed);
            assert_eq!(registry.count(), 1);
            let dev = registry.get_device("01020304").expect("device present");
            assert!(dev.has_ble);
            assert!(dev.supports_service(
                clipboard_sync_native::continuity::discovery::device_registry::service_mask::CLIPBOARD
            ));
            println!(
                "     PASS: DeviceRegistry topology registered: ID={}, Name='{}'",
                dev.device_id, dev.device_name
            );

            println!("\nAll self-tests passed successfully!");
        }
        "--connect" => {
            let target_addr_str = args
                .get(2)
                .expect("Address required: --connect <XX:XX:XX:XX:XX:XX>");
            let target_addr: clipboard_sync_native::bluetooth::bluez_adapter::Address = target_addr_str.parse().expect("Invalid MAC address");
            println!("\n[Connecting to GATT Server on {target_addr}...]");
            let adapter = controller.adapter().await?;
            let _ = adapter.set_pairable(true).await;
            let _ = adapter.set_discoverable(true).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let device = adapter.device(target_addr)?;
            if !device.is_connected().await.unwrap_or(false) {
                println!("  Initiating BLE connection (discovery stopped)...");
                device
                    .connect()
                    .await
                    .context("Failed to connect to LE device")?;
                println!("  Connected successfully!");
            } else {
                println!("  Already connected!");
            }
            println!("  Discovering GATT services...");
            for service in device.services().await? {
                let uuid = service.uuid().await?;
                if uuid == clipboard_sync_native::bluetooth::constants::XIAOMI_BLE_SERVICE_UUID {
                    println!("  Found Xiaomi Interconnect Service (0xFDAA)!");
                    for char in service.characteristics().await? {
                        let char_uuid = char.uuid().await?;
                        if char_uuid
                            == clipboard_sync_native::bluetooth::constants::GATT_CHAR_NOTIFY_UUID
                        {
                            println!("  Subscribing to Notify Characteristic (00000009)...");
                            let notify_stream = char
                                .notify()
                                .await
                                .context("Failed to subscribe to notify")?;
                            tokio::pin!(notify_stream);
                            println!("  Subscribed successfully! Listening for phone notifications (copy something on the phone now)...");
                            let coordinator = clipboard_sync_native::bluetooth::ble_clipboard_sync::BleClipboardCoordinator::new();
                            tokio::select! {
                                _ = tokio::time::sleep(tokio::time::Duration::from_secs(20)) => {
                                    println!("  Timeout waiting for notifications");
                                }
                                _ = async {
                                    while let Some(data) = notify_stream.next().await {
                                        println!("\n[*** INBOUND GATT NOTIFY RECEIVED ***] ({} bytes)", data.len());
                                        println!("  Raw Hex: {:02x?}", data);
                                        if let Ok(Some(text)) = coordinator.process_inbound_inline(&data, &[]) {
                                            println!("  Decoded Inline Text: {text}");
                                        } else if let Ok(text) = String::from_utf8(data.clone()) {
                                            println!("  Decoded UTF-8 Text: {text}");
                                        }
                                    }
                                } => {}
                            }
                        }
                    }
                }
            }
        }
        "--pull-long-text" => {
            let adapter = Arc::new(controller.adapter().await?);
            let target_addr: clipboard_sync_native::bluetooth::bluez_adapter::Address = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| "02:00:00:00:00:01".parse().unwrap());
            println!("\n[Connecting and resolving GATT on {target_addr}...]");
            let device = adapter.device(target_addr)?;
            if !device.is_connected().await.unwrap_or(false) {
                let _ = device.connect().await;
            }
            for _ in 0..50 {
                if device.is_services_resolved().await.unwrap_or(false) {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            }
            let mut fcc0_write = None;
            let mut fcc0_notify = None;
            let mut fdaa_write = None;
            let mut fdaa_notify = None;
            for service in device.services().await? {
                let _uuid = service.uuid().await?;
                let chars = service.characteristics().await?;
                for c in chars {
                    let cuuid = c.uuid().await?;
                    if cuuid == uuid::Uuid::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5) {
                        fcc0_write = Some(c);
                    } else if cuuid == uuid::Uuid::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5)
                    {
                        fcc0_notify = Some(c);
                    } else if cuuid
                        == clipboard_sync_native::bluetooth::constants::GATT_CHAR_PRIMARY_UUID
                    {
                        fdaa_write = Some(c);
                    } else if cuuid
                        == clipboard_sync_native::bluetooth::constants::GATT_CHAR_NOTIFY_UUID
                    {
                        fdaa_notify = Some(c);
                    }
                }
            }

            println!(
                "  fcc0_write: {:?}, fcc0_notify: {:?}",
                fcc0_write.is_some(),
                fcc0_notify.is_some()
            );
            println!(
                "  fdaa_write: {:?}, fdaa_notify: {:?}",
                fdaa_write.is_some(),
                fdaa_notify.is_some()
            );

            let s_fcc0 = fcc0_notify.unwrap().notify().await?;
            tokio::pin!(s_fcc0);
            println!("  [OK] Subscribed to 0xFCC0 Notify (00000002)!");
            use clipboard_sync_native::continuity::wire::netbus_frame::*;
            let phys_req = PhysConnSyncDeviceInfoRequestFrame {
                timestamp_ms: chrono::Utc::now().timestamp_millis() as u64,
                device_info: Some(DeviceInfo {
                    field1_unknown: 0,
                    device_id: "RC855900iuInDj3VdDI-PXZWoRmCSVxh2nVSYaZeqg4".to_string(),
                    has_temp_device_id: false,
                    temp_device_id: String::new(),
                    device_type: 4, // PC
                    device_name: "Linux PC".to_string(),
                    field7_unknown: 0,
                    field8_unknown: String::new(),
                    group_id: 0,
                    wifi_capabilities: Some(WifiCapabilites { value: 0 }),
                    field11_unknown: None,
                    field12_unknown: None,
                    field13_unknown: 0,
                    field14_unknown: 0,
                    field15_unknown: String::new(),
                    field16_unknown: String::new(),
                }),
                local_medium_type: 2, // BLE
                conn_private_data: Vec::new(),
                request_medium_group: 2, // BLE
                network_infos: vec![NetworkInfo {
                    medium_type: 2,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                }],
                ext_options: Some(PhysConnExtOptions {
                    exclusive_conn: Some(OptionalBool { value: false }),
                }),
            };
            let phys_frame = build_miconnect_physical_sync_request(0x2a, phys_req)?;
            let trans_phys = clipboard_sync_native::continuity::wire::trans_packet::encode_trans_packet(
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                &phys_frame,
            )?;
            let mut gatt_packet = Vec::with_capacity(3 + trans_phys.len());
            gatt_packet.push(0xFF);
            gatt_packet.push((trans_phys.len() >> 8) as u8);
            gatt_packet.push((trans_phys.len() & 0xFF) as u8);
            gatt_packet.extend_from_slice(&trans_phys);
            println!(
                "  Writing 0xFF-prefixed GATT packet ({} bytes total)...",
                gatt_packet.len()
            );
            fcc0_write.as_ref().unwrap().write(&gatt_packet).await?;
            println!("  Listening on 0xFCC0 (00000002) for events...");
            tokio::select! {
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(10)) => {
                    println!("  Listen window elapsed.");
                }
                _ = async {
                    while let Some(data) = s_fcc0.next().await {
                        println!("\n[*** EVENT ON 0xFCC0 (00000002) ***] ({} bytes): {:02x?}", data.len(), data);
                    }
                } => {}
            }
        }
        "--listen-ble" => {
            println!("\n[Starting Full Bluetooth Interconnection Listen Stack]");
            let adapter = Arc::new(controller.adapter().await?);
            // 1. GATT Server
            let (gatt_tx, mut gatt_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
            let _gatt_server =
                match clipboard_sync_native::bluetooth::gatt_server::GattServer::start(
                    &adapter, gatt_tx,
                )
                .await
                {
                    Ok(srv) => {
                        println!("  [OK] GATT Server active (0xFDAA)");
                        Some(srv)
                    }
                    Err(err) => {
                        println!("  [WARN] Failed to start GATT Server: {err}");
                        None
                    }
                };

            // 2. BLE Advertiser
            let local_id = "0A0B0C0D";
            let raw_digest = sha2::Sha256::digest(local_id.as_bytes());
            let short_id = [raw_digest[0], raw_digest[1], raw_digest[2], raw_digest[3]];
            let builder = XiaomiAdvPayloadBuilder::new(0x04, short_id)
                .with_uid_hash([0xa8, 0x6e])
                .with_device_name("Linux PC");
            let _advertiser = match BleAdvertiser::start(&adapter, &builder).await {
                Ok(adv) => {
                    println!("  [OK] BLE Advertiser active (broadcasting 0xFDAA / 0x038F)");
                    Some(adv)
                }
                Err(err) => {
                    println!("  [WARN] Failed to start BLE Advertiser: {err}");
                    None
                }
            };

            // 3. BLE Scanner
            let (scan_tx, mut scan_rx) = tokio::sync::mpsc::channel(64);
            let _scanner = match BleScanner::start(Arc::clone(&adapter), scan_tx).await {
                Ok(s) => {
                    println!("  [OK] BLE Scanner active");
                    Some(s)
                }
                Err(err) => {
                    println!("  [WARN] Failed to start BLE Scanner: {err}");
                    None
                }
            };

            println!("\n>>> Listening for phone connections and clipboard events (press Ctrl-C to exit)... <<<");
            let mut last_phone_bytes = std::collections::HashMap::new();
            loop {
                tokio::select! {
                    Some(adv) = scan_rx.recv() => {
                        if let Some(uid) = adv.uid_hash {
                            if uid == [0xa8, 0x6e] {
                                let prev = last_phone_bytes.get(&adv.address);
                                if prev != Some(&adv.raw_data) {
                                    println!("\n[Phone BLE Adv Change] from {}:", adv.address);
                                    println!("  Name: {:?}", adv.name);
                                    println!("  ID Hash: {:02x?}", adv.id_hash);
                                    println!("  Raw Hex: {:02x?}", adv.raw_data);
                                    last_phone_bytes.insert(adv.address, adv.raw_data.clone());
                                }
                            }
                        }
                    }
                    Some(bytes) = gatt_rx.recv() => {
                        println!("\n[*** INBOUND GATT WRITE RECEIVED ***] ({} bytes)", bytes.len());
                        println!("  Hex: {:02x?}", bytes);
                        if let Ok(text) = String::from_utf8(bytes.clone()) {
                            println!("  UTF-8 Text: {text}");
                        }
                    }
                }
            }
        }
        _ => {
            println!("\nUsage:");
            println!("  --info       Display local Bluetooth adapter status");
            println!("  --scan       Scan for nearby Xiaomi HyperOS BLE advertisements");
            println!("  --advertise  Broadcast a test Xiaomi 0xFDAA advertisement");
            println!("  --test       Execute complete Bluetooth sync pipeline self-tests");
        }
    }

    Ok(())
}

}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux_probe::main()
}
