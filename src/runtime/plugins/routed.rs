//! 将插件发件箱按服务交给独立的身份路由。只有持有该服务的引擎可以创建新通道。

use super::BusinessOutbox;
use interconnect_core::sdk::{ChannelSender, EngineRoutes, InterconnectEngine, ServiceRegistry, ShortDeviceId};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct RoutedOutbox(Vec<(Arc<ServiceRegistry>, EngineRoutes)>);

impl RoutedOutbox {
    pub(super) fn add(&mut self, engine: Arc<InterconnectEngine>) {
        if let Some(routes) = engine.routing_handle() {
            self.0.push((engine.registry().clone(), routes));
        }
    }

    fn select(&self, service: &str) -> Option<&EngineRoutes> {
        self.0.iter().find(|(registry, _)| registry.is_enabled(service)).map(|(_, r)| r)
    }
}

impl BusinessOutbox for RoutedOutbox {
    fn is_active(&self) -> bool { self.0.iter().any(|(_, r)| r.is_active()) }

    fn active_peers(&self) -> Vec<ShortDeviceId> {
        self.0.iter().flat_map(|(_, r)| r.active_peers()).collect()
    }

    fn active_routes(&self) -> Vec<(String, String)> {
        self.0.iter().flat_map(|(_, r)| r.active_routes()).collect()
    }

    fn service_key(&self, service: &str) -> String {
        self.select(service).map(|r| r.service_key(service)).unwrap_or_default()
    }

    fn sender_for(&self, peer: &str, service: &str) -> Option<ChannelSender> {
        self.select(service)?.sender_for(peer, service)
    }

    fn send_or_open_channel(&self, peer: ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), Vec<u8>> {
        let Some(routes) = self.select(service) else { return Err(payload) };
        BusinessOutbox::send_or_open_channel(routes, peer, service, payload)
    }
}
