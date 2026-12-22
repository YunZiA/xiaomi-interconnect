//! 桌面应用监管 SDK 运行代次，并桥接业务事件与宿主命令。

use super::{Runtime, XiaomiInboundService};
use crate::continuity::netbus::peer::ShortDeviceId;
use crate::runtime::service_bus::{self, XiaomiServiceCommand, XiaomiServiceMessage};
use anyhow::Context;
use interconnect_core::sdk::{EngineEvent, EngineState, MediumKind, SdkErrorCode};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

impl Runtime {
    pub(super) fn inbound_service_is_running(
        self: &Arc<Self>,
        slot: &mut Option<XiaomiInboundService>,
    ) -> bool {
        let snapshot = self.engine.snapshot();
        slot.as_ref().is_some_and(|service| {
            !service.handle.is_finished()
                && !service.stop.is_stopped()
                && snapshot.state == EngineState::Running
                && snapshot.generation == service.sdk_generation
        })
    }

    fn can_retry_cancelled_start(&self) -> bool {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        !self.is_closed()
            && self.transport.service_requested.load(Ordering::Acquire)
            && !self.account.credential_update.is_poisoned()
            && !self.account.same_account_hash.is_poisoned()
            && self.sdk_host.snapshot().identity_revision != u64::MAX
    }

