//! 对界面只提供可展示的错误。原始错误在边界记录，不把路径、凭证或响应正文拼入提示。

pub(crate) type AppResult<T> = Result<T, AppError>;

/// 小米账号登录流程面向界面的稳定错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LoginError {
    InvalidCredentials,
    CaptchaRequired,
    RateLimited,
    NoVerifyChannel,
    SendCodeFailed,
    InvalidVerificationCode,
    NetworkUnavailable,
    ServiceUnavailable,
    AuthorizationFailed,
    /// 获取扫码登录二维码失败。
    QrCreateFailed,
    /// 扫码登录二维码已过期。
    QrExpired,
    /// 用户在手机端取消了扫码登录。
    QrCancelled,
    /// 扫码登录触发安全验证，需要改用密码登录。
    QrVerificationRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AppError {
    NotLoggedIn,
    Login(LoginError),
    DeviceOffline,
    UnsupportedDevice,
    PermissionDenied,
    ServiceDisabled,
    TransferRejected,
    Timeout,
    Cancelled,
    InvalidInput,
    FileAlreadyExists,
    Internal(String),
}

impl AppError {
    /// 仅按稳定的命令码分类，不解析业务层的人类可读消息。
    pub(crate) fn from_code(code: &str) -> Self {
        match code {
            "not_logged_in" | "account_required" => Self::NotLoggedIn,
            "no_eligible_device"
            | "device_offline"
            | "cast_unavailable"
            | "hotspot_route_unavailable"
            | "recent_apps_route_failed" => Self::DeviceOffline,
            "device_not_supported" => Self::UnsupportedDevice,
            "permission_denied" => Self::PermissionDenied,
            "cross_device_flow_disabled" | "mirror_relay_disabled" | "service_disabled" => {
                Self::ServiceDisabled
            }
            "transfer_rejected" => Self::TransferRejected,
            "remote_file_already_exists" => Self::FileAlreadyExists,
            "timeout" => Self::Timeout,
            "cancelled" | "runtime_closed" => Self::Cancelled,
            "invalid_device_name" | "invalid_file" | "invalid_params" | "ambiguous_device" => {
                Self::InvalidInput
            }
            _ => {
                tracing::warn!(code, "应用业务命令失败");
                Self::Internal(code.into())
            }
        }
    }
}

impl From<crate::runtime::CommandError> for AppError {
    fn from(error: crate::runtime::CommandError) -> Self {
        Self::from_code(error.code)
    }
}

