//! 显式绑定到 [`Runtime`] 的一键手机个人热点（`LyraAccountApService`）双路编排（WLAN KCP + BLE GATT）
//! 与本机手动或自动连接热点 Wi-Fi 的调度。

use super::ble_credentials::BleBusinessCredentials;
use super::ServiceGeneration;
use crate::host::device_profile::Business;
use crate::application_events::Domain;
use crate::host::logging::{FallbackRoute, Reason, Stage, Timer, Trace};
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::runtime::{CommandError, CommandResult, Runtime};
use crate::services::hotspot::remote_state::{
    format_route_failure_message, BleHotspotAttempt, HotspotAction, HotspotToken,
};
use crate::services::hotspot::HotspotPhase;
use interconnect_core::driver_api::network::{WifiJoinRequest, WifiSecurity};
use interconnect_core::sdk::protocol::session::identity::IdentityStores;
use interconnect_core::sdk::MediumKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod restore;
#[cfg(test)]
mod tests;
#[cfg(target_os = "macos")]
pub(in crate::runtime) use restore::HotspotReturn;

struct BleHotspotSessionGuard {
    generation: Arc<ServiceGeneration>,
    device_id_upper: String,
    attempt: Arc<BleHotspotAttempt>,
}

impl Drop for BleHotspotSessionGuard {
    fn drop(&mut self) {
        self.generation.sessions.with(|sessions| {
            if sessions
                .ble_hotspot_sessions
                .get(&self.device_id_upper)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.attempt))
            {
                sessions.ble_hotspot_sessions.remove(&self.device_id_upper);
            }
        });
    }
}

struct HotspotWifiTaskGuard {
    generation: Arc<ServiceGeneration>,
    device_id_upper: String,
    cancel: Arc<AtomicBool>,
}

impl Drop for HotspotWifiTaskGuard {
    fn drop(&mut self) {
        self.generation.sessions.with(|sessions| {
            if sessions
                .hotspot_wifi_tasks
                .get(&self.device_id_upper)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.cancel))
            {
                sessions.hotspot_wifi_tasks.remove(&self.device_id_upper);
            }
        });
    }
}

