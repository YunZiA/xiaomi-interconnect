//! 远程文件控制 RPC 与数据通道工作线程，消费通道注册表交付的已认证连接。

use super::RemoteFileService;
use std::{sync::Arc, time::{Duration, Instant}};
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, RpcWorkerPoll,
    ServiceRegistry, ServiceSpec, TrustPolicy, WlanChannelProfile,
};

const ACTIVE_CHANNEL_LIFETIME: Duration = Duration::from_secs(600);

pub(super) fn wlan_profile() -> WlanChannelProfile {
    WlanChannelProfile {
        platform_type: 2,
        allowed_wire_trust_levels: vec![0x10, 0x28],
        compatible_socket_response: true,
        allow_unwrapped_rpc: true,
        ..Default::default()
    }
}

/// 原生控制通道的业务启动逻辑由单条 RPC worker 独占。
struct NativeRemoteFileControl(Arc<RemoteFileService>);

impl RpcChannelHandler for NativeRemoteFileControl {
    fn worker_poll(&self, ctx: &ChannelContext) -> Option<RpcWorkerPoll> {
        let service = self.0.clone();
        let peer = ctx.peer.short_id.to_string();
        service.register_peer(&peer, "", "");
        let mut started = None;
        let mut generate_db_sent = false;
        Some(Box::new(move || {
            let now = Instant::now();
            let Some(start) = started else {
                started = Some(now);
                return Ok(service.build_initial_control_rpcs());
            };
            if now.duration_since(start) >= ACTIVE_CHANNEL_LIFETIME {
                return Err(anyhow::anyhow!("远程文件控制通道达到运行时限"));
            }
            if !generate_db_sent && service.is_data_channel_ready(&peer)
            {
                generate_db_sent = true;
                return Ok(vec![service.build_generate_db_rpc()]);
            }
            Ok(Vec::new())
        }))
    }

    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        use crate::services::rpc_adapters::RpcPayload;
        let peer = ctx.peer.short_id.to_string();
        Ok(self.0.handle_rpc_payload(&peer, payload))
    }
}

pub(crate) fn register_native(registry: &ServiceRegistry, service: Arc<RemoteFileService>) -> anyhow::Result<()> {
    use crate::services::InterconnectService;
    let name = super::DISTRIBUTED_FILE_FULL_SERVICE_NAME;
    registry.register_rpc(
        ServiceSpec {
            canonical_name: name.into(),
            aliases: vec![super::DISTRIBUTED_FILE_SERVICE_NAME.into()],
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::WlanOnly,
                idle_timeout: ACTIVE_CHANNEL_LIFETIME,
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(NativeRemoteFileControl(service)),
    )?;
    registry.set_wlan_profile(name, wlan_profile())
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use interconnect_core::sdk::{
        AuthenticatedTrust, ChannelDirection, MediumKind, protocol::{
            peer::PeerIdentity, session_registry::PluginRoutes,
        },
    };

    #[test]
    fn native_control_sends_initial_rpcs_then_generate_db_after_data_ready() {
        let root = std::env::temp_dir().join(format!("remote-control-fixture-{}", uuid::Uuid::new_v4()));
        let remote = Arc::new(RemoteFileService::new("fixture-local", &root));
        let handler = NativeRemoteFileControl(remote.clone());
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-certificate", None).unwrap();
        let routes = PluginRoutes::default();
        let route = routes.register(&peer.short_id.to_string(), super::super::DISTRIBUTED_FILE_FULL_SERVICE_NAME);
        let context = ChannelContext {
            peer: peer.clone(), service_name: super::super::DISTRIBUTED_FILE_FULL_SERVICE_NAME.into(),
            channel_id: 1, direction: ChannelDirection::Outbound, medium: MediumKind::Wlan,
            trust: AuthenticatedTrust::SameAccount, sender: route.sender(),
        };
        let mut poll = handler.worker_poll(&context).unwrap();
        let methods = |packets: Vec<Vec<u8>>| -> Vec<String> {
            packets.into_iter().map(|packet| {
                let value: serde_json::Value = serde_json::from_slice(&packet).unwrap();
                value["method"].as_str().unwrap().to_owned()
            }).collect()
        };
        let initial = methods(poll().unwrap());
        assert_eq!(initial.len(), 2);
        assert!(initial[0].contains("getPathInfo"));
        assert!(initial[1].contains("init"));
        assert!(poll().unwrap().is_empty());
        remote.mark_data_channel_ready(&peer.short_id.to_string());
        let database = methods(poll().unwrap());
        assert_eq!(database.len(), 1);
        assert!(database[0].contains("generateDb"));
        assert!(poll().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}

