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
use crate::services::aiot_action::AiotActionService;
use crate::services::deviceprofile::DeviceProfileService;
use crate::services::synergy::protocol::SynergyService;
use crate::services::mirror::session::CastSession;
use crate::services::handoff::service::HandoffService;
use crate::services::kv_sync::KvSyncService;
use crate::services::messenger::MessengerService;
use crate::services::notify_trans::NotifyTransService;
use crate::services::ringfind::service::RingFindService;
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
    /// Cast session coordinator (requires a host-injected `CastSink`).
    pub cast: Arc<CastSession>,
    /// Host-side cross-screen input injection (uinput).
    pub synergy: Arc<SynergyService>,
    /// Truthful local Networking properties reported to peers.
    pub properties: Arc<PropertyRegistry>,
    /// Outbound delivery hooks keyed by peer id: `(service, bytes)`.
    senders: RwLock<HashMap<String, PluginSender>>,
}

/// Delivers one plugin packet on an authenticated peer route.
pub type PluginSender = Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>;

impl PluginHost {
    /// Build the host and attach the `shared_channel` businesses.
    pub fn new(local_device_id: impl Into<String>) -> Arc<Self> {
        let local_device_id = local_device_id.into();

        let ring_active_flag = Arc::new( std::sync::atomic::AtomicBool::new(false) );
        let ring_flag_for_hook = Arc::clone(&ring_active_flag);
        let ring_impl = Arc::new(
            crate::services::ringfind::service::RingFindShareChannelImpl::new(Arc::new(
                move |device_name: &str| {
                    crate::host::notify::ringfind_alert(device_name);
                    if ring_flag_for_hook.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let flag_check = Arc::clone(&ring_flag_for_hook);
                    std::thread::Builder::new()
                        .name("xiaomi-ringfind-audio".into())
                        .spawn(move || {
                            let start = std::time::Instant::now();
                            let sound_path =
                                "/usr/share/sounds/freedesktop/stereo/alarm-clock-elapsed.oga";
                            while start.elapsed() < std::time::Duration::from_secs(30) {
                                if let Some(host) = plugin_host() {
                                    if !host.ringfind.impl_handle().is_ringing() {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                                let mut child_opt = std::process::Command::new("pw-play")
                                    .arg(sound_path)
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn()
                                    .ok()
                                    .or_else(|| {
                                        std::process::Command::new("canberra-gtk-play")
                                            .args(["-i", "alarm-clock-elapsed"])
                                            .stdout(std::process::Stdio::null())
                                            .stderr(std::process::Stdio::null())
                                            .spawn()
                                            .ok()
                                    });
                                if let Some(ref mut child) = child_opt {
                                    loop {
                                        let still_ringing = plugin_host()
                                            .is_some_and(|h| h.ringfind.impl_handle().is_ringing());
                                        if !still_ringing {
                                            let _ = child.kill();
                                            let _ = child.wait();
                                            break;
                                        }
                                        if let Ok(Some(_)) = child.try_wait() {
                                            break;
                                        }
                                        std::thread::sleep(std::time::Duration::from_millis(80));
                                    }
                                } else {
                                    std::thread::sleep(std::time::Duration::from_millis(500));
                                }
                            }
                            if let Some(host) = plugin_host() {
                                host.ringfind.impl_handle().stop_for_timeout();
                            }
                            flag_check.store(false, std::sync::atomic::Ordering::SeqCst);
                        })
                        .ok();
                },
            )),
        );
        let ringfind = Arc::new(RingFindService::new(ring_impl));
        let deviceprofile = Arc::new(DeviceProfileService::new(
            local_device_id.clone(),
            std::time::Duration::from_secs(10),
        ));

        let mut shared_channel = SharedChannelService::new();
        RingFindService::attach_to_shared_channel(&ringfind, &mut shared_channel);
        shared_channel.register_handler(deviceprofile.clone());

        let notify_trans = Arc::new(NotifyTransService::new());
        notify_trans.set_notification_sink(Arc::new(DesktopNotificationSink));
        Arc::new(Self {
            shared_channel: Arc::new(shared_channel),
            ringfind,
            deviceprofile,
            notify_trans,
            messenger: Arc::new(MessengerService::new(local_device_id.clone())),
            handoff: Arc::new(HandoffService::new()),
            kv_sync: Arc::new(KvSyncService::new(local_device_id.clone())),
            aiot: Arc::new(AiotActionService::new()),
            cast: Arc::new(CastSession::new()),
            synergy: Arc::new(SynergyService::new()),
            properties: Arc::new(PropertyRegistry::for_linux(&local_capabilities())),
            senders: RwLock::new(HashMap::new()),
        })
    }

    /// Service-name list mirrored into the device-info business services.
    pub fn business_service_names(&self) -> [&'static str; 5] {
        [
            self.shared_channel.service_name(),
            self.ringfind.service_name(),
            self.deviceprofile.service_name(),
            self.messenger.service_name(),
            self.handoff.service_name(),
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
    }

    /// Register the sender for one authenticated peer route. The runtime
    /// installs it when a plugin business route becomes connected and removes
    /// it on disconnect.
    pub fn register_peer_sender(&self, peer_id: impl Into<String>, sender: PluginSender) {
        self.senders.write().unwrap().insert(peer_id.into(), sender);
    }

    pub fn unregister_peer_sender(&self, peer_id: &str) {
        self.senders.write().unwrap().remove(peer_id);
    }

    pub fn has_peer_sender(&self, peer_id: &str) -> bool {
        self.senders.read().unwrap().contains_key(peer_id)
    }

    /// Drain queued outbound plugin packets and deliver them when exactly one
    /// authenticated peer route is registered. With zero or multiple peers the
    /// destination is ambiguous, so the queues are left untouched.
    pub fn flush_outbound(&self) -> (usize, usize) {
        let single_sender = {
            let senders = self.senders.read().unwrap();
            if senders.len() == 1 {
                senders.values().next().cloned()
            } else {
                None
            }
        };
        let Some(sender) = single_sender else {
            return (0, 0);
        };
        let mut delivered = 0;
        let batches: [(&'static str, Vec<Vec<u8>>); 3] = [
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
        ];
        for (service, packets) in batches {
            for packet in packets {
                sender(service, packet);
                delivered += 1;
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
                let mut out = Vec::new();
                if let Some(reply) =
                    self.notify_trans
                        .handle_named_topic(peer_id, "notifi_trans", &[], payload)
                {
                    out.push(reply);
                }
                out
            }
            "miMessenger" => {
                if let Err(error) = self.messenger.handle_payload(peer_id, payload) {
                    tracing::debug!(%peer_id, %error, "messenger payload rejected");
                }
                self.messenger.drain_outbound()
            }
            "miHandoff" => {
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
    let has_wifi = interfaces
        .iter()
        .any(|interface| interface.medium & crate::bluetooth::constants::netbus_medium::WIFI_LAN != 0);
    LocalCapabilities {
        ip_addr: lan,
        // Bluetooth RFCOMM is implemented through BlueZ Profile1.
        support_rfcomm: true,
        // Wi-Fi Aware/NAN, Wi-Fi Direct netbus transport, USB netbus transport
        // and cloud relay are not implemented on this peer.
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
        device_name: std::env::var("HOSTNAME").unwrap_or_else(|_| "Linux PC".to_owned()),
        real_device_name: std::env::var("HOSTNAME").unwrap_or_else(|_| "Linux PC".to_owned()),
        market_name: "Xiaomi".to_owned(),
        model_name: "Linux PC".to_owned(),
        os_type: crate::continuity::networking::registry::OS_TYPE_PC,
        os_version: format!("Linux {}", std::env::consts::ARCH),
        build_region: "CN".to_owned(),
        device_state: 1,
        hotspot_switch: has_wifi,
        ..Default::default()
    }
}

/// Default notification sink: log only; the daemon replaces it with a GTK
/// notification presenter when the tray host is available.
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
            title = %message.title,
            "forwarded notification received"
        );
        let src = if !message.device_name.trim().is_empty() {
            Some(message.device_name.trim())
        } else if !peer_id.trim().is_empty() {
            Some(peer_id.trim())
        } else {
            None
        };
        crate::host::notify::phone_notification_received(
            &message.title,
            &message.content,
            &message.verify_code,
            src,
        );
        report_notification_to_daemon(peer_id, message);
    }
}

fn report_notification_to_daemon(
    peer_id: &str,
    message: &crate::services::notify_trans::NotificationMessage,
) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let sock = crate::daemon::socket_path_from_environment();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(150)));
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(150)));
    let req = serde_json::json!({
        "version": crate::service_api::VERSION,
        "id": "notify-trans-report",
        "method": "notify_trans.report",
        "params": {
            "peer_id": peer_id,
            "package_name": message.package_name,
            "category": message.category,
            "title": message.title,
            "content": message.content,
            "verify_code": message.verify_code,
            "device_name": message.device_name,
            "timestamp": message.timestamp,
        }
    });
    if let Ok(mut line) = serde_json::to_string(&req) {
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_ok() {
            let _ = stream.flush();
            let mut ack = [0u8; 256];
            let _ = stream.read(&mut ack);
        }
    }
}

