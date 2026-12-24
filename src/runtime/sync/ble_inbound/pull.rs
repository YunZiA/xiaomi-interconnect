//! BLE 剪贴板广播拉取、周期兜底拉取与设备信息同步门控。

use super::admission::{clipboard_source_device_type, BleAdmission};
use super::adv_state::{
    remember_polled_clipboard, AdvertisementStates, PollWake, PolledClipboardRecord, PullOutcome,
    PullSlot,
};
use super::identity_refresh::DeviceInfoRefresh;
use crate::continuity::sdk::host_adapter::HostAdapter;
use crate::services::clipboard::ble_priority::{ClipboardPriority, UrgentClipboardGuard};
use crate::services::clipboard::ble_gatt::{ClipboardGattSession, ClipboardPullCredentials, ClipboardPullHooks, ClipboardPullRequest, ClipboardPullResult};
use crate::runtime::sync::ble_poll_scheduler::{InterruptedLatestPull, LatestPull};
use crate::runtime::sync::devices::peer_did_for_short_id_in_account;
use crate::runtime::sync::{is_same_lan_subnet, load_peer_d2d_key};
use crate::runtime::{Runtime, XiaomiInboundClipboardEvent};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 投屏子路由协商活跃窗口；此期间让出同一设备的 BLE/Wi-Fi 射频通道，避免抢占连接。

/// 允许连续偶发 GATT 传输失败的次数上限；达到阈值才撤销设备级 BLE 已认证状态。
const BLE_TRANSIENT_FAILURE_THRESHOLD: u8 = 3;

/// 将 BLE 观测设备 ID 与密码学认证身份收敛为规范 8 位大写短 ID；
/// 未认证的 6 位旧广播 ID 返回 `None`，禁止进入已认证集合或路由表。
fn resolve_authenticated_ble_device_id(
    observed_device_id: &str,
    verified_peer_short_id: Option<&str>,
) -> Option<String> {
    let is_canonical = |raw: &str| raw.len() == 8 && raw.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(verified) = verified_peer_short_id
        .map(str::trim)
        .filter(|id| is_canonical(id))
    {
        return Some(verified.to_ascii_uppercase());
    }
    let observed = observed_device_id.trim();
    if is_canonical(observed) {
        return Some(observed.to_ascii_uppercase());
    }
    None
}

/// 判定本次 BLE 剪贴板拉取失败后是否应移除设备的 BLE 已认证状态。
/// 仅当对端明确断开或连续真实失败达到阈值时移除；被交互任务抢占绝不计数也不降级。
fn should_drop_ble_authenticated(
    consecutive_failures: &mut HashMap<String, u8>,
    device_id_upper: &str,
    is_preempted: bool,
    is_peer_disconnected: bool,
    still_connected: bool,
) -> bool {
    if is_preempted || still_connected {
        return false;
    }
    if is_peer_disconnected {
        consecutive_failures.remove(device_id_upper);
        return true;
    }
    let count = consecutive_failures
        .entry(device_id_upper.to_string())
        .or_insert(0);
    *count = count.saturating_add(1);
    if *count >= BLE_TRANSIENT_FAILURE_THRESHOLD {
        consecutive_failures.remove(device_id_upper);
        true
    } else {
        false
    }
}

