//! 业务服务装配宿主。每个 Runtime 拥有独立的 PluginHost，协议线程通过
//! SDK 注册表和按代次注入的专用业务端口处理所属路由的载荷，不查询全局宿主。

use std::sync::Arc;
use crate::continuity::netbus::session_registry::SessionHandle;
use interconnect_core::sdk::RoutePolicy;

use crate::continuity::networking::registry::{LocalCapabilities, PropertyRegistry};
use crate::services::aiot_action::{AiotActionService, CastSessionBridge};
use crate::services::deviceprofile::DeviceProfileService;
use crate::host::device_profile::DeviceMode;
use crate::host::lock_policy::LatchMutex;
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

mod routed;

/// 业务发件口只依赖当前代次的邮箱与主动开通能力；原生模式不交出可写认证表。
pub(crate) trait BusinessOutbox {
    fn is_active(&self) -> bool;
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId>;
    fn active_routes(&self) -> Vec<(String, String)>;
    fn service_key(&self, service: &str) -> String;
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender>;
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>>;
}

impl BusinessOutbox for SessionHandle {
    fn is_active(&self) -> bool { SessionHandle::is_active(self) }
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId> { SessionHandle::active_peers(self) }
    fn active_routes(&self) -> Vec<(String, String)> { self.routes.active() }
    fn service_key(&self, service: &str) -> String { SessionHandle::service_key(self, service) }
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender> { self.routes.sender_for(peer, service) }
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> { SessionHandle::send_or_open_channel(self, peer, service, payload) }
}

impl BusinessOutbox for interconnect_core::sdk::EngineRoutes {
    fn is_active(&self) -> bool { self.is_active() }
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId> { self.active_peers() }
    fn active_routes(&self) -> Vec<(String, String)> { self.active_routes() }
    fn service_key(&self, service: &str) -> String { self.service_key(service) }
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender> { self.sender_for(peer, service) }
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> { self.send_or_open_channel(peer, service, payload) }
}

/// 并存原生 WLAN 路线时，旧装配层只能消费已经协商完成的 P2P 邮箱。
/// 缺失邮箱意味着未投递，不能请求新的旧物理会话子通道。
struct EstablishedP2pOutbox<'a>(&'a SessionHandle);