static PLUGIN_HOST: LazyLock<RwLock<Option<Arc<PluginHost>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Install the host for the current runtime (idempotent; replaces a previous
/// host so a restarted daemon does not keep stale state).
pub fn install_plugin_host(host: Arc<PluginHost>) {
    *PLUGIN_HOST.write().unwrap() = Some(host);
}

pub fn plugin_host() -> Option<Arc<PluginHost>> {
    PLUGIN_HOST.read().unwrap().clone()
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
    use crate::services::deviceprofile::DeviceProfilePacket;

    #[test]
    fn host_routes_deviceprofile_requests() {
        let host = PluginHost::new("linux-did");
        host.deviceprofile
            .set_battery_provider(Arc::new(|| Some((42, 1))));
        let replies = host.dispatch(
            "deviceprofile",
            "phone",
            &DeviceProfilePacket::request(128).encode(),
        );
        assert_eq!(replies, vec![vec![1, 128, 42, 1]]);
        assert!(host.dispatch("unknown", "phone", b"x").is_empty());
    }

    #[test]
    fn host_routes_ringfind_through_shared_channel() {
        let host = PluginHost::new("linux-did");
        let replies = host.dispatch("shared_channel", "phone", &[9, 9]);
        // Unknown channel frames are ignored, never echoed.
        assert!(replies.is_empty());
        assert_eq!(host.messenger.service_name(), "miMessenger");
        assert_eq!(host.handoff.service_name(), "miHandoff");
        assert_eq!(host.kv_sync.service_name(), "DistDatabaseService");
        assert_ne!(host.aggregate_service_mask(), 0);
    }

    #[test]
    fn outbound_flush_requires_exactly_one_route() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let host = PluginHost::new("linux-did");
        let delivered = Arc::new(AtomicUsize::new(0));
        let counter = delivered.clone();
        host.register_peer_sender(
            "phone",
            Arc::new(move |_service, _bytes| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        host.messenger
            .send_message("CATEG:svc:test", b"hi")
            .unwrap();
        let (sent, _) = host.flush_outbound();
        assert_eq!(sent, 1);
        assert_eq!(delivered.load(Ordering::SeqCst), 1);

        // Ambiguous routes leave the queue untouched.
        host.register_peer_sender("phone-2", Arc::new(|_, _| {}));
        host.messenger
            .send_message("CATEG:svc:test", b"again")
            .unwrap();
        assert_eq!(host.flush_outbound(), (0, 0));
    }

    #[test]
    fn global_host_dispatches_messenger_packets() {
        let host = PluginHost::new("linux-did");
        install_plugin_host(host);
        let packet = crate::services::messenger::Packet::message("CATEG:x", "phone", b"hi".to_vec());
        let _ = dispatch_plugin_payload("miMessenger", "phone", &packet.encode_to_vec());
        let _ = dispatch_plugin_payload("shared_channel", "phone", b"");
        assert!(plugin_host().is_some());
    }
}