/// 只启动当前广播事件的拉取；设备忙时不消费事件，由周期调度补拉。
pub(super) fn spawn_advertised_clipboard_pull(
    runtime: Arc<Runtime>,
    adapter: Arc<interconnect_core::sdk::ble::BleSessionManager>,
    priority: &Arc<ClipboardPriority>,
    admission: &BleAdmission,
    device_id: &str,
    cached_keys: Arc<tokio::sync::Mutex<Vec<([u8; 32], String)>>>,
    last_polled_text: Arc<std::sync::Mutex<HashMap<String, PolledClipboardRecord>>>,
    states: Arc<std::sync::Mutex<AdvertisementStates>>,
    active: Arc<std::sync::Mutex<HashSet<String>>>,
    pending_urgent: &mut HashMap<String, UrgentClipboardGuard>,
    consecutive_failures: Arc<std::sync::Mutex<HashMap<String, u8>>>,
    poll_retry_tx: tokio::sync::mpsc::UnboundedSender<PollWake>,
    load_d2d_keys: fn(&std::path::Path) -> HashMap<String, ([u8; 32], u32)>,
) {
    if !runtime.clipboard_sync_enabled()
        || adapter.is_interactive_pending()
        || runtime.plugin_host.ringfind.impl_handle().is_ringing()
        || runtime.plugin_host.ringfind.impl_handle().has_remote_activity()
        || runtime.plugin_host.cast.is_device_active(device_id)
        || runtime
            .plugin_host
            .cast
            .is_operation_active(device_id)
    {
        return;
    }
    let device_key = device_id.to_ascii_uppercase();
    let Some(endpoint) = states.lock().ok().and_then(|states| {
        states
            .entries
            .get(&device_key)?
            .pull
            .as_ref()
            .map(|pull| pull.target_endpoint.clone())
    }) else {
        return;
    };
    if !admission.can_connect(&runtime, device_id, &endpoint) {
        pending_urgent.remove(&device_key);
        return;
    }
    let Some(stop) = runtime.engine.stop_token() else { return; };
    let mut background = if pending_urgent.contains_key(&device_key) {
        None
    } else {
        let ticket = priority.ticket();
        if ticket.urgent_active() {
            return;
        }
        Some(ticket)
    };
    let Some(slot) = PullSlot::acquire(&active, device_id) else {
        return;
    };
    let Some((pull, generation)) = states
        .lock()
        .ok()
        .and_then(|mut states| states.begin_pull(device_id, std::time::Instant::now()))
    else {
        return;
    };
    let urgent = pending_urgent.remove(&device_key);
    let admission = admission.clone();
    let account_generation = runtime.account_session_generation();
    let identity_revision = runtime.sdk_host.snapshot().identity_revision;
    tokio::spawn(async move {
        let _urgent = urgent;
        let can_connect = || {
            runtime.account_session_generation() == account_generation
                && !stop.is_stopped()
                && runtime.sdk_host.snapshot().identity_revision == identity_revision
                && admission.can_connect(&runtime, &pull.device_id, &pull.target_endpoint)
                && !runtime
                    .plugin_host
                    .cast
                    .is_operation_active(&pull.device_id)
        };
        if !can_connect() {
            return;
        }
        tracing::info!(
            target_endpoint = %pull.target_endpoint,
            source_name = %pull.source_name,
            sequence_id = pull.sequence_id,
            "Triggering GATT long text channel pull for Xiaomi clipboard (>40 bytes)"
        );
        let local = runtime.ble_local_credentials();
        let identity = local.as_ref().map(|(identity, _)| identity);
        let d2d_map = load_d2d_keys(&runtime.config.data_dir);
        let peer_did = identity.and_then(|id| {
            peer_did_for_short_id_in_account(&runtime.config.data_dir, &pull.device_id, &id.uid)
        });
        let (d2d_keys, peer_key_index) = match peer_did
            .as_deref()
            .and_then(|did| d2d_map.get(did))
        {
            Some((key, index)) => (
                Some(crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*key)),
                Some(*index),
            ),
            None => (None, None),
        };
        let local_cred = local.as_ref().and_then(|(id, info)| {
            use prost::Message as _;
            Some((id.uid.clone(), info.trusted_group.as_ref()?.encode_to_vec()))
        });
        let keys = cached_keys.lock().await.clone();
        let topics = ble_topic_services(&runtime, stop.clone(), identity, peer_did.as_deref(), d2d_keys.as_ref());
        let result = ClipboardGattSession::fetch_long_text(
            adapter,
            pull.target_endpoint.clone(),
            ClipboardPullRequest {
                data_dir: &runtime.config.data_dir,
                fallback_short_id: runtime.local_ble_short_id(),
                topics: &topics,
                sequence_id: pull.sequence_id,
                text_item: Some((pull.item_id, pull.mime_code)),
                credentials: ClipboardPullCredentials {
                    d2d_keys,
                    peer_key_index,
                    local_cred,
                    identity: identity.cloned(),
                },
                adv_keys: &keys,
                local_device_info: None,
                sync_device_info: false,
            },
            background.as_mut(),
            &can_connect,
        )
        .await;
        if !can_connect() {
            return;
        }
        if result
            .as_ref()
            .is_err_and(crate::services::clipboard::ble_gatt::is_clipboard_peer_disconnected)
        {
            admission.peer_disconnected(account_generation, &pull.device_id);
        }
        let Some(device_type) =
            admission.admitted_type(&runtime, &pull.device_id, &pull.target_endpoint)
        else {
            return;
        };
        if result
            .as_ref()
            .is_err_and(crate::services::clipboard::ble_gatt::is_clipboard_poll_preempted)
        {
            if let Ok(mut states) = states.lock() {
                states.interrupt_pull(&pull.device_id, generation);
            }
            tracing::debug!(target_endpoint = %pull.target_endpoint, "BLE advertised clipboard retry yielded to a newer event");
            drop(slot);
            let _ = poll_retry_tx.send(PollWake::Advertisement);
            return;
        }
        if let Ok(_) = &result {
            consecutive_failures
                .lock()
                .unwrap()
                .remove(&pull.device_id.to_ascii_uppercase());
        }
        let Ok(mut states) = states.lock() else {
            return;
        };
        let enabled = runtime.clipboard_sync_enabled();
        let outcome = match &result {
            Ok(text) if !text.is_empty() && enabled => PullOutcome::Text(text),
            Ok(text) if text.is_empty() => PullOutcome::Empty,
            _ => PullOutcome::Error,
        };
        let Some(changed) = states.finish_pull(
            &pull.device_id,
            generation,
            std::time::Instant::now(),
            outcome,
        ) else {
            return;
        };
        match result {
            Ok(text) if !text.is_empty() && enabled && changed => {
                if let Ok(mut last) = last_polled_text.lock() {
                    remember_polled_clipboard(
                        &mut last,
                        &pull.device_id,
                        Some(i32::from(pull.sequence_id)),
                        &text,
                    );
                }
                tracing::info!(target_endpoint = %pull.target_endpoint, text_len = text.len(), "Successfully fetched and decrypted long text via GATT!");
                runtime.handle_xiaomi_clipboard_event(&stop, XiaomiInboundClipboardEvent {
                    kind: "text".to_string(),
                    text,
                    path: String::new(),
                    file_name: String::new(),
                    mime_type: "text/plain".to_string(),
                    sequence_id: pull.sequence_id,
                    sequence_known: true,
                    source_device_id: pull.device_id,
                    source_device_name: pull.device_name,
                    source_device_type: clipboard_source_device_type(Some(device_type)).to_string(),
                    created_at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64,
                });
            }
            Ok(text) if text.is_empty() => {
                if states
                    .entries
                    .get(&pull.device_id.to_ascii_uppercase())
                    .is_some_and(|state| state.empty_attempts == 2)
                {
                    runtime
                        .transport
                        .ble_long_text_refusals
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(target_endpoint = %pull.target_endpoint, sequence_id = pull.sequence_id, "BLE GATT returned no text after two attempts for advertised clipboard sequence");
                }
            }
            Err(error) => {
                tracing::debug!(target_endpoint = %pull.target_endpoint, ?error, "Failed or timed out pulling long text via GATT")
            }
            _ => {}
        }
    });
}

