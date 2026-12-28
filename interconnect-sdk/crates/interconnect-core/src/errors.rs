//! SDK 门面的稳定错误分类；诊断文本和底层错误链不属于错误码契约。

use crate::{
    driver_api::{
        wifi_p2p::{P2pJoinError, P2pJoinResult},
        GattRequestError, StopRequested,
    },
    domain::failure::{
        ChannelSendError, ChannelStreamCancelled, ClientAuthError, GattPeerDisconnected,
        HandshakeError, HandshakeErrorKind, HandshakeRejectStage, PeerIdentityMismatchError,
        RouteRequestError,
    },
};

/// 可供宿主分支处理的稳定错误码；后续版本允许增加分类。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdkErrorCode {
    InvalidArgument,
    InvalidState,
    NotFound,
    ServiceUnavailable,
    NotSupported,
    AuthenticationFailed,
    Disconnected,
    Backpressure,
    Timeout,
    Cancelled,
    Transport,
    Internal,
}

impl SdkErrorCode {
    /// 用于日志或跨语言接口的稳定字符串，不依赖枚举顺序与诊断文本。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::InvalidState => "invalid_state",
            Self::NotFound => "not_found",
            Self::ServiceUnavailable => "service_unavailable",
            Self::NotSupported => "not_supported",
            Self::AuthenticationFailed => "authentication_failed",
            Self::Disconnected => "disconnected",
            Self::Backpressure => "backpressure",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Transport => "transport",
            Self::Internal => "internal",
        }
    }
}

#[derive(Debug)]
pub struct SdkError {
    code: SdkErrorCode,
    cause: anyhow::Error,
}

pub type SdkResult<T> = Result<T, SdkError>;

impl SdkError {
    pub fn code(&self) -> SdkErrorCode {
        self.code
    }

    /// 保留源错误及上下文，允许诊断或取回类型化领域错误。
    pub fn cause(&self) -> &anyhow::Error {
        &self.cause
    }

    pub fn into_cause(self) -> anyhow::Error {
        self.cause
    }