impl Runtime {
    /// 取消指定设备在途的系统 Wi-Fi 自动连接任务。
    pub(in crate::runtime) fn cancel_hotspot_wifi_task(&self, device_id: &str) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(device_id);
        if let Some(generation) = self.transport.current_generation() {
            if let Some(flag) = generation
                .sessions
                .with(|sessions| sessions.hotspot_wifi_tasks.remove(&key))
            {
                flag.store(true, Ordering::Release);
            }
        }
    }

    fn try_queue_hotspot_wlan(
        self: &Arc<Self>,
        payload: Vec<u8>,
        trust: u32,
        token: &HotspotToken,
    ) -> bool {
        let Ok(_account) = self.account.credential_update.lock() else {
            return false;
        };
        let Ok(mut slot) = self.transport.xiaomi_inbound.lock() else {
            return false;
        };
        self.inbound_service_is_running(&mut slot)
            && self.queue_hotspot_wlan(payload, trust, token)
    }

    /// 首次请求由账号事务保护，业务线程重试由原代次的停止令牌保护。
    /// 已认证的短标识绑定到本次操作，重试时不重新解析可能已被其他设备占用的发现别名。
    fn queue_hotspot_wlan(&self, payload: Vec<u8>, trust: u32, token: &HotspotToken) -> bool {
        if !self.plugin_host.hotspot.is_operation_current(token) {
            return false;
        }
        let Some(routes) = self.business_engine(Business::Hotspot).and_then(|engine| engine.routing_handle()) else {
            return false;
        };
        let Some(peer) = routes.resolve_peer(&token.peer).map(|p| p.short_id) else {
            return false;
        };
        if !peer.to_string().eq_ignore_ascii_case(&token.peer) {
            return false;
        }
        let service_name = self
            .plugin_host
            .hotspot
            .resolve_peer_service(&token.peer, &token.target);
        match routes.send_or_open_with_receipt(peer, &service_name, payload, Some(trust)) {
            Ok((sender, receipt)) => {
                self.plugin_host
                    .hotspot
                    .bind_wlan_delivery(token, sender.lease_id(), receipt, trust)
            }
            Err(_) => {
                tracing::warn!(
                    target = %token.target,
                    %service_name,
                    trust,
                    "SDK 热点 WLAN 通道未接受出站指令"
                );
                false
            }
        }
    }

    /// 发起开启手机个人热点：优先走已认证 WLAN KCP 路由（附带交付凭据追踪），不可用或失败时自动回退 BLE GATT。
    pub(in crate::runtime) fn send_xiaomi_hotspot_open(
        self: &Arc<Self>,
        target_device_id: &str,
        auto_type: u8,
        frequency_band: u8,
    ) -> CommandResult<usize> {
        let dev_id_upper = crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        if dev_id_upper.is_empty() {
            return Err(CommandError::new("invalid_device_id", "设备 ID 不能为空"));
        }
        self.cancel_hotspot_wifi_task(&dev_id_upper);

        let engine = self.business_engine(Business::Hotspot)
            .ok_or_else(|| CommandError::new("device_offline", "热点共享身份未就绪"))?;
        let peer = self.resolve_business_peer(Business::Hotspot, &dev_id_upper);
        let peer_key = peer
            .map(|id| id.to_string())
            .unwrap_or_else(|| dev_id_upper.clone());
        let kcp_route_available = peer.is_some_and(|id| {
            engine
                .snapshot()
                .message_center_peers
                .iter()
                .any(|entry| entry.peer.short_id == id && entry.medium == MediumKind::Wlan)
        });
        let ble_route_available = self.owns_business(Business::Hotspot)
            && self.admitted_ble_route_endpoint(&dev_id_upper).is_some()
            && self.ble_central().is_some()
            && self.engine.stop_token().is_some();

        let (token, payload) = self.plugin_host.hotspot.begin_open(
            &dev_id_upper,
            &peer_key,
            auto_type,
            frequency_band,
        );

        if !kcp_route_available && !ble_route_available {
            let msg = "设备当前离线，未找到可用的 WLAN 或蓝牙连接";
            self.plugin_host.hotspot.mark_open_failed(&token, None, msg);
            return Err(CommandError::new("hotspot_route_unavailable", msg));
        }

        if kcp_route_available
            && self.try_queue_hotspot_wlan(payload.clone(), 0x30, &token)
        {
            self.wake_business_loop();
            tracing::info!(%dev_id_upper, "已通过实时 WLAN KCP 路由入队开启手机个人热点请求");
            return Ok(1);
        }

        if ble_route_available {
            if kcp_route_available {
                token.trace.run(|| Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable));
            }
            return self
                .spawn_hotspot_ble(&dev_id_upper, true, payload, token)
                .map(|_| 1)
                .map_err(|err| CommandError::new("hotspot_ble_failed", err));
        }

        let msg = "WLAN 热点通道未能入队，且未找到可用的蓝牙连接";
        self.plugin_host.hotspot.mark_open_failed(&token, None, msg);
        Err(CommandError::new("hotspot_route_unavailable", msg))
    }

    /// 发起关闭手机个人热点：取消自动连网，优先唤醒在途 BLE 会话或通过 WLAN/BLE 发送关闭帧，并确保状态干净归位。
    pub(in crate::runtime) fn send_xiaomi_hotspot_close(
        self: &Arc<Self>,
        target_device_id: &str,
    ) -> CommandResult<usize> {
        let dev_id_upper = crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        if dev_id_upper.is_empty() {
            return Err(CommandError::new("invalid_device_id", "设备 ID 不能为空"));
        }
        self.cancel_hotspot_wifi_task(&dev_id_upper);

        let engine = self.business_engine(Business::Hotspot)
            .ok_or_else(|| CommandError::new("device_offline", "热点共享身份未就绪"))?;
        let peer = self.resolve_business_peer(Business::Hotspot, &dev_id_upper);
        let peer_key = peer
            .map(|id| id.to_string())
            .unwrap_or_else(|| dev_id_upper.clone());
        let (token, payload, need_remote_close) =
            self.plugin_host.hotspot.begin_close(&dev_id_upper, &peer_key);
        #[cfg(target_os = "macos")]
        self.prepare_hotspot_return(&token);

        let active_ble = self
            .transport
            .current_generation()
            .and_then(|generation| {
                generation.sessions.with(|sessions| {
                    sessions.ble_hotspot_sessions.get(&dev_id_upper).cloned()
                })
            });
        if active_ble.is_some_and(|attempt| attempt.request_close(token.clone())) {
            tracing::info!(%dev_id_upper, "已唤醒在途 BLE 热点会话发送关闭请求");
            return Ok(1);
        }

        if !need_remote_close {
            self.plugin_host.hotspot.mark_close_finished(&token);
            return Ok(0);
        }

        let kcp_route_available = peer.is_some_and(|id| {
            engine
                .snapshot()
                .message_center_peers
                .iter()
                .any(|entry| entry.peer.short_id == id && entry.medium == MediumKind::Wlan)
        });
        if kcp_route_available
            && self.try_queue_hotspot_wlan(payload.clone(), 0x30, &token)
        {
            self.wake_business_loop();
            tracing::info!(%dev_id_upper, "已通过实时 WLAN KCP 路由发送关闭手机个人热点请求");
            return Ok(1);
        }

        let ble_route_available = self.owns_business(Business::Hotspot)
            && self.admitted_ble_route_endpoint(&dev_id_upper).is_some()
            && self.ble_central().is_some()
            && self.engine.stop_token().is_some();
        if ble_route_available {
            if kcp_route_available {
                token.trace.run(|| Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable));
            }
            if self.spawn_hotspot_ble(&dev_id_upper, false, payload, token.clone()).is_ok() {
                return Ok(1);
            }
        }

        // 无可用远端链路时直接收口本地状态，避免界面永久停留在 Closing。
        self.plugin_host.hotspot.mark_close_finished(&token);
        Ok(0)
    }

    /// MacBook 只请求手机开启热点，保留返回的连接参数供用户点击“连接 Wi-Fi”。
    pub(in crate::runtime) fn automatic_hotspot_actions(&self) -> (Vec<HotspotAction>, bool) {
        let (mut actions, changed) = self.plugin_host.hotspot.reconcile();
        if !actions.is_empty() && (!self.owns_business(Business::Hotspot)
            || self.device_mode() == crate::host::device_profile::DeviceMode::MacBook) {
            actions.retain(|action| !matches!(action, HotspotAction::AutoConnectWifi { .. }));
        }
        (actions, changed)
    }

    /// 定期对账热点交付凭据、信任等级降级、BLE 回退以及收到 `OpenSuccess` 后的连网动作。
    pub(in crate::runtime) fn reconcile_hotspot(self: &Arc<Self>, generation: &ServiceGeneration) {
        if generation.stop.is_stopped() {
            return;
        }
        let (actions, changed) = self.automatic_hotspot_actions();
        for action in actions {
            if generation.stop.is_stopped() {
                return;
            }
            match action {
                HotspotAction::RetryWlan {
                    token,
                    target,
                    peer: _,
                    payload,
                    trust,
                } => {
                    token.trace.run(|| tracing::info!(%target, trust, "WLAN 热点路由信任等级降级重试"));
                    // 切换身份时调用方持有账号锁和入站服务锁等待本线程退出。
                    // 重试仅向当前代次的 SDK 邮箱提交，绝不能反向等待这两把锁。
                    let Ok(queued) = generation.stop.with_running(|| {
                        Ok(self.queue_hotspot_wlan(payload.clone(), trust, &token))
                    }) else { return };
                    if !queued && !generation.stop.is_stopped() {
                        token.trace.run(|| Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable));
                        if let Err(err) = self.spawn_hotspot_ble(&target, true, payload, token.clone()) {
                            let (status, detail) =
                                self.plugin_host.hotspot.last_route_failure(&token);
                            let message = if status.is_some() {
                                format_route_failure_message(status, detail.as_deref())
                            } else {
                                err
                            };
                            self.plugin_host
                                .hotspot
                                .mark_open_failed(&token, status, message);
                        }
                    }
                }
                HotspotAction::FallbackBle {
                    token,
                    target,
                    open,
                    payload,
                } => {
                    token.trace.run(|| {
                        Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable);
                        tracing::info!(%target, open, "WLAN 热点未投递或被拒绝，自动回退 BLE GATT");
                    });
                    if let Err(err) = self.spawn_hotspot_ble(&target, open, payload, token.clone()) {
                        if open {
                            let (status, detail) =
                                self.plugin_host.hotspot.last_route_failure(&token);
                            let message = if status.is_some() {
                                format_route_failure_message(status, detail.as_deref())
                            } else {
                                err
                            };
                            self.plugin_host
                                .hotspot
                                .mark_open_failed(&token, status, message);
                        } else {
                            self.plugin_host.hotspot.mark_close_finished(&token);
                        }
                    }
                }
                HotspotAction::AutoConnectWifi {
                    trace,
                    target,
                    token_id,
                    ssid,
                    password,
                    encrypt_type,
                } => {
                    trace.run(|| self.spawn_hotspot_wifi_connect(
                        target,
                        token_id,
                        ssid,
                        password,
                        encrypt_type,
                    ));
                }
            }
        }
        #[cfg(target_os = "macos")]
        self.reconcile_hotspot_return();
        if changed {
            self.changes.notify(Domain::Hotspot);
        }
    }

    fn spawn_hotspot_ble(
        self: &Arc<Self>,
        target_device_id: &str,
        is_open: bool,
        payload: Vec<u8>,
        token: HotspotToken,
    ) -> Result<(), String> {
        if !self.owns_business(Business::Hotspot) {
            return Err("副身份仅通过局域网控制手机热点".into());
        }
        let dev_id_upper = crate::continuity::netbus::peer::canonical_peer_key(target_device_id);
        if !self.plugin_host.hotspot.is_operation_current(&token) {
            return Ok(());
        }
        let ble_endpoint = self.admitted_ble_route_endpoint(&dev_id_upper);
        let adapter = self.ble_central();
        let stop = self.engine.stop_token();
        let generation = self.transport.current_generation();
        let (Some(endpoint), Some(adapter), Some(stop), Some(generation)) =
            (ble_endpoint, adapter, stop, generation)
        else {
            return Err("未找到可用的蓝牙连接，无法通过蓝牙发送热点指令".to_owned());
        };
        self.plugin_host.hotspot.mark_ble_attempt(&token);

        let runtime = Arc::clone(self);
        let account_generation = self.account_session_generation();
        let attempt = Arc::new(BleHotspotAttempt::new(
            self.plugin_host.hotspot.clone(),
            token.clone(),
            is_open,
        ));
        if is_open {
            generation.sessions.with(|sessions| {
                sessions
                    .ble_hotspot_sessions
                    .insert(dev_id_upper.clone(), attempt.clone());
            });
        }
        let worker_attempt = attempt.clone();
        let worker_generation = Arc::clone(&generation);
        let thread_dev_id = dev_id_upper.clone();
        let initial_service = self
            .plugin_host
            .hotspot
            .resolve_peer_service(&token.peer, &dev_id_upper);
        let trace = token.trace;
        let spawned = std::thread::Builder::new()
            .name("xiaomi-ble-hotspot".into())
            .spawn(move || trace.run(|| {
                let timer = Timer::start(Stage::Ble);
                let dev_id_upper = thread_dev_id;
                let _session_guard = is_open.then(|| BleHotspotSessionGuard {
                    generation: Arc::clone(&worker_generation),
                    device_id_upper: dev_id_upper.clone(),
                    attempt: worker_attempt.clone(),
                });
                tracing::info!(
                    %endpoint,
                    %dev_id_upper,
                    is_open,
                    service = %initial_service,
                    "启动 BLE GATT 手机热点控制任务"
                );
                let data_dir = runtime.identity_data_dir();
                let peer_did = runtime.current_credential().and_then(|account| {
                    super::devices::peer_did_for_short_id_in_account(
                        &data_dir,
                        &dev_id_upper,
                        &account.user_id,
                    )
                });
                let BleBusinessCredentials {
                    d2d_keys,
                    peer_key_index,
                    identity,
                    local_cred,
                    local_device_info,
                } = runtime.prepare_ble_credentials(Some(&dev_id_upper), peer_did.as_deref());
                let persist_identity = identity.clone();
                let dev_name = runtime.device_name();
                let route_runtime = Arc::clone(&runtime);
                let route_id = dev_id_upper.clone();
                let transport_attempt = worker_attempt.clone();
                let route_stop = stop.clone();
                let endpoint_for_cmd = endpoint.clone();
                let res = crate::host::async_rt::block_on(async move {
                    let can_connect = || {
                        !route_stop.is_stopped()
                            && transport_attempt.may_connect()
                            && route_runtime.account_session_generation() == account_generation
                            && route_runtime.is_ble_endpoint_admitted(&route_id, &endpoint_for_cmd)
                    };
                    crate::services::hotspot::ble_gatt::HotspotGattSession::send_hotspot_command(
                        adapter,
                        endpoint_for_cmd.clone(),
                        route_runtime.local_ble_short_id(),
                        &dev_name,
                        initial_service,
                        payload,
                        is_open,
                        transport_attempt.clone(),
                        d2d_keys,
                        peer_key_index,
                        local_cred,
                        identity,
                        local_device_info,
                        &can_connect,
                        &route_runtime.p2p_policy,
                    )
                    .await
                });
                if stop.is_stopped() || runtime.account_session_generation() != account_generation {
                    timer.finish(Some(Reason::Cancelled));
                    return;
                }
                timer.finish(res.is_err().then_some(Reason::Unavailable));
                worker_attempt.finish(res.as_ref().err().map(|e| e.to_string()));
                match res {
                    Ok(learned_auth) => {
                        tracing::info!(%endpoint, %dev_id_upper, is_open, "BLE GATT 手机热点任务完成");
                        if let (Some(learned), Some(id)) =
                            (learned_auth.as_ref(), persist_identity.as_ref())
                        {
                            if let Err(error) = IdentityStores::load_for_generation(
                                BootstrapPaths::for_data_dir(&data_dir),
                                id,
                                stop.clone(),
                            )
                            .and_then(|mut stores| {
                                stores.record_device_auth(
                                    id,
                                    &learned.verified_peer,
                                    learned.local_key_index,
                                    learned.peer_key_index,
                                    learned.session_key,
                                )
                            }) {
                                tracing::warn!(%error, %dev_id_upper, "持久化 BLE 热点冷设备信任与 D2D 密钥失败");
                            }
                        }
                        let _ = stop.with_running(|| {
                            anyhow::ensure!(
                                runtime.account_session_generation() == account_generation,
                                "热点任务所属账号代次已撤销"
                            );
                            let mut peers = worker_generation.peers.write()?;
                            peers.ble_authenticated_devices.insert(dev_id_upper.clone());
                            if let Some(learned) = learned_auth {
                                peers
                                    .ble_learned_d2d
                                    .insert(dev_id_upper, (learned.session_key, learned.peer_key_index));
                            }
                            Ok(())
                        });
                        // 若本次收到 OpenSuccess，立即触发一次对账以便无需等待 100ms 轮询就开始自动连网。
                        runtime.reconcile_hotspot(&worker_generation);
                    }
                    Err(err) => {
                        tracing::warn!(%endpoint, %dev_id_upper, ?err, "BLE GATT 手机热点任务失败");
                    }
                }
            }));
        if let Err(err) = spawned {
            generation.sessions.with(|sessions| {
                if sessions
                    .ble_hotspot_sessions
                    .get(&dev_id_upper)
                    .is_some_and(|current| Arc::ptr_eq(current, &attempt))
                {
                    sessions.ble_hotspot_sessions.remove(&dev_id_upper);
                }
            });
            return Err(format!("无法启动蓝牙热点后台任务：{err}"));
        }
        Ok(())
    }

    /// 手动触发连接指定设备当前已开启的手机个人热点 Wi-Fi。
    pub(crate) fn connect_hotspot_wifi(self: &Arc<Self>, device_id: &str) -> CommandResult<()> {
        let Some((target, token_id, ssid, password, encrypt_type)) = self
            .plugin_host
            .hotspot
            .current_active_wifi_target(device_id)
        else {
            let phase = self
                .plugin_host
                .hotspot
                .device_state(device_id)
                .map(|s| s.phase);
            if phase != Some(HotspotPhase::Active) {
                return Err(CommandError::new(
                    "hotspot_not_active",
                    "手机个人热点尚未开启，无法连接 Wi-Fi",
                ));
            }
            return Err(CommandError::new(
                "hotspot_missing_ssid",
                "手机热点尚未返回可用 SSID",
            ));
        };
        self.spawn_hotspot_wifi_connect(target, token_id, ssid, password, encrypt_type);
        Ok(())
    }

    fn spawn_hotspot_wifi_connect(
        self: &Arc<Self>,
        target_device_id: String,
        token_id: u64,
        ssid: String,
        password: String,
        encrypt_type: Option<u8>,
    ) {
        let dev_id_upper = crate::continuity::netbus::peer::canonical_peer_key(&target_device_id);
        if !self
            .plugin_host
            .hotspot
            .mark_wifi_connecting(&dev_id_upper, token_id)
        {
            return;
        }
        let Some(generation) = self.transport.current_generation() else {
            self.plugin_host.hotspot.mark_wifi_failed(
                &dev_id_upper,
                token_id,
                "互联服务未运行，无法连接手机个人热点 Wi-Fi".to_string(),
            );
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(previous) = generation.sessions.with(|sessions| {
            sessions
                .hotspot_wifi_tasks
                .insert(dev_id_upper.clone(), cancel.clone())
        }) {
            previous.store(true, Ordering::Release);
        }
        let runtime = Arc::clone(self);
        let account_generation = self.account_session_generation();
        let stop = Some(generation.stop.clone());
        let security = WifiSecurity::from_hotspot_encrypt_type(encrypt_type, &password);
        let request = WifiJoinRequest::new(ssid.clone(), password, security);
        let worker_cancel = cancel.clone();
        let worker_dev_id = dev_id_upper.clone();
        let worker_generation = Arc::clone(&generation);
        let spawned = std::thread::Builder::new()
            .name("xiaomi-hotspot-wifi".into())
            .spawn(Trace::inherit(move || {
                let _guard = HotspotWifiTaskGuard {
                    generation: Arc::clone(&worker_generation),
                    device_id_upper: worker_dev_id.clone(),
                    cancel: worker_cancel.clone(),
                };
                let is_cancelled = || {
                    worker_cancel.load(Ordering::Acquire)
                        || runtime.is_closed()
                        || stop.as_ref().is_some_and(|s| s.is_stopped())
                        || runtime.account_session_generation() != account_generation
                        || !runtime
                            .plugin_host
                            .hotspot
                            .is_wifi_connect_still_valid(&worker_dev_id, token_id)
                };
                #[cfg(target_os = "macos")]
                let previous = crate::platform::net_interfaces::WifiReturnPath::capture(&request.ssid);
                tracing::info!("开始连接手机个人热点 Wi-Fi");
                let timer = Timer::start(Stage::Connect);
                let result = crate::platform::net_interfaces::connect_wifi_network(
                    &request,
                    &is_cancelled,
                );
                if is_cancelled() {
                    timer.finish(Some(Reason::Cancelled));
                    return;
                }
                timer.finish(result.is_err().then_some(Reason::Unavailable));
                match result {
                    Ok(()) => {
                        #[cfg(target_os = "macos")]
                        if let Some(path) = previous {
                            runtime.transport.hotspot_return.with(|slot| {
                                if !is_cancelled() {
                                    *slot = Some(HotspotReturn::new(worker_dev_id.clone(), path));
                                }
                            });
                        }
                        tracing::info!("已连接手机个人热点 Wi-Fi");
                        runtime
                            .plugin_host
                            .hotspot
                            .mark_wifi_connected(&worker_dev_id, token_id, &request.ssid);
                    }
                    Err(err) => {
                        tracing::warn!("连接手机个人热点 Wi-Fi 失败");
                        runtime
                            .plugin_host
                            .hotspot
                            .mark_wifi_failed(&worker_dev_id, token_id, err.to_string());
                    }
                }
            }));
        if let Err(err) = spawned {
            generation.sessions.with(|sessions| {
                if sessions
                    .hotspot_wifi_tasks
                    .get(&dev_id_upper)
                    .is_some_and(|current| Arc::ptr_eq(current, &cancel))
                {
                    sessions.hotspot_wifi_tasks.remove(&dev_id_upper);
                }
            });
            self.plugin_host.hotspot.mark_wifi_failed(
                &dev_id_upper,
                token_id,
                format!("无法启动自动连网线程：{err}"),
            );
        }
    }
}
