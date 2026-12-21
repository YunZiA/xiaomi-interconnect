//! 非阻塞引擎事件。慢消费者丢弃最新事件，可从快照重新同步。

use super::engine::EngineState;
use crate::driver_api::BleStatus;
use crate::{
    netbus::peer::{PeerIdentity, ShortDeviceId},
    wire::sync_frame::{BusinessServiceInfoFrame, TrustedDeviceInfoFrame},
};
use super::context::{CloseReason, MediumKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::{mpsc, Mutex};

/// 引擎对外广播的运行期事件。
///
/// 投递采用非阻塞有界通道：当某个订阅者队列已满时，**最新**产生的事件会被直接丢弃，
/// 不会阻塞引擎工作线程；订阅者若检测到滞后或遗漏，应调用 `InterconnectEngine::snapshot()` 重新同步全量状态。
/// 订阅者断开接收端后会在下次发布时自动摘除。
#[derive(Clone, Debug)]
pub enum EngineEvent {
    /// 引擎状态或运行代次发生变化。
    EngineStateChanged { state: EngineState, generation: u64 },
    /// 宿主身份快照或认证绑定版本发生变化。
    IdentityChanged { revision: u64, identity_revision: u64 },
    /// BLE 驱动运行状态发生变化。
    DriverStatusChanged { status: BleStatus },
    /// 已注册服务的启用状态被切换。
    ServiceStatusChanged { service_name: String, enabled: bool },
    /// 对端完成协议身份认证并进入当前代次会话表。
    PeerAuthenticated { peer: PeerIdentity },
    /// 该介质上的已认证根逻辑线路已满足业务发布的接收端条件。
    MessageCenterReady { peer: PeerIdentity, medium: MediumKind },
    /// 对端在该介质的最后一条已就绪根线路已关闭。
    MessageCenterClosed { peer: PeerIdentity, medium: MediumKind },
    /// 设备属性来自已认证线路；自报设备 ID 和地址只用于展示、发现提示。
    PeerMetadataUpdated { peer: PeerIdentity, medium: MediumKind, metadata: PeerMetadata },
    /// 已认证对端断开或从当前代次会话表移除。
    PeerDisconnected { peer: PeerIdentity },
    /// 发现层首次观测到某对端设备。
    PeerDiscovered { device_id: String },
    /// 发现层观测到已知对端设备的属性发生变更。
    PeerUpdated { device_id: String },
    /// 发现层中原有对端设备已离线或超时移除。
    PeerLost { device_id: String },
    /// 出站逻辑请求已收到受当前会话密钥保护的成功应答，数据 Socket 可能尚未建立。
    LogicalChannelConfirmed { peer: PeerIdentity, service_name: String, trust_level: u32, lease_id: super::ChannelLeaseId },
    /// 出站逻辑请求协商失败；状态码仅来自对应已认证且受会话密钥保护的应答。
    LogicalChannelFailed { peer: PeerIdentity, service_name: String, trust_level: u32, status: Option<u32>, detail: String, lease_id: super::ChannelLeaseId },
    /// 逻辑通道或数据流已开启并进入服务调度。
    ChannelOpened { peer: PeerIdentity, service_name: String, channel_id: u32, lease_id: super::ChannelLeaseId },
    /// 逻辑通道或数据流已关闭。
    ChannelClosed { peer: PeerIdentity, service_name: String, channel_id: u32, reason: CloseReason, lease_id: super::ChannelLeaseId },
    /// 逻辑通道准入失败或传输期出现错误。
    ChannelError { service_name: String, channel_id: u32, detail: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageCenterPeer {
    pub peer: PeerIdentity,
    pub medium: MediumKind,
}

/// 当前运行代次内最近一次从已认证线路获得的可展示设备属性；断线后保留至代次停止。
#[derive(Clone, Debug, PartialEq)]
pub struct PeerMetadataSnapshot {
    pub peer: PeerIdentity,
    pub medium: MediumKind,
    pub metadata: PeerMetadata,
}

/// 已认证线路交换的可展示属性。不包含 AdvKey、账号、证书、凭据或原始业务扩展。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerMetadata {
    pub advertised_device_id: Option<String>,
    pub device_name: String,
    pub device_type: u32,
    pub model_name: String,
    pub market_name: String,
    pub lyra_version: String,
    pub ssid: String,
    pub screen_state: Option<i32>,
    pub wlan_endpoint: Option<SocketAddr>,
    pub business_services: Vec<BusinessServiceInfoFrame>,
}

impl PeerMetadata {
    pub fn from_device_info(verified_device_type: u32, frame: &TrustedDeviceInfoFrame) -> Self {
        let sanitize = |value: &str| value.trim().chars().filter(|ch| !ch.is_control()).take(128).collect::<String>();
        let advertised_device_id = ShortDeviceId::from_hex(&frame.device_id_short)
            .or_else(|| ShortDeviceId::from_hex(&frame.device_id)).map(|id| id.to_string());
        let wlan_endpoint = frame.ip.parse::<IpAddr>().ok().zip(u16::try_from(frame.kcp_port).ok())
            .filter(|(ip, port)| !ip.is_unspecified() && !ip.is_multicast() && *port != 0)
            .map(|(ip, port)| SocketAddr::new(ip, port));
        Self {
            advertised_device_id,
            device_name: sanitize(&frame.device_name),
            device_type: verified_device_type,
            model_name: sanitize(&frame.model_name),
            market_name: sanitize(&frame.market_name),
            lyra_version: sanitize(&frame.lyra_version),
            ssid: sanitize(&frame.ssid),
            screen_state: Some(frame.screen_state),
            wlan_endpoint,
            business_services: frame.business_services.iter().filter_map(|service| {
                let service_name = sanitize(&service.service_name);
                if service_name.is_empty() { return None; }
                Some(BusinessServiceInfoFrame {
                    service_name,
                    package_name: sanitize(&service.package_name),
                    flag: service.flag,
                    ..Default::default()
                })
            }).collect(),
        }
    }
}

struct ReadyEntry {
    generation: u64,
    peer: MessageCenterPeer,
    references: usize,
}

#[derive(Default)]
struct MetadataState {
    generation: Option<u64>,
    peers: Vec<PeerMetadataSnapshot>,
}

#[derive(Default)]
pub(super) struct EventBus {
    subscribers: Mutex<Vec<mpsc::SyncSender<EngineEvent>>>,
    ready: Mutex<Vec<ReadyEntry>>,
    metadata: Mutex<MetadataState>,
}

impl EventBus {
    pub(super) fn subscribe(&self, capacity: usize) -> mpsc::Receiver<EngineEvent> {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        self.subscribers.lock().unwrap().push(sender);
        receiver
    }

    pub(super) fn publish(&self, event: EngineEvent) {
        if let EngineEvent::EngineStateChanged { state: EngineState::Stopped, generation } = &event {
            self.ready.lock().unwrap().retain(|entry| entry.generation != *generation);
        }
        if let EngineEvent::EngineStateChanged { state, generation } = &event {
            let mut metadata = self.metadata.lock().unwrap();
            if *state == EngineState::Running {
                if metadata.generation != Some(*generation) {
                    metadata.peers.clear();
                    metadata.generation = Some(*generation);
                }
            } else {
                metadata.generation = None;
                metadata.peers.clear();
            }
            self.broadcast(event);
            return;
        }
        self.broadcast(event);
    }

    fn broadcast(&self, event: EngineEvent) {
        self.subscribers.lock().unwrap().retain(|subscriber| {
            !matches!(subscriber.try_send(event.clone()), Err(mpsc::TrySendError::Disconnected(_)))
        });
    }

    /// 状态先更新再非阻塞投递；过期工作者不能把前一账号或运行代次的元数据带入新快照。
    pub(super) fn peer_metadata_updated(&self, generation: u64, peer: PeerIdentity, medium: MediumKind, metadata: PeerMetadata) {
        let mut state = self.metadata.lock().unwrap();
        if state.generation != Some(generation) { return; }
        let snapshot = PeerMetadataSnapshot { peer: peer.clone(), medium, metadata: metadata.clone() };
        if let Some(entry) = state.peers.iter_mut().find(|entry| entry.peer.cert_did == peer.cert_did && entry.medium == medium) {
            *entry = snapshot;
        } else {
            state.peers.push(snapshot);
        }
        self.broadcast(EngineEvent::PeerMetadataUpdated { peer, medium, metadata });
    }

    pub(super) fn peer_metadata(&self, generation: u64) -> Vec<PeerMetadataSnapshot> {
        let state = self.metadata.lock().unwrap();
        if state.generation == Some(generation) { state.peers.clone() } else { Vec::new() }
    }

    /// 同一设备同一介质可同时存在双向物理会话，只在第一条就绪时发布 Ready。
    pub(super) fn message_center_ready(&self, generation: u64, peer: PeerIdentity, medium: MediumKind) {
        let mut ready = self.ready.lock().unwrap();
        if let Some(entry) = ready.iter_mut().find(|entry| entry.generation == generation
            && entry.peer.medium == medium && entry.peer.peer.cert_did == peer.cert_did) {
            entry.references += 1;
            return;
        }
        ready.push(ReadyEntry { generation, peer: MessageCenterPeer { peer: peer.clone(), medium }, references: 1 });
        self.publish(EngineEvent::MessageCenterReady { peer, medium });
    }

    pub(super) fn message_center_closed(&self, generation: u64, peer: &PeerIdentity, medium: MediumKind) {
        let mut ready = self.ready.lock().unwrap();
        let Some(index) = ready.iter().position(|entry| entry.generation == generation
            && entry.peer.medium == medium && entry.peer.peer.cert_did == peer.cert_did) else { return; };
        let entry = &mut ready[index];
        entry.references -= 1;
        if entry.references == 0 {
            let removed = ready.swap_remove(index);
            self.publish(EngineEvent::MessageCenterClosed { peer: removed.peer.peer, medium });
        }
    }

    pub(super) fn message_center_peers(&self, generation: u64) -> Vec<MessageCenterPeer> {
        self.ready.lock().unwrap().iter().filter(|entry| entry.generation == generation)
            .map(|entry| entry.peer.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_metadata_excludes_private_service_data_and_uses_verified_device_type() {
        let frame = TrustedDeviceInfoFrame {
            device_id_short: "01020304".into(),
            device_type: 2,
            device_name: format!(" \n{} ", "示例".repeat(80)),
            business_services: vec![BusinessServiceInfoFrame {
                service_name: " fixture-service ".into(), package_name: "fixture.pkg".into(),
                flag: 7, service_data: vec![1, 2, 3], customized_app_name: "不公开".into(),
            }],
            adv_key: vec![3; 32],
            ..Default::default()
        };
        let metadata = PeerMetadata::from_device_info(4, &frame);
        assert_eq!(metadata.device_type, 4);
        assert_eq!(metadata.device_name.chars().count(), 128);
        assert_eq!(metadata.advertised_device_id.as_deref(), Some("01020304"));
        assert_eq!(metadata.business_services[0].service_name, "fixture-service");
        assert_eq!(metadata.business_services[0].flag, 7);
        assert!(metadata.business_services[0].service_data.is_empty());
        assert!(metadata.business_services[0].customized_app_name.is_empty());
    }

    #[test]
    fn readiness_counts_each_medium_and_each_generation_independently() {
        let bus = EventBus::default();
        let events = bus.subscribe(16);
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert", None).unwrap();
        bus.message_center_ready(1, peer.clone(), MediumKind::Wlan);
        bus.message_center_ready(1, peer.clone(), MediumKind::Wlan);
        bus.message_center_ready(1, peer.clone(), MediumKind::Ble);
        assert_eq!(bus.message_center_peers(1).len(), 2);
        assert!(bus.message_center_peers(2).is_empty());
        bus.message_center_closed(1, &peer, MediumKind::Wlan);
        assert_eq!(bus.message_center_peers(1).len(), 2);
        bus.message_center_closed(1, &peer, MediumKind::Wlan);
        assert_eq!(bus.message_center_peers(1).len(), 1);
        assert_eq!(events.try_iter().count(), 3);
    }

    #[test]
    fn peer_metadata_snapshot_recovers_dropped_events_and_rejects_old_generations() {
        let bus = EventBus::default();
        bus.publish(EngineEvent::EngineStateChanged { state: EngineState::Running, generation: 1 });
        let receiver = bus.subscribe(1);
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert", None).unwrap();
        let metadata = |name: &str| PeerMetadata::from_device_info(4, &TrustedDeviceInfoFrame {
            device_name: name.into(), ..Default::default()
        });
        bus.peer_metadata_updated(1, peer.clone(), MediumKind::Wlan, metadata("旧值"));
        bus.peer_metadata_updated(1, peer.clone(), MediumKind::Wlan, metadata("新值"));
        bus.peer_metadata_updated(1, peer.clone(), MediumKind::Ble, metadata("蓝牙"));
        let EngineEvent::PeerMetadataUpdated { metadata: event_metadata, .. } = receiver.try_recv().unwrap() else { panic!("期望设备元数据事件") };
        assert_eq!(event_metadata.device_name, "旧值");
        assert!(receiver.try_recv().is_err());
        let snapshot = bus.peer_metadata(1);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.iter().find(|entry| entry.medium == MediumKind::Wlan).unwrap().metadata.device_name, "新值");
        assert_eq!(snapshot.iter().find(|entry| entry.medium == MediumKind::Ble).unwrap().metadata.device_name, "蓝牙");
        bus.publish(EngineEvent::PeerDisconnected { peer: peer.clone() });
        assert_eq!(bus.peer_metadata(1), snapshot);
        bus.publish(EngineEvent::EngineStateChanged { state: EngineState::Stopping, generation: 1 });
        assert!(bus.peer_metadata(1).is_empty());
        bus.peer_metadata_updated(1, peer.clone(), MediumKind::Wlan, metadata("旧代次"));
        bus.publish(EngineEvent::EngineStateChanged { state: EngineState::Stopped, generation: 1 });
        bus.publish(EngineEvent::EngineStateChanged { state: EngineState::Running, generation: 2 });
        bus.peer_metadata_updated(1, peer.clone(), MediumKind::Wlan, metadata("旧代次"));
        assert!(bus.peer_metadata(2).is_empty());
        bus.peer_metadata_updated(2, peer, MediumKind::Ble, metadata("新代次"));
        assert_eq!(bus.peer_metadata(2)[0].metadata.device_name, "新代次");
        assert!(bus.peer_metadata(1).is_empty());
    }
}
