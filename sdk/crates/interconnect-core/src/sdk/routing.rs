//! 宿主可读取和发送的已认证路由视图，不暴露物理会话注册或认证注入能力。

use super::{
    ChannelSendError, ChannelSender, ServiceChannelKind, ServiceRegistry, StreamOpenHandle,
};
use crate::netbus::{
    peer::{PeerIdentity, ShortDeviceId},
    session_registry::SessionHandle,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct EngineRoutes {
    pub(super) sessions: SessionHandle,
    pub(super) registry: Arc<ServiceRegistry>,
}

impl EngineRoutes {
    pub fn is_active(&self) -> bool {
        self.sessions.is_active()
    }
    pub fn active_peers(&self) -> Vec<ShortDeviceId> {
        self.sessions.active_peers()
    }
    pub fn active_routes(&self) -> Vec<(String, String)> {
        self.sessions.routes.active()
    }
    pub fn resolve_peer(&self, id: &str) -> Option<PeerIdentity> {
        self.sessions.resolve_authenticated_peer(id)
    }
    pub fn service_key(&self, service: &str) -> String {
        self.sessions.service_key(service)
    }
    pub fn sender_for(&self, peer: &str, service: &str) -> Option<ChannelSender> {
        if self.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
            || !self.registry.is_enabled(service)
        {
            return None;
        }
        let peer = self.resolve_peer(peer)?;
        self.sessions
            .routes
            .sender_for(&peer.short_id.to_string(), service)
    }
    pub fn send_or_open_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
    ) -> Result<(), Vec<u8>> {
        if self.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
            || !self.registry.is_enabled(service)
        {
            return Err(payload);
        }
        self.sessions.send_or_open_channel(peer, service, payload)
    }
    pub fn broadcast_payload(
        &self,
        service: &str,
        payload: Vec<u8>,
    ) -> Result<usize, ChannelSendError> {
        if self.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
            || !self.registry.is_enabled(service)
        {
            return Err(ChannelSendError::Closed(payload));
        }
        self.sessions.routes.broadcast_payload(service, payload)
    }

    /// 开通新 RPC 通道，可选择不携带初始业务消息；不复用已有租约。
    pub fn open_rpc_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        initial_payload: Option<Vec<u8>>,
        wire_trust: Option<u32>,
    ) -> anyhow::Result<ChannelSender> {
        self.open_channel(
            peer,
            service,
            ServiceChannelKind::Rpc,
            initial_payload,
            wire_trust,
        )
    }

    /// 开通新加密流，并返回对应代次可取消的租约。
    pub fn open_stream_channel_with_trust(
        &self,
        peer: ShortDeviceId,
        service: &str,
        wire_trust: Option<u32>,
    ) -> anyhow::Result<StreamOpenHandle> {
        Ok(StreamOpenHandle(self.open_channel(
            peer,
            service,
            ServiceChannelKind::Stream,
            None,
            wire_trust,
        )?))
    }

    fn open_channel(
        &self,
        peer: ShortDeviceId,
        service: &str,
        kind: ServiceChannelKind,
        initial: Option<Vec<u8>>,
        wire_trust: Option<u32>,
    ) -> anyhow::Result<ChannelSender> {
        anyhow::ensure!(
            self.registry.is_enabled(service) && self.registry.channel_kind(service) == Some(kind),
            "服务未注册或已禁用"
        );
        let profile = self
            .registry
            .wlan_profile(service)
            .ok_or_else(|| anyhow::anyhow!("缺少 WLAN 线路配置"))?;
        let trust = profile.wire_trust(wire_trust)?;
        self.sessions
            .open_channel(peer, service, initial, Some(trust))
    }
}
