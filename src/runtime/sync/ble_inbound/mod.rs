//! 接收 BLE 广播与 GATT 剪贴板，并协调广播拉取和周期回退。

mod adv_state;
mod gatt_inbound;
mod pull;

use self::adv_state::{
    AdvertisedPull, AdvertisementIdentity, AdvertisementStates, PollWake,
    remember_unsequenced_text,
};
#[cfg(test)]
use self::adv_state::{PullOutcome, PullSlot};
use self::gatt_inbound::{
    handle_inbound_gatt_logical_payload, handle_inbound_gatt_miconnect_frame,
};
use self::pull::{
    FORCED_INFO_SYNC, periodic_pull_interval, spawn_advertised_clipboard_pull,
    spawn_ble_clipboard_pull,
};
#[cfg(test)]
use self::pull::{PeerWlanState, device_info_sync_interval, peer_wlan_state_from_entry};
use super::ble_poll_scheduler::LatestPullScheduler;
#[cfg(test)]
use super::ble_poll_scheduler::{latest_pull_due, should_queue_latest};
use super::peer_did_for_short_id;
use crate::bluetooth::gatt_client::clipboard_priority::UrgentClipboardGuard;
use crate::runtime::sync_lock::MutexExt;
use crate::runtime::{Runtime, XiaomiInboundClipboardEvent};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl Runtime {
    /// 诊断页的适配器 / 无线电状态会随用户开关蓝牙、插拔适配器变化，
    /// 而 `start_ble_discovery` 只在启动时写一次，页面会永久停在旧值。
    /// 这里复用进程级共享异步运行时按固定间隔重读，只在结果变化时写槽位。
    pub(crate) fn spawn_adapter_info_refresher(self: &Arc<Self>) {
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
        let runtime = Arc::clone(self);
        crate::runtime::async_rt::spawn(async move {
            loop {
                if runtime.is_closed() {
                    return;
                }
                let probed = crate::bluetooth::bluez_adapter::probe_adapter_info()
                    .await
                    .ok();
                {
                    let mut slot = runtime.transport.ble_adapter_info.lock_or_recover();
                    if slot.as_ref() != probed.as_ref() {
                        match probed.as_ref() {
                            Some(info) => tracing::info!(
                                adapter = %info.name,
                                address = %info.address,
                                powered = info.powered,
                                "Bluetooth adapter status updated"
                            ),
                            None => {
                                tracing::info!("Bluetooth adapter no longer available")
                            }
                        }
                        *slot = probed;
                    }
                }
                tokio::time::sleep(INTERVAL).await;
            }
        });
    }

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
                            tracing::warn!(?err, "BLE controller not available, skipping BLE runtime");
                            *runtime.transport.ble_status.lock().unwrap() =
                                crate::bluetooth::capabilities::BleStatus::Unsupported {
                                    reason: format!("{err}"),
                                };
                            return;
                        }
                    };
                    if let Err(err) = controller.ensure_powered().await {
                        tracing::warn!(?err, "Failed to power on the BlueZ adapter");
                    }
                    let advertising_supported = controller.supports_le_advertising().await;
                    let adapter = match controller.adapter().await {
                        Ok(a) => Arc::new(a),
                        Err(err) => {
                            tracing::debug!(?err, "BlueZ adapter not available");
                            *runtime.transport.ble_status.lock().unwrap() =
                                crate::bluetooth::capabilities::BleStatus::Unsupported {
                                    reason: format!("no Bluetooth adapter: {err}"),
                                };
                            return;
                        }
                    };
                    runtime.set_ble_adapter(Some(Arc::clone(&adapter)));

                    // 1. Start GATT Server to receive inbound writes from Xiaomi phones
                    let (gatt_inbound_tx, mut gatt_inbound_rx) = tokio::sync::mpsc::channel(32);
                    let serve_started =
                        match crate::bluetooth::gatt_server::GattServer::start(&adapter, gatt_inbound_tx).await {
                            Ok(gatt_srv) => {
                                let mut slot = runtime.transport.ble_gatt_server.lock_or_recover();
                                *slot = Some(gatt_srv);
                                tracing::info!("Xiaomi BLE GATT application registered");
                                true
                            }
                            Err(err) => {
                                tracing::warn!(?err, "Failed to start BLE GATT server");
                                false
                            }
                        };

                    // 2. Start BLE Advertiser so nearby Xiaomi phones discover this PC
                    let short_id = runtime.local_ble_short_id();
                    let uid_hash = *runtime.account.same_account_hash.lock_or_recover();
                    let local_device_name = runtime.device_name();

                    let mut builder = crate::bluetooth::ble_advertiser::XiaomiAdvPayloadBuilder::new(4, short_id)
                        .with_device_name(&local_device_name);
                    if let Some(u) = uid_hash {
                        builder = builder.with_uid_hash(u);
                        let fcc0_sd = crate::bluetooth::ble_advertiser::build_fcc0_service_data(
                            short_id,
                            u,
                            &local_device_name,
                            &[],
                        );
                        builder = builder.with_fcc0_service_data(fcc0_sd);
                    } else {
                        tracing::debug!(
                            "Skipping 0xFCC0 account hash in initial BLE advertisement until account bootstrap populates same_account_hash"
                        );
                    }

                    let advertise_started =
                        match crate::bluetooth::ble_advertiser::BleAdvertiser::start(&adapter, &builder).await {
                            Ok(adv) => {
                                let mut slot = runtime.transport.ble_advertiser.lock().unwrap();
                                *slot = Some(adv);
                                tracing::info!("Xiaomi BLE advertisement registered");
                                true
                            }
                            Err(err) => {
                                tracing::warn!(?err, "Failed to start BLE advertiser");
                                false
                            }
                        };
                    let (adv_update_tx, mut adv_update_rx) = tokio::sync::mpsc::channel(8);
                    *runtime.transport.ble_adv_update_tx.lock().unwrap() = Some(adv_update_tx);

                    // 3. Start BLE Scanner to discover nearby Xiaomi phones
                    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
                    let scanner = match crate::bluetooth::ble_scanner::BleScanner::start(Arc::clone(&adapter), tx).await {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(?err, "Failed to start BLE scanner");
                            *runtime.transport.ble_status.lock().unwrap() =
                                crate::bluetooth::capabilities::BleStatus::Failed {
                                    error: format!("BLE scanner failed to start: {err}"),
                                };
                            return;
                        }
                    };

                    {
                        let mut slot = runtime.transport.ble_scanner.lock().unwrap();
                        *slot = Some(scanner);
                    }

                    // 记录本次运行实际启动成功的角色集合；适配器名来自平台控制器，
                    // 诊断页直接展示，避免「有 BLE 但不知道用的哪个网卡」。
                    let adapter_info = controller.adapter_info().await.ok();
                    let adapter_name = adapter_info
                        .as_ref()
                        .map(|info| info.name.clone())
                        .filter(|name| !name.is_empty());
                    *runtime.transport.ble_adapter_info.lock().unwrap() = adapter_info;
                    let capabilities = crate::bluetooth::capabilities::BleCapabilities {
                        observe: true,
                        connect: true,
                        serve: serve_started,
                        advertise_manufacturer: advertising_supported && advertise_started,
                        advertise_connectable: serve_started,
                        extended_advertising:
                            crate::bluetooth::capabilities::extended_advertising_supported().await,
                        mtu_hint: None,
                    };
                    *runtime.transport.ble_status.lock().unwrap() =
                        crate::bluetooth::capabilities::BleStatus::Running {
                            capabilities,
                            adapter: adapter_name,
                        };
                    tracing::info!(?capabilities, "BLE runtime started");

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
                    // 无可靠序号的轮询只在内容变化时投递，不能用它屏蔽有序号的广播事件。
                    let mut initial_polled_text = HashMap::<String, String>::new();
                    if let Ok(records) = runtime.daemon_history_records() {
                        for record in records {
                            if let Some(device_id) = record.source_device_id.as_deref() {
                                let key = device_id.trim().to_ascii_uppercase();
                                if !key.is_empty() {
                                    initial_polled_text.entry(key).or_insert(record.content);
                                }
                            }
                        }
                    }
                    let last_polled_text = Arc::new(std::sync::Mutex::new(initial_polled_text));
                    let advertisement_states = Arc::new(std::sync::Mutex::new(AdvertisementStates::default()));
                    let active_gatt_pulls = Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
                    let mut latest_pulls = LatestPullScheduler::default();
                    let mut pending_urgent = HashMap::<String, UrgentClipboardGuard>::new();
                    let (poll_retry_tx, mut poll_retry_rx) = tokio::sync::mpsc::unbounded_channel::<PollWake>();
                    let mut latest_fcc0_addr: HashMap<String, (crate::bluetooth::bluez_adapter::Address, std::time::Instant)> = HashMap::new();
                    let successful_ble_peers: Arc<tokio::sync::Mutex<HashMap<String, (crate::bluetooth::bluez_adapter::Address, String)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let unconnectable_addrs: Arc<tokio::sync::Mutex<HashMap<crate::bluetooth::bluez_adapter::Address, std::time::Instant>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let learned_d2d_keys: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let last_device_info_sync: Arc<tokio::sync::Mutex<HashMap<String, std::time::Instant>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let mut pull_tick = tokio::time::interval(std::time::Duration::from_secs(2));
                    pull_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // UI「刷新状态」信号通道；循环退出时 Drop 会清空槽位。
                    let (ble_refresh_tx, mut ble_refresh_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
                    *runtime.transport.ble_refresh_tx.lock().unwrap() = Some(ble_refresh_tx);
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
                                    // 广播地址是设备当前所在的直接证据（RPA 会轮换）：已知条目
                                    // 的地址过期时就地更新，否则周期兜底会反复拉取死地址
                                    // （"Xiaomi GATT service not found"）无法自愈——实测两台
                                    // 手机同时轮换后旧地址被打 4 分钟，直到重启才恢复。
                                    if let Some(entry) = successful_ble_peers
                                        .lock()
                                        .await
                                        .get_mut(&device.device_id)
                                    {
                                        entry.0 = adv.address;
                                    }
                                    tracing::debug!(
                                        device_id = %device.device_id,
                                        address = %adv.address,
                                        is_fcc0 = adv.is_fcc0,
                                        "BLE 广播观测到的设备地址"
                                    );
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
                                            if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled() {
                                                continue;
                                            }
                                            let Ok(mut states) = advertisement_states.lock() else {
                                                continue;
                                            };
                                            if states.observe(
                                                &device.device_id,
                                                AdvertisementIdentity::Inline(sequence_id, text.clone()),
                                                None,
                                                std::time::Instant::now(),
                                            ) {
                                                pending_urgent.remove(&device.device_id.to_ascii_uppercase());
                                                if let Ok(mut last) = last_polled_text.lock() {
                                                    remember_unsequenced_text(&mut last, &device.device_id, &text);
                                                }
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
                                            item_id,
                                            mime_code,
                                        }) => {
                                            // WLAN 按设备和时间记录的成功不能证明这个序号已送达。
                                            let changed = if let Ok(mut states) = advertisement_states.lock() {
                                                states.observe(
                                                    &device.device_id,
                                                    AdvertisementIdentity::Long(sequence_id, item_id, mime_code),
                                                    Some(AdvertisedPull {
                                                        target_addr: adv.address,
                                                        device_id: device.device_id.clone(),
                                                        device_name: device.device_name.clone(),
                                                        source_name,
                                                        sequence_id,
                                                        item_id,
                                                        mime_code,
                                                    }),
                                                    std::time::Instant::now(),
                                                )
                                            } else {
                                                false
                                            };
                                            if changed {
                                                pending_urgent.insert(device.device_id.to_ascii_uppercase(), UrgentClipboardGuard::enter());
                                            }
                                            spawn_advertised_clipboard_pull(
                                                Arc::clone(&runtime),
                                                Arc::clone(&adapter),
                                                &device.device_id,
                                                Arc::clone(&cached_keys),
                                                Arc::clone(&last_polled_text),
                                                Arc::clone(&advertisement_states),
                                                Arc::clone(&active_gatt_pulls),
                                                &mut pending_urgent,
                                                poll_retry_tx.clone(),
                                                load_d2d_keys,
                                            );
                                        }
                                        outcome @ (Some(crate::bluetooth::ble_clipboard_sync::InboundBleClipboard::UnrelatedTopics) | None) => {
                                            let unrelated = outcome.is_some();
                                            let signature = if unrelated {
                                                tracing::debug!(device_id = %device.device_id, "Authenticated non-clipboard BLE topic; retaining only periodic polling");
                                                Vec::new()
                                            } else {
                                                tracing::debug!(
                                                    is_fcc0 = adv.is_fcc0,
                                                    has_a2 = adv.fcc0_a2_payload.is_some(),
                                                    "BLE advertisement carried no decryptable clipboard event"
                                                );
                                                adv.fcc0_a2_payload.clone().unwrap_or_default()
                                            };
                                            let now = std::time::Instant::now();
                                            // 已知设备可使用 FCC0 或旧的 FDAA 广播地址。
                                            let known_connectable = adv.is_fcc0
                                                || peer_did_for_short_id(
                                                    &runtime.config.data_dir,
                                                    &device.device_id,
                                                )
                                                .is_some();
                                            if !known_connectable {
                                                continue;
                                            }
                                            if !unrelated {
                                                if let Ok(mut states) = advertisement_states.lock() {
                                                    states.observe_opaque(&device.device_id, &signature);
                                                }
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
                                            latest_pulls.observe(
                                                &device.device_id,
                                                pull_addr,
                                                &device.device_name,
                                                signature,
                                                now,
                                                periodic_pull_interval(&runtime, &device.device_id),
                                            );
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
                                if handle_inbound_gatt_logical_payload(&runtime, inner_tp).await {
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
                                    if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled() {
                                        continue;
                                    }
                                    let Ok(mut last) = last_polled_text.lock() else {
                                        continue;
                                    };
                                    if remember_unsequenced_text(&mut last, "BLE_GATT", &text) {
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
                            Some(wake) = poll_retry_rx.recv() => {
                                let retry = match wake {
                                    PollWake::Latest(interrupted) => latest_pulls.interrupted(interrupted),
                                    PollWake::Advertisement => true,
                                };
                                if retry {
                                    pull_tick.reset_immediately();
                                }
                            }
                            Some(()) = ble_refresh_rx.recv() => {
                                // 强制刷新：所有已知 BLE 设备的下一次拉取忽略设备信息门控间隔，
                                // 并立即触发一轮调度（广播地址/签名沿用上一次观测值）。
                                let now = std::time::Instant::now();
                                let device_ids: Vec<String> = {
                                    let mut ids: Vec<String> = successful_ble_peers
                                        .lock()
                                        .await
                                        .keys()
                                        .cloned()
                                        .collect();
                                    if let Ok(states) = advertisement_states.lock() {
                                        for key in states.entries.keys() {
                                            if !ids.iter().any(|id| id.eq_ignore_ascii_case(key)) {
                                                ids.push(key.clone());
                                            }
                                        }
                                    }
                                    ids
                                };
                                if device_ids.is_empty() {
                                    tracing::debug!("Device refresh requested but no known BLE peers; nothing to force");
                                } else {
                                    tracing::info!(count = device_ids.len(), "Device refresh requested; forcing BLE device info sync");
                                }
                                for device_id in &device_ids {
                                    let key = device_id.to_ascii_uppercase();
                                    // std 锁不能跨 await 持有；两步分别加锁。
                                    if let Ok(mut forced) = FORCED_INFO_SYNC.lock() {
                                        forced.insert(key.clone());
                                    }
                                    // 已在途的拉取不受影响；清空同步时间仅影响下一次门控判定。
                                    last_device_info_sync.lock().await.remove(&key);
                                    // 忘记上次拉取时间并重排待办，强制拉取立即到期，
                                    // 而不是等 30/45 秒周期兜底。
                                    latest_pulls.forget_started(device_id);
                                    if let Some((address, name)) = successful_ble_peers
                                        .lock()
                                        .await
                                        .get(device_id)
                                        .map(|(addr, name)| (*addr, name.clone()))
                                    {
                                        latest_pulls.queue_periodic(
                                            device_id.clone(),
                                            address,
                                            name,
                                            now,
                                            Duration::from_millis(120),
                                        );
                                    }
                                }
                                pull_tick.reset_immediately();
                            }
                            _ = pull_tick.tick() => {
                                if !runtime.transport.ble_running.load(Ordering::Acquire) {
                                    break;
                                }
                                // 广播可能停止，已知设备仍需周期拉取；在途的新广播也在此补拉。
                                let now = std::time::Instant::now();
                                let peers = successful_ble_peers.lock().await.clone();
                                {
                                    let mut k = cached_keys.lock().await;
                                    if k.is_empty() {
                                        *k = load_keys(&runtime.config.data_dir);
                                    }
                                }
                                let advertised_ids: Vec<_> = advertisement_states.lock()
                                    .map(|states| {
                                        pending_urgent.retain(|device_id, _| {
                                            states.entries.get(device_id).is_some_and(|state| {
                                                state.pull.is_some()
                                                    && now.saturating_duration_since(state.last_seen) < std::time::Duration::from_secs(600)
                                            })
                                        });
                                        states.entries.keys().cloned().collect()
                                    })
                                    .unwrap_or_default();
                                for device_id in advertised_ids {
                                    spawn_advertised_clipboard_pull(
                                        Arc::clone(&runtime),
                                        Arc::clone(&adapter),
                                        &device_id,
                                        Arc::clone(&cached_keys),
                                        Arc::clone(&last_polled_text),
                                        Arc::clone(&advertisement_states),
                                        Arc::clone(&active_gatt_pulls),
                                        &mut pending_urgent,
                                        poll_retry_tx.clone(),
                                        load_d2d_keys,
                                    );
                                }
                                for (device_id, (address, name)) in peers {
                                    let periodic = periodic_pull_interval(&runtime, &device_id);
                                    latest_pulls.queue_periodic(
                                        device_id,
                                        address,
                                        name,
                                        now,
                                        periodic,
                                    );
                                }
                                for device_id in
                                    latest_pulls.due(now, |id| periodic_pull_interval(&runtime, id))
                                {
                                    let Some(pull) = latest_pulls.pending(&device_id) else {
                                        continue;
                                    };
                                    if spawn_ble_clipboard_pull(
                                        Arc::clone(&runtime),
                                        Arc::clone(&adapter),
                                        &device_id,
                                        pull,
                                        now,
                                        Arc::clone(&cached_keys),
                                        Arc::clone(&last_polled_text),
                                        Arc::clone(&successful_ble_peers),
                                        Arc::clone(&unconnectable_addrs),
                                        Arc::clone(&active_gatt_pulls),
                                        Arc::clone(&advertisement_states),
                                        Arc::clone(&learned_d2d_keys),
                                        Arc::clone(&last_device_info_sync),
                                        FORCED_INFO_SYNC
                                            .lock()
                                            .map(|set| set.contains(&device_id.to_ascii_uppercase()))
                                            .unwrap_or(false),
                                        poll_retry_tx.clone(),
                                    ) {
                                        latest_pulls.started(&device_id, now);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn observe_long(states: &mut AdvertisementStates, sequence_id: u8, now: Instant) {
        states.observe(
            "phone",
            AdvertisementIdentity::Long(sequence_id, 0, 0xbd),
            Some(AdvertisedPull {
                target_addr: crate::bluetooth::bluez_adapter::Address::default(),
                device_id: "phone".to_owned(),
                device_name: "手机".to_owned(),
                source_name: "手机".to_owned(),
                sequence_id,
                item_id: 0,
                mime_code: 0xbd,
            }),
            now,
        );
    }

    #[test]
    fn inline_identity_distinguishes_new_sequence_and_new_content() {
        let now = Instant::now();
        let mut states = AdvertisementStates::default();
        let inline = |seq, text: &str| AdvertisementIdentity::Inline(seq, text.to_owned());
        assert!(states.observe("phone", inline(1, "A"), None, now));
        assert!(!states.observe("PHONE", inline(1, "A"), None, now));
        assert!(states.observe("phone", inline(1, "B"), None, now));
        assert!(states.observe("phone", inline(1, "A"), None, now));
        assert!(states.observe("phone", inline(2, "A"), None, now));
        assert!(!states.observe("phone", inline(2, "A"), None, now));
        let mut after_local_change = AdvertisementStates::default();
        assert!(after_local_change.observe("phone", inline(1, "A"), None, now));
        assert!(after_local_change.observe("phone", inline(2, "A"), None, now));
    }

    #[test]
    fn empty_results_are_throttled_but_not_permanently_blocked() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 3, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        assert_eq!(states.finish_pull("phone", generation, start, PullOutcome::Empty), Some(false));
        assert!(states.begin_pull("phone", start + Duration::from_secs(29)).is_none());
        let second = start + Duration::from_secs(30);
        assert!(states.begin_pull("phone", second).is_some());
        assert_eq!(states.finish_pull("phone", generation, second, PullOutcome::Empty), Some(false));
        assert!(states.begin_pull("phone", start + Duration::from_secs(149)).is_none());
        let retry = start + Duration::from_secs(150);
        assert!(states.begin_pull("phone", retry).is_some());
        assert_eq!(states.finish_pull("phone", generation, retry, PullOutcome::Text("恢复")), Some(true));
    }

    #[test]
    fn wrapped_sequence_does_not_inherit_two_empty_results() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 127, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        states.finish_pull("phone", generation, start, PullOutcome::Empty);
        let second = start + Duration::from_secs(30);
        assert!(states.begin_pull("phone", second).is_some());
        states.finish_pull("phone", generation, second, PullOutcome::Empty);
        assert!(states.begin_pull("phone", second).is_none());
        observe_long(&mut states, 0, second);
        observe_long(&mut states, 127, second);
        assert!(states.begin_pull("phone", second).is_some());
    }

    #[test]
    fn errors_back_off_and_do_not_count_as_empty_responses() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 3, start);
        let mut now = start;
        for delay in [15, 30, 60, 120, 120] {
            let (_, generation) = states.begin_pull("phone", now).unwrap();
            assert_eq!(states.finish_pull("phone", generation, now, PullOutcome::Error), Some(false));
            assert!(states.begin_pull("phone", now + Duration::from_secs(delay - 1)).is_none());
            now += Duration::from_secs(delay);
        }
        let (_, generation) = states.begin_pull("phone", now).unwrap();
        assert_eq!(states.finish_pull("phone", generation, now, PullOutcome::Empty), Some(false));
        assert!(states.begin_pull("phone", now + Duration::from_secs(29)).is_none());
        assert!(states.begin_pull("phone", now + Duration::from_secs(30)).is_some());
    }

    #[test]
    fn reused_long_sequence_compares_content_without_replaying_old_value() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 7, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        assert_eq!(states.finish_pull("phone", generation, start, PullOutcome::Text("A")), Some(true));
        assert!(states.begin_pull("phone", start + Duration::from_secs(119)).is_none());
        let t1 = start + Duration::from_secs(120);
        assert!(states.begin_pull("phone", t1).is_some());
        assert_eq!(states.finish_pull("phone", generation, t1, PullOutcome::Text("A")), Some(false));
        let t2 = start + Duration::from_secs(240);
        assert!(states.begin_pull("phone", t2).is_some());
        assert_eq!(states.finish_pull("phone", generation, t2, PullOutcome::Text("B")), Some(true));
        observe_long(&mut states, 8, t2);
        let (_, next) = states.begin_pull("phone", t2).unwrap();
        assert_eq!(states.finish_pull("phone", next, t2, PullOutcome::Text("A")), Some(true));
    }

    #[test]
    fn interrupted_advertisement_retry_is_due_without_changing_newer_generation() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 7, start);
        let (_, old) = states.begin_pull("phone", start).unwrap();
        states.finish_pull("phone", old, start, PullOutcome::Text("已接收"));
        let retry = start + Duration::from_secs(120);
        assert!(states.begin_pull("phone", retry).is_some());
        states.interrupt_pull("phone", old);
        assert!(states.begin_pull("phone", retry).is_some());

        observe_long(&mut states, 8, retry);
        let (_, current) = states.begin_pull("phone", retry).unwrap();
        states.finish_pull("phone", current, retry, PullOutcome::Empty);
        states.interrupt_pull("phone", old);
        assert!(states.begin_pull("phone", retry + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn wrapped_sequence_and_in_flight_failure_do_not_poison_new_event() {
        let now = Instant::now();
        let active = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let slot = PullSlot::acquire(&active, "phone").unwrap();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 127, now);
        let (_, old) = states.begin_pull("phone", now).unwrap();
        observe_long(&mut states, 0, now);
        observe_long(&mut states, 127, now);
        assert!(PullSlot::acquire(&active, "PHONE").is_none());
        assert_eq!(states.finish_pull("phone", old, now, PullOutcome::Empty), None);
        assert_eq!(states.finish_pull("phone", old, now, PullOutcome::Text("旧值")), None);
        drop(slot);
        let _new_slot = PullSlot::acquire(&active, "PHONE").unwrap();
        let (_, new) = states.begin_pull("phone", now).unwrap();
        assert_ne!(old, new);
        assert_eq!(states.finish_pull("phone", new, now, PullOutcome::Text("新值")), Some(true));
    }

    #[test]
    fn unseen_advertisement_expires_and_can_be_observed_again() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 1, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        assert_eq!(states.finish_pull("phone", generation, start, PullOutcome::Text("A")), Some(true));
        let old = states.generation("phone");
        let expired = start + Duration::from_secs(600);
        assert!(states.begin_pull("phone", expired).is_none());
        observe_long(&mut states, 1, expired);
        assert_ne!(states.generation("phone"), old);
        let (_, new) = states.begin_pull("phone", expired).unwrap();
        assert_eq!(states.finish_pull("phone", new, expired, PullOutcome::Text("A")), Some(false));
        assert_eq!(states.finish_pull("phone", generation, expired, PullOutcome::Empty), None);
    }

    #[test]
    fn changed_signature_is_queued_before_throttle_and_invalidates_old_poll() {
        let start = Instant::now();
        let previous = (vec![1], start);
        let changed = [2];
        assert!(should_queue_latest(Some(&previous), &changed, start, Duration::from_secs(45)));
        assert!(!latest_pull_due(
            Some(&previous),
            &changed,
            start + Duration::from_millis(119),
            Duration::from_secs(45)
        ));
        assert!(latest_pull_due(
            Some(&previous),
            &changed,
            start + Duration::from_millis(120),
            Duration::from_secs(45)
        ));
        assert!(!should_queue_latest(
            Some(&previous),
            &[],
            start + Duration::from_secs(44),
            Duration::from_secs(45)
        ));
        assert!(latest_pull_due(
            Some(&previous),
            &[1],
            start + Duration::from_secs(45),
            Duration::from_secs(45)
        ));
        let mut states = AdvertisementStates::default();
        states.observe_opaque("phone", &[1]);
        let generation = states.generation("phone");
        assert!(states.is_current("PHONE", generation, Some(&[1])));
        states.observe_opaque("phone", &[]);
        assert!(states.is_current("phone", generation, Some(&[1])));
        states.observe_opaque("phone", &changed);
        assert!(!states.is_current("phone", generation, Some(&[1])));
        observe_long(&mut states, 1, start);
        assert!(!states.is_current("phone", generation, Some(&changed)));
    }

    #[test]
    fn unsequenced_poll_does_not_replay_unchanged_text() {
        let mut last = HashMap::new();
        assert!(remember_unsequenced_text(&mut last, "phone", "A"));
        assert!(!remember_unsequenced_text(&mut last, "PHONE", "A"));
        assert!(remember_unsequenced_text(&mut last, "other", "A"));
        assert!(remember_unsequenced_text(&mut last, "phone", "B"));
        assert!(remember_unsequenced_text(&mut last, "phone", "A"));
    }

    #[test]
    fn device_info_sync_interval_follows_link_state() {
        use std::time::Duration;
        // 已有 WLAN 会话：链路健康，60 s 兜底。
        assert_eq!(
            device_info_sync_interval(true, PeerWlanState::Unknown),
            Duration::from_secs(60)
        );
        // 端点显示在网但无会话：快速重确认。
        assert_eq!(
            device_info_sync_interval(false, PeerWlanState::OnWlan),
            Duration::from_secs(15)
        );
        // 手机自己报告不在 Wi-Fi：仍按降级周期确认，避免错过快速重连 Wi-Fi。
        assert_eq!(
            device_info_sync_interval(false, PeerWlanState::OffWlan),
            Duration::from_secs(30)
        );
        // 无有效认知：尽快问一次。
        assert_eq!(
            device_info_sync_interval(false, PeerWlanState::Unknown),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn peer_wlan_state_falls_back_to_unknown_when_record_expires() {
        let on_wlan = serde_json::json!({
            "device_id": "A1B2C3D4",
            "ip": "192.0.2.10",
            "kcp_port": 37180,
            "updated_at_ms": 999_999_000_i64,
        });
        let off_wlan = serde_json::json!({
            "device_id": "A1B2C3D4",
            "ip": "",
            "kcp_port": 0,
            "updated_at_ms": 999_999_000_i64,
        });
        let now = 1_000_000_000_i64; // 记录写入后 1 秒
        assert_eq!(
            peer_wlan_state_from_entry(on_wlan.as_object(), now),
            PeerWlanState::OnWlan
        );
        assert_eq!(
            peer_wlan_state_from_entry(off_wlan.as_object(), now),
            PeerWlanState::OffWlan
        );
        // 记录新鲜度超过 PEER_WLAN_MEMORY（5 分钟）后视为过期。
        assert_eq!(
            peer_wlan_state_from_entry(on_wlan.as_object(), now + 301_000),
            PeerWlanState::Unknown
        );
        // 无记录 / 缺字段。
        assert_eq!(peer_wlan_state_from_entry(None, now), PeerWlanState::Unknown);
        assert_eq!(
            peer_wlan_state_from_entry(
                serde_json::json!({"device_id": "A1B2C3D4"}).as_object(),
                now
            ),
            PeerWlanState::Unknown
        );
    }
}
