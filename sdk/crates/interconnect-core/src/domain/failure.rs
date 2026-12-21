//! 跨协议层共享的失败原因；仅包含状态与失败原因，不引用认证、会话或传输实现。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameAccountClientPhase {
    NotStarted,
    WaitAuthServerNotify,
    WaitAuthServerFinished,
    WaitAccountPairServerNotify,
    WaitAccountPairServerFinished,
    Complete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeFailureKind {
    FrameShape,
    ConfirmationAuthentication,
    ConfirmationMismatch,
    PrivateDataAuthentication,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuthError {
    EncodeBootstrap,
    LogicalRouteMismatch,
    DecodeLogical,
    UnexpectedLogicalFrame(i32),
    PeerSyncAccountMismatch,
    PeerKeyIndexChanged,
    HandshakeAlert(Option<u64>),
    HandshakeValidationFailed(SameAccountClientPhase, HandshakeFailureKind),
    SendAuthPayload,
}

impl std::fmt::Display for ClientAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "逻辑认证失败：{self:?}")
    }
}

impl std::error::Error for ClientAuthError {}

/// 发送未成功时保留原消息，调用者可按代次和背压策略决定是否重试。
#[derive(Debug, PartialEq, Eq)]
pub enum ChannelSendError {
    Closed(Vec<u8>),
    Backpressure(Vec<u8>),
}

impl ChannelSendError {
    pub fn into_payload(self) -> Vec<u8> {
        match self {
            Self::Closed(bytes) | Self::Backpressure(bytes) => bytes,
        }
    }
}

impl std::fmt::Display for ChannelSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed(_) => "通道已关闭",
            Self::Backpressure(_) => "通道发送队列已满",
        })
    }
}

impl std::error::Error for ChannelSendError {}

/// 通道及主题请求在持有会话表锁时判定的准入失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteRequestError {
    Inactive,
    ServiceUnavailable,
    Unauthenticated,
    NotReady,
    AlreadyOpen,
    QueueFull,
}

impl std::fmt::Display for RouteRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Inactive => "会话运行代次已结束",
            Self::ServiceUnavailable => "服务未注册",
            Self::Unauthenticated => "对端未认证",
            Self::NotReady => "对端已认证但所需业务介质尚未就绪",
            Self::AlreadyOpen => "该对端已有通道或正在协商",
            Self::QueueFull => "请求队列已满",
        })
    }
}

impl std::error::Error for RouteRequestError {}

/// 对端主动终止物理会话；不得作为瞬时传输错误重试。
#[derive(Debug)]
pub struct GattPeerDisconnected;

impl std::fmt::Display for GattPeerDisconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("peer sent PhysConn DisconnectRequest")
    }
}

impl std::error::Error for GattPeerDisconnected {}

/// 流式传输被所属运行代次或用户取消。
#[derive(Debug)]
pub struct ChannelStreamCancelled;

impl std::fmt::Display for ChannelStreamCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Channel file stream cancelled")
    }
}

impl std::error::Error for ChannelStreamCancelled {}
