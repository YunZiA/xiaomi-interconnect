//! 普通近场 RPC 业务的应用适配。公共注册、认证门禁与通道生命周期由 SDK 管理。

use crate::services::{
    aiot_action::{AiActionRequest, AiotActionService},
    handoff::service::HandoffService,
    hotspot::HotspotService,
    kv_sync::KvSyncService,
    mirror::{protocol::MirrorCastChannelService, signaling::MiPlaySignalingService},
    remote_file::RemoteFileService,
    shared_channel::server::SharedChannelService,
    InterconnectService,
};
use interconnect_core::sdk::{
    ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceRegistry, ServiceSpec,
    TrustPolicy,
};
use std::{sync::Arc, time::Duration};

pub(crate) trait RpcPayload: InterconnectService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>>;
    fn handle_rpc_context(&self, ctx: &ChannelContext, payload: &[u8]) -> Vec<Vec<u8>> {
        self.handle_rpc_payload(&ctx.peer.short_id.to_string(), payload)
    }
}

struct RpcAdapter<T>(Arc<T>);

impl<T: RpcPayload + 'static> RpcChannelHandler for RpcAdapter<T> {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
        Ok(self
            .0
            .handle_rpc_context(ctx, payload))
    }
}

pub(crate) fn register<T: RpcPayload + 'static>(
    registry: &ServiceRegistry,
    canonical_name: &str,
    service: Arc<T>,
) -> anyhow::Result<()> {
    let aliases = vec![service.service_name().into()];
    register_with_aliases(registry, canonical_name, aliases, service)
}

pub(crate) fn register_with_aliases<T: RpcPayload + 'static>(
    registry: &ServiceRegistry,
    canonical_name: &str,
    aliases: Vec<String>,
    service: Arc<T>,
) -> anyhow::Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: canonical_name.into(),
            aliases,
            capability_mask: service.service_mask(),
            profile: ChannelProfile {
                trust_policy: TrustPolicy::Authenticated,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(10 * 60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(RpcAdapter(service)),
    )
}

impl RpcPayload for KvSyncService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if let Err(error) = self.handle_payload(peer, payload) {
            tracing::debug!(%peer, %error, "KV sync payload rejected");
        }
        self.drain_outbound_for(peer)
    }
}

impl RpcPayload for HandoffService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if let Err(error) = self.handle_payload(peer, payload) {
            tracing::debug!(%peer, %error, "Handoff payload rejected");
        }
        self.drain_outbound_for(peer)
            .into_iter()
            .map(|packet| prost::Message::encode_to_vec(&packet))
            .collect()
    }
}

impl RpcPayload for HotspotService {
    fn handle_rpc_context(&self, ctx: &ChannelContext, payload: &[u8]) -> Vec<Vec<u8>> {
        let peer = ctx.peer.short_id.to_string();
        if let Err(error) = self.handle_payload_leased(&peer, Some(&ctx.sender.lease_id()), payload) {
            tracing::warn!(
                %peer,
                %error,
                summary = %crate::services::hotspot::format_payload_header_summary(payload),
                "LyraAccountApService payload rejected"
            );
        }
        self.drain_outbound_for(&peer)
    }
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if let Err(error) = self.handle_payload(peer, payload) {
            tracing::warn!(
                %peer,
                %error,
                summary = %crate::services::hotspot::format_payload_header_summary(payload),
                "LyraAccountApService payload rejected"
            );
        }
        self.drain_outbound_for(peer)
    }
}

impl RpcPayload for SharedChannelService {
    fn handle_rpc_context(&self, ctx: &ChannelContext, payload: &[u8]) -> Vec<Vec<u8>> {
        self.handle_channel_data_leased(&ctx.peer.short_id.to_string(), ctx.channel_id as i32, Some(&ctx.sender.lease_id()), payload)
            .into_iter().collect()
    }
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        // 现有 shared_channel 业务按设备 ID 区分子路由，历史线路不带 Android 的额外 channel id。
        self.handle_channel_data(peer, 0, payload)
            .into_iter()
            .collect()
    }
}

impl RpcPayload for AiotActionService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if let Ok(request) = serde_json::from_slice::<AiActionRequest>(payload) {
            if let Err(error) = self.dispatch(&request) {
                tracing::debug!(%peer, %error, "aiAction dispatch failed");
            }
        } else {
            tracing::debug!(%peer, "aiAction payload is not valid AiActionRequest JSON");
        }
        self.drain_results()
            .into_iter()
            .filter_map(|result| serde_json::to_vec(&result).ok())
            .collect()
    }
}

impl RpcPayload for MiPlaySignalingService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        match self.handle_channel_payload(peer, payload) {
            Ok(replies) => replies,
            Err(error) => {
                tracing::debug!(%peer, %error, "miplayService payload rejected");
                Vec::new()
            }
        }
    }
}

impl RpcPayload for MirrorCastChannelService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut replies = match self.handle_channel_payload(peer, payload) {
            Ok(replies) => replies,
            Err(error) => {
                tracing::debug!(%peer, %error, "cast payload rejected");
                Vec::new()
            }
        };
        replies.extend(self.drain_outbound_for(peer));
        replies
    }
}

impl RpcPayload for RemoteFileService {
    fn handle_rpc_payload(&self, peer: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut replies: Vec<_> = self.handle_rpc_packet(peer, payload).into_iter().collect();
        replies.extend(self.drain_outbound_rpc(peer));
        replies
    }
}

