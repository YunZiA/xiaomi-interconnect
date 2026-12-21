//! BLE 剪贴板广播拉取、周期兜底拉取与设备信息同步门控。

use super::adv_state::{
    AdvertisementStates, PollWake, PullOutcome, PullSlot, remember_unsequenced_text,
};
use crate::bluetooth::gatt_client::clipboard_priority::{BackgroundTicket, UrgentClipboardGuard};
use crate::runtime::sync::ble_poll_scheduler::{InterruptedLatestPull, LatestPull};
use crate::runtime::sync::{is_same_lan_subnet, load_peer_d2d_key, peer_did_for_short_id};
use crate::runtime::{Runtime, XiaomiInboundClipboardEvent};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 收到 UI「强制刷新」信号的设备短 ID（大写）。命中时下一次拉取忽略设备信息
/// 门控间隔；该设备的 00150323 交换成功落地后移除，失败则保留到下次成功。
pub(super) static FORCED_INFO_SYNC: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

/// 只启动当前广播事件的拉取；设备忙时不消费事件，由周期调度补拉。
pub(super) fn spawn_advertised_clipboard_pull(
    runtime: Arc<Runtime>,
    adapter: Arc<crate::bluetooth::bluez_adapter::Adapter>,
    device_id: &str,
    cached_keys: Arc<tokio::sync::Mutex<Vec<([u8; 32], String)>>>,
    last_polled_text: Arc<std::sync::Mutex<HashMap<String, String>>>,
    states: Arc<std::sync::Mutex<AdvertisementStates>>,
    active: Arc<std::sync::Mutex<HashSet<String>>>,
    pending_urgent: &mut HashMap<String, UrgentClipboardGuard>,
    poll_retry_tx: tokio::sync::mpsc::UnboundedSender<PollWake>,
    load_d2d_keys: fn(&std::path::Path) -> HashMap<String, ([u8; 32], u32)>,
) {
    if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
        || crate::bluetooth::gatt_client::is_high_priority_gatt_pending()
        || runtime.plugin_host.ringfind.impl_handle().is_ringing()
        || runtime.plugin_host.cast.is_device_active(device_id)
    {
        return;
    }
    let device_key = device_id.to_ascii_uppercase();
    let mut background = if pending_urgent.contains_key(&device_key) {
        None
    } else {
        let ticket = BackgroundTicket::new();
        if ticket.urgent_active() {
            return;
        }
        Some(ticket)
    };
    let Some(slot) = PullSlot::acquire(&active, device_id) else {
        return;
    };
    let Some((pull, generation)) = states.lock().ok()
        .and_then(|mut states| states.begin_pull(device_id, std::time::Instant::now()))
    else {
        return;
    };
    let urgent = pending_urgent.remove(&device_key);
    tokio::spawn(async move {
        let _urgent = urgent;
        tracing::info!(
            target_addr = %pull.target_addr,
            source_name = %pull.source_name,
            sequence_id = pull.sequence_id,
            "Triggering GATT long text channel pull for Xiaomi clipboard (>40 bytes)"
        );
        let d2d_map = load_d2d_keys(&runtime.config.data_dir);
        let peer_did = peer_did_for_short_id(&runtime.config.data_dir, &pull.device_id);
        let (d2d_keys, peer_key_index) = match peer_did
            .as_deref()
            .and_then(|did| d2d_map.get(did))
            .or_else(|| d2d_map.get(&pull.source_name))
        {
            Some((key, index)) => (
                Some(crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*key)),
                Some(*index),
            ),
            None => (None, None),
        };
        let identity = crate::continuity::identity::bootstrap::load_enrolled_identity(&runtime.config.data_dir).ok();
        let local_cred = identity.as_ref().and_then(|id| {
            use prost::Message as _;
            let cred = crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()?;
            let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                same_account_credential: cred,
                ..Default::default()
            }.encode_to_vec();
            Some((id.uid.clone(), group_cred))
        });
        let keys = cached_keys.lock().await.clone();
        let result = crate::bluetooth::gatt_client::GattClient::fetch_long_text(
            adapter,
            pull.target_addr,
            pull.sequence_id,
            Some((pull.item_id, pull.mime_code)),
            d2d_keys,
            peer_key_index,
            local_cred,
            identity,
            &keys,
            background.as_mut(),
        ).await;
        if result.as_ref().is_err_and(crate::bluetooth::gatt_client::is_clipboard_poll_preempted) {
            if let Ok(mut states) = states.lock() {
                states.interrupt_pull(&pull.device_id, generation);
            }
            tracing::debug!(target_addr = %pull.target_addr, "BLE advertised clipboard retry yielded to a newer event");
            drop(slot);
            let _ = poll_retry_tx.send(PollWake::Advertisement);
            return;
        }
        let Ok(mut states) = states.lock() else {
            return;
        };
        let enabled = crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled();
        let outcome = match &result {
            Ok(text) if !text.is_empty() && enabled => PullOutcome::Text(text),
            Ok(text) if text.is_empty() => PullOutcome::Empty,
            _ => PullOutcome::Error,
        };
        let Some(changed) = states.finish_pull(&pull.device_id, generation, std::time::Instant::now(), outcome) else {
            return;
        };
        match result {
            Ok(text) if !text.is_empty() && enabled && changed => {
                if let Ok(mut last) = last_polled_text.lock() {
                    remember_unsequenced_text(&mut last, &pull.device_id, &text);
                }
                tracing::info!(target_addr = %pull.target_addr, text_len = text.len(), "Successfully fetched and decrypted long text via GATT!");
                runtime.handle_xiaomi_clipboard_event(XiaomiInboundClipboardEvent {
                    kind: "text".to_string(),
                    text,
                    path: String::new(),
                    file_name: String::new(),
                    mime_type: "text/plain".to_string(),
                    sequence_id: pull.sequence_id,
                    source_device_id: pull.device_id,
                    source_device_name: pull.device_name,
                    source_device_type: "phone".to_string(),
                    created_at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64,
                });
            }
            Ok(text) if text.is_empty() => {
                if states.entries.get(&pull.device_id.to_ascii_uppercase()).is_some_and(|state| state.empty_attempts == 2) {
                    runtime.transport.ble_long_text_refusals.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(target_addr = %pull.target_addr, sequence_id = pull.sequence_id, "BLE GATT returned no text after two attempts for advertised clipboard sequence");
                }
            }
            Err(error) => tracing::debug!(target_addr = %pull.target_addr, ?error, "Failed or timed out pulling long text via GATT"),
            _ => {}
        }
    });
}

