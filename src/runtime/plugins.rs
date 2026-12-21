//! Runtime host for the plugin-style business services.
//!
//! The realtime session code is protocol-only and synchronous, so plugin
//! services are reached through one process-wide [`PluginHost`]: the runtime
//! installs it at start-up, sessions call [`dispatch_plugin_payload`], and the
//! host returns the bytes that must travel back on the same authenticated
//! route.
//!
//! Services hosted here (each mirrors one `com.milink.service` /
//! `com.xiaomi.dist` business):
//! * `shared_channel` — common channel plus its ringfind/deviceprofile handlers
//! * `notifi_trans` — notification forwarding topic
//! * `miMessenger` — CrossDeviceMessenger category router
//! * `miHandoff` — app handoff/接续
//! * `DistDatabaseService` — distributed KV sync
//! * `aiAction` — aiot-spec action endpoints (control-plane driven)

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use crate::continuity::networking::registry::{LocalCapabilities, PropertyRegistry};
use crate::runtime::sync_lock::RwLockExt;
use crate::services::aiot_action::{AiotActionService, CastSessionBridge};
use crate::services::deviceprofile::DeviceProfileService;
use crate::services::synergy::protocol::SynergyService;
use crate::services::mirror::lyra_adv::crc16_miplay_id;
use crate::services::mirror::protocol::MirrorCastChannelService;
use crate::services::mirror::session::CastSession;
use crate::services::mirror::signaling::MiPlaySignalingService;
use crate::services::handoff::service::HandoffService;
use crate::services::hotspot::HotspotService;
use crate::services::kv_sync::KvSyncService;
use crate::services::messenger::MessengerService;
use crate::services::notify_trans::NotifyTransService;
use crate::services::ringfind::service::RingFindService;
use crate::services::remote_file::RemoteFileService;
use crate::services::shared_channel::server::SharedChannelService;
use crate::services::InterconnectService;

/// Owns every plugin service instance.
pub struct PluginHost {
    pub shared_channel: Arc<SharedChannelService>,
    pub ringfind: Arc<RingFindService>,
    pub deviceprofile: Arc<DeviceProfileService>,
    pub notify_trans: Arc<NotifyTransService>,
    pub messenger: Arc<MessengerService>,
    pub handoff: Arc<HandoffService>,
    pub kv_sync: Arc<KvSyncService>,
    pub aiot: Arc<AiotActionService>,
    /// `com.milink.service:miplayService` signaling handler for Lyra/MiPlay screen mirroring.
    pub miplay_signaling: Arc<MiPlaySignalingService>,
    /// `com.xiaomi.mirror:cast` signaling & reverse-control handler (`duo.screen.*` / `MessageConvert`).
    pub mirror_cast: Arc<MirrorCastChannelService>,
    /// Cast session coordinator pre-wired with [`MiPlayCastSink`].
    pub cast: Arc<CastSession>,
    pub synergy: Arc<SynergyService>,
    /// `com.xiaomi.hyperConnect:LyraAccountApService` 一键手机热点控制器。
    pub hotspot: Arc<HotspotService>,
    /// `com.milink.service:DistributedFile` + `MiDFS/SMB` + `Mirror 65538` 远程文件管理服务。
    pub remote_file: Arc<RemoteFileService>,
    /// Truthful local Networking properties reported to peers.
    pub properties: Arc<PropertyRegistry>,
    /// 投屏与应用流转有效开关（受总开关与投屏分项开关共同控制）。
    mirror_relay_enabled: std::sync::atomic::AtomicBool,
    /// Outbound delivery hooks keyed by peer id: `(service, bytes)`.
    senders: RwLock<HashMap<String, PluginSender>>,
}

/// Delivers one plugin packet on an authenticated peer route.
pub type PluginSender = Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>;

impl PluginHost {
    /// Build the host and attach the `shared_channel` businesses.
    pub fn new(local_device_id: impl Into<String>) -> Arc<Self> {
        Self::with_notification_service(local_device_id, NotifyTransService::new())
    }

    pub fn with_notification_history(local_device_id: impl Into<String>, path: std::path::PathBuf) -> Arc<Self> {
        Self::with_notification_service(local_device_id, NotifyTransService::with_history_path(path))
    }

