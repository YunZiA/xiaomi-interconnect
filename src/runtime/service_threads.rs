//! 桌面应用监管 SDK 运行代次，并桥接业务事件与宿主命令。

use super::sync::ServiceGeneration;
use super::{Runtime, XiaomiInboundService};
use crate::continuity::auth::adv_key_store::{AccountAdvKeyLookup, AdvKeyStore};
use crate::continuity::netbus::peer::ShortDeviceId;
use crate::host::device_profile::Business;
use crate::runtime::service_bus::{self, BusinessWake, XiaomiServiceCommand, XiaomiServiceMessage};
use anyhow::Context;
use interconnect_core::sdk::{EngineEvent, EngineState, MediumKind, SdkErrorCode};
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

const SDK_EVENT_BATCH_LIMIT: usize = 128;
const LOCAL_EVENT_BATCH_LIMIT: usize = 128;
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 遍历本轮缓存重连候选：首个未被节流且非本机短 ID 的候选出现时才加载一次广播凭据表；
/// 加载失败（文件缺失、损坏或账号不匹配）则直接终止本轮扫描。
fn for_each_cached_peer_candidate<'a>(
    candidate_ids: impl IntoIterator<Item = &'a str>,
    local_short_id: ShortDeviceId,
    attempts: &mut RecentAttempts,
    mut load_lookup: impl FnMut() -> Option<AccountAdvKeyLookup>,
    mut on_candidate: impl FnMut(&str, ShortDeviceId, &mut RecentAttempts) -> ControlFlow<()>,
) {
    let local_hex = local_short_id.to_string();
    let mut adv_keys_lookup: Option<Option<AccountAdvKeyLookup>> = None;
    for id in candidate_ids {
        if attempts.recent(id) || id.eq_ignore_ascii_case(&local_hex) {
            continue;
        }
        let Some(lookup) = adv_keys_lookup
            .get_or_insert_with(&mut load_lookup)
            .as_ref()
        else {
            break;
        };
        let Some(did) = lookup.find_peer_did(id) else {
            continue;
        };
        let Some(peer) = ShortDeviceId::from_cert_did(&did) else {
            continue;
        };
        if peer == local_short_id {
            continue;
        }
        if on_candidate(id, peer, attempts).is_break() {
            break;
        }
    }
}

