//! 应用通过现有服务表决定可接入服务，线路字段验证由 SDK 统一执行。

pub(super) use interconnect_core::sdk::protocol::session::route_validation::{
    decode_request, validate_quick_credential, RouteValidationError,
};

pub(super) fn validate_request(
    request: &crate::continuity::wire::netbus_frame::LogiConnRequestFrame,
    require_lan: bool,
) -> Result<(), RouteValidationError> {
    interconnect_core::sdk::protocol::session::route_validation::validate_request(
        request,
        require_lan,
        |name| crate::continuity::netbus::service::supported_logical_service(name).is_some(),
    )
}
