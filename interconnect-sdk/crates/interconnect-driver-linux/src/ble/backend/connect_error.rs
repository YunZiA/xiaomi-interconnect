//! 只在后端边界识别 BlueZ 的错误名及固定原因，不向诊断日志传递原始消息。

use tracing::debug;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::ble) enum ConnectError {
    InProgress,
    AlreadyConnected,
    Busy,
    NotReady,
    NotFound,
    NotSupported,
    Permission,
    Refused,
    LocalAbort,
    RemoteAbort,
    Timeout,
    ReplyTimeout,
    Failed,
}

impl ConnectError {
    pub(in crate::ble) fn classify(error: &anyhow::Error) -> Self {
        #[cfg(feature = "bluer-backend")]
        if let Some(err) = error.downcast_ref::<bluer::Error>() {
            use bluer::ErrorKind as Kind;
            return match &err.kind {
                Kind::InProgress => Self::InProgress,
                Kind::AlreadyConnected => Self::AlreadyConnected,
                Kind::NotReady | Kind::NotAvailable => Self::NotReady,
                Kind::NotFound | Kind::DoesNotExist => Self::NotFound,
                Kind::NotSupported => Self::NotSupported,
                Kind::NotPermitted | Kind::NotAuthorized => Self::Permission,
                Kind::Failed => Self::le_failure(&err.message),
                Kind::Internal(bluer::InternalErrorKind::DBus(name)) => Self::bus_error(name),
                _ => Self::Failed,
            };
        }
        #[cfg(feature = "zbus-backend")]
        if let Some(zbus::Error::MethodError(name, detail, _)) = error.downcast_ref::<zbus::Error>() {
            return match name.as_str() {
                "org.bluez.Error.InProgress" => Self::InProgress,
                "org.bluez.Error.AlreadyConnected" => Self::AlreadyConnected,
                "org.bluez.Error.NotReady" | "org.bluez.Error.NotAvailable" => Self::NotReady,
                "org.bluez.Error.DoesNotExist" | "org.freedesktop.DBus.Error.UnknownObject" => Self::NotFound,
                "org.bluez.Error.NotSupported" => Self::NotSupported,
                "org.bluez.Error.NotPermitted" | "org.bluez.Error.NotAuthorized" => Self::Permission,
                "org.bluez.Error.Failed" => Self::le_failure(detail.as_deref().unwrap_or_default()),
                name => Self::bus_error(name),
            };
        }
        Self::Failed
    }

    fn bus_error(name: &str) -> Self {
        match name {
            "org.freedesktop.DBus.Error.Timeout" | "org.freedesktop.DBus.Error.NoReply" => Self::ReplyTimeout,
            _ => Self::Failed,
        }
    }

    // BlueZ 5.85 src/error.c 的 btd_error_le_str 和 src/error.h 给出这些固定值。
    fn le_failure(detail: &str) -> Self {
        match detail {
            "le-connection-abort-by-local" => Self::LocalAbort,
            "le-connection-abort-by-remote" => Self::RemoteAbort,
            "le-connection-timeout" => Self::Timeout,
            "le-connection-refused" => Self::Refused,
            "le-connection-busy" => Self::Busy,
            "le-connection-already-connected" => Self::AlreadyConnected,
            "le-connection-adapter-not-powered" => Self::NotReady,
            "le-connection-not-supported" => Self::NotSupported,
            _ => Self::Failed,
        }
    }

    pub(in crate::ble) fn record(self, elapsed_ms: u128) {
        match self {
            Self::InProgress => debug!(elapsed_ms, code = "backpressure", "BlueZ LE 建连已在进行（InProgress）"),
            Self::AlreadyConnected => debug!(elapsed_ms, "BlueZ LE 报告已连接"),
            Self::Busy => debug!(elapsed_ms, code = "backpressure", "BlueZ LE 建连资源忙"),
            Self::NotReady => debug!(elapsed_ms, code = "service_unavailable", "BlueZ LE 适配器未就绪"),
            Self::NotFound => debug!(elapsed_ms, code = "not_found", "BlueZ LE 设备对象已消失"),
            Self::NotSupported => debug!(elapsed_ms, code = "not_supported", "BlueZ LE 建连方式不受支持"),
            Self::Permission => debug!(elapsed_ms, code = "service_unavailable", "BlueZ LE 建连权限不足"),
            Self::Refused => debug!(elapsed_ms, code = "transport", "BlueZ LE 建连遭拒绝"),
            Self::LocalAbort => debug!(elapsed_ms, code = "transport", "BlueZ LE 建连由本地中止"),
            Self::RemoteAbort => debug!(elapsed_ms, code = "disconnected", "BlueZ LE 建连由对端中止"),
            Self::Timeout => debug!(elapsed_ms, code = "timeout", "BlueZ LE 底层建连超时"),
            Self::ReplyTimeout => debug!(elapsed_ms, code = "timeout", "BlueZ LE 建连未收到 D-Bus 回复"),
            Self::Failed => debug!(elapsed_ms, code = "transport", "BlueZ LE 建连失败，原因未分类"),
        }
    }
}

#[cfg(all(test, feature = "bluer-backend"))]
mod tests {
    use super::*;

    #[test]
    fn bluer_classifies_typed_errors_without_interpreting_arbitrary_details() {
        let classify = |kind, message: &str| {
            ConnectError::classify(&anyhow::Error::new(bluer::Error {
                kind, message: message.into(),
            }).context("连接设备"))
        };
        use bluer::ErrorKind::{Failed, InProgress};
        assert_eq!(classify(InProgress, "fixture"), ConnectError::InProgress);
        assert_eq!(classify(Failed, "le-connection-abort-by-local"), ConnectError::LocalAbort);
        assert_eq!(classify(Failed, "le-connection-abort-by-remote"), ConnectError::RemoteAbort);
        assert_eq!(classify(Failed, "le-connection-timeout"), ConnectError::Timeout);
        for name in ["org.freedesktop.DBus.Error.Timeout", "org.freedesktop.DBus.Error.NoReply"] {
            let kind = bluer::ErrorKind::Internal(bluer::InternalErrorKind::DBus(name.into()));
            assert_eq!(classify(kind, "fixture"), ConnectError::ReplyTimeout);
        }
        assert_eq!(classify(Failed, "fixture InProgress"), ConnectError::Failed);
    }
}
