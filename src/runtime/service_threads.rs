//! 桌面应用监管 SDK 运行代次，并桥接业务事件与宿主命令。

use super::{Runtime, XiaomiInboundService};
use crate::continuity::netbus::peer::ShortDeviceId;
use crate::runtime::service_bus::{self, XiaomiServiceCommand, XiaomiServiceMessage};
use anyhow::Context;
use interconnect_core::sdk::{EngineEvent, EngineState, MediumKind, SdkErrorCode};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

mod reconnect;
use reconnect::{is_local_wlan_endpoint, RecentAttempts};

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
                    if let Err(error) = result {
                        tracing::warn!(
                            code = error.code().as_str(),
                            error = %format!("{error:#}"),
                            "停止旧 SDK 运行代次失败"
                        );
                        return Err(error.into());
                    }
                } else if self.engine.snapshot().state == EngineState::Stopping {
                    if let Err(error) = self.engine.stop() {
                        tracing::warn!(
                            code = error.code().as_str(),
                            error = %format!("{error:#}"),
                            "等待 SDK 运行代次停止失败"
                        );
                        return Err(error.into());
                    }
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
                        tracing::warn!(
                            code = error.code().as_str(),
                            error = %format!("{error:#}"),
                            "SDK 启动失败"
                        );
                        return Err(error.into());
                    }
                }
            }
        };
        if self.device_mode() == crate::host::device_profile::DeviceMode::MacBook
            && snapshot.wlan_endpoint.is_none()
        {
            stop.request_stop();
            self.engine.stop()?;
            anyhow::bail!("MacBook 身份缺少可用的 WLAN 监听端口");
        }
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
        self.plugin_host.deviceprofile.clear_peer_status();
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
        self.transport.ble_device_endpoints.lock().unwrap().clear();
        self.transport.ble_clipboard_peers.lock().unwrap().clear();
        self.transport.ble_learned_d2d.lock().unwrap().clear();
        self.plugin_host.ringfind.impl_handle().clear_remote();
        self.transport.ble_ringfind_sessions.lock().unwrap().clear();
        self.cancel_all_hotspot_wifi_tasks();
        self.transport.ble_hotspot_sessions.lock().unwrap().clear();
        self.plugin_host.hotspot.clear_runtime_state();
        self.transport
            .client
            .mark_transport_disconnected();
        self.plugin_host.notify_trans.clear_reported_statuses();
        self.plugin_host.cast.stop();
        self.plugin_host.mirror_cast.clear_sessions();
        self.plugin_host.miplay_signaling.clear_sessions();
        self.transport
            .lan_cast_takeover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) fn stop_xiaomi_inbound_service(self: &Arc<Self>) {
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        self.engine.request_stop();
        self.stop_lan_receiver();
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
    pub(crate) fn resolve_sdk_peer(&self, target: &str) -> Option<ShortDeviceId> {
        self.resolve_sdk_identity(target).map(|peer| peer.short_id)
    }

    /// 发现别名只用于索引已认证路由。涉及持久关联时调用方还要校验完整证书 DID。
    pub(super) fn resolve_sdk_identity(&self, target: &str) -> Option<interconnect_core::sdk::PeerIdentity> {
        let routes = self.engine.routing_handle()?;
        if let Some(peer) = routes.resolve_peer(target) {
            return Some(peer);
        }
        let id = self
            .transport
            .sdk_peer_aliases
            .lock()
            .unwrap()
            .get(&target.to_ascii_uppercase())
            .copied()?;
        routes.resolve_peer(&id.to_string())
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
            stop.request_stop();
            self.stop_lan_receiver();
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
        let mut attempts = RecentAttempts::default();
        let mut receiver_attempts = reconnect::ReceiverAttempts::default();
        let mut pending_plans = HashMap::<String, Instant>::new();
        let mut observed_metadata = Vec::new();
        let mut next_cached_connection = Instant::now();
        let mut next_cloud_battery = Instant::now();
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
            if Instant::now() >= next_cloud_battery && !snapshot.message_center_peers.is_empty() {
                next_cloud_battery = Instant::now() + Duration::from_secs(120);
                let peers = snapshot.message_center_peers.iter()
                    .map(|entry| entry.peer.short_id.to_string()).collect::<HashSet<_>>();
                self.refresh_cloud_batteries(peers.into_iter().collect());
            }
            self.reconcile_ringfind();
            self.reconcile_hotspot();
            self.auto_connect_sdk_peers(&snapshot, &mut attempts);
            if Instant::now() >= next_cached_connection {
                next_cached_connection = Instant::now() + Duration::from_secs(5);
                self.auto_connect_cached_sdk_peers(&snapshot, &mut attempts);
                self.connect_lan_receiver(&mut receiver_attempts);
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
        self.stop_lan_receiver();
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
                let (mut ip, mut port) = metadata
                    .wlan_endpoint
                    .map(|addr| (addr.ip().to_string(), u32::from(addr.port())))
                    .unwrap_or_default();
                let peer_caps = crate::continuity::device_type::DeviceKind::from_lyra_type(
                    metadata.device_type,
                )
                .capabilities();
                if medium == MediumKind::Wlan {
                    if peer_caps.screen_mirror && self.plugin_host.is_mirror_relay_enabled() {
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
                } else if medium == MediumKind::Ble {
                    let valid_wlan =
                        !ip.is_empty() && port > 0 && super::sync::is_same_lan_subnet(&ip);
                    if valid_wlan {
                        if let Some(disc) = self.transport.discovery.lock().unwrap().as_ref() {
                            disc.update_device_wlan_endpoint(
                                &id,
                                &metadata.device_name,
                                &ip,
                                port as u16,
                            );
                        }
                    } else {
                        ip.clear();
                        port = 0;
                        self.transport
                            .connected_xiaomi_devices
                            .lock()
                            .unwrap()
                            .remove(&id);
                    }
                }
                if !ip.is_empty() && peer_caps.remote_files {
                    self.plugin_host
                        .remote_file
                        .register_peer(&id, &metadata.device_name, &ip);
                }
                if !ip.is_empty() && peer_caps.screen_mirror {
                    self.plugin_host.mirror_cast.set_peer_ip(&id, ip.clone());
                }
                if peer_caps.hotspot || peer_caps.screen_mirror {
                    for svc in &metadata.business_services {
                        let bare = svc
                            .service_name
                            .rsplit(':')
                            .next()
                            .unwrap_or(svc.service_name.as_str());
                        if peer_caps.hotspot
                            && bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME
                        {
                            let full = if svc.service_name.contains(':') {
                                svc.service_name.clone()
                            } else if !svc.package_name.trim().is_empty() {
                                format!("{}:{}", svc.package_name.trim(), svc.service_name)
                            } else {
                                crate::services::hotspot::HOTSPOT_FULL_SERVICE_NAME.to_owned()
                            };
                            tracing::info!(service = %full, "发现对端宣告个人热点服务");
                            self.plugin_host.hotspot.record_peer_service(&id, full);
                        } else if peer_caps.screen_mirror
                            && bare
                                == crate::services::mirror::protocol::MIRROR_RECENT_APPS_SERVICE_ID
                        {
                            let full = if svc.service_name.contains(':') {
                                svc.service_name.clone()
                            } else if !svc.package_name.trim().is_empty() {
                                format!("{}:{}", svc.package_name.trim(), svc.service_name)
                            } else {
                                crate::services::mirror::protocol::MIRROR_RECENT_APPS_FULL_SERVICE_NAME
                                    .to_owned()
                            };
                            tracing::info!(service = %full, "发现对端宣告最近应用服务");
                            self.plugin_host
                                .mirror_cast
                                .record_recent_apps_service(&id, full);
                        }
                    }
                }
                let ephemeral_p2p_endpoint = self.p2p_policy.has_active_p2p_association()
                    && ip
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(crate::continuity::transport::p2p::is_wifi_p2p_go_ip);
                if let Some(account) = self.current_credential() {
                    let _ = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
                        &self.identity_data_dir(),
                        Some(account.user_id.as_str()),
                        &id,
                        |obj| {
                            obj.insert(
                                "device_type".into(),
                                serde_json::Value::from(metadata.device_type),
                            );
                            if !ip.is_empty() && port != 0 && !ephemeral_p2p_endpoint {
                                obj.insert("ip".into(), serde_json::Value::from(ip.clone()));
                                obj.insert("kcp_port".into(), serde_json::Value::from(port));
                            } else if medium == MediumKind::Ble {
                                obj.insert("ip".into(), serde_json::Value::String(String::new()));
                                obj.insert("kcp_port".into(), serde_json::Value::from(0));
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
            EngineEvent::LogicalChannelConfirmed {
                service_name,
                trust_level,
                lease_id,
                ..
            } => {
                let bare = service_name
                    .rsplit(':')
                    .next()
                    .unwrap_or(service_name.as_str());
                if bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME {
                    tracing::info!(
                        %service_name,
                        trust_level,
                        lease = ?lease_id.key(),
                        "热点 WLAN 逻辑通道已确认"
                    );
                    return;
                }
            }
            EngineEvent::LogicalChannelFailed {
                peer,
                service_name,
                trust_level,
                status,
                detail,
                lease_id,
            } => {
                let bare = service_name
                    .rsplit(':')
                    .next()
                    .unwrap_or(service_name.as_str());
                if bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME {
                    tracing::warn!(
                        %service_name,
                        trust_level,
                        ?status,
                        %detail,
                        "热点 WLAN 逻辑通道协商失败，记录诊断并立即对账回退"
                    );
                    self.plugin_host.hotspot.record_logical_channel_failure(
                        &peer.short_id.to_string(),
                        Some(lease_id.key()),
                        trust_level,
                        status,
                        detail,
                    );
                    self.reconcile_hotspot();
                    return;
                }
                if bare == crate::services::mirror::protocol::MIRROR_RECENT_APPS_SERVICE_ID {
                    tracing::warn!(
                        %service_name,
                        trust_level,
                        ?status,
                        %detail,
                        "最近应用 WLAN 逻辑通道协商失败"
                    );
                    return;
                }
            }
            EngineEvent::ChannelOpened {
                service_name,
                channel_id,
                lease_id,
                ..
            } => {
                let bare = service_name
                    .rsplit(':')
                    .next()
                    .unwrap_or(service_name.as_str());
                if bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME {
                    tracing::info!(
                        %service_name,
                        channel_id,
                        lease = ?lease_id.key(),
                        "热点数据通道已开启"
                    );
                    return;
                }
            }
            EngineEvent::ChannelClosed {
                service_name,
                channel_id,
                reason,
                lease_id,
                ..
            } => {
                let bare = service_name
                    .rsplit(':')
                    .next()
                    .unwrap_or(service_name.as_str());
                if bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME {
                    tracing::info!(
                        %service_name,
                        channel_id,
                        ?reason,
                        lease = ?lease_id.key(),
                        "热点数据通道已关闭"
                    );
                    return;
                }
            }
            EngineEvent::ChannelError {
                service_name,
                channel_id,
                code,
                detail,
            } => {
                let bare = service_name
                    .rsplit(':')
                    .next()
                    .unwrap_or(service_name.as_str());
                if bare == crate::services::hotspot::HOTSPOT_SERVICE_NAME {
                    tracing::warn!(
                        %service_name,
                        channel_id,
                        ?code,
                        %detail,
                        "热点数据通道发生错误"
                    );
                    return;
                }
            }
            EngineEvent::InboundLanFallbackTriggered {
                peer,
                wire_service,
                ..
            } => {
                if wire_service == crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME
                {
                    self.takeover_lan_mirror_cast_after_p2p_intercept(peer);
                }
                return;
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
        attempts: &mut RecentAttempts,
    ) {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        // P2P 入组与端口握手期间暂缓后台 WLAN 自动抢连，待 P2P 数据通道就绪后再放开共享。
        if !snapshot.wlan_connect_ready || self.p2p_policy.is_p2p_handshaking() {
            return;
        }
        let host = self.sdk_host.snapshot();
        let Some(account) = host.account else {
            return;
        };
        let mut local_interfaces = None;
        let now = Instant::now();
        attempts.expire(now);
        for candidate in &snapshot.peers {
            if !candidate.supports_automatic_session()
                || !candidate.matches_account_hash(account.account_hash)
                || self.lan_receiver.is_local(&candidate.device_id)
                || candidate
                    .device_id
                    .eq_ignore_ascii_case(&host.local_device.local_ble_short_id.to_string())
            {
                continue;
            }
            let valid_addrs: Vec<_> = candidate
                .kcp_socket_addresses()
                .into_iter()
                .filter(|addr| {
                    if !addr.is_ipv4() {
                        return false;
                    }
                    let ifaces =
                        local_interfaces.get_or_insert_with(|| self.sdk_host.local_interfaces());
                    if !crate::continuity::transport::p2p::is_on_active_local_subnet(*addr, ifaces) {
                        return false;
                    }
                    if snapshot
                        .wlan_endpoint
                        .is_some_and(|bound| bound.port() == addr.port())
                    {
                        return !is_local_wlan_endpoint(*addr, snapshot.wlan_endpoint, ifaces);
                    }
                    true
                })
                .collect();
            let Some(&endpoint) = valid_addrs.first() else { continue };
            let alias = self.transport.sdk_peer_aliases.lock().unwrap()
                .get(&candidate.device_id.to_ascii_uppercase()).copied();
            let ready = snapshot.message_center_peers.iter().any(|entry| {
                entry.medium == MediumKind::Wlan
                    && (entry.peer.matches(&candidate.device_id)
                        || alias == Some(entry.peer.short_id)
                        || entry.peer.endpoint.is_some_and(|addr| valid_addrs.contains(&addr)))
            });
            if !ready && attempts.begin(&candidate.device_id, endpoint, now) {
                let expected = self.resolve_expected_cert_short_id(&candidate.device_id);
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

    /// 从已认证别名表或当前账号可信记录推导预期证书短 ID，供 WLAN 与 BLE 自动建链共用。
    /// 仅当广播 ID 与证书短 ID 一致或存在已认证别名映射时返回 `Some`，否则回退完整同账号证书认证。
    pub(super) fn resolve_expected_cert_short_id(&self, advertised_id: &str) -> Option<ShortDeviceId> {
        self.transport
            .sdk_peer_aliases
            .lock()
            .unwrap()
            .get(&advertised_id.trim().to_ascii_uppercase())
            .copied()
            .or_else(|| {
                let account = self.current_credential()?;
                let short_id = ShortDeviceId::from_hex(advertised_id)?;
                let did = super::sync::devices::peer_did_for_short_id_in_account(
                    &self.identity_data_dir(),
                    advertised_id,
                    &account.user_id,
                )?;
                (ShortDeviceId::from_cert_did(&did) == Some(short_id)).then_some(short_id)
            })
    }

    /// 缓存仅提供当前账号的历史拨号线索；必须有已认证的可信记录并在重连时校验证书身份。
    fn auto_connect_cached_sdk_peers(
        &self,
        snapshot: &interconnect_core::sdk::EngineSnapshot,
        attempts: &mut RecentAttempts,
    ) {
        if !snapshot.wlan_connect_ready {
            return;
        }
        use interconnect_core::sdk::host_adapter::HostAdapter;
        let host = self.sdk_host.snapshot();
        let local_short_id = host.local_device.local_ble_short_id;
        let mut local_interfaces = None;
        let Some(account) = host.account.filter(|identity| {
            self.current_credential().is_some_and(|token| token.user_id == identity.user_id)
        }) else {
            return;
        };
        let root = self.identity_data_dir();
        let Some(endpoints) = crate::continuity::discovery::endpoint_cache::load_account_endpoints(
            &root,
            Some(&account.user_id),
        ) else {
            return;
        };
        let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(
            &root,
        );
        let now = Instant::now();
        for (id, _) in endpoints.iter().take(128) {
            if attempts.recent(id)
                || id.eq_ignore_ascii_case(&local_short_id.to_string())
            {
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
            if peer == local_short_id {
                continue;
            }
            if snapshot
                .message_center_peers
                .iter()
                .any(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == peer)
                || snapshot.peers.iter().any(|candidate| {
                    candidate.device_id.eq_ignore_ascii_case(id)
                        && candidate.matches_account_hash(account.account_hash)
                        && !candidate.kcp_socket_addresses().is_empty()
                })
            {
                continue;
            }
            if let Some(endpoint) = super::sync::fallback_persisted_kcp_addr(
                &root,
                id,
                Some(&account.user_id),
            ) {
                if snapshot
                    .wlan_endpoint
                    .is_some_and(|bound| bound.port() == endpoint.port())
                {
                    let ifaces =
                        local_interfaces.get_or_insert_with(|| self.sdk_host.local_interfaces());
                    if is_local_wlan_endpoint(endpoint, snapshot.wlan_endpoint, ifaces) {
                        continue;
                    }
                }
                if !attempts.begin(id, endpoint, now) {
                    continue;
                }
                if let Err(error) = self.engine.connect_verified_endpoint(peer, endpoint) {
                    tracing::debug!(code = error.code().as_str(), %error, "SDK 历史端点暂不可用");
                    if super::sdk_errors::pause_connection_batch(error.code()) { break; }
                }
            }
        }
    }
}
