//! 将业务周期活动接入 SDK 根线路；同一个认证设备只维护一份订阅。

use crate::continuity::device_type::{DeviceCapabilities, DeviceKind};
use crate::continuity::netbus::peer::ShortDeviceId;
use crate::continuity::session::route_activity::{
    ActivityOpenReceipt, RouteActivities, RouteActivityRegistry,
};
use interconnect_core::sdk::{
    ChannelState, DeliveryReceipt, DeliveryState, EngineRoutes, EngineSnapshot, InterconnectEngine,
    MediumKind, MessageCenterPeer, PeerMetadataSnapshot, TopicEnvelope,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

struct Pending {
    receipt: ActivityOpenReceipt,
    service: String,
    delivery: DeliveryReceipt,
    started: Instant,
}

struct Activity {
    cert_did: String,
    capabilities: DeviceCapabilities,
    activity: RouteActivities,
    pending: Option<Pending>,
    opened: Option<(String, interconnect_core::sdk::ChannelSender)>,
    next_open: Instant,
    topic_deliveries: Vec<(TopicEnvelope, DeliveryReceipt)>,
}

/// 仅从当前 WLAN 认证对端的精确身份元数据推导能力集；元数据未就绪时返回 `None`，避免盲发手机专属订阅。
fn wlan_peer_capabilities(
    ready: &MessageCenterPeer,
    metadata: &[PeerMetadataSnapshot],
) -> Option<DeviceCapabilities> {
    if ready.medium != MediumKind::Wlan {
        return None;
    }
    metadata.iter().find_map(|entry| {
        (entry.medium == MediumKind::Wlan
            && entry.peer.short_id == ready.peer.short_id
            && entry.peer.cert_did == ready.peer.cert_did)
            .then(|| DeviceKind::from_lyra_type(entry.metadata.device_type).capabilities())
    })
}

impl Drop for Activity {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending { pending.delivery.cancel_queued(); }
        for (_, receipt) in &self.topic_deliveries { receipt.cancel_queued(); }
    }
}

pub(super) struct NativeActivities {
    registry: RouteActivityRegistry,
    routes: EngineRoutes,
    peers: HashMap<ShortDeviceId, Activity>,
}

impl NativeActivities {
    pub(super) fn new(registry: RouteActivityRegistry, routes: EngineRoutes) -> Self {
        Self {
            registry,
            routes,
            peers: HashMap::new(),
        }
    }

    pub(super) fn has_active_work(&self) -> bool {
        self.peers
            .values()
            .any(|entry| entry.pending.is_some() || !entry.topic_deliveries.is_empty())
    }

    /// 返回通道重开与通知握手所需的最近截止时间；所有在线对端均已稳定就绪时返回 `None`。
    /// 仅当对端没有在途主题投递时才计算通知握手截止时间，避免与 `tick()` 的在途门控形成 0ms 空转。
    pub(super) fn next_deadline(
        &self,
        notify_trans: &crate::services::notify_trans::NotifyTransService,
        now: Instant,
    ) -> Option<Instant> {
        let relay_enabled = notify_trans.is_relay_enabled();
        let mut earliest: Option<Instant> = None;
        for (&id, entry) in &self.peers {
            if entry.topic_deliveries.is_empty() {
                if let Some(deadline) = notify_trans.next_client_deadline_for(&id.to_string(), now) {
                    earliest = Some(earliest.map_or(deadline, |cur| cur.min(deadline)));
                }
            }
            if relay_enabled
                && entry.capabilities.notification_relay
                && entry.pending.is_none()
                && entry.opened.is_none()
            {
                earliest = Some(earliest.map_or(entry.next_open, |cur| cur.min(entry.next_open)));
            }
        }
        earliest
    }

