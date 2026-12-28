//! 接收 BLE 广播与 GATT 剪贴板，并协调广播拉取和周期回退。

mod admission;
mod adv_state;
mod gatt_auth;
mod identity_refresh;
mod pull;

pub(in crate::runtime) use self::admission::BleAdmission;
use self::adv_state::{
    remember_polled_clipboard, AdvertisedPull, AdvertisementIdentity, AdvertisementStates,
    PollWake, PolledClipboardRecord,
};
#[cfg(test)]
use self::adv_state::{PullOutcome, PullSlot};
use self::pull::{
    periodic_pull_interval, spawn_advertised_clipboard_pull, spawn_ble_clipboard_pull,
};
use super::ble_poll_scheduler::{IdlePollTracker, LatestPullScheduler};
#[cfg(test)]
use super::ble_poll_scheduler::{latest_pull_due, should_queue_latest};
use crate::host::lock_policy::{CacheMutex, LatchMutex};
use crate::services::clipboard::ble_priority::{ClipboardPriority, UrgentClipboardGuard};
use crate::runtime::sync::ServiceGeneration;
use crate::runtime::{Runtime, XiaomiInboundClipboardEvent};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind, TopicRouteContext};

/// 来自当前 SDK 认证外设线路的长文本拉取请求，复用应用现有的专用 GATT 调度器。
pub(in crate::runtime) struct NativeBleFetch {
    sdk_generation: u64,
    account_generation: u64,
    pull: AdvertisedPull,
}

