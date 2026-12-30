//! 远程文件双通道（`DistributedFile` 控制面与 `DistributedFileServer` 数据面）的共享线路编排。
//!
//! 原生 SDK 通道租约状态驱动本模块的建连状态机，
//! 确保建连顺序严格为：先打开 `com.milink.service:DistributedFile` 唤醒手机服务端并完成逻辑确认，
//! 再打开 `com.milink.service:DistributedFileServer`。协商后的业务处理由注册表交给服务适配器。

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    RemoteFileChannelBlock, RemoteFileService, DISTRIBUTED_FILE_DATA_SERVICE_NAME,
    DISTRIBUTED_FILE_FULL_SERVICE_NAME,
};
use crate::continuity::netbus::peer::canonical_peer_key;
use crate::continuity::session::route_orchestration::RouteOpenAction;
use crate::continuity::session::shared_routes::{
    SHARED_SAME_ACCOUNT_TRUST_LEVEL, SHARED_TRUST_SAME_GROUP_LEVEL, SHARED_TRUST_SHARED_LEVEL,
};

/// 小米互联服务 Mac 4.0.5 的 micontinuity_sdk 将协议无效与服务名未注册分开编码。
const STATUS_LOGICAL_INVALID_PROTOCOL: u32 = 15014;
const STATUS_SERVICE_UNREGISTERED: u32 = 15021;
/// 手机端通道校验发现服务未注册时返回的状态码（`channel invalid service`）。
pub(crate) const STATUS_CHANNEL_INVALID_SERVICE: u32 = 52017;
/// 手机端通道校验发现 `trust_level` 不匹配时返回的状态码。
pub(crate) const STATUS_CHANNEL_MISMATCH_TRUST_LEVEL: u32 = 52019;
/// 手机端通道校验发现不支持该通道类型时返回的状态码（`channel not support`）。
pub(crate) const STATUS_CHANNEL_NOT_SUPPORTED: u32 = 52020;

/// Runtime 向已认证物理会话提交的远程文件顺序开通计划标识。
pub(crate) const ROUTE_PLAN_ID: &str = "remote-file";

const CONTROL_COLD_START_RETRY_DELAY: Duration = Duration::from_millis(900);
const DATA_COLD_START_RETRY_DELAY: Duration = Duration::from_millis(700);
/// 控制通道派发后在该阈值内被对端无状态码主动断开时，视为瞬时断开（典型 50–150ms）。
const INSTANT_PEER_DISCONNECT_THRESHOLD: Duration = Duration::from_millis(350);

/// 判断失败原因文本是否对应对端主动发起的 `Disconnect` 断开。
fn is_peer_disconnect_reason(reason: &str) -> bool {
    reason.contains("对端主动断开")
        || reason.contains("对端断开")
        || reason.contains("Disconnect")
        || reason.contains("disconnect")
        || reason.contains("PeerClosed")
}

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

/// 管理同一已认证对端的远程文件控制/数据双通道的顺序建连与有限重试。
#[derive(Default)]
pub(crate) struct RemoteFileRouteOrchestrator {
    service: Option<Arc<RemoteFileService>>,
    pending: Vec<ScheduledRouteAction>,
    control_retries_left: u8,
    data_retries_left: u8,
    control_trust_step: u8,
    data_trust_step: u8,
    data_requested: bool,
    /// 最近一次派发 `DistributedFile` 控制通道开通动作的时刻，用于识别 < 350ms 瞬时断开。
    last_open_dispatched_at: Option<Instant>,
    /// 连续命中 < 350ms 无状态码对端主动断开的次数。
    instant_peer_disconnects: u8,
    last_reported_error: Option<String>,
}

impl RemoteFileRouteOrchestrator {
    pub(crate) fn has_terminal_error(&self) -> bool {
        self.last_reported_error.is_some()
    }

