//! 远程文件双通道（`DistributedFile` 控制面与 `DistributedFileServer` 数据面）的共享线路编排。
//!
//! 入站（手机连电脑）与出站（电脑连手机）两种 KCP 会话共用本模块的建连状态机，
//! 确保建连顺序严格为：先打开 `com.milink.service:DistributedFile` 唤醒手机服务端并完成逻辑确认，
//! 再打开 `com.milink.service:DistributedFileServer`。协商后的业务处理由注册表交给服务适配器。

use std::time::{Duration, Instant};

use super::{
    RemoteFileService, DISTRIBUTED_FILE_DATA_SERVICE_NAME, DISTRIBUTED_FILE_FULL_SERVICE_NAME,
};
use crate::continuity::netbus::peer::canonical_peer_key;
use crate::continuity::session::client_handlers::ClientChannelHandlers;
use crate::continuity::session::route_orchestration::{
    RouteOpenAction, RouteOrchestrator, RoutePeerContext,
};
use crate::continuity::session::shared_routes::{
    SHARED_SAME_ACCOUNT_TRUST_LEVEL, SHARED_TRUST_SHARED_LEVEL,
};

/// 手机端通道校验发现 `trust_level` 不匹配时返回的状态码。
pub(crate) const STATUS_CHANNEL_MISMATCH_TRUST_LEVEL: u32 = 52019;

use std::sync::Arc;

/// Runtime 向已认证物理会话提交的远程文件顺序开通计划标识。
pub(crate) const ROUTE_PLAN_ID: &str = "remote-file";

const CONTROL_COLD_START_RETRY_DELAY: Duration = Duration::from_millis(900);
const DATA_COLD_START_RETRY_DELAY: Duration = Duration::from_millis(700);

/// 判断服务名是否属于远程文件控制通道或数据通道。
pub(crate) fn is_distributed_file_service(service_name: &str) -> bool {
    is_distributed_file_control_service(service_name)
        || is_distributed_file_data_service(service_name)
}

/// 判断服务名是否为 `com.milink.service:DistributedFile` 控制通道。
pub(crate) fn is_distributed_file_control_service(service_name: &str) -> bool {
    service_name == DISTRIBUTED_FILE_FULL_SERVICE_NAME || service_name.ends_with(":DistributedFile")
}

/// 判断服务名是否为 `com.milink.service:DistributedFileServer` 数据通道。
pub(crate) fn is_distributed_file_data_service(service_name: &str) -> bool {
    service_name == DISTRIBUTED_FILE_DATA_SERVICE_NAME
        || service_name.ends_with(":DistributedFileServer")
}

fn open_action(service_name: &str, device_id: String, trust_level: u32) -> RouteOpenAction {
    RouteOpenAction {
        device_id,
        service_name: service_name.into(),
        trust_level,
        initial_payload: Vec::new(),
    }
}

#[derive(Debug, Clone)]
struct ScheduledRouteAction {
    due_at: Instant,
    action: RouteOpenAction,
}

/// 管理单个 KCP 物理会话上远程文件控制/数据双通道的顺序建连与有限重试。
#[derive(Default)]
pub(crate) struct RemoteFileRouteOrchestrator {
    service: Option<Arc<RemoteFileService>>,
    handlers: ClientChannelHandlers,
    pending: Vec<ScheduledRouteAction>,
    control_retries_left: u8,
    data_retries_left: u8,
    control_trust_fallback_used: bool,
    data_trust_fallback_used: bool,
    data_requested: bool,
    last_reported_error: Option<String>,
}

impl RemoteFileRouteOrchestrator {
    pub(crate) fn has_terminal_error(&self) -> bool {
        self.last_reported_error.is_some()
    }