impl Runtime {
    /// BLE 认证外设线路收到超长文本宣告时，调度到专用 GATT 拉取器。
    pub(crate) fn queue_native_ble_fetch(
        self: &Arc<Self>,
        route: &TopicRouteContext,
        target: crate::continuity::channel_rpc::ClipboardFetchTarget,
    ) -> anyhow::Result<()> {
        use crate::continuity::channel_rpc::ClipboardFetchTarget;
        anyhow::ensure!(
            route.medium == MediumKind::Ble
                && route.direction == ChannelDirection::Inbound
                && route.trust == AuthenticatedTrust::SameAccount,
            "当前线路不支持专用 BLE 剪贴板拉取"
        );
        anyhow::ensure!(self.cross_device_flow_enabled() && self.clipboard_sync_enabled(), "剪贴板同步已关闭");
        let ClipboardFetchTarget::Text { sequence_id, item_id, mime_code } = target else {
            anyhow::bail!("仅 BLE 线路尚不支持剪贴板文件拉取");
        };
        let item_id = u8::try_from(item_id)?;
        let sdk_generation = self.transport.ble_roles.generation().ok_or_else(|| anyhow::anyhow!("BLE 代次已停止"))?;
        let account_generation = self.account_session_generation();
        let device_id = route.peer.short_id.to_string();
        anyhow::ensure!(gatt_auth::trusted_current_peer(self, &route.peer.cert_did)
            .is_some_and(|peer| peer.short_id == device_id), "剪贴板来源身份已失效");
        let target_endpoint = self
            .admitted_ble_route_endpoint(&device_id)
            .ok_or_else(|| anyhow::anyhow!("未观测到可用的 BLE 拉取端点"))?;
        let device_name = self.engine.snapshot().peers.into_iter()
            .find(|peer| route.peer.matches(&peer.device_id))
            .map(|peer| peer.device_name).unwrap_or_default();
        let current_gen = self
            .transport
            .current_generation()
            .ok_or_else(|| anyhow::anyhow!("BLE 代次已停止"))?;
        current_gen.sessions.with(|sessions| {
            anyhow::ensure!(
                self.account_session_generation() == account_generation
                    && current_gen.sdk_generation == sdk_generation
                    && self.transport.ble_roles.generation() == Some(sdk_generation),
                "BLE 认证代次已变更"
            );
            sessions
                .ble_native_fetch_tx
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("BLE 剪贴板调度器未运行"))?
                .try_send(NativeBleFetch {
                    sdk_generation,
                    account_generation,
                    pull: AdvertisedPull {
                        target_endpoint,
                        device_id,
                        device_name,
                        source_name: route.peer.cert_did.clone(),
                        sequence_id,
                        item_id,
                        mime_code,
                    },
                })
                .map_err(|_| anyhow::anyhow!("BLE 剪贴板调度队列不可用"))
        })
    }

    /// 显式业务读取候选端点时复核账号、类型和当前 BLE 运行代次。后续仍须完成业务认证。
    pub(crate) fn admitted_ble_route_endpoint(
        &self,
        device_id: &str,
    ) -> Option<interconnect_core::driver_api::BleEndpoint> {
        let key = device_id.trim().to_ascii_uppercase();
        let current_gen = self.transport.current_generation()?;
        let admission = current_gen
            .sessions
            .with(|sessions| sessions.ble_admission.clone())?;
        let endpoint = current_gen
            .peers
            .read()
            .ok()?
            .ble_device_endpoints
            .get(&key)
            .cloned()?;
        if admission.admitted_type(self, &key, &endpoint).is_some() {
            return Some(endpoint);
        }
        if let Ok(mut peers) = current_gen.peers.write() {
            if peers
                .ble_device_endpoints
                .get(&key)
                .is_some_and(|existing| existing.peripheral_id == endpoint.peripheral_id)
            {
                peers.ble_device_endpoints.remove(&key);
            }
        }
        None
    }

    /// 校验指定端点在当前账号与 BLE 运行代次下是否仍满足准入条件（不受同设备其他广播集刷新路由表影响）。
    pub(crate) fn is_ble_endpoint_admitted(
        &self,
        device_id: &str,
        endpoint: &interconnect_core::driver_api::BleEndpoint,
    ) -> bool {
        let key = device_id.trim().to_ascii_uppercase();
        let Some(current_gen) = self.transport.current_generation() else {
            return false;
        };
        let Some(admission) = current_gen
            .sessions
            .with(|sessions| sessions.ble_admission.clone())
        else {
            return false;
        };
        admission.admitted_type(self, &key, endpoint).is_some()
    }

    pub(crate) fn admitted_ble_endpoints(
        &self,
    ) -> Vec<(String, interconnect_core::driver_api::BleEndpoint)> {
        let Some(current_gen) = self.transport.current_generation() else {
            return Vec::new();
        };
        let ids: Vec<_> = current_gen
            .peers
            .read()
            .ok()
            .map(|peers| peers.ble_device_endpoints.keys().cloned().collect())
            .unwrap_or_default();
        ids.into_iter()
            .filter_map(|id| {
                self.admitted_ble_route_endpoint(&id)
                    .map(|endpoint| (id, endpoint))
            })
            .collect()
    }

    /// 跟踪本机蓝牙适配器开关与就绪状态变化，只在状态真发生变更时写槽位并通知界面刷新。
    ///
    /// - macOS：通过进程级只读 `AdapterStateObserver` 纯异步事件流驱动，不开关蓝牙时零唤醒、零 XPC；
    /// - Linux / Windows：启动时做一次初始探测，静默后台零定时轮询，仅在存在活跃交互客户端连接时按需刷新。
    pub(crate) fn spawn_adapter_info_refresher(self: &Arc<Self>) {
        let runtime = Arc::downgrade(self);
        crate::host::async_rt::spawn(async move {
            #[cfg(target_os = "macos")]
            {
                let Ok((initial, mut state_rx)) =
                    crate::runtime::driver_factory::subscribe_ble_adapter_info().await
                else {
                    return;
                };
                match runtime.upgrade() {
                    Some(owner) if !owner.is_closed() => {
                        let generation = owner.transport.ble_roles.generation();
                        if owner.transport.ble_roles.update_info(generation, Some(initial)) {
                            owner.changes.notify(crate::application_events::Domain::Device);
                        }
                    }
                    _ => return,
                }
                while state_rx.changed().await.is_ok() {
                    let info = state_rx.borrow_and_update().clone();
                    match runtime.upgrade() {
                        Some(owner) if !owner.is_closed() => {
                            let generation = owner.transport.ble_roles.generation();
                            if owner.transport.ble_roles.update_info(generation, Some(info)) {
                                owner.changes.notify(crate::application_events::Domain::Device);
                            }
                        }
                        _ => return,
                    }
                }
            }

            #[cfg(not(target_os = "macos"))]
            {
                const INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
                let mut interactive_rx = match runtime.upgrade() {
                    Some(owner) if !owner.is_closed() => {
                        let generation = owner.transport.ble_roles.generation();
                        let probed = crate::runtime::driver_factory::probe_ble_adapter()
                            .await
                            .ok();
                        if owner.transport.ble_roles.update_info(generation, probed) {
                            owner.changes.notify(crate::application_events::Domain::Device);
                        }
                        owner.subscribe_interactive_clients()
                    }
                    _ => return,
                };

                loop {
                    if *interactive_rx.borrow_and_update() == 0 {
                        if interactive_rx.wait_for(|&count| count > 0).await.is_err() {
                            return;
                        }
                    }
                    let generation = match runtime.upgrade() {
                        Some(owner) if !owner.is_closed() => owner.transport.ble_roles.generation(),
                        _ => return,
                    };
                    let probed = crate::runtime::driver_factory::probe_ble_adapter()
                        .await
                        .ok();
                    match runtime.upgrade() {
                        Some(owner) if !owner.is_closed() => {
                            if owner.transport.ble_roles.update_info(generation, probed) {
                                owner.changes.notify(crate::application_events::Domain::Device);
                            }
                        }
                        _ => return,
                    }
                    tokio::select! {
                        biased;
                        res = interactive_rx.wait_for(|&count| count == 0) => {
                            if res.is_err() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(INTERVAL) => {}
                    }
                }
            }
        });
    }

    /// 启动应用业务观察和原有剪贴板拉取调度。扫描、广播、GATT 外设及中心管理器由 SDK 唯一拥有。
    pub(crate) fn start_ble_discovery(
        self: &Arc<Self>,
        service_gen: Arc<ServiceGeneration>,
    ) {
        let Some(adapter) = self.engine.ble_sessions() else { return; };
        let Some(sdk_stop) = self.engine.stop_token() else { return; };
        let Some(sdk_generation) = self.transport.ble_roles.generation() else { return; };
        let Some(generation) = service_gen.ble_run_state.start() else {
            tracing::debug!("BLE 业务观察工作者已经运行");
            return;
        };
        let mut rx = self.engine.subscribe_ble_observations(64);
        let runtime = Arc::clone(self);
        let worker_gen = Arc::clone(&service_gen);
        let spawned = std::thread::Builder::new()
            .name("xiaomi-ble-disc".to_string())
            .spawn(move || {
                struct BleRunningGuard(Arc<ServiceGeneration>, u64);
                impl Drop for BleRunningGuard {
                    fn drop(&mut self) {
                        self.0.sessions.with(|sessions| {
                            if self.0.ble_run_state.is_current(self.1) {
                                sessions.ble_admission = None;
                                sessions.ble_refresh_tx = None;
                                sessions.ble_native_fetch_tx = None;
                            }
                        });
                        self.0.ble_run_state.finish(self.1);
                    }
                }
                let _running_guard = BleRunningGuard(Arc::clone(&worker_gen), generation);
                // 直接在 `xiaomi-ble-disc` 线程上运行单线程 Tokio 执行器，避免额外常驻多线程 worker，
                // 同时保留代次退出时 `drop(rt)` 的完整任务隔离与清理语义。
                let rt = match tokio::runtime::Builder::new_current_thread()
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
                    let is_current = || worker_gen.ble_run_state.is_current(generation)
                        && !worker_gen.stop.is_stopped()
                        && runtime.transport.ble_roles.generation() == Some(sdk_generation)
                        && adapter.is_active();
                    if !is_current() { return; }
                    let (status, _) = runtime.transport.ble_roles.snapshot();
                    tracing::info!(?status, "BLE 应用业务观察已接入 SDK 代次");

                    // 业务调度仍在运行时处理，平台角色不访问剪贴板历史。
                    let coordinator = crate::services::clipboard::ble_coordination::BleClipboardCoordinator::new();

                    let load_keys = || gatt_auth::authenticated_adv_keys(&runtime).into_iter()
                        .map(|(key, peer)| (key, peer.credential.did)).collect::<Vec<_>>();
                    let load_d2d_keys = |data_dir: &std::path::Path| -> std::collections::HashMap<String, ([u8; 32], u32)> {
                        let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
                        crate::continuity::auth::d2d_store::D2dKeyStore::load_all_newest_by_peer(&paths.d2d_keys)
                    };
                    let mut last_keys_reload = std::time::Instant::now();
                    let cached_keys = Arc::new(tokio::sync::Mutex::new(load_keys()));
                    // 周期拉取按 (sequence_id, text) 去重；启动历史无序列号，首次命中同文时绑定序列号而不重放。
                    let mut initial_polled_text = HashMap::<String, PolledClipboardRecord>::new();
                    if let Ok(records) = runtime.daemon_history_records() {
                        for record in records {
                            if let Some(device_id) = record.source_device_id.as_deref() {
                                let key = device_id.trim().to_ascii_uppercase();
                                if !key.is_empty() {
                                    initial_polled_text.entry(key).or_insert(PolledClipboardRecord {
                                        sequence_id: None,
                                        text: record.content,
                                    });
                                }
                            }
                        }
                    }
                    let last_polled_text = Arc::new(CacheMutex::new(
                        initial_polled_text,
                        "BLE 轮询剪贴板去重缓存",
                    ));
                    let advertisement_states: Arc<CacheMutex<AdvertisementStates>> =
                        Arc::new(CacheMutex::new_default("BLE 广播去重状态"));
                    let admission = BleAdmission::new(generation, sdk_generation);
                    if !worker_gen.sessions.with(|sessions| {
                        if !is_current() {
                            return false;
                        }
                        sessions.ble_admission = Some(admission.clone());
                        true
                    }) {
                        return;
                    }
                    let active_gatt_pulls = Arc::new(LatchMutex::new(HashSet::<String>::new()));
                    let mut latest_pulls = LatestPullScheduler::default();
                    let mut pending_urgent = HashMap::<String, UrgentClipboardGuard>::new();
                    let priority = ClipboardPriority::new();
                    // 同一代次内由调度器消费；旧任务不能清除新刷新请求。
                    let mut forced_info_sync = HashSet::<String>::new();
                    let (poll_retry_tx, mut poll_retry_rx) = tokio::sync::mpsc::unbounded_channel::<PollWake>();
                    let mut latest_fcc0_endpoint: HashMap<String, (interconnect_core::driver_api::BleEndpoint, std::time::Instant)> = HashMap::new();
                    let successful_ble_peers: Arc<tokio::sync::Mutex<HashMap<String, (interconnect_core::driver_api::BleEndpoint, String)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let unconnectable_endpoints: Arc<tokio::sync::Mutex<HashMap<interconnect_core::driver_api::BlePeripheralId, std::time::Instant>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let learned_d2d_keys: Arc<tokio::sync::Mutex<HashMap<String, ([u8; 32], u32)>>> =
                        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
                    let consecutive_ble_failures: Arc<CacheMutex<HashMap<String, u8>>> =
                        Arc::new(CacheMutex::new_default("BLE 连续失败计数"));
                    let idle_ble_polls = Arc::new(IdlePollTracker::default());
                    let last_device_info_sync = Arc::new(identity_refresh::DeviceInfoRefresh::default());
                    let mut pull_tick = tokio::time::interval(std::time::Duration::from_secs(1));
                    pull_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // UI「刷新状态」信号通道；循环退出时 Drop 会清空槽位。
                    let (ble_refresh_tx, mut ble_refresh_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
                    let (native_fetch_tx, mut native_fetch_rx) = tokio::sync::mpsc::channel::<NativeBleFetch>(16);
                    if !worker_gen.sessions.with(|sessions| {
                        if !is_current() {
                            return false;
                        }
                        sessions.ble_refresh_tx = Some(ble_refresh_tx);
                        sessions.ble_native_fetch_tx = Some(native_fetch_tx);
                        true
                    }) {
                        return;
                    }
                    loop {
                        if !is_current() {
                            break;
                        }
                        tokio::select! {
                            _ = sdk_stop.cancelled() => break,
                            adv_opt = rx.recv() => {
                                let Some(observation) = adv_opt else {
                                    break;
                                };
                                if !is_current() || observation.generation != sdk_generation { continue; }
                                let observed_account_generation = runtime.account_session_generation();
                                let observed_at = observation.observed_at;
                                let adv = observation.advertisement;
                                let Some(endpoint) = adv.endpoint.clone() else {
                                    continue;
                                };
                                if !adapter.remember_endpoint(endpoint.clone()) {
                                    continue;
                                }
                                admission.observe(&runtime, &adv, observed_at);
                                if let Some(mut device) = crate::continuity::discovery::mdns::DiscoveredXiaomiDevice::from_ble_advertisement(&adv) {
                                    device.device_id = admission.resolve_device_id(&runtime, &device.device_id);
                                    let is_canonical_id = device.device_id.len() == 8;
                                    let admitted = admission.admitted_type(&runtime, &device.device_id, &endpoint).is_some();
                                    let should_keep_existing = |existing_endpoint: Option<interconnect_core::driver_api::BleEndpoint>| {
                                        let runtime = Arc::clone(&runtime);
                                        let worker_gen = Arc::clone(&worker_gen);
                                        let adapter = Arc::clone(&adapter);
                                        let admission = admission.clone();
                                        let device_id = device.device_id.clone();
                                        let endpoint_id = endpoint.peripheral_id.clone();
                                        async move {
                                            match existing_endpoint {
                                                Some(prev) if prev.peripheral_id != endpoint_id => {
                                                    let prior_authenticated = worker_gen
                                                        .peers
                                                        .read()
                                                        .is_ok_and(|peers| {
                                                            peers
                                                                .ble_authenticated_devices
                                                                .contains(&device_id.to_ascii_uppercase())
                                                        });
                                                    if prior_authenticated
                                                        && admission
                                                            .admitted_type(&runtime, &device_id, &prev)
                                                            .is_some()
                                                    {
                                                        adapter.is_endpoint_connected(&prev).await
                                                    } else {
                                                        false
                                                    }
                                                }
                                                _ => false,
                                            }
                                        }
                                    };
                                    if admitted && is_canonical_id && adv.is_fcc0 {
                                        latest_fcc0_endpoint.insert(
                                            device.device_id.clone(),
                                            (endpoint.clone(), std::time::Instant::now()),
                                        );
                                        let existing_endpoint = worker_gen
                                            .peers
                                            .read()
                                            .ok()
                                            .and_then(|peers| {
                                                peers
                                                    .ble_device_endpoints
                                                    .get(&device.device_id.to_ascii_uppercase())
                                                    .cloned()
                                            });
                                        if !should_keep_existing(existing_endpoint).await {
                                            if let Ok(mut peers) = worker_gen.peers.write() {
                                                peers
                                                    .ble_device_endpoints
                                                    .insert(device.device_id.to_ascii_uppercase(), endpoint.clone());
                                            }
                                        }
                                    } else if admitted && is_canonical_id {
                                        let has_fresh_fcc0 = latest_fcc0_endpoint
                                            .get(&device.device_id)
                                            .is_some_and(|(_, seen)| seen.elapsed() < std::time::Duration::from_secs(60));
                                        if !has_fresh_fcc0 {
                                            let existing_endpoint = worker_gen
                                                .peers
                                                .read()
                                                .ok()
                                                .and_then(|peers| {
                                                    peers
                                                        .ble_device_endpoints
                                                        .get(&device.device_id.to_ascii_uppercase())
                                                        .cloned()
                                                });
                                            if !should_keep_existing(existing_endpoint).await {
                                                if let Ok(mut peers) = worker_gen.peers.write() {
                                                    peers
                                                        .ble_device_endpoints
                                                        .insert(device.device_id.to_ascii_uppercase(), endpoint.clone());
                                                }
                                            }
                                        }
                                    } else if !admitted {
                                        let key = device.device_id.to_ascii_uppercase();
                                        if let Ok(mut peers) = worker_gen.peers.write() {
                                            if peers.ble_device_endpoints.get(&key).is_some_and(|existing| existing.peripheral_id == endpoint.peripheral_id) {
                                                peers.ble_device_endpoints.remove(&key);
                                            }
                                        }
                                        if latest_fcc0_endpoint.get(&device.device_id).is_some_and(|(existing, _)| existing.peripheral_id == endpoint.peripheral_id) {
                                            latest_fcc0_endpoint.remove(&device.device_id);
                                        }
                                    }
                                    // 广播端点是设备当前所在的直接证据（RPA/外设标识可能轮换）：已知条目
                                    // 过期时就地更新，否则周期兜底会反复拉取旧端点无法自愈。
                                    if admitted {
                                        if let Some(entry) = successful_ble_peers.lock().await.get_mut(&device.device_id) {
                                            entry.0 = endpoint.clone();
                                        }
                                    }
                                    tracing::debug!(
                                        device_id = %device.device_id,
                                        endpoint = %endpoint,
                                        is_fcc0 = adv.is_fcc0,
                                        "BLE 广播观测到的设备端点"
                                    );

                                    let mut keys = cached_keys.lock().await.clone();
                                    if keys.is_empty() && last_keys_reload.elapsed() > std::time::Duration::from_secs(10) {
                                        keys = load_keys();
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
                                        let fresh_keys = load_keys();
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
                                        Some(crate::services::clipboard::ble_coordination::InboundBleClipboard::InlineText {
                                            text,
                                            source_name,
                                            sequence_id,
                                        }) => {
                                            if !is_current() || runtime.account_session_generation() != observed_account_generation
                                                || !runtime.clipboard_sync_enabled() {
                                                continue;
                                            }
                                            // 来源身份由通过认证的密钥记录决定，不能用广播中的自报 ID 代替。
                                            let Some(peer) = gatt_auth::trusted_current_peer(&runtime, &source_name) else { continue; };
                                            if !peer.short_id.eq_ignore_ascii_case(&device.device_id) { continue; }
                                            let mut states = advertisement_states.lock();
                                            if states.observe(
                                                &device.device_id,
                                                AdvertisementIdentity::Inline(sequence_id, text.clone()),
                                                None,
                                                std::time::Instant::now(),
                                            ) {
                                                idle_ble_polls.reset(&device.device_id);
                                                pending_urgent.remove(&device.device_id.to_ascii_uppercase());
                                                remember_polled_clipboard(
                                                    &mut last_polled_text.lock(),
                                                    &device.device_id,
                                                    Some(i32::from(sequence_id)),
                                                    &text,
                                                );
                                                tracing::info!(text_len = text.len(), %source_name, is_fcc0 = adv.is_fcc0, "Decrypted and extracted inline clipboard text from BLE advertisement!");
                                                runtime.handle_xiaomi_clipboard_event(&sdk_stop, XiaomiInboundClipboardEvent {
                                                    kind: "text".to_string(),
                                                    text,
                                                    path: String::new(),
                                                    file_name: String::new(),
                                                    mime_type: "text/plain".to_string(),
                                                    sequence_id,
                                                    sequence_known: true,
                                                    source_device_id: device.device_id.clone(),
                                                    source_device_name: device.device_name.clone(),
                                                    source_device_type: crate::continuity::device_type::source_label(peer.credential.device_type).to_string(),
                                                    created_at_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64,
                                                });
                                            }
                                        }
                                        Some(crate::services::clipboard::ble_coordination::InboundBleClipboard::RequiresGattPull {
                                            source_name,
                                            sequence_id,
                                            item_id,
                                            mime_code,
                                        }) => {
                                            if !is_current() || runtime.account_session_generation() != observed_account_generation
                                                || !admitted || !gatt_auth::trusted_current_peer(&runtime, &source_name).is_some_and(|peer| peer.short_id.eq_ignore_ascii_case(&device.device_id)) {
                                                continue;
                                            }
                                            // WLAN 按设备和时间记录的成功不能证明这个序号已送达。
                                            let changed = advertisement_states.lock().observe(
                                                &device.device_id,
                                                AdvertisementIdentity::Long(sequence_id, item_id, mime_code),
                                                Some(AdvertisedPull {
                                                    target_endpoint: endpoint.clone(),
                                                    device_id: device.device_id.clone(),
                                                    device_name: device.device_name.clone(),
                                                    source_name,
                                                    sequence_id,
                                                    item_id,
                                                    mime_code,
                                                }),
                                                std::time::Instant::now(),
                                            );
                                            if changed && admission.can_connect(&runtime, &device.device_id, &endpoint) {
                                                idle_ble_polls.reset(&device.device_id);
                                                pending_urgent.insert(device.device_id.to_ascii_uppercase(), priority.enter());
                                            }
                                            spawn_advertised_clipboard_pull(
                                                Arc::clone(&runtime),
                                                Arc::clone(&worker_gen),
                                                Arc::clone(&adapter),
                                                &priority,
                                                &admission,
                                                &device.device_id,
                                                Arc::clone(&cached_keys),
                                                Arc::clone(&last_polled_text),
                                                Arc::clone(&advertisement_states),
                                                Arc::clone(&active_gatt_pulls),
                                                &mut pending_urgent,
                                                Arc::clone(&consecutive_ble_failures),
                                                poll_retry_tx.clone(),
                                                load_d2d_keys,
                                            );
                                        }
                                        outcome @ (Some(crate::services::clipboard::ble_coordination::InboundBleClipboard::UnrelatedTopics) | None) => {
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
                                            // FCC0 只描述协议格式，不能作为主动连接凭据。
                                            if !admitted {
                                                continue;
                                            }
                                            if !unrelated {
                                                advertisement_states
                                                    .lock()
                                                    .observe_opaque(&device.device_id, &signature);
                                            }
                                            let pull_endpoint = if let Some(working_endpoint) =
                                                successful_ble_peers.lock().await.get(&device.device_id).map(|(ep, _)| ep.clone())
                                                    .filter(|ep| admission.admitted_type(&runtime, &device.device_id, ep).is_some())
                                            {
                                                working_endpoint
                                            } else {
                                                let candidate_endpoint = latest_fcc0_endpoint
                                                    .get(&device.device_id)
                                                    .and_then(|(fcc0_ep, seen_at)| {
                                                        (now.duration_since(*seen_at)
                                                            < std::time::Duration::from_secs(60))
                                                        .then(|| fcc0_ep.clone())
                                                    })
                                                    .filter(|ep| admission.admitted_type(&runtime, &device.device_id, ep).is_some())
                                                    .unwrap_or_else(|| endpoint.clone());
                                                let is_dead = unconnectable_endpoints
                                                    .lock()
                                                    .await
                                                    .get(&candidate_endpoint.peripheral_id)
                                                    .is_some_and(|at| {
                                                        now.duration_since(*at)
                                                            < std::time::Duration::from_secs(15)
                                                    });
                                                if is_dead {
                                                    continue;
                                                }
                                                candidate_endpoint
                                            };
                                            if latest_pulls.observe(
                                                &device.device_id,
                                                pull_endpoint,
                                                &device.device_name,
                                                signature,
                                                now,
                                                periodic_pull_interval(
                                                    &runtime,
                                                    &worker_gen,
                                                    &device.device_id,
                                                    &consecutive_ble_failures,
                                                    &idle_ble_polls,
                                                ),
                                            ) {
                                                idle_ble_polls.reset(&device.device_id);
                                            }
                                        }
                                    }
                                }
                            }
                            Some(fetch) = native_fetch_rx.recv() => {
                                if !is_current() || fetch.sdk_generation != sdk_generation
                                    || fetch.account_generation != runtime.account_session_generation()
                                    || !runtime.cross_device_flow_enabled() || !runtime.clipboard_sync_enabled() {
                                    continue;
                                }
                                let pull = fetch.pull;
                                let device_id = pull.device_id.clone();
                                let alias_matches = worker_gen
                                    .peers
                                    .read()
                                    .ok()
                                    .and_then(|peers| {
                                        peers
                                            .sdk_peer_aliases
                                            .get(&device_id.to_ascii_uppercase())
                                            .copied()
                                    });
                                if !gatt_auth::trusted_current_peer(&runtime, &pull.source_name)
                                    .is_some_and(|peer| {
                                        peer.short_id.eq_ignore_ascii_case(&device_id)
                                            || alias_matches.is_some_and(|short| {
                                                peer.short_id
                                                    .eq_ignore_ascii_case(&short.to_string())
                                            })
                                    })
                                    || !admission.can_connect(&runtime, &device_id, &pull.target_endpoint) {
                                    continue;
                                }
                                let changed = advertisement_states.lock().observe(
                                    &device_id,
                                    AdvertisementIdentity::Long(pull.sequence_id, pull.item_id, pull.mime_code),
                                    Some(pull), std::time::Instant::now(),
                                );
                                if changed {
                                    idle_ble_polls.reset(&device_id);
                                    pending_urgent.insert(device_id.to_ascii_uppercase(), priority.enter());
                                }
                                spawn_advertised_clipboard_pull(
                                    Arc::clone(&runtime), Arc::clone(&worker_gen), Arc::clone(&adapter), &priority, &admission, &device_id,
                                    Arc::clone(&cached_keys), Arc::clone(&last_polled_text),
                                    Arc::clone(&advertisement_states), Arc::clone(&active_gatt_pulls),
                                    &mut pending_urgent, Arc::clone(&consecutive_ble_failures), poll_retry_tx.clone(), load_d2d_keys,
                                );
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
                                    let states = advertisement_states.lock();
                                    for key in states.entries.keys() {
                                        if !ids.iter().any(|id| id.eq_ignore_ascii_case(key)) {
                                            ids.push(key.to_string());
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
                                    let endpoint = successful_ble_peers.lock().await.get(device_id).map(|(ep, _)| ep.clone())
                                        .or_else(|| {
                                            advertisement_states
                                                .lock()
                                                .entries
                                                .get(&device_id.to_ascii_uppercase())?
                                                .pull
                                                .as_ref()
                                                .map(|pull| pull.target_endpoint.clone())
                                        });
                                    if !endpoint.as_ref().is_some_and(|ep| admission.can_connect(&runtime, device_id, ep)) {
                                        continue;
                                    }
                                    let key = device_id.to_ascii_uppercase();
                                    forced_info_sync.insert(key.clone());
                                    idle_ble_polls.reset(&key);
                                    // 已在途的拉取不受影响；清空同步时间仅影响下一次门控判定。
                                    last_device_info_sync.clear_last_sync(&key);
                                    // 忘记上次拉取时间并重排待办，强制拉取立即到期，
                                    // 而不是等 30/45 秒周期兜底。
                                    latest_pulls.forget_started(device_id);
                                    if let Some((endpoint, name)) = successful_ble_peers
                                        .lock()
                                        .await
                                        .get(device_id)
                                        .map(|(ep, name)| (ep.clone(), name.clone()))
                                    {
                                        latest_pulls.queue_periodic(
                                            device_id.clone(),
                                            endpoint,
                                            name,
                                            now,
                                            Duration::from_millis(120),
                                        );
                                    }
                                }
                                pull_tick.reset_immediately();
                            }
                            _ = pull_tick.tick() => {
                                if !is_current() {
                                    break;
                                }
                                // 广播可能停止，已知设备仍需周期拉取；在途的新广播也在此补拉。
                                let now = std::time::Instant::now();
                                admission.expire(&runtime, now);
                                if let Ok(mut peers) = worker_gen.peers.write() {
                                    peers
                                        .ble_device_endpoints
                                        .retain(|id, endpoint| admission.admitted_type(&runtime, id, endpoint).is_some());
                                }
                                latest_fcc0_endpoint.retain(|id, (endpoint, _)| admission.admitted_type(&runtime, id, endpoint).is_some());
                                let peers = {
                                    let mut peers = successful_ble_peers.lock().await;
                                    let mut revoked = Vec::new();
                                    peers.retain(|id, (ep, _)| {
                                        if admission.admitted_type(&runtime, id, ep).is_some() {
                                            true
                                        } else {
                                            revoked.push(id.clone());
                                            false
                                        }
                                    });
                                    if !revoked.is_empty() {
                                        let mut failures = consecutive_ble_failures.lock();
                                        let mut removed_any = false;
                                        if let Ok(mut gen_peers) = worker_gen.peers.write() {
                                            for id in &revoked {
                                                let upper = id.to_ascii_uppercase();
                                                removed_any |= gen_peers.ble_authenticated_devices.remove(&upper);
                                                removed_any |= gen_peers.ble_clipboard_peers.remove(&upper);
                                            }
                                        }
                                        for id in revoked {
                                            let upper = id.to_ascii_uppercase();
                                            failures.remove(&upper);
                                            idle_ble_polls.reset(&upper);
                                            latest_pulls.forget_device(&id);
                                        }
                                        drop(failures);
                                        if removed_any {
                                            runtime.changes.notify(crate::application_events::Domain::Device);
                                        }
                                    }
                                    peers.clone()
                                };
                                {
                                    let mut k = cached_keys.lock().await;
                                    if k.is_empty() {
                                        *k = load_keys();
                                    }
                                }
                                let advertised_ids: Vec<String> = {
                                    let states = advertisement_states.lock();
                                    pending_urgent.retain(|device_id, _| {
                                        states.entries.get(device_id).is_some_and(|state| {
                                            state.pull.as_ref().is_some_and(|pull| admission.can_connect(&runtime, device_id, &pull.target_endpoint))
                                                && now.saturating_duration_since(state.last_seen) < std::time::Duration::from_secs(600)
                                        })
                                    });
                                    states.entries.keys().cloned().collect()
                                };
                                for device_id in advertised_ids {
                                    spawn_advertised_clipboard_pull(
                                        Arc::clone(&runtime),
                                        Arc::clone(&worker_gen),
                                        Arc::clone(&adapter),
                                        &priority,
                                        &admission,
                                        &device_id,
                                        Arc::clone(&cached_keys),
                                        Arc::clone(&last_polled_text),
                                        Arc::clone(&advertisement_states),
                                        Arc::clone(&active_gatt_pulls),
                                        &mut pending_urgent,
                                        Arc::clone(&consecutive_ble_failures),
                                        poll_retry_tx.clone(),
                                        load_d2d_keys,
                                    );
                                }
                                for (device_id, (endpoint, name)) in peers {
                                    let periodic = periodic_pull_interval(
                                        &runtime,
                                        &worker_gen,
                                        &device_id,
                                        &consecutive_ble_failures,
                                        &idle_ble_polls,
                                    );
                                    latest_pulls.queue_periodic(
                                        device_id,
                                        endpoint,
                                        name,
                                        now,
                                        periodic,
                                    );
                                }
                                for device_id in latest_pulls.due(now, |id| {
                                    periodic_pull_interval(
                                        &runtime,
                                        &worker_gen,
                                        id,
                                        &consecutive_ble_failures,
                                        &idle_ble_polls,
                                    )
                                }) {
                                    let Some(pull) = latest_pulls.pending(&device_id) else {
                                        continue;
                                    };
                                    if admission.admitted_type(&runtime, &device_id, &pull.endpoint).is_none() {
                                        latest_pulls.forget_device(&device_id);
                                        continue;
                                    }
                                    if spawn_ble_clipboard_pull(
                                        Arc::clone(&runtime),
                                        Arc::clone(&worker_gen),
                                        Arc::clone(&adapter),
                                        &priority,
                                        &admission,
                                        &device_id,
                                        pull,
                                        now,
                                        Arc::clone(&cached_keys),
                                        Arc::clone(&last_polled_text),
                                        Arc::clone(&successful_ble_peers),
                                        Arc::clone(&unconnectable_endpoints),
                                        Arc::clone(&active_gatt_pulls),
                                        Arc::clone(&advertisement_states),
                                        Arc::clone(&learned_d2d_keys),
                                        Arc::clone(&consecutive_ble_failures),
                                        Arc::clone(&idle_ble_polls),
                                        Arc::clone(&last_device_info_sync),
                                        forced_info_sync.contains(&device_id.to_ascii_uppercase()),
                                        poll_retry_tx.clone(),
                                    ) {
                                        latest_pulls.started(&device_id, now);
                                        forced_info_sync.remove(&device_id.to_ascii_uppercase());
                                    }
                                }
                            }
                            // 上述所有分支均做了模式匹配；若缺少该兜底分支，服务关闭丢弃所有发送端时 `tokio::select!` 会 panic。
                            else => break,
                        }
                    }
                });
            });
        if let Err(error) = spawned {
            service_gen.ble_run_state.finish(generation);
            tracing::warn!(%error, "无法启动 BLE 业务观察线程");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn observe_long(states: &mut AdvertisementStates, sequence_id: u8, now: Instant) {
        use interconnect_core::driver_api::{BleAddressKind, BleEndpointScope};
        let target_endpoint = BleEndpointScope::default().issue(
            b"fixture-long-endpoint".to_vec(),
            None,
            BleAddressKind::Unknown,
        );
        states.observe(
            "phone",
            AdvertisementIdentity::Long(sequence_id, 0, 0xbd),
            Some(AdvertisedPull {
                target_endpoint,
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
        assert_eq!(
            states.finish_pull("phone", generation, start, PullOutcome::Empty),
            Some(false)
        );
        assert!(states
            .begin_pull("phone", start + Duration::from_secs(29))
            .is_none());
        let second = start + Duration::from_secs(30);
        assert!(states.begin_pull("phone", second).is_some());
        assert_eq!(
            states.finish_pull("phone", generation, second, PullOutcome::Empty),
            Some(false)
        );
        assert!(states
            .begin_pull("phone", start + Duration::from_secs(149))
            .is_none());
        let retry = start + Duration::from_secs(150);
        assert!(states.begin_pull("phone", retry).is_some());
        assert_eq!(
            states.finish_pull("phone", generation, retry, PullOutcome::Text("恢复")),
            Some(true)
        );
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
            assert_eq!(
                states.finish_pull("phone", generation, now, PullOutcome::Error),
                Some(false)
            );
            assert!(states
                .begin_pull("phone", now + Duration::from_secs(delay - 1))
                .is_none());
            now += Duration::from_secs(delay);
        }
        let (_, generation) = states.begin_pull("phone", now).unwrap();
        assert_eq!(
            states.finish_pull("phone", generation, now, PullOutcome::Empty),
            Some(false)
        );
        assert!(states
            .begin_pull("phone", now + Duration::from_secs(29))
            .is_none());
        assert!(states
            .begin_pull("phone", now + Duration::from_secs(30))
            .is_some());
    }

    #[test]
    fn reused_long_sequence_compares_content_without_replaying_old_value() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 7, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        assert_eq!(
            states.finish_pull("phone", generation, start, PullOutcome::Text("A")),
            Some(true)
        );
        assert!(states
            .begin_pull("phone", start + Duration::from_secs(119))
            .is_none());
        let t1 = start + Duration::from_secs(120);
        assert!(states.begin_pull("phone", t1).is_some());
        assert_eq!(
            states.finish_pull("phone", generation, t1, PullOutcome::Text("A")),
            Some(false)
        );
        let t2 = start + Duration::from_secs(240);
        assert!(states.begin_pull("phone", t2).is_some());
        assert_eq!(
            states.finish_pull("phone", generation, t2, PullOutcome::Text("B")),
            Some(true)
        );
        observe_long(&mut states, 8, t2);
        let (_, next) = states.begin_pull("phone", t2).unwrap();
        assert_eq!(
            states.finish_pull("phone", next, t2, PullOutcome::Text("A")),
            Some(true)
        );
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
        assert!(states
            .begin_pull("phone", retry + Duration::from_secs(1))
            .is_none());
    }

    #[test]
    fn wrapped_sequence_and_in_flight_failure_do_not_poison_new_event() {
        let now = Instant::now();
        let active = Arc::new(LatchMutex::new(HashSet::new()));
        let slot = PullSlot::acquire(&active, "phone").unwrap();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 127, now);
        let (_, old) = states.begin_pull("phone", now).unwrap();
        observe_long(&mut states, 0, now);
        observe_long(&mut states, 127, now);
        assert!(PullSlot::acquire(&active, "PHONE").is_none());
        assert_eq!(
            states.finish_pull("phone", old, now, PullOutcome::Empty),
            None
        );
        assert_eq!(
            states.finish_pull("phone", old, now, PullOutcome::Text("旧值")),
            None
        );
        drop(slot);
        let _new_slot = PullSlot::acquire(&active, "PHONE").unwrap();
        let (_, new) = states.begin_pull("phone", now).unwrap();
        assert_ne!(old, new);
        assert_eq!(
            states.finish_pull("phone", new, now, PullOutcome::Text("新值")),
            Some(true)
        );
    }

    #[test]
    fn unseen_advertisement_expires_and_can_be_observed_again() {
        let start = Instant::now();
        let mut states = AdvertisementStates::default();
        observe_long(&mut states, 1, start);
        let (_, generation) = states.begin_pull("phone", start).unwrap();
        assert_eq!(
            states.finish_pull("phone", generation, start, PullOutcome::Text("A")),
            Some(true)
        );
        let old = states.generation("phone");
        let expired = start + Duration::from_secs(600);
        assert!(states.begin_pull("phone", expired).is_none());
        observe_long(&mut states, 1, expired);
        assert_ne!(states.generation("phone"), old);
        let (_, new) = states.begin_pull("phone", expired).unwrap();
        assert_eq!(
            states.finish_pull("phone", new, expired, PullOutcome::Text("A")),
            Some(false)
        );
        assert_eq!(
            states.finish_pull("phone", generation, expired, PullOutcome::Empty),
            None
        );
    }

    #[test]
    fn changed_signature_is_queued_before_throttle_and_invalidates_old_poll() {
        let start = Instant::now();
        let previous = (vec![1], start);
        let changed = [2];
        assert!(should_queue_latest(
            Some(&previous),
            &changed,
            start,
            Duration::from_secs(45)
        ));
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
        assert!(remember_polled_clipboard(&mut last, "phone", None, "A"));
        assert!(!remember_polled_clipboard(&mut last, "PHONE", None, "A"));
        assert!(remember_polled_clipboard(&mut last, "other", None, "A"));
        assert!(remember_polled_clipboard(&mut last, "phone", None, "B"));
        assert!(remember_polled_clipboard(&mut last, "phone", None, "A"));
    }
}
