//! 双向 WLAN 逻辑路由的共享验证器。方向适配器保留各自的误差分类及介质策略。

use crate::{
    wire::{
        netbus_frame::{
            decode_logi_conn_inner_frame, logi_conn_inner_frame, ConfirmInfoFrame,
            LogiConnRequestFrame, LogiConnUpgradeFrame,
        },
        sync_frame::{
            validate_credential_feature_bytes, TrustedGroupInfoFrame, SAME_ACCOUNT_TRUSTED_TYPE,
        },
    },
};
use prost::Message;

#[derive(Debug, Clone, Copy)]
pub enum RouteValidationError {
    Decode,
    Mismatch,
}

pub fn decode_request(
    bytes: &[u8],
) -> Result<(LogiConnRequestFrame, Option<LogiConnUpgradeFrame>), RouteValidationError> {
    if let Ok(inner) = decode_logi_conn_inner_frame(bytes) {
        let Some(logi_conn_inner_frame::Frame::Request(request)) = inner.frame else {
            return Err(RouteValidationError::Decode);
        };
        return Ok((request, inner.upgrade));
    }
    // 旧线路也会直接携带 Request 正文。
    let request = LogiConnRequestFrame::decode(bytes).map_err(|_| RouteValidationError::Decode)?;
    Ok((request, None))
}

/// `00150323` (`MessageCenter`) 同账号线路允许接收的信任等级集合（`SyncInfo` 可额外允许 `0`）。
pub fn is_accepted_message_center_trust_level(trust_level: u32, allow_zero: bool) -> bool {
    (allow_zero && trust_level == 0) || matches!(trust_level, 0x10 | 0x20 | 0x28 | 0x30)
}

/// `00150323` (`MessageCenter`) 线路允许接收的超时档位（毫秒）。
pub fn is_accepted_message_center_timeout(timeout: u32) -> bool {
    matches!(timeout, 0 | 5_000 | 10_000 | 15_000 | 20_000 | 30_000)
}

/// 校验 `00150323` 根线路 `SyncInfo` 与已认证 `Request` 参数一致（任一侧为 `0` 时跳过该项字面相等要求）。
pub fn message_center_sync_matches_request(
    sync_timeout: u32,
    sync_trust: u32,
    request: &LogiConnRequestFrame,
) -> bool {
    request.service_name == super::constants::MESSAGE_CENTER_SYNC_SERVICE
        && (sync_timeout == 0 || request.timeout == 0 || request.timeout == sync_timeout)
        && (sync_trust == 0 || request.trust_level == sync_trust)
}

/// 校验 `00150323` 请求私有数据：允许空载荷（master）或零值 `ConfirmInfoFrame`（兼容省略字段/乱序，拒绝未知 tag）。
pub fn validate_message_center_confirm_info(
    private_data: &[u8],
) -> Result<(), RouteValidationError> {
    if private_data.is_empty() {
        return Ok(());
    }
    let confirm =
        ConfirmInfoFrame::decode(private_data).map_err(|_| RouteValidationError::Decode)?;
    if confirm.field1_unknown.unwrap_or(0) != 0
        || confirm.field2_unknown.unwrap_or(0) != 0
        || confirm.encoded_len() != private_data.len()
    {
        return Err(RouteValidationError::Mismatch);
    }
    Ok(())
}

pub fn validate_request(
    request: &LogiConnRequestFrame,
    require_lan: bool,
    service_allowed: impl Fn(&str) -> bool,
) -> Result<(), RouteValidationError> {
    if !service_allowed(&request.service_name) {
        return Err(RouteValidationError::Mismatch);
    }
    if request.service_name != super::constants::MESSAGE_CENTER_SYNC_SERVICE {
        return Ok(());
    }
    if !is_accepted_message_center_trust_level(request.trust_level, false)
        || !is_accepted_message_center_timeout(request.timeout)
        || (require_lan && request.request_conn_type != 0x80)
        || !request.field7_enabled
        || !request.options.is_empty()
    {
        return Err(RouteValidationError::Mismatch);
    }
    validate_message_center_confirm_info(&request.private_data)?;
    Ok(())
}