    pub(super) fn start_xiaomi_inbound_service(self: &Arc<Self>) -> anyhow::Result<()> {
        const MAX_START_ATTEMPTS: usize = 4;
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        let (sdk_events, stop, snapshot) = {
            let mut attempt = 0;
            loop {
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
                anyhow::ensure!(
                    !self.is_closed() && self.transport.service_requested.load(Ordering::Acquire),
                    "互联服务已停止请求"
                );
                let sdk_events = self.engine.subscribe(1024);
                self.plugin_host.cast.reset_for_service_generation();
                // 启动在准备 mDNS/BLE 期间会释放 SDK 生命周期锁；异步身份引导若在此窗口完成，
                // `notify_host_changed()` 会主动取消当前 `Starting` 代次以撤销旧身份快照。
                // 这里在仍处于已请求状态且身份未被隔离时以最新快照有限重试。
                match self.engine.start() {
                    Ok(()) => {
                        let stop = self.engine.stop_token();
                        let snapshot = self.engine.snapshot();
                        if let Some(stop) = stop.filter(|token| {
                            !token.is_stopped() && snapshot.state == EngineState::Running
                        }) {
                            break (sdk_events, stop, snapshot);
                        }
                        if attempt + 1 < MAX_START_ATTEMPTS && self.can_retry_cancelled_start() {
                            attempt += 1;
                            tracing::info!(
                                attempt,
                                "SDK 启动刚提交即被并发身份变更中止，正在以最新身份重试"
                            );
                            continue;
                        }
                        anyhow::bail!("SDK 运行代次未就绪");
                    }
                    Err(error) => {
                        if error.code() == SdkErrorCode::Cancelled
                            && attempt + 1 < MAX_START_ATTEMPTS
                            && self.can_retry_cancelled_start()
                        {
                            attempt += 1;
                            tracing::info!(
                                attempt,
                                %error,
                                "SDK 启动因并发身份变更被取消，正在以最新身份重试"
                            );
                            continue;
                        }
                        tracing::warn!(code = error.code().as_str(), %error, "SDK 启动失败");
                        return Err(error.into());
                    }
                }
            }
        };
        if let Some(error) = &snapshot.wlan_listener_error {
            self.set_last_error(format!("WLAN 监听不可用，其他介质保持运行：{error}"));
        }
        *self.transport.discovery.lock().unwrap() = self.engine.discovery();
        let (sender, receiver) = std::sync::mpsc::sync_channel(256);
        let events = service_bus::ServiceEventSink::new(
            sender,
            self.service_bus.wlan_count.clone(),
        );
        let commands = Arc::new(service_bus::XiaomiServiceCommandBus::new(stop.clone()));
        self.service_bus.install(events.clone(), commands.clone());
        let clipboard_history = self.clipboard.outbound.install(
            &self.config.data_dir, snapshot.generation, snapshot.identity_revision, stop.clone(),
        );
        self.plugin_host.clipboard_stream.install_generation(clipboard_history.clone(), stop.clone());
        let p2p = self.build_p2p_client(stop.clone(), clipboard_history);
        if let Some(previous) = self
            .p2p_client
            .lock()
            .unwrap()
            .replace(p2p)
        {
            previous.stop_token().request_stop();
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
                    events,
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
        if snapshot.wlan_endpoint.is_some() {
            self.transport
                .service_start_count
                .fetch_add(1, Ordering::AcqRel);
        }
        self.start_ble_discovery();
        Ok(())
    }

    fn clear_native_service_bindings(&self) {
        self.transport.ble_run_state.stop();
        self.clear_pending_screen_lock_events();
        self.clipboard.recent_xiaomi_events.lock().unwrap().clear();
        self.clipboard.outbound.clear();
        self.plugin_host.clipboard_stream.clear_generation();
        self.transport.discovery.lock().unwrap().take();
        *self.transport.ble_native_fetch_tx.lock().unwrap() = None;
        *self.transport.ble_refresh_tx.lock().unwrap() = None;
        *self.transport.ble_admission.lock().unwrap() = None;
        self.transport.sdk_peer_aliases.lock().unwrap().clear();
        self.plugin_host.invalidate_sessions();
        self.service_bus.clear();
        if let Some(client) = self.p2p_client.lock().unwrap().take() {
            client.stop_token().request_stop();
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
        self.transport.ble_clipboard_peers.lock().unwrap().clear();
        self.transport.ble_learned_d2d.lock().unwrap().clear();
        self.plugin_host.ringfind.impl_handle().clear_remote();
        self.transport.ble_ringfind_sessions.lock().unwrap().clear();
        self.transport
            .client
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
        events: service_bus::ServiceEventSink,
    ) {
        let Some(routes) = self.engine.routing_handle() else {
            self.close_service_events(&events, local_events);
            return;
        };
        let mut remote = super::native_remote::NativeRemotePlans::new(
            routes.clone(),
            self.plugin_host.remote_file.clone(),
        );
        let mut route_activities = crate::continuity::session::route_activity::RouteActivityRegistry::default();
        crate::services::notify_trans::session_activity::register(&mut route_activities, self.plugin_host.notify_trans.clone());
        let mut activities = super::native_activity::NativeActivities::new(route_activities, routes.clone());
        let mut attempts = HashMap::new();
        let mut pending_plans = HashMap::<String, Instant>::new();
        let mut observed_metadata = Vec::new();
        let mut next_cached_connection = Instant::now();
        let mut next_relay_check = Instant::now();
        while !stop.is_stopped() {
            if let Ok(event) = sdk_events.recv_timeout(Duration::from_millis(100)) {
                for event in std::iter::once(event).chain(sdk_events.try_iter().take(128)) {
                    if stop.is_stopped() {
                        break;
                    }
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
                    if let XiaomiServiceMessage::Clipboard(event) = message {
                        self.discard_pending_clipboard_file(&event);
                    }
                    break;
                }
                self.handle_xiaomi_service_message(&stop, message);
            }
            self.sync_sdk_readiness(&snapshot);
            self.reconcile_ringfind();
            self.auto_connect_sdk_peers(&snapshot, &mut attempts);
            if Instant::now() >= next_relay_check {
                next_relay_check = Instant::now() + Duration::from_secs(1);
                self.plugin_host.cast.standby.tick(
                    &routes, &snapshot, self.plugin_host.is_mirror_relay_enabled(),
                );
            }
            if Instant::now() >= next_cached_connection {
                next_cached_connection = Instant::now() + Duration::from_secs(5);
                self.auto_connect_cached_sdk_peers(&snapshot, &mut attempts);
            }
            for command in commands.take_commands() {
                if stop.is_stopped() {
                    break;
                }
                match command {
                    XiaomiServiceCommand::StartRoutePlan {
                        target_device_id,
                        plan_id,
                    } => {
                        if plan_id == crate::services::remote_file::orchestrator::ROUTE_PLAN_ID {
                            if pending_plans.len() < 128 || pending_plans.contains_key(&target_device_id) {
                                pending_plans
                                    .entry(target_device_id)
                                    .or_insert_with(|| Instant::now() + Duration::from_secs(45));
                            } else {
                                self.plugin_host.remote_file.record_channel_error(&target_device_id, "远程文件连接计划已满");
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
        self.close_service_events(&events, local_events);
        self.service_changed();
    }

    fn close_service_events(&self, events: &service_bus::ServiceEventSink, inbox: std::sync::mpsc::Receiver<XiaomiServiceMessage>) {
        // 撤销全部发送副本后再回收缓冲中的未接收文件。
        events.close();
        for message in inbox.try_iter() {
            if let XiaomiServiceMessage::Clipboard(event) = message {
                self.discard_pending_clipboard_file(&event);
            }
        }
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
                    if self.plugin_host.is_mirror_relay_enabled() {
                        tracing::info!(
                            device_type = metadata.device_type,
                            services = metadata.business_services.len(),
                            cast = crate::services::mirror::session::advertises_cast(&metadata),
                            "应用流转收到 WLAN 认证设备能力"
                        );
                    }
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
                        capabilities: service_bus::human_capabilities_from_names(
                            metadata.business_services.iter().map(|service| service.service_name.as_str()),
                        ),
                    }),
                );
            }
            _ => {}
        }
        self.changes.notify(super::Domain::Device);
    }

    fn sync_sdk_readiness(&self, snapshot: &interconnect_core::sdk::EngineSnapshot) {
        for device in &snapshot.peers {
            self.device_images.request(&device.model_name, &device.market_name, &device.device_name);
        }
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
        let client = &self.transport.client;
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
        if !snapshot.wlan_connect_ready {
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
                    .copied()
                    .or_else(|| {
                        let account = self.current_credential()?;
                        let short_id = ShortDeviceId::from_hex(&candidate.device_id)?;
                        let did = super::sync::devices::peer_did_for_short_id_in_account(
                            &self.config.data_dir,
                            &candidate.device_id,
                            &account.user_id,
                        )?;
                        (ShortDeviceId::from_cert_did(&did) == Some(short_id)).then_some(short_id)
                    });
                if let Err(error) = self
                    .engine
                    .connect_discovered_peer_with_pin(&candidate.device_id, expected)
                {
                    tracing::debug!(code = error.code().as_str(), %error, "SDK 自动连接暂不可用");
                    if super::sdk_errors::pause_connection_batch(error.code()) { break; }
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
        if !snapshot.wlan_connect_ready {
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
                if let Err(error) = self.engine.connect_verified_endpoint(peer, endpoint) {
                    tracing::debug!(code = error.code().as_str(), %error, "SDK 历史端点暂不可用");
                    if super::sdk_errors::pause_connection_batch(error.code()) { break; }
                }
            }
        }
    }
}
