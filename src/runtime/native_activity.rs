//! 将业务周期活动接入 SDK 根线路；同一个认证设备只维护一份订阅。

use crate::continuity::netbus::peer::ShortDeviceId;
use crate::continuity::session::route_activity::{
    ActivityOpenReceipt, RouteActivities, RouteActivityRegistry,
};
use interconnect_core::sdk::{
    EngineEvent, EngineRoutes, EngineSnapshot, InterconnectEngine, MediumKind, TopicEnvelope,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

struct Pending {
    receipt: ActivityOpenReceipt,
    service: String,
    sender: interconnect_core::sdk::ChannelSender,
    started: Instant,
}

struct Activity {
    activity: RouteActivities,
    pending: Option<Pending>,
    opened: Option<(String, interconnect_core::sdk::ChannelSender)>,
    next_open: Instant,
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

    pub(super) fn on_event(&mut self, event: &EngineEvent) {
        if let EngineEvent::ChannelClosed { peer, lease_id, .. } = event {
            if let Some(entry) = self.peers.get_mut(&peer.short_id) {
                if entry
                    .opened
                    .as_ref()
                    .is_some_and(|(_, sender)| sender.lease_id() == *lease_id)
                {
                    let (service, _) = entry.opened.take().unwrap();
                    entry.activity.channel_closed(&service);
                }
            }
            return;
        }
        let (peer, lease_id, opened) = match event {
            EngineEvent::ChannelOpened { peer, lease_id, .. } => (peer, lease_id, true),
            EngineEvent::LogicalChannelFailed { peer, lease_id, .. } => (peer, lease_id, false),
            _ => return,
        };
        if let Some(entry) = self.peers.get_mut(&peer.short_id) {
            if entry
                .pending
                .as_ref()
                .is_some_and(|request| request.sender.lease_id() == *lease_id)
            {
                let request = entry.pending.take().unwrap();
                entry.activity.complete_open(request.receipt, opened);
                if opened {
                    entry.opened = Some((request.service, request.sender));
                }
            }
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
                }
            });
            if let Ok(frames) = entry.activity.poll_topic_frames(local_id, now) {
                for frame in frames {
                    if let Ok(records) =
                        interconnect_core::sdk::topic::decode_compatible_topic_sync_records(&frame)
                    {
                        for record in records {
                            let topic = TopicEnvelope::from(record);
                            if let Err(error) = engine.publish_topic(
                                id,
                                topic.key,
                                topic.base_data,
                                topic.extend_data,
                            ) {
                                tracing::debug!(%error, "SDK 周期业务主题未入队");
                            }
                        }
                    }
                }
            }
            if entry.pending.as_ref().is_some_and(|request| {
                !request.sender.is_open()
                    || now.duration_since(request.started) > Duration::from_secs(55)
            }) {
                let request = entry.pending.take().unwrap();
                request.sender.close();
                entry.activity.complete_open(request.receipt, false);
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
                    match engine.open_rpc_channel(
                        id,
                        &action.service_name,
                        Some(action.initial_payload),
                        Some(action.trust_level),
                    ) {
                        Ok(sender) => {
                            entry.pending = Some(Pending {
                                receipt: pending.receipt,
                                service: action.service_name,
                                sender,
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
