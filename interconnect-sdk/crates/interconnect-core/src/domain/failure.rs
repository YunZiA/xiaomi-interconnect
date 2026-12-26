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

/// 握手阶段本端门禁拒绝的受控子阶段码（负整数，与对端正整数协议状态码天然区分，不含任何设备标识）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum HandshakeRejectStage {
    /// 物理同步或外层线路帧结构无效。
    InvalidPhysicalFrame = -101,
    /// 请求的目标服务未注册、未启用或介质策略不允许。
    ServiceNotAdmitted = -102,
    /// 物理/逻辑同步或快连记录账号不匹配。
    AccountMismatch = -103,
    /// `SyncInfo` 超时、信任等级或引导参数不匹配。
    SyncInfoMismatch = -104,
    /// 快连凭据或密钥选择器不完整、损坏或校验失败。
    InvalidQuickCredential = -105,
    /// `DeviceAuth` 证书链、签名、确认值或握手阶段校验失败。
    DeviceAuthFailed = -106,
    /// 已认证 `Request` 参数、介质或通道协商载荷不匹配。
    RequestParamsMismatch = -107,
    /// 已验证证书身份与调用方预期目标短 ID / 历史 DID 不符。
    PeerIdentityMismatch = -108,
    /// `MessageCenter` 根线路 20s `Networking` 设备信息与广播密钥交换超时。
    NetworkingExchangeTimeout = -109,
}

/// 握手失败的纯领域分类，由 `errors.rs` 唯一映射到 `SdkErrorCode`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeErrorKind {
    InvalidArgument,
    InvalidState,
    NotSupported,
    AuthenticationFailed,
    Disconnected,
    Timeout,
}

/// 携带稳定分类与整型协议/子阶段状态码的握手失败载体。
#[derive(Debug)]
pub struct HandshakeError {
    pub kind: HandshakeErrorKind,
    pub status: i64,
    pub detail: String,
}

impl HandshakeError {
    /// 构造对端显式返回的非零正整数协议拒绝错误。
    pub fn wire_reject(kind: HandshakeErrorKind, wire_status: u32, detail: impl Into<String>) -> Self {
        Self {
            kind,
            status: i64::from(wire_status),
            detail: detail.into(),
        }
    }

    /// 构造本端握手门禁拦截的负整数子阶段错误。
    pub fn local_gate(
        kind: HandshakeErrorKind,
        stage: HandshakeRejectStage,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            status: stage as i64,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for HandshakeError {}

/// 对端已通过证书验证，但身份与调用方预期的短 ID 或历史 DID 不一致；无需回退重做证书认证。
#[derive(Debug)]
pub struct PeerIdentityMismatchError(pub &'static str);

impl std::fmt::Display for PeerIdentityMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PeerIdentityMismatchError {}

/// 流式传输被所属运行代次或用户取消。
#[derive(Debug)]
pub struct ChannelStreamCancelled;

impl std::fmt::Display for ChannelStreamCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Channel file stream cancelled")
    }
}

impl std::error::Error for ChannelStreamCancelled {}
