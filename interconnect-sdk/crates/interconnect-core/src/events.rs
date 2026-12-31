//! 非阻塞引擎事件。慢消费者丢弃最新事件，可从快照重新同步。

use crate::domain::engine::EngineState;
use crate::driver_api::BleStatus;
use crate::{
    domain::peer::PeerIdentity,
};
pub use crate::domain::metadata::PeerMetadata;
#[cfg(test)]
use crate::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::{service_contract::context::{CloseReason, MediumKind, ChannelLeaseId}, errors::SdkErrorCode};
use crate::util::lock_policy::{CacheMutex, LatchMutex};
use std::sync::{mpsc, Arc};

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
    LogicalChannelConfirmed { peer: PeerIdentity, service_name: String, trust_level: u32, lease_id: ChannelLeaseId },
    /// 出站逻辑请求协商失败；状态码仅来自对应已认证且受会话密钥保护的应答。
    LogicalChannelFailed { peer: PeerIdentity, service_name: String, trust_level: u32, status: Option<u32>, detail: String, lease_id: ChannelLeaseId },
    /// 已在认证 WLAN 会话上拒绝同网对端的 P2P 子路由。对端是否改用 WLAN 仍须另行确认。
    InboundLanFallbackTriggered { peer: PeerIdentity, service_name: String, wire_service: String },
    /// 逻辑通道或数据流已开启并进入服务调度。
    ChannelOpened { peer: PeerIdentity, service_name: String, channel_id: u32, lease_id: ChannelLeaseId },
    /// 逻辑通道或数据流已关闭。
    ChannelClosed { peer: PeerIdentity, service_name: String, channel_id: u32, reason: CloseReason, lease_id: ChannelLeaseId },
    /// 逻辑通道准入失败或传输期出现错误。
    ChannelError { service_name: String, channel_id: u32, code: SdkErrorCode, detail: String },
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

struct Subscriber {
    sender: mpsc::SyncSender<EngineEvent>,
    on_event: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub(super) struct EventBus {
    subscribers: LatchMutex<Vec<Subscriber>>,
    ready: CacheMutex<Vec<ReadyEntry>>,
    metadata: CacheMutex<MetadataState>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self {
            subscribers: LatchMutex::new(Vec::new()),
            ready: CacheMutex::new(Vec::new(), "引擎就绪通道缓存"),
            metadata: CacheMutex::new(MetadataState::default(), "引擎对端元数据快照缓存"),
        }
    }
}

impl EventBus {
    pub(super) fn subscribe(&self, capacity: usize) -> mpsc::Receiver<EngineEvent> {
        self.subscribe_with_waker(capacity, None)
    }

    pub(super) fn subscribe_with_waker(
        &self,
        capacity: usize,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> mpsc::Receiver<EngineEvent> {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        self.subscribers
            .with(|subscribers| subscribers.push(Subscriber { sender, on_event }));
        receiver
    }

    pub(super) fn publish(&self, event: EngineEvent) {
        if let EngineEvent::EngineStateChanged { state: EngineState::Stopped, generation } = &event {
            self.ready.lock().retain(|entry| entry.generation != *generation);
        }
        if let EngineEvent::EngineStateChanged { state, generation } = &event {
            let mut metadata = self.metadata.lock();
            if *state == EngineState::Running {
                if metadata.generation != Some(*generation) {
                    metadata.peers.clear();
                    metadata.generation = Some(*generation);
                }
            } else {
                metadata.generation = None;
                metadata.peers.clear();
            }
            drop(metadata);
            self.broadcast(event);
            return;
        }
        self.broadcast(event);
    }

    fn broadcast(&self, event: EngineEvent) {
        let mut wakers = Vec::new();
        self.subscribers.with(|subscribers| {
            subscribers.retain(|subscriber| match subscriber.sender.try_send(event.clone()) {
                // 队列满时同样唤醒慢消费者，促使其排空队列并从快照补齐状态。
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => {
                    if let Some(wake) = &subscriber.on_event {
                        wakers.push(Arc::clone(wake));
                    }
                    true
                }
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            });
        });
        for wake in wakers {
            wake();
        }
    }

    /// 状态先更新再非阻塞投递；过期工作者不能把前一账号或运行代次的元数据带入新快照。
    pub(super) fn peer_metadata_updated(&self, generation: u64, peer: PeerIdentity, medium: MediumKind, metadata: PeerMetadata) {
        let mut state = self.metadata.lock();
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
        let state = self.metadata.lock();
        if state.generation == Some(generation) { state.peers.clone() } else { Vec::new() }
    }

    /// 同一设备同一介质可同时存在双向物理会话，只在第一条就绪时发布 Ready。
    pub(super) fn message_center_ready(&self, generation: u64, peer: PeerIdentity, medium: MediumKind) {
        let mut ready = self.ready.lock();
        if let Some(entry) = ready.iter_mut().find(|entry| entry.generation == generation
            && entry.peer.medium == medium && entry.peer.peer.cert_did == peer.cert_did) {
            entry.references += 1;
            return;
        }
        ready.push(ReadyEntry { generation, peer: MessageCenterPeer { peer: peer.clone(), medium }, references: 1 });
        self.publish(EngineEvent::MessageCenterReady { peer, medium });
    }

    pub(super) fn message_center_closed(&self, generation: u64, peer: &PeerIdentity, medium: MediumKind) {
        let mut ready = self.ready.lock();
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
        self.ready.lock().iter().filter(|entry| entry.generation == generation)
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
            business_services: vec![crate::wire::sync_frame::BusinessServiceInfoFrame {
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
        assert!(!metadata.mirror_support_screen_from);

        let cast_frame = TrustedDeviceInfoFrame {
            device_id_short: "01020304".into(),
            device_type: 1,
            business_services: vec![crate::wire::sync_frame::BusinessServiceInfoFrame {
                service_name: "cast".into(),
                package_name: "com.xiaomi.mirror".into(),
                flag: 0,
                service_data: vec![0x00, 0x00, 0x00, 0x40],
                customized_app_name: String::new(),
            }],
            ..Default::default()
        };
        let cast_metadata = PeerMetadata::from_device_info(1, &cast_frame);
        assert!(cast_metadata.mirror_support_screen_from);
        assert!(cast_metadata.business_services[0].service_data.is_empty());

        let other_frame = TrustedDeviceInfoFrame {
            device_id_short: "01020304".into(),
            device_type: 1,
            business_services: vec![crate::wire::sync_frame::BusinessServiceInfoFrame {
                service_name: "other".into(),
                package_name: "com.xiaomi.mirror".into(),
                flag: 0,
                service_data: vec![0x00, 0x00, 0x00, 0x40],
                customized_app_name: String::new(),
            }],
            ..Default::default()
        };
        assert!(!PeerMetadata::from_device_info(1, &other_frame).mirror_support_screen_from);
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

    #[test]
    fn subscribe_with_waker_notifies_on_delivery_and_overflow_but_stops_after_disconnect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bus = EventBus::default();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let receiver = bus.subscribe_with_waker(
            1,
            Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            })),
        );
        bus.publish(EngineEvent::PeerDiscovered {
            device_id: "FEED0001".into(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        // 队列容量为 1 且未消费时，第二条事件触发 Full 溢出，但仍须唤醒订阅者。
        bus.publish(EngineEvent::PeerUpdated {
            device_id: "FEED0001".into(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        drop(receiver);
        bus.publish(EngineEvent::PeerLost {
            device_id: "FEED0001".into(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }
}
