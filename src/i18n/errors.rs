//! 面向用户的错误提示与远程文件连接状态提示文案。

pub fn err_not_logged_in() -> &'static str {
    tr!(errors::sign_in_again)
}

pub fn err_invalid_credentials() -> &'static str {
    tr!(errors::invalid_credentials)
}

pub fn err_captcha_required() -> &'static str {
    tr!(errors::captcha_required)
}

pub fn err_rate_limited() -> &'static str {
    tr!(errors::rate_limited)
}

pub fn err_no_verify_channel() -> &'static str {
    tr!(errors::no_verify_channel)
}

pub fn err_send_code_failed() -> &'static str {
    tr!(errors::send_code_failed)
}

pub fn err_invalid_verification_code() -> &'static str {
    tr!(errors::invalid_verification_code)
}

pub fn err_network_unavailable() -> &'static str {
    tr!(errors::network_unavailable)
}

pub fn err_service_unavailable() -> &'static str {
    tr!(errors::service_unavailable)
}

pub fn err_authorization_failed() -> &'static str {
    tr!(errors::authorization_failed)
}

pub fn err_qr_create_failed() -> &'static str {
    tr!(errors::qr_create_failed)
}

pub fn err_qr_expired() -> &'static str {
    tr!(errors::qr_expired)
}

pub fn err_qr_cancelled() -> &'static str {
    tr!(errors::qr_cancelled)
}

pub fn err_qr_verification_required() -> &'static str {
    tr!(errors::qr_password_required)
}

pub fn err_device_offline() -> &'static str {
    tr!(errors::device_offline)
}

pub fn err_unsupported_device() -> &'static str {
    tr!(errors::unsupported)
}

pub fn err_permission_denied() -> &'static str {
    tr!(errors::permission_denied)
}

pub fn err_service_disabled() -> &'static str {
    tr!(errors::enable_service)
}

pub fn err_transfer_rejected() -> &'static str {
    tr!(errors::transfer_was_declined_by_the_peer)
}

pub fn err_timeout() -> &'static str {
    tr!(errors::operation_timed_out_please_try_again)
}

pub fn err_cancelled() -> &'static str {
    tr!(errors::operation_cancelled)
}

pub fn err_invalid_input() -> &'static str {
    tr!(errors::invalid_input)
}

pub fn err_file_already_exists() -> &'static str {
    tr!(errors::target_exists)
}

pub fn err_macbook_credentials_missing() -> &'static str {
    tr!(errors::macbook_certificate_missing)
}

pub fn err_identity_precondition_failed() -> &'static str {
    tr!(errors::identity_requirements)
}

pub fn err_remote_file_connect_failed_default() -> &'static str {
    tr!(errors::remote_file_connect)
}

pub fn err_internal_code(code: &str) -> &'static str {
    match code {
        "lan_receiver_enrolment_failed" => tr!(errors::lan_setup),
        "lan_receiver_update_failed" => tr!(errors::lan_change),
        "lan_receiver_stopping" => tr!(errors::lan_stopping),
        "other_pc_enrolment_failed" => tr!(errors::other_pc_certificate),
        "macbook_enrolment_failed" => tr!(errors::request_failed),
        "join_code_unavailable" => tr!(errors::macbook_unavailable),
        "macbook_switch_failed" => tr!(errors::macbook_profile),
        "identity_switch_failed" => tr!(errors::pc_profile),
        "cloud_peer_unavailable" => tr!(errors::cloud_peer_required),
        "remote_file_rename_failed" => tr!(errors::remote_file_requirements),
        _ => tr!(errors::operation_failed),
    }
}

/// 快照与手动连接错误共用同一条固定提示，显示时再按界面语言翻译。
pub(crate) const REMOTE_FILE_UNREGISTERED: &str =
    "手机未注册跨设备文件服务（15021）。请检查「跨设备文件」设置或改用小米互传";
/// 手机端 `onInitResult` 返回 522（`ERR_SERVER_INIT_FAIL`），SMB 服务未就绪但索引通道仍可用。
pub(crate) const REMOTE_FILE_SMB_INIT_FAILED: &str =
    "手机端 SMB 文件服务未就绪（522），已切换为只读目录索引，暂无法读写或挂载";
/// 手机端 `onInitResult` 返回其他非 0 状态码，SMB 服务未就绪但索引通道仍可用。
pub(crate) const REMOTE_FILE_SMB_UNAVAILABLE: &str =
    "手机端 SMB 文件服务未就绪，已切换为只读目录索引，暂无法读写或挂载";

/// 将已知远程文件错误提示按当前语言映射；未命中已知模板时原样返回。
pub fn localize_remote_file_hint(raw: &str) -> String {
    match raw {
        REMOTE_FILE_UNREGISTERED => tr!(errors::remote_file_unregistered)
        .to_owned(),
        REMOTE_FILE_SMB_INIT_FAILED => tr!(errors::remote_file_smb_init_failed)
        .to_owned(),
        REMOTE_FILE_SMB_UNAVAILABLE => tr!(errors::remote_file_smb_unavailable)
        .to_owned(),
        "尚未与手机建立局域网连接，请确认两台设备在同一网络" => tr!(errors::remote_file_offline)
        .to_owned(),
        "手机文件服务响应超时，请检查网络和手机互联设置后重试" => tr!(errors::remote_file_timeout)
        .to_owned(),
        "手机未允许文件访问，请检查手机互联权限后重试" => tr!(errors::remote_file_denied)
        .to_owned(),
        "请在手机上确认文件访问请求" => tr!(errors::confirm_remote_access)
        .to_owned(),
        "手机文件服务连接已断开，请重新连接" => tr!(errors::remote_disconnected)
        .to_owned(),
        "无法连接手机文件服务，请检查网络和手机互联设置后重试" => tr!(errors::remote_file_unavailable)
        .to_owned(),
        "手机当前不支持远程文件通道" => tr!(errors::remote_unsupported)
        .to_owned(),
        other => other.to_owned(),
    }
}
