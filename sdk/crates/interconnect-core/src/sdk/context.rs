//! 已认证业务通道的上下文与运行期间的状态。

use crate::netbus::peer::PeerIdentity;
pub use crate::netbus::session_registry::{ChannelLeaseId, ChannelSendError, ChannelSender, QueueLimits};

/// 流协商及数据通道的取消句柄。实际加密 I/O 由已注册的流处理器独占，不能经 RPC 邮箱发送。
#[derive(Clone)]
pub struct StreamOpenHandle(pub(crate) ChannelSender);

impl StreamOpenHandle {
    pub fn lease_id(&self) -> ChannelLeaseId { self.0.lease_id() }

    /// 返回关联的数据通道或待协商租约是否仍处于开启状态。
    pub fn is_open(&self) -> bool {
        self.0.is_open()
    }

    /// 主动关闭通道租约或取消尚未完成的流协商。
    pub fn close(&self) {
        self.0.close();
    }

    /// 确认收到的流属于本次主动开通请求。相同对端、服务或新旧代次不能替代真实租约匹配。
    pub fn matches_context(&self, context: &StreamContext) -> bool {
        self.0.same_lease(&context.lease) && self.is_open()
    }
}

/// 已建立逻辑通道所承载的物理传输介质类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediumKind {
    Wlan,
    Ble,
    WifiP2p,
}

/// 逻辑通道的建立方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelDirection {
    /// 对端发起并接入本机的通道。
    Inbound,
    /// 本机主动发起协商的通道。
    Outbound,
}

/// 由已经完成认证的协议会话提供，不从发现广播或网络端点推断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthenticatedTrust {
    /// 已通过 D2D 会话密钥认证（不要求同账号）。
    D2d,
    /// 已通过同账号设备证书与密钥认证。
    SameAccount,
}

/// 已认证 RPC 逻辑通道传递给业务处理器的上下文。
#[derive(Clone)]
pub struct ChannelContext {
    pub peer: PeerIdentity,
    /// 归一化后的服务规范名称（`ServiceSpec::canonical_name`）。
    pub service_name: String,
    /// 协议协商分配的非零逻辑通道标识。
    pub channel_id: u32,
    pub medium: MediumKind,
    pub direction: ChannelDirection,
    pub trust: AuthenticatedTrust,
    /// 向该通道关联的出站队列投递响应或消息的句柄。
    pub sender: ChannelSender,
}

/// 已认证数据流的上下文。流的发送与读取只能通过 `EncryptedChannelStream` 完成。
#[derive(Clone)]
pub struct StreamContext {
    pub peer: PeerIdentity,
    /// 归一化后的服务规范名称。
    pub service_name: String,
    /// 协议协商分配的非零逻辑通道标识。
    pub channel_id: u32,
    pub medium: MediumKind,
    pub direction: ChannelDirection,
    pub trust: AuthenticatedTrust,
    /// 已验证的同账号证明；不能从发现信息、当地账号状态或端点推断。旧接入若无该证明则为 `None`。
    pub authenticated_account: Option<String>,
    lease: ChannelSender,
}

impl From<&ChannelContext> for StreamContext {
    fn from(ctx: &ChannelContext) -> Self {
        Self {
            peer: ctx.peer.clone(),
            service_name: ctx.service_name.clone(),
            channel_id: ctx.channel_id,
            medium: ctx.medium,
            direction: ctx.direction,
            trust: ctx.trust,
            authenticated_account: None,
            lease: ctx.sender.clone(),
        }
    }
}

/// 逻辑通道或数据流的关闭原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// 对端主动关闭或物理连接断开。
    PeerClosed,
    /// 本地服务被禁用（`set_service_enabled(..., false)`）。
    ServiceDisabled,
    /// 底层传输或加解密发生错误。
    TransportError,
    /// 所属引擎运行代次停止。
    GenerationStopped,
    /// 同一服务路由被新建立的通道替换。
    Replaced,
    /// 本地处理器或调用方主动关闭。
    LocalClosed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netbus::session_registry::PluginRoutes;

    #[test]
    fn replacement_stream_lease_cannot_claim_late_old_context() {
        let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
        let routes = PluginRoutes::default();
        let context = |sender| ChannelContext {
            peer: peer.clone(), service_name: "fixture-stream".into(),
            channel_id: 1, medium: MediumKind::Wlan, direction: ChannelDirection::Outbound,
            trust: AuthenticatedTrust::SameAccount, sender,
        };
        let old = routes.register(&peer.short_id.to_string(), "fixture-stream");
        let old_handle = StreamOpenHandle(old.sender());
        let old_context = StreamContext::from(&context(old.sender()));
        assert!(old_handle.matches_context(&old_context));
        old_handle.close();
        let replacement = routes.register(&peer.short_id.to_string(), "fixture-stream");
        let replacement_handle = StreamOpenHandle(replacement.sender());
        let replacement_context = StreamContext::from(&context(replacement.sender()));
        assert!(!replacement_handle.matches_context(&old_context));
        assert!(!old_handle.matches_context(&replacement_context));
        assert_ne!(old_handle.lease_id(), replacement_handle.lease_id());
        assert!(replacement_handle.matches_context(&replacement_context));
        let other_generation = PluginRoutes::default();
        let other = other_generation.register(&peer.short_id.to_string(), "fixture-stream");
        assert!(!StreamOpenHandle(other.sender()).matches_context(&replacement_context));
    }
}