    pub(crate) fn has_pending_actions(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn with_handlers(handlers: ClientChannelHandlers) -> Self {
        Self {
            handlers,
            ..Self::default()
        }
    }

    pub(crate) fn with_service(
        service: Arc<RemoteFileService>,
        handlers: ClientChannelHandlers,
    ) -> Self {
        Self {
            service: Some(service),
            ..Self::with_handlers(handlers)
        }
    }

    pub(crate) fn request_connect_at(&mut self, raw_device_id: impl Into<String>, now: Instant) {
        let device_id = canonical_peer_key(&raw_device_id.into());
        if device_id.is_empty() {
            return;
        }
        self.pending.clear();
        self.control_retries_left = 2;
        self.data_retries_left = 1;
        self.control_trust_fallback_used = false;
        self.data_trust_fallback_used = false;
        self.data_requested = false;
        self.last_reported_error = None;
        self.pending.push(ScheduledRouteAction {
            due_at: now,
            action: open_action(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                device_id,
                SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            ),
        });
    }

    /// 当控制通道收到 `Response(status == 0)` 进入 `AwaitingChannelOpen` 后，立刻调度打开数据通道。
    pub(crate) fn on_route_confirmed_at(
        &mut self,
        service_name: &str,
        raw_device_id: &str,
        trust_level: u32,
        now: Instant,
    ) {
        if !is_distributed_file_control_service(service_name) || self.data_requested {
            return;
        }
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        self.data_requested = true;
        self.pending.push(ScheduledRouteAction {
            due_at: now,
            action: open_action(DISTRIBUTED_FILE_DATA_SERVICE_NAME, device_id, trust_level),
        });
    }

    /// 处理控制或数据子路由失败：按需回退 `TRUST_SHARED (0x28)`、冷启动重试，或在重试耗尽时写入错误。
    pub(crate) fn on_route_failed_at(
        &mut self,
        service_name: &str,
        raw_device_id: &str,
        trust_level: u32,
        status: Option<u32>,
        reason: &str,
        now: Instant,
    ) {
        if !is_distributed_file_service(service_name) {
            return;
        }
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        let is_control = is_distributed_file_control_service(service_name);

        // 52019 表示对端期待 TRUST_SHARED (0x28)，立即切换一次信任级别重试。
        if status == Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL)
            && trust_level == SHARED_SAME_ACCOUNT_TRUST_LEVEL
        {
            let fallback_flag = if is_control {
                &mut self.control_trust_fallback_used
            } else {
                &mut self.data_trust_fallback_used
            };
            if !*fallback_flag {
                *fallback_flag = true;
                let service = if is_control {
                    DISTRIBUTED_FILE_FULL_SERVICE_NAME
                } else {
                    DISTRIBUTED_FILE_DATA_SERVICE_NAME
                };
                let action = open_action(service, device_id.clone(), SHARED_TRUST_SHARED_LEVEL);
                tracing::info!(
                    %device_id,
                    svc = %service_name,
                    "手机返回 status=52019 (trust_level mismatch)，自动切换 TRUST_SHARED (0x28) 重试"
                );
                self.pending.push(ScheduledRouteAction {
                    due_at: now,
                    action,
                });
                return;
            }
        }

        if is_control && self.control_retries_left > 0 {
            self.control_retries_left -= 1;
            tracing::info!(
                %device_id,
                svc = %service_name,
                ?status,
                %reason,
                retries_left = self.control_retries_left,
                "DistributedFile 控制通道打开失败，等待手机端服务拉起后重试"
            );
            self.pending.push(ScheduledRouteAction {
                due_at: now + CONTROL_COLD_START_RETRY_DELAY,
                action: open_action(DISTRIBUTED_FILE_FULL_SERVICE_NAME, device_id, trust_level),
            });
            return;
        }

        if !is_control && self.data_retries_left > 0 {
            self.data_retries_left -= 1;
            tracing::info!(
                %device_id,
                svc = %service_name,
                ?status,
                %reason,
                retries_left = self.data_retries_left,
                "DistributedFileServer 数据通道打开失败，延迟后重试"
            );
            self.pending.push(ScheduledRouteAction {
                due_at: now + DATA_COLD_START_RETRY_DELAY,
                action: open_action(DISTRIBUTED_FILE_DATA_SERVICE_NAME, device_id, trust_level),
            });
            return;
        }

        let detail = match (status, reason.trim()) {
            (Some(code), "") => format!("手机端拒绝 {service_name} 通道连接 (status={code})"),
            (Some(code), msg) => {
                format!("手机端拒绝 {service_name} 通道连接 (status={code}, {msg})")
            }
            (None, "") => format!("{service_name} 通道建立失败"),
            (None, msg) => format!("{service_name} 通道建立失败 ({msg})"),
        };
        tracing::warn!(%device_id, svc = %service_name, ?status, %reason, "远程文件通道重试耗尽");
        self.last_reported_error = Some(detail.clone());
        if let Some(service) = &self.service {
            service.record_channel_error(&device_id, detail.clone());
        }
        self.handlers
            .report_open_error(service_name, &device_id, &detail);
    }
}

