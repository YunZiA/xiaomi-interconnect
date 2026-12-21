//! 业务服务装配宿主。每个 Runtime 拥有独立的 PluginHost，协议线程通过
//! `SessionBindings` 中注入的业务分发端口处理所属认证路由的载荷，不查询全局宿主。

use std::sync::Arc;
use crate::continuity::netbus::session_registry::{SessionHandle, RoutePolicy};

use crate::continuity::networking::registry::{LocalCapabilities, PropertyRegistry};
use crate::services::aiot_action::{AiotActionService, CastSessionBridge};
use crate::services::deviceprofile::DeviceProfileService;
use crate::services::handoff::service::HandoffService;
use crate::services::hotspot::HotspotService;
use crate::services::kv_sync::KvSyncService;
use crate::services::messenger::MessengerService;
use crate::services::mirror::lyra_adv::crc16_miplay_id;
use crate::services::mirror::protocol::MirrorCastChannelService;
use crate::services::mirror::session::CastSession;
use crate::services::mirror::signaling::MiPlaySignalingService;
use crate::services::notify_trans::NotifyTransService;
use crate::services::remote_file::RemoteFileService;
use crate::services::ringfind::service::RingFindService;
use crate::services::shared_channel::server::SharedChannelService;
use crate::services::synergy::protocol::SynergyService;
use crate::services::InterconnectService;
use crate::services::rpc_adapters::{self, RpcPayload};

/// 业务发件口只依赖当前代次的邮箱与主动开通能力；原生模式不交出可写认证表。
pub(crate) trait BusinessOutbox {
    fn is_active(&self) -> bool;
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId>;
    fn active_routes(&self) -> Vec<(String, String)>;
    fn service_key(&self, service: &str) -> String;
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender>;
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>>;
    fn broadcast_payload(&self, service: &str, payload: Vec<u8>) -> Result<usize, interconnect_core::sdk::ChannelSendError>;
}

impl BusinessOutbox for SessionHandle {
    fn is_active(&self) -> bool { SessionHandle::is_active(self) }
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId> { SessionHandle::active_peers(self) }
    fn active_routes(&self) -> Vec<(String, String)> { self.routes.active() }
    fn service_key(&self, service: &str) -> String { SessionHandle::service_key(self, service) }
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender> { self.routes.sender_for(peer, service) }
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> { SessionHandle::send_or_open_channel(self, peer, service, payload) }
    fn broadcast_payload(&self, service: &str, payload: Vec<u8>) -> Result<usize, interconnect_core::sdk::ChannelSendError> { self.routes.broadcast_payload(service, payload) }
}

impl BusinessOutbox for interconnect_core::sdk::EngineRoutes {
    fn is_active(&self) -> bool { self.is_active() }
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId> { self.active_peers() }
    fn active_routes(&self) -> Vec<(String, String)> { self.active_routes() }
    fn service_key(&self, service: &str) -> String { self.service_key(service) }
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender> { self.sender_for(peer, service) }
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> { self.send_or_open_channel(peer, service, payload) }
    fn broadcast_payload(&self, service: &str, payload: Vec<u8>) -> Result<usize, interconnect_core::sdk::ChannelSendError> { self.broadcast_payload(service, payload) }
}

/// 持有所有插件业务服务实例的宿主容器。
pub struct PluginHost {
    pub shared_channel: Arc<SharedChannelService>,
    pub ringfind: Arc<RingFindService>,
    pub deviceprofile: Arc<DeviceProfileService>,
    pub notify_trans: Arc<NotifyTransService>,
    pub messenger: Arc<MessengerService>,
    pub handoff: Arc<HandoffService>,
    pub kv_sync: Arc<KvSyncService>,
    pub aiot: Arc<AiotActionService>,
    /// 用于 Lyra/MiPlay 投屏的 `com.milink.service:miplayService` 信令处理器。
    pub miplay_signaling: Arc<MiPlaySignalingService>,
    /// `com.xiaomi.mirror:cast` 信令与反控处理器（`duo.screen.*` / `MessageConvert`）。
    pub mirror_cast: Arc<MirrorCastChannelService>,
    /// 预先绑定好 [`MiPlayCastSink`] 的投屏会话协调器。
    pub cast: Arc<CastSession>,
    pub synergy: Arc<SynergyService>,
    /// `com.xiaomi.hyperConnect:LyraAccountApService` 一键手机热点控制器。
    pub hotspot: Arc<HotspotService>,
    /// `com.milink.service:DistributedFile` + `MiDFS/SMB` + `Mirror 65538` 远程文件管理服务。
    pub remote_file: Arc<RemoteFileService>,
    /// 如实向对端设备上报的本地 Networking 属性表。
    pub properties: Arc<PropertyRegistry>,
    /// 投屏与应用流转有效开关（受总开关与投屏分项开关共同控制）。
    mirror_relay_enabled: std::sync::atomic::AtomicBool,
    sessions: std::sync::Mutex<SessionHandle>,
    native_engine: std::sync::Mutex<std::sync::Weak<interconnect_core::sdk::InterconnectEngine>>,
    route_policy: Arc<RoutePolicy>,
    pub(crate) registry: Arc<interconnect_core::sdk::ServiceRegistry>,
    pub(crate) clipboard_stream: Arc<crate::services::clipboard::channel_adapter::ClipboardChannelAdapter>,
    outbound_services: Vec<Arc<dyn crate::services::PeerOutboundService>>,
}