/// 手机 WLAN 端点的最新认知，来自 `xiaomi/ble-wlan-endpoints.json` 的单条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerWlanState {
    /// 无记录，或记录已超过 [`PEER_WLAN_MEMORY`]（视为过期，不可信）。
    Unknown,
    /// 最近一次信息交换报告手机在 Wi-Fi（ip/port 有效且同网段）。
    OnWlan,
    /// 最近一次信息交换报告手机不在 Wi-Fi（端点被清空）。
    OffWlan,
}

/// 端点记录在这段时间内仍视为"手机自己刚汇报过的状态"；超过后回退为 [`PeerWlanState::Unknown`]。
/// 取值需大于降级拉取周期（30 s），否则每次拉取都会把记录判为过期。
const PEER_WLAN_MEMORY: Duration = Duration::from_secs(300);

/// 从端点文件的单条记录推导手机 WLAN 状态。`entry` 为 `None` 表示无记录。
pub(super) fn peer_wlan_state_from_entry(entry: Option<&serde_json::Map<String, serde_json::Value>>, now_ms: i64) -> PeerWlanState {
    let Some(entry) = entry else {
        return PeerWlanState::Unknown;
    };
    let updated_at = entry.get("updated_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    if updated_at <= 0 || now_ms.saturating_sub(updated_at) > PEER_WLAN_MEMORY.as_millis() as i64 {
        return PeerWlanState::Unknown;
    }
    let has_endpoint = !entry
        .get("ip")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .is_empty()
        && entry.get("kcp_port").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
    if has_endpoint {
        PeerWlanState::OnWlan
    } else {
        PeerWlanState::OffWlan
    }
}

