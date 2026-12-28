//! 通知流转数据通道的 JSON-RPC 控制面。握手、密钥回调和订阅仍使用既有业务线路。

use super::NotifyTransService;
use crate::host::lock_policy::CriticalMutex;
use interconnect_core::sdk::{
    ChannelContext, ChannelDirection, ChannelProfile, ChannelSender, CloseReason, MediumPolicy,
    DeliveryReceipt, DeliveryState, RpcChannelHandler, RpcWorkerPoll, ServiceRegistry, ServiceSpec, TrustPolicy,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::Duration,
};

pub(crate) const SERVICE: &str = "com.milink.service:NotificationTrans";

type RouteKey = (String, u32, bool);

struct RouteState {
    sender: ChannelSender,
    _route: super::ClientRouteGuard,
    subscription: Arc<CriticalMutex<Option<DeliveryReceipt>>>,
}

struct NotificationRpcHandler {
    service: Arc<NotifyTransService>,
    local_device_id: Arc<dyn Fn() -> String + Send + Sync>,
    routes: CriticalMutex<HashMap<RouteKey, RouteState>>,
}

fn route_key(ctx: &ChannelContext) -> RouteKey {
    (
        ctx.peer.cert_did.clone(),
        ctx.channel_id,
        ctx.direction == ChannelDirection::Outbound,
    )
}

impl RpcChannelHandler for NotificationRpcHandler {
    fn on_open(&self, ctx: &ChannelContext) {
        let Ok(mut routes) = self.routes.lock() else {
            return;
        };
        routes.retain(|_, state| state.sender.is_open());
        routes.insert(
            route_key(ctx),
            RouteState {
                sender: ctx.sender.clone(),
                _route: self.service.attach_client_route(&ctx.peer.short_id.to_string()),
                subscription: Arc::new(CriticalMutex::new(None, "通知 RPC 订阅凭据")),
            },
        );
    }

    fn on_close(&self, ctx: &ChannelContext, _: CloseReason) {
        let Ok(mut routes) = self.routes.lock() else {
            return;
        };
        let key = route_key(ctx);
        // 替换通道可能恰好复用线路标识，旧关闭回调不得删除仍有效的新租约。
        if routes
            .get(&key)
            .is_some_and(|state| state.sender.lease_id() == ctx.sender.lease_id())
        {
            routes.remove(&key);
        }
        let ready = routes.iter().any(|(key, state)| key.0 == ctx.peer.cert_did
            && state.sender.snapshot().state == interconnect_core::sdk::ChannelState::Open);
        drop(routes);
        if !ready { self.service.set_channel_ready(&ctx.peer.short_id.to_string(), false); }
    }

    fn worker_poll(&self, ctx: &ChannelContext) -> Option<RpcWorkerPoll> {
        self.routes.lock().ok()?.get(&route_key(ctx))?;
        let service = self.service.clone();
        let sender = ctx.sender.clone();
        let peer = ctx.peer.short_id.to_string();
        Some(Box::new(move || {
            if sender.snapshot().state == interconnect_core::sdk::ChannelState::Open {
                service.set_channel_ready(&peer, true);
            }
            Ok(Vec::new())
        }))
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
                    let subscription = {
                        let mut routes = self.routes.lock()?;
                        let Some(state) = routes
                            .get_mut(&route_key(ctx))
                            .filter(|state| state.sender.lease_id() == ctx.sender.lease_id() && ctx.sender.is_open())
                        else {
                            return Ok(Vec::new());
                        };
                        state.subscription.clone()
                    };
                    self.service.install_peer_encryption_key(&peer, key, number);
                    self.service.mark_peer_subscribing(&peer);
                    let mut pending = subscription.lock()?;
                    if pending.as_ref().is_none_or(|receipt| receipt.snapshot().state == DeliveryState::NotSent) {
                        let id = (self.local_device_id)();
                        let id = if id.is_empty() {
                            peer.as_str()
                        } else {
                            id.as_str()
                        };
                        ctx.sender.send_tracked(NotifyTransService::build_jsonrpc_ack_key(id, number))?;
                        let receipt = ctx.sender.send_tracked(NotifyTransService::build_jsonrpc_subscribe(id))?;
                        *pending = Some(receipt.clone());
                        self.service.track_subscription(&peer, receipt);
                    }
                }
            }
        } else if let Some(entity) = subscription_callback(method, value.get("params")) {
            // JSON-RPC 回调与 Topic 回调使用同一逐应用确认规则，不能把任意 onResult 当成订阅成功。
            if ctx.sender.is_open() {
                let _ = self.service.client_callback(&peer, &entity);
            }
        }
        Ok(replies)
    }
}

