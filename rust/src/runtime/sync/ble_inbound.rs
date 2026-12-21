//! Inbound BLE 5.0 advertisement scanner and authenticated BLE GATT clipboard pull worker.

#![allow(unused_imports)]

use crate::runtime::Runtime;
use crate::runtime::XiaomiInboundClipboardEvent;
use crate::runtime::{XIAOMI_SERVICE_COMMAND_PREFIX, XIAOMI_SERVICE_FILES_COMMAND_PREFIX, XIAOMI_SERVICE_FILE_COMMAND_PREFIX};
use super::{has_fresh_wlan_endpoint, inferred_clipboard_file_mime, is_same_lan_subnet, load_peer_d2d_key, peer_did_for_short_id};
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;


impl Runtime {
    pub(crate) fn start_ble_discovery(self: &Arc<Self>) {
        if self.transport.ble_running.swap(true, Ordering::SeqCst) {
            tracing::debug!("BLE discovery already running or starting, skipping duplicate start");
            return;
        }
        let runtime = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("xiaomi-ble-disc".to_string())
            .spawn(move || {
                struct BleRunningGuard(Arc<Runtime>);
                impl Drop for BleRunningGuard {
                    fn drop(&mut self) {
                        self.0.transport.ble_running.store(false, Ordering::Release);
                    }
                }
                let _running_guard = BleRunningGuard(Arc::clone(&runtime));
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        tracing::warn!(?err, "Failed to build Tokio runtime for BLE discovery");
                        return;
                    }
                };
                rt.block_on(async move {
                    let controller = match crate::bluetooth::bluez_adapter::BluezController::new().await {
                        Ok(c) => c,
                        Err(err) => {
                            tracing::debug!(?err, "BlueZ controller not available, skipping BLE discovery");
                            return;
                        }
                    };
                    let _ = controller.ensure_powered().await;
                    let _agent_handle = controller.register_agent().await.ok();
                    let adapter = match controller.adapter().await {
                        Ok(a) => Arc::new(a),
                        Err(err) => {
                            tracing::debug!(?err, "BlueZ adapter not available");
                            return;
                        }
                    };
                    *runtime.transport.ble_adapter.lock().unwrap() = Some(Arc::clone(&adapter));

                    // 1. Start GATT Server to receive inbound writes from Xiaomi phones
                    let (gatt_inbound_tx, mut gatt_inbound_rx) = tokio::sync::mpsc::channel(32);
                    if let Ok(gatt_srv) = crate::bluetooth::gatt_server::GattServer::start(&adapter, gatt_inbound_tx).await {
                        let mut slot = runtime.transport.ble_gatt_server.lock().unwrap();
                        *slot = Some(gatt_srv);
                    }

                    // 2. Start BLE Advertiser so nearby Xiaomi phones discover this PC
                    let short_id = runtime.local_ble_short_id();
                    let uid_hash = *runtime.account.same_account_hash.lock().unwrap();

                    let mut builder = crate::bluetooth::ble_advertiser::XiaomiAdvPayloadBuilder::new(4, short_id)
                        .with_device_name(&runtime.config.device_name);
                    if let Some(u) = uid_hash {
                        builder = builder.with_uid_hash(u);
                    }
                    let fcc0_sd = crate::bluetooth::ble_advertiser::build_fcc0_service_data(
                        short_id,
                        uid_hash.unwrap_or([0xa8, 0x6e]),
                        &runtime.config.device_name,
                        &[],
                    );
                    builder = builder.with_fcc0_service_data(fcc0_sd);

                    if let Ok(adv) = crate::bluetooth::ble_advertiser::BleAdvertiser::start(&adapter, &builder).await {
                        let mut slot = runtime.transport.ble_advertiser.lock().unwrap();
                        *slot = Some(adv);
                    }
                    let (adv_update_tx, mut adv_update_rx) = tokio::sync::mpsc::channel(8);
                    *runtime.transport.ble_adv_update_tx.lock().unwrap() = Some(adv_update_tx);

                    // 3. Start BLE Scanner to discover nearby Xiaomi phones
                    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
                    let scanner = match crate::bluetooth::ble_scanner::BleScanner::start(Arc::clone(&adapter), tx).await {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(?err, "Failed to start BLE scanner");
                            return;
                        }
                    };

                    {
                        let mut slot = runtime.transport.ble_scanner.lock().unwrap();
                        *slot = Some(scanner);
                    }

                    // 4. Connect to phone's GATT server and handle inbound clipboard data
                    let coordinator = crate::bluetooth::ble_clipboard_sync::BleClipboardCoordinator::new();

                    let load_keys = |data_dir: &std::path::Path| -> Vec<([u8; 32], String)> {
                        let adv_keys_path = data_dir.join("xiaomi").join("adv-keys.json");
                        let mut keys = Vec::new();
                        if let Ok(content) = std::fs::read(&adv_keys_path) {
                            if let Ok(store_file) = serde_json::from_slice::<serde_json::Value>(&content) {
                                if let Some(remote_keys) = store_file.get("remote_keys").and_then(|v| v.as_array()) {
                                    for key_entry in remote_keys {
                                        if let Some(key_b64) = key_entry.get("key_base64").and_then(|v| v.as_str()) {
                                            if let Ok(key_bytes) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, key_b64) {
                                                if key_bytes.len() == 32 {
                                                    let mut key_arr = [0u8; 32];
                                                    key_arr.copy_from_slice(&key_bytes);
                                                    let d_name = key_entry.get("did").and_then(|v| v.as_str()).unwrap_or("Xiaomi Phone").to_string();
                                                    keys.push((key_arr, d_name));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        keys
                    };
                    let load_d2d_keys = |data_dir: &std::path::Path| -> std::collections::HashMap<String, ([u8; 32], u32)> {
                        let d2d_path = data_dir.join("xiaomi").join("d2d-keys.json");
                        let mut map: std::collections::HashMap<String, ([u8; 32], u32, u64)> = std::collections::HashMap::new();
                        if let Ok(content) = std::fs::read(&d2d_path) {
                            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&content) {
                                if let Some(records) = val.get("records").and_then(|v| v.as_object()) {
                                    for (_k, rec) in records {
                                        if let (Some(did), Some(sk_b64), Some(pk_idx)) = (
                                            rec.get("peer_did").and_then(|v| v.as_str()),
                                            rec.get("shared_session_key_b64").and_then(|v| v.as_str()),
                                            rec.get("peer_key_index").and_then(|v| v.as_u64()),
                                        ) {
                                            let updated_at_ms = rec.get("updated_at_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                                            if let Ok(sk) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, sk_b64) {
                                                if sk.len() == 32 {
                                                    let mut arr = [0u8; 32];
                                                    arr.copy_from_slice(&sk);
                                                    let entry = (arr, pk_idx as u32, updated_at_ms);
                                                    map.entry(did.to_string())
                                                        .and_modify(|existing| {
                                                            if updated_at_ms > existing.2 {
                                                                *existing = entry;
                                                            }
                                                        })
                                                        .or_insert(entry);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        map.into_iter().map(|(k, (arr, pk_idx, _))| (k, (arr, pk_idx))).collect()
                    };
                    let mut last_keys_reload = std::time::Instant::now();
                    let cached_keys = Arc::new(tokio::sync::Mutex::new(load_keys(&runtime.config.data_dir)));
                    let mut initial_last_texts = HashMap::<String, String>::new();
                    if let Ok(records) = runtime.daemon_history_records() {
                        for rec in records {
                            if let Some(src_id) = rec.source_device_id.as_deref() {
                                let key = src_id.trim().to_ascii_uppercase();
                                if !key.is_empty() && !initial_last_texts.contains_key(&key) {
                                    initial_last_texts.insert(key, rec.content.clone());
                                }
                            }
                        }
                    }
                    let last_received_text = Arc::new(tokio::sync::Mutex::new(initial_last_texts));
                    let recent_gatt_pulls = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::<(crate::bluetooth::bluez_adapter::Address, u8), std::time::Instant>::new()));
                    // Phone advertisements are often encrypted with a rotated
                    // advertising key. When that happens the GATT channel is the
                    // only way to read the clipboard, so remember the last A2
                    // payload and pull only when it changes.
                    let mut last_latest_pull: HashMap<String, (Vec<u8>, std::time::Instant)> = HashMap::new();
                    let mut latest_fcc0_addr: HashMap<String, (crate::bluetooth::bluez_adapter::Address, std::time::Instant)> = HashMap::new();
                    let successful_ble_peers: Arc<tokio::sync::Mutex<HashMap<String, (crate::bluetooth::bluez_adapter::Address, String)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let unconnectable_addrs: Arc<tokio::sync::Mutex<HashMap<crate::bluetooth::bluez_adapter::Address, std::time::Instant>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let in_flight_pulls: Arc<tokio::sync::Mutex<HashSet<String>>> =
                        Arc::new(tokio::sync::Mutex::new(HashSet::new()));
                    let learned_d2d_keys: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let last_device_info_sync: Arc<tokio::sync::Mutex<HashMap<String, std::time::Instant>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let mut pull_tick = tokio::time::interval(std::time::Duration::from_secs(2));
                    pull_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        if !runtime.transport.ble_running.load(Ordering::Acquire) {
                            break;
                        }
                        tokio::select! {
                            adv_opt = rx.recv() => {
                                let Some(adv) = adv_opt else {
                                    break;
                                };
                                if let Some(device) = crate::continuity::discovery::mdns::DiscoveredXiaomiDevice::from_ble_advertisement(&adv) {
                                    if adv.is_fcc0 {
                                        latest_fcc0_addr.insert(
                                            device.device_id.clone(),
                                            (adv.address, std::time::Instant::now()),
                                        );
                                        let existing_addr = runtime
                                            .transport
                                            .ble_device_addresses
                                            .lock()
                                            .unwrap()
                                            .get(&device.device_id.to_ascii_uppercase())
                                            .copied();
                                        let keep_existing = match existing_addr {
                                            Some(prev) if prev != adv.address => {
                                                let prev_conn = match adapter.device(prev) {
                                                    Ok(d) => d.is_connected().await.unwrap_or(false),
                                                    Err(_) => false,
                                                };
                                                let new_conn = match adapter.device(adv.address) {
                                                    Ok(d) => d.is_connected().await.unwrap_or(false),
                                                    Err(_) => false,
                                                };
                                                prev_conn && !new_conn
                                            }
                                            _ => false,
                                        };
                                        if !keep_existing {
                                            runtime
                                                .transport
                                                .ble_device_addresses
                                                .lock()
                                                .unwrap()
                                                .insert(device.device_id.to_ascii_uppercase(), adv.address);
                                        }
                                    } else if !successful_ble_peers.lock().await.contains_key(&device.device_id) {
                                        let has_fresh_fcc0 = latest_fcc0_addr
                                            .get(&device.device_id)
                                            .is_some_and(|(_, seen)| seen.elapsed() < std::time::Duration::from_secs(60));
                                        if !has_fresh_fcc0 {
                                            runtime
                                                .transport
                                                .ble_device_addresses
                                                .lock()
                                                .unwrap()
                                                .insert(device.device_id.to_ascii_uppercase(), adv.address);
                                        }
                                    }
                                    if let Some(discovery) = &*runtime.transport.discovery.lock().unwrap() {
                                        discovery.record_ble_device(device.clone());
                                    }
                                    if let Ok(dev) = adapter.device(adv.address) {
                                        if dev.is_connected().await.unwrap_or(false) {
                                            successful_ble_peers
                                                .lock()
                                                .await
                                                .insert(device.device_id.clone(), (adv.address, device.device_name.clone()));
                                            runtime
                                                .transport
                                                .ble_device_addresses
                                                .lock()
                                                .unwrap()
                                                .insert(device.device_id.to_ascii_uppercase(), adv.address);
                                        }
                                    }

                                    let mut keys = cached_keys.lock().await.clone();
                                    if keys.is_empty() && last_keys_reload.elapsed() > std::time::Duration::from_secs(10) {
                                        keys = load_keys(&runtime.config.data_dir);
                                        *cached_keys.lock().await = keys.clone();
                                        last_keys_reload = std::time::Instant::now();
                                    }

                                    let mut event_opt = if let Some(a2) = adv.fcc0_a2_payload.as_ref() {
                                        coordinator.try_decrypt_fcc0_event(a2, &keys)
                                    } else if adv.apps_data.is_some() {
                                        coordinator.try_decrypt_advertisement_event(&adv.raw_data, &keys)
                                    } else {
                                        None
                                    };

                                    if event_opt.is_none()
                                        && (adv.fcc0_a2_payload.is_some() || adv.apps_data.is_some())
                                        && last_keys_reload.elapsed() > std::time::Duration::from_secs(10)
                                    {
                                        let fresh_keys = load_keys(&runtime.config.data_dir);
                                        last_keys_reload = std::time::Instant::now();
                                        if fresh_keys != keys {
                                            keys = fresh_keys;
                                            *cached_keys.lock().await = keys.clone();
                                            event_opt = if let Some(a2) = adv.fcc0_a2_payload.as_ref() {
                                                coordinator.try_decrypt_fcc0_event(a2, &keys)
                                            } else {
                                                coordinator.try_decrypt_advertisement_event(&adv.raw_data, &keys)
                                            };
                                        }
                                    }
                                    match event_opt {
                                        Some(crate::bluetooth::ble_clipboard_sync::InboundBleClipboard::InlineText {
                                            text,
                                            source_name,
                                            sequence_id,
                                        }) => {
                                            let dev_key = device.device_id.to_ascii_uppercase();
                                            let mut last = last_received_text.lock().await;
                                            let is_duplicate = last.get(&dev_key).is_some_and(|prev| prev == &text);

                                            if !is_duplicate {
                                                last.insert(dev_key, text.clone());
                                                drop(last);
                                                tracing::info!(text_len = text.len(), %source_name, is_fcc0 = adv.is_fcc0, "Decrypted and extracted inline clipboard text from BLE advertisement!");
                                                runtime.handle_xiaomi_clipboard_event(XiaomiInboundClipboardEvent {
                                                    kind: "text".to_string(),
                                                    text,
                                                    path: String::new(),
                                                    file_name: String::new(),
                                                    mime_type: "text/plain".to_string(),
                                                    sequence_id,
                                                    source_device_id: device.device_id.clone(),
                                                    source_device_name: device.device_name.clone(),
                                                    source_device_type: "phone".to_string(),
                                                    created_at_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64,
                                                });
                                            }
                                        }
                                        Some(crate::bluetooth::ble_clipboard_sync::InboundBleClipboard::RequiresGattPull {
                                            source_name,
                                            sequence_id,
                                        }) => {
                                            let wlan_active = runtime
                                                .transport
                                                .connected_xiaomi_devices
                                                .lock()
                                                .unwrap()
                                                .contains(&device.device_id.to_ascii_uppercase())
                                                || has_fresh_wlan_endpoint(&runtime.config.data_dir, &device.device_id);
                                            if wlan_active {
                                                continue;
                                            }
                                            let mut recent = recent_gatt_pulls.lock().await;
                                            let now = std::time::Instant::now();
                                            recent.retain(|_, t| now.duration_since(*t) < std::time::Duration::from_secs(45));
                                            if let Some(prev) = recent.get(&(adv.address, sequence_id)) {
                                                if now.duration_since(*prev) < std::time::Duration::from_secs(3) {
                                                    continue;
                                                }
                                            }
                                            recent.insert((adv.address, sequence_id), now);
                                            drop(recent);

                                            let adapter_clone = Arc::clone(&adapter);
                                            let target_addr = adv.address;
                                            let keys_clone = keys.clone();
                                            let runtime_clone = Arc::clone(&runtime);
                                            let last_text_clone = Arc::clone(&last_received_text);
                                            let device_id = device.device_id.clone();
                                            let device_name = device.device_name.clone();
                                            tokio::spawn(async move {
                                                if crate::bluetooth::gatt_client::is_high_priority_gatt_pending() {
                                                    return;
                                                }
                                                tracing::info!(
                                                    %target_addr,
                                                    %source_name,
                                                    sequence_id,
                                                    "Triggering GATT long text channel pull for Xiaomi clipboard (>40 bytes)"
                                                );
                                                    let d2d_map = load_d2d_keys(&runtime_clone.config.data_dir);
                                                    let peer_did = peer_did_for_short_id(&runtime_clone.config.data_dir, &device_id);
                                                    let (d2d_keys, peer_key_index) = match peer_did
                                                        .as_deref()
                                                        .and_then(|did| d2d_map.get(did))
                                                        .or_else(|| d2d_map.get(&source_name))
                                                        .or_else(|| d2d_map.values().next())
                                                    {
                                                        Some((k, idx)) => (Some(crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*k)), Some(*idx)),
                                                        None => (None, None),
                                                    };
                                                    let identity_opt = crate::continuity::identity::bootstrap::load_enrolled_identity(&runtime_clone.config.data_dir).ok();
                                                    let local_cred = identity_opt.as_ref().and_then(|id| {
                                                        use prost::Message as _;
                                                        let cred = crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()?;
                                                        let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                                                            trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                                                            same_account_credential: cred,
                                                            ..Default::default()
                                                        }
                                                        .encode_to_vec();
                                                        Some((id.uid.clone(), group_cred))
                                                    });
                                                    match crate::bluetooth::gatt_client::GattClient::fetch_long_text(
                                                        adapter_clone,
                                                        target_addr,
                                                        sequence_id,
                                                        d2d_keys,
                                                        peer_key_index,
                                                        local_cred,
                                                        identity_opt,
                                                        &keys_clone,
                                                    )
                                                    .await
                                                    {
                                                        Ok(text) if !text.is_empty() => {
                                                            let dev_key = device_id.to_ascii_uppercase();
                                                            let mut last = last_text_clone.lock().await;
                                                            let is_dup = last.get(&dev_key).is_some_and(|prev| prev == &text);
                                                            if !is_dup {
                                                                last.insert(dev_key, text.clone());
                                                                drop(last);
                                                                tracing::info!(
                                                                    %target_addr,
                                                                    text_len = text.len(),
                                                                    "Successfully fetched and decrypted long text via GATT!"
                                                                );
                                                                runtime_clone.handle_xiaomi_clipboard_event(
                                                                    XiaomiInboundClipboardEvent {
                                                                        kind: "text".to_string(),
                                                                        text,
                                                                        path: String::new(),
                                                                        file_name: String::new(),
                                                                        mime_type: "text/plain".to_string(),
                                                                        sequence_id,
                                                                        source_device_id: device_id,
                                                                        source_device_name: device_name,
                                                                        source_device_type: "phone".to_string(),
                                                                        created_at_ms: std::time::SystemTime::now()
                                                                            .duration_since(std::time::UNIX_EPOCH)
                                                                            .unwrap_or_default()
                                                                            .as_millis() as i64,
                                                                    },
                                                                );
                                                            }
                                                        }
                                                        Ok(_) => {}
                                                        Err(err) => {
                                                            tracing::debug!(
                                                                %target_addr,
                                                                ?err,
                                                                "Failed or timed out pulling long text via GATT"
                                                            );
                                                        }
                                                    }
                                                });
                                        }
                                        None => {
                                            tracing::debug!(
                                                is_fcc0 = adv.is_fcc0,
                                                has_a2 = adv.fcc0_a2_payload.is_some(),
                                                "BLE advertisement carried no decryptable clipboard event"
                                            );
                                            // The advertisement could not be decrypted
                                            // (common after the phone rotates its
                                            // advertising key). Fall back to the
                                            // authenticated GATT channel: pull immediately
                                            // when A2 changes, and poll every 15 s because
                                            // HyperOS does not advertise A2 for every
                                            // clipboard update.
                                            let signature = adv
                                                .fcc0_a2_payload
                                                .clone()
                                                .unwrap_or_default();
                                            let now = std::time::Instant::now();
                                            // HyperOS 4 phones expose the clipboard
                                            // service over 0xFCC0, while older MIUI
                                            // devices (Xiaomi 13) use the legacy
                                            // 0xFDAA GATT service on their advertising
                                            // address. Try either for known peers.
                                            let known_connectable = adv.is_fcc0
                                                || peer_did_for_short_id(
                                                    &runtime.config.data_dir,
                                                    &device.device_id,
                                                )
                                                .is_some();
                                            if !known_connectable {
                                                continue;
                                            }
                                            let pull_addr = if let Some(working_addr) =
                                                successful_ble_peers.lock().await.get(&device.device_id).map(|(addr, _)| *addr)
                                            {
                                                working_addr
                                            } else {
                                                let candidate_addr = latest_fcc0_addr
                                                    .get(&device.device_id)
                                                    .and_then(|(fcc0_addr, seen_at)| {
                                                        (now.duration_since(*seen_at)
                                                            < std::time::Duration::from_secs(60))
                                                        .then_some(*fcc0_addr)
                                                    })
                                                    .unwrap_or(adv.address);
                                                let is_dead = unconnectable_addrs
                                                    .lock()
                                                    .await
                                                    .get(&candidate_addr)
                                                    .is_some_and(|at| {
                                                        now.duration_since(*at)
                                                            < std::time::Duration::from_secs(15)
                                                    });
                                                if is_dead {
                                                    continue;
                                                }
                                                candidate_addr
                                            };
                                            let wlan_connected = runtime
                                                .transport
                                                .connected_xiaomi_devices
                                                .lock()
                                                .unwrap()
                                                .contains(&device.device_id.to_ascii_uppercase())
                                                || has_fresh_wlan_endpoint(&runtime.config.data_dir, &device.device_id);
                                            let should_pull = !wlan_connected && match last_latest_pull.get(&device.device_id) {
                                                Some((previous, pulled_at)) => {
                                                    let changed =
                                                        !signature.is_empty() && previous != &signature;
                                                    let elapsed = now.duration_since(*pulled_at);
                                                    (changed
                                                        && elapsed
                                                            > std::time::Duration::from_millis(120))
                                                        || elapsed
                                                            > std::time::Duration::from_secs(45)
                                                }
                                                None => true,
                                            };
                                            if should_pull {
                                                let next_sig = if !signature.is_empty() {
                                                    signature
                                                } else {
                                                    last_latest_pull
                                                        .get(&device.device_id)
                                                        .map(|(s, _)| s.clone())
                                                        .unwrap_or_default()
                                                };
                                                last_latest_pull
                                                    .insert(device.device_id.clone(), (next_sig, now));
                                                spawn_ble_clipboard_pull(
                                                    Arc::clone(&runtime),
                                                    Arc::clone(&adapter),
                                                    pull_addr,
                                                    device.device_id.clone(),
                                                    device.device_name.clone(),
                                                    Arc::clone(&cached_keys),
                                                    Arc::clone(&last_received_text),
                                                    Arc::clone(&successful_ble_peers),
                                                    Arc::clone(&unconnectable_addrs),
                                                    Arc::clone(&in_flight_pulls),
                                                    Arc::clone(&learned_d2d_keys),
                                                    Arc::clone(&last_device_info_sync),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Some(inbound_bytes) = gatt_inbound_rx.recv() => {
                                tracing::info!(bytes = inbound_bytes.len(), "Received inbound BLE GATT write");
                                let keys = {
                                    let mut k = cached_keys.lock().await;
                                    if k.is_empty() {
                                        *k = load_keys(&runtime.config.data_dir);
                                    }
                                    k.clone()
                                };
                                let raw = if inbound_bytes.len() >= 3 && inbound_bytes[0] == 0xFF {
                                    &inbound_bytes[3..]
                                } else {
                                    &inbound_bytes[..]
                                };
                                let raw = crate::bluetooth::gatt_client::decode_ble_data_formatter(raw);
                                let inner_tp = crate::continuity::wire::trans_packet::decode_trans_packet(raw)
                                    .map(|tp| tp.payload)
                                    .unwrap_or(raw);
                                if let Ok(mc) = crate::continuity::wire::netbus_frame::decode_miconnect_frame(inner_tp) {
                                    handle_inbound_gatt_miconnect_frame(&runtime, mc).await;
                                    continue;
                                }
                                let text_opt = if let Ok(Some(text)) = crate::continuity::channel_rpc::decode_clipboard_response_text(raw) {
                                    Some(text)
                                } else if let Ok((_dest, encrypted, payload)) = crate::continuity::wire::netbus_frame::decode_phys_reuse_payload_v2(raw) {
                                    if encrypted {
                                        coordinator.try_decrypt_advertisement(payload, &keys).map(|(t, _)| t)
                                    } else if payload.first() == Some(&1) && payload.len() > 1 {
                                        let topic_bytes = &payload[1..];
                                        if let Ok(records) = crate::services::clipboard::message_center::decode_static_topic_message(topic_bytes) {
                                            records.into_iter()
                                                .find(|r| r.topic_id == crate::services::clipboard::message_center::UNIVERSAL_CLIPBOARD_TOPIC_ID)
                                                .and_then(|r| crate::services::clipboard::topic_payload::TopicMessage::from_message_data(&crate::services::clipboard::topic_payload::MessageDataPayload { base_data: r.base_data, extend_data: r.extend_data }).ok())
                                                .and_then(|t| t.get_text().map(|s| s.to_string()))
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else if let Some((text, _)) = coordinator.try_decrypt_advertisement(&inbound_bytes, &keys) {
                                    Some(text)
                                } else if let Ok(Some(text)) = coordinator.process_inbound_inline(&inbound_bytes, &[]) {
                                    Some(text)
                                } else if let Ok(msg) = crate::services::clipboard::message_center::parse_universal_clipboard_sync_frame(
                                    if inbound_bytes.first() == Some(&0x02) { &inbound_bytes[1..] } else { &inbound_bytes }
                                ) {
                                    if let Ok(topic) = crate::services::clipboard::topic_payload::TopicMessage::from_message_data(&msg.payload) {
                                        topic.get_text().map(|s| s.to_string())
                                    } else {
                                        None
                                    }
                                } else if let Ok(text) = String::from_utf8(inbound_bytes.clone()) {
                                    if !text.trim().is_empty() {
                                        Some(text)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                if let Some(text) = text_opt {
                                    let dev_key = "BLE_GATT".to_string();
                                    let mut last = last_received_text.lock().await;
                                    let is_duplicate = last.get(&dev_key).is_some_and(|prev| prev == &text);

                                    if !is_duplicate {
                                        last.insert(dev_key, text.clone());
                                        drop(last);
                                        runtime.handle_xiaomi_clipboard_event(XiaomiInboundClipboardEvent {
                                            kind: "text".to_string(),
                                            text,
                                            path: String::new(),
                                            file_name: String::new(),
                                            mime_type: "text/plain".to_string(),
                                            sequence_id: 1,
                                            source_device_id: "BLE_GATT".to_string(),
                                            source_device_name: "Xiaomi Phone".to_string(),
                                            source_device_type: "phone".to_string(),
                                            created_at_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64,
                                        });
                                    }
                                }
                            }
                            _ = pull_tick.tick() => {
                                if !runtime.transport.ble_running.load(Ordering::Acquire) {
                                    break;
                                }
                                // Poll known phones even when they stop
                                // advertising: the input-method provider only
                                // exposes clipboard items copied in the last
                                // ten minutes, so advertisement-driven polling
                                // alone can miss them.
                                let now = std::time::Instant::now();
                                let peers = successful_ble_peers.lock().await.clone();
                                {
                                    let mut k = cached_keys.lock().await;
                                    if k.is_empty() {
                                        *k = load_keys(&runtime.config.data_dir);
                                    }
                                }
                                for (device_id, (address, name)) in peers {
                                    if runtime
                                        .transport
                                        .connected_xiaomi_devices
                                        .lock()
                                        .unwrap()
                                        .contains(&device_id.to_ascii_uppercase())
                                        || has_fresh_wlan_endpoint(&runtime.config.data_dir, &device_id)
                                    {
                                        continue;
                                    }
                                    let should_pull = last_latest_pull
                                        .get(&device_id)
                                        .map_or(true, |(_, pulled_at)| {
                                            now.duration_since(*pulled_at)
                                                > std::time::Duration::from_secs(45)
                                        });
                                    if should_pull {
                                        let prev_sig = last_latest_pull
                                            .get(&device_id)
                                            .map(|(sig, _)| sig.clone())
                                            .unwrap_or_default();
                                        last_latest_pull.insert(device_id.clone(), (prev_sig, now));
                                        spawn_ble_clipboard_pull(
                                            Arc::clone(&runtime),
                                            Arc::clone(&adapter),
                                            address,
                                            device_id,
                                            name,
                                            Arc::clone(&cached_keys),
                                            Arc::clone(&last_received_text),
                                            Arc::clone(&successful_ble_peers),
                                            Arc::clone(&unconnectable_addrs),
                                            Arc::clone(&in_flight_pulls),
                                            Arc::clone(&learned_d2d_keys),
                                            Arc::clone(&last_device_info_sync),
                                        );
                                    }
                                }
                            }
                            Some(builder) = adv_update_rx.recv() => {
                                let existing_adv = runtime
                                    .transport
                                    .ble_advertiser
                                    .lock()
                                    .unwrap()
                                    .take();
                                if let Some(mut adv) = existing_adv {
                                    if let Err(err) = adv.update(&adapter, &builder).await {
                                        tracing::warn!(?err, "Failed to update BLE advertisement with clipboard");
                                    } else {
                                        tracing::info!("Updated BLE 5.0 advertisement with outbound clipboard data!");
                                    }
                                    *runtime.transport.ble_advertiser.lock().unwrap() = Some(adv);
                                } else if let Ok(adv) = crate::bluetooth::ble_advertiser::BleAdvertiser::start(&adapter, &builder).await {
                                    *runtime.transport.ble_advertiser.lock().unwrap() = Some(adv);
                                    tracing::info!("Started BLE 5.0 advertisement with outbound clipboard data!");
                                }
                            }
                            // Every branch above is pattern-matched; without this arm
                            // tokio::select! panics when all senders are dropped during
                            // service shutdown.
                            else => break,
                        }
                    }
                });
            });
    }

}

/// Used both for advertisement-triggered pulls and the periodic fallback.
fn spawn_ble_clipboard_pull(
    runtime: Arc<Runtime>,
    adapter: Arc<crate::bluetooth::bluez_adapter::Adapter>,
    target_addr: crate::bluetooth::bluez_adapter::Address,
    device_id: String,
    device_name: String,
    cached_keys: Arc<tokio::sync::Mutex<Vec<([u8; 32], String)>>>,
    last_text: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    successful: Arc<tokio::sync::Mutex<HashMap<String, (crate::bluetooth::bluez_adapter::Address, String)>>>,
    unconnectable: Arc<tokio::sync::Mutex<HashMap<crate::bluetooth::bluez_adapter::Address, std::time::Instant>>>,
    in_flight: Arc<tokio::sync::Mutex<HashSet<String>>>,
    learned_d2d: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>>,
    last_device_info_sync: Arc<tokio::sync::Mutex<HashMap<String, std::time::Instant>>>,
) {
    tokio::spawn(async move {
                                                        if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
                                                            || crate::bluetooth::gatt_client::is_high_priority_gatt_pending()
                                                            || runtime
                                                                .plugin_host
                                                                .ringfind
                                                                .impl_handle()
                                                                .is_ringing()
                                                        {
                                                            return;
                                                        }
                                                        {
                                                            let mut guard = in_flight.lock().await;
                                                            if !guard.insert(device_id.clone()) {
                                                                return;
                                                            }
                                                        }
                                                        let data_dir = runtime.config.data_dir.clone();
                                                        let peer_did =
                                                            peer_did_for_short_id(&data_dir, &device_id);
                                                        let cached_d2d = learned_d2d.lock().await.get(&device_id).copied();
                                                        let d2d = cached_d2d.or_else(|| {
                                                            peer_did
                                                                .as_deref()
                                                                .and_then(|did| load_peer_d2d_key(&data_dir, did))
                                                        });
                                                        let identity = crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
                                                        let raw_cred = identity.as_ref().and_then(|id| {
                                                            crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
                                                        });
                                                        let local_cred = identity.as_ref().zip(raw_cred.as_ref()).map(|(id, cred)| {
                                                            use prost::Message as _;
                                                            let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                                                                trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                                                                same_account_credential: cred.clone(),
                                                                ..Default::default()
                                                            }
                                                            .encode_to_vec();
                                                            (id.uid.clone(), group_cred)
                                                        });
                                                        let need_device_info_sync = {
                                                            let guard = last_device_info_sync.lock().await;
                                                            guard
                                                                .get(&device_id)
                                                                .map_or(true, |t| t.elapsed() > std::time::Duration::from_secs(60))
                                                        };
                                                        let local_device_info = identity.as_ref().zip(raw_cred).map(|(id, cred)| {
                                                            runtime.build_local_trusted_device_info(id, cred)
                                                        });
                                                        let keys = cached_keys.lock().await.clone();
                                                        tracing::info!(%target_addr, need_device_info_sync, "Pulling current Xiaomi clipboard over BLE GATT");
                                                        let raw_result = crate::bluetooth::gatt_client::GattClient::fetch_long_text_with_key_and_device_info(
                                                            Arc::clone(&adapter),
                                                            target_addr,
                                                            0,
                                                            d2d.map(|(key, _)| crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key)),
                                                            d2d.map(|(_, idx)| idx),
                                                            local_cred,
                                                            identity,
                                                            &keys,
                                                            local_device_info,
                                                        )
                                                        .await;
                                                        in_flight.lock().await.remove(&device_id);
                                                        let result = match raw_result {
                                                            Ok((text, maybe_new_d2d, maybe_peer_info)) => {
                                                                if let Some(new_d2d) = maybe_new_d2d {
                                                                    learned_d2d.lock().await.insert(device_id.clone(), new_d2d);
                                                                    runtime
                                                                        .transport
                                                                        .ble_learned_d2d
                                                                        .lock()
                                                                        .unwrap()
                                                                        .insert(device_id.to_ascii_uppercase(), new_d2d);
                                                                } else if let Some(existing_d2d) = d2d {
                                                                    runtime
                                                                        .transport
                                                                        .ble_learned_d2d
                                                                        .lock()
                                                                        .unwrap()
                                                                        .insert(device_id.to_ascii_uppercase(), existing_d2d);
                                                                }
                                                                runtime
                                                                    .transport
                                                                    .ble_device_addresses
                                                                    .lock()
                                                                    .unwrap()
                                                                    .insert(device_id.to_ascii_uppercase(), target_addr);
                                                                if let Some(peer_info) = maybe_peer_info {
                                                                    last_device_info_sync
                                                                        .lock()
                                                                        .await
                                                                        .insert(device_id.clone(), std::time::Instant::now());
                                                                    if peer_info.adv_key.len() == 32 {
                                                                        let mut adv_arr = [0u8; 32];
                                                                        adv_arr.copy_from_slice(&peer_info.adv_key);
                                                                        let mut ck = cached_keys.lock().await;
                                                                        if !ck.iter().any(|(k, _)| *k == adv_arr) {
                                                                            ck.insert(0, (adv_arr, peer_info.device_name.clone()));
                                                                            tracing::info!(%device_id, peer_name = %peer_info.device_name, "Learned fresh phone BLE adv_key from TrustedDeviceInfoFrame");
                                                                        }
                                                                    }
                                                                    let caps = crate::continuity::session::ipc_bus::extract_human_capabilities(&peer_info.business_services);
                                                                    let actual_id = if !peer_info.device_id_short.trim().is_empty() {
                                                                        peer_info.device_id_short.trim().to_ascii_uppercase()
                                                                    } else if !peer_info.device_id.trim().is_empty() {
                                                                        peer_info.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                                                                    } else {
                                                                        device_id.to_ascii_uppercase()
                                                                    };
                                                                    runtime.record_peer_device_metadata(
                                                                        &actual_id,
                                                                        &peer_info.device_name,
                                                                        &peer_info.model_name,
                                                                        &peer_info.market_name,
                                                                        Some(peer_info.screen_state),
                                                                        &peer_info.lyra_version,
                                                                        &peer_info.ssid,
                                                                        &caps,
                                                                    );
                                                                    let valid_wlan = peer_info.wifi_switch != 0
                                                                        && !peer_info.ip.is_empty()
                                                                        && peer_info.kcp_port > 0
                                                                        && is_same_lan_subnet(&peer_info.ip);
                                                                    let endpoints_path = data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
                                                                    let mut map = std::fs::read(&endpoints_path)
                                                                        .ok()
                                                                        .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
                                                                        .unwrap_or_default();
                                                                    let now_ms = std::time::SystemTime::now()
                                                                        .duration_since(std::time::UNIX_EPOCH)
                                                                        .unwrap_or_default()
                                                                        .as_millis() as i64;
                                                                    if valid_wlan {
                                                                        if let Some(disc) = runtime.transport.discovery.lock().unwrap().as_ref() {
                                                                            disc.update_device_wlan_endpoint(
                                                                                &actual_id,
                                                                                &peer_info.device_name,
                                                                                &peer_info.ip,
                                                                                peer_info.kcp_port as u16,
                                                                            );
                                                                        }
                                                                        let entry = map
                                                                            .entry(actual_id.clone())
                                                                            .or_insert_with(|| serde_json::json!({ "device_id": actual_id }));
                                                                        if let Some(obj) = entry.as_object_mut() {
                                                                            obj.insert("device_id".to_string(), serde_json::Value::String(actual_id.clone()));
                                                                            obj.insert("device_name".to_string(), serde_json::Value::String(if peer_info.device_name.is_empty() { device_name.clone() } else { peer_info.device_name.clone() }));
                                                                            obj.insert("ip".to_string(), serde_json::Value::String(peer_info.ip.clone()));
                                                                            obj.insert("kcp_port".to_string(), serde_json::Value::from(peer_info.kcp_port));
                                                                            obj.insert("updated_at_ms".to_string(), serde_json::Value::from(now_ms));
                                                                            if !peer_info.model_name.is_empty() {
                                                                                obj.insert("model_name".to_string(), serde_json::Value::String(peer_info.model_name.clone()));
                                                                            }
                                                                            if !peer_info.market_name.is_empty() {
                                                                                obj.insert("market_name".to_string(), serde_json::Value::String(peer_info.market_name.clone()));
                                                                            }
                                                                            obj.insert("screen_state".to_string(), serde_json::Value::from(peer_info.screen_state));
                                                                            if !peer_info.lyra_version.is_empty() {
                                                                                obj.insert("lyra_version".to_string(), serde_json::Value::String(peer_info.lyra_version.clone()));
                                                                            }
                                                                            if !peer_info.ssid.is_empty() {
                                                                                obj.insert("ssid".to_string(), serde_json::Value::String(peer_info.ssid.clone()));
                                                                            }
                                                                            if !caps.is_empty() {
                                                                                obj.insert("capabilities".to_string(), serde_json::json!(caps));
                                                                            }
                                                                        }
                                                                    } else {
                                                                        runtime
                                                                            .transport
                                                                            .connected_xiaomi_devices
                                                                            .lock()
                                                                            .unwrap()
                                                                            .remove(&actual_id);
                                                                        let entry = map
                                                                            .entry(actual_id.clone())
                                                                            .or_insert_with(|| serde_json::json!({ "device_id": actual_id }));
                                                                        if let Some(obj) = entry.as_object_mut() {
                                                                            obj.insert("device_id".to_string(), serde_json::Value::String(actual_id));
                                                                            obj.insert("device_name".to_string(), serde_json::Value::String(if peer_info.device_name.is_empty() { device_name.clone() } else { peer_info.device_name.clone() }));
                                                                            obj.insert("ip".to_string(), serde_json::Value::String(String::new()));
                                                                            obj.insert("kcp_port".to_string(), serde_json::Value::from(0));
                                                                            obj.insert("updated_at_ms".to_string(), serde_json::Value::from(now_ms));
                                                                            if !peer_info.model_name.is_empty() {
                                                                                obj.insert("model_name".to_string(), serde_json::Value::String(peer_info.model_name.clone()));
                                                                            }
                                                                            if !peer_info.market_name.is_empty() {
                                                                                obj.insert("market_name".to_string(), serde_json::Value::String(peer_info.market_name.clone()));
                                                                            }
                                                                            obj.insert("screen_state".to_string(), serde_json::Value::from(peer_info.screen_state));
                                                                            if !peer_info.lyra_version.is_empty() {
                                                                                obj.insert("lyra_version".to_string(), serde_json::Value::String(peer_info.lyra_version.clone()));
                                                                            }
                                                                            if !peer_info.ssid.is_empty() {
                                                                                obj.insert("ssid".to_string(), serde_json::Value::String(peer_info.ssid.clone()));
                                                                            }
                                                                            if !caps.is_empty() {
                                                                                obj.insert("capabilities".to_string(), serde_json::json!(caps));
                                                                            }
                                                                        }
                                                                    }
                                                                    if let Ok(bytes) = serde_json::to_vec(&map) {
                                                                        let _ = std::fs::write(&endpoints_path, bytes);
                                                                    }
                                                                }
                                                                runtime
                                                                    .transport
                                                                    .ble_authenticated_devices
                                                                    .lock()
                                                                    .unwrap()
                                                                    .insert(device_id.to_ascii_uppercase());
                                                                runtime
                                                                    .transport
                                                                    .ble_clipboard_ready
                                                                    .store(true, Ordering::Release);
                                                                let account_hash = *runtime.account.same_account_hash.lock().unwrap();
                                                                if let Some(discovery) = &*runtime.transport.discovery.lock().unwrap() {
                                                                    discovery.touch_ble_device(&device_id, &device_name, account_hash);
                                                                }
                                                                successful
                                                                    .lock()
                                                                    .await
                                                                    .insert(device_id.clone(), (target_addr, device_name.clone()));
                                                                Ok(text)
                                                            }
                                                            Err(err) => {
                                                                let still_connected = match adapter.device(target_addr) {
                                                                    Ok(dev) => dev.is_connected().await.unwrap_or(false),
                                                                    Err(_) => false,
                                                                };
                                                                if !still_connected {
                                                                    unconnectable
                                                                        .lock()
                                                                        .await
                                                                        .insert(target_addr, std::time::Instant::now());
                                                                    let mut succ = successful.lock().await;
                                                                    if succ.get(&device_id).is_some_and(|(addr, _)| *addr == target_addr) {
                                                                        succ.remove(&device_id);
                                                                    }
                                                                }
                                                                Err(err)
                                                            }
                                                        };
                                                        match result {
                                                            Ok(text) if !text.is_empty() => {
                                                                let dev_key = device_id.to_ascii_uppercase();
                                                                let mut last = last_text.lock().await;
                                                                let duplicate = last
                                                                    .get(&dev_key)
                                                                    .is_some_and(|previous| previous == &text);
                                                                if !duplicate {
                                                                    last.insert(dev_key, text.clone());
                                                                    drop(last);
                                                                    runtime.handle_xiaomi_clipboard_event(XiaomiInboundClipboardEvent {
                                                                        kind: "text".to_string(),
                                                                        text,
                                                                        path: String::new(),
                                                                        file_name: String::new(),
                                                                        mime_type: "text/plain".to_string(),
                                                                        sequence_id: 0,
                                                                        source_device_id: device_id,
                                                                        source_device_name: device_name,
                                                                        source_device_type: "phone".to_string(),
                                                                        created_at_ms: std::time::SystemTime::now()
                                                                            .duration_since(std::time::UNIX_EPOCH)
                                                                            .unwrap_or_default()
                                                                            .as_millis() as i64,
                                                                    });
                                                                }
                                                            }
                                                            Ok(_) => tracing::info!(%target_addr, "BLE GATT clipboard pull returned no text"),
                                                            Err(error) => tracing::info!(%target_addr, ?error, "BLE GATT clipboard pull failed"),
                                                        }
    });
}

static GATT_SERVER_HANDSHAKES: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            u32,
            (
                crate::continuity::auth::chain::SameAccountServerHandshake,
                u32,
            ),
        >,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Handle an inbound `MiConnectFrame` written by a Xiaomi phone to our BlueZ `GattServer`
/// (`0xFCC0` / `0xFDAA`), answering physical device-info syncs and logical P2P medium upgrades.
async fn handle_inbound_gatt_miconnect_frame(
    runtime: &Arc<Runtime>,
    mc: crate::continuity::wire::netbus_frame::MiConnectFrame,
) {
    use crate::continuity::wire::logical_channel::{
        decode_protocol_logical_frame, encode_protocol_miconnect_frame,
    };
    use crate::continuity::wire::netbus_frame::{
        auth_handshake_inner_frame, build_miconnect_physical_sync_response,
        decode_logi_conn_inner_frame, decode_miconnect_frame, logi_conn_inner_frame,
        phys_conn_frame, response_inner_frame, AuthHandshakeFrame, DeviceInfo,
        LogiConnResponseFrame, NetworkInfo, OptionalBool, PhysConnSyncDeviceInfoResponseFrame,
        WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
    };
    use crate::continuity::wire::trans_packet::encode_trans_packet;
    use prost::Message as _;
    let Some(v0) = mc.frame_v0 else {
        return;
    };
    let data_dir = runtime.config.data_dir.clone();
    let identity =
        crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
    let raw_cred = identity.as_ref().and_then(|id| {
        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
    });
    let local_device_info = identity
        .as_ref()
        .zip(raw_cred.clone())
        .map(|(id, cred)| runtime.build_local_trusted_device_info(id, cred));
    let local_short_id = hex::encode_upper(runtime.local_ble_short_id());
    let uid_str = identity.as_ref().map(|i| i.uid.as_str()).unwrap_or("");
    let uid_hash_hex = if !uid_str.is_empty() {
        hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(uid_str))
    } else {
        String::new()
    };
    let reset_and_send_gatt_notify = |pkt: &[u8], reset_seq: bool| {
        if let Ok(guard) = runtime.transport.ble_gatt_server.lock() {
            if let Some(srv) = guard.as_ref() {
                if reset_seq {
                    srv.reset_notify_seq();
                }
                srv.send_notify(pkt);
            }
        }
    };
    let send_gatt_notify = |pkt: &[u8]| reset_and_send_gatt_notify(pkt, false);

    let mut all_logi_frames = v0.logi_conn_frames;
    if let Some(phys) = v0.phys_conn_frame {
        if let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(req)) = phys.frame {
            tracing::info!("Received inbound PhysConnSyncDeviceInfoRequestFrame on GATT Server");
            if !req.conn_private_data.is_empty() {
                if let Ok(inner_mc) = decode_miconnect_frame(&req.conn_private_data) {
                    if let Some(in_v0) = inner_mc.frame_v0 {
                        all_logi_frames.extend(in_v0.logi_conn_frames);
                    }
                } else if let Ok(si) =
                    crate::continuity::wire::netbus_frame::LogiConnSyncInfoFrame::decode(
                        &req.conn_private_data[..],
                    )
                {
                    let inner = crate::continuity::wire::netbus_frame::sync_info_inner_frame(si);
                    if let Ok(data) =
                        crate::continuity::wire::netbus_frame::encode_logi_conn_inner_frame(&inner)
                    {
                        all_logi_frames.push(crate::continuity::wire::netbus_frame::LogiConnFrame {
                            local_id: 1,
                            remote_id: 0,
                            logi_conn_id: 1,
                            encrypt: false,
                            data,
                        });
                    }
                }
            }
            let phys_resp = PhysConnSyncDeviceInfoResponseFrame {
                timestamp_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1),
                device_info: Some(DeviceInfo {
                    field1_unknown: 0,
                    device_id: local_short_id.clone(),
                    has_temp_device_id: !uid_hash_hex.is_empty(),
                    temp_device_id: uid_hash_hex,
                    device_type: 4,
                    device_name: runtime.config.device_name.clone(),
                    field7_unknown: 0,
                    field8_unknown: String::new(),
                    group_id: 0,
                    wifi_capabilities: Some(WifiCapabilites { value: 0x0078_bcef }),
                    field11_unknown: None,
                    field12_unknown: None,
                    field13_unknown: 0,
                    field14_unknown: 0,
                    field15_unknown: String::new(),
                    field16_unknown: String::new(),
                }),
                local_medium_type: 2,
                conn_private_data: Vec::new(),
                result_code: 0,
                network_infos: vec![
                    NetworkInfo {
                        medium_type: 2,
                        state: 0,
                        connected: true,
                        is_owner: Some(OptionalBool { value: false }),
                    },
                    NetworkInfo {
                        medium_type: 32,
                        state: 0,
                        connected: true,
                        is_owner: Some(OptionalBool { value: false }),
                    },
                ],
                field7_unknown: Vec::new(),
            };
            if let Ok(resp_frame) = build_miconnect_physical_sync_response(1, phys_resp) {
                if let Ok(pkt) = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &resp_frame)
                {
                    reset_and_send_gatt_notify(&pkt, true);
                }
            }
        }
    }

    // Collect candidate D2D keys for decrypting logical frames
    let mut candidate_keys = Vec::new();
    for (sk, idx) in runtime.transport.ble_learned_d2d.lock().unwrap().values() {
        candidate_keys.push((
            crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*sk),
            *idx,
        ));
    }
    let d2d_path = data_dir.join("xiaomi").join("d2d-keys.json");
    if let Ok(bytes) = std::fs::read(&d2d_path) {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(records) = val.get("records").and_then(|v| v.as_object()) {
                for rec in records.values() {
                    if let Some(sk_b64) = rec.get("shared_session_key_b64").and_then(|v| v.as_str())
                    {
                        if let Ok(sk) =
                            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, sk_b64)
                        {
                            if sk.len() == 32 {
                                let mut arr = [0u8; 32];
                                arr.copy_from_slice(&sk);
                                let l_idx = rec
                                    .get("local_key_index")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(1) as u32;
                                candidate_keys.push((
                                    crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(arr),
                                    l_idx,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    for logi in all_logi_frames {
        let in_peer_id = (logi.local_id as u8).max(1);
        let in_conn_id = logi.logi_conn_id.max(1);
        let mut matched_key_pair = None;
        let mut decoded_inner = None;
        if logi.encrypt {
            for (cand_k, l_idx) in &candidate_keys {
                if let Ok(inner) = decode_protocol_logical_frame(&logi, Some(cand_k)) {
                    matched_key_pair = Some((cand_k.clone(), *l_idx));
                    decoded_inner = Some(inner);
                    break;
                }
            }
        } else if let Ok(inner) = decode_protocol_logical_frame(&logi, None) {
            decoded_inner = Some(inner);
        }
        let Some(inner) = decoded_inner else {
            continue;
        };
        let local_ip = local_device_info
            .as_ref()
            .map(|d| d.ip.as_str())
            .unwrap_or("");

        match &inner.frame {
            Some(logi_conn_inner_frame::Frame::SyncInfo(si)) => {
                tracing::info!(
                    in_conn_id,
                    service_name = %si.service_name,
                    device_key = si.device_key,
                    trust_level = si.trust_level,
                    field8_len = si.field8_unknown.len(),
                    "Received LogiConnSyncInfoFrame on GATT Server"
                );
                if matched_key_pair.is_none() {
                    for (cand_k, l_idx) in &candidate_keys {
                        if (!si.field8_unknown.is_empty()
                            && cand_k.open_inbound(&si.field8_unknown).is_ok())
                            || (!si.encrypted_cred.is_empty()
                                && cand_k.open_inbound(&si.encrypted_cred).is_ok())
                        {
                            matched_key_pair = Some((cand_k.clone(), *l_idx));
                            break;
                        }
                    }
                }
                if let (Some((keys, l_idx)), Some(dev_info)) =
                    (matched_key_pair.as_ref(), local_device_info.as_ref())
                {
                    if let Some(cred) = dev_info.trusted_group.as_ref().map(|g| g.encode_to_vec()) {
                        if let Ok(recip) =
                            crate::continuity::session::shared_routes::encode_quick_reciprocal_sync_info(
                                3,
                                in_peer_id,
                                in_conn_id,
                                uid_str,
                                &si.service_name,
                                (*l_idx).max(1),
                                &cred,
                                keys,
                                si.timeout,
                                si.trust_level,
                            )
                        {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &recip)
                            {
                                send_gatt_notify(&pkt);
                            }
                        }
                    }
                    if let Ok(pt) = keys.open_inbound(&si.field8_unknown) {
                        if let Ok(emb_inner) = decode_logi_conn_inner_frame(&pt) {
                            if let Some(logi_conn_inner_frame::Frame::Request(req)) =
                                emb_inner.frame
                            {
                                crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                                    in_conn_id,
                                    &req.private_data,
                                    &req.service_name,
                                );
                                let needs_p2p = req.request_conn_type == 32
                                    || emb_inner
                                        .upgrade
                                        .as_ref()
                                        .is_some_and(|u| u.server_query.is_some());
                                let mut resp = response_inner_frame(LogiConnResponseFrame {
                                    status: 0,
                                    private_data: Vec::new(),
                                    field3_enabled: true,
                                    tunnel_capacity: None,
                                    description: String::new(),
                                });
                                if needs_p2p {
                                    resp.upgrade = Some(
                                        crate::platform::wifi_p2p::build_p2p_upgrade_reply_for_query(
                                            emb_inner
                                                .upgrade
                                                .as_ref()
                                                .and_then(|u| u.server_query.as_ref()),
                                            local_ip,
                                        ),
                                    );
                                }
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    3,
                                    in_peer_id,
                                    in_conn_id,
                                    &resp,
                                    Some(keys),
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        send_gatt_notify(&pkt);
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(ref id) = identity {
                    if let Ok(recip) =
                        crate::continuity::session::shared_routes::encode_auth_reciprocal_sync_info(
                            3,
                            in_peer_id,
                            in_conn_id,
                            uid_str,
                            &si.service_name,
                        )
                    {
                        if let Ok(pkt) =
                            encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &recip)
                        {
                            send_gatt_notify(&pkt);
                        }
                    }
                    if !si.field8_unknown.is_empty() {
                        if let Ok(emb_inner) = decode_logi_conn_inner_frame(&si.field8_unknown) {
                            if let Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                                emb_inner.frame
                            {
                                let peer_cands = crate::continuity::auth::peer_store::TrustedPeerStore::load(
                                    &crate::runtime::BootstrapPaths::for_data_dir(&data_dir).trusted_peers,
                                    id,
                                )
                                .map(|s| s.credentials().cloned().collect::<Vec<_>>())
                                .unwrap_or_default();
                                let local_k_idx = rand::random::<u32>().max(1);
                                if let Ok(mut hs) =
                                    crate::continuity::auth::chain::SameAccountServerHandshake::with_peer_candidates(
                                        id.clone(),
                                        Vec::new(),
                                        None,
                                        peer_cands,
                                    )
                                {
                                    if let Ok(reply) = hs.handle_client_payload(&auth.data) {
                                        if let Some(sk) = hs
                                            .session_key()
                                            .or_else(|| hs.d2d_key())
                                            .or_else(|| hs.auth_session_key())
                                        {
                                            runtime
                                                .transport
                                                .ble_learned_d2d
                                                .lock()
                                                .unwrap()
                                                .insert(
                                                    format!("GATT_{in_conn_id}"),
                                                    (*sk, local_k_idx),
                                                );
                                        }
                                        let resp_inner = auth_handshake_inner_frame(
                                            AuthHandshakeFrame {
                                                key_index: local_k_idx,
                                                data: reply,
                                            },
                                        );
                                        if let Ok(outer) = encode_protocol_miconnect_frame(
                                            3,
                                            in_peer_id,
                                            in_conn_id,
                                            &resp_inner,
                                            None,
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &outer,
                                            ) {
                                                send_gatt_notify(&pkt);
                                            }
                                        }
                                    }
                                    GATT_SERVER_HANDSHAKES
                                        .lock()
                                        .unwrap()
                                        .insert(in_conn_id, (hs, local_k_idx));
                                }
                            }
                        }
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                if let Some(ref id) = identity {
                    let mut hs_guard = GATT_SERVER_HANDSHAKES.lock().unwrap();
                    let entry = hs_guard.entry(in_conn_id).or_insert_with(|| {
                        let peer_cands = crate::continuity::auth::peer_store::TrustedPeerStore::load(
                            &crate::runtime::BootstrapPaths::for_data_dir(&data_dir).trusted_peers,
                            id,
                        )
                        .map(|s| s.credentials().cloned().collect::<Vec<_>>())
                        .unwrap_or_default();
                        let local_k_idx = rand::random::<u32>().max(1);
                        let hs = crate::continuity::auth::chain::SameAccountServerHandshake::with_peer_candidates(
                            id.clone(),
                            Vec::new(),
                            None,
                            peer_cands,
                        )
                        .expect("SameAccountServerHandshake init");
                        (hs, local_k_idx)
                    });
                    let local_k_idx = entry.1;
                    if let Ok(reply) = entry.0.handle_client_payload(&auth.data) {
                        if let Some(sk) = entry
                            .0
                            .session_key()
                            .or_else(|| entry.0.d2d_key())
                            .or_else(|| entry.0.auth_session_key())
                        {
                            runtime
                                .transport
                                .ble_learned_d2d
                                .lock()
                                .unwrap()
                                .insert(format!("GATT_{in_conn_id}"), (*sk, local_k_idx));
                        }
                        let resp_inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                            key_index: local_k_idx,
                            data: reply,
                        });
                        if let Ok(outer) = encode_protocol_miconnect_frame(
                            3,
                            in_peer_id,
                            in_conn_id,
                            &resp_inner,
                            None,
                        ) {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                            {
                                send_gatt_notify(&pkt);
                            }
                        }
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::Request(req)) => {
                let needs_p2p = req.request_conn_type == 32
                    || inner
                        .upgrade
                        .as_ref()
                        .is_some_and(|u| u.server_query.is_some());
                tracing::info!(
                    in_conn_id,
                    service_name = %req.service_name,
                    request_conn_type = req.request_conn_type,
                    needs_p2p,
                    has_keys = matched_key_pair.is_some(),
                    "Received LogiConnRequestFrame on GATT Server"
                );
                if let Some((keys, _)) = matched_key_pair.as_ref() {
                    crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                        in_conn_id,
                        &req.private_data,
                        &req.service_name,
                    );
                    let mut resp = response_inner_frame(LogiConnResponseFrame {
                        status: 0,
                        private_data: Vec::new(),
                        field3_enabled: true,
                        tunnel_capacity: None,
                        description: String::new(),
                    });
                    if needs_p2p {
                        resp.upgrade = Some(
                            crate::platform::wifi_p2p::build_p2p_upgrade_reply_for_query(
                                inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                local_ip,
                            ),
                        );
                    }
                    if let Ok(outer) = encode_protocol_miconnect_frame(
                        3,
                        in_peer_id,
                        in_conn_id,
                        &resp,
                        Some(keys),
                    ) {
                        if let Ok(pkt) =
                            encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                        {
                            send_gatt_notify(&pkt);
                        }
                    }
                }
            }
            _ => {}
        }
        if let (Some(upg), Some((keys, _))) = (inner.upgrade.as_ref(), matched_key_pair.as_ref()) {
            if let Some(ref avail) = upg.server_available {
                tracing::info!(
                    in_conn_id,
                    "Received P2P ServerAvailable on GATT Server; spawning P2P client upgrade worker"
                );
                crate::platform::wifi_p2p::spawn_p2p_client_upgrade_worker(
                    avail.clone(),
                    3,
                    in_peer_id,
                    in_conn_id,
                    local_short_id.clone(),
                    identity.as_ref().map(|i| i.did.clone()).unwrap_or_default(),
                    runtime.config.device_name.clone(),
                    uid_str.to_string(),
                    keys.clone(),
                    None,
                    crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                );
            }
        }
    }
}

