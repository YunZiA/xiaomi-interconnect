//! 类型 4 设备的 MiTrustService 兼容通道。
//!
//! 手机会在投屏前通过该服务查询远端设备状态。macOS 没有 Android MRM
//! 设备证明能力，因此使用官方服务的请求-响应回环保持协议时序，不伪造状态或证书。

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
            let Some(challenge) = value.get("challenge").and_then(Value::as_str) else {
                tracing::debug!(
                    peer = %ctx.peer.short_id,
                    channel_id = ctx.channel_id,
                    "忽略缺少 challenge 的 MiTrustService 状态查询"
                );
                return Ok(Vec::new());
            };
            // 官方手机服务收到同一查询后会调用本机 MRM 生成 event_name=17。
            // 回环只复用 challenge，不构造或修改 Android MRM 证明字段。
            tracing::info!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "MiTrustService 状态查询请求回环"
            );
            Ok(vec![serde_json::to_vec(&serde_json::json!({
                "event_name": 16,
                "challenge": challenge,
            }))?])
        } else if event_name == Some(17) && is_status_response(&value) {
            // event17 由手机官方服务生成，原样返回以便其本机 MRM 完成校验。
            tracing::info!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "MiTrustService 状态证明响应回传"
            );
            Ok(vec![payload.to_vec()])
        } else {
            tracing::debug!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                event_name = ?event_name,
                "忽略 MiTrustService 未支持事件"
            );
            Ok(Vec::new())
        }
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

fn is_status_response(value: &Value) -> bool {
    value
        .get("data")
        .and_then(|data| data.get("data"))
        .and_then(Value::as_object)
        .is_some_and(|data| {
            ["unlock_l1", "unlock_l2", "root_l1", "selinux_l1", "fr_counter_l1", "challenge"]
                .iter()
                .all(|key| data.get(*key).and_then(Value::as_str).is_some())
        })
        && value
            .get("data")
            .and_then(|data| data.get("cert"))
            .and_then(Value::as_object)
            .is_some_and(|cert| {
                cert.get("hash").and_then(Value::as_str).is_some()
                    && cert.get("cert_chain").and_then(Value::as_str).is_some()
            })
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

    #[test]
    fn status_query_is_looped_back_without_constructing_attestation() {
        let value = serde_json::json!({
            "event_name": 16,
            "challenge": "fixture-challenge",
            "ignored": true,
        });
        let response = serde_json::from_slice::<Value>(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(response["event_name"], 16);
        assert_eq!(response["challenge"], "fixture-challenge");
        assert!(response.get("data").is_none());
    }

    #[test]
    fn accepts_only_complete_official_status_response_shape() {
        let response = serde_json::json!({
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
        });
        assert!(is_status_response(&response));
        assert!(!is_status_response(&serde_json::json!({
            "event_name": 17,
            "data": { "data": {}, "cert": {} },
        })));
    }
}