impl PluginHost {
    /// 独立测试宿主使用隔离的业务缓存目录。
    #[cfg(test)]
    pub fn new(local_device_id: impl Into<String>) -> Arc<Self> {
        let fallback_name = crate::paths::local_hostname()
            .unwrap_or_else(|| crate::paths::default_device_name().to_string());
        let data_dir =
            std::env::temp_dir().join(format!("plugin-fixture-{}", uuid::Uuid::new_v4()));
        Self::with_notification_service(
            local_device_id,
            fallback_name,
            NotifyTransService::new(),
            &data_dir,
            Arc::new(crate::runtime::service_bus::RuntimeServiceBus::default()),
        )
    }

    /// 所有持久化业务服务均使用宿主注入的数据目录。
    pub fn with_data_dir(
        local_device_id: impl Into<String>,
        local_device_name: impl Into<String>,
        data_dir: &std::path::Path,
        service_bus: Arc<crate::runtime::service_bus::RuntimeServiceBus>,
    ) -> Arc<Self> {
        Self::with_notification_service(
            local_device_id,
            local_device_name,
            NotifyTransService::with_history_path(data_dir.join("notification_history.json")),
            data_dir,
            service_bus,
        )
    }

    fn with_notification_service(
        local_device_id: impl Into<String>,
        local_device_name: impl Into<String>,
        notify_trans: NotifyTransService,
        data_dir: &std::path::Path,
        service_bus: Arc<crate::runtime::service_bus::RuntimeServiceBus>,
    ) -> Arc<Self> {
        let local_device_id = local_device_id.into();
        let local_device_name = local_device_name.into();

        let ring_active_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ring_flag_for_hook = Arc::clone(&ring_active_flag);
        let ring_impl = Arc::new_cyclic(|weak: &std::sync::Weak<crate::services::ringfind::service::RingFindShareChannelImpl>| {
            let weak = weak.clone();
            crate::services::ringfind::service::RingFindShareChannelImpl::new(Arc::new(
                move |device_name: &str| {
                    crate::host::notify::ringfind_alert(device_name);
                    let active = weak.clone();
                    let timeout = weak.clone();
                    crate::host::ring_audio::start_ring_alert_loop(
                        Arc::clone(&ring_flag_for_hook),
                        Arc::new(move || {
                            active.upgrade().is_some_and(|ring| ring.is_ringing())
                        }),
                        Arc::new(move || {
                            if let Some(ring) = timeout.upgrade() {
                                ring.stop_for_timeout();
                            }
                        }),
                    );
                },
            ))
        });
        let ringfind = Arc::new(RingFindService::new(ring_impl));
        let deviceprofile = Arc::new(DeviceProfileService::new());

        let mut shared_channel = SharedChannelService::new();
        RingFindService::attach_to_shared_channel(&ringfind, &mut shared_channel);
        shared_channel.register_handler(deviceprofile.clone());

        let notify_trans = Arc::new(notify_trans);
        let (cast_session, miplay_sink) = CastSession::with_miplay_sink();
        let cast = Arc::new(cast_session);
        let miplay_id = crc16_miplay_id(&local_device_id);
        let mut local_caps = local_capabilities();
        if !local_device_name.trim().is_empty() {
            local_caps.device_name = local_device_name.clone();
            local_caps.real_device_name = local_device_name.clone();
        }
        let miplay_signaling =
            Arc::new(MiPlaySignalingService::new(miplay_id, "00:00:00:00:00:00"));
        let mirror_cast = Arc::new(MirrorCastChannelService::new(
            local_device_id.clone(),
            local_caps.device_name.clone(),
        ));
        {
            let cast_for_ready = Arc::clone(&cast);
            let sink_for_ready = Arc::clone(&miplay_sink);
            let mirror_cast_for_ip = Arc::clone(&mirror_cast);
            miplay_signaling.set_display_ready_callback(Arc::new(
                move |peer_id, ready, _client_info| {
                    let ip = if ready.ip_address.trim().is_empty()
                        || ready.ip_address.trim() == "0.0.0.0"
                    {
                        mirror_cast_for_ip
                            .peer_ip(peer_id)
                            .unwrap_or_else(|| peer_id.to_string())
                    } else {
                        ready.ip_address.trim().to_string()
                    };
                    if let Some(enc_key) = &ready.encrypt_key {
                        let key_str = String::from_utf8_lossy(enc_key)
                            .trim_end_matches('\0')
                            .to_string();
                        if !key_str.is_empty() {
                            let call_key = crate::services::mirror::protocol::MiPlayCallKey {
                                aes_key: key_str.clone(),
                                aes_iv: key_str.clone(),
                                auth_key: key_str,
                            };
                            sink_for_ready.set_auth_params_for(peer_id, Some(call_key.clone()));
                            sink_for_ready.set_auth_params_for(&ip, Some(call_key));
                        }
                    }
                    let endpoint = format!("{ip}:{}", ready.display_port);
                    cast_for_ready
                        .start_cast_for_peer(Some(peer_id), &endpoint)
                        .map_err(|err| anyhow::anyhow!(err.to_string()))
                },
            ));
            let sink_for_ratio = Arc::clone(&miplay_sink);
            miplay_signaling.set_aspect_ratio_callback(Arc::new(move |peer_id, ratio| {
                sink_for_ratio.set_screen_aspect_ratio_for(peer_id, ratio);
            }));
        }
        {
            let cast_for_mirror = Arc::clone(&cast);
            let sink_for_mirror = Arc::clone(&miplay_sink);
            let mirror_cast_for_ready = Arc::clone(&mirror_cast);
            mirror_cast.set_screen_ready_callback(Arc::new(move |peer_id, cfg, peer_ip| {
                let target_ip = peer_ip.unwrap_or(peer_id);
                let audio_on = mirror_cast_for_ready.is_audio_to_sink_for(peer_id);
                sink_for_mirror.set_audio_enabled_for(peer_id, audio_on);
                sink_for_mirror.set_audio_enabled_for(target_ip, audio_on);
                let ratio = cfg.aspect_ratio();
                if ratio > 0.0 {
                    sink_for_mirror.set_screen_aspect_ratio_for(peer_id, ratio);
                    sink_for_mirror.set_screen_aspect_ratio_for(target_ip, ratio);
                }
                if cfg.miplay_auth_params.is_some() {
                    sink_for_mirror.set_auth_params_for(peer_id, cfg.miplay_auth_params.clone());
                    sink_for_mirror.set_auth_params_for(target_ip, cfg.miplay_auth_params.clone());
                }
                let endpoint = format!("{target_ip}:{}", cfg.rtsp_port);
                cast_for_mirror
                    .start_cast_for_peer(Some(peer_id), &endpoint)
                    .map_err(|err| anyhow::anyhow!(err.to_string()))
            }));
            let sink_for_resize = Arc::clone(&miplay_sink);
            let mirror_cast_for_resize = Arc::clone(&mirror_cast);
            mirror_cast.set_screen_resize_callback(Arc::new(move |peer_id, cfg| {
                let ratio = cfg.aspect_ratio();
                if ratio > 0.0 {
                    sink_for_resize.set_screen_aspect_ratio_for(peer_id, ratio);
                    if let Some(ip) = mirror_cast_for_resize.peer_ip(peer_id) {
                        sink_for_resize.set_screen_aspect_ratio_for(&ip, ratio);
                        sink_for_resize.request_idr_for(&ip);
                    }
                    sink_for_resize.request_idr_for(peer_id);
                }
            }));
            let cast_for_close = Arc::clone(&cast);
            mirror_cast.set_screen_closed_callback(Arc::new(move |peer_id, screen_id| {
                if screen_id == 0 {
                    cast_for_close.stop_device(peer_id);
                }
            }));
        }
        let aiot = Arc::new(AiotActionService::new());
        aiot.set_mirror_bridge(Arc::new(CastSessionBridge::new(Arc::clone(&cast))));
        let remote_file = Arc::new(RemoteFileService::new(local_device_id.clone(), data_dir));
        let mirror_for_remote = mirror_cast.clone();
        remote_file.set_connect_handler(Arc::new(move |device_id| {
            mirror_for_remote.queue_enable_dist_file_broadcast();
            let _ = service_bus.send(crate::runtime::service_bus::XiaomiServiceCommand::StartRoutePlan {
                target_device_id: device_id.to_string(),
                plan_id: crate::services::remote_file::orchestrator::ROUTE_PLAN_ID.into(),
            });
        }));
        let outbound_services: Vec<Arc<dyn crate::services::PeerOutboundService>> =
            vec![mirror_cast.clone(), remote_file.clone()];

        let route_policy = Arc::new(RoutePolicy::new(
            &[("car-cast", "cast"), ("NotificationTrans", "notifi_trans"), ("UniversalClipboard", "universalClipboard")],
            &["miMessenger", "miHandoff", "DistDatabaseService", "LyraAccountApService"],
        ));
        let messenger = Arc::new(MessengerService::new(local_device_id.clone()));
        let shared_channel = Arc::new(shared_channel);
        let handoff = Arc::new(HandoffService::new());
        let kv_sync = Arc::new(KvSyncService::new(local_device_id.clone()));
        let hotspot = Arc::new(HotspotService::new());
        let registry = Arc::new(interconnect_core::sdk::ServiceRegistry::default());
        let clipboard_stream = crate::services::clipboard::channel_adapter::ClipboardChannelAdapter::register(&registry)
            .expect("剪贴板数据通道注册应唯一");
        crate::services::messenger::channel_adapter::register(&registry, messenger.clone())
            .expect("Messenger 服务注册应唯一");
        rpc_adapters::register(&registry, "com.milink.service:shared_channel", shared_channel.clone())
            .expect("共享通道注册应唯一");
        registry.set_wlan_profile("com.milink.service:shared_channel", interconnect_core::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x10, 0x30],
            compatible_socket_response: true,
            ..Default::default()
        }).expect("共享通道线路配置有效");
        rpc_adapters::register(&registry, "com.milink.service:miHandoff", handoff.clone())
            .expect("接续服务注册应唯一");
        rpc_adapters::register(&registry, "com.milink.service:DistDatabaseService", kv_sync.clone())
            .expect("KV 服务注册应唯一");
        rpc_adapters::register(&registry, "com.xiaomi.hyperConnect:LyraAccountApService", hotspot.clone())
            .expect("热点服务注册应唯一");
        rpc_adapters::register(&registry, "com.milink.service:aiAction", aiot.clone())
            .expect("AIoT 服务注册应唯一");
        rpc_adapters::register(&registry, "com.milink.service:miplayService", miplay_signaling.clone())
            .expect("MiPlay 信令服务注册应唯一");
        crate::services::mirror::channel_adapter::register_native(&registry, cast.clone(), mirror_cast.clone())
            .expect("投屏服务注册应唯一");
        registry.set_wlan_profile("com.xiaomi.mirror:cast", interconnect_core::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x10, 0x30],
            compatible_socket_response: true,
            allow_unwrapped_rpc: true,
            ..Default::default()
        }).expect("投屏通道线路配置有效");
        crate::services::remote_file::channel_adapter::register_native(&registry, remote_file.clone())
            .expect("远程文件控制服务注册应唯一");
        let notification_local_id = remote_file.clone();
        crate::services::notify_trans::rpc_handler::register(&registry, notify_trans.clone(), Arc::new(move || notification_local_id.local_device_id()))
            .expect("通知 RPC 服务注册应唯一");
        crate::services::remote_file::stream::register(&registry, remote_file.clone())
            .expect("远程文件数据流注册应唯一");
        let host = Arc::new(Self {
            shared_channel,
            ringfind,
            deviceprofile,
            notify_trans,
            messenger,
            handoff,
            kv_sync,
            aiot,
            miplay_signaling,
            mirror_cast,
            cast,
            synergy: Arc::new(SynergyService::new()),
            hotspot,
            remote_file,
            properties: Arc::new(PropertyRegistry::for_linux(&local_caps)),
            mirror_relay_enabled: std::sync::atomic::AtomicBool::new(true),
            sessions: std::sync::Mutex::new(SessionHandle::new(route_policy.clone())),
            native_engine: std::sync::Mutex::new(std::sync::Weak::new()),
            route_policy,
            registry,
            clipboard_stream,
            outbound_services,
        });
        let weak_host = Arc::downgrade(&host);
        miplay_sink.set_window_context(Arc::new(crate::services::mirror::wgpu_window::MirrorSessionContext {
            cast: Arc::downgrade(&host.cast),
            mirror_cast: Arc::downgrade(&host.mirror_cast),
            signaling: Arc::downgrade(&host.miplay_signaling),
            data_dir: Some(data_dir.to_path_buf()),
            flush: Some(Arc::new(move || { if let Some(host) = weak_host.upgrade() { host.flush_outbound(); } })),
        }));
        host
    }

    pub(crate) fn session_handle(&self) -> SessionHandle {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn bind_native_engine(&self, engine: &Arc<interconnect_core::sdk::InterconnectEngine>) {
        *self.native_engine.lock().unwrap() = Arc::downgrade(engine);
    }

    fn native_routes(&self) -> Option<interconnect_core::sdk::EngineRoutes> {
        self.native_engine.lock().unwrap().upgrade()?.routing_handle()
    }

    /// 每次服务装配发布新句柄，并永久失效旧运行代次的所有克隆。
    pub(crate) fn begin_session_generation(&self) -> SessionHandle {
        let mut current = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        current.invalidate();
        let next = SessionHandle::new(self.route_policy.clone());
        *current = next.clone();
        next
    }

    pub(crate) fn route_policy(&self) -> Arc<RoutePolicy> {
        self.route_policy.clone()
    }

    pub(crate) fn install_session_generation(&self, next: SessionHandle) {
        let mut current = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        current.invalidate();
        *current = next;
    }

    pub(crate) fn invalidate_sessions(&self) {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
    }

    /// 热更新本机设备名称到属性表与投屏控制通道。
    pub fn set_local_device_name(&self, name: &str) {
        self.properties.set_device_name(name);
        self.mirror_cast.set_local_device_name(name);
    }

    /// 当前是否允许投屏与应用流转（同时受总开关与投屏流转分项开关约束）。
    pub fn is_mirror_relay_enabled(&self) -> bool {
        self.mirror_relay_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// 更新投屏与应用流转有效开关状态。
    pub fn set_mirror_relay_enabled(&self, enabled: bool) {
        self.mirror_relay_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
        for service in ["miHandoff", "miplayService", "cast"] {
            let _ = self.registry.set_enabled(service, enabled);
            if !enabled {
                self.session_handle().close_service(service);
            }
        }
    }

    /// 镜像到设备信息 `business_services` 中的服务名称列表。
    pub fn business_service_names(&self) -> [&'static str; 9] {
        [
            self.shared_channel.service_name(),
            self.ringfind.service_name(),
            self.deviceprofile.service_name(),
            self.messenger.service_name(),
            self.handoff.service_name(),
            self.miplay_signaling.service_name(),
            self.mirror_cast.service_name(),
            self.hotspot.service_name(),
            self.remote_file.service_name(),
        ]
    }
    /// 宿主当前已挂载服务的组合能力位掩码。
    pub fn aggregate_service_mask(&self) -> u32 {
        self.ringfind.service_mask()
            | self.deviceprofile.service_mask()
            | self.notify_trans.service_mask()
            | self.registry.capability_mask()
            | self.miplay_signaling.service_mask()
            | self.mirror_cast.service_mask()
            | self.remote_file.service_mask()
    }

    /// 在业务通道协商完成后注册出站邮箱，通道关闭时由守卫注销。
    pub(crate) fn register_route_sender(
        &self,
        peer: &str,
        service: &str,
    ) -> crate::continuity::netbus::session_registry::PluginRouteGuard {
        self.session_handle().routes.register(peer, service)
    }

    /// 业务队列由唯一的宿主入口收集。只有具备相应服务的路由才可消费该队列。
    pub(crate) fn flush_route(&self, peer: &str, service: &str) -> usize {
        let native = self.native_routes().map_or(0, |routes| self.flush_route_for_generation(&routes, peer, service));
        native + self.flush_route_for_generation(&self.session_handle(), peer, service)
    }

    pub(crate) fn flush_route_for_generation(&self, sessions: &impl BusinessOutbox, peer: &str, service: &str) -> usize {
        let key = sessions.service_key(service);
        let Some(provider) = self
            .outbound_services
            .iter()
            .find(|provider| provider.service_name() == key)
        else {
            return 0;
        };
        let Some(sender) = sessions.sender_for(peer, service) else {
            return 0;
        };
        let mut pending = Vec::new();
        let mut delivered = 0;
        for packet in provider.take_peer_outbound(peer) {
            if !pending.is_empty() {
                pending.push(packet);
                continue;
            }
            match sender.send(packet) {
                Ok(()) => delivered += 1,
                Err(error) => pending.push(error.into_payload()),
            }
        }
        provider.restore_peer_outbound(peer, pending);
        delivered
    }

    pub(crate) fn flush_cast_broadcast(&self) -> usize {
        if let Some(routes) = self.native_routes() {
            let count = self.flush_cast_broadcast_for_generation(&routes);
            if count > 0 { return count; }
        }
        self.flush_cast_broadcast_for_generation(&self.session_handle())
    }

    pub(crate) fn flush_cast_broadcast_for_generation(&self, sessions: &impl BusinessOutbox) -> usize {
        if !sessions.active_routes().iter().any(|(_, service)| service == "cast") {
            return 0;
        }
        let mut delivered = 0;
        let mut pending = Vec::new();
        for packet in self.mirror_cast.drain_broadcast_outbound() {
            if !pending.is_empty() {
                pending.push(packet);
                continue;
            }
            match sessions.broadcast_payload("cast", packet) {
                Ok(count) => delivered += count,
                Err(error) => pending.push(error.into_payload()),
            }
        }
        self.mirror_cast.requeue_broadcast_outbound(pending);
        delivered
    }

    pub(crate) fn flush_hotspot_for(&self, peer: &str) -> usize {
        if let Some(routes) = self.native_routes() { return self.flush_hotspot_for_generation(&routes, peer); }
        self.flush_hotspot_for_generation(&self.session_handle(), peer)
    }

    fn flush_hotspot_for_generation(&self, sessions: &impl BusinessOutbox, peer: &str) -> usize {
        use crate::continuity::netbus::peer::ShortDeviceId;
        let Some(id) = ShortDeviceId::from_legacy(peer) else {
            return 0;
        };
        let (delivered, failed) = self.send_rpc_packets(
            sessions, id, "com.xiaomi.hyperConnect:LyraAccountApService",
            self.hotspot.drain_outbound_for(peer), Vec::clone,
        );
        self.hotspot.requeue_outbound_for(peer, failed);
        delivered
    }

    fn flush_peer_services(&self, sessions: &impl BusinessOutbox, peer: crate::continuity::netbus::peer::ShortDeviceId) -> usize {
        let key = peer.to_string();
        let mut delivered = self.flush_hotspot_for_generation(sessions, &key);
        let (count, pending) = self.send_rpc_packets(
            sessions, peer, crate::services::messenger::channel_adapter::SERVICE_NAME,
            self.messenger.drain_outbound_for(&key), Vec::clone,
        );
        delivered += count;
        self.messenger.requeue_outbound_for(&key, pending);
        let (count, pending) = self.send_rpc_packets(
            sessions, peer, "com.milink.service:DistDatabaseService",
            self.kv_sync.take_pending_for(&key), prost::Message::encode_to_vec,
        );
        delivered += count;
        self.kv_sync.requeue_pending_for(&key, pending);
        if self.is_mirror_relay_enabled() {
            let (count, pending) = self.send_rpc_packets(
                sessions, peer, "com.milink.service:miHandoff",
                self.handoff.drain_outbound_for(&key), prost::Message::encode_to_vec,
            );
            delivered += count;
            self.handoff.requeue_outbound_for(&key, pending);
        }
        delivered
    }

    fn send_rpc_packets<T>(
        &self,
        sessions: &impl BusinessOutbox,
        peer: crate::continuity::netbus::peer::ShortDeviceId,
        service: &str,
        packets: Vec<T>,
        encode: impl Fn(&T) -> Vec<u8>,
    ) -> (usize, Vec<T>) {
        let mut pending = Vec::new();
        let mut count = 0;
        for packet in packets {
            if !pending.is_empty() || !self.registry.is_enabled(service) {
                pending.push(packet);
                continue;
            }
            match sessions.send_or_open_channel(peer, service, encode(&packet)) {
                Ok(()) => count += 1,
                Err(_) => pending.push(packet),
            }
        }
        (count, pending)
    }

    /// 精确排空并投递发往指定对等设备的定向插件出站队列（多设备并存时互不串扰）。
    pub fn flush_outbound_for(&self, peer_id: &str) -> usize {
        if let Some(routes) = self.native_routes() { return self.flush_outbound_for_generation(&routes, peer_id); }
        self.flush_outbound_for_generation(&self.session_handle(), peer_id)
    }

    pub(crate) fn flush_outbound_for_generation(&self, sessions: &impl BusinessOutbox, peer_id: &str) -> usize {
        if !sessions.is_active() {
            return 0;
        }
        let canonical = self
            .mirror_cast
            .canonical_peer_for_target(peer_id)
            .unwrap_or_else(|| crate::continuity::netbus::peer::canonical_peer_key(peer_id));
        let mut delivered = crate::continuity::netbus::peer::ShortDeviceId::from_legacy(peer_id)
            .map_or(0, |peer| self.flush_peer_services(sessions, peer));
        for (peer, service) in sessions.active_routes() {
            if peer == canonical || peer.eq_ignore_ascii_case(peer_id.trim()) {
                delivered += self.flush_route_for_generation(sessions, &peer, &service);
            }
        }
        delivered
    }

    /// 排空全部已注册活跃对等设备的出站队列（支持单设备及多设备并发连接）。
    ///
    /// 定向队列仅发往对应设备；尚未分桶的消息只在唯一物理对端时选择目标，避免多设备串包。
    pub fn flush_outbound(&self) -> (usize, usize) {
        if let Some(routes) = self.native_routes() {
            let (mut delivered, failed) = self.flush_outbound_on(&routes);
            // 专用 BLE/P2P 业务仍可持有其已协商数据邮箱，但不能在此建立第二套 WLAN 物理会话。
            let legacy = self.session_handle();
            for (peer, service) in legacy.routes.active() { delivered += self.flush_route_for_generation(&legacy, &peer, &service); }
            return (delivered, failed);
        }
        self.flush_outbound_on(&self.session_handle())
    }

    fn flush_outbound_on(&self, sessions: &impl BusinessOutbox) -> (usize, usize) {
        let mut delivered = self.flush_cast_broadcast_for_generation(sessions);
        let peers = sessions.active_peers();
        for peer in &peers {
            delivered += self.flush_peer_services(sessions, *peer);
        }
        for (peer, service) in sessions.active_routes() {
            delivered += self.flush_route_for_generation(sessions, &peer, &service);
        }
        if let [peer] = peers.as_slice() {
            let (count, pending) = self.send_rpc_packets(
                sessions, *peer, crate::services::messenger::channel_adapter::SERVICE_NAME,
                self.messenger.drain_outbound(), Vec::clone,
            );
            delivered += count;
            self.messenger.requeue_outbound(pending);
            let (count, pending) = self.send_rpc_packets(
                sessions, *peer, "com.xiaomi.hyperConnect:LyraAccountApService",
                self.hotspot.drain_outbound(), Vec::clone,
            );
            delivered += count;
            self.hotspot.requeue_outbound(pending);
        }
        (delivered, 0)
    }

    /// 路由单条入站业务载荷，并返回需在同一路由回发的响应数据包列表。
    pub fn dispatch(&self, service: &str, peer_id: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        let bare = service.rsplit(':').next().unwrap_or(service);
        match bare {
            "shared_channel" => self.shared_channel.handle_rpc_payload(peer_id, payload),
            "deviceprofile" => {
                let mut out = Vec::new();
                if let Some(reply) = self.deviceprofile.handle_data(peer_id, 0, payload) {
                    out.push(reply);
                }
                out
            }
            "ringfind" => {
                let mut out = Vec::new();
                if let Some(reply) =
                    crate::services::shared_channel::router::SharedChannelHandler::handle_data(
                        self.ringfind.as_ref(),
                        peer_id,
                        0,
                        payload,
                    )
                {
                    out.push(reply);
                }
                out
            }
            "notifi_trans" | "NotificationTrans" => {
                if !self.notify_trans.is_relay_enabled() {
                    return Vec::new();
                }
                self.notify_trans
                    .handle_named_topic_packets(peer_id, payload)
            }
            "miMessenger" => {
                if let Err(error) = self.messenger.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "messenger payload rejected");
                }
                self.messenger.drain_outbound_for(peer_id)
            }
            "miHandoff" => {
                if !self.is_mirror_relay_enabled() {
                    return Vec::new();
                }
                self.handoff.handle_rpc_payload(peer_id, payload)
            }
            "DistDatabaseService" => self.kv_sync.handle_rpc_payload(peer_id, payload),
            "miplayService" => {
                if !self.is_mirror_relay_enabled() {
                    return Vec::new();
                }
                self.miplay_signaling.handle_rpc_payload(peer_id, payload)
            }
            "cast" | "car-cast" => {
                if !self.is_mirror_relay_enabled() {
                    return match self.mirror_cast.reject_channel_payload(peer_id, payload) {
                        Ok(replies) => replies,
                        Err(error) => {
                            tracing::debug!(%peer_id, %error, "com.xiaomi.mirror:cast payload rejected");
                            Vec::new()
                        }
                    };
                }
                self.mirror_cast.handle_rpc_payload(peer_id, payload)
            }
            "LyraAccountApService" => self.hotspot.handle_rpc_payload(peer_id, payload),
            "DistributedFile" => self.remote_file.handle_rpc_payload(peer_id, payload),
            "DistributedFileServer" => {
                self.remote_file
                    .handle_data_channel_packet(peer_id, "", payload);
                Vec::new()
            }
            "aiAction" => self.aiot.handle_rpc_payload(peer_id, payload),
            other => {
                tracing::debug!(service = other, %peer_id, "no plugin handles this service");
                Vec::new()
            }
        }
    }

    /// 排空由定时器驱动路径产生的主动外发数据包（RingFind 当前内联回复，Messenger/Handoff/KV 在 [`Self::dispatch`] 中刷新）。
    pub fn drain_side_channels(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
}

