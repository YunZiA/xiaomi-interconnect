//! 类型 4 设备的 MiTrustService 兼容通道。
//!
//! 手机会在投屏前通过该服务查询远端设备状态。macOS 没有 Android MRM
//! 设备证明能力，因此只登记已认证线路并保持查询通道可用，不伪造状态或证书。

use anyhow::Result;
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceRegistry, ServiceSpec,
    TrustPolicy, WlanChannelProfile,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// 官方手机使用的完整服务名。
pub(crate) const SERVICE: &str = "com.xiaomi.trustservice:mitrustservice";

struct TrustServiceChannel;

impl RpcChannelHandler for TrustServiceChannel {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let event_name = serde_json::from_slice::<Value>(payload)
            .ok()
            .and_then(|value| value.get("event_name").and_then(Value::as_u64));
        if event_name == Some(16) {
            // 手机在超时后会将无法验证的远端设备标记为安全等级 4。桌面端不能
            // 伪造 Android MRM 签名，继续等待比返回空证书更安全。
            tracing::info!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "MiTrustService 状态查询不返回伪造证明"
            );
        } else {
            tracing::debug!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                event_name = ?event_name,
                "忽略 MiTrustService 未支持事件"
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
        WlanChannelProfile {
            allowed_wire_trust_levels: vec![0x10, 0x30],
            default_wire_trust: 0x30,
            compatible_socket_response: true,
            allow_unwrapped_rpc: true,
            ..Default::default()
        },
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
        assert!(profile.allowed_wire_trust_levels.contains(&0x10));
        assert!(profile.allow_unwrapped_rpc);
    }
}