impl RouteOrchestrator for RemoteFileRouteOrchestrator {
    fn manages_service(&self, service: &str) -> bool {
        is_distributed_file_service(service)
    }

    fn observe_local_device(&mut self, local_device_id: &str) {
        if let Some(service) = &self.service {
            service.set_local_device_id(local_device_id);
        }
    }

    fn observe_peer(&mut self, peer: RoutePeerContext<'_>) {
        self.observe_local_device(peer.local_device_id);
        if let Some(service) = &self.service {
            service.register_peer(peer.peer_id, peer.peer_name, peer.endpoint);
        }
    }

    fn request_plan(&mut self, plan_id: &str, peer: RoutePeerContext<'_>) -> bool {
        if plan_id != ROUTE_PLAN_ID {
            return false;
        }
        let peer_id = peer.peer_id;
        self.observe_peer(peer);
        if let Some(service) = &self.service {
            service.mark_connecting(peer_id);
        }
        self.request_connect_at(peer_id, Instant::now());
        true
    }

    fn on_route_confirmed(&mut self, service: &str, peer: &str, trust_level: u32) {
        self.on_route_confirmed_at(service, peer, trust_level, Instant::now());
    }

    fn on_route_failed(
        &mut self,
        service: &str,
        peer: &str,
        trust_level: u32,
        status: Option<u32>,
        reason: &str,
    ) {
        self.on_route_failed_at(service, peer, trust_level, status, reason, Instant::now());
    }

    /// 取出当前时刻已到期的通道动作。
    fn take_due_actions(&mut self, now: Instant) -> Vec<RouteOpenAction> {
        let mut due = Vec::new();
        let mut remaining = Vec::new();
        for item in self.pending.drain(..) {
            if item.due_at <= now {
                due.push(item.action);
            } else {
                remaining.push(item);
            }
        }
        self.pending = remaining;
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orchestrator_opens_control_first_then_data_after_confirmation() {
        let mut orch = RemoteFileRouteOrchestrator::default();
        let t0 = Instant::now();
        orch.request_connect_at("aabbccdd", t0);
        assert_eq!(
            orch.take_due_actions(t0),
            vec![RouteOpenAction {
                device_id: "AABBCCDD".to_string(),
                service_name: DISTRIBUTED_FILE_FULL_SERVICE_NAME.into(),
                trust_level: SHARED_SAME_ACCOUNT_TRUST_LEVEL,
                initial_payload: Vec::new(),
            }]
        );

        orch.on_route_confirmed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "aabbccdd",
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            t0,
        );
        assert_eq!(
            orch.take_due_actions(t0),
            vec![RouteOpenAction {
                device_id: "AABBCCDD".to_string(),
                service_name: DISTRIBUTED_FILE_DATA_SERVICE_NAME.into(),
                trust_level: SHARED_SAME_ACCOUNT_TRUST_LEVEL,
                initial_payload: Vec::new(),
            }]
        );
    }