    pub(crate) fn new(code: SdkErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            cause: anyhow::Error::msg(message.into()),
        }
    }

    pub(crate) fn at(code: SdkErrorCode, cause: anyhow::Error) -> Self {
        Self {
            code: Self::classify(&cause).unwrap_or(code),
            cause,
        }
    }

    fn classify_io_error(error: &std::io::Error) -> SdkErrorCode {
        use std::io::ErrorKind;
        match error.kind() {
            ErrorKind::TimedOut => SdkErrorCode::Timeout,
            ErrorKind::NotConnected | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset => {
                SdkErrorCode::Disconnected
            }
            ErrorKind::InvalidInput => SdkErrorCode::InvalidArgument,
            ErrorKind::Unsupported => SdkErrorCode::NotSupported,
            _ => SdkErrorCode::Transport,
        }
    }

    pub(crate) fn classify(cause: &anyhow::Error) -> Option<SdkErrorCode> {
        use SdkErrorCode::*;
        if let Some(error) = cause.downcast_ref::<Self>() {
            return Some(error.code());
        }
        if cause.downcast_ref::<StopRequested>().is_some() || cause.downcast_ref::<ChannelStreamCancelled>().is_some() {
            return Some(Cancelled);
        }
        if cause.downcast_ref::<GattPeerDisconnected>().is_some() {
            return Some(Disconnected);
        }
        if let Some(error) = cause.downcast_ref::<ChannelSendError>() {
            return Some(error.code());
        }
        if let Some(error) = cause.downcast_ref::<RouteRequestError>() {
            return Some(match error {
                RouteRequestError::Inactive => Disconnected,
                RouteRequestError::ServiceUnavailable => ServiceUnavailable,
                RouteRequestError::Unauthenticated => AuthenticationFailed,
                RouteRequestError::NotReady => InvalidState,
                RouteRequestError::AlreadyOpen => InvalidState,
                RouteRequestError::QueueFull => Backpressure,
            });
        }
        if let Some(error) = cause.downcast_ref::<HandshakeError>() {
            return Some(match error.kind {
                HandshakeErrorKind::InvalidArgument => InvalidArgument,
                HandshakeErrorKind::InvalidState => InvalidState,
                HandshakeErrorKind::NotSupported => NotSupported,
                HandshakeErrorKind::AuthenticationFailed => AuthenticationFailed,
                HandshakeErrorKind::Disconnected => Disconnected,
                HandshakeErrorKind::Timeout => Timeout,
            });
        }
        if cause.downcast_ref::<PeerIdentityMismatchError>().is_some() {
            return Some(AuthenticationFailed);
        }
        if cause.downcast_ref::<ClientAuthError>().is_some() {
            return Some(AuthenticationFailed);
        }
        if let Some(error) = cause.downcast_ref::<GattRequestError>() {
            return Some(match error {
                GattRequestError::NotSupported => NotSupported,
                GattRequestError::InvalidOffset => InvalidArgument,
                GattRequestError::Disconnected => Disconnected,
                GattRequestError::Failed => Transport,
            });
        }
        if let Some(error) = cause.downcast_ref::<P2pJoinError>() {
            return Some(match error.result {
                P2pJoinResult::ScanMiss => NotFound,
                P2pJoinResult::AuthFailed => AuthenticationFailed,
                P2pJoinResult::ConnectTimeout => Timeout,
                P2pJoinResult::Aborted => Cancelled,
                _ => Transport,
            });
        }
        // KCP 传输错误及其内层 `std::io::Error` 需在显式领域错误之后识别，
        // 避免认证阶段首包不可达时被调用方兜底误判为 `AuthenticationFailed`。
        if let Some(error) = cause.chain().find_map(|err| err.downcast_ref::<kcp::Error>()) {
            return Some(match error {
                kcp::Error::IoError(io_err) => Self::classify_io_error(io_err),
                _ => Transport,
            });
        }
        if let Some(error) = cause.chain().find_map(|err| err.downcast_ref::<std::io::Error>()) {
            return Some(Self::classify_io_error(error));
        }
        None
    }

    /// 提取握手或会话失败中可安全落盘的整型协议码（正整数）或本端门禁子阶段码（负整数）。
    pub fn wire_status(cause: &anyhow::Error) -> Option<i64> {
        if let Some(error) = cause.downcast_ref::<HandshakeError>() {
            return Some(error.status);
        }
        if cause.downcast_ref::<PeerIdentityMismatchError>().is_some() {
            return Some(HandshakeRejectStage::PeerIdentityMismatch as i64);
        }
        if let Some(error) = cause.downcast_ref::<ClientAuthError>() {
            return Some(match error {
                ClientAuthError::HandshakeAlert(Some(code)) => i64::try_from(*code)
                    .ok()
                    .unwrap_or(HandshakeRejectStage::DeviceAuthFailed as i64),
                ClientAuthError::PeerSyncAccountMismatch => {
                    HandshakeRejectStage::AccountMismatch as i64
                }
                _ => HandshakeRejectStage::DeviceAuthFailed as i64,
            });
        }
        None
    }

    /// 返回会话结束日志所需的脱敏 `(code, status)` 指标对。
    pub(crate) fn session_diagnostics(cause: &anyhow::Error) -> (&'static str, Option<i64>) {
        let code = Self::classify(cause).unwrap_or(SdkErrorCode::Internal).as_str();
        (code, Self::wire_status(cause))
    }
}

impl std::fmt::Display for SdkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for SdkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

impl From<anyhow::Error> for SdkError {
    fn from(cause: anyhow::Error) -> Self {
        Self::at(SdkErrorCode::Internal, cause)
    }
}

impl ChannelSendError {
    /// 不改变发送失败时返还原始载荷的契约。
    pub fn code(&self) -> SdkErrorCode {
        match self {
            Self::Closed(_) => SdkErrorCode::Disconnected,
            Self::Backpressure(_) => SdkErrorCode::Backpressure,
        }
    }
}

macro_rules! from_domain {
    ($($ty:ty),* $(,)?) => { $(
        impl From<$ty> for SdkError {
            fn from(error: $ty) -> Self { Self::from(anyhow::Error::new(error)) }
        }
    )* };
}
from_domain!(
    ChannelSendError,
    ChannelStreamCancelled,
    ClientAuthError,
    GattPeerDisconnected,
    GattRequestError,
    P2pJoinError,
    std::io::Error
);