pub fn validate_quick_credential(
    bytes: &[u8],
    require_canonical: bool,
) -> Result<(), RouteValidationError> {
    if validate_credential_feature_bytes(bytes).is_ok() {
        return Ok(());
    }
    let credential =
        TrustedGroupInfoFrame::decode(bytes).map_err(|_| RouteValidationError::Decode)?;
    if credential.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE == 0
        || credential.same_account_credential.is_empty()
    {
        return Err(RouteValidationError::Mismatch);
    }
    if require_canonical
        && validate_credential_feature_bytes(&credential.same_account_credential).is_err()
        && credential.encode_to_vec() != bytes
    {
        return Err(RouteValidationError::Mismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_validation_preserves_direction_specific_medium_policy() {
        let mut request = LogiConnRequestFrame {
            service_name: "00150323".into(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 32,
            field7_enabled: true,
            ..Default::default()
        };
        assert!(validate_request(&request, false, |name| name == "00150323").is_ok());
        assert!(matches!(
            validate_request(&request, true, |name| name == "00150323"),
            Err(RouteValidationError::Mismatch)
        ));
        request.request_conn_type = 128;
        assert!(validate_request(&request, true, |name| name == "00150323").is_ok());
        request.further_confirm = true;
        assert!(validate_request(&request, false, |name| name == "00150323").is_ok());

        for trust in [0x10, 0x20, 0x28, 0x30] {
            request.trust_level = trust;
            assert!(validate_request(&request, false, |name| name == "00150323").is_ok());
        }
        request.trust_level = 0x18;
        assert!(matches!(
            validate_request(&request, false, |name| name == "00150323"),
            Err(RouteValidationError::Mismatch)
        ));
        request.trust_level = 0x10;

        for timeout in [0, 5_000, 10_000, 15_000, 20_000, 30_000] {
            request.timeout = timeout;
            assert!(validate_request(&request, false, |name| name == "00150323").is_ok());
        }
        request.timeout = 7_500;
        assert!(matches!(
            validate_request(&request, false, |name| name == "00150323"),
            Err(RouteValidationError::Mismatch)
        ));
        request.timeout = 10_000;

        // ConfirmInfo 兼容空载荷、标准双字段、省略单字段及乱序，但拒绝非零值与未知 tag。
        for valid_confirm in [
            vec![],
            vec![0x08, 0x00, 0x10, 0x00],
            vec![0x10, 0x00, 0x08, 0x00],
            vec![0x08, 0x00],
            vec![0x10, 0x00],
        ] {
            request.private_data = valid_confirm;
            assert!(validate_request(&request, false, |name| name == "00150323").is_ok());
        }
        for invalid_confirm in [
            vec![0x08, 0x01, 0x10, 0x00],
            vec![0x08, 0x00, 0x10, 0x02],
            vec![0x1a, 0x03, b'f', b'o', b'o'],
        ] {
            request.private_data = invalid_confirm;
            assert!(validate_request(&request, false, |name| name == "00150323").is_err());
        }

        assert!(is_accepted_message_center_trust_level(0, true));
        assert!(!is_accepted_message_center_trust_level(0, false));
        let mut req15 = LogiConnRequestFrame {
            service_name: "00150323".into(),
            timeout: 15_000,
            trust_level: 0x28,
            ..Default::default()
        };
        assert!(message_center_sync_matches_request(0, 0, &req15));
        assert!(message_center_sync_matches_request(15_000, 0x28, &req15));
        assert!(!message_center_sync_matches_request(10_000, 0x28, &req15));
        req15.trust_level = 0x10;
        assert!(!message_center_sync_matches_request(15_000, 0x28, &req15));
    }
}