/// 从宿主实际探测推导出的真实能力集合，绝不乐观虚报。
pub fn local_capabilities() -> LocalCapabilities {
    let interfaces = crate::continuity::transport::local_medium::local_interfaces().unwrap_or_default();
    let lan = interfaces
        .iter()
        .find(|interface| interface.is_lan_like())
        .map(|interface| interface.address.to_string())
        .unwrap_or_default();
    let local_name = crate::paths::local_hostname()
        .unwrap_or_else(|| crate::paths::default_device_name().to_owned());
    LocalCapabilities {
        ip_addr: lan,
        // 经典蓝牙 RFCOMM：实现已删除，从未接线，Windows 上更没有对应实现。
        // 对端看到 true 会尝试走经典蓝牙再超时回退，故如实上报。
        support_rfcomm: crate::bluetooth::capabilities::CLASSIC_RFCOMM_SUPPORTED,
        // 本端未实现 Wi-Fi Aware/NAN、NetBus P2P/USB 传输与云端中继。
        support_p2p: false,
        support_wifi_aware: false,
        support_usb: false,
        support_cloud_service: false,
        support_link_data: true,
        support_ble_adv_merge: true,
        support_nogroup: false,
        support_ble_apple: false,
        support_remote: true,
        support_dual_core_wear: false,
        lyra_version: 4,
        screen_state: 1,
        device_name: local_name.clone(),
        real_device_name: local_name,
        market_name: "Xiaomi".to_owned(),
        model_name: crate::paths::default_device_name().to_owned(),
        os_version: format!(
            "{} {}",
            crate::paths::platform_name(),
            std::env::consts::ARCH
        ),
        build_region: "cn".to_owned(),
        device_state: 1,
        ..Default::default()
    }
}

