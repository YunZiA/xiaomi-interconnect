//! 将远程文件服务的顺序开通计划绑定到当前 SDK 运行代次。
//! 不持有物理会话或直接读取线路帧；以实际租约状态推进双通道编排。

use super::Runtime;
use crate::host::device_profile::Business;
use crate::services::remote_file::{
    orchestrator::{is_distributed_file_control_service, is_distributed_file_data_service, RemoteFileRouteOrchestrator},
    RemoteFileService,
};
use interconnect_core::sdk::{
    ChannelSender, ChannelSnapshot, ChannelState, EngineRoutes, EngineSnapshot, InterconnectEngine,
    MediumKind, StreamOpenHandle, protocol::peer::ShortDeviceId,
};
use std::{collections::HashMap, sync::{Arc, Weak}, time::{Duration, Instant}};

// 逻辑协商和数据 Socket 的总期限；它只用于取消，不作为就绪依据。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(55);

enum Lease {
    Rpc(ChannelSender),
    Stream(StreamOpenHandle),
}

impl Lease {
    fn snapshot(&self) -> ChannelSnapshot {
        match self {
            Self::Rpc(sender) => sender.snapshot(),
            Self::Stream(stream) => stream.snapshot(),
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
}

struct PeerPlan {
    planner: RemoteFileRouteOrchestrator,
    attempts: HashMap<String, Attempt>,
}

/// 业务线程早于副身份启动。待办可等待认证，已开通的租约只能属于原 SDK。
#[derive(Default)]
pub(super) struct NativeRemotePlans {
    pending: HashMap<String, Instant>,
    bound: Option<(Weak<InterconnectEngine>, BoundPlans)>,
}

impl NativeRemotePlans {
    pub(super) fn has_active_work(&self) -> bool {
        !self.pending.is_empty()
            || self
                .bound
                .as_ref()
                .is_some_and(|(_, plans)| plans.has_in_flight_work())
    }

    pub(super) fn enqueue(&mut self, runtime: &Runtime, target: String) {
        if self.pending.len() >= 128 && !self.pending.contains_key(&target) {
            runtime.plugin_host.remote_file.record_channel_error(&target, "远程文件连接计划已满");
            return;
        }
        self.pending.entry(target).or_insert_with(|| Instant::now() + Duration::from_secs(45));
    }

    pub(super) fn tick(&mut self, runtime: &Runtime, primary: &EngineSnapshot) {
        if self.pending.is_empty() && self.bound.is_none() {
            return;
        }
        let engine = runtime.business_engine(Business::RemoteFile);
        if let Some((previous, plans)) = &self.bound {
            if !plans.routes.is_active()
                || !engine.as_ref().is_some_and(|e| previous.ptr_eq(&Arc::downgrade(e)))
            {
                self.bound = None;
            }
        }
        let service = &runtime.plugin_host.remote_file;
        if !self.pending.is_empty() {
            let secondary = engine.as_ref()
                .filter(|engine| !Arc::ptr_eq(engine, &runtime.engine))
                .map(|engine| engine.snapshot());
            let snapshot = engine.as_ref().map(|_| secondary.as_ref().unwrap_or(primary));
            self.pending.retain(|target, deadline| {
                let ready = snapshot.and_then(|snapshot| {
                    let peer = runtime.resolve_business_peer(Business::RemoteFile, target)?;
                    snapshot.message_center_peers.iter().any(|entry| {
                        entry.medium == MediumKind::Wlan && entry.peer.short_id == peer
                    }).then_some(peer)
                });
                if let (Some(engine), Some(peer)) = (&engine, ready) {
                    if let Some(routes) = engine.routing_handle() {
                        let (_, plans) = self.bound.get_or_insert_with(|| {
                            (Arc::downgrade(engine), BoundPlans::new(routes, service.clone()))
                        });
                        plans.start(&peer.to_string());
                        return false;
                    }
                }
                if Instant::now() >= *deadline {
                    service.record_channel_error(target, "设备未在期限内完成 WLAN 认证");
                    return false;
                }
                true
            });
        }
        if let Some((_, plans)) = &mut self.bound {
            plans.tick();
        }
    }
}

struct BoundPlans {
    routes: EngineRoutes,
    service: Arc<RemoteFileService>,
    peers: HashMap<ShortDeviceId, PeerPlan>,
}

impl BoundPlans {
    fn new(routes: EngineRoutes, service: Arc<RemoteFileService>) -> Self {
        Self { routes, service, peers: HashMap::new() }
    }

    fn has_in_flight_work(&self) -> bool {
        self.peers.values().any(|plan| {
            plan.planner.has_pending_actions()
                || plan
                    .attempts
                    .values()
                    .any(|attempt| attempt.lease.snapshot().state != ChannelState::Open)
        })
    }

    fn start(&mut self, peer: &str) {
        self.tick();
        let Some(identity) = self.routes.resolve_peer(peer) else {
            self.service.record_channel_error(peer, "远程文件对端尚未完成 WLAN 认证");
            return;
        };
        let key = identity.short_id;
        let peer = key.to_string();
        if let Some(plan) = self
            .peers
            .get(&key)
            .filter(|plan| !plan.planner.has_terminal_error())
        {
            if plan.planner.has_pending_actions()
                || plan.attempts.values().any(|attempt| !matches!(attempt.lease.snapshot().state, ChannelState::Open))
            {
                return;
            }
            if plan.attempts.len() == 2
                && plan.attempts.values().all(|attempt| attempt.lease.snapshot().state == ChannelState::Open)
            {
                // 双通道已连通但尚未拿到 SMB 凭据时，补发初始化 RPC 重新拉起手机端 MiDFS/SMB。
                if !self.service.has_active_smb(&peer) {
                    self.service.mark_connecting(&peer);
                    for pkt in self.service.build_initial_control_rpcs() {
                        self.service.enqueue_rpc(&peer, pkt);
                    }
                }
                return;
            }
        }
        if let Some(plan) = self.peers.remove(&key) {
            for attempt in plan.attempts.values() { attempt.lease.close(); }
        }
        let endpoint = identity.endpoint.map(|address| address.ip().to_string()).unwrap_or_default();
        self.service.register_peer(&peer, "", &endpoint);
        self.service.mark_connecting(&peer);
        let mut planner = RemoteFileRouteOrchestrator::with_service(self.service.clone());
        planner.request_connect_at(&peer, Instant::now());
        self.peers.insert(key, PeerPlan { planner, attempts: HashMap::new() });
        self.tick();
    }

    fn tick(&mut self) {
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
            let mut interrupted = false;
            for (service, attempt) in &plan.attempts {
                let snapshot = attempt.lease.snapshot();
                if snapshot.state.is_terminal() {
                    if snapshot.was_established { interrupted = true; }
                    else { failed.push((service.clone(), snapshot.wire_status, snapshot.detail.unwrap_or_else(|| "远程文件通道协商关闭".into()))); }
                } else if snapshot.state != ChannelState::Open && now.duration_since(attempt.started) >= ATTEMPT_TIMEOUT {
                    attempt.lease.close();
                    failed.push((service.clone(), None, "远程文件通道协商超时".into()));
                } else if matches!(snapshot.state, ChannelState::Confirmed | ChannelState::Open) {
                    plan.planner.on_route_confirmed_at(service, &peer.to_string(), attempt.trust, now);
                }
            }
            if interrupted {
                for attempt in plan.attempts.values() { attempt.lease.close(); }
                plan.attempts.clear();
                plan.planner.interrupt(&peer.to_string(), "远程文件已建立的通道断开");
                continue;
            }
            // 控制通道失败时撤销依赖它的本轮数据租约及开通计划。
            if failed.iter().any(|(service, _, _)| is_distributed_file_control_service(service)) {
                plan.attempts.retain(|service, attempt| {
                    if !is_distributed_file_data_service(service) { return true; }
                    attempt.lease.close();
                    false
                });
            }
            for (service, status, detail) in failed {
                if let Some(attempt) = plan.attempts.remove(&service) {
                    plan.planner.on_route_failed_at(&attempt.service_name, &peer.to_string(), attempt.trust, status, &detail, now);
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

impl Drop for BoundPlans {
    fn drop(&mut self) {
        for plan in self.peers.values() {
            for attempt in plan.attempts.values() { attempt.lease.close(); }
        }
    }
}