impl From<crate::services::micloud::PassportLoginError> for AppError {
    fn from(error: crate::services::micloud::PassportLoginError) -> Self {
        use crate::services::micloud::PassportLoginError;
        match error {
            PassportLoginError::InvalidCredentials => Self::Login(LoginError::InvalidCredentials),
            PassportLoginError::CaptchaRequired => Self::Login(LoginError::CaptchaRequired),
            PassportLoginError::RateLimited => Self::Login(LoginError::RateLimited),
            PassportLoginError::NoVerifyChannel => Self::Login(LoginError::NoVerifyChannel),
            PassportLoginError::SendCodeFailed => Self::Login(LoginError::SendCodeFailed),
            PassportLoginError::InvalidVerificationCode => {
                Self::Login(LoginError::InvalidVerificationCode)
            }
            PassportLoginError::NetworkUnavailable => Self::Login(LoginError::NetworkUnavailable),
            PassportLoginError::Timeout => Self::Timeout,
            PassportLoginError::ServiceUnavailable => Self::Login(LoginError::ServiceUnavailable),
            PassportLoginError::StsFailed => Self::Login(LoginError::AuthorizationFailed),
            PassportLoginError::QrCreateFailed => Self::Login(LoginError::QrCreateFailed),
            PassportLoginError::QrExpired => Self::Login(LoginError::QrExpired),
            PassportLoginError::QrCancelled => Self::Login(LoginError::QrCancelled),
            PassportLoginError::QrVerificationRequired => {
                Self::Login(LoginError::QrVerificationRequired)
            }
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<Self>() {
            return error.clone();
        }
        if let Some(command) = error.downcast_ref::<crate::runtime::CommandError>() {
            return Self::from_code(command.code);
        }
        if let Some(login) = error.downcast_ref::<crate::services::micloud::PassportLoginError>() {
            return (*login).into();
        }
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            match error.kind() {
                std::io::ErrorKind::PermissionDenied => return Self::PermissionDenied,
                std::io::ErrorKind::TimedOut => return Self::Timeout,
                std::io::ErrorKind::NotConnected => return Self::DeviceOffline,
                std::io::ErrorKind::InvalidInput => return Self::InvalidInput,
                _ => {}
            }
        }
        if let Some(http) = error.downcast_ref::<reqwest::Error>() {
            if http.is_timeout() {
                return Self::Timeout;
            }
            match http.status().map(|s| s.as_u16()) {
                Some(401) => return Self::NotLoggedIn,
                Some(403) => return Self::PermissionDenied,
                _ => {}
            }
        }
        tracing::warn!(
            causes = error.chain().count(),
            "应用操作失败，已省略敏感上下文"
        );
        Self::Internal("operation_failed".into())
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotLoggedIn => "请重新登录小米账号",
            Self::Login(LoginError::InvalidCredentials) => "账号或密码不正确，请检查后重试",
            Self::Login(LoginError::CaptchaRequired) => {
                "登录触发图形验证码，请稍后重试或先在网页端确认"
            }
            Self::Login(LoginError::RateLimited) => "尝试过于频繁，请稍后再试",
            Self::Login(LoginError::NoVerifyChannel) => "该账号未开启可用的短信或邮箱二次验证",
            Self::Login(LoginError::SendCodeFailed) => "验证码发送失败，请稍后重试",
            Self::Login(LoginError::InvalidVerificationCode) => "验证码错误或已过期，请核对后重试",
            Self::Login(LoginError::NetworkUnavailable) => {
                "无法连接小米账号服务，请检查网络后重试"
            }
            Self::Login(LoginError::ServiceUnavailable) => "小米账号服务暂不可用，请稍后重试",
            Self::Login(LoginError::AuthorizationFailed) => "未能完成小米账号授权，请稍后重试",
            Self::Login(LoginError::QrCreateFailed) => "二维码获取失败，请检查网络后重试",
            Self::Login(LoginError::QrExpired) => "二维码已失效，请刷新后重试",
            Self::Login(LoginError::QrCancelled) => "已在手机端取消扫码登录，请重新扫码",
            Self::Login(LoginError::QrVerificationRequired) => {
                "当前账号需完成安全验证，请使用密码登录"
            }
            Self::DeviceOffline => "设备离线，请检查连接后重试",
            Self::UnsupportedDevice => "该设备不支持此功能",
            Self::PermissionDenied => "没有操作权限，请检查授权",
            Self::ServiceDisabled => "请在设置的设备互联中开启对应服务",
            Self::TransferRejected => "对端已拒绝接收",
            Self::Timeout => "操作超时，请重试",
            Self::Cancelled => "操作已取消",
            Self::InvalidInput => "请检查输入内容或所选设备",
            Self::FileAlreadyExists => "目标已存在，请换一个名称",
            Self::Internal(code) if code == "macbook_enrolment_failed" => {
                "无法完成申请，请检查账号、网络和独立档案状态。已有证书不会被覆盖"
            }
            Self::Internal(code) if code == "join_code_unavailable" => {
                "请确认 MacBook 身份已就绪、跨设备流转已开启，并连接局域网"
            }
            Self::Internal(code) if code == "macbook_switch_failed" => {
                "请检查当前账号的 MacBook 独立档案、证书和 WLAN 监听状态。未申请新证书"
            }
            Self::Internal(code) if code == "identity_switch_failed" => {
                "请检查当前账号的电脑档案、证书和互联服务状态"
            }
            Self::Internal(code) if code == "cloud_peer_unavailable" => {
                "请确认已通过同账号认证、手机已开启查找设备，且云设备未关联其他设备"
            }
            Self::Internal(code) if code == "remote_file_rename_failed" => {
                "请确认手机文件服务已连接，且原文件存在、目标名称可用"
            }
            Self::Internal(_) => "操作失败，请重试或查看诊断日志",
        })
    }
}

