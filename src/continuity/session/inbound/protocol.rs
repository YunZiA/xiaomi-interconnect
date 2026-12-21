//! 入站互联协议适配器，共用路由验证和时钟来源。
use super::diagnostics::capture_message;
use crate::continuity::wire::netbus_frame::LogiConnRequestFrame;

pub(super) use crate::continuity::netbus::service::{
    supported_logical_service, SupportedLogicalService,
};

pub(super) use interconnect_core::sdk::protocol::session::protocol::{InitialLogicalSync, peer_initial_sync_info, current_lyra_state_version, random_nonzero_u32, random_nonzero_u8, random_u8, linux_monotonic_ms, unix_timestamp_ms};

pub(super) fn decode_authenticated_request(bytes: &[u8]) -> anyhow::Result<LogiConnRequestFrame> {
    let request = decode_authenticated_request_frame(bytes)?;
    validate_message_center_request(&request)?;
    Ok(request)
}

pub(super) fn decode_authenticated_request_frame(
    bytes: &[u8],
) -> anyhow::Result<LogiConnRequestFrame> {
    let (req, _) = decode_authenticated_request_with_upgrade(bytes)?;
    Ok(req)
}

pub(super) fn decode_authenticated_request_with_upgrade(
    bytes: &[u8],
) -> anyhow::Result<(
    LogiConnRequestFrame,
    Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
)> {
    // 私有诊断捕获仅在显式探测时启用。
    capture_message("authenticated_request_plaintext", bytes, 9_000);
    crate::continuity::session::route_validation::decode_request(bytes)
        .map_err(|_| anyhow::anyhow!("decode authenticated Xiaomi logical request private data"))
}

pub(super) fn validate_message_center_request(
    request: &LogiConnRequestFrame,
) -> anyhow::Result<()> {
    crate::continuity::session::route_validation::validate_request(request, false).map_err(|_| {
        anyhow::anyhow!("Xiaomi logical Request is not canonical or targets an unsupported service")
    })
}

pub(super) fn validate_quick_device_credential(bytes: &[u8]) -> anyhow::Result<()> {
    crate::continuity::session::route_validation::validate_quick_credential(bytes, true)
        .map_err(|_| anyhow::anyhow!("Xiaomi quick-connect credential is invalid"))
}
