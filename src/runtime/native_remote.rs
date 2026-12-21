//! 将远程文件服务的顺序开通计划绑定到当前 SDK 运行代次。
//! 不持有物理会话或直接读取线路帧；仅消费已认证路由事件和取消租约。

use crate::continuity::session::route_orchestration::RouteOrchestrator;
use crate::services::remote_file::{
    orchestrator::{is_distributed_file_control_service, is_distributed_file_data_service, RemoteFileRouteOrchestrator},
    RemoteFileService,
};
use interconnect_core::sdk::{ChannelLeaseId, ChannelSender, EngineEvent, EngineRoutes, StreamOpenHandle, protocol::peer::ShortDeviceId};
use std::{collections::HashMap, sync::Arc, time::{Duration, Instant}};

// 逻辑协商 30 秒后另有数据 Socket 协商窗口。事件有界队列遗漏时必须主动回收。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(55);
const FAILURE_EVENT_GRACE: Duration = Duration::from_millis(250);

enum Lease {
    Rpc(ChannelSender),
    Stream(StreamOpenHandle),
}

impl Lease {
    fn lease_id(&self) -> ChannelLeaseId {
        match self {
            Self::Rpc(sender) => sender.lease_id(),
            Self::Stream(stream) => stream.lease_id(),
        }
    }
    fn is_open(&self) -> bool {
        match self {
            Self::Rpc(sender) => sender.is_open(),
            Self::Stream(stream) => stream.is_open(),
        }
    }
    fn close(&self) {
        match self {
            Self::Rpc(sender) => sender.close(),
            Self::Stream(stream) => stream.close(),
        }
    }
}

struct Attempt {
    service_name: String,
    trust: u32,
    lease: Lease,
    started: Instant,
    closed_since: Option<Instant>,
    socket_open: bool,
}

struct PeerPlan {
    planner: RemoteFileRouteOrchestrator,
    attempts: HashMap<String, Attempt>,
}

pub(super) struct NativeRemotePlans {
    routes: EngineRoutes,
    service: Arc<RemoteFileService>,
    peers: HashMap<ShortDeviceId, PeerPlan>,
}

impl NativeRemotePlans {
    pub(super) fn new(routes: EngineRoutes, service: Arc<RemoteFileService>) -> Self {
        Self { routes, service, peers: HashMap::new() }
    }

    pub(super) fn start(&mut self, peer: &str) {
        let Some(identity) = self.routes.resolve_peer(peer) else {
            self.service.record_channel_error(peer, "远程文件对端尚未完成 WLAN 认证");
            return;
        };
        let key = identity.short_id;
        if self.peers.get(&key).is_some_and(|plan| {
            !plan.planner.has_terminal_error()
                && (plan.planner.has_pending_actions()
                    || plan.attempts.values().any(|attempt| !attempt.socket_open)
                    || (plan.attempts.len() == 2 && plan.attempts.values().all(|attempt| attempt.lease.is_open())))
        }) {
            return;
        }
        if let Some(plan) = self.peers.remove(&key) {
            for attempt in plan.attempts.values() { attempt.lease.close(); }
        }
        let peer = key.to_string();
        let endpoint = identity.endpoint.map(|address| address.ip().to_string()).unwrap_or_default();
        self.service.register_peer(&peer, "", &endpoint);
        self.service.mark_connecting(&peer);
        let mut planner = RemoteFileRouteOrchestrator::with_service(self.service.clone(), Default::default());
        planner.request_connect_at(&peer, Instant::now());
        self.peers.insert(key, PeerPlan { planner, attempts: HashMap::new() });
        self.tick();
    }

