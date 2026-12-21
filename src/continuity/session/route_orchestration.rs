//! 业务按顺序请求 SDK 通道开通时产生的动作；传输层不维护业务重试策略。

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteOpenAction {
    pub(crate) device_id: String,
    pub(crate) service_name: String,
    pub(crate) trust_level: u32,
    pub(crate) initial_payload: Vec<u8>,
}
