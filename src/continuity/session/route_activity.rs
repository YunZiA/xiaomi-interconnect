//! 已认证根线路上的周期业务活动。服务自行维护订阅状态和初始请求，物理会话只传输线路帧。

use super::route_orchestration::RouteOpenAction;
use crate::continuity::netbus::peer::PeerIdentity;
#[cfg(test)]
use crate::continuity::netbus::session_registry::SessionHandle;
use std::{sync::Arc, time::Instant};

/// 每个工厂为一条物理会话创建独立状态，不能让不同连接共用订阅序号或开通预算。
pub(crate) trait RouteActivity: Send {
    /// 声明该周期活动是否适用于具备指定能力集的对端。
    fn supports_capabilities(
        &self,
        _capabilities: crate::continuity::device_type::DeviceCapabilities,
    ) -> bool {
        true
    }
    fn attach(&mut self, peer: &PeerIdentity);
    fn detach(&mut self);
    fn poll_topic_frames(&mut self, _local_device_id: &str, _now: Instant) -> anyhow::Result<Vec<Vec<u8>>> {
        Ok(Vec::new())
    }
    fn due_channel_opens(&mut self, _local_device_id: &str, _now: Instant) -> Vec<RouteOpenAction> {
        Vec::new()
    }
    fn channel_open_result(&mut self, _service: &str, _opened: bool) {}
    fn channel_delivery(&mut self, _service: &str, _receipt: &interconnect_core::sdk::DeliveryReceipt) {}
    fn topic_delivery(&mut self, _topic: &interconnect_core::sdk::TopicEnvelope, _receipt: Option<&interconnect_core::sdk::DeliveryReceipt>) {}
}

#[derive(Default, Clone)]
pub(crate) struct RouteActivityRegistry {
    factories: Vec<Arc<dyn Fn() -> Box<dyn RouteActivity> + Send + Sync>>,
}

impl RouteActivityRegistry {
    pub(crate) fn register(
        &mut self,
        factory: impl Fn() -> Box<dyn RouteActivity> + Send + Sync + 'static,
    ) {
        self.factories.push(Arc::new(factory));
    }

    #[cfg(test)]
    pub(crate) fn create(&self, sessions: SessionHandle) -> RouteActivities {
        let activities: Vec<_> = self.factories.iter().map(|factory| factory()).collect();
        let count = activities.len();
        RouteActivities {
            activities,
            attached_activities: vec![false; count],
            admitted: Arc::new(move |peer: &PeerIdentity| sessions.is_active()
                && sessions.peer_identity(peer.short_id).is_some_and(|registered| registered.cert_did == peer.cert_did)),
            attached: None,
            attachment_epoch: 0,
        }
    }

    pub(crate) fn create_native(&self, routes: interconnect_core::sdk::EngineRoutes) -> RouteActivities {
        let activities: Vec<_> = self.factories.iter().map(|factory| factory()).collect();
        let count = activities.len();
        RouteActivities {
            activities,
            attached_activities: vec![false; count],
            admitted: Arc::new(move |peer| routes.is_active() && routes.resolve_peer(&peer.short_id.to_string())
                .is_some_and(|registered| registered.cert_did == peer.cert_did)),
            attached: None,
            attachment_epoch: 0,
        }
    }
}

pub(crate) struct PendingActivityOpen {
    pub(crate) action: RouteOpenAction,
    pub(crate) receipt: ActivityOpenReceipt,
}

/// 回执绑定具体注册者及根线路的接纳代次，旧连接的结果不能更新新连接的订阅状态。
pub(crate) struct ActivityOpenReceipt {
    owner: usize,
    attachment_epoch: u64,
    service: String,
}

pub(crate) struct RouteActivities {
    activities: Vec<Box<dyn RouteActivity>>,
    attached_activities: Vec<bool>,
    admitted: Arc<dyn Fn(&PeerIdentity) -> bool + Send + Sync>,
    attached: Option<PeerIdentity>,
    attachment_epoch: u64,
}

impl RouteActivities {
    pub(crate) fn report_delivery(&mut self, receipt: &ActivityOpenReceipt, delivery: &interconnect_core::sdk::DeliveryReceipt) {
        if self.is_active()
            && receipt.attachment_epoch == self.attachment_epoch
            && self.attached_activities.get(receipt.owner).copied().unwrap_or(false)
        {
            if let Some(activity) = self.activities.get_mut(receipt.owner) {
                activity.channel_delivery(&receipt.service, delivery);
            }
        }
    }