/// 门面入口的前置条件不使用诊断字符串进行错误分类。
macro_rules! sdk_require {
    ($condition:expr, $code:ident, $message:expr $(,)?) => {
        if !$condition {
            return Err($crate::errors::SdkError::new(
                $crate::errors::SdkErrorCode::$code,
                $message,
            ));
        }
    };
}
pub(crate) use sdk_require;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_errors_keep_code_and_original_payload() {
        let root = ChannelSendError::Backpressure(vec![1, 2, 3]);
        let error = SdkError::from(anyhow::Error::new(root).context("发送失败"));
        assert_eq!(error.code().as_str(), "backpressure");
        assert_eq!(
            error
                .into_cause()
                .downcast::<ChannelSendError>()
                .unwrap()
                .into_payload(),
            vec![1, 2, 3]
        );
        assert_eq!(
            SdkError::from(GattRequestError::Disconnected).code(),
            SdkErrorCode::Disconnected
        );
        assert_eq!(
            SdkError::from(ClientAuthError::EncodeBootstrap).code(),
            SdkErrorCode::AuthenticationFailed
        );
        assert_eq!(
            SdkError::from(P2pJoinError::new(P2pJoinResult::ConnectTimeout, "超时")).code(),
            SdkErrorCode::Timeout
        );
        let unavailable = std::io::Error::new(std::io::ErrorKind::Unsupported, "本次直连未获得系统授权");
        assert_eq!(SdkError::from(anyhow::Error::new(unavailable)).code(), SdkErrorCode::NotSupported);
        assert_eq!(SdkError::from(anyhow::Error::new(ChannelStreamCancelled).context("传输已取消")).code(), SdkErrorCode::Cancelled);
        assert_eq!(SdkError::from(anyhow::Error::new(GattPeerDisconnected).context("对端关闭")).code(), SdkErrorCode::Disconnected);
    }

    #[test]
    fn kcp_and_nested_io_errors_classify_without_masking_domain_errors() {
        #[derive(Debug)]
        struct NestedIoWrapper(std::io::Error);

        impl std::fmt::Display for NestedIoWrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("底层传输包装错误")
            }
        }

        impl std::error::Error for NestedIoWrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        for io_err in [
            std::io::Error::new(std::io::ErrorKind::HostUnreachable, "host unreachable"),
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "udp refused"),
            std::io::Error::from_raw_os_error(64),
        ] {
            let err = anyhow::Error::new(kcp::Error::IoError(io_err))
                .context("update Xiaomi KCP state machine");
            assert_eq!(SdkError::classify(&err), Some(SdkErrorCode::Transport));
        }

        let kcp_timeout = anyhow::Error::new(kcp::Error::IoError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "udp timed out",
        )))
        .context("update Xiaomi KCP state machine");
        assert_eq!(SdkError::classify(&kcp_timeout), Some(SdkErrorCode::Timeout));

        let kcp_wire = anyhow::Error::new(kcp::Error::InvalidSegmentSize(0))
            .context("feed Xiaomi UDP datagram into KCP");
        assert_eq!(SdkError::classify(&kcp_wire), Some(SdkErrorCode::Transport));

        let nested_io = anyhow::Error::new(NestedIoWrapper(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "nested io failure",
        )))
        .context("outer context");
        assert_eq!(SdkError::classify(&nested_io), Some(SdkErrorCode::Transport));

        let auth_err = anyhow::Error::new(ClientAuthError::EncodeBootstrap).context("认证失败");
        assert_eq!(
            SdkError::classify(&auth_err),
            Some(SdkErrorCode::AuthenticationFailed)
        );
    }

    #[test]
    fn session_diagnostics_extracts_wire_status_and_negative_local_gate_codes() {
        let peer_reject = anyhow::Error::new(HandshakeError::wire_reject(
            HandshakeErrorKind::AuthenticationFailed,
            16037,
            "对端拒绝物理同步 (result_code=16037)",
        ));
        assert_eq!(
            SdkError::session_diagnostics(&peer_reject),
            ("authentication_failed", Some(16037))
        );

        let local_gate = anyhow::Error::new(HandshakeError::local_gate(
            HandshakeErrorKind::InvalidArgument,
            HandshakeRejectStage::RequestParamsMismatch,
            "请求参数不匹配",
        ))
        .context("外层上下文");
        assert_eq!(
            SdkError::session_diagnostics(&local_gate),
            ("invalid_argument", Some(-107))
        );

        let net_timeout = anyhow::Error::new(HandshakeError::local_gate(
            HandshakeErrorKind::Timeout,
            HandshakeRejectStage::NetworkingExchangeTimeout,
            "Networking 交换超时",
        ));
        assert_eq!(
            SdkError::session_diagnostics(&net_timeout),
            ("timeout", Some(-109))
        );

        let alert = anyhow::Error::new(ClientAuthError::HandshakeAlert(Some(42)));
        assert_eq!(
            SdkError::session_diagnostics(&alert),
            ("authentication_failed", Some(42))
        );

        let peer_mismatch = anyhow::Error::new(PeerIdentityMismatchError("短 ID 不匹配"));
        assert_eq!(
            SdkError::session_diagnostics(&peer_mismatch),
            ("authentication_failed", Some(-108))
        );

        let plain_timeout = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "WLAN 入站认证超时",
        ));
        assert_eq!(SdkError::session_diagnostics(&plain_timeout), ("timeout", None));
    }
}
