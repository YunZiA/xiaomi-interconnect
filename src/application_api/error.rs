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
    /// 前置条件未满足（如未申请 MacBook 独立证书或身份档案状态异常）。
    PreconditionFailed(String),
    /// 云内容的授权已失效或被拒绝，界面必须撤下该授权下的内容。
    CloudAuthorizationRequired(String),
    /// 远程文件通道连接失败，保留面向用户的中文失败原因。
    RemoteFileConnectFailed(String),
    Internal(String),
}

impl AppError {
    /// 仅按稳定的命令码分类，不解析业务层的人类可读消息。
    pub(crate) fn from_code(code: &str) -> Self {
        Self::from_code_with_message(code, "")
    }

    /// 按稳定命令码分类，并对允许透传面向用户中文提示的错误保留详情。
    pub(crate) fn from_code_with_message(code: &str, message: impl Into<String>) -> Self {
        let message = message.into();
        match code {
            "not_logged_in" | "account_required" => Self::NotLoggedIn,
            "no_eligible_device"
            | "device_offline"
            | "cast_unavailable"
            | "hotspot_route_unavailable"
            | "recent_apps_route_failed"
            | "unlock_route_failed"
            | "device_not_found" => Self::DeviceOffline,
            "device_not_supported" | "unlock_unsupported" => Self::UnsupportedDevice,
            "permission_denied" => Self::PermissionDenied,
            "cross_device_flow_disabled" | "mirror_relay_disabled" | "service_disabled" => {
                Self::ServiceDisabled
            }
            "transfer_rejected" => Self::TransferRejected,
            "remote_file_already_exists" => Self::FileAlreadyExists,
            "timeout" => Self::Timeout,
            "unlock_timeout" => Self::Timeout,
            "cancelled" | "runtime_closed" | "unlock_cancelled" => Self::Cancelled,
            "invalid_device_name" | "invalid_file" | "invalid_params" | "ambiguous_device" => {
                Self::InvalidInput
            }
            "mishare_direct_unavailable" => Self::PreconditionFailed(message),
            "unlock_not_ready" | "unlock_in_progress" | "unlock_failed" => {
                let detail = if message.trim().is_empty() {
                    "手机当前未准备好跨端解锁".to_owned()
                } else {
                    message
                };
                Self::PreconditionFailed(detail)
            }
            "macbook_credentials_missing" => {
                let detail = if message.trim().is_empty() {
                    crate::i18n::errors::err_macbook_credentials_missing().to_string()
                } else {
                    message
                };
                Self::PreconditionFailed(detail)
            }
            "identity_precondition_failed" => {
                let detail = if message.trim().is_empty() {
                    crate::i18n::errors::err_identity_precondition_failed().to_string()
                } else {
                    message
                };
                Self::PreconditionFailed(detail)
            }
            "remote_file_service_unregistered" => Self::RemoteFileConnectFailed(
                crate::i18n::errors::REMOTE_FILE_UNREGISTERED.to_owned(),
            ),
            "remote_file_connect_failed" => {
                let detail = if message.trim().is_empty() {
                    crate::i18n::errors::err_remote_file_connect_failed_default().to_string()
                } else {
                    message
                };
                Self::RemoteFileConnectFailed(detail)
            }
            _ => {
                tracing::warn!(code, "应用业务命令失败");
                Self::Internal(code.into())
            }
        }
    }

    /// 判断错误是否属于未分类的内部故障。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_internal(&self) -> bool {
        matches!(self, Self::Internal(_))
    }
}