    fn with_notification_service(local_device_id: impl Into<String>, notify_trans: NotifyTransService) -> Arc<Self> {
        let local_device_id = local_device_id.into();

        let ring_active_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ring_flag_for_hook = Arc::clone(&ring_active_flag);
        let ring_impl = Arc::new(
            crate::services::ringfind::service::RingFindShareChannelImpl::new(Arc::new(
                move |device_name: &str| {
                    crate::host::notify::ringfind_alert(device_name);
                    crate::host::ring_audio::start_ring_alert_loop(
                        Arc::clone(&ring_flag_for_hook),
                        Arc::new(|| {
                            plugin_host().is_some_and(|host| host.ringfind.impl_handle().is_ringing())
                        }),
                        Arc::new(|| {
                            if let Some(host) = plugin_host() {
                                host.ringfind.impl_handle().stop_for_timeout();
                            }
                        }),
                    );
                },
            )),
        );
        let ringfind = Arc::new(RingFindService::new(ring_impl));
        let deviceprofile = Arc::new(DeviceProfileService::new());

        let mut shared_channel = SharedChannelService::new();
        RingFindService::attach_to_shared_channel(&ringfind, &mut shared_channel);
        shared_channel.register_handler(deviceprofile.clone());

        let notify_trans = Arc::new(notify_trans);
        notify_trans.set_notification_sink(Arc::new(DesktopNotificationSink));
        let (cast_session, miplay_sink) = CastSession::with_miplay_sink();
        let cast = Arc::new(cast_session);
        let miplay_id = crc16_miplay_id(&local_device_id);
        let local_caps = local_capabilities();
        let miplay_signaling = Arc::new(MiPlaySignalingService::new(
            miplay_id,
            "00:00:00:00:00:00",
        ));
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

        Arc::new(Self {
            shared_channel: Arc::new(shared_channel),
            ringfind,
            deviceprofile,
            notify_trans,
            messenger: Arc::new(MessengerService::new(local_device_id.clone())),
            handoff: Arc::new(HandoffService::new()),
            kv_sync: Arc::new(KvSyncService::new(local_device_id.clone())),
            aiot,
            miplay_signaling,
            mirror_cast,
            cast,
            synergy: Arc::new(SynergyService::new()),
            hotspot: Arc::new(HotspotService::new()),
            remote_file: Arc::new(RemoteFileService::new(local_device_id.clone())),
            properties: Arc::new(PropertyRegistry::for_linux(&local_caps)),
            mirror_relay_enabled: std::sync::atomic::AtomicBool::new(true),
            senders: RwLock::new(HashMap::new()),
        })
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
    }

    /// Service-name list mirrored into the device-info business services.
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
    /// Combined capability mask of the hosted services.
    pub fn aggregate_service_mask(&self) -> u32 {
        self.shared_channel.service_mask()
            | self.ringfind.service_mask()
            | self.deviceprofile.service_mask()
            | self.notify_trans.service_mask()
            | self.messenger.service_mask()
            | self.handoff.service_mask()
            | self.kv_sync.service_mask()
            | self.aiot.service_mask()
            | self.miplay_signaling.service_mask()
            | self.hotspot.service_mask()
            | self.mirror_cast.service_mask()
            | self.remote_file.service_mask()
    }


    /// 注册已认证对等设备的插件出站投递回调（支持多设备并存）。
    pub fn register_sender(&self, peer_id: impl Into<String>, sender: PluginSender) {
        let peer_id = peer_id.into();
        if peer_id.trim().is_empty() {
            return;
        }
        self.senders.write_or_recover().insert(peer_id, sender);
    }

    /// 注销已断开对等设备的插件出站投递回调。
    pub fn unregister_sender(&self, peer_id: &str) {
        self.senders.write_or_recover().remove(peer_id);
    }

