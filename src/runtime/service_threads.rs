//! 桌面应用监管 SDK 运行代次，并桥接业务事件与宿主命令。

use super::{Runtime, XiaomiInboundService};
use crate::continuity::netbus::peer::ShortDeviceId;
use crate::runtime::service_bus::{self, XiaomiServiceCommand, XiaomiServiceMessage};
use anyhow::Context;
use interconnect_core::sdk::{EngineEvent, EngineState, MediumKind};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

impl Runtime {
    pub(super) fn inbound_service_is_running(
        self: &Arc<Self>,
        slot: &mut Option<XiaomiInboundService>,
    ) -> bool {
        slot.as_ref().is_some_and(|service| {
            !service.handle.is_finished()
                && !service.stop.is_stopped()
                && self.engine.snapshot().generation == service.sdk_generation
        })
    }

    pub(super) fn start_xiaomi_inbound_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        anyhow::ensure!(!self.is_closed(), "runtime is closed");
        if self.inbound_service_is_running(&mut slot) {
            return Ok(());
        }
        if let Some(previous) = slot.take() {
            previous.stop.request_stop();
            let result = self.engine.stop();
            let _ = previous.handle.join();
            result?;
        } else if self.engine.snapshot().state == EngineState::Stopping {
            self.engine.stop()?;
        }
        self.clear_native_service_bindings();
        let sdk_events = self.engine.subscribe(1024);
        self.engine.start()?;
        let stop = self.engine.stop_token().context("SDK 运行代次未就绪")?;
        let snapshot = self.engine.snapshot();
        *self.transport.discovery.lock().unwrap() = self.engine.discovery();
        let (sender, receiver) = std::sync::mpsc::channel();
        let events = service_bus::ServiceEventSink::new(
            sender,
            self.config.data_dir.clone(),
            self.current_credential().map(|cred| cred.user_id),
            Arc::new(service_bus::extract_human_capabilities),
            self.service_bus.wlan_count.clone(),
        );
        let commands = Arc::new(service_bus::XiaomiServiceCommandBus::new(stop.clone()));
        self.service_bus.install(events.clone(), commands.clone());
        let bindings = self.build_session_bindings(events, stop.clone());
        if let Some(previous) = self
            .session_bindings
            .lock()
            .unwrap()
            .replace(bindings.clone())
        {
            previous.p2p.request_stop();
        }
        let owner = self.clone();
        let sdk_generation = snapshot.generation;
        let worker_stop = stop.clone();
        let handle = match std::thread::Builder::new()
            .name("xiaomi-sdk-business".into())
            .spawn(move || {
                owner.run_sdk_business(
                    sdk_generation,
                    worker_stop,
                    sdk_events,
                    receiver,
                    commands,
                    bindings,
                )
            }) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = self.engine.stop();
                self.clear_native_service_bindings();
                return Err(error).context("启动 SDK 业务事件线程");
            }
        };
        *slot = Some(XiaomiInboundService {
            handle,
            stop,
            sdk_generation,
        });
        self.transport
            .service_running
            .store(snapshot.wlan_endpoint.is_some(), Ordering::Release);
        if snapshot.wlan_endpoint.is_some() {
            self.transport
                .service_start_count
                .fetch_add(1, Ordering::AcqRel);
        }
        self.start_ble_discovery();
        Ok(())
    }

    fn clear_native_service_bindings(&self) {
        self.transport
            .service_running
            .store(false, Ordering::Release);
        self.transport.ble_run_state.stop();
        self.clear_pending_screen_lock_events();
        self.transport.discovery.lock().unwrap().take();
        *self.transport.ble_native_fetch_tx.lock().unwrap() = None;
        *self.transport.ble_refresh_tx.lock().unwrap() = None;
        *self.transport.ble_admission.lock().unwrap() = None;
        self.transport.sdk_peer_aliases.lock().unwrap().clear();
        self.plugin_host.invalidate_sessions();
        self.service_bus.clear();
        if let Some(bindings) = self.session_bindings.lock().unwrap().take() {
            bindings.p2p.request_stop();
        }
        self.transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .clear();
        self.transport
            .ble_authenticated_devices
            .lock()
            .unwrap()
            .clear();
        self.transport.ble_device_addresses.lock().unwrap().clear();
        self.transport
            .ble_clipboard_ready
            .store(false, Ordering::Release);
        self.transport.ble_learned_d2d.lock().unwrap().clear();
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_transport_disconnected();
        self.plugin_host.notify_trans.clear_reported_statuses();
        self.plugin_host.cast.stop();
        self.plugin_host.mirror_cast.clear_sessions();
        self.plugin_host.miplay_signaling.clear_sessions();
    }

    pub(super) fn stop_xiaomi_inbound_service(self: &Arc<Self>) {
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        self.engine.request_stop();
        if let Some(service) = slot.take() {
            service.stop.request_stop();
            let _ = service.handle.join();
        }
        if let Err(error) = self.engine.stop() {
            tracing::warn!(%error, "SDK 关闭尚未完成");
        }
        self.clear_native_service_bindings();
    }

    /// 业务命令可使用当前发现别名，发送仍由 SDK 认证路由验证。
    pub(super) fn resolve_sdk_peer(&self, target: &str) -> Option<ShortDeviceId> {
        let routes = self.engine.routing_handle()?;
        if let Some(peer) = routes.resolve_peer(target) {
            return Some(peer.short_id);
        }
        let id = self
            .transport
            .sdk_peer_aliases
            .lock()
            .unwrap()
            .get(&target.to_ascii_uppercase())
            .copied()?;
        routes
            .resolve_peer(&id.to_string())
            .map(|peer| peer.short_id)
    }

    fn run_sdk_business(
        self: &Arc<Self>,
        generation: u64,
        stop: service_bus::ServiceStopToken,
        sdk_events: std::sync::mpsc::Receiver<EngineEvent>,
        local_events: std::sync::mpsc::Receiver<XiaomiServiceMessage>,
        commands: Arc<service_bus::XiaomiServiceCommandBus>,
        bindings: crate::continuity::session::bindings::SessionBindings,
    ) {
        let Some(routes) = self.engine.routing_handle() else {
            return;
        };
        let mut remote = super::native_remote::NativeRemotePlans::new(
            routes.clone(),
            self.plugin_host.remote_file.clone(),
        );
        let mut activities = super::native_activity::NativeActivities::new(
            bindings.route_activities.clone(),
            routes,
        );
        let mut cursor = 0;
        let mut attempts = HashMap::new();
        let mut pending_plans = HashMap::<String, Instant>::new();
        let mut observed_metadata = Vec::new();
        let mut next_cached_connection = Instant::now();
        while !stop.is_stopped() {
            if let Ok(event) = sdk_events.recv_timeout(Duration::from_millis(100)) {
                for event in std::iter::once(event).chain(sdk_events.try_iter().take(128)) {
                    if stop.is_stopped() {
                        break;
                    }
                    remote.on_event(&event);
                    activities.on_event(&event);
                    if !matches!(event, EngineEvent::PeerMetadataUpdated { .. }) {
                        self.consume_sdk_event(&stop, event);
                    }
                }
            }
            let snapshot = self.engine.snapshot();
            if stop.is_stopped()
                || snapshot.generation != generation
                || snapshot.state != EngineState::Running
            {
                break;
            }
            // 有界事件队列可能丢失设备属性变更；快照保留当前代次的最后一次认证值。
            for entry in &snapshot.peer_metadata {
                if !observed_metadata.contains(entry) {
                    self.consume_sdk_event(
                        &stop,
                        EngineEvent::PeerMetadataUpdated {
                            peer: entry.peer.clone(),
                            medium: entry.medium,
                            metadata: entry.metadata.clone(),
                        },
                    );
                }
            }
            observed_metadata.clone_from(&snapshot.peer_metadata);
            for message in local_events.try_iter().take(128) {
                if stop.is_stopped() {
                    break;
                }
                self.handle_xiaomi_service_message(&stop, message);
            }
            self.sync_sdk_readiness(&snapshot);
            self.auto_connect_sdk_peers(&snapshot, &mut attempts);
            if Instant::now() >= next_cached_connection {
                next_cached_connection = Instant::now() + Duration::from_secs(5);
                self.auto_connect_cached_sdk_peers(&snapshot, &mut attempts);
            }
            for queued in commands.queued_commands_after(&mut cursor) {
                if stop.is_stopped() {
                    break;
                }
                match queued.command {
                    XiaomiServiceCommand::OpenLogicalChannel {
                        target_device_id,
                        service_name,
                        trust_level,
                        payload,
                    } => {
                        if let Some(peer) = self.resolve_sdk_peer(&target_device_id) {
                            if let Err(error) = self.engine.open_rpc_channel(
                                peer,
                                &service_name,
                                Some(payload),
                                Some(trust_level),
                            ) {
                                tracing::debug!(%error, "SDK 业务通道开通未入队");
                                self.plugin_host
                                    .mirror_cast
                                    .clear_subroute_opening(&target_device_id);
                            }
                        }
                    }
                    XiaomiServiceCommand::StartRoutePlan {
                        target_device_id,
                        plan_id,
                    } => {
                        if plan_id == crate::services::remote_file::orchestrator::ROUTE_PLAN_ID {
                            if pending_plans.len() < 128 {
                                pending_plans
                                    .entry(target_device_id)
                                    .or_insert_with(|| Instant::now() + Duration::from_secs(45));
                            }
                        }
                    }
                }
            }
            pending_plans.retain(|target, deadline| {
                if let Some(peer) = self.resolve_sdk_peer(target).filter(|peer| {
                    snapshot.message_center_peers.iter().any(|entry| {
                        entry.medium == MediumKind::Wlan && entry.peer.short_id == *peer
                    })
                }) {
                    remote.start(&peer.to_string());
                    false
                } else if Instant::now() >= *deadline {
                    self.plugin_host
                        .remote_file
                        .record_channel_error(target, "设备未在期限内完成 WLAN 认证");
                    false
                } else {
                    true
                }
            });
            remote.tick();
            self.plugin_host.clipboard_stream.expire_fetches();
            activities.tick(
                &self.engine,
                &snapshot,
                &self.plugin_host.remote_file.local_device_id(),
            );
            self.plugin_host.flush_outbound();
        }
        stop.request_stop();
        for message in local_events.try_iter() {
            if let XiaomiServiceMessage::Clipboard(event) = message {
                self.discard_pending_clipboard_file(&event);
            }
        }
        self.transport
            .service_running
            .store(false, Ordering::Release);
    }

    fn consume_sdk_event(
        self: &Arc<Self>,
        stop: &service_bus::ServiceStopToken,
        event: EngineEvent,
    ) {
        match event {
            EngineEvent::PeerMetadataUpdated {
                peer,
                medium,
                metadata,
            } => {
                let id = peer.short_id.to_string();
                if let Some(alias) = metadata.advertised_device_id.as_ref() {
                    // 自报 ID 只用于匹配发现端点，不替代证书或覆盖另一认证线路。
                    let valid = self.engine.discovery().is_some_and(|discovery| {
                        discovery.get_discovered().iter().any(|candidate| {
                            candidate.device_id.eq_ignore_ascii_case(alias)
                                && peer.endpoint.is_some_and(|endpoint| {
                                    candidate
                                        .kcp_socket_addresses()
                                        .iter()
                                        .any(|addr| addr.ip() == endpoint.ip())
                                })
                        })
                    });
                    if valid {
                        self.transport
                            .sdk_peer_aliases
                            .lock()
                            .unwrap()
                            .entry(alias.to_ascii_uppercase())
                            .or_insert(peer.short_id);
                    }
                }
                let (mut ip, port) = metadata
                    .wlan_endpoint
                    .map(|addr| (addr.ip().to_string(), u32::from(addr.port())))
                    .unwrap_or_default();
                if medium == MediumKind::Wlan {
                    // WLAN 业务数据使用当前认证物理会话的地址；自报地址不会改变其身份绑定。
                    if let Some(endpoint) = peer.endpoint {
                        ip = endpoint.ip().to_string();
                    }
                }
                if !ip.is_empty() {
                    self.plugin_host
                        .remote_file
                        .register_peer(&id, &metadata.device_name, &ip);
                    self.plugin_host.mirror_cast.set_peer_ip(&id, ip.clone());
                }
                if let Some(account) = self.current_credential() {
                    let _ = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
                        &self.config.data_dir,
                        Some(account.user_id.as_str()),
                        &id,
                        |obj| {
                            obj.insert(
                                "device_type".into(),
                                serde_json::Value::from(metadata.device_type),
                            );
                            if !ip.is_empty() && port != 0 {
                                obj.insert("ip".into(), serde_json::Value::from(ip.clone()));
                                obj.insert("kcp_port".into(), serde_json::Value::from(port));
                            }
                            obj.insert(
                                "updated_at_ms".into(),
                                serde_json::Value::from(chrono::Utc::now().timestamp_millis()),
                            );
                        },
                    );
                }
                self.handle_xiaomi_service_message(
                    stop,
                    XiaomiServiceMessage::Route(service_bus::XiaomiServiceRouteEvent {
                        device_id: id,
                        connected: None,
                        device_name: metadata.device_name,
                        model_name: metadata.model_name,
                        market_name: metadata.market_name,
                        screen_state: metadata.screen_state,
                        lyra_version: metadata.lyra_version,
                        ssid: metadata.ssid,
                        ip,
                        kcp_port: port,
                        capabilities: service_bus::extract_human_capabilities(
                            &metadata.business_services,
                        ),
                    }),
                );
            }
            EngineEvent::LogicalChannelFailed {
                peer, service_name, ..
            } => {
                if matches!(service_name.rsplit(':').next(), Some("cast" | "car-cast")) {
                    self.plugin_host
                        .mirror_cast
                        .clear_subroute_opening(&peer.short_id.to_string());
                }
            }
            _ => {}
        }
    }

    fn sync_sdk_readiness(&self, snapshot: &interconnect_core::sdk::EngineSnapshot) {
        let mut wlan: HashSet<String> = snapshot
            .message_center_peers
            .iter()
            .filter(|entry| entry.medium == MediumKind::Wlan)
            .map(|entry| entry.peer.short_id.to_string())
            .collect();
        let ble: HashSet<String> = snapshot
            .message_center_peers
            .iter()
            .filter(|entry| entry.medium == MediumKind::Ble)
            .map(|entry| entry.peer.short_id.to_string())
            .collect();
        let count = wlan.union(&ble).count();
        for (alias, canonical) in self.transport.sdk_peer_aliases.lock().unwrap().iter() {
            if wlan.contains(&canonical.to_string()) {
                wlan.insert(alias.clone());
            }
        }
        *self.transport.connected_xiaomi_devices.lock().unwrap() = wlan;
        let client = self.transport.client.lock().unwrap();
        if count > 0 {
            client.mark_message_center_ready(count);
        } else {
            client.mark_transport_disconnected();
        }
    }

    /// 专用业务 GATT 与 SDK 根线路各自确认认证状态，避免根线路关闭后残留就绪记录。
    pub(super) fn authenticated_ble_device_ids(&self) -> HashSet<String> {
        let mut ids = self
            .transport
            .ble_authenticated_devices
            .lock()
            .unwrap()
            .clone();
        ids.extend(
            self.engine
                .snapshot()
                .message_center_peers
                .into_iter()
                .filter(|entry| entry.medium == MediumKind::Ble)
                .map(|entry| entry.peer.short_id.to_string()),
        );
        ids
    }

    fn auto_connect_sdk_peers(
        &self,
        snapshot: &interconnect_core::sdk::EngineSnapshot,
        attempts: &mut HashMap<String, Instant>,
    ) {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        if snapshot.wlan_endpoint.is_none() {
            return;
        }
        let host = self.sdk_host.snapshot();
        let Some(account) = host.account else {
            return;
        };
        let now = Instant::now();
        attempts.retain(|_, at| now.duration_since(*at) < Duration::from_secs(30));
        for candidate in &snapshot.peers {
            if !candidate.supports_automatic_session()
                || !candidate.matches_account_hash(account.account_hash)
                || attempts.contains_key(&candidate.device_id)
                || !candidate
                    .kcp_socket_addresses()
                    .iter()
                    .any(|addr| addr.is_ipv4())
                || candidate
                    .device_id
                    .eq_ignore_ascii_case(&host.local_device.local_ble_short_id.to_string())
            {
                continue;
            }
            let ready = snapshot.message_center_peers.iter().any(|entry| {
                entry.medium == MediumKind::Wlan
                    && (entry.peer.matches(&candidate.device_id)
                        || entry.peer.endpoint.is_some_and(|addr| {
                            candidate
                                .kcp_socket_addresses()
                                .iter()
                                .any(|candidate| candidate.ip() == addr.ip())
                        }))
            });
            if !ready {
                attempts.insert(candidate.device_id.clone(), now);
                let expected = self
                    .transport
                    .sdk_peer_aliases
                    .lock()
                    .unwrap()
                    .get(&candidate.device_id.to_ascii_uppercase())
                    .copied();
                if let Err(error) = self
                    .engine
                    .connect_discovered_peer_with_pin(&candidate.device_id, expected)
                {
                    tracing::debug!(%error, "SDK 自动连接暂不可用");
                }
            }
        }
    }

    /// 缓存仅提供当前账号的历史拨号线索；必须有已认证的可信记录并在重连时校验证书身份。
    fn auto_connect_cached_sdk_peers(
        &self,
        snapshot: &interconnect_core::sdk::EngineSnapshot,
        attempts: &mut HashMap<String, Instant>,
    ) {
        if snapshot.wlan_endpoint.is_none() {
            return;
        }
        let Some(account) = self.current_credential() else {
            return;
        };
        let Some(endpoints) = crate::continuity::discovery::endpoint_cache::load_account_endpoints(
            &self.config.data_dir,
            Some(&account.user_id),
        ) else {
            return;
        };
        let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(
            &self.config.data_dir,
        );
        let now = Instant::now();
        for (id, _) in endpoints.iter().take(128) {
            if attempts.contains_key(id) {
                continue;
            }
            let Some(did) =
                crate::continuity::auth::adv_key_store::AdvKeyStore::find_peer_did_for_short_id(
                    &paths.adv_keys,
                    id,
                    Some(&account.user_id),
                )
            else {
                continue;
            };
            let Some(peer) = ShortDeviceId::from_cert_did(&did) else {
                continue;
            };
            if snapshot
                .message_center_peers
                .iter()
                .any(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == peer)
                || snapshot.peers.iter().any(|candidate| {
                    candidate.device_id.eq_ignore_ascii_case(id)
                        && !candidate.kcp_socket_addresses().is_empty()
                })
            {
                continue;
            }
            if let Some(endpoint) = super::sync::fallback_persisted_kcp_addr(
                &self.config.data_dir,
                id,
                Some(&account.user_id),
            ) {
                attempts.insert(id.clone(), now);
                let _ = self.engine.connect_verified_endpoint(peer, endpoint);
            }
        }
    }
}
