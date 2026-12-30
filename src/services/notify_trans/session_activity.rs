//! 通知流转在已认证根线路上的周期订阅及附加 RPC 启动，由业务持有状态和线路名称。

use super::{ClientRouteGuard, NotifyTransService};
use crate::continuity::{
    netbus::peer::PeerIdentity,
    session::{route_activity::{RouteActivity, RouteActivityRegistry}, route_orchestration::RouteOpenAction},
};
use std::{sync::Arc, time::Instant};

const SUBSCRIPTION_SERVICE: &str = "com.milink.service:NotificationTrans";

struct NotificationRouteActivity {
    service: Arc<NotifyTransService>,
    route: Option<ClientRouteGuard>,
    peer_id: Option<String>,
    sequence: u8,
    rpc_opened: bool,
}

impl RouteActivity for NotificationRouteActivity {
    fn supports_capabilities(
        &self,
        capabilities: crate::continuity::device_type::DeviceCapabilities,
    ) -> bool {
        capabilities.notification_relay
    }

    fn attach(&mut self, peer: &PeerIdentity) {
        let peer_id = peer.short_id.to_string();
        self.route = Some(self.service.attach_client_route(&peer_id));
        self.peer_id = Some(peer_id);
        self.rpc_opened = false;
    }

    fn detach(&mut self) {
        self.route = None;
        self.peer_id = None;
        self.rpc_opened = false;
        // 序列属于该物理会话；同一物理连接的根线路再次就绪时继续沿用。
    }

    fn poll_topic_frames(&mut self, local_device_id: &str, now: Instant) -> anyhow::Result<Vec<Vec<u8>>> {
        // 即使已禁用仍保留 guard，确保最后一个 un_sub 主题能够被发出。
        let Some(route) = self.route.as_ref() else { return Ok(Vec::new()); };
        route.poll_sync_messages(local_device_id, &mut self.sequence, now)
    }

    fn due_channel_opens(&mut self, local_device_id: &str, _now: Instant) -> Vec<RouteOpenAction> {
        if !self.service.is_relay_enabled() {
            self.rpc_opened = false;
            return Vec::new();
        }
        if self.rpc_opened || !self.route.as_ref().is_some_and(ClientRouteGuard::is_current) {
            return Vec::new();
        }
        let Some(peer_id) = self.peer_id.clone() else { return Vec::new(); };
        vec![RouteOpenAction {
            device_id: peer_id,
            service_name: SUBSCRIPTION_SERVICE.into(),
            trust_level: 0x10,
            initial_payload: NotifyTransService::build_jsonrpc_subscribe(local_device_id),
        }]
    }

    fn channel_open_result(&mut self, service: &str, opened: bool) {
        if service == SUBSCRIPTION_SERVICE && self.service.is_relay_enabled()
            && self.route.as_ref().is_some_and(ClientRouteGuard::is_current) {
            self.rpc_opened = opened;
            if let Some(peer) = self.peer_id.as_ref() { self.service.set_channel_ready(peer, opened); }
        }
    }

    fn channel_delivery(&mut self, service: &str, receipt: &interconnect_core::sdk::DeliveryReceipt) {
        if service == SUBSCRIPTION_SERVICE && self.route.as_ref().is_some_and(ClientRouteGuard::is_current) {
            if let Some(peer) = self.peer_id.as_ref() { self.service.track_subscription(peer, receipt.clone()); }
        }
    }

    fn topic_delivery(&mut self, topic: &interconnect_core::sdk::TopicEnvelope, receipt: Option<&interconnect_core::sdk::DeliveryReceipt>) {
        if topic.key == interconnect_core::sdk::TopicKey::Dynamic(super::TOPIC.into())
            && super::MessageEntity::decode(&topic.extend_data).is_ok_and(|entity| entity.method_name == super::constants::METHOD_SUB)
        {
            if let Some(peer) = self.peer_id.as_ref().filter(|_| self.route.as_ref().is_some_and(ClientRouteGuard::is_current)) {
                if let Some(receipt) = receipt {
                    self.service.track_subscription(peer, receipt.clone());
                } else {
                    self.service.update_subscription_delivery(peer, interconnect_core::sdk::DeliveryState::NotSent);
                }
            }
        }
    }
}

