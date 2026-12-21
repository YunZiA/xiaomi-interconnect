//! 通知流转数据通道的 JSON-RPC 控制面。握手、密钥回调和订阅仍使用既有业务线路。

use super::NotifyTransService;
use interconnect_core::sdk::{
    ChannelContext, ChannelDirection, ChannelProfile, ChannelSender, CloseReason, MediumPolicy,
    RpcChannelHandler, ServiceRegistry, ServiceSpec, TrustPolicy,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) const SERVICE: &str = "com.milink.service:NotificationTrans";

type RouteKey = (String, u32, bool);

struct RouteState {
    sender: ChannelSender,
    sent_subscription: bool,
}

struct NotificationRpcHandler {
    service: Arc<NotifyTransService>,
    local_device_id: Arc<dyn Fn() -> String + Send + Sync>,
    routes: Mutex<HashMap<RouteKey, RouteState>>,
}

fn route_key(ctx: &ChannelContext) -> RouteKey {
    (
        ctx.peer.cert_did.clone(),
        ctx.channel_id,
        ctx.direction == ChannelDirection::Outbound,
    )
}

pub(super) fn is_result(payload: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(|method| method.as_str())
                .map(|method| method.ends_with(".onResult"))
        })
        .unwrap_or(false)
}

impl RpcChannelHandler for NotificationRpcHandler {
    fn on_open(&self, ctx: &ChannelContext) {
        let mut routes = self.routes.lock().unwrap();
        routes.retain(|_, state| state.sender.is_open());
        routes.insert(
            route_key(ctx),
            RouteState {
                sender: ctx.sender.clone(),
                sent_subscription: false,
            },
        );
    }

    fn on_close(&self, ctx: &ChannelContext, _: CloseReason) {
        let mut routes = self.routes.lock().unwrap();
        let key = route_key(ctx);
        // 替换通道可能恰好复用线路标识，旧关闭回调不得删除仍有效的新租约。
        if routes
            .get(&key)
            .is_some_and(|state| !state.sender.is_open())
        {
            routes.remove(&key);
        }
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        if !self.service.is_relay_enabled() {
            return Ok(Vec::new());
        }
        let peer = ctx.peer.short_id.to_string();
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return Ok(self.service.handle_named_topic_packets(&peer, payload));
        };
        let Some(method) = value.get("method").and_then(|v| v.as_str()) else {
            return Ok(Vec::new());
        };
        let mut replies = Vec::new();
        if let Some(id) = value.get("id").and_then(|v| v.as_i64()) {
            replies.push(serde_json::to_vec(&serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": serde_json::Value::Null }))?);
        }
        if method.ends_with(".onSuccess") {
            let param = value.get("params").and_then(|p| {
                if p.is_array() {
                    p.as_array().and_then(|a| a.first())
                } else {
                    Some(p)
                }
            });
            if let Some(param) = param {
                let encoded = param
                    .get("encryptionKey")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let number = param
                    .get("encryptionNumber")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                if let Ok(key) = super::decode_encryption_key(encoded) {
                    let subscribe = {
                        let mut routes = self.routes.lock().unwrap();
                        let Some(state) = routes
                            .get_mut(&route_key(ctx))
                            .filter(|state| state.sender.is_open() && ctx.sender.is_open())
                        else {
                            return Ok(Vec::new());
                        };
                        let first = !state.sent_subscription;
                        state.sent_subscription = true;
                        first
                    };
                    self.service.install_peer_encryption_key(&peer, key, number);
                    self.service.mark_peer_ready(&peer);
                    if subscribe {
                        let id = (self.local_device_id)();
                        let id = if id.is_empty() {
                            peer.as_str()
                        } else {
                            id.as_str()
                        };
                        replies.push(NotifyTransService::build_jsonrpc_ack_key(id, number));
                        replies.push(NotifyTransService::build_jsonrpc_subscribe(id));
                    }
                }
            }
        } else if method.ends_with(".onResult") {
            self.service.mark_peer_ready(&peer);
        }
        Ok(replies)
    }
}

pub(crate) fn register(
    registry: &ServiceRegistry,
    service: Arc<NotifyTransService>,
    local_device_id: Arc<dyn Fn() -> String + Send + Sync>,
) -> anyhow::Result<()> {
    use crate::services::InterconnectService;
    let enabled = service.is_relay_enabled();
    registry.register_rpc(
        ServiceSpec {
            canonical_name: SERVICE.into(),
            aliases: vec!["NotificationTrans".into(), "notifi_trans".into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(10 * 60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(NotificationRpcHandler {
            service,
            local_device_id,
            routes: Mutex::new(HashMap::new()),
        }),
    )?;
    registry.set_enabled(SERVICE, enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::{
        protocol::{peer::PeerIdentity, session_registry::PluginRoutes},
        AuthenticatedTrust, MediumKind,
    };

    #[test]
    fn notification_control_rpc_is_registered_and_revoked_on_disable() {
        let service = Arc::new(NotifyTransService::new());
        let registry = ServiceRegistry::default();
        register(&registry, service, Arc::new(|| "fixture-local".into())).unwrap();
        let routes = PluginRoutes::default();
        let peer =
            PeerIdentity::from_authenticated(Some("01020304"), "fixture-cert", None).unwrap();
        let route = routes.register(&peer.short_id.to_string(), SERVICE);
        let mut rpc = registry
            .attach_authenticated_rpc(ChannelContext {
                peer,
                service_name: SERVICE.into(),
                channel_id: 1,
                medium: MediumKind::Wlan,
                direction: ChannelDirection::Outbound,
                trust: AuthenticatedTrust::SameAccount,
                sender: route.sender(),
            })
            .unwrap();
        let payload = serde_json::to_vec(
            &serde_json::json!({"jsonrpc":"2.0","id":7,"method":"fixture.onResult"}),
        )
        .unwrap();
        let replies = rpc.on_message(&payload).unwrap();
        assert_eq!(replies.len(), 1);
        let ack: serde_json::Value = serde_json::from_slice(&replies[0]).unwrap();
        assert_eq!(ack["id"], 7);
        assert!(ack["result"].is_null());
        registry.set_enabled("notifi_trans", false).unwrap();
        assert!(!rpc.is_open());
        assert!(rpc.on_message(&payload).is_err());
        rpc.close(CloseReason::ServiceDisabled);
    }
}
