//! Messenger 使用 SDK 通用 RPC 生命周期，不持有 Runtime 或原生传输资源。

use super::MessengerService;
use crate::services::InterconnectService;
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceRegistry,
    ServiceSpec, TrustPolicy,
};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const SERVICE_NAME: &str = "com.milink.service:miMessenger";

struct MessengerRpc(Arc<MessengerService>);

impl RpcChannelHandler for MessengerRpc {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        let peer = ctx.peer.short_id.to_string();
        if let Err(error) = self.0.handle_payload(&peer, payload) {
            tracing::debug!(%peer, %error, "Messenger payload rejected");
        }
        Ok(self.0.drain_outbound_for(&peer))
    }
}

pub(crate) fn register(registry: &ServiceRegistry, service: Arc<MessengerService>) -> anyhow::Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: SERVICE_NAME.into(),
            aliases: vec![service.service_name().into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(10 * 60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(MessengerRpc(service)),
    )?;
    registry.set_wlan_profile(
        SERVICE_NAME,
        crate::services::auxiliary_wlan_profile(0x10, true),
    )
}
