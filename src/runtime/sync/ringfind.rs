//! 显式绑定到 [`Runtime`] 的出站查找响铃（RingFind，`com.milink.service:shared_channel`）路由（WLAN KCP + BLE GATT）。

use super::ble_credentials::BleBusinessCredentials;
use super::ServiceGeneration;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::runtime::Runtime;
use crate::host::device_profile::Business;
use crate::host::logging::{FallbackRoute, Reason, Stage, Timer};
use interconnect_core::sdk::protocol::session::identity::IdentityStores;
use crate::services::ringfind::remote_state::{BleRingAttempt, RemoteRingPhase, RingToken};
use std::sync::Arc;

struct BleRingfindSessionGuard {
    generation: Arc<ServiceGeneration>,
    device_id_upper: String,
    attempt: Arc<BleRingAttempt>,
}

impl Drop for BleRingfindSessionGuard {
    fn drop(&mut self) {
        self.generation.sessions.with(|sessions| {
            if sessions
                .ble_ringfind_sessions
                .get(&self.device_id_upper)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.attempt))
            {
                sessions.ble_ringfind_sessions.remove(&self.device_id_upper);
            }
        });
    }
}
impl Runtime {
    pub(crate) fn send_xiaomi_ringfind(self: &Arc<Self>, target_device_id: &str, start: bool) {
        let dev_id_upper = target_device_id.trim().to_ascii_uppercase();
        if dev_id_upper.is_empty() { return; }
        let ring = self.plugin_host.ringfind.impl_handle();
        let peer = self.resolve_business_peer(Business::Ring, target_device_id);
        let token = ring.begin_remote(&dev_id_upper, &peer.map(|id| id.to_string()).unwrap_or_else(|| dev_id_upper.clone()), start);
        if self.owns_business(Business::Ring) && self.device_mode() == crate::host::device_profile::DeviceMode::MacBook {
            self.send_cloud_ring(dev_id_upper, token, start);
            return;
        }
        if !start {
            let active_ble = self
                .transport
                .current_generation()
                .and_then(|generation| {
                    generation.sessions.with(|sessions| {
                        sessions.ble_ringfind_sessions.get(&dev_id_upper).cloned()
                    })
                });
            if active_ble.is_some_and(|attempt| attempt.request_stop(token.clone())) {
                return;
            }
        }
        let Some(engine) = self.business_engine(Business::Ring) else {
            ring.remote_failure(&token, RemoteRingPhase::Failed, "响铃身份未就绪");
            return;
        };
        let kcp_route_available = peer.is_some_and(|id| engine.snapshot().message_center_peers.iter()
            .any(|entry| entry.peer.short_id == id && entry.medium == interconnect_core::sdk::MediumKind::Wlan));
        let mut sent_to_kcp = false;
        if kcp_route_available {
            // 账号切换先停总线再替换凭据，构造和入队须处于同一个宿主账号上下文。
            if let (Ok(_account), Ok(mut slot)) = (
                self.account.credential_update.lock(),
                self.transport.xiaomi_inbound.lock(),
            ) {
                if ring.remote_is_current(&token) && self.inbound_service_is_running(&mut slot) {
                    if let (Some(credential), Some(peer), Some(routes)) = (
                        self.current_credential(),
                        self.resolve_business_peer(Business::Ring, target_device_id),
                        engine.routing_handle(),
                    ) {
                        let payload = crate::services::ringfind::packet::shared_command(
                            &credential.user_id, &self.business_device_name(Business::Ring).unwrap_or_default(),
                            crate::host::clock::unix_ms().to_string(), start,
                        );
                        // 直接确认 SDK 邮箱是否接收指令，宿主事件总线入队成功不代表真实路由可用。
                        sent_to_kcp = match ring.queue_remote_delivery(&token, || Ok(routes.send_or_open_with_receipt(
                            peer, "com.milink.service:shared_channel", payload, Some(0x30),
                        )?)) {
                            Ok(accepted) => accepted,
                            Err(_) => {
                                tracing::warn!("SDK 响铃通道未接受出站指令");
                                false
                            }
                        };
                    }
                }
            }
        }

        // 邮箱接收后由该具体租约承担交付责任，不能因为设备快照变化而重复走 BLE。
        if sent_to_kcp {
            self.wake_business_loop();
            tracing::info!(%dev_id_upper, "Queued RingFind command over live WLAN KCP session");
            return;
        }
        self.wake_business_loop();
        if kcp_route_available {
            token.trace.run(|| Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable));
            tracing::warn!(
                %dev_id_upper,
                "RingFind WLAN command not queued; trying BLE"
            );
        }
        self.send_xiaomi_ringfind_ble(target_device_id, start, token);
    }

    /// 每个设备独立读取交付、确认及超时状态；事件丢失也能完成回退。
    pub(in crate::runtime) fn reconcile_ringfind(self: &Arc<Self>) {
        let (fallbacks, changed) = self.plugin_host.ringfind.impl_handle().reconcile_remote();
        for (token, target, start) in fallbacks {
            token.trace.run(|| {
                Timer::fallback(FallbackRoute::WlanToBle, Reason::Unavailable);
                self.send_xiaomi_ringfind_ble(&target, start, token);
            });
        }
        if changed { self.changes.notify(crate::application_events::Domain::Ring); }
    }

    /// 显式经 BLE GATT 共享通道发送开始/停止响铃指令（供无 WLAN 路由或 WLAN 子路由失败回退调用）。
    fn send_xiaomi_ringfind_ble(self: &Arc<Self>, target_device_id: &str, start: bool, token: RingToken) {
        if !self.owns_business(Business::Ring) {
            self.plugin_host.ringfind.impl_handle().remote_failure(
                &token, RemoteRingPhase::Failed, "副身份未建立可用的局域网响铃连接");
            return;
        }
        let dev_id_upper = target_device_id.trim().to_ascii_uppercase();
        let ring = self.plugin_host.ringfind.impl_handle();
        if !ring.remote_is_current(&token) { return; }
        if !start {
            // 若本次响铃会话仍在同一连接上保活等待，直接唤醒它发送 StopRing，避免重连竞争 BLE。
            if let Some(attempt) = self
                .transport
                .current_generation()
                .and_then(|generation| {
                    generation.sessions.with(|sessions| {
                        sessions.ble_ringfind_sessions.get(&dev_id_upper).cloned()
                    })
                })
            {
                tracing::info!(%dev_id_upper, "Waking active BLE RingFind session to send StopRing");
                if attempt.request_stop(token.clone()) { return; }
            }
        }
        let ble_endpoint = self.admitted_ble_route_endpoint(&dev_id_upper);
        let adapter = self.ble_central();
        let has_adapter = adapter.is_some();
        if let (Some(endpoint), Some(adapter), Some(stop), Some(generation)) = (
            ble_endpoint.clone(),
            adapter,
            self.engine.stop_token(),
            self.transport.current_generation(),
        ) {
            let runtime = Arc::clone(self);
            let account_generation = self.account_session_generation();
            let attempt = Arc::new(BleRingAttempt::new(ring.clone(), token.clone(), start));
            if start {
                generation.sessions.with(|sessions| {
                    sessions
                        .ble_ringfind_sessions
                        .insert(dev_id_upper.clone(), attempt.clone());
                });
            }
            let worker_attempt = attempt.clone();
            let worker_generation = Arc::clone(&generation);
            let thread_dev_id = dev_id_upper.clone();
            let trace = token.trace;
            let spawned = std::thread::Builder::new()
                .name("xiaomi-ble-ringfind".into())
                .spawn(move || trace.run(|| {
                    let timer = Timer::start(Stage::Ble);
                    let dev_id_upper = thread_dev_id;
                    let _session_guard = start.then(|| BleRingfindSessionGuard {
                        generation: Arc::clone(&worker_generation),
                        device_id_upper: dev_id_upper.clone(),
                        attempt: worker_attempt.clone(),
                    });
                    tracing::info!(%endpoint, %dev_id_upper, start, "Starting BLE GATT RingFind command");
                    let data_dir = runtime.identity_data_dir();
                    let peer_did = runtime.current_credential().and_then(|account|
                        super::devices::peer_did_for_short_id_in_account(&data_dir, &dev_id_upper, &account.user_id));
                    let BleBusinessCredentials { d2d_keys, peer_key_index, identity, local_cred, local_device_info } =
                        runtime.prepare_ble_credentials(Some(&dev_id_upper), peer_did.as_deref());
                    let persist_identity = identity.clone();
                    let ts = chrono::Utc::now().timestamp_millis().to_string();
                    let uid_str = identity
                        .as_ref()
                        .map(|id| id.uid.clone())
                        .unwrap_or_else(|| crate::paths::platform_name().to_string());
                    let dev_name = runtime.device_name();
                    let wrapped_pkt = crate::services::ringfind::packet::shared_command(&uid_str, &dev_name, ts, start);
                    let route_runtime = Arc::clone(&runtime);
                    let route_id = dev_id_upper.clone();
                    let transport_attempt = worker_attempt.clone();
                    let route_stop = stop.clone();
                    let endpoint_for_cmd = endpoint.clone();
                    let res = crate::host::async_rt::block_on(async move {
                        let can_connect = || !route_stop.is_stopped() && transport_attempt.may_connect() && route_runtime.account_session_generation() == account_generation && route_runtime.is_ble_endpoint_admitted(&route_id, &endpoint_for_cmd);
                        crate::services::ringfind::ble_gatt::RingfindGattSession::send_ringfind_command(
                            adapter,
                            endpoint_for_cmd.clone(),
                            route_runtime.local_ble_short_id(),
                            &dev_name,
                            wrapped_pkt,
                            start,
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
                    worker_attempt.finish(res.as_ref().err().map(|error| format!("蓝牙响铃失败：{error}")));
                    match res {
                        Ok(learned_auth) => {
                            tracing::info!(%endpoint, %dev_id_upper, start, "BLE GATT RingFind command completed");
                            if let (Some(learned), Some(id)) = (learned_auth.as_ref(), persist_identity.as_ref()) {
                                if let Err(error) = IdentityStores::load_for_generation(
                                    BootstrapPaths::for_data_dir(&data_dir), id, stop.clone(),
                                ).and_then(|mut stores| {
                                    stores.record_device_auth(id, &learned.verified_peer, learned.local_key_index,
                                        learned.peer_key_index, learned.session_key)
                                }) {
                                    tracing::warn!(%error, %dev_id_upper, "持久化 BLE 响铃冷设备信任与 D2D 密钥失败");
                                }
                            }
                            let _ = stop.with_running(|| {
                                anyhow::ensure!(runtime.account_session_generation() == account_generation, "响铃所属账号代次已撤销");
                                let mut peers = worker_generation.peers.write()?;
                                peers.ble_authenticated_devices.insert(dev_id_upper.clone());
                                if let Some(learned) = learned_auth {
                                    peers
                                        .ble_learned_d2d
                                        .insert(dev_id_upper, (learned.session_key, learned.peer_key_index));
                                }
                                Ok(())
                            });
                        }
                        Err(err) => {
                            tracing::warn!(%endpoint, %dev_id_upper, ?err, "BLE GATT RingFind command failed");
                        }
                    }
                }));
            if let Err(err) = spawned {
                tracing::warn!(%dev_id_upper, ?err, "无法创建 BLE 响铃后台线程");
                generation.sessions.with(|sessions| {
                    if sessions
                        .ble_ringfind_sessions
                        .get(&dev_id_upper)
                        .is_some_and(|current| Arc::ptr_eq(current, &attempt))
                    {
                        sessions.ble_ringfind_sessions.remove(&dev_id_upper);
                    }
                });
                ring.remote_failure(&token, RemoteRingPhase::Failed, format!("无法启动蓝牙响铃任务：{err}"));
            }
        } else {
            tracing::warn!(
                %dev_id_upper,
                has_endpoint = ble_endpoint.is_some(),
                has_adapter,
                "RingFind 没有可用的 BLE 路由（设备尚未被广播观测到或 BLE 运行时未启动）"
            );
            ring.remote_failure(&token, RemoteRingPhase::Failed, "未找到可用的局域网或蓝牙连接，无法向对端发送响铃指令");
        }
    }
}
