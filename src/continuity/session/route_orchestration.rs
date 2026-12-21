//! 已认证物理会话的业务开通编排端口。线路层只消费到期动作并报告协商结果；
//! 服务依赖顺序、状态码兼容、重试预算及业务状态属于注册该计划的应用模块。

use std::sync::Arc;
use std::time::{Duration, Instant};

/// 未完成握手的子路由统一退租，避免长期占用物理连接上的并发名额。
pub(crate) const PENDING_SUBROUTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteOpenAction {
    pub(crate) device_id: String,
    pub(crate) service_name: String,
    pub(crate) trust_level: u32,
    pub(crate) initial_payload: Vec<u8>,
}

/// 仅从当前已认证物理会话构建；不使用发现广播或地址替代身份。
pub(crate) struct RoutePeerContext<'a> {
    pub(crate) local_device_id: &'a str,
    pub(crate) peer_id: &'a str,
    pub(crate) peer_name: &'a str,
    pub(crate) endpoint: &'a str,
}

/// 每条物理会话通过工厂创建独立编排器。默认没有注册业务开通计划。
pub(crate) trait RouteOrchestrator: Send + Sync {
    fn manages_service(&self, _service: &str) -> bool {
        false
    }
    fn observe_local_device(&mut self, _local_device_id: &str) {}
    fn observe_peer(&mut self, _peer: RoutePeerContext<'_>) {}
    fn request_plan(&mut self, _plan_id: &str, _peer: RoutePeerContext<'_>) -> bool {
        false
    }
    fn on_route_confirmed(&mut self, _service: &str, _peer: &str, _trust_level: u32) {}
    fn on_route_failed(
        &mut self,
        _service: &str,
        _peer: &str,
        _trust_level: u32,
        _status: Option<u32>,
        _reason: &str,
    ) {
    }
    fn take_due_actions(&mut self, _now: Instant) -> Vec<RouteOpenAction> {
        Vec::new()
    }
}

impl RouteOrchestrator for () {}

pub(crate) type RouteOrchestratorFactory =
    Arc<dyn Fn() -> Box<dyn RouteOrchestrator> + Send + Sync>;
