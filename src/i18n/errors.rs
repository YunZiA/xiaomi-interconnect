//! 面向用户的错误提示与远程文件连接状态提示文案。

use super::tr;

pub fn err_not_logged_in() -> &'static str {
    tr("请重新登录小米账号", "Please sign in to your Xiaomi Account again")
}

pub fn err_invalid_credentials() -> &'static str {
    tr(
        "账号或密码不正确，请检查后重试",
        "Incorrect account or password. Please check and try again.",
    )
}

pub fn err_captcha_required() -> &'static str {
    tr(
        "登录触发图形验证码，请稍后重试或先在网页端确认",
        "CAPTCHA verification required. Try again later or verify on the web first.",
    )
}

pub fn err_rate_limited() -> &'static str {
    tr("尝试过于频繁，请稍后再试", "Too many attempts. Please try again later.")
}

pub fn err_no_verify_channel() -> &'static str {
    tr(
        "该账号未开启可用的短信或邮箱二次验证",
        "No SMS or email verification channel is enabled for this account.",
    )
}

pub fn err_send_code_failed() -> &'static str {
    tr(
        "验证码发送失败，请稍后重试",
        "Failed to send verification code. Please try again later.",
    )
}

pub fn err_invalid_verification_code() -> &'static str {
    tr(
        "验证码错误或已过期，请核对后重试",
        "Invalid or expired verification code. Please check and try again.",
    )
}

pub fn err_network_unavailable() -> &'static str {
    tr(
        "无法连接小米账号服务，请检查网络后重试",
        "Unable to reach Xiaomi Account service. Check your network and try again.",
    )
}

pub fn err_service_unavailable() -> &'static str {
    tr(
        "小米账号服务暂不可用，请稍后重试",
        "Xiaomi Account service is temporarily unavailable. Please try again later.",
    )
}

pub fn err_authorization_failed() -> &'static str {
    tr(
        "未能完成小米账号授权，请稍后重试",
        "Failed to complete Xiaomi Account authorization. Please try again later.",
    )
}

pub fn err_qr_create_failed() -> &'static str {
    tr(
        "二维码获取失败，请检查网络后重试",
        "Failed to load QR code. Check your network and try again.",
    )
}

pub fn err_qr_expired() -> &'static str {
    tr("二维码已失效，请刷新后重试", "QR code expired. Refresh and try again.")
}

pub fn err_qr_cancelled() -> &'static str {
    tr(
        "已在手机端取消扫码登录，请重新扫码",
        "QR sign-in was cancelled on your phone. Scan again to continue.",
    )
}

pub fn err_qr_verification_required() -> &'static str {
    tr(
        "当前账号需完成安全验证，请使用密码登录",
        "Security verification is required for this account. Please sign in with your password.",
    )
}

pub fn err_device_offline() -> &'static str {
    tr(
        "设备离线，请检查连接后重试",
        "Device is offline. Check the connection and try again.",
    )
}

pub fn err_unsupported_device() -> &'static str {
    tr("该设备不支持此功能", "This device does not support this feature.")
}

pub fn err_permission_denied() -> &'static str {
    tr(
        "没有操作权限，请检查授权",
        "Permission denied. Please check authorization.",
    )
}

pub fn err_service_disabled() -> &'static str {
    tr(
        "请在设置的设备互联中开启对应服务",
        "Enable the corresponding service in Settings > Interconnect.",
    )
}

pub fn err_transfer_rejected() -> &'static str {
    tr("对端已拒绝接收", "Transfer was declined by the peer.")
}

pub fn err_timeout() -> &'static str {
    tr("操作超时，请重试", "Operation timed out. Please try again.")
}

pub fn err_cancelled() -> &'static str {
    tr("操作已取消", "Operation cancelled.")
}

pub fn err_invalid_input() -> &'static str {
    tr(
        "请检查输入内容或所选设备",
        "Please check your input or selected device.",
    )
}

pub fn err_file_already_exists() -> &'static str {
    tr(
        "目标已存在，请换一个名称",
        "Destination already exists. Choose another name.",
    )
}

pub fn err_macbook_credentials_missing() -> &'static str {
    tr(
        "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换",
        "No MacBook standalone certificate yet. Request one below before switching.",
    )
}

pub fn err_identity_precondition_failed() -> &'static str {
    tr(
        "当前设备身份前置条件未满足，请检查账号登录状态与证书档案",
        "Device identity preconditions are not met. Check sign-in status and certificate profile.",
    )
}

pub fn err_remote_file_connect_failed_default() -> &'static str {
    tr(
        "无法连接手机远程文件服务，请确认设备在同一局域网后重试",
        "Unable to connect to phone file service. Ensure both devices are on the same LAN and try again.",
    )
}