/// 距上次成功的信息交换多久之后，本次拉取应再次索要 `00150323` 设备信息。
///
/// 目标：手机刚连上 Wi-Fi 时尽快重学到新端点，而不是套用统一的 60 s 闸门。
/// - 已有 WLAN 会话：链路已通，60 s 兜底刷新即可；
/// - 端点显示手机在网但无会话：15 s 后即重确认（覆盖"端点对但 KCP 没连上"）；
/// - 端点显示手机不在网：30 s，与降级拉取周期一致（手机可能随时重开 Wi-Fi，
///   成本是每次 GATT 会话内多一次 00150323 往返，约 4 s）；
/// - 无有效认知（从未同步/记录过期）：10 s，尽快问一次。
pub(super) fn device_info_sync_interval(has_wlan_session: bool, peer_wlan: PeerWlanState) -> Duration {
    match (has_wlan_session, peer_wlan) {
        (true, _) => Duration::from_secs(60),
        (false, PeerWlanState::OnWlan) => Duration::from_secs(15),
        (false, PeerWlanState::OffWlan) => Duration::from_secs(30),
        (false, PeerWlanState::Unknown) => Duration::from_secs(10),
    }
}

/// 判定本次拉取是否需要附带 `00150323` 设备信息交换。
///
/// `last_sync_at` 为 `None` 表示从未成功同步过。端点文件读取失败按无记录处理，
/// 与 [`peer_wlan_state_from_entry`] 的 `Unknown` 分支一致。
pub(super) fn needs_device_info_sync(
    last_sync_at: Option<Instant>,
    runtime: &Runtime,
    device_id: &str,
    data_dir: &std::path::Path,
) -> bool {
    if crate::host::config::has_pending_device_type_cache_evict() {
        return true;
    }
    let id_upper = device_id.trim().to_ascii_uppercase();
    let has_wlan_session = runtime
        .transport
        .connected_xiaomi_devices
        .lock()
        .unwrap()
        .contains(&id_upper);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let peer_wlan = std::fs::read(data_dir.join("xiaomi").join("ble-wlan-endpoints.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok())
        .and_then(|map| map.get(&id_upper).and_then(|v| v.as_object()).map(|entry| peer_wlan_state_from_entry(Some(entry), now_ms)))
        .unwrap_or(PeerWlanState::Unknown);
    let interval = device_info_sync_interval(has_wlan_session, peer_wlan);
    last_sync_at.map_or(true, |last| last.elapsed() > interval)
}

/// 设备当前是否已建立 WLAN（KCP/MessageCenter）会话。
pub(super) fn has_wlan_session(runtime: &Runtime, device_id: &str) -> bool {
    runtime
        .transport
        .connected_xiaomi_devices
        .lock()
        .unwrap()
        .contains(&device_id.trim().to_ascii_uppercase())
}

/// 周期兜底拉取间隔：无 WLAN 会话的设备用更短周期，尽快发现手机入网。
pub(super) fn periodic_pull_interval(runtime: &Runtime, device_id: &str) -> Duration {
    if has_wlan_session(runtime, device_id) {
        crate::runtime::sync::ble_poll_scheduler::PERIODIC_PULL_INTERVAL_HEALTHY
    } else {
        crate::runtime::sync::ble_poll_scheduler::PERIODIC_PULL_INTERVAL_DEGRADED
    }
}

/// 广播解密失败或周期回退时拉取最新剪贴板。
///
/// `force_info_sync` 为 `true` 时忽略设备信息门控间隔，本次会话必然附带
/// `00150323` 交换（UI「刷新状态」按钮使用）；任务启动即消费该标记。
pub(super) fn spawn_ble_clipboard_pull(
    runtime: Arc<Runtime>,
    adapter: Arc<crate::bluetooth::bluez_adapter::Adapter>,
    device_id: &str,
    pull: &LatestPull,
    started_at: std::time::Instant,
    cached_keys: Arc<tokio::sync::Mutex<Vec<([u8; 32], String)>>>,
    last_text: Arc<std::sync::Mutex<HashMap<String, String>>>,
    successful: Arc<tokio::sync::Mutex<HashMap<String, (crate::bluetooth::bluez_adapter::Address, String)>>>,
    unconnectable: Arc<tokio::sync::Mutex<HashMap<crate::bluetooth::bluez_adapter::Address, std::time::Instant>>>,
    active: Arc<std::sync::Mutex<HashSet<String>>>,
    states: Arc<std::sync::Mutex<AdvertisementStates>>,
    learned_d2d: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>>,
    last_device_info_sync: Arc<tokio::sync::Mutex<HashMap<String, std::time::Instant>>>,
    force_info_sync: bool,
    poll_retry_tx: tokio::sync::mpsc::UnboundedSender<PollWake>,
) -> bool {
    if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
        || crate::bluetooth::gatt_client::is_high_priority_gatt_pending()
        || runtime.plugin_host.ringfind.impl_handle().is_ringing()
        || runtime.plugin_host.cast.is_device_active(device_id)
    {
        return false;
    }
    let mut ticket = BackgroundTicket::new();
    if ticket.urgent_active() {
        return false;
    }
    let Some(slot) = PullSlot::acquire(&active, device_id) else {
        return false;
    };
    let Some((generation, opaque_signature)) = states.lock().ok().map(|states| {
        (states.generation(device_id), states.opaque_signature(device_id).map(|sig| sig.to_vec()))
    }) else {
        return false;
    };
    let interrupted = InterruptedLatestPull {
        device_id: device_id.to_owned(),
        pull: pull.clone(),
        started_at,
    };
    // 强制同步标记的所有权哨兵：任务启动即从全局集合移除（一次性消费），
    // 信息交换成功落地后由 `Drop` 再次清理，失败也已消费、下次拉取不再强制。
    struct ForcedSyncGuard(String);
    impl Drop for ForcedSyncGuard {
        fn drop(&mut self) {
            if let Ok(mut set) = FORCED_INFO_SYNC.lock() {
                set.remove(&self.0);
            }
        }
    }
    if force_info_sync {
        if let Ok(mut set) = FORCED_INFO_SYNC.lock() {
            set.remove(&device_id.to_ascii_uppercase());
        }
    }
    let forced_guard = ForcedSyncGuard(device_id.to_ascii_uppercase());
    tokio::spawn(async move {
        let _forced_guard = forced_guard;
        let InterruptedLatestPull { device_id, pull, started_at } = interrupted;
        let LatestPull { address: target_addr, device_name, signature } = pull;
        let data_dir = runtime.config.data_dir.clone();
        let peer_did =
            peer_did_for_short_id(&data_dir, &device_id);
        let cached_d2d = learned_d2d.lock().await.get(&device_id).copied();
        let disk_d2d = peer_did
            .as_deref()
            .and_then(|did| load_peer_d2d_key(&data_dir, did));
        let d2d = crate::runtime::sync::select_freshest_d2d(cached_d2d, disk_d2d);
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
        let need_device_info_sync = force_info_sync || {
            let guard = last_device_info_sync.lock().await;
            needs_device_info_sync(
                guard.get(&device_id).copied(),
                &runtime,
                &device_id,
                &data_dir,
            )
        };
        let local_device_info = identity.as_ref().zip(raw_cred).map(|(id, cred)| {
            let mut info = runtime.build_local_trusted_device_info(id, cred);
            if !has_wlan_session(&runtime, &device_id)
                && crate::platform::wifi_p2p::p2p_advertise_medium_for(Some(false))
            {
                info.medium_types |= 32;
                info.online_codes.insert(32, info.state_version);
            }
            info
        });
        let keys = cached_keys.lock().await.clone();
        tracing::info!(%target_addr, need_device_info_sync, "Pulling current Xiaomi clipboard over BLE GATT");
        let mut learned_adv_key: Option<[u8; 32]> = None;
        let raw_result = crate::bluetooth::gatt_client::GattClient::fetch_long_text_with_key_and_device_info(
            Arc::clone(&adapter),
            target_addr,
            0,
            None,
            d2d.map(|(key, _)| crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key)),
            d2d.map(|(_, idx)| idx),
            local_cred,
            identity,
            &keys,
            local_device_info,
            need_device_info_sync,
            &mut learned_adv_key,
            Some(&mut ticket),
        )
        .await;
        if let Some(key) = learned_adv_key {
            // BLE adv-key 交换成功：立刻用于本会话的广播解密，并落盘供下次启动使用。
            let is_new = {
                let mut ck = cached_keys.lock().await;
                let known =
                    ck.iter().any(|(existing, _)| *existing == key);
                if !known {
                    ck.insert(0, (key, device_name.clone()));
                }
                !known
            };
            let saved = peer_did
                .as_deref()
                .map(|did| {
                    crate::runtime::sync::devices::persist_remote_adv_key(
                        &data_dir,
                        did,
                        &key,
                    )
                })
                .unwrap_or(false);
            if is_new {
                tracing::info!(
                    %device_id,
                    saved,
                    "Learned phone BLE adv_key over GATT (applied to in-memory cache)"
                );
            } else {
                tracing::debug!(
                    %device_id,
                    saved,
                    "BLE adv-key 未变化，沿用缓存中的密钥"
                );
            }
        }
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
                    if let Some(did) = peer_did.as_deref() {
                        crate::runtime::sync::save_peer_d2d_key(
                            &data_dir,
                            did,
                            new_d2d.0,
                            new_d2d.1,
                            None,
                        );
                    }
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
                    let caps = crate::runtime::service_bus::extract_human_capabilities(&peer_info.business_services);
                    let actual_id = if !peer_info.device_id_short.trim().is_empty() {
                        peer_info.device_id_short.trim().to_ascii_uppercase()
                    } else if !peer_info.device_id.trim().is_empty() {
                        peer_info.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                    } else {
                        device_id.to_ascii_uppercase()
                    };
                    // 本次强制同步已落地：清掉标记，避免后续拉取继续绕过门控。
                    if let Ok(mut set) = FORCED_INFO_SYNC.lock() {
                        set.remove(&actual_id);
                    }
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
            Err(err) if crate::bluetooth::gatt_client::is_clipboard_poll_preempted(&err) => {
                tracing::info!(%target_addr, "BLE clipboard background poll yielded to an advertised pull");
                drop(slot);
                let _ = poll_retry_tx.send(PollWake::Latest(InterruptedLatestPull {
                    device_id,
                    pull: LatestPull { address: target_addr, device_name, signature },
                    started_at,
                }));
                return;
            }
            Err(err) => {
                let still_connected = match adapter.device(target_addr) {
                    Ok(dev) => dev.is_connected().await.unwrap_or(false),
                    Err(_) => false,
                };
                if !still_connected {
                    runtime
                        .transport
                        .ble_authenticated_devices
                        .lock()
                        .unwrap()
                        .remove(&device_id.to_ascii_uppercase());
                    let still_advertised = runtime
                        .transport
                        .discovery
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|disc| {
                            disc.get_discovered()
                                .iter()
                                .any(|d| d.device_id.eq_ignore_ascii_case(&device_id))
                        });
                    if !still_advertised {
                        successful.lock().await.remove(&device_id);
                    }
                    unconnectable
                        .lock()
                        .await
                        .insert(target_addr, std::time::Instant::now());
                }
                Err(err)
            }
        };
        match result {
            Ok(text) if !text.is_empty() => {
                if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled() {
                    return;
                }
                let Ok(mut states) = states.lock() else {
                    return;
                };
                if !states.is_current(&device_id, generation, opaque_signature.as_deref()) {
                    return;
                }
                let Ok(mut last) = last_text.lock() else {
                    return;
                };
                let already_at_top = runtime
                    .daemon_history_records()
                    .ok()
                    .and_then(|mut records| records.drain(..).next())
                    .is_some_and(|latest| latest.content == text);
                if remember_unsequenced_text(&mut last, &device_id, &text) && !already_at_top {
                    if let Some(state) = states.entries.get_mut(&device_id.to_ascii_uppercase()) {
                        if state.pull.is_some() {
                            state.last_text = Some(text.clone());
                        }
                    }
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
    true
}