/// 通知服务已完成入库，只调用本进程的展示逻辑，避免再次经过接收 API 重复入库。
pub(crate) struct DesktopNotificationSink(pub(crate) std::sync::Weak<crate::runtime::Runtime>);

impl crate::services::notify_trans::NotificationSink for DesktopNotificationSink {
    fn on_notification(
        &self,
        peer_id: &str,
        message: &crate::services::notify_trans::NotificationMessage,
    ) {
        tracing::info!(
            %peer_id,
            package = %message.package_name,
            category = %message.category,
            "forwarded notification received"
        );
        if let Some(runtime) = self.0.upgrade() {
            runtime.present_phone_notification(peer_id, message);
        } else {
            tracing::warn!(
                "Phone notification presentation skipped: process runtime is unavailable"
            );
        }
    }

    fn on_status(&self, status: &crate::services::notify_trans::ClientStatus) {
        if let Some(runtime) = self.0.upgrade() {
            runtime.report_notify_trans_status(status.clone());
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::protocol::{MirrorCastMessage, ProtoCommand};

    #[test]
    fn multi_peer_flush_outbound_delivers_isolated_mirror_packets_without_dropping() {
        let host = PluginHost::new("LOCAL_PC_01");
        let route_a = host.register_route_sender("PEER_PHONE_A", "cast");
        let route_b = host.register_route_sender("PEER_TABLET_B", "cast");

        let cmd_a = MirrorCastMessage::Command(ProtoCommand {
            screen_id: 0,
            down: true,
            command_type: 1,
        });
        let cmd_b = MirrorCastMessage::Command(ProtoCommand {
            screen_id: 0,
            down: true,
            command_type: 2,
        });
        host.mirror_cast.queue_message_for("PEER_PHONE_A", &cmd_a);
        host.mirror_cast.queue_message_for("PEER_TABLET_B", &cmd_b);

        // 单设备定向 flush 只排空目标设备，不影响另一台设备。
        let delivered_a = host.flush_outbound_for("PEER_PHONE_A");
        assert_eq!(delivered_a, 1);
        let received_a = route_a.take_pending();
        assert_eq!(received_a.len(), 1);
        assert!(route_b.take_pending().is_empty());

        // 全局 flush 在 2 台设备并存时仍准确排空剩余设备，不静默滞留。
        let (delivered_rest, failed) = host.flush_outbound();
        assert_eq!(delivered_rest, 1);
        assert_eq!(failed, 0);
        let received_b = route_b.take_pending();
        assert_eq!(received_b.len(), 1);
        assert_ne!(received_a[0], received_b[0]);

        // 注销设备后不向已断开连接发送。
        drop(route_a);
        host.mirror_cast.queue_message_for("PEER_PHONE_A", &cmd_a);
        assert_eq!(host.flush_outbound_for("PEER_PHONE_A"), 0);
    }

    #[test]
    fn ai_action_dispatch_and_hotspot_targeted_queue_work_through_plugin_host() {
        let host = PluginHost::new("LOCAL_PC_01");
        let req = serde_json::json!({
            "type": crate::services::aiot_action::urn::STOP_MIRROR_CAST,
            "action_request_id": "req-1",
            "action_callback_uri": "content://callback/1"
        });
        let replies = host.dispatch(
            "com.milink.service:aiAction",
            "PEER_PHONE_A",
            &serde_json::to_vec(&req).unwrap(),
        );
        assert_eq!(replies.len(), 1);
        let parsed: crate::services::aiot_action::AiActionResult =
            serde_json::from_slice(&replies[0]).unwrap();
        assert_eq!(parsed.response_id, "req-1");

        let peer_id =
            crate::continuity::netbus::peer::ShortDeviceId::from_legacy("AABBCCDD").unwrap();
        let peer = crate::continuity::netbus::peer::PeerIdentity {
            short_id: peer_id,
            cert_did: "test-cert-did".to_owned(),
            endpoint: None,
        };
        let sess = host.session_handle().register(&peer).unwrap();
        host.hotspot.queue_query_networking_status_for("aabbccdd");
        assert_eq!(host.flush_outbound_for("AABBCCDD"), 1);
        let open_reqs = sess.take_open_requests();
        assert_eq!(open_reqs.len(), 1);
        assert_eq!(open_reqs[0].sender.take_pending().len(), 1);

        host.hotspot.queue_query_linked_devices();
        let (delivered, _) = host.flush_outbound();
        assert_eq!(delivered, 1);
        assert_eq!(open_reqs[0].sender.take_pending().len(), 1);
    }
}