    #[test]
    fn registered_plan_factory_rejects_unknown_intents_and_isolates_scheduled_routes() {
        use crate::continuity::session::route_orchestration::RouteOrchestratorFactory;
        let root =
            std::env::temp_dir().join(format!("route-plan-fixture-{}", uuid::Uuid::new_v4()));
        let service = Arc::new(RemoteFileService::new("fixture-local", &root));
        let factory: RouteOrchestratorFactory = Arc::new(move || {
            Box::new(RemoteFileRouteOrchestrator::with_service(
                service.clone(),
                Default::default(),
            ))
        });
        let peer = || RoutePeerContext {
            local_device_id: "fixture-local",
            peer_id: "F1F2F3F4",
            peer_name: "fixture",
            endpoint: "127.0.0.1",
        };
        let mut first = factory();
        let mut other = factory();
        assert!(!first.request_plan("unregistered-plan", peer()));
        assert!(first.take_due_actions(Instant::now()).is_empty());
        assert!(first.request_plan(ROUTE_PLAN_ID, peer()));
        let action = first.take_due_actions(Instant::now()).pop().unwrap();
        assert_eq!(action.service_name, DISTRIBUTED_FILE_FULL_SERVICE_NAME);
        assert_eq!(action.trust_level, SHARED_SAME_ACCOUNT_TRUST_LEVEL);
        assert!(action.initial_payload.is_empty());
        assert!(other.take_due_actions(Instant::now()).is_empty());
        first.on_route_confirmed(&action.service_name, &action.device_id, action.trust_level);
        let data = first.take_due_actions(Instant::now()).pop().unwrap();
        assert_eq!(data.service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        assert_eq!(data.device_id, action.device_id);
        assert_eq!(data.trust_level, action.trust_level);
        first.on_route_confirmed(&action.service_name, &action.device_id, action.trust_level);
        assert!(first.take_due_actions(Instant::now()).is_empty());
        assert!(other.take_due_actions(Instant::now()).is_empty());
        assert!(!other.manages_service("fixture.other"));
        drop(first);
        drop(other);
        drop(factory);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn orchestrator_falls_back_to_trust_shared_on_52019_and_bounds_cold_start_retries() {
        let mut orch = RemoteFileRouteOrchestrator::default();
        let t0 = Instant::now();
        orch.request_connect_at("AABBCCDD", t0);
        let _ = orch.take_due_actions(t0);

        // 52019 触发 0x28 立即回退，不消耗冷启动重试次数。
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            0x10,
            Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL),
            "channel mismatch trust_level",
            t0,
        );
        assert_eq!(
            orch.take_due_actions(t0),
            vec![open_action(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "AABBCCDD".to_string(),
                SHARED_TRUST_SHARED_LEVEL
            )]
        );

        // 冷启动重试 1 次（900ms 延迟）。
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SHARED_LEVEL,
            Some(521),
            "service not ready",
            t0,
        );
        assert!(orch.take_due_actions(t0).is_empty());
        assert_eq!(
            orch.take_due_actions(t0 + Duration::from_millis(950)),
            vec![open_action(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "AABBCCDD".to_string(),
                SHARED_TRUST_SHARED_LEVEL
            )]
        );

