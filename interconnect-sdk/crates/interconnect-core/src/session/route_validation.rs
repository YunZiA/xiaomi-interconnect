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
    if request.trust_level != super::constants::SAME_ACCOUNT_TRUST_LEVEL
        || request.timeout != super::constants::LOGICAL_SYNC_TIMEOUT_MS
        || (require_lan && request.request_conn_type != 0x80)
        || !request.field7_enabled
        || !request.options.is_empty()
        || request.further_confirm
    {
        return Err(RouteValidationError::Mismatch);
    }
    // master 的 private_data 为空；普通 slave 必须使用规范 ConfirmInfo。
    if !request.private_data.is_empty() {
        let confirm = ConfirmInfoFrame::decode(request.private_data.as_slice())
            .map_err(|_| RouteValidationError::Decode)?;
        if confirm.encode_to_vec() != request.private_data
            || confirm != ConfirmInfoFrame::generic_local_slave()
        {
            return Err(RouteValidationError::Mismatch);
        }
    }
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
        assert!(validate_request(&request, false, |name| name == "00150323").is_err());
    }
}