impl BusinessOutbox for EstablishedP2pOutbox<'_> {
    fn is_active(&self) -> bool { self.0.is_active() }
    fn active_peers(&self) -> Vec<crate::continuity::netbus::peer::ShortDeviceId> {
        self.active_routes().into_iter()
            .filter_map(|(peer, _)| crate::continuity::netbus::peer::ShortDeviceId::from_legacy(&peer))
            .collect::<std::collections::HashSet<_>>().into_iter().collect()
    }
    fn active_routes(&self) -> Vec<(String, String)> { self.0.routes.active() }
    fn service_key(&self, service: &str) -> String { self.0.service_key(service) }
    fn sender_for(&self, peer: &str, service: &str) -> Option<interconnect_core::sdk::ChannelSender> {
        self.0.routes.sender_for(peer, service)
    }
    fn send_or_open_channel(&self, peer: crate::continuity::netbus::peer::ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> {
        let Some(sender) = self.sender_for(&peer.to_string(), service) else { return Err(payload); };
        sender.send(payload).map_err(interconnect_core::sdk::ChannelSendError::into_payload)
    }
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
    /// `com.xiaomi.trustservice:mitrustservice` 跨端解锁 QuickAuth Side-A 处理器。
    pub trust_service: Arc<crate::services::trust_service::TrustService>,
    /// 预先绑定好 [`MiPlayCastSink`] 的投屏会话协调器。
    pub cast: Arc<CastSession>,
    pub synergy: Arc<SynergyService>,
    /// `com.xiaomi.hyperConnect:LyraAccountApService` 一键手机热点控制器。
    pub hotspot: Arc<HotspotService>,
    /// `com.milink.service:DistributedFile` + `MiDFS/SMB` + `Mirror 65538` 远程文件管理服务。
    pub remote_file: Arc<RemoteFileService>,
    /// Windows Dokan 2 虚拟盘挂载与卸载生命周期管理器。
    #[cfg(target_os = "windows")]
    pub virtual_drive_manager: Arc<crate::services::remote_file::windows::VirtualDriveManager>,
    /// 如实向对端设备上报的本地 Networking 属性表。
    pub properties: Arc<PropertyRegistry>,
    /// 投屏与应用流转有效开关（受总开关与投屏分项开关共同控制）。
    mirror_relay_enabled: std::sync::atomic::AtomicBool,
    sessions: LatchMutex<SessionHandle>,
    native_engine: LatchMutex<std::sync::Weak<interconnect_core::sdk::InterconnectEngine>>,
    secondary_engines: LatchMutex<Vec<std::sync::Weak<interconnect_core::sdk::InterconnectEngine>>>,
    notification_id: Arc<LatchMutex<String>>,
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
            DeviceMode::XiaomiPc,
        )
    }

    /// 所有持久化业务服务均使用宿主注入的数据目录。
    pub fn with_data_dir(
        local_device_id: impl Into<String>,
        local_device_name: impl Into<String>,
        data_dir: &std::path::Path,
        service_bus: Arc<crate::runtime::service_bus::RuntimeServiceBus>,
    ) -> Arc<Self> {
        Self::with_data_dir_for_mode(
            local_device_id,
            local_device_name,
            data_dir,
            service_bus,
            DeviceMode::XiaomiPc,
        )
    }

    /// 按设备身份装配业务服务。MiTrustService 仅属于类型 4，MacBook 不登记该线路。
    pub fn with_data_dir_for_mode(
        local_device_id: impl Into<String>,
        local_device_name: impl Into<String>,
        data_dir: &std::path::Path,
        service_bus: Arc<crate::runtime::service_bus::RuntimeServiceBus>,
        mode: DeviceMode,
    ) -> Arc<Self> {
        Self::with_notification_service(
            local_device_id,
            local_device_name,
            NotifyTransService::with_history_path(data_dir.join("notification_history.json")),
            data_dir,
            service_bus,
            mode,
        )
    }

    fn with_notification_service(
        local_device_id: impl Into<String>,
        local_device_name: impl Into<String>,
        notify_trans: NotifyTransService,
        data_dir: &std::path::Path,
        service_bus: Arc<crate::runtime::service_bus::RuntimeServiceBus>,
        mode: DeviceMode,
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
        let deviceprofile = Arc::new(DeviceProfileService::new().with_battery_provider(Arc::new(|| {
            crate::platform::battery::local_battery().map(|(level, charging)| (level, u8::from(charging)))
        })));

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
        mirror_cast.set_local_device_mode(mode);
        {
            let cast_for_ready = Arc::clone(&cast);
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
                    let auth = ready.encrypt_key.as_ref().and_then(|enc_key| {
                        let key_str = String::from_utf8_lossy(enc_key)
                            .trim_end_matches('\0')
                            .to_string();
                        (!key_str.is_empty()).then(|| crate::services::mirror::protocol::MiPlayCallKey {
                                aes_key: key_str.as_bytes().to_vec(),
                                aes_iv: key_str.as_bytes().to_vec(),
                                auth_key: key_str.into_bytes(),
                        })
                    });
                    let endpoint = format!("{ip}:{}", ready.display_port);
                    let operation = cast_for_ready.admit_display(peer_id, &ip).ok_or_else(|| anyhow::anyhow!("投屏操作已撤销"))?;
                    cast_for_ready
                        .start_cast_for_operation_with_auth(Some(peer_id), &endpoint, &operation, Some(auth))
                        .map_err(|err| anyhow::anyhow!(err.to_string()))
                },
            ));
            let sink_for_ratio = Arc::clone(&miplay_sink);
            miplay_signaling.set_aspect_ratio_callback(Arc::new(move |peer_id, ratio| {
                sink_for_ratio.set_screen_aspect_ratio_for(peer_id, ratio);
            }));
        }
        {
            crate::services::mirror::session::display_ready::register_screen_ready(
                &mirror_cast, Arc::clone(&cast),
            );
            let sink_for_resize = Arc::clone(&miplay_sink);
            mirror_cast.set_screen_resize_callback(Arc::new(move |peer_id, cfg| {
                let key = crate::services::mirror::protocol::MirrorScreenKey::new(peer_id,cfg);
                sink_for_resize.update_screen(&key,Some(cfg.aspect_ratio()));
            }));
            let cast_for_close = Arc::clone(&cast);
            mirror_cast.set_screen_closed_callback(Arc::new(move |key| {
                cast_for_close.stop_screen(key);
            }));
        }
        let aiot = Arc::new(AiotActionService::new());
        aiot.set_mirror_bridge(Arc::new(CastSessionBridge::new(Arc::clone(&cast))));
        let remote_file = Arc::new(RemoteFileService::new(local_device_id.clone(), data_dir));
        #[cfg(target_os = "windows")]
        let virtual_drive_manager = Arc::new(
            crate::services::remote_file::windows::VirtualDriveManager::new(),
        );
        #[cfg(target_os = "windows")]
        {
            let manager_for_disconnect = virtual_drive_manager.clone();
            let remote_for_disconnect = Arc::downgrade(&remote_file);
            remote_file.set_mount_disconnect_handler(Arc::new(move |device_id| {
                let _ = manager_for_disconnect.unmount_device(device_id);
                if let Some(remote) = remote_for_disconnect.upgrade() {
                    remote.set_local_mount_path(device_id, None);
                }
            }));
        }
        let remote_feedback = Arc::downgrade(&remote_file);
        let mirror_for_remote = mirror_cast.clone();
        let bus_for_wake = Arc::clone(&service_bus);
        let business_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            bus_for_wake.wake_business_loop();
        });
        notify_trans.set_business_wake(Arc::clone(&business_wake));
        remote_file.set_business_wake(Arc::clone(&business_wake));
        remote_file.set_connect_handler(Arc::new(move |device_id| {
            if service_bus.send(crate::runtime::service_bus::XiaomiServiceCommand::StartRoutePlan {
                target_device_id: device_id.to_string(),
                plan_id: crate::services::remote_file::orchestrator::ROUTE_PLAN_ID.into(),
            }) {
                mirror_for_remote.queue_enable_dist_file_broadcast();
            } else if let Some(service) = remote_feedback.upgrade() {
                service.record_channel_error(device_id, "互联服务未运行或命令队列已满");
            }
        }));
        let outbound_services: Vec<Arc<dyn crate::services::PeerOutboundService>> =
            vec![mirror_cast.clone(), remote_file.clone()];

        let route_policy = Arc::new(RoutePolicy::new(
            &[("car-cast", "cast"), ("NotificationTrans", "notifi_trans"), ("UniversalClipboard", "universalClipboard")],
            &["miMessenger", "miHandoff", "DistDatabaseService", "LyraAccountApService", "RecentApps"],
        ));
        let messenger = Arc::new(MessengerService::new(local_device_id.clone()));
        let shared_channel = Arc::new(shared_channel);
        let handoff = Arc::new(HandoffService::new(local_device_id.clone()));
        let kv_sync = Arc::new(KvSyncService::new(local_device_id.clone()));
        let hotspot = Arc::new(HotspotService::new());
        hotspot.set_business_wake(Arc::clone(&business_wake));
        let registry = Arc::new(interconnect_core::sdk::ServiceRegistry::default());
        let clipboard_stream = crate::services::clipboard::channel_adapter::ClipboardChannelAdapter::register(&registry)
            .expect("剪贴板数据通道注册应唯一");
        crate::services::messenger::channel_adapter::register(&registry, messenger.clone())
            .expect("Messenger 服务注册应唯一");
        rpc_adapters::register(&registry, "com.milink.service:shared_channel", shared_channel.clone())
            .expect("共享通道注册应唯一");
        let mut shared_channel_profile = crate::services::auxiliary_wlan_profile(0x30, false);
        // 为 30 秒响铃状态窗口内的 BLE 回退保留时间。
        shared_channel_profile.outbound_open_timeout = std::time::Duration::from_secs(10);
        registry
            .set_wlan_profile("com.milink.service:shared_channel", shared_channel_profile)
            .expect("共享通道线路配置有效");
        rpc_adapters::register(&registry, "com.milink.service:miHandoff", handoff.clone())
            .expect("接续服务注册应唯一");
        let mut handoff_profile = crate::services::auxiliary_wlan_profile(0x30, true);
        handoff_profile.accept_p2p_upgrade_fallback = true;
        registry
            .set_wlan_profile("com.milink.service:miHandoff", handoff_profile)
            .expect("接续通道线路配置有效");
        rpc_adapters::register(&registry, "com.milink.service:DistDatabaseService", kv_sync.clone())
            .expect("KV 服务注册应唯一");
        registry
            .set_wlan_profile(
                "com.milink.service:DistDatabaseService",
                crate::services::auxiliary_wlan_profile(0x10, true),
            )
            .expect("KV 同步通道线路配置有效");
        crate::services::upgrade_continuity::register(&registry)
            .expect("UpgradeContinuityService 兼容线路注册应唯一");
        rpc_adapters::register(&registry, "com.xiaomi.hyperConnect:LyraAccountApService", hotspot.clone())
            .expect("热点服务注册应唯一");
        registry.set_wlan_profile("com.xiaomi.hyperConnect:LyraAccountApService", interconnect_core::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x10, 0x28, 0x30],
            default_wire_trust: 0x30,
            // 为开启热点时的信任等级降级与 BLE GATT 回退预留时间预算。
            outbound_open_timeout: std::time::Duration::from_secs(10),
            compatible_socket_response: true,
            allow_unwrapped_rpc: true,
            accept_p2p_upgrade_fallback: true,
            ..Default::default()
        }).expect("热点通道线路配置有效");
        rpc_adapters::register(&registry, "com.milink.service:aiAction", aiot.clone())
            .expect("AIoT 服务注册应唯一");
        let mut aiot_profile = crate::services::auxiliary_wlan_profile(0x30, true);
        aiot_profile.accept_p2p_upgrade_fallback = true;
        registry
            .set_wlan_profile("com.milink.service:aiAction", aiot_profile)
            .expect("AIoT 通道线路配置有效");
        rpc_adapters::register(&registry, "com.milink.service:miplayService", miplay_signaling.clone())
            .expect("MiPlay 信令服务注册应唯一");
        registry.set_wlan_profile("com.milink.service:miplayService", interconnect_core::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: crate::services::OFFICIAL_AUXILIARY_WIRE_TRUST_LEVELS.to_vec(),
            default_wire_trust: 0x30,
            compatible_socket_response: true,
            accept_p2p_upgrade_fallback: true,
            ..Default::default()
        }).expect("MiPlay 信令线路配置有效");
        crate::services::mirror::channel_adapter::register_native(&registry, cast.clone(), mirror_cast.clone())
            .expect("投屏服务注册应唯一");
        crate::services::mirror::channel_adapter::configure_wlan_profile(
            &registry,
            mode,
            true,
        ).expect("投屏通道线路配置有效");
        // 先登记再按身份启用，避免 Runtime 在 MacBook 与类型 4 之间切换后丢失线路。
        let trust_service = crate::services::trust_service::TrustService::new(
            local_device_id.clone(),
            data_dir.to_path_buf(),
        );
        let unlock_gate_mirror = mirror_cast.clone();
        trust_service.set_unlock_gate(Arc::new(move |peer| {
            unlock_gate_mirror.unlock_request_pending(peer)
        }));
        crate::services::trust_service::register(&registry, trust_service.clone())
            .expect("MiTrustService 兼容线路注册应唯一");
        registry
            .set_enabled(
                crate::services::trust_service::SERVICE,
                mode.supports_phone_unlock(),
            )
            .expect("MiTrustService 身份开关应有效");
        crate::services::mirror::recent_apps::register_native(&registry, mirror_cast.clone())
            .expect("最近应用服务注册应唯一");
        registry.set_wlan_profile("com.xiaomi.mirror:RecentApps", interconnect_core::sdk::WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x10, 0x28, 0x30],
            default_wire_trust: 0x10,
            outbound_open_timeout: std::time::Duration::from_secs(10),
            compatible_socket_response: true,
            allow_unwrapped_rpc: true,
            accept_p2p_upgrade_fallback: true,
            ..Default::default()
        }).expect("最近应用通道线路配置有效");
        crate::services::remote_file::channel_adapter::register_native(&registry, remote_file.clone())
            .expect("远程文件控制服务注册应唯一");
        let notification_id = Arc::new(LatchMutex::new(remote_file.local_device_id()));
        let notification_local_id = notification_id.clone();
        crate::services::notify_trans::rpc_handler::register(&registry, notify_trans.clone(), Arc::new(move || notification_local_id.with(|id| id.clone())))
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
            trust_service,
            cast,
            synergy: Arc::new(SynergyService::new()),
            hotspot,
            remote_file,
            #[cfg(target_os = "windows")]
            virtual_drive_manager,
            properties: Arc::new(PropertyRegistry::for_linux(&local_caps)),
            mirror_relay_enabled: std::sync::atomic::AtomicBool::new(true),
            sessions: LatchMutex::new(SessionHandle::new(route_policy.clone())),
            native_engine: LatchMutex::new(std::sync::Weak::new()),
            secondary_engines: Default::default(),
            notification_id,
            route_policy,
            registry,
            clipboard_stream,
            outbound_services,
        });
        let weak_host = Arc::downgrade(&host);
        miplay_sink.set_window_context(Arc::new(
            crate::services::mirror::wgpu_window::MirrorSessionContext::for_host(
                Arc::downgrade(&host.cast),
                Arc::downgrade(&host.mirror_cast),
                Arc::downgrade(&host.miplay_signaling),
                data_dir.to_path_buf(),
                Arc::new(move || { if let Some(host) = weak_host.upgrade() { host.flush_outbound(); } }),
            )
            .with_subprocess_window(true),
        ));
        host
    }

    pub(crate) fn session_handle(&self) -> SessionHandle {
        self.sessions.with(|sessions| sessions.clone())
    }

    pub(crate) fn bind_native_engine(&self, engine: &Arc<interconnect_core::sdk::InterconnectEngine>) {
        let weak = Arc::downgrade(engine);
        self.native_engine.with(|slot| *slot = weak);
    }

    /// 绑定投屏播放态与无线直连驱动/速率协调器联动：
    /// 任一投屏进入 `Streaming` 时开启全局禁后台无线扫描与投屏优先带宽退让，全部流退出时恢复。
    pub(crate) fn bind_mirror_p2p_hooks(
        &self,
        p2p_driver: Arc<dyn interconnect_core::driver_api::wifi_p2p::WifiP2pDriver>,
        p2p_policy: Arc<interconnect_core::sdk::P2pPolicy>,
    ) {
        self.cast.set_streaming_observer(move |streaming| {
            p2p_driver.set_background_scan_suppressed(streaming);
            p2p_policy.rate_coordinator().set_mirror_streaming(streaming);
        });
        self.cast.notify_streaming_state();
    }

    pub(super) fn set_notification_id(&self, value: String) {
        self.notification_id.with(|id| *id = value);
    }

    pub(super) fn notification_id(&self) -> String {
        self.notification_id.with(|id| id.clone())
    }

    pub(super) fn bind_secondary(&self, engine: &Arc<interconnect_core::sdk::InterconnectEngine>) {
        self.secondary_engines.with(|all| {
            all.retain(|weak| weak.upgrade().is_some_and(|e| e.stop_token().is_some()));
            all.push(Arc::downgrade(engine));
        });
    }

    fn service_enabled(&self, service: &str) -> bool {
        self.registry.is_enabled(service) || self.secondary_engines.with(|all| {
            all.iter().filter_map(std::sync::Weak::upgrade).any(|engine|
                engine.stop_token().is_some_and(|s| !s.is_stopped()) && engine.registry().is_enabled(service))
        })
    }

    fn native_routes(&self) -> Option<routed::RoutedOutbox> {
        let mut routes = routed::RoutedOutbox::default();
        routes.add(self.native_engine.with(|slot| slot.upgrade())?);
        for weak in self.secondary_engines.with(|all| all.clone()) {
            if let Some(engine) = weak.upgrade() { routes.add(engine); }
        }
        routes.is_active().then_some(routes)
    }

    /// 每次服务装配发布新句柄，并永久失效旧运行代次的所有克隆。
    pub(crate) fn begin_session_generation(&self) -> SessionHandle {
        let next = SessionHandle::new(self.route_policy.clone());
        self.sessions.with(|current| {
            current.invalidate();
            *current = next.clone();
        });
        next
    }

    pub(crate) fn route_policy(&self) -> Arc<RoutePolicy> {
        self.route_policy.clone()
    }

    pub(crate) fn invalidate_sessions(&self) {
        self.sessions.with(|current| current.invalidate());
    }

    /// 服务运行代次结束时统一失效会话并清理全部插件运行态。
    pub(crate) fn on_generation_stopped(&self) {
        self.invalidate_sessions();
        self.deviceprofile.clear_peer_status();
        self.clipboard_stream.clear_generation();
        self.ringfind.impl_handle().clear_remote();
        self.hotspot.clear_runtime_state();
        self.notify_trans.clear_reported_statuses();
        self.cast.stop();
        self.mirror_cast.clear_sessions();
        self.trust_service.cancel_all_auth();
        self.miplay_signaling.clear_sessions();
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
        self.set_mirror_ownership(enabled, true);
    }

    /// 投屏的全局偏好与主引擎准入分开，归属副身份时仍需让共享业务对象工作。
    pub(super) fn set_mirror_ownership(&self, enabled: bool, primary: bool) {
        self.mirror_relay_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
        let enabled = enabled && primary;
        // AIoT 当前唯一真实的动作是投屏，兼容入口同样受投屏开关约束。
        for service in ["miHandoff", "miplayService", "cast", "aiAction"] {
            let _ = self.registry.set_enabled(service, enabled);
            if !enabled {
                self.session_handle().close_service(service);
            }
        }
    }

    /// 当前实际支持的业务服务名称，不包含仅用于兼容应答的端点。
    pub fn business_service_names(&self) -> [&'static str; 8] {
        [
            self.shared_channel.service_name(),
            self.ringfind.service_name(),
            self.deviceprofile.service_name(),
            self.messenger.service_name(),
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

    pub(crate) fn flush_route_for_generation(&self, sessions: &dyn BusinessOutbox, peer: &str, service: &str) -> usize {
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
        let sessions = self.session_handle();
        self.flush_cast_broadcast_for_generation(&sessions)
    }

    pub(crate) fn flush_cast_broadcast_for_generation(&self, sessions: &SessionHandle) -> usize {
        if !sessions.is_active() {
            return 0;
        }
        let native = self.native_routes();
        self.flush_cast_broadcast_with(native.as_ref().map(|routes| routes as &dyn BusinessOutbox), sessions)
    }

    fn flush_cast_broadcast_with(&self, native: Option<&dyn BusinessOutbox>, p2p: &SessionHandle) -> usize {
        if !self.service_enabled("cast") {
            return 0;
        }
        // 同一设备可以同时保有原生和 P2P 邮箱，广播必须只向它成功入队一次。
        let mut senders = std::collections::BTreeMap::<String, Vec<interconnect_core::sdk::ChannelSender>>::new();
        let p2p = EstablishedP2pOutbox(p2p);
        for routes in native.into_iter().chain(std::iter::once(&p2p as &dyn BusinessOutbox)) {
            if !routes.is_active() {
                continue;
            }
            for (peer, service) in routes.active_routes() {
                if service != "cast" {
                    continue;
                }
                if let Some(sender) = routes.sender_for(&peer, &service) {
                    let key = self.mirror_cast.canonical_peer_for_target(&peer)
                        .unwrap_or_else(|| crate::continuity::netbus::peer::canonical_peer_key(&peer));
                    senders.entry(key).or_default().push(sender);
                }
            }
        }
        if senders.is_empty() {
            return 0;
        }

        let mut delivered = 0;
        let mut pending = std::collections::BTreeMap::<String, Vec<Vec<u8>>>::new();
        for packet in self.mirror_cast.drain_broadcast_outbound() {
            for (peer, routes) in &senders {
                if let Some(queue) = pending.get_mut(peer) {
                    queue.push(packet.clone());
                    continue;
                }
                if routes.iter().any(|sender| sender.send(packet.clone()).is_ok()) {
                    delivered += 1;
                } else {
                    pending.insert(peer.clone(), vec![packet.clone()]);
                }
            }
        }
        // 仅回存未成功入队的设备，不能将部分成功的广播重新入全局队列。
        for (peer, packets) in pending {
            self.mirror_cast.requeue_targeted_outbound_for(&peer, packets);
        }
        delivered
    }

    pub(crate) fn flush_hotspot_for(&self, peer: &str) -> usize {
        let native = self.native_routes();
        self.flush_hotspot_with(native.as_ref().map(|routes| routes as &dyn BusinessOutbox), &self.session_handle(), peer)
    }

    fn flush_hotspot_with(&self, native: Option<&dyn BusinessOutbox>, p2p: &SessionHandle, peer: &str) -> usize {
        if let Some(native) = native {
            return self.flush_hotspot_for_generation(native, Some(&EstablishedP2pOutbox(p2p)), peer);
        }
        self.flush_hotspot_for_generation(p2p, None, peer)
    }

    fn flush_hotspot_for_generation(&self, sessions: &dyn BusinessOutbox, fallback: Option<&dyn BusinessOutbox>, peer: &str) -> usize {
        use crate::continuity::netbus::peer::ShortDeviceId;
        let Some(id) = ShortDeviceId::from_legacy(peer) else {
            return 0;
        };
        let (delivered, failed) = self.send_rpc_packets(
            sessions, fallback, id, "com.xiaomi.hyperConnect:LyraAccountApService",
            self.hotspot.drain_outbound_for(peer), Vec::clone,
        );
        self.hotspot.requeue_outbound_for(peer, failed);
        delivered
    }

    fn flush_peer_services(&self, sessions: &dyn BusinessOutbox, fallback: Option<&dyn BusinessOutbox>, peer: crate::continuity::netbus::peer::ShortDeviceId) -> usize {
        let key = peer.to_string();
        let mut delivered = self.flush_hotspot_for_generation(sessions, fallback, &key);
        let (count, pending) = self.send_rpc_packets(
            sessions, fallback, peer, crate::services::messenger::channel_adapter::SERVICE_NAME,
            self.messenger.drain_outbound_for(&key), Vec::clone,
        );
        delivered += count;
        self.messenger.requeue_outbound_for(&key, pending);
        let (count, pending) = self.send_rpc_packets(
            sessions, fallback, peer, "com.milink.service:DistDatabaseService",
            self.kv_sync.take_pending_for(&key), prost::Message::encode_to_vec,
        );
        delivered += count;
        self.kv_sync.requeue_pending_for(&key, pending);
        if self.is_mirror_relay_enabled() {
            let (count, pending) = self.send_rpc_packets(
                sessions, fallback, peer, "com.milink.service:miHandoff",
                self.handoff.drain_outbound_for(&key), prost::Message::encode_to_vec,
            );
            delivered += count;
            self.handoff.requeue_outbound_for(&key, pending);
        }
        delivered
    }

    fn send_rpc_packets<T>(
        &self,
        sessions: &dyn BusinessOutbox,
        fallback: Option<&dyn BusinessOutbox>,
        peer: crate::continuity::netbus::peer::ShortDeviceId,
        service: &str,
        packets: Vec<T>,
        encode: impl Fn(&T) -> Vec<u8>,
    ) -> (usize, Vec<T>) {
        let mut pending = Vec::new();
        let mut count = 0;
        for packet in packets {
            if !pending.is_empty() || !self.service_enabled(service) {
                pending.push(packet);
                continue;
            }
            match Self::send_prefer_existing(sessions, fallback, peer, service, encode(&packet)) {
                Ok(()) => count += 1,
                Err(_) => pending.push(packet),
            }
        }
        (count, pending)
    }

    /// 优先投递已协商邮箱：原生、P2P；二者都不存在时才允许原生请求开通。
    fn send_prefer_existing(
        sessions: &dyn BusinessOutbox,
        fallback: Option<&dyn BusinessOutbox>,
        peer: crate::continuity::netbus::peer::ShortDeviceId,
        service: &str,
        mut packet: Vec<u8>,
    ) -> Result<(), Vec<u8>> {
        let Some(fallback) = fallback else {
            return sessions.send_or_open_channel(peer, service, packet);
        };
        let key = peer.to_string();
        let native = sessions.sender_for(&key, service);
        let p2p = fallback.sender_for(&key, service);
        if native.is_none() && p2p.is_none() {
            return sessions.send_or_open_channel(peer, service, packet);
        }
        for sender in native.into_iter().chain(p2p) {
            match sender.send(packet) {
                Ok(()) => return Ok(()),
                Err(error) => packet = error.into_payload(),
            }
        }
        Err(packet)
    }

    /// 精确排空并投递发往指定对等设备的定向插件出站队列（多设备并存时互不串扰）。
    pub fn flush_outbound_for(&self, peer_id: &str) -> usize {
        let native = self.native_routes();
        self.flush_outbound_for_with(native.as_ref().map(|routes| routes as &dyn BusinessOutbox), &self.session_handle(), peer_id)
    }

    fn flush_outbound_for_with(&self, native: Option<&dyn BusinessOutbox>, p2p: &SessionHandle, peer_id: &str) -> usize {
        if let Some(native) = native {
            return self.flush_outbound_for_generation(native, Some(&EstablishedP2pOutbox(p2p)), peer_id);
        }
        self.flush_outbound_for_generation(p2p, None, peer_id)
    }

    fn flush_outbound_for_generation(&self, sessions: &dyn BusinessOutbox, fallback: Option<&dyn BusinessOutbox>, peer_id: &str) -> usize {
        if !sessions.is_active() && !fallback.is_some_and(BusinessOutbox::is_active) {
            return 0;
        }
        let canonical = self
            .mirror_cast
            .canonical_peer_for_target(peer_id)
            .unwrap_or_else(|| crate::continuity::netbus::peer::canonical_peer_key(peer_id));
        let mut delivered = crate::continuity::netbus::peer::ShortDeviceId::from_legacy(peer_id)
            .map_or(0, |peer| self.flush_peer_services(sessions, fallback, peer));
        for routes in std::iter::once(sessions).chain(fallback) {
            for (peer, service) in routes.active_routes() {
                if peer == canonical || peer.eq_ignore_ascii_case(peer_id.trim()) {
                    delivered += self.flush_route_for_generation(routes, &peer, &service);
                }
            }
        }
        delivered
    }

    /// 返回是否存在尚未清空的插件出站队列，供业务线程决定是否保持短周期刷新。
    pub(crate) fn has_pending_outbound(&self) -> bool {
        self.remote_file.has_outbound_rpc() || self.hotspot.has_pending_outbound()
    }

    /// 排空全部已注册活跃对等设备的出站队列（支持单设备及多设备并发连接）。
    ///
    /// 定向队列仅发往对应设备；尚未分桶的消息只在唯一物理对端时选择目标，避免多设备串包。
    pub fn flush_outbound(&self) -> (usize, usize) {
        let native = self.native_routes();
        let sessions = self.session_handle();
        let delivered = self.flush_cast_broadcast_with(native.as_ref().map(|routes| routes as &dyn BusinessOutbox), &sessions);
        if let Some(routes) = native {
            let p2p = EstablishedP2pOutbox(&sessions);
            let (count, failed) = self.flush_outbound_on(&routes, Some(&p2p));
            return (delivered + count, failed);
        }
        let (count, failed) = self.flush_outbound_on(&sessions, None);
        (delivered + count, failed)
    }

    fn flush_outbound_on(&self, sessions: &dyn BusinessOutbox, fallback: Option<&dyn BusinessOutbox>) -> (usize, usize) {
        let mut delivered = 0;
        let peers: Vec<_> = sessions.active_peers().into_iter()
            .chain(fallback.into_iter().flat_map(BusinessOutbox::active_peers))
            .collect::<std::collections::HashSet<_>>().into_iter().collect();
        for peer in &peers {
            delivered += self.flush_peer_services(sessions, fallback, *peer);
        }
        for routes in std::iter::once(sessions).chain(fallback) {
            for (peer, service) in routes.active_routes() {
                delivered += self.flush_route_for_generation(routes, &peer, &service);
            }
        }
        if let [peer] = peers.as_slice() {
            let (count, pending) = self.send_rpc_packets(
                sessions, fallback, *peer, crate::services::messenger::channel_adapter::SERVICE_NAME,
                self.messenger.drain_outbound(), Vec::clone,
            );
            delivered += count;
            self.messenger.requeue_outbound(pending);
            let (count, pending) = self.send_rpc_packets(
                sessions, fallback, *peer, "com.xiaomi.hyperConnect:LyraAccountApService",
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
            "aiAction" if self.is_mirror_relay_enabled() => self.aiot.handle_rpc_payload(peer_id, payload),
            other => {
                tracing::debug!(service = other, %peer_id, "no plugin handles this service");
                Vec::new()
            }
        }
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
        support_rfcomm: crate::host::ble_capabilities::CLASSIC_RFCOMM_SUPPORTED,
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
        hotspot_switch: true,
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
            runtime.present_phone_notification(message);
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

    fn one_packet_outbox() -> SessionHandle {
        use crate::continuity::netbus::session_registry::QueueLimits;
        SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["LyraAccountApService"])
            .with_limits(QueueLimits { messages: 1, bytes: 4096 })))
    }

    fn fixture_cast_command(kind: i32) -> MirrorCastMessage {
        MirrorCastMessage::Command(ProtoCommand {
            screen_id: 0,
            down: true,
            command_type: kind,
        })
    }

    #[test]
    fn native_and_p2p_targeted_cast_share_one_queue_and_retry_only_unsent_packets() {
        let host = PluginHost::new("fixture-local");
        let native = one_packet_outbox();
        let p2p = one_packet_outbox();
        let peer = "F1F2F3F4";
        let native_route = native.routes.register(peer, "cast");
        let p2p_route = p2p.routes.register(peer, "cast");

        let first = host.mirror_cast.queue_message_for(peer, &fixture_cast_command(1));
        assert_eq!(host.flush_outbound_for_with(Some(&native), &p2p, peer), 1);
        assert_eq!(native_route.take_pending(), vec![first]);
        assert!(p2p_route.take_pending().is_empty());

        // 原生邮箱成功后，下一包的背压只回退该未投递消息。
        native_route.sender().send(vec![0]).unwrap();
        let second = host.mirror_cast.queue_message_for(peer, &fixture_cast_command(2));
        assert_eq!(host.flush_outbound_for_with(Some(&native), &p2p, peer), 1);
        assert_eq!(native_route.take_pending(), vec![vec![0]]);
        assert_eq!(p2p_route.take_pending(), vec![second]);
        assert_eq!(host.flush_outbound_for_with(Some(&native), &p2p, peer), 0);
    }

    #[test]
    fn cast_broadcast_reaches_distinct_p2p_peers_without_replaying_successful_recipients() {
        let host = PluginHost::new("fixture-local");
        let native = one_packet_outbox();
        let p2p = one_packet_outbox();
        let native_route = native.routes.register("F1F2F3F4", "cast");
        let same_peer = p2p.routes.register("F1F2F3F4", "cast");
        let p2p_route = p2p.routes.register("E1E2E3E4", "cast");
        let blocked_route = p2p.routes.register("D1D2D3D4", "cast");
        blocked_route.sender().send(vec![0]).unwrap();

        let packet = host.mirror_cast.queue_message(&fixture_cast_command(1));
        assert_eq!(host.flush_cast_broadcast_with(Some(&native), &p2p), 2);
        assert_eq!(native_route.take_pending(), vec![packet.clone()]);
        assert!(same_peer.take_pending().is_empty());
        assert_eq!(p2p_route.take_pending(), vec![packet.clone()]);
        assert_eq!(blocked_route.take_pending(), vec![vec![0]]);

        // 只有本次被背压的 P2P 对端保留待发数据，不能重放全局广播。
        assert_eq!(host.flush_cast_broadcast_with(Some(&native), &p2p), 0);
        assert_eq!(host.flush_outbound_for_with(Some(&native), &p2p, "D1D2D3D4"), 1);
        assert_eq!(blocked_route.take_pending(), vec![packet]);
        assert!(native_route.take_pending().is_empty());
        assert!(p2p_route.take_pending().is_empty());

        // 同一设备原生邮箱不可写时仍能经该设备已建立的 P2P 邮箱交付广播。
        native_route.sender().send(vec![0]).unwrap();
        let packet = host.mirror_cast.queue_message(&fixture_cast_command(2));
        assert_eq!(host.flush_cast_broadcast_with(Some(&native), &p2p), 3);
        assert_eq!(native_route.take_pending(), vec![vec![0]]);
        assert_eq!(same_peer.take_pending(), vec![packet.clone()]);
        assert_eq!(p2p_route.take_pending(), vec![packet.clone()]);
        assert_eq!(blocked_route.take_pending(), vec![packet]);
    }

    #[test]
    fn hotspot_falls_back_only_to_an_existing_p2p_mailbox_and_never_duplicates() {
        use crate::continuity::netbus::peer::PeerIdentity;
        let host = PluginHost::new("fixture-local");
        let native = one_packet_outbox();
        let p2p = one_packet_outbox();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        let key = peer.short_id.to_string();
        let p2p_peer = p2p.register(&peer).unwrap();
        let service = "com.xiaomi.hyperConnect:LyraAccountApService";

        let packet = host.hotspot.queue_query_networking_status_for(&key);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 0);
        assert!(p2p_peer.take_open_requests().is_empty());
        let native_route = native.routes.register(&key, service);
        let p2p_route = p2p.routes.register(&key, service);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 1);
        assert!(p2p_route.take_pending().is_empty());

        let next = host.hotspot.queue_query_linked_devices_for(&key);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 1);
        assert_eq!(native_route.take_pending(), vec![packet]);
        assert_eq!(p2p_route.take_pending(), vec![next]);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 0);
    }

    #[test]
    fn authenticated_native_peer_does_not_auto_open_over_existing_p2p_hotspot_mailbox() {
        use crate::continuity::netbus::peer::PeerIdentity;
        assert!(local_capabilities().hotspot_switch);
        let host = PluginHost::new("fixture-local");
        let native = one_packet_outbox();
        let p2p = one_packet_outbox();
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        let key = peer.short_id.to_string();
        let native_peer = native.register(&peer).unwrap();
        let service = "com.xiaomi.hyperConnect:LyraAccountApService";
        let p2p_route = p2p.routes.register(&key, service);

        let direct = host.hotspot.queue_query_networking_status_for(&key.to_ascii_lowercase());
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 1);
        assert_eq!(p2p_route.take_pending(), vec![direct]);
        assert!(native_peer.take_open_requests().is_empty());

        let targeted = host.hotspot.queue_query_linked_devices_for(&key);
        assert_eq!(host.flush_outbound_for_with(Some(&native), &p2p, &key), 1);
        assert_eq!(p2p_route.take_pending(), vec![targeted]);
        assert!(native_peer.take_open_requests().is_empty());

        let all = host.hotspot.queue_query_networking_status_for(&key);
        assert_eq!(host.flush_outbound_on(&native, Some(&EstablishedP2pOutbox(&p2p))).0, 1);
        assert_eq!(p2p_route.take_pending(), vec![all]);
        assert!(native_peer.take_open_requests().is_empty());

        // 两边均没有当前业务邮箱时，仍保留原生自动开通能力。
        drop(p2p_route);
        let reopen = host.hotspot.queue_query_linked_devices_for(&key);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 1);
        let requests = native_peer.take_open_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sender.take_pending(), vec![reopen]);
        assert_eq!(host.flush_hotspot_with(Some(&native), &p2p, &key), 0);
    }

    #[test]
    fn partial_compatibility_endpoints_answer_direct_requests_without_advertising_capability() {
        use crate::services::{handoff::{proto, service::result_code}, messenger, service_mask};
        use interconnect_core::sdk::{
            AuthenticatedTrust, ChannelContext, ChannelDirection, MediumKind,
            protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
        };
        use prost::Message;

        let host = PluginHost::new("fixture-local");
        assert_eq!(host.aggregate_service_mask() & (service_mask::HANDOFF | service_mask::AIOT_ACTION), 0);
        for unavailable in ["miHandoff", "aiAction", "synergy"] {
            assert!(!host.business_service_names().contains(&unavailable));
        }
        assert!(!host.registry.contains("synergy"));
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        let routes = PluginRoutes::default();
        let handoff_service = "com.milink.service:miHandoff";
        let handoff_sender = routes.register(&peer.short_id.to_string(), handoff_service);
        let handoff = host.registry.attach_authenticated_rpc(ChannelContext {
            peer: peer.clone(),
            service_name: handoff_service.into(),
            channel_id: 1,
            medium: MediumKind::Wlan,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: handoff_sender.sender(),
        }).unwrap();
        let request = proto::MessagePacket {
            path: proto::path::START_CAST.into(),
            message_data: proto::StartCastMessage {
                task_id: 7,
                session_id: 2,
                app_name: "fixture-app".into(),
            }.encode_to_vec(),
        };
        let replies = handoff.on_message(&request.encode_to_vec()).unwrap();
        assert_eq!(replies.len(), 1);
        let reply = messenger::Packet::decode(replies[0].as_slice()).unwrap();
        assert_eq!(reply.from_device, "fixture-local");
        let message = proto::MessagePacket::decode(reply.content.as_slice()).unwrap();
        assert_eq!(message.path, proto::path::NOTIFY_CAST_ON_RESULT);
        let result = proto::CastResultMessage::decode(message.message_data.as_slice()).unwrap();
        assert_eq!(result.result_code, result_code::NOT_SUPPORT);

        let link_request = proto::MessagePacket {
            path: proto::path::LINK_INFO.into(),
            message_data: proto::LinkInfoRequest { session_id: 2 }.encode_to_vec(),
        };
        let replies = handoff.on_message(&link_request.encode_to_vec()).unwrap();
        assert_eq!(replies.len(), 1);
        let link_reply = messenger::Packet::decode(replies[0].as_slice()).unwrap();
        assert_eq!(link_reply.response_code, result_code::NOT_SUPPORT);

        let ai_service = "com.milink.service:aiAction";
        let ai_sender = routes.register(&peer.short_id.to_string(), ai_service);
        let aiot = host.registry.attach_authenticated_rpc(ChannelContext {
            peer,
            service_name: ai_service.into(),
            channel_id: 2,
            medium: MediumKind::Wlan,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: ai_sender.sender(),
        }).unwrap();
        let req = serde_json::json!({
            "type": crate::services::aiot_action::urn::STOP_MIRROR_CAST,
            "action_request_id": "fixture-stop",
            "action_callback_uri": "content://fixture/callback"
        });
        let replies = aiot.on_message(&serde_json::to_vec(&req).unwrap()).unwrap();
        assert_eq!(replies.len(), 1);
        let result: crate::services::aiot_action::AiActionResult = serde_json::from_slice(&replies[0]).unwrap();
        let output: serde_json::Value = serde_json::from_str(&result.target_out).unwrap();
        assert_eq!(result.response_id, "fixture-stop");
        assert_eq!(output["status"], crate::services::aiot_action::status::FAIL_STOP_MIRRORING.code);
        host.set_mirror_relay_enabled(false);
        assert!(!handoff.is_open());
        assert!(!aiot.is_open());
    }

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
}