    pub(super) fn on_event(&mut self, event: &EngineEvent) {
        let now = Instant::now();
        match event {
            EngineEvent::LogicalChannelConfirmed { peer, service_name, trust_level, lease_id } => {
                let Some(plan) = self.peers.get_mut(&peer.short_id) else { return; };
                if plan.attempts.get(service_name).is_some_and(|attempt| attempt.trust == *trust_level && attempt.lease.lease_id() == *lease_id && attempt.lease.is_open()) {
                    plan.planner.on_route_confirmed_at(service_name, &peer.short_id.to_string(), *trust_level, now);
                }
            }
            EngineEvent::LogicalChannelFailed { peer, service_name, trust_level, status, detail, lease_id } => {
                let Some(plan) = self.peers.get_mut(&peer.short_id) else { return; };
                if plan.attempts.get(service_name).is_some_and(|attempt| attempt.trust == *trust_level && attempt.lease.lease_id() == *lease_id && !attempt.socket_open) {
                    plan.attempts.remove(service_name);
                    plan.planner.on_route_failed_at(service_name, &peer.short_id.to_string(), *trust_level, *status, detail, now);
                }
            }
            EngineEvent::ChannelOpened { peer, service_name, lease_id, .. } => {
                let Some(plan) = self.peers.get_mut(&peer.short_id) else { return; };
                let Some(attempt) = plan.attempts.get_mut(service_name).filter(|attempt| attempt.lease.lease_id() == *lease_id) else { return; };
                attempt.socket_open = true;
                // 若成功逻辑应答事件因队列满而丢失，数据通道实际开启也是更强的确认。
                plan.planner.on_route_confirmed_at(service_name, &peer.short_id.to_string(), attempt.trust, now);
            }
            EngineEvent::PeerDisconnected { peer } => {
                if let Some(plan) = self.peers.remove(&peer.short_id) {
                    for attempt in plan.attempts.values() { attempt.lease.close(); }
                    self.service.record_channel_error(&peer.short_id.to_string(), "远程文件对端连接已断开");
                }
            }
            _ => {}
        }
    }

    pub(super) fn tick(&mut self) {
        let now = Instant::now();
        if !self.routes.is_active() {
            self.peers.clear();
            return;
        }
        for (peer, plan) in &mut self.peers {
            if plan.planner.has_terminal_error() {
                for attempt in plan.attempts.values() { attempt.lease.close(); }
                plan.attempts.clear();
                continue;
            }
            let mut failed = Vec::new();
            let mut closed = Vec::new();
            for (service, attempt) in &mut plan.attempts {
                if !attempt.lease.is_open() {
                    if attempt.socket_open {
                        closed.push(service.clone());
                    } else if now.duration_since(*attempt.closed_since.get_or_insert(now)) >= FAILURE_EVENT_GRACE {
                        failed.push(service.clone());
                    }
                } else if !attempt.socket_open && now.duration_since(attempt.started) >= ATTEMPT_TIMEOUT {
                    attempt.lease.close();
                    failed.push(service.clone());
                }
            }
            for service in closed { plan.attempts.remove(&service); }
            for service in failed {
                if let Some(attempt) = plan.attempts.remove(&service) {
                    plan.planner.on_route_failed_at(&attempt.service_name, &peer.to_string(), attempt.trust, None, "远程文件通道关闭或协商超时", now);
                }
            }
            if plan.planner.has_terminal_error() {
                for attempt in plan.attempts.values() { attempt.lease.close(); }
                plan.attempts.clear();
                continue;
            }
            for action in plan.planner.take_due_actions(now) {
                let result = if is_distributed_file_control_service(&action.service_name) {
                    self.routes.open_rpc_channel(*peer, &action.service_name, None, Some(action.trust_level)).map(Lease::Rpc)
                } else if is_distributed_file_data_service(&action.service_name) {
                    self.routes.open_stream_channel_with_trust(*peer, &action.service_name, Some(action.trust_level)).map(Lease::Stream)
                } else { continue; };
                match result {
                    Ok(lease) => {
                        plan.attempts.insert(action.service_name.clone(), Attempt {
                            service_name: action.service_name,
                            trust: action.trust_level,
                            lease,
                            started: now,
                            closed_since: None,
                            socket_open: false,
                        });
                    }
                    Err(error) => plan.planner.on_route_failed_at(&action.service_name, &peer.to_string(), action.trust_level, None, &error.to_string(), now),
                }
            }
            if plan.planner.has_terminal_error() {
                for attempt in plan.attempts.values() { attempt.lease.close(); }
                plan.attempts.clear();
            }
        }
        self.peers.retain(|_, plan| !plan.planner.has_terminal_error() && (!plan.attempts.is_empty() || plan.planner.has_pending_actions()));
    }
}

impl Drop for NativeRemotePlans {
    fn drop(&mut self) {
        for plan in self.peers.values() {
            for attempt in plan.attempts.values() { attempt.lease.close(); }
        }
    }
}