    pub(crate) fn report_topic_delivery(&mut self, topic: &interconnect_core::sdk::TopicEnvelope, receipt: Option<&interconnect_core::sdk::DeliveryReceipt>) {
        if self.is_active() {
            for (activity, &is_attached) in self.activities.iter_mut().zip(&self.attached_activities) {
                if is_attached {
                    activity.topic_delivery(topic, receipt);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn attach(&mut self, peer: &PeerIdentity) {
        self.detach();
        if peer.cert_did.is_empty() || !(self.admitted)(peer) {
            return;
        }
        for (activity, is_attached) in self.activities.iter_mut().zip(&mut self.attached_activities) {
            *is_attached = true;
            activity.attach(peer);
        }
        self.attached = Some(peer.clone());
    }

    /// 仅挂载支持目标对端能力集的周期活动，避免对电脑等对端发起手机专属订阅。
    pub(crate) fn attach_for_capabilities(
        &mut self,
        peer: &PeerIdentity,
        capabilities: crate::continuity::device_type::DeviceCapabilities,
    ) {
        self.detach();
        if peer.cert_did.is_empty() || !(self.admitted)(peer) {
            return;
        }
        for (activity, is_attached) in self.activities.iter_mut().zip(&mut self.attached_activities) {
            if activity.supports_capabilities(capabilities) {
                *is_attached = true;
                activity.attach(peer);
            }
        }
        self.attached = Some(peer.clone());
    }

    pub(crate) fn detach(&mut self) {
        if self.attached.take().is_some() {
            for (activity, is_attached) in self.activities.iter_mut().zip(&mut self.attached_activities) {
                if *is_attached {
                    activity.detach();
                    *is_attached = false;
                }
            }
            self.attachment_epoch = self.attachment_epoch.wrapping_add(1);
        }
    }

    fn is_active(&self) -> bool {
        self.attached.as_ref().is_some_and(|peer| (self.admitted)(peer))
    }

    /// 禁用业务仍可能需要发送注销主题，因此此处不按注册表开关统一丢弃活动输出。
    pub(crate) fn poll_topic_frames(&mut self, local_device_id: &str, now: Instant) -> anyhow::Result<Vec<Vec<u8>>> {
        if !self.is_active() {
            self.detach();
            return Ok(Vec::new());
        }
        let mut frames = Vec::new();
        for (activity, &is_attached) in self.activities.iter_mut().zip(&self.attached_activities) {
            if !is_attached {
                continue;
            }
            if !self.attached.as_ref().is_some_and(|peer| (self.admitted)(peer)) {
                break;
            }
            frames.extend(activity.poll_topic_frames(local_device_id, now)?);
        }
        if !self.is_active() {
            self.detach();
            frames.clear();
        }
        Ok(frames)
    }

    pub(crate) fn due_channel_opens(&mut self, local_device_id: &str, now: Instant) -> Vec<PendingActivityOpen> {
        if !self.is_active() {
            self.detach();
            return Vec::new();
        }
        let peer = self.attached.as_ref().expect("已检查活动线路");
        let mut requests = Vec::new();
        for (owner, (activity, &is_attached)) in self.activities.iter_mut().zip(&self.attached_activities).enumerate() {
            if !is_attached {
                continue;
            }
            for action in activity.due_channel_opens(local_device_id, now) {
                if peer.matches(&action.device_id) && !action.service_name.is_empty() {
                    let receipt = ActivityOpenReceipt {
                        owner,
                        attachment_epoch: self.attachment_epoch,
                        service: action.service_name.clone(),
                    };
                    requests.push(PendingActivityOpen { action, receipt });
                }
            }
        }
        if !self.is_active() {
            self.detach();
            requests.clear();
        }
        requests
    }

    /// 开通请求成功仅表示已有子路由开始协商，最终业务连接状态仍由服务处理器决定。
    pub(crate) fn complete_open(&mut self, receipt: ActivityOpenReceipt, opened: bool) {
        if !self.is_active()
            || receipt.attachment_epoch != self.attachment_epoch
            || !self.attached_activities.get(receipt.owner).copied().unwrap_or(false)
        {
            return;
        }
        if let Some(activity) = self.activities.get_mut(receipt.owner) {
            activity.channel_open_result(&receipt.service, opened);
        }
    }

    /// 活动的子通道已关闭，允许业务在仍有效的根线路上重新开通。
    pub(crate) fn channel_closed(&mut self, service: &str) {
        if self.is_active() {
            for (activity, &is_attached) in self.activities.iter_mut().zip(&self.attached_activities) {
                if is_attached {
                    activity.channel_open_result(service, false);
                }
            }
        }
    }
}

impl Drop for RouteActivities {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Probe {
        peer: Option<String>,
        reports: Arc<Mutex<Vec<bool>>>,
    }

    impl RouteActivity for Probe {
        fn attach(&mut self, peer: &PeerIdentity) {
            self.peer = Some(peer.short_id.to_string());
        }
        fn detach(&mut self) {
            self.peer = None;
        }
        fn due_channel_opens(&mut self, _: &str, _: Instant) -> Vec<RouteOpenAction> {
            self.peer.as_ref().map(|device_id| RouteOpenAction {
                device_id: device_id.clone(),
                service_name: "fixture:service".into(),
                trust_level: 0x10,
                initial_payload: vec![],
            }).into_iter().collect()
        }
        fn channel_open_result(&mut self, _: &str, opened: bool) {
            self.reports.lock().unwrap().push(opened);
        }
    }

    #[test]
    fn receipts_do_not_cross_attachments_or_stopped_generation() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let mut registry = RouteActivityRegistry::default();
        let probe_reports = reports.clone();
        registry.register(move || Box::new(Probe { peer: None, reports: probe_reports.clone() }));
        let sessions = SessionHandle::default();
        let mut route = registry.create(sessions.clone());
        let peer = PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert-did", None).unwrap();
        let _registration = sessions.register(&peer).unwrap();
        let now = Instant::now();
        assert!(route.due_channel_opens("fixture-local", now).is_empty());
        route.attach(&peer);
        let first = route.due_channel_opens("fixture-local", now).pop().unwrap();
        route.detach();
        route.attach(&peer);
        route.complete_open(first.receipt, true);
        assert!(reports.lock().unwrap().is_empty());
        let next = route.due_channel_opens("fixture-local", now).pop().unwrap();
        route.complete_open(next.receipt, false);
        assert_eq!(*reports.lock().unwrap(), vec![false]);
        let stopped = route.due_channel_opens("fixture-local", now).pop().unwrap();
        sessions.invalidate();
        route.complete_open(stopped.receipt, true);
        assert!(route.due_channel_opens("fixture-local", now).is_empty());
        assert_eq!(*reports.lock().unwrap(), vec![false]);
    }

    struct NotificationOnlyProbe {
        peer: Option<String>,
    }

    impl RouteActivity for NotificationOnlyProbe {
        fn supports_capabilities(
            &self,
            capabilities: crate::continuity::device_type::DeviceCapabilities,
        ) -> bool {
            capabilities.notification_relay
        }
        fn attach(&mut self, peer: &PeerIdentity) {
            self.peer = Some(peer.short_id.to_string());
        }
        fn detach(&mut self) {
            self.peer = None;
        }
        fn due_channel_opens(&mut self, _: &str, _: Instant) -> Vec<RouteOpenAction> {
            self.peer
                .as_ref()
                .map(|device_id| RouteOpenAction {
                    device_id: device_id.clone(),
                    service_name: "fixture:notify".into(),
                    trust_level: 0x10,
                    initial_payload: vec![],
                })
                .into_iter()
                .collect()
        }
    }

    #[test]
    fn attach_for_capabilities_skips_unsupported_activities() {
        use crate::continuity::device_type::DeviceKind;

        let mut registry = RouteActivityRegistry::default();
        registry.register(|| Box::new(NotificationOnlyProbe { peer: None }));
        let sessions = SessionHandle::default();
        let mut route = registry.create(sessions.clone());
        let peer =
            PeerIdentity::from_authenticated(Some("ABCDEF01"), "fixture-cert-did", None).unwrap();
        let _registration = sessions.register(&peer).unwrap();
        let now = Instant::now();

        route.attach_for_capabilities(&peer, DeviceKind::XiaomiPc.capabilities());
        assert!(route.due_channel_opens("fixture-local", now).is_empty());

        route.attach_for_capabilities(&peer, DeviceKind::XiaomiPhone.capabilities());
        assert_eq!(route.due_channel_opens("fixture-local", now).len(), 1);
    }
}