pub(crate) fn register(activities: &mut RouteActivityRegistry, service: Arc<NotifyTransService>) {
    activities.register(move || Box::new(NotificationRouteActivity {
        service: service.clone(),
        route: None,
        peer_id: None,
        sequence: 0,
        rpc_opened: false,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::{
        netbus::session_registry::SessionHandle,
        wire::{message_center::{decode_topic_records, TopicRecord}, sync_frame::parse_message_center_sync},
    };
    use std::time::Duration;

    fn decode_frames(frames: Vec<Vec<u8>>) -> Vec<(u8, String)> {
        frames.into_iter().flat_map(|frame| {
            decode_topic_records(&parse_message_center_sync(&frame).unwrap()).unwrap()
        }).map(|record| {
            let TopicRecord::Dynamic(record) = record else { panic!("通知活动只发布动态主题"); };
            assert_eq!(record.topic_name, super::super::TOPIC);
            let message: serde_json::Value = serde_json::from_slice(&record.extend_data).unwrap();
            (record.sequence, message["methodName"].as_str().unwrap().to_string())
        }).collect()
    }

    #[test]
    fn registered_activity_keeps_exchange_retry_unsubscribe_and_reenable_order() {
        use crate::continuity::device_type::DeviceKind;

        let service = Arc::new(NotifyTransService::new());
        service.set_relay_enabled(false);
        let mut registry = RouteActivityRegistry::default();
        register(&mut registry, service.clone());
        let sessions = SessionHandle::default();
        let admit = sessions.clone();
        let mut route = registry.create_with_admission(move |peer| {
            admit.is_active()
                && admit
                    .peer_identity(peer.short_id)
                    .is_some_and(|registered| registered.cert_did == peer.cert_did)
        });
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-notification-cert", None).unwrap();
        let _registration = sessions.register(&peer).unwrap();
        let local = "fixture-local";
        route.attach_for_capabilities(&peer, DeviceKind::XiaomiPhone.capabilities());
        assert!(route.poll_topic_frames(local, Instant::now()).unwrap().is_empty());
        assert!(route.due_channel_opens(local, Instant::now()).is_empty());

        service.set_relay_enabled(true);
        let now = Instant::now() + Duration::from_secs(1);
        let first = route.due_channel_opens(local, now).pop().unwrap();
        assert_eq!(first.action.service_name, SUBSCRIPTION_SERVICE);
        assert_eq!(first.action.initial_payload, NotifyTransService::build_jsonrpc_subscribe(local));
        route.complete_open(first.receipt, false);
        let retry = route.due_channel_opens(local, now).pop().unwrap();
        route.complete_open(retry.receipt, true);
        assert!(route.due_channel_opens(local, now).is_empty());
        assert_eq!(decode_frames(route.poll_topic_frames(local, now).unwrap()), vec![(1, "exc_key".into())]);

        service.set_relay_enabled(false);
        assert!(route.due_channel_opens(local, now).is_empty());
        assert_eq!(decode_frames(route.poll_topic_frames(local, now).unwrap()), vec![(2, "un_sub".into())]);
        assert!(route.poll_topic_frames(local, now).unwrap().is_empty());
        service.set_relay_enabled(true);
        let now = Instant::now() + Duration::from_secs(1);
        assert_eq!(route.due_channel_opens(local, now).len(), 1);
        assert_eq!(decode_frames(route.poll_topic_frames(local, now).unwrap()), vec![(3, "exc_key".into())]);
    }

    #[test]
    fn notification_activity_only_supports_devices_with_notification_relay() {
        use crate::continuity::device_type::DeviceKind;

        let service = Arc::new(NotifyTransService::new());
        let activity = NotificationRouteActivity {
            service,
            route: None,
            peer_id: None,
            sequence: 0,
            rpc_opened: false,
        };
        assert!(activity.supports_capabilities(DeviceKind::XiaomiPhone.capabilities()));
        assert!(activity.supports_capabilities(DeviceKind::XiaomiPad.capabilities()));
        assert!(!activity.supports_capabilities(DeviceKind::XiaomiPc.capabilities()));
        assert!(!activity.supports_capabilities(DeviceKind::OtherPc.capabilities()));
        assert!(!activity.supports_capabilities(DeviceKind::AppleMac.capabilities()));
    }
}