fn subscription_callback(method: &str, params: Option<&serde_json::Value>) -> Option<super::MessageEntity> {
    let name = method.to_ascii_lowercase();
    if !name.contains("subscribecallback") || !name.ends_with(".onresult") { return None; }
    let params = params?;
    let value = params.as_array().and_then(|values| values.first()).unwrap_or(params);
    let (code, result) = if let Some(values) = params.as_array().filter(|values| values.len() >= 2 && values[0].is_i64()) {
        (values[0].as_i64()?, values[1].clone())
    } else {
        (value.get("code")?.as_i64()?, value.get("result")?.clone())
    };
    let mut entity = super::MessageEntity::new(super::constants::CLASS_SUB_CALLBACK, super::constants::METHOD_RESULT);
    entity.put(super::constants::PARAM_CODE, serde_json::json!(code));
    entity.put(super::constants::PARAM_RESULT, result);
    Some(entity)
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
            routes: CriticalMutex::new(HashMap::new(), "通知 RPC 路由表"),
        }),
    )?;
    registry.set_wlan_profile(
        SERVICE,
        crate::services::auxiliary_wlan_profile(0x10, true),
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
    fn channel_open_key_and_submission_do_not_confirm_subscription() {
        use super::super::{ClientPhase, client::SubscriptionDelivery};
        let service = Arc::new(NotifyTransService::new());
        let peer = "ABCDEF01";
        let _route = service.attach_client_route(peer);
        service.set_channel_ready(peer, true);
        service.install_peer_encryption_key(peer, [7; 32], 1);
        service.mark_peer_subscribing(peer);
        service.update_subscription_delivery(peer, DeliveryState::Submitted);
        let status = service.client_statuses().pop().unwrap();
        assert!(status.channel_ready);
        assert_eq!(status.phase, ClientPhase::Subscribing);
        assert_eq!(status.subscription_delivery, Some(SubscriptionDelivery::Submitted));
        let success = super::super::RESULT_SUCCESS;
        let params = serde_json::json!({"code":success,"result":[{"appInfo":{"packageName":"com.android.mms"},"resultCode":success}]});
        assert!(subscription_callback("fixture.onResult", Some(&params)).is_none());
        let entity = subscription_callback("subscribeCallback.onResult", Some(&params)).unwrap();
        service.client_callback(peer, &entity);
        assert_eq!(service.client_statuses()[0].phase, ClientPhase::Ready);
        service.update_subscription_delivery(peer, DeliveryState::NotSent);
        assert_eq!(service.client_statuses()[0].subscription_delivery, Some(SubscriptionDelivery::Confirmed));
    }

    #[test]
    fn notification_control_rpc_is_registered_and_revoked_on_disable() {
        let service = Arc::new(NotifyTransService::new());
        let registry = ServiceRegistry::default();
        register(&registry, service, Arc::new(|| "fixture-local".into())).unwrap();
        let profile = registry.wlan_profile(SERVICE).unwrap();
        assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
        assert_eq!(profile.default_wire_trust, 0x10);
        assert!(profile.compatible_socket_response);
        assert!(profile.allow_unwrapped_rpc);
        assert!(!profile.allow_p2p_upgrade);
        assert!(!profile.accept_p2p_upgrade_fallback);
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