impl From<crate::runtime::CommandError> for AppError {
    fn from(error: crate::runtime::CommandError) -> Self {
        Self::from_code_with_message(error.code, error.message)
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
            return Self::from_code_with_message(command.code, command.message.clone());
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
        use crate::i18n::errors;
        match self {
            Self::NotLoggedIn => f.write_str(errors::err_not_logged_in()),
            Self::Login(LoginError::InvalidCredentials) => {
                f.write_str(errors::err_invalid_credentials())
            }
            Self::Login(LoginError::CaptchaRequired) => f.write_str(errors::err_captcha_required()),
            Self::Login(LoginError::RateLimited) => f.write_str(errors::err_rate_limited()),
            Self::Login(LoginError::NoVerifyChannel) => {
                f.write_str(errors::err_no_verify_channel())
            }
            Self::Login(LoginError::SendCodeFailed) => f.write_str(errors::err_send_code_failed()),
            Self::Login(LoginError::InvalidVerificationCode) => {
                f.write_str(errors::err_invalid_verification_code())
            }
            Self::Login(LoginError::NetworkUnavailable) => {
                f.write_str(errors::err_network_unavailable())
            }
            Self::Login(LoginError::ServiceUnavailable) => {
                f.write_str(errors::err_service_unavailable())
            }
            Self::Login(LoginError::AuthorizationFailed) => {
                f.write_str(errors::err_authorization_failed())
            }
            Self::Login(LoginError::QrCreateFailed) => f.write_str(errors::err_qr_create_failed()),
            Self::Login(LoginError::QrExpired) => f.write_str(errors::err_qr_expired()),
            Self::Login(LoginError::QrCancelled) => f.write_str(errors::err_qr_cancelled()),
            Self::Login(LoginError::QrVerificationRequired) => {
                f.write_str(errors::err_qr_verification_required())
            }
            Self::DeviceOffline => f.write_str(errors::err_device_offline()),
            Self::UnsupportedDevice => f.write_str(errors::err_unsupported_device()),
            Self::PermissionDenied => f.write_str(errors::err_permission_denied()),
            Self::ServiceDisabled => f.write_str(errors::err_service_disabled()),
            Self::TransferRejected => f.write_str(errors::err_transfer_rejected()),
            Self::Timeout => f.write_str(errors::err_timeout()),
            Self::Cancelled => f.write_str(errors::err_cancelled()),
            Self::InvalidInput => f.write_str(errors::err_invalid_input()),
            Self::FileAlreadyExists => f.write_str(errors::err_file_already_exists()),
            Self::PreconditionFailed(message) => {
                let localized = match message.as_str() {
                    "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换" => {
                        errors::err_macbook_credentials_missing()
                    }
                    "当前设备身份前置条件未满足，请检查账号登录状态与证书档案" => {
                        errors::err_identity_precondition_failed()
                    }
                    "暂不支持编辑带子笔记的加密记录，原件未修改" => crate::i18n::tr(
                        "暂不支持编辑带子笔记的加密记录，原件未修改",
                        "Encrypted notes with subnotes cannot be edited yet. The original is unchanged.",
                    ),
                    "暂不支持改写复合加密待办的正文，仍可切换完成状态" => crate::i18n::tr(
                        "暂不支持改写复合加密待办的正文，仍可切换完成状态",
                        "You can change the completion status of this encrypted task, but cannot edit its text.",
                    ),
                    other => other,
                };
                f.write_str(localized)
            }
            Self::CloudAuthorizationRequired(message) => f.write_str(message),
            Self::RemoteFileConnectFailed(message) => {
                let localized = if message == "无法连接手机远程文件服务，请确认设备在同一局域网后重试" {
                    errors::err_remote_file_connect_failed_default().to_owned()
                } else {
                    errors::localize_remote_file_hint(message)
                };
                f.write_str(&localized)
            }
            Self::Internal(code) => f.write_str(errors::err_internal_code(code)),
        }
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

    #[test]
    fn precondition_and_remote_file_connect_codes_are_not_internal_faults() {
        let missing = AppError::from_code_with_message(
            "macbook_credentials_missing",
            "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换",
        );
        assert!(!missing.is_internal());
        assert_eq!(
            missing,
            AppError::PreconditionFailed(
                "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换".into()
            )
        );
        assert_eq!(
            missing.to_string(),
            "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换"
        );

        let precondition = AppError::from_code_with_message(
            "identity_precondition_failed",
            "请先登录小米账号，再切换独立设备身份",
        );
        assert!(!precondition.is_internal());
        assert_eq!(
            precondition,
            AppError::PreconditionFailed("请先登录小米账号，再切换独立设备身份".into())
        );

        let remote_connect = AppError::from_code_with_message(
            "remote_file_connect_failed",
            "手机端已断开远程文件通道，请稍后重试",
        );
        assert!(!remote_connect.is_internal());
        assert_eq!(
            remote_connect,
            AppError::RemoteFileConnectFailed("手机端已断开远程文件通道，请稍后重试".into())
        );
        assert_eq!(
            remote_connect.to_string(),
            "手机端已断开远程文件通道，请稍后重试"
        );

        for code in [
            "macbook_credentials_missing",
            "identity_precondition_failed",
            "remote_file_connect_failed",
            "device_offline",
            "device_not_supported",
        ] {
            let err = AppError::from_code(code);
            assert!(!err.is_internal(), "{code} 不应落入 AppError::Internal");
            assert!(!err.to_string().is_empty(), "{code} 应具备面向用户的提示文案");
        }
    }

    #[test]
    fn english_locale_renders_english_errors_without_chinese() {
        use crate::i18n::{with_test_locale, Locale};

        with_test_locale(Locale::EnUs, || {
            let samples = [
                AppError::NotLoggedIn,
                AppError::DeviceOffline,
                AppError::UnsupportedDevice,
                AppError::ServiceDisabled,
                AppError::Timeout,
                AppError::Login(LoginError::InvalidCredentials),
                AppError::Login(LoginError::QrExpired),
                AppError::from_code("macbook_credentials_missing"),
                AppError::from_code("remote_file_connect_failed"),
            ];
            for err in samples {
                let text = err.to_string();
                assert!(!text.is_empty());
                assert!(
                    !text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                    "英文环境下错误文案不应包含中文: {text}"
                );
            }
        });
    }
}
