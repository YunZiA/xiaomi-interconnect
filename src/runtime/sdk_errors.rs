//! 宿主连接调度依据 SDK 稳定错误码作决策，不根据本地化诊断文本猜测失败原因。

use interconnect_core::sdk::SdkErrorCode;

/// 运行代次失效、介质不可用或队列背压时暂停本轮批量连接；其他候选可能独立可用。
pub(super) fn pause_connection_batch(code: SdkErrorCode) -> bool {
    matches!(code, SdkErrorCode::Cancelled | SdkErrorCode::Disconnected | SdkErrorCode::InvalidState | SdkErrorCode::ServiceUnavailable | SdkErrorCode::Backpressure)
}

/// 只有当前发现缺少候选地址时才允许使用已认证历史的端点；调用者仍须固定证书身份。
pub(super) fn permits_cached_endpoint(code: SdkErrorCode) -> bool {
    code == SdkErrorCode::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_errors_pause_without_trying_another_peer() {
        assert!(pause_connection_batch(SdkErrorCode::Cancelled));
        assert!(pause_connection_batch(SdkErrorCode::Backpressure));
        assert!(pause_connection_batch(SdkErrorCode::ServiceUnavailable));
        assert!(!pause_connection_batch(SdkErrorCode::NotFound));
    }

    #[test]
    fn authentication_and_lifecycle_failures_never_trigger_cached_endpoint_retry() {
        assert!(permits_cached_endpoint(SdkErrorCode::NotFound));
        for code in [SdkErrorCode::AuthenticationFailed, SdkErrorCode::InvalidArgument, SdkErrorCode::Disconnected, SdkErrorCode::Cancelled, SdkErrorCode::Backpressure] {
            assert!(!permits_cached_endpoint(code));
        }
    }
}