    /// 查找与目标标识（支持大小写不敏感匹配）对应的已注册出站回调。
    fn lookup_sender(&self, peer_id: &str) -> Option<(String, PluginSender)> {
        let target = peer_id.trim();
        if target.is_empty() {
            return None;
        }
        let senders = self.senders.read_or_recover();
        if let Some(sender) = senders.get(target) {
            return Some((target.to_owned(), Arc::clone(sender)));
        }
        senders
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(target))
            .map(|(key, sender)| (key.clone(), Arc::clone(sender)))
    }

    /// 精确排空并投递发往指定对等设备的定向插件出站队列（多设备并存时互不串扰）。
    pub fn flush_outbound_for(&self, peer_id: &str) -> usize {
        let Some((resolved_id, sender)) = self.lookup_sender(peer_id) else {
            return 0;
        };
        let mut delivered = 0;
        for packet in self.mirror_cast.drain_outbound_for(&resolved_id) {
            sender("cast", packet);
            delivered += 1;
        }
        if !resolved_id.eq_ignore_ascii_case(peer_id.trim()) {
            for packet in self.mirror_cast.drain_outbound_for(peer_id.trim()) {
                sender("cast", packet);
                delivered += 1;
            }
        }
        for packet in self.remote_file.drain_outbound_rpc(&resolved_id) {
            sender("DistributedFile", packet);
            delivered += 1;
        }
        delivered
    }

    /// 排空全部已注册活跃对等设备的出站队列（支持单设备及多设备并发连接）。
    ///
    /// - 按 `peer_id` 分桶的定向队列（`cast`、`DistributedFile`）严格只发往对应对等设备；
    /// - 尚未按对端分桶的全局出站队列广播至全部已注册活跃对等设备，不再因 `senders.len() > 1` 静默滞留；
    /// - 当没有任何已注册 sender 时保持队列不动，交由底层会话轮询消费。
    pub fn flush_outbound(&self) -> (usize, usize) {
        let active_senders: Vec<(String, PluginSender)> = {
            let senders = self.senders.read_or_recover();
            if senders.is_empty() {
                return (0, 0);
            }
            senders
                .iter()
                .map(|(id, sender)| (id.clone(), Arc::clone(sender)))
                .collect()
        };

        let mut delivered = 0;
        for (peer_id, sender) in &active_senders {
            for packet in self.mirror_cast.drain_outbound_for(peer_id) {
                sender("cast", packet);
                delivered += 1;
            }
            for packet in self.remote_file.drain_outbound_rpc(peer_id) {
                sender("DistributedFile", packet);
                delivered += 1;
            }
        }

        let shared_batches: [(&'static str, Vec<Vec<u8>>); 5] = [
            ("miMessenger", self.messenger.drain_outbound()),
            (
                "miHandoff",
                self.handoff
                    .drain_outbound()
                    .into_iter()
                    .map(|packet| prost::Message::encode_to_vec(&packet))
                    .collect(),
            ),
            ("DistDatabaseService", self.kv_sync.drain_outbound()),
            ("cast", self.mirror_cast.drain_outbound()),
            ("LyraAccountApService", self.hotspot.drain_outbound()),
        ];
        for (service, packets) in shared_batches {
            for packet in packets {
                for (_, sender) in &active_senders {
                    sender(service, packet.clone());
                    delivered += 1;
                }
            }
        }
        (delivered, 0)
    }

    /// Route one inbound payload; returns the packets to send back on the
    /// same route.
    pub fn dispatch(&self, service: &str, peer_id: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        let bare = service.rsplit(':').next().unwrap_or(service);
        match bare {
            "shared_channel" => {
                // The channel id is transport metadata in Android
                // (`EXTRA_SHARE_CHANNEL_ID`); the session route does not carry
                // it, so businesses that need it key off `device_id`.
                let mut out = Vec::new();
                if let Some(reply) = self.shared_channel.handle_channel_data(peer_id, 0, payload) {
                    out.push(reply);
                }
                out.extend(self.drain_side_channels());
                out
            }
            "deviceprofile" => {
                let mut out = Vec::new();
                if let Some(reply) = self.deviceprofile.handle_data(peer_id, 0, payload) {
                    out.push(reply);
                }
                out
            }
            "ringfind" => {
                let mut out = Vec::new();
                if let Some(reply) = crate::services::shared_channel::router::SharedChannelHandler::handle_data(
                    self.ringfind.as_ref(),
                    peer_id,
                    0,
                    payload,
                ) {
                    out.push(reply);
                }
                out
            }
            "notifi_trans" | "NotificationTrans" => {
                if !self.notify_trans.is_relay_enabled() {
                    return Vec::new();
                }
                self.notify_trans.handle_named_topic_packets(peer_id, payload)
            }
            "miMessenger" => {
                if let Err(error) = self.messenger.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "messenger payload rejected");
                }
                self.messenger.drain_outbound()
            }
            "miHandoff" => {
                if !self.is_mirror_relay_enabled() {
                    return Vec::new();
                }
                if let Err(error) = self.handoff.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "handoff payload rejected");
                }
                self.handoff
                    .drain_outbound()
                    .into_iter()
                    .map(|packet| prost::Message::encode_to_vec(&packet))
                    .collect()
            }
            "DistDatabaseService" => {
                if let Err(error) = self.kv_sync.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "kv sync payload rejected");
                }
                self.kv_sync.drain_outbound()
            }
            "miplayService" => {
                if !self.is_mirror_relay_enabled() {
                    return Vec::new();
                }
                match self
                    .miplay_signaling
                    .handle_channel_payload(peer_id, payload)
                {
                    Ok(replies) => replies,
                    Err(error) => {
                        tracing::debug!(%peer_id, %error, "miplayService payload rejected");
                        Vec::new()
                    }
                }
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
                let mut out = match self.mirror_cast.handle_channel_payload(peer_id, payload) {
                    Ok(replies) => replies,
                    Err(error) => {
                        tracing::debug!(%peer_id, %error, "com.xiaomi.mirror:cast payload rejected");
                        Vec::new()
                    }
                };
                out.extend(self.mirror_cast.drain_outbound_for(peer_id));
                out
            }
            "LyraAccountApService" => {
                if let Err(error) = self.hotspot.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "LyraAccountApService payload rejected");
                }
                self.hotspot.drain_outbound()
            }
            "DistributedFile" => {
                let mut out = Vec::new();
                if let Some(ack) = self.remote_file.handle_rpc_packet(peer_id, payload) {
                    out.push(ack);
                }
                out.extend(self.remote_file.drain_outbound_rpc(peer_id));
                out
            }
            "DistributedFileServer" => {
                self.remote_file.handle_data_channel_packet(peer_id, "", payload);
                Vec::new()
            }
            other => {
                tracing::debug!(service = other, %peer_id, "no plugin handles this service");
                Vec::new()
            }
        }
    }

    /// Drain unsolicited packets produced by timer-driven paths. RingFind
    /// currently replies inline; Messenger/Handoff/KV flushes happen in
    /// [`Self::dispatch`].
    pub fn drain_side_channels(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
}

