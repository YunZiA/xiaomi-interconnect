//! 宿主可读取和发送的已认证路由视图，不暴露物理会话注册或认证注入能力。

use super::{
    ChannelLeaseId, ChannelSendError, ChannelSender, DeliveryReceipt, ServiceChannelKind, ServiceRegistry, StreamOpenHandle,
    SdkError, SdkErrorCode, SdkResult, error::sdk_require,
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
        self.send_or_open(peer, service, payload).map_err(ChannelSendError::into_payload)
    }

    /// 类型化的发送入口；兼容入口 `send_or_open_channel` 仅返回未投递载荷。
    pub fn send_or_open(&self, peer: ShortDeviceId, service: &str, payload: Vec<u8>) -> Result<(), ChannelSendError> {
        if self.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
            || !self.registry.is_enabled(service)
        {
            return Err(ChannelSendError::Closed(payload));
        }
        self.sessions.send_or_open(peer, service, payload)
    }

    /// 复用已有 RPC 通道发送载荷，或按显式线路信任值排队开通新 RPC 通道。
    pub fn send_or_open_with_trust(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<(), ChannelSendError> {
        self.send_or_open_with_trust_tracked(peer, service, payload, wire_trust).map(|_| ())
    }

    /// 在同一次邮箱入队操作中返回实际租约标识，供宿主关联开通结果；不额外授予发送或关闭能力。
    pub fn send_or_open_with_trust_tracked(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<ChannelLeaseId, ChannelSendError> {
        self.send_or_open_with_trust_handle(peer, service, payload, wire_trust).map(|sender| sender.lease_id())
    }

    /// 同次入队返回实际当前租约；调用方可持续查询数据工作者是否曾建立，避免依赖有界事件队列。
    pub fn send_or_open_with_trust_handle(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<ChannelSender, ChannelSendError> {
        self.send_or_open_with_receipt(peer, service, payload, wire_trust).map(|(sender, _)| sender)
    }

    /// 同次入队返回通道与单条请求的交付凭据。通道替换不改变请求身份。
    pub fn send_or_open_with_receipt(
        &self,
        peer: ShortDeviceId,
        service: &str,
        payload: Vec<u8>,
        wire_trust: Option<u32>,
    ) -> Result<(ChannelSender, DeliveryReceipt), ChannelSendError> {
        if self.registry.channel_kind(service) != Some(ServiceChannelKind::Rpc)
            || !self.registry.is_enabled(service)
        {
            return Err(ChannelSendError::Closed(payload));
        }
        let Some(profile) = self.registry.wlan_wire_profile(service) else {
            return Err(ChannelSendError::Closed(payload));
        };
        let Ok(trust) = profile.wire_trust(wire_trust) else {
            return Err(ChannelSendError::Closed(payload));
        };
        self.sessions.send_or_open_with_receipt(peer, service, payload, Some(trust))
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
    ) -> SdkResult<ChannelSender> {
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
    ) -> SdkResult<StreamOpenHandle> {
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
    ) -> SdkResult<ChannelSender> {
        sdk_require!(
            self.registry.is_enabled(service) && self.registry.channel_kind(service) == Some(kind),
            ServiceUnavailable,
            "服务未注册或已禁用"
        );
        let profile = self
            .registry
            .wlan_wire_profile(service)
            .ok_or_else(|| SdkError::new(SdkErrorCode::ServiceUnavailable, "缺少 WLAN 线路配置"))?;
        let trust = profile.wire_trust(wire_trust).map_err(|e| SdkError::at(SdkErrorCode::InvalidArgument, e))?;
        self.sessions
            .open_channel(peer, service, initial, Some(trust))
            .map_err(SdkError::from)
    }
}
