//! 小米入站服务的启动配置解析。
use std::sync::Arc;
use crate::continuity::sdk::{
    config::EngineConfig, host_adapter::HostAdapter, identity_provider::IdentityProvider,
};

#[derive(Clone)]
pub struct InboundServiceOptions {
    pub config: EngineConfig,
    pub host: Arc<dyn HostAdapter>,
    pub identity_provider: Arc<dyn IdentityProvider>,
    pub stop: crate::continuity::netbus::lifecycle::ServiceStopToken,
    pub(crate) bindings: crate::continuity::session::bindings::SessionBindings,
    pub(crate) commands: Arc<crate::continuity::session::service_events::XiaomiServiceCommandBus>,
    /// 与 `Runtime` 共享的 mDNS 发现实例；为 `None` 时由出站管理器自行创建。
    pub shared_discovery: Option<Arc<crate::continuity::discovery::mdns::ContinuityDiscovery>>,
}

impl std::fmt::Debug for InboundServiceOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboundServiceOptions")
            .field("config", &self.config)
            .field("has_shared_discovery", &self.shared_discovery.is_some())
            .finish()
    }
}

pub(super) fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}