/// Real capability set derived from the host, never optimistic.
pub fn local_capabilities() -> LocalCapabilities {
    let interfaces = crate::transport::local_medium::local_interfaces().unwrap_or_default();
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
struct DesktopNotificationSink;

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
        if let Some(runtime) = crate::runtime::process_runtime() {
            runtime.present_phone_notification(peer_id, message);
        } else {
            tracing::warn!("Phone notification presentation skipped: process runtime is unavailable");
        }
    }

    fn on_status(&self, status: &crate::services::notify_trans::ClientStatus) {
        if let Some(runtime) = crate::runtime::process_runtime() {
            runtime.report_notify_trans_status(status.clone());
        }
    }
}

static PLUGIN_HOST: LazyLock<RwLock<Option<Arc<PluginHost>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Install the host for the current runtime (idempotent; replaces a previous
/// host so a restarted daemon does not keep stale state).
pub fn install_plugin_host(host: Arc<PluginHost>) {
    *PLUGIN_HOST.write_or_recover() = Some(host);
}

pub fn plugin_host() -> Option<Arc<PluginHost>> {
    PLUGIN_HOST.read_or_recover().clone()
}

/// Session-side entry: dispatch when a host is installed.
pub fn dispatch_plugin_payload(
    service: &str,
    peer_id: &str,
    payload: &[u8],
) -> Vec<Vec<u8>> {
    match plugin_host() {
        Some(host) => host.dispatch(service, peer_id, payload),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::protocol::{MirrorCastMessage, ProtoCommand};
    use std::sync::Mutex;

    #[test]
    fn multi_peer_flush_outbound_delivers_isolated_mirror_packets_without_dropping() {
        let host = PluginHost::new("LOCAL_PC_01");
        let received_a: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::new(Mutex::new(Vec::new()));
        let received_b: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::new(Mutex::new(Vec::new()));

        let rx_a = Arc::clone(&received_a);
        host.register_sender(
            "PEER_PHONE_A",
            Arc::new(move |svc, pkt| {
                rx_a.lock().unwrap().push((svc.to_owned(), pkt));
            }),
        );
        let rx_b = Arc::clone(&received_b);
        host.register_sender(
            "PEER_TABLET_B",
            Arc::new(move |svc, pkt| {
                rx_b.lock().unwrap().push((svc.to_owned(), pkt));
            }),
        );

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
        assert_eq!(received_a.lock().unwrap().len(), 1);
        assert!(received_b.lock().unwrap().is_empty());

        // 全局 flush 在 2 台设备并存时仍准确排空剩余设备，不静默滞留。
        let (delivered_rest, failed) = host.flush_outbound();
        assert_eq!(delivered_rest, 1);
        assert_eq!(failed, 0);
        assert_eq!(received_b.lock().unwrap().len(), 1);
        assert_eq!(received_a.lock().unwrap()[0].0, "cast");
        assert_eq!(received_b.lock().unwrap()[0].0, "cast");
        assert_ne!(received_a.lock().unwrap()[0].1, received_b.lock().unwrap()[0].1);

        // 注销设备后不向已断开连接发送。
        host.unregister_sender("PEER_PHONE_A");
        host.mirror_cast.queue_message_for("PEER_PHONE_A", &cmd_a);
        assert_eq!(host.flush_outbound_for("PEER_PHONE_A"), 0);
    }
}