        // 再重试 1 次后耗尽，第 3 次失败应记录错误而非继续排入。
        let t1 = t0 + Duration::from_secs(2);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SHARED_LEVEL,
            Some(521),
            "still rejected",
            t1,
        );
        let _ = orch.take_due_actions(t1 + Duration::from_secs(1));
        assert!(orch.last_reported_error.is_none());

        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SHARED_LEVEL,
            Some(521),
            "rejected final",
            t1 + Duration::from_secs(2),
        );
        assert!(orch
            .take_due_actions(t1 + Duration::from_secs(10))
            .is_empty());
        assert!(orch
            .last_reported_error
            .as_deref()
            .is_some_and(|e| e.contains("status=521") && e.contains("rejected final")));
    }

    #[test]
    fn data_route_has_an_independent_trust_fallback_and_one_cold_start_retry() {
        let mut orch = RemoteFileRouteOrchestrator::default();
        let peer = "F1F2F3F4";
        let now = Instant::now();
        orch.request_connect_at(peer, now);
        let _ = orch.take_due_actions(now);
        orch.on_route_confirmed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            peer,
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            now,
        );
        let _ = orch.take_due_actions(now);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_DATA_SERVICE_NAME,
            peer,
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL),
            "fixture-trust",
            now,
        );
        let fallback = orch.take_due_actions(now).pop().unwrap();
        assert_eq!(fallback.service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        assert_eq!(fallback.trust_level, SHARED_TRUST_SHARED_LEVEL);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_DATA_SERVICE_NAME,
            peer,
            SHARED_TRUST_SHARED_LEVEL,
            Some(521),
            "fixture-starting",
            now,
        );
        assert!(orch
            .take_due_actions(now + Duration::from_millis(699))
            .is_empty());
        let retry = orch
            .take_due_actions(now + Duration::from_millis(700))
            .pop()
            .unwrap();
        assert_eq!(retry.service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        assert_eq!(retry.trust_level, SHARED_TRUST_SHARED_LEVEL);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_DATA_SERVICE_NAME,
            peer,
            SHARED_TRUST_SHARED_LEVEL,
            Some(521),
            "fixture-final",
            now + Duration::from_millis(700),
        );
        assert!(orch
            .take_due_actions(now + Duration::from_secs(10))
            .is_empty());
        assert!(orch
            .last_reported_error
            .as_deref()
            .is_some_and(|error| error.contains("fixture-final")));
        assert_eq!(orch.control_retries_left, 2);
    }

    #[test]
    fn final_route_error_is_delivered_only_to_registered_instance() {
        use crate::continuity::session::client_handlers::{ClientChannel, ClientChannelHandler};
        use std::sync::{Arc, Mutex};

        struct ErrorHandler(Arc<Mutex<Vec<String>>>);
        impl ClientChannelHandler for ErrorHandler {
            fn priority(&self) -> u8 {
                1
            }
            fn accepts(&self, _: &str, _: &[u8], _: bool) -> bool {
                false
            }
            fn run(&self, _: ClientChannel<'_>) {}
            fn report_open_error(&self, service: &str, peer: &str, detail: &str) {
                assert_eq!(service, DISTRIBUTED_FILE_FULL_SERVICE_NAME);
                assert_eq!(peer, "A1B2C3D4");
                self.0.lock().unwrap().push(detail.to_string());
            }
        }

        let errors = Arc::new(Mutex::new(Vec::new()));
        let mut handlers = ClientChannelHandlers::default();
        handlers.register(ErrorHandler(errors.clone()));
        let mut orch = RemoteFileRouteOrchestrator::with_handlers(handlers);
        let mut other = RemoteFileRouteOrchestrator::default();
        let now = Instant::now();
        orch.request_connect_at("a1b2c3d4", now);
        other.request_connect_at("a1b2c3d4", now);

        for _ in 0..2 {
            orch.on_route_failed_at(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "a1b2c3d4",
                SHARED_TRUST_SHARED_LEVEL,
                None,
                "retry",
                now,
            );
        }
        assert!(errors.lock().unwrap().is_empty());

        for _ in 0..3 {
            other.on_route_failed_at(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "a1b2c3d4",
                SHARED_TRUST_SHARED_LEVEL,
                None,
                "different instance",
                now,
            );
        }
        assert!(errors.lock().unwrap().is_empty());

        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "a1b2c3d4",
            SHARED_TRUST_SHARED_LEVEL,
            None,
            "terminal",
            now,
        );
        assert_eq!(errors.lock().unwrap().len(), 1);
        assert!(errors.lock().unwrap()[0].contains("terminal"));
    }
}
