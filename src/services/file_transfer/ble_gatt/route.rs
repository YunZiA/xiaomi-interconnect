//! GATT 协商的最终文件通道和回退边界。协商走蓝牙时，文件正文仍可能走直连。

use super::super::engine::MishareBusinessPhaseError;
use crate::host::logging::{FallbackRoute, Reason, Timer};
use interconnect_core::sdk::{SdkError, SdkErrorCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GattTransfer {
    Bluetooth,
    Direct,
    Hosted,
}

impl GattTransfer {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Bluetooth => "蓝牙",
            Self::Direct => "Wi-Fi 直连",
            Self::Hosted => "并发直连 (STA + GO)",
        }
    }

    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Bluetooth => "continuity_ble_gatt",
            Self::Direct | Self::Hosted => "continuity_p2p_kcp",
        }
    }
}

/// 只标记协商阶段已确认的角色不兼容、直连不可用或本地建组失败。
#[derive(Debug)]
pub(crate) struct DirectUnavailable;

impl std::fmt::Display for DirectUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("当前无法建立 Wi-Fi 直连")
    }
}

impl std::error::Error for DirectUnavailable {}

/// 已有 WLAN 备选时把错误交还选路层。MacBook 在拨号前已请求收件，禁止再次提交。
pub(super) fn after_dial_failure(error: anyhow::Error, allow_ble: bool) -> anyhow::Result<()> {
    if !allow_ble || error.is::<MishareBusinessPhaseError>() {
        return Err(error);
    }
    let error = SdkError::from(error);
    if matches!(error.code(), SdkErrorCode::AuthenticationFailed | SdkErrorCode::Cancelled | SdkErrorCode::Disconnected) {
        return Err(error.into_cause());
    }
    Timer::fallback(FallbackRoute::P2pToBle, Reason::Unavailable);
    tracing::warn!(code = error.code().as_str(), "互传直连在文件请求前不可用，继续蓝牙传输");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::wifi_p2p::{P2pJoinError, P2pJoinResult};

    #[test]
    fn bluetooth_cannot_take_over_after_approval_or_authentication_failure() {
        let unavailable = || anyhow::Error::new(DirectUnavailable);
        assert!(after_dial_failure(unavailable(), true).is_ok());
        assert!(after_dial_failure(unavailable(), false).is_err());
        assert!(after_dial_failure(unavailable().context(MishareBusinessPhaseError), true).is_err());
        for result in [P2pJoinResult::AuthFailed, P2pJoinResult::Aborted] {
            assert!(after_dial_failure(P2pJoinError::new(result, "测试入组失败").into(), true).is_err());
        }
    }
}