    pub(crate) fn has_pending_actions(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn interrupt(&mut self, peer: &str, detail: &str) {
        self.pending.clear();
        self.last_reported_error = Some(detail.into());
        if let Some(service) = &self.service { service.record_channel_error(peer, detail); }
    }

    pub(crate) fn with_service(service: Arc<RemoteFileService>) -> Self {
        Self {
            service: Some(service),
            ..Self::default()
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
        self.control_trust_step = 0;
        self.data_trust_step = 0;
        self.data_requested = false;
        self.last_open_dispatched_at = None;
        self.instant_peer_disconnects = 0;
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
        if self.has_terminal_error()
            || !is_distributed_file_control_service(service_name)
            || self.data_requested
        {
            return;
        }
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        self.data_requested = true;
        self.instant_peer_disconnects = 0;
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
        if self.has_terminal_error() || !is_distributed_file_service(service_name) {
            return;
        }
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        let is_control = is_distributed_file_control_service(service_name);
        if is_control {
            self.data_requested = false;
            self.pending.retain(|action| !is_distributed_file_data_service(&action.action.service_name));
        }

        // 52019 表示对端期待更高信任级别，按 0x10 -> 0x28 -> 0x30 有界阶梯切换，不消耗冷启动重试次数。
        if status == Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL) {
            let trust_step = if is_control {
                &mut self.control_trust_step
            } else {
                &mut self.data_trust_step
            };
            let next_trust = if trust_level == SHARED_SAME_ACCOUNT_TRUST_LEVEL && *trust_step < 1 {
                *trust_step = 1;
                Some(SHARED_TRUST_SHARED_LEVEL)
            } else if trust_level == SHARED_TRUST_SHARED_LEVEL && *trust_step < 2 {
                *trust_step = 2;
                Some(SHARED_TRUST_SAME_GROUP_LEVEL)
            } else {
                None
            };
            if let Some(next_trust) = next_trust {
                let service = if is_control {
                    DISTRIBUTED_FILE_FULL_SERVICE_NAME
                } else {
                    DISTRIBUTED_FILE_DATA_SERVICE_NAME
                };
                let action = open_action(service, device_id.clone(), next_trust);
                tracing::info!(
                    %device_id,
                    svc = %service_name,
                    status = STATUS_CHANNEL_MISMATCH_TRUST_LEVEL,
                    next_trust,
                    "手机返回 status=52019 (trust_level mismatch)，自动阶梯切换信任级别重试"
                );
                self.pending.push(ScheduledRouteAction {
                    due_at: now,
                    action,
                });
                return;
            }
        }

        // 手机先启动控制 RPC，再注册数据监听。数据通道可能赶在注册前到达，保留一次延迟重试。
        let block = match status {
            Some(STATUS_SERVICE_UNREGISTERED) if is_control || self.data_retries_left == 0 => {
                Some(RemoteFileChannelBlock::Unregistered)
            }
            Some(
                STATUS_LOGICAL_INVALID_PROTOCOL
                | STATUS_CHANNEL_INVALID_SERVICE
                | STATUS_CHANNEL_NOT_SUPPORTED,
            ) => Some(RemoteFileChannelBlock::Unsupported),
            _ => None,
        };
        if let (Some(block), Some(code)) = (block, status) {
            let detail = match block {
                RemoteFileChannelBlock::Unregistered => {
                    format!("手机端未注册 {service_name} 服务 (status={code})")
                }
                RemoteFileChannelBlock::Unsupported => {
                    format!("手机端不支持 {service_name} 协议或通道 (status={code})")
                }
            };
            tracing::warn!(
                %device_id,
                svc = %service_name,
                status = code,
                "远程文件服务未注册或通道不受支持，暂停自动连接"
            );
            self.pending.clear();
            self.last_reported_error = Some(detail.clone());
            if let Some(service) = &self.service {
                service.record_channel_failure(&device_id, detail, Some(block));
            }
            return;
        }

        if is_control {
            let is_instant_peer_disconnect = status.is_none()
                && is_peer_disconnect_reason(reason)
                && self.last_open_dispatched_at.is_some_and(|sent_at| {
                    now.saturating_duration_since(sent_at) < INSTANT_PEER_DISCONNECT_THRESHOLD
                });
            if is_instant_peer_disconnect {
                self.instant_peer_disconnects = self.instant_peer_disconnects.saturating_add(1);
                if self.instant_peer_disconnects >= 2 {
                    tracing::warn!(
                        %device_id,
                        svc = %service_name,
                        instant_disconnects = self.instant_peer_disconnects,
                        %reason,
                        "DistributedFile 控制通道连续瞬时被对端无状态码断开，停止继续重试并收敛至冷却状态"
                    );
                    self.control_retries_left = 0;
                }
            } else {
                self.instant_peer_disconnects = 0;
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
        if let Some(code) = status {
            tracing::warn!(
                %device_id,
                svc = %service_name,
                status = code,
                %reason,
                "远程文件通道重试耗尽"
            );
        } else {
            tracing::warn!(%device_id, svc = %service_name, %reason, "远程文件通道重试耗尽");
        }
        self.last_reported_error = Some(detail.clone());
        if let Some(service) = &self.service {
            service.record_channel_error(&device_id, detail);
        }
    }

    /// 取出当前时刻已到期的通道动作。
    pub(crate) fn take_due_actions(&mut self, now: Instant) -> Vec<RouteOpenAction> {
        let mut due = Vec::new();
        let mut remaining = Vec::new();
        for item in self.pending.drain(..) {
            if item.due_at <= now {
                if is_distributed_file_control_service(&item.action.service_name) {
                    self.last_open_dispatched_at = Some(now);
                }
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
mod registration_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_control_discards_dependent_data_route_and_retry_reschedules_it() {
        let mut orch = RemoteFileRouteOrchestrator::default();
        let now = Instant::now();
        let peer = "ABCDEF01";
        orch.request_connect_at(peer, now);
        let control = orch.take_due_actions(now).pop().unwrap();
        orch.on_route_confirmed_at(&control.service_name, peer, control.trust_level, now);
        orch.on_route_failed_at(&control.service_name, peer, control.trust_level,
            Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL), "模拟协商撤销", now);
        let actions = orch.take_due_actions(now);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].service_name, DISTRIBUTED_FILE_FULL_SERVICE_NAME);
        orch.on_route_confirmed_at(&actions[0].service_name, peer, actions[0].trust_level, now);
        assert_eq!(orch.take_due_actions(now)[0].service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        orch.interrupt(peer, "模拟断连");
        assert!(orch.has_terminal_error());
        assert!(orch.take_due_actions(now + Duration::from_secs(100)).is_empty());
    }

    #[test]
    fn independent_planners_isolate_scheduled_routes_and_duplicate_confirmation() {
        let root =
            std::env::temp_dir().join(format!("route-plan-fixture-{}", uuid::Uuid::new_v4()));
        let service = Arc::new(RemoteFileService::new("fixture-local", &root));
        let mut first = RemoteFileRouteOrchestrator::with_service(service.clone());
        let mut other = RemoteFileRouteOrchestrator::with_service(service);
        let now = Instant::now();

        assert!(first.take_due_actions(now).is_empty());
        first.request_connect_at("F1F2F3F4", now);
        let action = first.take_due_actions(now).pop().unwrap();
        assert_eq!(action.service_name, DISTRIBUTED_FILE_FULL_SERVICE_NAME);
        assert_eq!(action.trust_level, SHARED_SAME_ACCOUNT_TRUST_LEVEL);
        assert!(action.initial_payload.is_empty());
        assert!(other.take_due_actions(now).is_empty());
        first.on_route_confirmed_at(&action.service_name, &action.device_id, action.trust_level, now);
        let data = first.take_due_actions(now).pop().unwrap();
        assert_eq!(data.service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        assert_eq!(data.device_id, action.device_id);
        assert_eq!(data.trust_level, action.trust_level);
        first.on_route_confirmed_at(&action.service_name, &action.device_id, action.trust_level, now);
        assert!(first.take_due_actions(now).is_empty());
        assert!(other.take_due_actions(now).is_empty());
        drop(first);
        drop(other);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn orchestrator_falls_back_to_trust_shared_on_52019_and_bounds_cold_start_retries() {
        let mut orch = RemoteFileRouteOrchestrator::default();
        let t0 = Instant::now();
        orch.request_connect_at("AABBCCDD", t0);
        let _ = orch.take_due_actions(t0);

        // 52019 依次触发 0x10 -> 0x28 -> 0x30 立即回退，均不消耗冷启动重试次数。
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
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
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SHARED_LEVEL,
            Some(STATUS_CHANNEL_MISMATCH_TRUST_LEVEL),
            "trust mismatch again",
            t0,
        );
        assert_eq!(
            orch.take_due_actions(t0),
            vec![open_action(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "AABBCCDD".to_string(),
                SHARED_TRUST_SAME_GROUP_LEVEL
            )]
        );
        assert_eq!(orch.control_retries_left, 2);

        // 冷启动重试 1 次（900ms 延迟）。
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SAME_GROUP_LEVEL,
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
                SHARED_TRUST_SAME_GROUP_LEVEL
            )]
        );

        // 再重试 1 次后耗尽，第 3 次失败应记录错误而非继续排入。
        let t1 = t0 + Duration::from_secs(2);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SAME_GROUP_LEVEL,
            Some(521),
            "still rejected",
            t1,
        );
        let _ = orch.take_due_actions(t1 + Duration::from_secs(1));
        assert!(orch.last_reported_error.is_none());

        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_TRUST_SAME_GROUP_LEVEL,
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
    fn unsupported_status_52017_52020_and_15014_fail_immediately_without_cold_start_retries() {
        for status in [
            STATUS_CHANNEL_INVALID_SERVICE,
            STATUS_CHANNEL_NOT_SUPPORTED,
            STATUS_LOGICAL_INVALID_PROTOCOL,
        ] {
            let root = std::env::temp_dir()
                .join(format!("route-unsupported-{status}-{}", uuid::Uuid::new_v4()));
            let service = Arc::new(RemoteFileService::new("fixture-local", &root));
            let mut orch = RemoteFileRouteOrchestrator::with_service(service.clone());
            let now = Instant::now();
            orch.request_connect_at("AABBCCDD", now);
            let _ = orch.take_due_actions(now);
            orch.on_route_failed_at(
                DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                "AABBCCDD",
                SHARED_SAME_ACCOUNT_TRUST_LEVEL,
                Some(status),
                "channel invalid service",
                now,
            );
            assert!(orch.has_terminal_error());
            assert!(orch.take_due_actions(now + Duration::from_secs(10)).is_empty());
            let state = service
                .device_states()
                .into_iter()
                .find(|s| s.device_id == "AABBCCDD")
                .unwrap();
            assert_eq!(
                state.channel_block,
                Some(RemoteFileChannelBlock::Unsupported)
            );
            assert_eq!(state.auth_status, "error");
            assert!(state.last_failed_at_ms.is_some());
            assert!(state.last_error.as_deref().is_some_and(|e| e.contains(&status.to_string())));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn consecutive_instant_statusless_peer_disconnects_converge_after_one_retry() {
        let root = std::env::temp_dir()
            .join(format!("route-instant-disconnect-{}", uuid::Uuid::new_v4()));
        let service = Arc::new(RemoteFileService::new("fixture-local", &root));
        service.register_peer("AABBCCDD", "MockPhone", "192.0.2.10");
        let mut orch = RemoteFileRouteOrchestrator::with_service(service.clone());

        let t0 = Instant::now();
        orch.request_connect_at("AABBCCDD", t0);
        assert_eq!(orch.take_due_actions(t0).len(), 1);

        // 第 1 次在 100ms (< 350ms) 被对端无状态码主动断开：允许 1 次冷启动重试。
        let t_fail_1 = t0 + Duration::from_millis(100);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            None,
            "对端主动断开逻辑路由 (status=0, elapsed_ms=100)",
            t_fail_1,
        );
        assert!(!orch.has_terminal_error());
        assert!(orch.take_due_actions(t_fail_1 + Duration::from_millis(899)).is_empty());

        let t_retry = t_fail_1 + CONTROL_COLD_START_RETRY_DELAY;
        assert_eq!(orch.take_due_actions(t_retry).len(), 1);

        // 第 2 次仍在 120ms (< 350ms) 被对端无状态码主动断开：立即收敛，不再消耗第 3 次重试。
        let t_fail_2 = t_retry + Duration::from_millis(120);
        orch.on_route_failed_at(
            DISTRIBUTED_FILE_FULL_SERVICE_NAME,
            "AABBCCDD",
            SHARED_SAME_ACCOUNT_TRUST_LEVEL,
            None,
            "对端主动断开逻辑路由 (status=0, elapsed_ms=120)",
            t_fail_2,
        );
        assert!(orch.has_terminal_error());
        assert!(orch.take_due_actions(t_fail_2 + Duration::from_secs(10)).is_empty());

        let state = service
            .device_states()
            .into_iter()
            .find(|s| s.device_id == "AABBCCDD")
            .unwrap();
        assert_eq!(state.auth_status, "error");
        assert_eq!(state.channel_block, None);
        assert!(state.last_failed_at_ms.is_some());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("elapsed_ms=120")));
        let _ = std::fs::remove_dir_all(root);
    }
}
