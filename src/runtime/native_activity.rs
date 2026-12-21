//! 将业务周期活动接入 SDK 根线路；同一个认证设备只维护一份订阅。

use crate::continuity::netbus::peer::ShortDeviceId;
use crate::continuity::session::route_activity::{
    ActivityOpenReceipt, RouteActivities, RouteActivityRegistry,
};
use interconnect_core::sdk::{
    ChannelState, DeliveryReceipt, DeliveryState, EngineRoutes, EngineSnapshot, InterconnectEngine, MediumKind, TopicEnvelope,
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
    activity: RouteActivities,
    pending: Option<Pending>,
    opened: Option<(String, interconnect_core::sdk::ChannelSender)>,
    next_open: Instant,
    topic_deliveries: Vec<(TopicEnvelope, DeliveryReceipt)>,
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

    pub(super) fn tick(
        &mut self,
        engine: &InterconnectEngine,
        snapshot: &EngineSnapshot,
        local_id: &str,
    ) {
        let now = Instant::now();
        self.peers.retain(|id, _| {
            snapshot
                .message_center_peers
                .iter()
                .any(|entry| entry.medium == MediumKind::Wlan && entry.peer.short_id == *id)
        });
        for ready in snapshot
            .message_center_peers
            .iter()
            .filter(|entry| entry.medium == MediumKind::Wlan)
        {
            let id = ready.peer.short_id;
            let entry = self.peers.entry(id).or_insert_with(|| {
                let mut activity = self.registry.create_native(self.routes.clone());
                activity.attach(&ready.peer);
                Activity {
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