    pub(super) fn tick(
        &mut self,
        engine: &InterconnectEngine,
        snapshot: &EngineSnapshot,
        local_id: &str,
    ) {
        let now = Instant::now();
        self.peers.retain(|id, entry| {
            snapshot.message_center_peers.iter().any(|ready| {
                ready.medium == MediumKind::Wlan
                    && ready.peer.short_id == *id
                    && ready.peer.cert_did == entry.cert_did
                    && wlan_peer_capabilities(ready, &snapshot.peer_metadata)
                        == Some(entry.capabilities)
            })
        });
        for ready in snapshot
            .message_center_peers
            .iter()
            .filter(|entry| entry.medium == MediumKind::Wlan)
        {
            let Some(capabilities) = wlan_peer_capabilities(ready, &snapshot.peer_metadata) else {
                continue;
            };
            let id = ready.peer.short_id;
            let entry = self.peers.entry(id).or_insert_with(|| {
                let mut activity = self.registry.create_native(self.routes.clone());
                activity.attach_for_capabilities(&ready.peer, capabilities);
                Activity {
                    cert_did: ready.peer.cert_did.clone(),
                    capabilities,
                    activity,
                    pending: None,
                    opened: None,
                    next_open: now,
                    topic_deliveries: Vec::new(),
                }
            });
            entry.topic_deliveries.retain(|(_, receipt)| !receipt.snapshot().state.is_terminal());
            // 不因本地队列积压而不断生成新的订阅请求。
            if entry.topic_deliveries.is_empty() {
            if let Ok(frames) = entry.activity.poll_topic_frames(local_id, now) {
                for frame in frames {
                    if let Ok(records) =
                        interconnect_core::sdk::topic::decode_compatible_topic_sync_records(&frame)
                    {
                        for record in records {
                            let topic = TopicEnvelope::from(record);
                            match engine.publish_topic_tracked(
                                id,
                                topic.key.clone(),
                                topic.base_data.clone(),
                                topic.extend_data.clone(),
                            ) {
                                Ok(receipt) => {
                                    entry.activity.report_topic_delivery(&topic, Some(&receipt));
                                    entry.topic_deliveries.push((topic, receipt));
                                }
                                Err(error) => {
                                    entry.activity.report_topic_delivery(&topic, None);
                                    tracing::debug!(%error, "SDK 周期业务主题未入队");
                                }
                            }
                        }
                    }
                }
            }
            }
            if let Some(request) = &entry.pending {
                let state = request.delivery.snapshot().state;
                let expired = now.duration_since(request.started) > Duration::from_secs(55);
                if expired { request.delivery.cancel_queued(); }
                if state.is_terminal() {
                    let request = entry.pending.take().unwrap();
                    let current = self.routes.sender_for(&id.to_string(), &request.service)
                        .filter(|sender| sender.snapshot().state == ChannelState::Open);
                    let opened = current.is_some() && state != DeliveryState::NotSent;
                    entry.activity.complete_open(request.receipt, opened);
                    if opened { entry.opened = current.map(|sender| (request.service, sender)); }
                }
            }
            if entry
                .opened
                .as_ref()
                .is_some_and(|(_, sender)| !sender.is_open())
            {
                let (service, _) = entry.opened.take().unwrap();
                entry.activity.channel_closed(&service);
            }
            if entry.pending.is_none() && now >= entry.next_open {
                entry.next_open = now + Duration::from_secs(3);
                for pending in entry.activity.due_channel_opens(local_id, now) {
                    let action = pending.action;
                    match self.routes.send_or_open_with_receipt(
                        id,
                        &action.service_name,
                        action.initial_payload,
                        Some(action.trust_level),
                    ) {
                        Ok((_sender, delivery)) => {
                            entry.activity.report_delivery(&pending.receipt, &delivery);
                            entry.pending = Some(Pending {
                                receipt: pending.receipt,
                                service: action.service_name,
                                delivery,
                                started: now,
                            });
                            break;
                        }
                        Err(_) => entry.activity.complete_open(pending.receipt, false),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::netbus::peer::PeerIdentity;
    use interconnect_core::sdk::PeerMetadata;

    #[test]
    fn wlan_peer_capabilities_requires_matching_wlan_metadata() {
        let peer =
            PeerIdentity::from_authenticated(Some("AABBCCDD"), "fixture-did-1", None).unwrap();
        let other =
            PeerIdentity::from_authenticated(Some("AABBCCDD"), "fixture-did-2", None).unwrap();
        let ready = MessageCenterPeer {
            peer: peer.clone(),
            medium: MediumKind::Wlan,
        };
        assert_eq!(wlan_peer_capabilities(&ready, &[]), None);

        let mismatch_cert = [PeerMetadataSnapshot {
            peer: other,
            medium: MediumKind::Wlan,
            metadata: PeerMetadata {
                device_type: 1,
                ..Default::default()
            },
        }];
        assert_eq!(wlan_peer_capabilities(&ready, &mismatch_cert), None);

        let ble_only = [PeerMetadataSnapshot {
            peer: peer.clone(),
            medium: MediumKind::Ble,
            metadata: PeerMetadata {
                device_type: 1,
                ..Default::default()
            },
        }];
        assert_eq!(wlan_peer_capabilities(&ready, &ble_only), None);

        let pc_meta = [PeerMetadataSnapshot {
            peer: peer.clone(),
            medium: MediumKind::Wlan,
            metadata: PeerMetadata {
                device_type: 4,
                ..Default::default()
            },
        }];
        let pc_caps = wlan_peer_capabilities(&ready, &pc_meta).unwrap();
        assert!(!pc_caps.notification_relay);
        assert!(pc_caps.ringfind);

        let phone_meta = [PeerMetadataSnapshot {
            peer,
            medium: MediumKind::Wlan,
            metadata: PeerMetadata {
                device_type: 1,
                ..Default::default()
            },
        }];
        let phone_caps = wlan_peer_capabilities(&ready, &phone_meta).unwrap();
        assert!(phone_caps.notification_relay);
    }

    #[test]
    fn next_deadline_gates_notify_deadline_while_topic_deliveries_in_flight() {
        use std::sync::Arc;

        struct EmptyIdentity;
        impl interconnect_core::sdk::identity_provider::IdentityProvider for EmptyIdentity {
            fn enrolled_identity(
                &self,
                _account: &interconnect_core::sdk::host_adapter::AccountIdentity,
            ) -> anyhow::Result<interconnect_core::sdk::identity_provider::DeviceIdentity> {
                anyhow::bail!("fixture no identity")
            }

            fn available_enrolled_identity(
                &self,
                _account: &interconnect_core::sdk::host_adapter::AccountIdentity,
            ) -> anyhow::Result<Option<interconnect_core::sdk::identity_provider::DeviceIdentity>>
            {
                Ok(None)
            }

            fn enrollment_credential(
                &self,
                _account: &interconnect_core::sdk::host_adapter::AccountIdentity,
            ) -> anyhow::Result<interconnect_core::sdk::identity_provider::ServiceToken> {
                anyhow::bail!("fixture no enrollment credential")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let runtime = super::super::Runtime::open_for_test(dir.path()).unwrap();
        let mut config = interconnect_core::sdk::EngineConfig::new(dir.path().to_path_buf());
        config.network.discovery_enabled = false;
        let engine = InterconnectEngine::with_registry(
            config,
            runtime.sdk_host.clone(),
            Arc::new(EmptyIdentity),
            interconnect_core::sdk::DriverSet::default(),
            Arc::new(interconnect_core::sdk::ServiceRegistry::default()),
            Arc::new(interconnect_core::sdk::RoutePolicy::default()),
        )
        .unwrap();
        engine.start().unwrap();
        let routes = engine.routing_handle().unwrap();

        let notify_trans = Arc::new(crate::services::notify_trans::NotifyTransService::new());
        let peer_id = ShortDeviceId::from_hex("FEED0001").unwrap();
        let _route_guard = notify_trans.attach_client_route("FEED0001");

        let mut activities = NativeActivities::new(RouteActivityRegistry::default(), routes.clone());
        let plugin_routes =
            interconnect_core::sdk::protocol::session_registry::PluginRoutes::default();
        let route = plugin_routes.register("FEED0001", "fixture-topic");
        let receipt = route.sender().send_tracked(vec![1]).unwrap();
        let envelope = TopicEnvelope {
            key: interconnect_core::sdk::TopicKey::Dynamic("fixture".into()),
            sequence: 1,
            base_data: Vec::new(),
            extend_data: Vec::new(),
        };
        let now = Instant::now();
        let future_open = now + Duration::from_secs(3);
        activities.peers.insert(
            peer_id,
            Activity {
                cert_did: "fixture-did-1".to_owned(),
                capabilities: DeviceKind::from_lyra_type(1).capabilities(),
                activity: activities.registry.create_native(routes),
                pending: None,
                opened: None,
                next_open: future_open,
                topic_deliveries: vec![(envelope, receipt)],
            },
        );

        // 1. 通知处于 ExchangingKey 且 next_retry = None，但存在在途主题投递时，
        // next_deadline 不得返回 <= now（避免 0ms 空转），同时 has_active_work 为 true。
        assert!(activities.has_active_work());
        let exchanging_deadline = activities.next_deadline(&notify_trans, now);
        assert!(
            exchanging_deadline.is_none_or(|d| d > now),
            "在途主题投递期间不应返回 <= now 的截止时间: {exchanging_deadline:?}"
        );

        // 2. 关闭通知流转触发 pending_unsubscribe = true，在途主题投递未清空前仍不得返回 <= now。
        notify_trans.set_relay_enabled(false);
        assert!(activities.has_active_work());
        assert_eq!(activities.next_deadline(&notify_trans, now), None);

        // 3. 清空在途主题投递后，pending_unsubscribe 立即返回 <= now 的截止时间。
        activities
            .peers
            .get_mut(&peer_id)
            .unwrap()
            .topic_deliveries
            .clear();
        assert!(!activities.has_active_work());
        let unsub_deadline = activities.next_deadline(&notify_trans, now);
        assert!(
            unsub_deadline.is_some_and(|d| d <= now),
            "清空在途主题投递后应立即返回退订截止时间: {unsub_deadline:?}"
        );

        engine.stop().unwrap();
    }
}
