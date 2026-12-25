//! 类型 4 设备的 MiTrustService 兼容通道。
//!
//! 手机会在投屏前通过该服务查询远端设备状态。macOS 没有 Android MRM
//! 设备证明能力；若将查询或手机自身证明回环，手机远端 MRM 校验自身证书不匹配会立即销毁投屏会话。
//! 因此本通道仅受理已认证开通并安全消费入站查询，不返回伪造或回环证明。

use anyhow::Result;
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceRegistry, ServiceSpec,
    TrustPolicy,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// 官方手机使用的完整服务名。
pub(crate) const SERVICE: &str = "com.xiaomi.trustservice:mitrustservice";

struct TrustServiceChannel;

impl RpcChannelHandler for TrustServiceChannel {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let Some(value) = serde_json::from_slice::<Value>(payload).ok() else {
            tracing::debug!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "忽略无法解析的 MiTrustService 载荷"
            );
            return Ok(Vec::new());
        };
        let event_name = value.get("event_name").and_then(Value::as_u64);
        if event_name == Some(16) {
            tracing::info!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "MiTrustService 状态查询不返回伪造或回环证明"
            );
        } else {
            tracing::debug!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                event_name = ?event_name,
                "忽略 MiTrustService 入站事件"
            );
        }
        Ok(Vec::new())
    }

    fn on_close(&self, ctx: &ChannelContext, reason: interconnect_core::sdk::CloseReason) {
        tracing::debug!(
            peer = %ctx.peer.short_id,
            channel_id = ctx.channel_id,
            ?reason,
            "MiTrustService 兼容通道已关闭"
        );
    }
}

/// 登记类型 4 专用的状态查询线路。
pub(crate) fn register(registry: &ServiceRegistry) -> Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: SERVICE.into(),
            aliases: vec!["mitrustservice".into()],
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(TrustServiceChannel),
    )?;
    registry.set_wlan_profile(
        SERVICE,
        crate::services::auxiliary_wlan_profile(0x30, true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_official_service_and_authenticated_wlan_profile() {
        let registry = ServiceRegistry::default();
        register(&registry).unwrap();
        assert!(registry.contains(SERVICE));
        assert!(registry.contains("mitrustservice"));
        let profile = registry.wlan_profile(SERVICE).unwrap();
        assert_eq!(profile.default_wire_trust, 0x30);
        assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
        assert!(profile.compatible_socket_response);
        assert!(profile.allow_unwrapped_rpc);
        assert!(!profile.allow_p2p_upgrade);
        assert!(!profile.accept_p2p_upgrade_fallback);
    }

    #[test]
    fn status_query_and_attestation_response_return_empty_without_loopback() {
        use interconnect_core::sdk::{
            protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
            AuthenticatedTrust, ChannelDirection, MediumKind,
        };

        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        let route = routes.register(&peer.short_id.to_string(), SERVICE);
        let ctx = ChannelContext {
            peer,
            service_name: SERVICE.into(),
            channel_id: 16,
            medium: MediumKind::Wlan,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: route.sender(),
        };
        let channel = TrustServiceChannel;

        let query = serde_json::to_vec(&serde_json::json!({
            "event_name": 16,
            "challenge": "fixture-challenge",
        }))
        .unwrap();
        assert!(channel.on_message(&ctx, &query).unwrap().is_empty());

        let response = serde_json::to_vec(&serde_json::json!({
            "event_name": 17,
            "data": {
                "data": {
                    "unlock_l1": "locked",
                    "unlock_l2": "locked",
                    "root_l1": "unroot",
                    "selinux_l1": "Enforcing",
                    "fr_counter_l1": "0",
                    "challenge": "fixture-challenge",
                },
                "cert": { "hash": "fixture-hash", "cert_chain": "fixture-chain" },
            },
        }))
        .unwrap();
        assert!(channel.on_message(&ctx, &response).unwrap().is_empty());
    }
}
