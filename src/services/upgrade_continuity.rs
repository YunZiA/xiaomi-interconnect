//! `com.milink.service:UpgradeContinuityService` 官方辅助线路兼容处理器。
//!
//! 手机在投屏及互联初始化阶段会探测并开通 `UpgradeContinuityService`。本模块提供
//! 已认证的只读兼容通道：按官方 WLAN 线路信任等级集合（`0x10`/`0x28`/`0x30`）受理
//! 开通、安全消费入站帧并正常清理生命周期，不伪造系统升级状态，且严格不触发 P2P 入组。

use anyhow::Result;
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, CloseReason, MediumPolicy, RpcChannelHandler, ServiceRegistry,
    ServiceSpec, TrustPolicy,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// 官方手机使用的完整服务名。
pub(crate) const SERVICE: &str = "com.milink.service:UpgradeContinuityService";

struct UpgradeContinuityChannel;

impl RpcChannelHandler for UpgradeContinuityChannel {
    fn on_open(&self, ctx: &ChannelContext) {
        tracing::debug!(
            peer = %ctx.peer.short_id,
            channel_id = ctx.channel_id,
            "UpgradeContinuityService 兼容通道已建立"
        );
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        // 安全消费入站帧；仅对显式 JSON-RPC 2.0 请求返回空结果应答，不伪造任何升级状态。
        if let Ok(value) = serde_json::from_slice::<Value>(payload) {
            let is_jsonrpc_request = value.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && value.get("method").and_then(Value::as_str).is_some();
            if is_jsonrpc_request {
                if let Some(id) = value.get("id").filter(|id| !id.is_null()) {
                    tracing::debug!(
                        peer = %ctx.peer.short_id,
                        channel_id = ctx.channel_id,
                        "UpgradeContinuityService 收到 JSON-RPC 请求并返回空结果"
                    );
                    return Ok(vec![serde_json::to_vec(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": Value::Null,
                    }))?]);
                }
            }
        }
        tracing::debug!(
            peer = %ctx.peer.short_id,
            channel_id = ctx.channel_id,
            payload_len = payload.len(),
            "UpgradeContinuityService 安全忽略非 JSON-RPC 入站帧"
        );
        Ok(Vec::new())
    }

    fn on_close(&self, ctx: &ChannelContext, reason: CloseReason) {
        tracing::debug!(
            peer = %ctx.peer.short_id,
            channel_id = ctx.channel_id,
            ?reason,
            "UpgradeContinuityService 兼容通道已关闭"
        );
    }
}

/// 注册 `UpgradeContinuityService` 兼容 RPC 线路及严格不入组的 WLAN 配置。
pub(crate) fn register(registry: &ServiceRegistry) -> Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: SERVICE.into(),
            aliases: vec!["UpgradeContinuityService".into()],
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(UpgradeContinuityChannel),
    )?;
    registry.set_wlan_profile(SERVICE, crate::services::auxiliary_wlan_profile(0x30, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::{
        protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
        AuthenticatedTrust, ChannelDirection, MediumKind,
    };

    #[test]
    fn registers_official_service_with_strict_no_p2p_wlan_profile() {
        let registry = ServiceRegistry::default();
        register(&registry).unwrap();
        assert!(registry.contains(SERVICE));
        assert!(registry.contains("UpgradeContinuityService"));
        let profile = registry.wlan_profile(SERVICE).unwrap();
        assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
        assert_eq!(profile.default_wire_trust, 0x30);
        assert!(profile.compatible_socket_response);
        assert!(profile.allow_unwrapped_rpc);
        assert!(!profile.allow_p2p_upgrade);
        assert!(!profile.accept_p2p_upgrade_fallback);
        assert!(profile.lan_fallback_wire_service.is_none());
    }

    #[test]
    fn consumes_inbound_frames_without_faking_upgrade_state_and_closes_cleanly() {
        let registry = ServiceRegistry::default();
        register(&registry).unwrap();
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("01020304"), "fixture-cert", None).unwrap();
        let route = routes.register(&peer.short_id.to_string(), SERVICE);
        let mut rpc = registry
            .attach_authenticated_rpc(ChannelContext {
                peer,
                service_name: SERVICE.into(),
                channel_id: 11,
                medium: MediumKind::Wlan,
                direction: ChannelDirection::Inbound,
                trust: AuthenticatedTrust::SameAccount,
                sender: route.sender(),
            })
            .unwrap();

        let jsonrpc_req = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "upgrade.query",
            "params": {}
        }))
        .unwrap();
        let replies = rpc.on_message(&jsonrpc_req).unwrap();
        assert_eq!(replies.len(), 1);
        let ack: Value = serde_json::from_slice(&replies[0]).unwrap();
        assert_eq!(ack["jsonrpc"], "2.0");
        assert_eq!(ack["id"], 9);
        assert!(ack["result"].is_null());

        // 非 JSON-RPC 载荷与二进制帧均应被安全消费，不报错也不伪造响应。
        assert!(rpc.on_message(b"\x08\x01\x12\x04test").unwrap().is_empty());
        assert!(rpc
            .on_message(br#"{"status":"probe","id":1}"#)
            .unwrap()
            .is_empty());

        rpc.close(CloseReason::PeerClosed);
        assert!(!rpc.is_open());
    }
}
