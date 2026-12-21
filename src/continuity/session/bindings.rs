//! 会话启动时注入的业务处理器及事件出口。各业务适配器分别持有自己的能力。

use std::sync::Arc;

use super::client_handlers::ClientChannelHandlers;
use super::route_orchestration::RouteOrchestratorFactory;
use super::route_activity::RouteActivityRegistry;
use super::inline_business::InlineBusinessRegistry;
use super::service_events::ServiceEventSink;
use crate::continuity::channel_rpc::{
    ChannelSocketWorker, ClipboardSessionSink, SocketBusinessDispatch,
};
use crate::continuity::netbus::session_registry::SessionHandle;

struct UnregisteredDispatch;
impl SocketBusinessDispatch for UnregisteredDispatch {
    fn service_enabled(&self, _service: &str) -> bool {
        false
    }
}

#[derive(Clone)]
pub(crate) struct SessionBindings {
    pub(crate) p2p: Arc<crate::continuity::transport::p2p::P2pTransport>,
    pub(crate) events: ServiceEventSink,
    pub(crate) clipboard: Arc<dyn ClipboardSessionSink>,
    pub(crate) topics: Arc<interconnect_core::sdk::TopicRegistry>,
    pub(crate) socket_worker: ChannelSocketWorker,
    pub(crate) dispatch: Arc<dyn SocketBusinessDispatch>,
    pub(crate) client_channels: ClientChannelHandlers,
    pub(crate) sessions: SessionHandle,
    pub(crate) route_activities: RouteActivityRegistry,
    pub(crate) route_orchestrator: RouteOrchestratorFactory,
    pub(crate) inline_business: InlineBusinessRegistry,
    pub(crate) flush_peer: Arc<dyn Fn(&str) + Send + Sync>,
}

impl SessionBindings {
    pub(crate) fn route_opening(&self, service: &str, peers: &[String]) {
        if self.sessions.is_active() { self.client_channels.route_opening(service, peers); }
    }
    pub(crate) fn route_open_failed(&self, service: &str, peers: &[String]) {
        if self.sessions.is_active() { self.client_channels.route_open_failed(service, peers); }
    }
    pub(crate) fn route_disconnected(&self, service: &str, peer: &str) {
        if self.sessions.is_active() { self.client_channels.route_disconnected(service, peer); }
    }

    /// 迁移期的命名主题入口：已注册的主题（包括禁用的主题）只由 SDK 注册表处理。
    /// 尚未迁移的旧插件通过现有分发端口维持行为，不用 RPC 名称推断 SDK Topic 能力。
    pub(crate) fn dispatch_named_topic(
        &self,
        route: &interconnect_core::sdk::TopicRouteContext,
        record: interconnect_core::sdk::topic::DynamicTopicRecord,
        active: impl Fn() -> bool,
    ) -> anyhow::Result<Vec<interconnect_core::sdk::TopicEnvelope>> {
        use interconnect_core::sdk::{TopicEnvelope, TopicKey};
        let key = TopicKey::Dynamic(record.topic_name.clone());
        if self.topics.contains(&key) {
            let envelope = TopicEnvelope {
                key, sequence: record.sequence, base_data: Vec::new(), extend_data: record.extend_data,
            };
            return self.topics.dispatch_authenticated(route, envelope, active);
        }
        if !active() || route.peer.cert_did.is_empty() || route.channel_id == 0
            || route.trust != interconnect_core::sdk::AuthenticatedTrust::SameAccount {
            return Ok(Vec::new());
        }
        let replies = self.dispatch.dispatch(&record.topic_name, &route.peer.short_id.to_string(), &record.extend_data);
        if !active() { return Ok(Vec::new()); }
        Ok(replies.into_iter().take(32).enumerate().map(|(index, extend_data)| TopicEnvelope {
            key: key.clone(), sequence: record.sequence.wrapping_add(1 + index as u8) & 0x0f,
            base_data: Vec::new(), extend_data,
        }).collect())
    }
}

impl Default for SessionBindings {
    fn default() -> Self {
        Self {
            p2p: Arc::new(crate::continuity::transport::p2p::P2pTransport::default()),
            events: ServiceEventSink::default(),
            clipboard: Arc::new(()),
            topics: Arc::new(interconnect_core::sdk::TopicRegistry::default()),
            socket_worker: Arc::new(|_| anyhow::bail!("no socket business handler registered")),
            dispatch: Arc::new(UnregisteredDispatch),
            client_channels: ClientChannelHandlers::default(),
            sessions: SessionHandle::default(),
            route_activities: RouteActivityRegistry::default(),
            route_orchestrator: Arc::new(|| Box::new(())),
            inline_business: InlineBusinessRegistry::default(),
            flush_peer: Arc::new(|_| {}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RouteProbe(Arc<Mutex<Vec<String>>>);

    impl super::super::client_handlers::ClientChannelHandler for RouteProbe {
        fn priority(&self) -> u8 { 1 }
        fn accepts(&self, _: &str, _: &[u8], _: bool) -> bool { false }
        fn run(&self, _: super::super::client_handlers::ClientChannel<'_>) {}
        fn route_opening(&self, service: &str, peers: &[String]) {
            if service == "fixture-service" { self.0.lock().unwrap().extend_from_slice(peers); }
        }
    }

    #[test]
    fn bindings_keep_independent_service_instances() {
        let first = Arc::new(Mutex::new(Vec::new()));
        let second = Arc::new(Mutex::new(Vec::new()));
        let mut a = SessionBindings::default();
        let mut b = SessionBindings::default();
        a.client_channels.register(RouteProbe(first.clone()));
        b.client_channels.register(RouteProbe(second.clone()));
        a.clone().client_channels.route_opening("fixture-service", &["fixture-a".into()]);
        b.client_channels.route_opening("fixture-service", &["fixture-b".into()]);
        assert_eq!(*first.lock().unwrap(), vec!["fixture-a"]);
        assert_eq!(*second.lock().unwrap(), vec!["fixture-b"]);
    }

    #[test]
    fn unregistered_business_ports_do_not_claim_capability_or_accept_mishare() {
        let bindings = SessionBindings::default();
        assert!(!bindings.dispatch.service_enabled("cast"));
        let mut activities = bindings.route_activities.create(bindings.sessions.clone());
        let peer = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
            Some("ABCDEF01"), "fixture-peer-certificate", None,
        ).unwrap();
        activities.attach(&peer);
        assert!(activities.due_channel_opens("fixture-local", std::time::Instant::now()).is_empty());
        assert!(!bindings.inline_business.contains("fixture.service"));
    }
}