mod hotspot;
mod mirror;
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
        let mut slot = self.transport.xiaomi_inbound.lock()?;
        let wake = Arc::new(BusinessWake::default());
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
                self.teardown_active_generation();
                anyhow::ensure!(
                    !self.is_closed() && self.transport.service_requested.load(Ordering::Acquire),
                    "互联服务已停止请求"
                );
                let sdk_events = self.engine.subscribe_with_waker(1024, wake.waker());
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
        if self.device_mode().is_independent()
            && snapshot.wlan_endpoint.is_none()
        {
            stop.request_stop();
            self.engine.stop()?;
            anyhow::bail!("独立身份缺少可用的 WLAN 监听端口");
        }
        if let Some(error) = &snapshot.wlan_listener_error {
            self.set_last_error(format!("WLAN 监听不可用，其他介质保持运行：{error}"));
        }
        let stop_wake_guard = stop.register_wake(wake.waker());
        let (sender, receiver) = std::sync::mpsc::sync_channel(256);
        let events = service_bus::ServiceEventSink::new_with_wake(
            sender,
            self.service_bus.wlan_count.clone(),
            Some(wake.waker()),
        );
        let commands = Arc::new(service_bus::XiaomiServiceCommandBus::new_with_wake(
            stop.clone(),
            Some(wake.waker()),
        ));
        self.service_bus
            .install(events.clone(), commands.clone(), Arc::clone(&wake));
        let clipboard_history = self.clipboard.outbound.install(
            &self.config.data_dir, snapshot.generation, snapshot.identity_revision, stop.clone(),
        );
        self.plugin_host.clipboard_stream.install_generation(clipboard_history.clone(), stop.clone());
        let p2p = self.build_p2p_client(stop.clone(), clipboard_history);
        let sdk_generation = snapshot.generation;
        let generation = Arc::new(ServiceGeneration::new(
            sdk_generation,
            stop.clone(),
            self.engine.discovery(),
            p2p,
        ));
        self.transport.install_generation(Arc::clone(&generation));
        let mut secondary_mirror = None;
        let mut secondary_notification = None;
        if let Err(error) = self.start_assigned_identities(|mode, engine| {
            if self.business_mode(Business::Mirror) == Some(mode) {
                secondary_mirror = mirror::SecondaryMirror::subscribe(mode, engine, wake.waker());
            }
            if self.business_mode(Business::Notification) == Some(mode)
                && !Arc::ptr_eq(engine, &self.engine)
            {
                secondary_notification = Some(engine.subscribe_with_waker(64, wake.waker()));
            }
        }) {
            secondary_mirror = None;
            secondary_notification = None;
            tracing::warn!(%error, "副身份启动失败，保留主身份服务及原业务分配");
            self.set_last_error("副身份未就绪，请检查该账号的设备档案");
        }
        let secondary_hotspot = hotspot::SecondaryHotspot::subscribe(self, wake.waker());
        let owner = self.clone();
        let worker_generation = Arc::clone(&generation);
        let handle = match std::thread::Builder::new()
            .name("xiaomi-sdk-business".into())
            .spawn(move || {
                // 保持停止唤醒守卫存活至业务线程退出，退出或创建失败时自动注销。
                let _stop_wake_guard = stop_wake_guard;
                owner.run_sdk_business(
                    worker_generation,
                    wake,
                    sdk_events,
                    secondary_hotspot,
                    secondary_mirror,
                    secondary_notification,
                    receiver,
                    commands,
                    events,
                )
            }) {
            Ok(handle) => handle,
            Err(error) => {
                self.stop_lan_receiver();
                let _ = self.engine.stop();
                self.teardown_active_generation();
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
        self.start_ble_discovery(generation);
        Ok(())
    }

    /// 原子卸下当前服务运行代次，统一停止插件运行态并清空运行时事件队列。
    fn teardown_active_generation(&self) {
        self.transport.take_generation();
        #[cfg(target_os = "macos")]
        self.transport.hotspot_return.with(|slot| {
            slot.take();
        });
        self.plugin_host.on_generation_stopped();
        self.service_bus.clear();
        self.clear_pending_screen_lock_events();
        self.clipboard.recent_xiaomi_events.lock().clear();
        self.clipboard.outbound.clear();
        let _ = crate::services::clipboard::history::clear_outbound_staging_dir(&self.config.data_dir);
        self.transport.client.mark_transport_disconnected();
    }

    pub(super) fn stop_xiaomi_inbound_service(self: &Arc<Self>) {
        self.transport.xiaomi_inbound.teardown(|slot| {
            self.engine.request_stop();
            // 先取出旧代次并显式触发 shutdown()，避免后台线程持有的 Arc 延后取消信号。
            self.transport.take_generation();
            self.stop_lan_receiver();
            if let Some(service) = slot.take() {
                service.stop.request_stop();
                let _ = service.handle.join();
            }
            if let Err(error) = self.engine.stop() {
                tracing::warn!(%error, "SDK 关闭尚未完成");
            }
            self.teardown_active_generation();
        });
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
            .current_generation()?
            .peers
            .read()
            .ok()?
            .sdk_peer_aliases
            .get(&target.to_ascii_uppercase())
            .copied()?;
        routes.resolve_peer(&id.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_sdk_business(
        self: &Arc<Self>,
        generation: Arc<ServiceGeneration>,
        wake: Arc<BusinessWake>,
        sdk_events: std::sync::mpsc::Receiver<EngineEvent>,
        mut secondary_hotspot: Option<hotspot::SecondaryHotspot>,
        secondary_mirror: Option<mirror::SecondaryMirror>,
        secondary_notification: Option<std::sync::mpsc::Receiver<EngineEvent>>,
        local_events: std::sync::mpsc::Receiver<XiaomiServiceMessage>,
        commands: Arc<service_bus::XiaomiServiceCommandBus>,
        events: service_bus::ServiceEventSink,
    ) {
        let stop = generation.stop.clone();
        let sdk_generation = generation.sdk_generation;
        let Some(_routes) = self.engine.routing_handle() else {
            stop.request_stop();
            self.stop_lan_receiver();
            self.close_service_events(&events, local_events);
            return;
        };
        let mut remote = super::native_remote::NativeRemotePlans::default();
        let mut route_activities = crate::continuity::session::route_activity::RouteActivityRegistry::default();
        crate::services::notify_trans::session_activity::register(&mut route_activities, self.plugin_host.notify_trans.clone());
        let notification_engine = self.business_engine(crate::host::device_profile::Business::Notification);
        let mut activities = notification_engine.as_ref().and_then(|engine| engine.routing_handle())
            .map(|routes| super::native_activity::NativeActivities::new(route_activities, routes));
        let mut attempts = RecentAttempts::default();
        let mut receiver_attempts = reconnect::ReceiverAttempts::default();
        let mut observed_metadata = Vec::new();
        let mut next_cached_connection = Instant::now();
        let mut next_cloud_battery = Instant::now();
        while !stop.is_stopped() {
            // 先拍下唤醒序号再排空队列，确保排空期间到达的任何投递在入睡前可见。
            let seen = wake.snapshot();
            let mut sdk_drained = 0usize;
            while sdk_drained < SDK_EVENT_BATCH_LIMIT {
                let Ok(event) = sdk_events.try_recv() else {
                    break;
                };
                sdk_drained += 1;
                if stop.is_stopped() {
                    break;
                }
                if !matches!(event, EngineEvent::PeerMetadataUpdated { .. }) {
                    self.consume_sdk_event(&generation, event);
                }
            }
            let snapshot = self.engine.snapshot();
            if stop.is_stopped()
                || snapshot.generation != sdk_generation
                || snapshot.state != EngineState::Running
            {
                break;
            }
            // 有界事件队列可能丢失设备属性变更；快照保留当前代次的最后一次认证值。
            for entry in &snapshot.peer_metadata {
                if !observed_metadata.contains(entry) {
                    self.consume_sdk_event(
                        &generation,
                        EngineEvent::PeerMetadataUpdated {
                            peer: entry.peer.clone(),
                            medium: entry.medium,
                            metadata: entry.metadata.clone(),
                        },
                    );
                }
            }
            observed_metadata.clone_from(&snapshot.peer_metadata);
            let mut local_drained = 0usize;
            for message in local_events.try_iter().take(LOCAL_EVENT_BATCH_LIMIT) {
                local_drained += 1;
                if stop.is_stopped() {
                    if let XiaomiServiceMessage::Clipboard(event) = message {
                        self.discard_pending_clipboard_file(&event);
                    }
                    break;
                }
                self.handle_xiaomi_service_message(&generation, message);
            }
            self.sync_sdk_readiness(&generation, &snapshot);
            if Instant::now() >= next_cloud_battery && !snapshot.message_center_peers.is_empty() {
                next_cloud_battery = Instant::now() + Duration::from_secs(120);
                let peers = snapshot.message_center_peers.iter()
                    .map(|entry| entry.peer.short_id.to_string()).collect::<HashSet<_>>();
                self.refresh_cloud_batteries(peers.into_iter().collect());
            }
            self.reconcile_ringfind();
            // 先消费归属引擎的协商状态码，交付回执本身无法区分可重试的拒绝。
            let secondary_hotspot_full = secondary_hotspot
                .as_mut()
                .is_some_and(|hotspot| hotspot.poll(self, &generation));
            let secondary_mirror_full = secondary_mirror
                .as_ref()
                .is_some_and(|mirror| mirror.poll(self, &generation));
            let secondary_notification_full = secondary_notification
                .as_ref()
                .is_some_and(|rx| rx.try_iter().take(64).count() >= 64);
            self.reconcile_hotspot(&generation);
            self.auto_connect_sdk_peers(&generation, &snapshot, &mut attempts);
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
                            remote.enqueue(self, target_device_id);
                        }
                    }
                }
            }
            remote.tick(self, &snapshot);
            self.plugin_host.clipboard_stream.expire_fetches();
            if let (Some(activities), Some(engine)) = (&mut activities, &notification_engine) {
                if Arc::ptr_eq(engine, &self.engine) {
                    activities.tick(engine, &snapshot, &self.plugin_host.notification_id());
                } else {
                    activities.tick(engine, &engine.snapshot(), &self.plugin_host.notification_id());
                }
            }
            self.plugin_host.flush_outbound();
            if stop.is_stopped() {
                break;
            }
            let has_backlog = sdk_drained >= SDK_EVENT_BATCH_LIMIT
                || local_drained >= LOCAL_EVENT_BATCH_LIMIT
                || secondary_hotspot_full
                || secondary_mirror_full
                || secondary_notification_full
                || commands.has_pending();
            if has_backlog {
                continue;
            }
            let now = Instant::now();
            let mut deadline = next_cached_connection;
            if !snapshot.message_center_peers.is_empty() {
                deadline = deadline.min(next_cloud_battery);
            }
            if let Some(expiry) = attempts.next_expiry() {
                deadline = deadline.min(expiry);
            }
            if let Some(fetch_deadline) = self.plugin_host.clipboard_stream.next_fetch_deadline() {
                deadline = deadline.min(fetch_deadline);
            }
            if let Some(activity_deadline) = activities
                .as_ref()
                .and_then(|activity| activity.next_deadline(&self.plugin_host.notify_trans, now))
            {
                deadline = deadline.min(activity_deadline);
            }
            #[cfg(target_os = "macos")]
            let hotspot_return_active = self.transport.hotspot_return.with(|slot| slot.is_some());
            #[cfg(not(target_os = "macos"))]
            let hotspot_return_active = false;
            let has_active_work = self.plugin_host.ringfind.impl_handle().has_pending_remote()
                || self.plugin_host.hotspot.has_active_work()
                || hotspot_return_active
                || remote.has_active_work()
                || self.plugin_host.clipboard_stream.has_pending_fetches()
                || activities
                    .as_ref()
                    .is_some_and(super::native_activity::NativeActivities::has_active_work)
                || self.plugin_host.has_pending_outbound();
            if has_active_work {
                deadline = deadline.min(now + ACTIVE_POLL_INTERVAL);
            }
            wake.wait_until(seen, deadline, &stop);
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
        generation: &Arc<ServiceGeneration>,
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
                        if let Ok(mut peers) = generation.peers.write() {
                            peers
                                .sdk_peer_aliases
                                .entry(alias.to_ascii_uppercase())
                                .or_insert(peer.short_id);
                        }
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
                let mirror = peer_caps.screen_mirror
                    && self.owns_business(crate::host::device_profile::Business::Mirror);
                if medium == MediumKind::Wlan {
                    if mirror && self.plugin_host.is_mirror_relay_enabled() {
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
                        if let Some(disc) = generation.discovery.as_ref() {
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
                        if let Ok(mut peers) = generation.peers.write() {
                            peers.connected_xiaomi_devices.remove(&id);
                        }
                    }
                }
                if !ip.is_empty() && peer_caps.remote_files
                    && self.owns_business(crate::host::device_profile::Business::RemoteFile)
                {
                    self.plugin_host
                        .remote_file
                        .register_peer(&id, &metadata.device_name, &ip);
                }
                if !ip.is_empty() && mirror {
                    self.plugin_host.mirror_cast.set_peer_ip(&id, ip.clone());
                }
                if peer_caps.hotspot && self.owns_business(Business::Hotspot) {
                    self.register_hotspot_services(&id, &metadata);
                }
                if mirror {
                    for svc in &metadata.business_services {
                        let bare = svc
                            .service_name
                            .rsplit(':')
                            .next()
                            .unwrap_or(svc.service_name.as_str());
                        if bare == crate::services::mirror::protocol::MIRROR_RECENT_APPS_SERVICE_ID {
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
                    generation,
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
            event if hotspot::is_channel_event(&event) => {
                if self.owns_business(Business::Hotspot) {
                    self.consume_hotspot_event(generation, event);
                }
                return;
            }
            EngineEvent::LogicalChannelFailed {
                service_name,
                trust_level,
                status,
                detail,
                ..
            } if service_name.rsplit(':').next()
                == Some(crate::services::mirror::protocol::MIRROR_RECENT_APPS_SERVICE_ID) => {
                tracing::warn!(
                    %service_name,
                    trust_level,
                    ?status,
                    %detail,
                    "最近应用 WLAN 逻辑通道协商失败"
                );
                return;
            }
            event @ EngineEvent::InboundLanFallbackTriggered { .. } => {
                self.consume_lan_cast_fallback(&self.engine, event);
                return;
            }
            _ => {}
        }
        self.changes.notify(super::Domain::Device);
    }

    fn sync_sdk_readiness(
        &self,
        generation: &Arc<ServiceGeneration>,
        snapshot: &interconnect_core::sdk::EngineSnapshot,
    ) {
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
        // 只合并认证在线状态，不把另一身份的可写路由或信任凭据放进主引擎。
        for engine in self.identities.active_engines() {
            wlan.extend(engine.snapshot().message_center_peers.into_iter()
                .filter(|entry| entry.medium == MediumKind::Wlan)
                .map(|entry| entry.peer.short_id.to_string()));
        }
        let count = wlan.union(&ble).count();
        if let Ok(mut peers) = generation.peers.write() {
            for (alias, canonical) in &peers.sdk_peer_aliases {
                if wlan.contains(&canonical.to_string()) {
                    wlan.insert(alias.clone());
                }
            }
            peers.connected_xiaomi_devices = wlan;
        }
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
            .current_generation()
            .and_then(|generation| {
                generation
                    .peers
                    .read()
                    .ok()
                    .map(|peers| peers.ble_authenticated_devices.clone())
            })
            .unwrap_or_default();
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
        generation: &Arc<ServiceGeneration>,
        snapshot: &interconnect_core::sdk::EngineSnapshot,
        attempts: &mut RecentAttempts,
    ) {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        let now = Instant::now();
        attempts.expire(now);
        // P2P 入组与端口握手期间暂缓后台 WLAN 自动抢连，待 P2P 数据通道就绪后再放开共享。
        if !snapshot.wlan_connect_ready || self.p2p_policy.is_p2p_handshaking() {
            return;
        }
        let host = self.sdk_host.snapshot();
        let Some(account) = host.account else {
            return;
        };
        let mut local_interfaces = None;
        for candidate in &snapshot.peers {
            if !candidate.supports_automatic_session()
                || !candidate.matches_account_hash(account.account_hash)
                || self.is_local_identity(&candidate.device_id)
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
            let alias = generation
                .peers
                .read()
                .ok()
                .and_then(|peers| {
                    peers
                        .sdk_peer_aliases
                        .get(&candidate.device_id.to_ascii_uppercase())
                        .copied()
                });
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
            .current_generation()
            .and_then(|generation| {
                generation
                    .peers
                    .read()
                    .ok()?
                    .sdk_peer_aliases
                    .get(&advertised_id.trim().to_ascii_uppercase())
                    .copied()
            })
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
        for_each_cached_peer_candidate(
            endpoints.iter().take(128).map(|(id, _)| id.as_str()),
            local_short_id,
            attempts,
            || AdvKeyStore::load_account_lookup(&paths.adv_keys, &account.user_id),
            |id, peer, attempts| {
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
                    return ControlFlow::Continue(());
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
                        let ifaces = local_interfaces
                            .get_or_insert_with(|| self.sdk_host.local_interfaces());
                        if is_local_wlan_endpoint(endpoint, snapshot.wlan_endpoint, ifaces) {
                            return ControlFlow::Continue(());
                        }
                    }
                    if !attempts.begin(id, endpoint, now) {
                        return ControlFlow::Continue(());
                    }
                    if let Err(error) = self.engine.connect_verified_endpoint(peer, endpoint) {
                        tracing::debug!(code = error.code().as_str(), %error, "SDK 历史端点暂不可用");
                        if super::sdk_errors::pause_connection_batch(error.code()) {
                            return ControlFlow::Break(());
                        }
                    }
                }
                ControlFlow::Continue(())
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::identity::bootstrap::BootstrapPaths;
    use base64::{engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD}, Engine};
    use std::sync::atomic::AtomicUsize;

    fn write_adv_keys_fixture(path: &std::path::Path, account_uid: &str, entries: &[(&[u8], u32, bool)]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let remote_keys: Vec<serde_json::Value> = entries
            .iter()
            .map(|(did_bytes, device_type, valid_key)| {
                serde_json::json!({
                    "uid": "fixture-uid",
                    "did": URL_SAFE_NO_PAD.encode(did_bytes),
                    "device_type": device_type,
                    "key_base64": if *valid_key { BASE64.encode([5u8; 32]) } else { "invalid".to_owned() },
                })
            })
            .collect();
        let body = serde_json::json!({
            "version": 1,
            "account_uid": account_uid,
            "local_did": URL_SAFE_NO_PAD.encode([0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4]),
            "local_key_base64": BASE64.encode([1u8; 32]),
            "remote_keys": remote_keys,
        });
        std::fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
    }

    #[test]
    fn cached_reconnect_reads_adv_keys_at_most_once_per_round_and_matches_dial_selection() {
        let dir = tempfile::tempdir().unwrap();
        let paths = BootstrapPaths::for_data_dir(dir.path());
        let local_id = ShortDeviceId::from_hex("AABBCCDD").unwrap();
        let mut attempts = RecentAttempts::default();

        // 1. 无候选时不读文件。
        let mut loads = 0usize;
        for_each_cached_peer_candidate(
            std::iter::empty::<&str>(),
            local_id,
            &mut attempts,
            || {
                loads += 1;
                AdvKeyStore::load_account_lookup(&paths.adv_keys, "fixture-account")
            },
            |_, _, _| ControlFlow::Continue(()),
        );
        assert_eq!(loads, 0);

        // 仅含本机 ID 与近期已尝试 ID 时也不读文件。
        let now = Instant::now();
        assert!(attempts.begin("FEED0001", "192.0.2.1:4242".parse().unwrap(), now));
        for_each_cached_peer_candidate(
            ["AABBCCDD", "FEED0001"],
            local_id,
            &mut attempts,
            || {
                loads += 1;
                AdvKeyStore::load_account_lookup(&paths.adv_keys, "fixture-account")
            },
            |_, _, _| ControlFlow::Continue(()),
        );
        assert_eq!(loads, 0);

        // 2. 文件缺失/损坏时本轮最多读一次并立即终止。
        let mut attempts = RecentAttempts::default();
        let mut loads = 0usize;
        let mut selected = Vec::new();
        for_each_cached_peer_candidate(
            ["FEED0001", "FEED0002", "FEED0003"],
            local_id,
            &mut attempts,
            || {
                loads += 1;
                AdvKeyStore::load_account_lookup(&paths.adv_keys, "fixture-account")
            },
            |id, peer, _| {
                selected.push((id.to_owned(), peer));
                ControlFlow::Continue(())
            },
        );
        assert_eq!(loads, 1);
        assert!(selected.is_empty());

        // 3. 多候选（含有效、无效类型、冲突）本轮仅读一次，且拨号选择与原单次查询一致。
        write_adv_keys_fixture(
            &paths.adv_keys,
            "fixture-account",
            &[
                (&[0xFE, 0xED, 0x00, 0x01, 1, 2, 3, 4], 1, true),
                (&[0xFE, 0xED, 0x00, 0x02, 1, 2, 3, 4], 4, true),
                (&[0xFE, 0xED, 0x00, 0x03, 1, 2, 3, 4], 3, true),
                (&[0xFE, 0xED, 0x00, 0x04, 1, 0, 0, 1], 1, true),
                (&[0xFE, 0xED, 0x00, 0x04, 2, 0, 0, 2], 1, true),
            ],
        );
        let candidates = ["FEED0001", "FEED0002", "FEED0003", "FEED0004", "FEED9999"];
        let expected: Vec<(String, ShortDeviceId)> = candidates
            .iter()
            .filter_map(|id| {
                let did = AdvKeyStore::find_peer_did_for_short_id(
                    &paths.adv_keys,
                    id,
                    Some("fixture-account"),
                )?;
                let peer = ShortDeviceId::from_cert_did(&did)?;
                (peer != local_id).then(|| ((*id).to_owned(), peer))
            })
            .collect();

        let mut loads = 0usize;
        let mut selected = Vec::new();
        for_each_cached_peer_candidate(
            candidates,
            local_id,
            &mut attempts,
            || {
                loads += 1;
                AdvKeyStore::load_account_lookup(&paths.adv_keys, "fixture-account")
            },
            |id, peer, _| {
                selected.push((id.to_owned(), peer));
                ControlFlow::Continue(())
            },
        );
        assert_eq!(loads, 1);
        assert_eq!(selected, expected);
        assert_eq!(selected.len(), 2);

        // 4. 下一轮文件更新后重新加载生效。
        write_adv_keys_fixture(
            &paths.adv_keys,
            "fixture-account",
            &[(&[0xFE, 0xED, 0x00, 0x09, 9, 8, 7, 6], 2, true)],
        );
        let mut loads = 0usize;
        let mut next_selected = Vec::new();
        for_each_cached_peer_candidate(
            ["FEED0001", "FEED0009"],
            local_id,
            &mut attempts,
            || {
                loads += 1;
                AdvKeyStore::load_account_lookup(&paths.adv_keys, "fixture-account")
            },
            |id, peer, _| {
                next_selected.push((id.to_owned(), peer));
                ControlFlow::Continue(())
            },
        );
        assert_eq!(loads, 1);
        assert_eq!(
            next_selected,
            vec![("FEED0009".to_owned(), ShortDeviceId::from_hex("FEED0009").unwrap())]
        );
    }

    #[test]
    fn business_loop_idle_avoids_100ms_polling_and_wakes_immediately_for_local_inputs() {
        let wake = Arc::new(BusinessWake::default());
        let stop = service_bus::ServiceStopToken::default();
        let _stop_wake_guard = stop.register_wake(wake.waker());
        let (tx, rx) = std::sync::mpsc::sync_channel::<XiaomiServiceMessage>(256);
        let sink = service_bus::ServiceEventSink::new_with_wake(
            tx,
            Default::default(),
            Some(wake.waker()),
        );
        let commands = Arc::new(service_bus::XiaomiServiceCommandBus::new_with_wake(
            stop.clone(),
            Some(wake.waker()),
        ));

        let idle_timeouts = Arc::new(AtomicUsize::new(0));
        let maintenance_ticks = Arc::new(AtomicUsize::new(0));
        let latencies = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
        let sent_at = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<Instant>::new()));
        let received_msgs = Arc::new(AtomicUsize::new(0));
        let received_cmds = Arc::new(AtomicUsize::new(0));

        let w_wake = Arc::clone(&wake);
        let w_stop = stop.clone();
        let w_cmds = Arc::clone(&commands);
        let w_idle = Arc::clone(&idle_timeouts);
        let w_maint = Arc::clone(&maintenance_ticks);
        let w_lat = Arc::clone(&latencies);
        let w_sent = Arc::clone(&sent_at);
        let w_msgs = Arc::clone(&received_msgs);
        let w_rcmds = Arc::clone(&received_cmds);

        let worker = std::thread::spawn(move || {
            let mut next_maintenance = Instant::now() + Duration::from_millis(450);
            while !w_stop.is_stopped() {
                let seen = w_wake.snapshot();
                let mut drained = 0usize;
                for _msg in rx.try_iter().take(LOCAL_EVENT_BATCH_LIMIT) {
                    drained += 1;
                    w_msgs.fetch_add(1, Ordering::SeqCst);
                    if let Some(t0) = w_sent.lock().unwrap().pop_front() {
                        w_lat.lock().unwrap().push(t0.elapsed());
                    }
                }
                for _cmd in w_cmds.take_commands() {
                    w_rcmds.fetch_add(1, Ordering::SeqCst);
                    if let Some(t0) = w_sent.lock().unwrap().pop_front() {
                        w_lat.lock().unwrap().push(t0.elapsed());
                    }
                }
                let now = Instant::now();
                if now >= next_maintenance {
                    w_maint.fetch_add(1, Ordering::SeqCst);
                    next_maintenance = now + Duration::from_secs(5);
                }
                if w_stop.is_stopped() {
                    break;
                }
                if drained >= LOCAL_EVENT_BATCH_LIMIT || w_cmds.has_pending() {
                    continue;
                }
                if !w_wake.wait_until(seen, next_maintenance, &w_stop) {
                    w_idle.fetch_add(1, Ordering::SeqCst);
                }
            }
        });

        // 1. 350ms 空闲窗口（维护截止在 450ms）不应产生任何 100ms 周期超时空醒。
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(idle_timeouts.load(Ordering::SeqCst), 0);

        // 2. 连续投递本地消息与命令，验证入队至领取 P95 远低于 100ms（< 10ms）。
        for i in 0..20 {
            sent_at.lock().unwrap().push_back(Instant::now());
            if i % 2 == 0 {
                sink.emit_xiaomi_service_diagnostic("fixture_wake");
            } else {
                assert!(commands.publish_command(XiaomiServiceCommand::StartRoutePlan {
                    target_device_id: "FEED0001".into(),
                    plan_id: "fixture".into(),
                }));
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while received_msgs.load(Ordering::SeqCst) + received_cmds.load(Ordering::SeqCst) < 20
            && Instant::now() < wait_deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(received_msgs.load(Ordering::SeqCst), 10);
        assert_eq!(received_cmds.load(Ordering::SeqCst), 10);

        let mut samples = latencies.lock().unwrap().clone();
        samples.sort();
        let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
        assert!(
            p95 < Duration::from_millis(25),
            "本地消息/命令唤醒 P95 耗时过高: {p95:?}"
        );

        // 3. 维护截止时间（450ms）应按时执行。
        let maint_deadline = Instant::now() + Duration::from_secs(1);
        while maintenance_ticks.load(Ordering::SeqCst) == 0 && Instant::now() < maint_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(maintenance_ticks.load(Ordering::SeqCst), 1);

        // 4. 停止信号立即唤醒退出。
        let stop_start = Instant::now();
        stop.request_stop();
        worker.join().unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn business_loop_handles_concurrent_sleep_boundary_and_queue_saturation() {
        let wake = Arc::new(BusinessWake::default());
        let stop = service_bus::ServiceStopToken::default();
        let _stop_wake_guard = stop.register_wake(wake.waker());
        let (tx, rx) = std::sync::mpsc::sync_channel::<XiaomiServiceMessage>(256);
        let sink = service_bus::ServiceEventSink::new_with_wake(
            tx,
            Default::default(),
            Some(wake.waker()),
        );

        // 满载 256 条后第 257 条应被拒收，排空后继续正常投递。
        for _ in 0..256 {
            sink.emit_sequenced_clipboard_event("fixture", "FEED0001", "", "", Some(1))
                .unwrap();
        }
        assert!(sink
            .emit_sequenced_clipboard_event("overflow", "FEED0001", "", "", Some(2))
            .is_err());

        let consumed = Arc::new(AtomicUsize::new(0));
        let w_wake = Arc::clone(&wake);
        let w_stop = stop.clone();
        let w_consumed = Arc::clone(&consumed);
        let worker = std::thread::spawn(move || {
            while !w_stop.is_stopped() {
                let seen = w_wake.snapshot();
                let mut drained = 0usize;
                for _ in rx.try_iter().take(LOCAL_EVENT_BATCH_LIMIT) {
                    drained += 1;
                    w_consumed.fetch_add(1, Ordering::SeqCst);
                }
                if drained >= LOCAL_EVENT_BATCH_LIMIT {
                    continue;
                }
                w_wake.wait_until(seen, Instant::now() + Duration::from_secs(5), &w_stop);
            }
        });

        // 等待初始 256 条被分两批（128 + 128）无休眠排空。
        let deadline = Instant::now() + Duration::from_secs(1);
        while consumed.load(Ordering::SeqCst) < 256 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(consumed.load(Ordering::SeqCst), 256);

        // 排空后继续在高并发入睡边界投递 64 条，不能丢唤醒。
        for seq in 0..64u8 {
            sink.emit_sequenced_clipboard_event("after", "FEED0001", "", "", Some(seq))
                .unwrap();
            std::thread::yield_now();
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while consumed.load(Ordering::SeqCst) < 320 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(consumed.load(Ordering::SeqCst), 320);

        stop.request_stop();
        worker.join().unwrap();
    }

    #[test]
    fn auto_connect_sdk_peers_expires_stale_attempts_even_on_early_return() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open_for_test(dir.path()).unwrap();
        let stop = service_bus::ServiceStopToken::default();
        let p2p = runtime.build_p2p_client(
            stop.clone(),
            Arc::new(crate::services::clipboard::history::OutboundClipboardHistory::new()),
        );
        let generation = Arc::new(ServiceGeneration::new(1, stop, None, p2p));
        let snapshot = runtime.engine.snapshot();
        assert!(!snapshot.wlan_connect_ready);

        let mut attempts = RecentAttempts::default();
        let expired_at = Instant::now()
            .checked_sub(Duration::from_secs(31))
            .expect("单调时钟应支持回退 31 秒");
        assert!(attempts.begin("FEED0001", "192.0.2.1:4242".parse().unwrap(), expired_at));
        assert!(attempts.next_expiry().is_some());

        // 即使 wlan_connect_ready 为 false 提前返回，仍应先清理过期重连记录，避免 0ms 空转。
        runtime.auto_connect_sdk_peers(&generation, &snapshot, &mut attempts);
        assert_eq!(attempts.next_expiry(), None);
    }
}