/// 手机 WLAN 端点的最新认知，来自 `endpoint_cache` 的单条记录。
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
pub(super) fn peer_wlan_state_from_entry(
    entry: Option<&serde_json::Map<String, serde_json::Value>>,
    now_ms: i64,
) -> PeerWlanState {
    let Some(entry) = entry else {
        return PeerWlanState::Unknown;
    };
    let updated_at = entry
        .get("updated_at_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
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
pub(super) fn device_info_sync_interval(
    has_wlan_session: bool,
    peer_wlan: PeerWlanState,
) -> Duration {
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
    let account = runtime.current_credential();
    let peer_wlan = crate::continuity::discovery::endpoint_cache::load_account_endpoints(
        data_dir,
        account.as_ref().map(|token| token.user_id.as_str()),
    )
    .and_then(|map| {
        map.get(&id_upper)
            .and_then(|v| v.as_object())
            .map(|entry| peer_wlan_state_from_entry(Some(entry), now_ms))
    })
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

/// 周期兜底拉取间隔：无 WLAN 会话且本机不支持 BLE 5.0 扩展广播（如 macOS）时缩短周期，
/// 并在连续失败时自动退避。
pub(super) fn periodic_pull_interval(
    runtime: &Runtime,
    device_id: &str,
    consecutive_failures: &std::sync::Mutex<HashMap<String, u8>>,
) -> Duration {
    let has_wlan = has_wlan_session(runtime, device_id);
    let (status, _) = runtime.transport.ble_roles.snapshot();
    let extended_advertising = match status {
        interconnect_core::driver_api::BleStatus::Running { capabilities, .. }
        | interconnect_core::driver_api::BleStatus::NotStarted { capabilities } => {
            capabilities.extended_advertising
        }
        _ => false,
    };
    let failures = consecutive_failures
        .lock()
        .unwrap()
        .get(&device_id.trim().to_ascii_uppercase())
        .copied()
        .unwrap_or(0);
    crate::runtime::sync::ble_poll_scheduler::resolve_periodic_pull_interval(
        has_wlan,
        extended_advertising,
        failures,
    )
}

/// 广播解密失败或周期回退时拉取最新剪贴板。
///
/// `force_info_sync` 为 `true` 时忽略设备信息门控间隔，本次会话必然附带
/// `00150323` 交换（UI「刷新状态」按钮使用）；任务启动即消费该标记。
pub(super) fn spawn_ble_clipboard_pull(
    runtime: Arc<Runtime>,
    adapter: Arc<interconnect_core::sdk::ble::BleSessionManager>,
    priority: &Arc<ClipboardPriority>,
    admission: &BleAdmission,
    device_id: &str,
    pull: &LatestPull,
    started_at: std::time::Instant,
    cached_keys: Arc<tokio::sync::Mutex<Vec<([u8; 32], String)>>>,
    last_text: Arc<std::sync::Mutex<HashMap<String, PolledClipboardRecord>>>,
    successful: Arc<
        tokio::sync::Mutex<HashMap<String, (interconnect_core::driver_api::BleEndpoint, String)>>,
    >,
    unconnectable: Arc<
        tokio::sync::Mutex<
            HashMap<interconnect_core::driver_api::BlePeripheralId, std::time::Instant>,
        >,
    >,
    active: Arc<std::sync::Mutex<HashSet<String>>>,
    states: Arc<std::sync::Mutex<AdvertisementStates>>,
    learned_d2d: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>>,
    consecutive_failures: Arc<std::sync::Mutex<HashMap<String, u8>>>,
    last_device_info_sync: Arc<DeviceInfoRefresh>,
    force_info_sync: bool,
    poll_retry_tx: tokio::sync::mpsc::UnboundedSender<PollWake>,
) -> bool {
    if !admission.can_connect(&runtime, device_id, &pull.endpoint)
        || !runtime.clipboard_sync_enabled()
        || adapter.is_interactive_pending()
        || runtime.plugin_host.ringfind.impl_handle().is_ringing()
        || runtime.plugin_host.ringfind.impl_handle().has_remote_activity()
        || runtime.plugin_host.cast.is_device_active(device_id)
        || runtime
            .plugin_host
            .cast
            .is_operation_active(device_id)
    {
        return false;
    }
    let Some(stop) = runtime.engine.stop_token() else { return false; };
    let mut ticket = priority.ticket();
    if ticket.urgent_active() {
        return false;
    }
    let Some(slot) = PullSlot::acquire(&active, device_id) else {
        return false;
    };
    let Some((generation, opaque_signature)) = states.lock().ok().map(|states| {
        (
            states.generation(device_id),
            states.opaque_signature(device_id).map(|sig| sig.to_vec()),
        )
    }) else {
        return false;
    };
    let interrupted = InterruptedLatestPull {
        device_id: device_id.to_owned(),
        pull: pull.clone(),
        started_at,
    };
    let admission = admission.clone();
    let account_generation = runtime.account_session_generation();
    let identity_revision = runtime.sdk_host.snapshot().identity_revision;
    tokio::spawn(async move {
        let InterruptedLatestPull {
            device_id,
            pull,
            started_at,
        } = interrupted;
        let LatestPull {
            endpoint: target_endpoint,
            device_name,
            signature,
        } = pull;
        let can_connect = || {
            runtime.account_session_generation() == account_generation
                && !stop.is_stopped()
                && runtime.sdk_host.snapshot().identity_revision == identity_revision
                && admission.can_connect(&runtime, &device_id, &target_endpoint)
                && !runtime
                    .plugin_host
                    .cast
                    .is_operation_active(&device_id)
        };
        if !can_connect() {
            return;
        }
        let data_dir = runtime.config.data_dir.clone();
        let local = runtime.ble_local_credentials();
        let identity = local.as_ref().map(|(identity, _)| identity);
        let peer_did = identity
            .and_then(|id| peer_did_for_short_id_in_account(&data_dir, &device_id, &id.uid));
        let cached_d2d = learned_d2d.lock().await.get(&device_id).copied();
        let disk_d2d = peer_did
            .as_deref()
            .and_then(|did| load_peer_d2d_key(&data_dir, did));
        let d2d = crate::runtime::sync::select_freshest_d2d(cached_d2d, disk_d2d);
        let local_cred = local.as_ref().and_then(|(id, info)| {
            use prost::Message as _;
            Some((id.uid.clone(), info.trusted_group.as_ref()?.encode_to_vec()))
        });
        let (pending_eviction, last_sync_at) =
            last_device_info_sync.observe(&device_id, identity_revision);
        let need_device_info_sync = force_info_sync || pending_eviction || needs_device_info_sync(
            last_sync_at, &runtime, &device_id, &data_dir,
        );
        let claim_eviction = || {
            can_connect() && last_device_info_sync.claim_eviction(&device_id, identity_revision)
        };
        let local_device_info = local.as_ref().map(|(_, info)| info.clone());
        let keys = cached_keys.lock().await.clone();
        tracing::info!(%target_endpoint, need_device_info_sync, "Pulling current Xiaomi clipboard over BLE GATT");
        let mut learned_adv_key: Option<[u8; 32]> = None;
        let d2d_keys = d2d.map(|(key, _)| crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key));
        let topics = ble_topic_services(&runtime, stop.clone(), identity, peer_did.as_deref(), d2d_keys.as_ref());
        let raw_result = ClipboardGattSession::fetch_long_text_with_key_and_device_info(
            Arc::clone(&adapter),
            target_endpoint.clone(),
            ClipboardPullRequest {
                data_dir: &runtime.config.data_dir,
                fallback_short_id: runtime.local_ble_short_id(),
                topics: &topics,
                sequence_id: 0,
                text_item: None,
                credentials: ClipboardPullCredentials {
                    d2d_keys,
                    peer_key_index: d2d.map(|(_, idx)| idx),
                    local_cred,
                    identity: identity.cloned(),
                },
                adv_keys: &keys,
                local_device_info,
                sync_device_info: need_device_info_sync,
            },
            ClipboardPullHooks {
                claim_identity_eviction: &claim_eviction,
                learned_adv_key: &mut learned_adv_key,
                background: Some(&mut ticket),
                can_connect: &can_connect,
            },
        )
        .await;
        if !can_connect() {
            return;
        }
        if raw_result
            .as_ref()
            .is_err_and(crate::services::clipboard::ble_gatt::is_clipboard_peer_disconnected)
        {
            admission.peer_disconnected(account_generation, &device_id);
        }
        let Some(device_type) = admission.admitted_type(&runtime, &device_id, &target_endpoint) else {
            return;
        };
        // 兼容 GATT 解包结果可能来自未认证线路；只有会话认证后提交的指纹绑定记录能进入解密缓存。
        *cached_keys.lock().await = super::gatt_auth::authenticated_adv_keys(&runtime).into_iter()
            .map(|(key, peer)| (key, peer.credential.did)).collect();
        let mut resolved_source_device_id = device_id.clone();
        let result = match raw_result {
            Ok(ClipboardPullResult {
                text,
                sequence_id: polled_seq,
                learned_d2d: maybe_new_d2d,
                peer_device_info: maybe_peer_info,
                verified_peer,
                actual_endpoint,
            }) => {
                let Some(canonical_id) = resolve_authenticated_ble_device_id(
                    &device_id,
                    verified_peer.as_ref().map(|(id, _)| id.as_str()),
                ) else {
                    tracing::debug!(
                        %device_id,
                        %target_endpoint,
                        "旧版 3 字节 BLE 广播会话未完成密码学身份认证，跳过写入已认证状态与路由表"
                    );
                    return;
                };
                resolved_source_device_id = canonical_id.clone();
                let promoted_from_legacy =
                    verified_peer.is_some() && !canonical_id.eq_ignore_ascii_case(&device_id);
                if promoted_from_legacy {
                    admission.bind_verified_alias(
                        &device_id,
                        &canonical_id,
                        &target_endpoint,
                        &actual_endpoint,
                        account_generation,
                        device_type,
                    );
                    let legacy_upper = device_id.to_ascii_uppercase();
                    {
                        let mut d2d_guard = learned_d2d.lock().await;
                        d2d_guard.remove(&device_id);
                        d2d_guard.remove(&legacy_upper);
                    }
                    {
                        let mut succ_guard = successful.lock().await;
                        succ_guard.remove(&device_id);
                        succ_guard.remove(&legacy_upper);
                    }
                    consecutive_failures.lock().unwrap().remove(&legacy_upper);
                    runtime
                        .transport
                        .ble_device_endpoints
                        .lock()
                        .unwrap()
                        .remove(&legacy_upper);
                    runtime
                        .transport
                        .ble_authenticated_devices
                        .lock()
                        .unwrap()
                        .remove(&legacy_upper);
                    runtime
                        .transport
                        .ble_clipboard_peers
                        .lock()
                        .unwrap()
                        .remove(&legacy_upper);
                    runtime
                        .transport
                        .ble_learned_d2d
                        .lock()
                        .unwrap()
                        .remove(&legacy_upper);
                }
                let effective_peer_did = peer_did
                    .as_deref()
                    .or(verified_peer.as_ref().map(|(_, did)| did.as_str()));
                if let Some(new_d2d) = maybe_new_d2d {
                    learned_d2d
                        .lock()
                        .await
                        .insert(canonical_id.clone(), new_d2d);
                }
                let commit = stop.with_running(|| {
                    anyhow::ensure!(can_connect(), "剪贴板拉取所属身份代次已撤销");
                    if let Some(new_d2d) = maybe_new_d2d {
                        runtime
                            .transport
                            .ble_learned_d2d
                            .lock()
                            .unwrap()
                            .insert(canonical_id.clone(), new_d2d);
                        if let Some(did) = effective_peer_did {
                            crate::runtime::sync::save_peer_d2d_key(
                                &data_dir, did, new_d2d.0, new_d2d.1, None,
                            );
                        }
                    } else if let Some(existing_d2d) = d2d {
                        runtime
                            .transport
                            .ble_learned_d2d
                            .lock()
                            .unwrap()
                            .insert(canonical_id.clone(), existing_d2d);
                    }
                    let peer_display_name = maybe_peer_info
                        .as_ref()
                        .map(|info| info.device_name.trim())
                        .filter(|name| !name.is_empty())
                        .unwrap_or(device_name.as_str())
                        .to_string();
                    if let Some(peer_info) = maybe_peer_info {
                        last_device_info_sync.record_sync(
                            &canonical_id,
                            identity_revision,
                            Instant::now(),
                        );
                        let caps = crate::runtime::service_bus::extract_human_capabilities(
                            &peer_info.business_services,
                        );
                        let actual_id = if !peer_info.device_id_short.trim().is_empty() {
                            peer_info.device_id_short.trim().to_ascii_uppercase()
                        } else if !peer_info.device_id.trim().is_empty() {
                            peer_info
                                .device_id
                                .trim()
                                .chars()
                                .take(8)
                                .collect::<String>()
                                .to_ascii_uppercase()
                        } else {
                            canonical_id.clone()
                        };
                        if (!peer_info.device_id_short.trim().is_empty()
                            || !peer_info.device_id.trim().is_empty())
                            && actual_id.eq_ignore_ascii_case(&canonical_id)
                            && peer_info.device_type == i32::from(device_type)
                        {
                            admission.confirm_activity(
                                &canonical_id,
                                &actual_endpoint,
                                account_generation,
                                device_type,
                            );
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
                        } else {
                            runtime
                                .transport
                                .connected_xiaomi_devices
                                .lock()
                                .unwrap()
                                .remove(&actual_id);
                        }
                        let account_uid = identity.map(|identity| identity.uid.as_str());
                        let _ = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
                            &data_dir,
                            account_uid,
                            &actual_id,
                            |obj| {
                                obj.insert(
                                    "device_type".to_string(),
                                    serde_json::Value::from(peer_info.device_type),
                                );
                                obj.insert(
                                    "device_name".to_string(),
                                    serde_json::Value::String(if peer_info.device_name.is_empty() {
                                        device_name.clone()
                                    } else {
                                        peer_info.device_name.clone()
                                    }),
                                );
                                if valid_wlan {
                                    obj.insert(
                                        "ip".to_string(),
                                        serde_json::Value::String(peer_info.ip.clone()),
                                    );
                                    obj.insert(
                                        "kcp_port".to_string(),
                                        serde_json::Value::from(peer_info.kcp_port),
                                    );
                                } else {
                                    obj.insert(
                                        "ip".to_string(),
                                        serde_json::Value::String(String::new()),
                                    );
                                    obj.insert("kcp_port".to_string(), serde_json::Value::from(0));
                                }
                                obj.insert(
                                    "updated_at_ms".to_string(),
                                    serde_json::Value::from(now_ms),
                                );
                                if !peer_info.model_name.is_empty() {
                                    obj.insert(
                                        "model_name".to_string(),
                                        serde_json::Value::String(peer_info.model_name.clone()),
                                    );
                                }
                                if !peer_info.market_name.is_empty() {
                                    obj.insert(
                                        "market_name".to_string(),
                                        serde_json::Value::String(peer_info.market_name.clone()),
                                    );
                                }
                                obj.insert(
                                    "screen_state".to_string(),
                                    serde_json::Value::from(peer_info.screen_state),
                                );
                                if !peer_info.lyra_version.is_empty() {
                                    obj.insert(
                                        "lyra_version".to_string(),
                                        serde_json::Value::String(peer_info.lyra_version.clone()),
                                    );
                                }
                                if !peer_info.ssid.is_empty() {
                                    obj.insert(
                                        "ssid".to_string(),
                                        serde_json::Value::String(peer_info.ssid.clone()),
                                    );
                                }
                                if !caps.is_empty() {
                                    obj.insert("capabilities".to_string(), serde_json::json!(caps));
                                }
                            },
                        );
                    }
                    consecutive_failures.lock().unwrap().remove(&canonical_id);
                    let newly_authenticated = runtime
                        .transport
                        .ble_authenticated_devices
                        .lock()
                        .unwrap()
                        .insert(canonical_id.clone());
                    let newly_clipboard_ready = runtime
                        .transport
                        .ble_clipboard_peers
                        .lock()
                        .unwrap()
                        .insert(canonical_id.clone());
                    if newly_authenticated || newly_clipboard_ready {
                        runtime.changes.notify(crate::application_events::Domain::Device);
                    }
                    let account_hash = *runtime.account.same_account_hash.lock().unwrap();
                    if let Some(discovery) = &*runtime.transport.discovery.lock().unwrap() {
                        let already_known = discovery
                            .get_discovered()
                            .iter()
                            .any(|d| d.device_id.eq_ignore_ascii_case(&canonical_id));
                        if !already_known {
                            use crate::continuity::discovery::mdns::{
                                lyra_device_type_label, ConnectionState, DiscoveredXiaomiDevice,
                                DiscoveryProtocol, TrustState,
                            };
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as i64;
                            let display_name = if peer_display_name.is_empty() {
                                format!("Xiaomi Device ({canonical_id})")
                            } else {
                                peer_display_name
                            };
                            discovery.record_ble_device(DiscoveredXiaomiDevice {
                                device_id: canonical_id.clone(),
                                account_hash,
                                device_name: display_name,
                                name_source: "ble_gatt_auth".to_string(),
                                device_type: lyra_device_type_label(device_type),
                                model_name: String::new(),
                                market_name: String::new(),
                                ip_addresses: Vec::new(),
                                hostname: format!("{canonical_id}.ble.local."),
                                discovery_port: 0,
                                kcp_port: None,
                                kcp_endpoint_source: None,
                                service_type: "_xiaomi-ble._ble.local.".to_string(),
                                service_fullname: format!("{canonical_id}._xiaomi-ble._ble.local."),
                                protocol: DiscoveryProtocol::XiaomiBle,
                                transport: "ble".to_string(),
                                medium_type: Some(2),
                                wifi_channel: None,
                                advertised_at_ms: None,
                                observed_at_ms: now_ms,
                                app_data_len: None,
                                app_data_sha256: None,
                                trust_state: TrustState::Unknown,
                                connection_state: ConnectionState::NotConnected,
                                sync_capable: false,
                            });
                        }
                        discovery.touch_ble_device(&canonical_id, account_hash);
                    }
                    // 兄弟端点可能尚未进入扫描器。周期任务只能复用具有准入记录的端点。
                    let next_endpoint =
                        if admission.admitted_type(&runtime, &canonical_id, &actual_endpoint)
                            == Some(device_type)
                        {
                            actual_endpoint
                        } else {
                            target_endpoint.clone()
                        };
                    if admission
                        .admitted_type(&runtime, &canonical_id, &next_endpoint)
                        .is_some()
                    {
                        runtime
                            .transport
                            .ble_device_endpoints
                            .lock()
                            .unwrap()
                            .insert(canonical_id.clone(), next_endpoint.clone());
                    }
                    Ok(next_endpoint)
                });
                let Ok(next_endpoint) = commit else { return; };
                successful
                    .lock()
                    .await
                    .insert(canonical_id, (next_endpoint, device_name.clone()));
                Ok((text, polled_seq))
            }
            Err(err) if crate::services::clipboard::ble_gatt::is_clipboard_poll_preempted(&err) => {
                tracing::info!(%target_endpoint, "BLE clipboard background poll yielded to an advertised pull");
                drop(slot);
                let _ = poll_retry_tx.send(PollWake::Latest(InterruptedLatestPull {
                    device_id,
                    pull: LatestPull {
                        endpoint: target_endpoint,
                        device_name,
                        signature,
                    },
                    started_at,
                }));
                return;
            }
            Err(err) => {
                let still_connected = adapter.is_endpoint_connected(&target_endpoint).await;
                if !can_connect() { return; }
                let peer_disconnected =
                    crate::services::clipboard::ble_gatt::is_clipboard_peer_disconnected(&err);
                let device_key = device_id.to_ascii_uppercase();
                let drop_auth = should_drop_ble_authenticated(
                    &mut consecutive_failures.lock().unwrap(),
                    &device_key,
                    false,
                    peer_disconnected,
                    still_connected,
                );
                if drop_auth {
                    let removed = stop.with_running(|| {
                        anyhow::ensure!(can_connect(), "剪贴板拉取所属身份代次已撤销");
                        let removed = runtime
                            .transport
                            .ble_authenticated_devices
                            .lock()
                            .unwrap()
                            .remove(&device_key);
                        let clipboard_removed = runtime.transport.ble_clipboard_peers.lock().unwrap().remove(&device_key);
                        Ok(removed || clipboard_removed)
                    });
                    if removed.unwrap_or(false) {
                        runtime.changes.notify(crate::application_events::Domain::Device);
                    }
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
                        .insert(target_endpoint.peripheral_id.clone(), std::time::Instant::now());
                }
                Err(err)
            }
        };
        match result {
            Ok((text, polled_seq)) if !text.is_empty() => {
                if !runtime.clipboard_sync_enabled() {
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
                if remember_polled_clipboard(&mut last, &resolved_source_device_id, polled_seq, &text) {
                    if let Some(state) = states.entries.get_mut(&device_id.to_ascii_uppercase()) {
                        if state.pull.is_some() {
                            state.last_text = Some(text.clone());
                        }
                    }
                    drop(last);
                    let wire_seq = polled_seq.and_then(|seq| u8::try_from(seq).ok());
                    runtime.handle_xiaomi_clipboard_event(&stop, XiaomiInboundClipboardEvent {
                        kind: "text".to_string(),
                        text,
                        path: String::new(),
                        file_name: String::new(),
                        mime_type: "text/plain".to_string(),
                        sequence_id: wire_seq.unwrap_or(0),
                        sequence_known: wire_seq.is_some(),
                        source_device_id: resolved_source_device_id,
                        source_device_name: device_name,
                        source_device_type: clipboard_source_device_type(Some(device_type))
                            .to_string(),
                        created_at_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64,
                    });
                }
            }
            Ok(_) => tracing::info!(%target_endpoint, "BLE GATT clipboard pull returned no text"),
            Err(error) => tracing::info!(%target_endpoint, ?error, "BLE GATT clipboard pull failed"),
        }
    });
    true
}
fn ble_topic_services(runtime: &Arc<Runtime>, stop: interconnect_core::driver_api::StopToken, identity: Option<&crate::continuity::identity::cert_enrol::DeviceIdentity>, peer_did: Option<&str>, keys: Option<&crate::continuity::auth::d2d_cipher::DirectionalD2dKeys>) -> crate::services::clipboard::ble_gatt::BleTopicServices {
    let host = runtime.plugin_host.clone();
    // 只有当前账号可信存储中与本次连接密钥及 DID 完全相同的记录，才能构造快连 Topic 身份。
    let cached_peer = identity.zip(peer_did).zip(keys).and_then(|((identity, did), keys)| {
        super::gatt_auth::stored_candidates(runtime, identity).into_iter().find(|(candidate, _, peer)| {
            peer.credential.did == did && candidate.inbound == keys.inbound && candidate.outbound == keys.outbound
        }).and_then(|(_, _, peer)| crate::continuity::netbus::peer::PeerIdentity::from_authenticated(Some(&peer.short_id), &peer.credential.did, None))
    });
    crate::services::clipboard::ble_gatt::BleTopicServices {
        stop,
        registry: runtime.engine.topics().clone(),
        p2p: runtime.p2p_client().ok(),
        notify: host.notify_trans.clone(),
        legacy_topic: Arc::new(move |service, peer, payload| {
            if host.registry.contains(service) && !host.registry.is_enabled(service) {
                return Vec::new();
            }
            host.dispatch(service, peer, payload)
        }),
        cached_peer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ble_authenticated_drops_only_after_threshold_or_explicit_disconnect() {
        let mut failures = HashMap::new();
        let id = "1122AABB";

        // 交互式抢占绝不累计失败，也不降级。
        assert!(!should_drop_ble_authenticated(&mut failures, id, true, false, false));
        assert!(failures.is_empty());

        // 若链路仍连通，不降级。
        assert!(!should_drop_ble_authenticated(&mut failures, id, false, false, true));

        // 连续两次偶发失败保留已认证状态，第三次才降级并清空计数。
        assert!(!should_drop_ble_authenticated(&mut failures, id, false, false, false));
        assert!(!should_drop_ble_authenticated(&mut failures, id, false, false, false));
        assert_eq!(failures.get(id), Some(&2));
        assert!(should_drop_ble_authenticated(&mut failures, id, false, false, false));
        assert!(!failures.contains_key(id));

        // 对端明确断开立即降级。
        failures.insert(id.to_string(), 1);
        assert!(should_drop_ble_authenticated(&mut failures, id, false, true, false));
        assert!(!failures.contains_key(id));
    }

    #[test]
    fn resolve_authenticated_ble_device_id_prefers_verified_and_rejects_unverified_legacy() {
        // 6 位旧广播 + 8 位密码学认证短 ID -> 提升为规范 8 位大写。
        assert_eq!(
            resolve_authenticated_ble_device_id("a1b2c3", Some("deadbeef")),
            Some("DEADBEEF".to_string())
        );
        // 8 位规范广播 + 无新认证短 ID -> 保留规范 8 位大写。
        assert_eq!(
            resolve_authenticated_ble_device_id("1122aabb", None),
            Some("1122AABB".to_string())
        );
        // 6 位旧广播 + 无密码学认证短 ID -> 拒绝，禁止写入已认证集合或路由表。
        assert_eq!(resolve_authenticated_ble_device_id("a1b2c3", None), None);
        // 6 位旧广播 + 非法认证短 ID（非 8 位 hex）-> 拒绝。
        assert_eq!(
            resolve_authenticated_ble_device_id("a1b2c3", Some("not_hex!")),
            None
        );
    }
}