pub fn err_internal_code(code: &str) -> &'static str {
    match code {
        "lan_receiver_enrolment_failed" => tr(
            "未能完成局域网接收配置，请检查账号、网络和证书状态",
            "LAN receiver setup failed. Check your account, network, and certificate.",
        ),
        "lan_receiver_update_failed" => tr(
            "无法更改局域网接收，请检查当前账号和接收档案",
            "Could not update LAN receiving. Check your account and receiver profile.",
        ),
        "lan_receiver_stopping" => tr(
            "局域网接收端仍在停止，请稍后重试",
            "The LAN receiver is still stopping. Please try again shortly.",
        ),
        "other_pc_enrolment_failed" => tr(
            "无法申请其他电脑证书，请检查账号、网络和已有档案。已有证书不会被覆盖",
            "Could not enrol Other PC. Check the account, network and existing profile. Existing certificates were not overwritten.",
        ),
        "macbook_enrolment_failed" => tr(
            "无法完成申请，请检查账号、网络和独立档案状态。已有证书不会被覆盖",
            "Enrolment failed. Check your account, network, and standalone profile. Existing certificates were not overwritten.",
        ),
        "join_code_unavailable" => tr(
            "请确认 MacBook 身份已就绪、跨设备流转已开启，并连接局域网",
            "Ensure MacBook identity is ready, Cross-Device Flow is enabled, and LAN is connected.",
        ),
        "macbook_switch_failed" => tr(
            "请检查当前账号的 MacBook 独立档案、证书和 WLAN 监听状态。未申请新证书",
            "Check your MacBook standalone profile, certificate, and WLAN listener. No new certificate was requested.",
        ),
        "identity_switch_failed" => tr(
            "请检查当前账号的电脑档案、证书和互联服务状态",
            "Check your PC profile, certificate, and interconnect service status.",
        ),
        "cloud_peer_unavailable" => tr(
            "请确认已通过同账号认证、手机已开启查找设备，且云设备未关联其他设备",
            "Ensure the same account is signed in, Find Device is enabled on the phone, and it is not linked elsewhere.",
        ),
        "remote_file_rename_failed" => tr(
            "请确认手机文件服务已连接，且原文件存在、目标名称可用",
            "Ensure phone file service is connected, the source exists, and the new name is valid.",
        ),
        _ => tr(
            "操作失败，请重试或查看诊断日志",
            "Operation failed. Try again or check diagnostic logs.",
        ),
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
        REMOTE_FILE_UNREGISTERED => tr(
            REMOTE_FILE_UNREGISTERED,
            "The phone hasn't registered its file service (15021). Check Cross-device files or use Mi Share.",
        )
        .to_owned(),
        REMOTE_FILE_SMB_INIT_FAILED => tr(
            REMOTE_FILE_SMB_INIT_FAILED,
            "Phone SMB file service is unavailable (522). Showing read-only file index; direct read/write and mounting are unavailable.",
        )
        .to_owned(),
        REMOTE_FILE_SMB_UNAVAILABLE => tr(
            REMOTE_FILE_SMB_UNAVAILABLE,
            "Phone SMB file service is unavailable. Showing read-only file index; direct read/write and mounting are unavailable.",
        )
        .to_owned(),
        "尚未与手机建立局域网连接，请确认两台设备在同一网络" => tr(
            "尚未与手机建立局域网连接，请确认两台设备在同一网络",
            "No LAN connection to phone. Ensure both devices are on the same network.",
        )
        .to_owned(),
        "手机文件服务响应超时，请检查网络和手机互联设置后重试" => tr(
            "手机文件服务响应超时，请检查网络和手机互联设置后重试",
            "Phone file service timed out. Check your network and interconnect settings.",
        )
        .to_owned(),
        "手机未允许文件访问，请检查手机互联权限后重试" => tr(
            "手机未允许文件访问，请检查手机互联权限后重试",
            "File access was denied by the phone. Check interconnect permissions on your phone.",
        )
        .to_owned(),
        "请在手机上确认文件访问请求" => tr(
            "请在手机上确认文件访问请求",
            "Please confirm the file access request on your phone.",
        )
        .to_owned(),
        "手机文件服务连接已断开，请重新连接" => tr(
            "手机文件服务连接已断开，请重新连接",
            "Phone file service disconnected. Please reconnect.",
        )
        .to_owned(),
        "无法连接手机文件服务，请检查网络和手机互联设置后重试" => tr(
            "无法连接手机文件服务，请检查网络和手机互联设置后重试",
            "Unable to connect to phone file service. Check your network and interconnect settings.",
        )
        .to_owned(),
        "手机当前不支持远程文件通道" => tr(
            "手机当前不支持远程文件通道",
            "Remote file access is not supported on this phone.",
        )
        .to_owned(),
        other => other.to_owned(),
    }
}