impl std::error::Error for AppError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_codes_and_io_causes_do_not_expose_raw_messages() {
        assert_eq!(
            AppError::from_code("cross_device_flow_disabled"),
            AppError::ServiceDisabled
        );
        assert_eq!(
            AppError::from_code("device_not_supported"),
            AppError::UnsupportedDevice
        );
        assert_eq!(AppError::UnsupportedDevice.to_string(), "该设备不支持此功能");
        let io = std::io::Error::new(std::io::ErrorKind::TimedOut, "private-context");
        assert_eq!(
            AppError::from(anyhow::Error::new(io).context("private-context")),
            AppError::Timeout
        );
        let internal = AppError::from(anyhow::anyhow!("private-context"));
        assert!(!internal.to_string().contains("private-context"));
    }

    #[test]
    fn passport_login_errors_preserve_user_facing_classification_without_raw_context() {
        use crate::services::micloud::PassportLoginError;

        let cases = [
            (
                PassportLoginError::InvalidCredentials,
                AppError::Login(LoginError::InvalidCredentials),
                "账号或密码不正确，请检查后重试",
            ),
            (
                PassportLoginError::CaptchaRequired,
                AppError::Login(LoginError::CaptchaRequired),
                "登录触发图形验证码，请稍后重试或先在网页端确认",
            ),
            (
                PassportLoginError::RateLimited,
                AppError::Login(LoginError::RateLimited),
                "尝试过于频繁，请稍后再试",
            ),
            (
                PassportLoginError::NoVerifyChannel,
                AppError::Login(LoginError::NoVerifyChannel),
                "该账号未开启可用的短信或邮箱二次验证",
            ),
            (
                PassportLoginError::SendCodeFailed,
                AppError::Login(LoginError::SendCodeFailed),
                "验证码发送失败，请稍后重试",
            ),
            (
                PassportLoginError::InvalidVerificationCode,
                AppError::Login(LoginError::InvalidVerificationCode),
                "验证码错误或已过期，请核对后重试",
            ),
            (
                PassportLoginError::NetworkUnavailable,
                AppError::Login(LoginError::NetworkUnavailable),
                "无法连接小米账号服务，请检查网络后重试",
            ),
            (
                PassportLoginError::Timeout,
                AppError::Timeout,
                "操作超时，请重试",
            ),
            (
                PassportLoginError::ServiceUnavailable,
                AppError::Login(LoginError::ServiceUnavailable),
                "小米账号服务暂不可用，请稍后重试",
            ),
            (
                PassportLoginError::StsFailed,
                AppError::Login(LoginError::AuthorizationFailed),
                "未能完成小米账号授权，请稍后重试",
            ),
            (
                PassportLoginError::QrCreateFailed,
                AppError::Login(LoginError::QrCreateFailed),
                "二维码获取失败，请检查网络后重试",
            ),
            (
                PassportLoginError::QrExpired,
                AppError::Login(LoginError::QrExpired),
                "二维码已失效，请刷新后重试",
            ),
            (
                PassportLoginError::QrCancelled,
                AppError::Login(LoginError::QrCancelled),
                "已在手机端取消扫码登录，请重新扫码",
            ),
            (
                PassportLoginError::QrVerificationRequired,
                AppError::Login(LoginError::QrVerificationRequired),
                "当前账号需完成安全验证，请使用密码登录",
            ),
        ];

        for (source, expected, expected_message) in cases {
            let direct = AppError::from(source);
            assert_eq!(direct, expected);
            assert_eq!(direct.to_string(), expected_message);

            let wrapped = AppError::from(anyhow::Error::new(source).context("private-raw-body"));
            assert_eq!(wrapped, expected);
            assert_eq!(wrapped.to_string(), expected_message);
            assert!(!wrapped.to_string().contains("private-raw-body"));
        }
    }

    #[test]
    fn route_offline_codes_map_to_device_offline() {
        assert_eq!(
            AppError::from_code("recent_apps_route_failed"),
            AppError::DeviceOffline
        );
        assert_eq!(
            AppError::from_code("device_offline"),
            AppError::DeviceOffline
        );
    }
}
