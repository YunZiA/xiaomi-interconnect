//! 已认证 WLAN 物理连接上的逻辑子路由协商。
//!
//! 线路协商只负责准入及数据 Socket 交接，不在物理连接线程调用业务 Handler。

mod inbound_auth;
mod inbound_channel;
mod p2p_upgrade;
mod route_stage;
mod socket_job;
mod subroute_auth;

pub(in crate::session) use inbound_auth::InboundAuth;
pub(crate) use inbound_channel::ProxyRpcEndpoint;
use inbound_channel::{
    flush_proxy_outbound_for_route, handle_inbound_channel_payload, parse_inbound_channel_server,
};
pub(crate) use p2p_upgrade::{WlanP2pServerUpgrade, WlanP2pUpgrade};
use p2p_upgrade::is_p2p_server_available;
pub(super) use route_stage::{is_accepted_route_request_params, is_accepted_wire_timeout};
use route_stage::{
    admit_and_respond_inbound_request, complete_route, extract_p2p_offer,
    is_benign_p2p_server_query, open_timeout, poll_local_p2p_go_routes, stage_name,
    start_accept_or_defer_job, transition_route_logical_frame, validate_inbound_request_params,
    AuthPhase, InboundRequestOutcome, LogicalTransitionOutput, Route, RouteStage,
};
pub(crate) use socket_job::RpcTransportJob;
pub use socket_job::{NegotiatedRpc, RpcSocketJob};
use socket_job::SocketJobKind;
pub(in crate::session) use subroute_auth::SubrouteAuthContext;
use subroute_auth::{latest_outbound_d2d, resolve_inbound_sync, InboundSyncResolution};

use super::{
    constants::{HEARTBEAT_INTERVAL, WIFI_LAN_MEDIUM_GROUP},
    physical::{encode_disconnect_response, encode_keepalive_request, encode_keepalive_response},
    protocol::random_nonzero_u32,
    route_validation::decode_request,
    shared_routes::{
        encode_client_subroute_open, encode_quick_reciprocal_sync_info, send_subroute_disconnect,
    },
    wlan_auth::AuthenticatedWlan,
    wlan_topic::WlanTopicSession,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::ChannelRpcClient,
    driver_api::StopToken,
    events::EngineEvent,
    host_api::HostAdapter,
    identity::{bootstrap::BootstrapPaths, cert_enrol::DeviceIdentity},
    message_center::{TopicEnvelope, TopicRegistry},
    netbus::session_registry::{PendingPluginChannel, PluginRouteGuard},
    service_contract::{
        context::{AuthenticatedTrust, ChannelDirection, CloseReason, MediumKind},
        registry::ServiceRegistry,
        ChannelLeaseId,
    },
    transport::p2p::P2pPolicy,
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_protocol_miconnect_frame},
        netbus_frame::{
            decode_miconnect_frame, decode_phys_reuse_payload, decode_phys_reuse_payload_v2,
            logi_conn_inner_frame::Frame, phys_conn_frame, LogiConnFrame, LogiConnRequestFrame,
            LogiConnSyncInfoFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const MAX_RPC_ROUTES: usize = 32;
pub(self) const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const PHYSICAL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 每条已认证物理连接独占逻辑路由表。丢弃物理连接时通知所有数据工作者关闭。
pub struct WlanRpcSession {
    root_ids: (u8, u8, u32),
    topic: WlanTopicSession,
    auth_ctx: Option<SubrouteAuthContext>,
    p2p: Option<Arc<P2pPolicy>>,
    host: Option<Arc<dyn HostAdapter>>,
    direct_root: bool,
    routes: HashMap<u32, Route>,
    route_events: Vec<EngineEvent>,
    pending_p2p_upgrades: Vec<WlanP2pUpgrade>,
    pending_p2p_server_upgrades: Vec<WlanP2pServerUpgrade>,
    next_heartbeat: Instant,
    last_activity: Instant,
}

impl WlanRpcSession {
    pub fn new(auth: &AuthenticatedWlan) -> Self {
        Self::new_inner(auth, None)
    }

    pub(crate) fn with_auth_context(
        auth: &AuthenticatedWlan,
        identity: DeviceIdentity,
        paths: BootstrapPaths,
    ) -> Self {
        Self::new_inner(auth, Some(SubrouteAuthContext { identity, paths }))
    }

    /// 注入平台 P2P 策略与宿主网卡视图，用于入站 `ServerQuery` 升级与同网 `52020` 快速回退。
    pub(crate) fn with_p2p(mut self, p2p: Arc<P2pPolicy>, host: Arc<dyn HostAdapter>) -> Self {
        self.p2p = Some(p2p);
        self.host = Some(host);
        self
    }

    fn new_inner(auth: &AuthenticatedWlan, auth_ctx: Option<SubrouteAuthContext>) -> Self {
        let now = Instant::now();
        Self {
            root_ids: auth.route_ids(),
            topic: WlanTopicSession::new(auth),
            auth_ctx,
            p2p: None,
            host: None,
            direct_root: false,
            routes: HashMap::new(),
            route_events: Vec::new(),
            pending_p2p_upgrades: Vec::new(),
            pending_p2p_server_upgrades: Vec::new(),
            next_heartbeat: now + Duration::from_secs(1),
            last_activity: now,
        }
    }

    fn peer_on_lan(&self, auth: &mut AuthenticatedWlan) -> bool {
        let interfaces = self
            .host
            .as_deref()
            .map(HostAdapter::local_interfaces)
            .unwrap_or_default();
        crate::transport::p2p::session_peer_on_local_lan(auth.transport(), &interfaces)
    }

    /// 认证入口已接受非 MessageCenter 根 Request 后，将此根线路交由相同的 Socket 协商器。
    /// 直接业务根不消费主题、其他业务请求或 Networking 状态。
    pub(crate) fn initialize_direct_root(
        &mut self,
        auth: &mut AuthenticatedWlan,
        request: LogiConnRequestFrame,
        registry: &ServiceRegistry,
    ) -> Result<Option<NegotiatedRpc>> {
        ensure!(
            !self.direct_root
                && self.routes.is_empty()
                && auth.direction() == ChannelDirection::Inbound
                && auth.root_connected()
                && !auth.is_message_center_root(),
            "直接业务根线路未通过认证或已初始化"
        );
        let spec = registry.admitted_spec(
            &request.service_name,
            AuthenticatedTrust::SameAccount,
            MediumKind::Wlan,
        )?;
        let profile = registry
            .wlan_wire_profile(&request.service_name)
            .context("直接业务根缺少线路配置")?;
        profile.wire_trust(Some(request.trust_level))?;
        ensure!(
            is_accepted_wire_timeout(request.timeout, profile.wire_timeout_ms)
                && is_accepted_route_request_params(&request, &None, &profile, true),
            "直接业务根线路参数不匹配 (service={}, conn_type={}, timeout={}, trust={}, options={})",
            request.service_name,
            request.request_conn_type,
            request.timeout,
            request.trust_level,
            request.options.len()
        );
        let wire_service_name = request.service_name.clone();
        let request_trust_level = request.trust_level;
        let request_timeout = request.timeout;
        let (local_id, peer_id, id) = auth.route_ids();
        let further_confirm = request.further_confirm;
        let p2p_upgrading = auth.direct_request_p2p_upgrading();
        let (stage, stored_request) = if p2p_upgrading {
            tracing::info!(
                service = %spec.canonical_name,
                logi_conn_id = id,
                "WLAN RPC 已应答入站直接业务根 P2P 升级请求，等待 ServerAvailable"
            );
            (
                RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request)),
                None,
            )
        } else {
            let server =
                parse_inbound_channel_server(&request.private_data, &spec.canonical_name, registry)?;
            tracing::info!(
                service = %spec.canonical_name,
                logi_conn_id = id,
                further_confirm,
                has_channel_request = server.is_some(),
                "WLAN RPC 已应答入站直接业务请求"
            );
            let next_stage = if further_confirm || server.is_some() {
                RouteStage::Handshaking(AuthPhase::AwaitingAck(server))
            } else {
                RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol)
            };
            (
                next_stage,
                (auth.reused_d2d() && further_confirm).then_some(request),
            )
        };
        let accept_p2p_upgrade_fallback =
            profile.accepts_p2p_upgrade_request(&wire_service_name);
        let mut route = Route {
            local_id,
            peer_id: Some(peer_id),
            service: spec.canonical_name,
            wire_service: wire_service_name,
            direction: ChannelDirection::Inbound,
            trust_level: request_trust_level,
            wire_timeout_ms: request_timeout,
            compatible_socket_response: false,
            accept_p2p_upgrade_fallback,
            p2p_roles: auth.direct_request_p2p_roles().to_vec(),
            keys: auth.keys().clone(),
            request: stored_request,
            used_fallback_auth: false,
            stage,
            sender: None,
            lease: None,
            alive: Arc::new(AtomicBool::new(true)),
            opened_at: Instant::now(),
        };
        let job = if p2p_upgrading || further_confirm {
            None
        } else {
            start_accept_or_defer_job(auth, &mut route, registry)?
        };
        self.direct_root = true;
        self.routes.insert(id, route);
        Ok(job)
    }

    pub(crate) fn direct_root_finished(&self) -> bool {
        self.direct_root && !self.routes.contains_key(&self.root_ids.2)
    }

    /// 本地运行代次停止时向已建立的 MessageCenter 根会话发送一次尽力而为的下线通知。
    pub(crate) fn notify_shutdown_offline(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_info: &TrustedDeviceInfoFrame,
    ) -> Result<()> {
        if self.direct_root {
            return Ok(());
        }
        self.topic.notify_shutdown_offline(auth, local_info)
    }

    pub(crate) fn take_route_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.route_events)
    }

    /// 取出已收到 `ServerAvailable`、待交由引擎启动 P2P 升级工作者的子路由列表。
    pub(crate) fn take_p2p_upgrades(&mut self) -> Vec<WlanP2pUpgrade> {
        std::mem::take(&mut self.pending_p2p_upgrades)
    }

    /// 取出已在本地建立 Autonomous GO 并下发 `ServerAvailable`、待交由引擎启动 P2P 服务端工作者的子路由列表。
    pub(crate) fn take_p2p_server_upgrades(&mut self) -> Vec<WlanP2pServerUpgrade> {
        std::mem::take(&mut self.pending_p2p_server_upgrades)
    }

    fn route_failed(
        &mut self,
        auth: &AuthenticatedWlan,
        service_name: String,
        trust_level: u32,
        status: Option<u32>,
        detail: String,
        lease_id: ChannelLeaseId,
    ) {
        lease_id.failed(status, detail.clone());
        if let Some(peer) = auth.peer_identity() {
            self.route_events.push(EngineEvent::LogicalChannelFailed {
                peer,
                service_name,
                trust_level,
                status,
                detail,
                lease_id,
            });
        }
    }

    /// 每轮消费开通请求、物理层帧与协商超时；返回可由引擎独立调度的数据任务。
    /// 无效子路由不会交付业务数据，也不会注销其他正在运行的逻辑路由。
    pub fn poll(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        requests: Vec<PendingPluginChannel>,
        stop: &StopToken,
    ) -> Result<Vec<NegotiatedRpc>> {
        self.poll_inner(
            auth,
            account_uid,
            local_info,
            registry,
            requests,
            None,
            Vec::new(),
            stop,
        )
    }

    /// 主逻辑线路已完成 MessageCenter 协商时，调用者可以取出当前代次待发送主题。
    pub fn topic_ready(&self) -> bool {
        self.topic.ready()
    }

    /// 计算下一次必须唤醒本会话处理定时任务的截止时间。
    ///
    /// 综合心跳到期、物理连接空闲超时与未完成子路由协商超时；若存在活跃代理路由或待处理本地 GO，
    /// 则夹紧至 `now + 10ms` 以维持低延迟数据/建组推进。
    pub fn next_deadline(&self, now: Instant) -> Instant {
        let mut deadline = self
            .next_heartbeat
            .min(self.last_activity + PHYSICAL_IDLE_TIMEOUT);
        for route in self.routes.values() {
            if matches!(
                route.stage,
                RouteStage::EstablishedProxy(_) | RouteStage::PreparingLocalGo(_)
            ) {
                deadline = deadline.min(now + Duration::from_millis(10));
            } else if !route.stage.is_established_data() {
                let route_timeout = if route.wire_timeout_ms > 0 {
                    OPEN_TIMEOUT.min(Duration::from_millis(u64::from(route.wire_timeout_ms)))
                } else {
                    OPEN_TIMEOUT
                };
                deadline = deadline.min(route.opened_at + route_timeout);
            }
        }
        deadline
    }

    pub(crate) fn take_networking_updates(&mut self) -> Vec<super::wlan_topic::NetworkingUpdate> {
        self.topic.take_networking_updates()
    }

    /// 与 RPC 共用唯一物理帧消费者；不启动另一条 KCP 轮询线程。
    #[allow(clippy::too_many_arguments)]
    pub fn poll_with_topics(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        requests: Vec<PendingPluginChannel>,
        topics: &TopicRegistry,
        publications: Vec<crate::sdk::ClaimedDelivery<TopicEnvelope>>,
        stop: &StopToken,
    ) -> Result<Vec<NegotiatedRpc>> {
        self.poll_inner(
            auth,
            account_uid,
            local_info,
            registry,
            requests,
            Some(topics),
            publications,
            stop,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_inner(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        requests: Vec<PendingPluginChannel>,
        topics: Option<&TopicRegistry>,
        publications: Vec<crate::sdk::ClaimedDelivery<TopicEnvelope>>,
        stop: &StopToken,
    ) -> Result<Vec<NegotiatedRpc>> {
        stop.check()?;
        ensure!(
            self.root_ids == auth.route_ids(),
            "逻辑会话与已认证物理连接不匹配"
        );
        ensure!(
            auth.peer().subject.matches_account(account_uid),
            "逻辑会话账号与已认证证书不匹配"
        );
        ensure!(
            !self.direct_root
                || (topics.is_none() && requests.is_empty() && publications.is_empty()),
            "直接业务根不能承载 MessageCenter 活动"
        );
        let now = Instant::now();
        ensure!(
            now.duration_since(self.last_activity) < PHYSICAL_IDLE_TIMEOUT,
            std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 物理连接空闲超时")
        );
        if topics.is_some() {
            self.topic.prepare(auth, local_info)?;
        }
        self.poll_local_go(auth, local_info, registry, stop)?;
        for route in self.routes.values_mut() {
            if flush_proxy_outbound_for_route(auth, route)? {
                self.last_activity = Instant::now();
            }
        }
        self.reap_expired_routes(auth, registry, now)?;

        if now >= self.next_heartbeat {
            auth.transport().send_message(&encode_keepalive_request()?)?;
            self.next_heartbeat = now + HEARTBEAT_INTERVAL;
        }

        for request in requests {
            if !request.sender.is_current() {
                continue;
            }
            let service = request.service_name.clone();
            let lease_id = request.sender.sender().lease_id();
            let trust = request
                .wire_trust
                .or_else(|| {
                    registry
                        .wlan_profile(&service)
                        .map(|profile| profile.default_wire_trust)
                })
                .unwrap_or(0x10);
            let mut pending = Some(request);
            if let Err(error) =
                self.begin_route(auth, account_uid, local_info, registry, &mut pending, stop)
            {
                self.route_failed(auth, service, trust, None, error.to_string(), lease_id);
                tracing::warn!("WLAN RPC 出站子路由未开通: {}", format!("{error:#}"));
            }
        }
        let mut jobs = Vec::new();
        for message in auth.poll_messages()? {
            stop.check()?;
            let packet = decode_trans_packet(&message)?;
            self.last_activity = Instant::now();
            if self.peer_on_lan(auth) {
                if let Some(p2p) = self.p2p.as_deref() {
                    p2p.note_lan_peer_visible();
                }
            }
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    if let Err(error) = handle_physical(auth, packet.payload) {
                        // 对端主动发送物理断开请求时，把该物理连接上所有活跃子路由标记为 PeerClosed，
                        // 与本地停机/账号切换产生的 GenerationStopped 严格区分。
                        for (_, route) in self.routes.drain() {
                            if let Some(lease) = &route.lease {
                                lease.close_with_reason(CloseReason::PeerClosed);
                            }
                        }
                        return Err(error);
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    let outer = decode_miconnect_frame(packet.payload)?;
                    for logical in outer.frame_v0.context("缺少逻辑线路外层")?.logi_conn_frames {
                        if logical.logi_conn_id == self.root_ids.2 && !self.direct_root {
                            if topics.is_some() {
                                if let Err(error) = self.topic.handle_logical(
                                    auth,
                                    &logical,
                                    self.auth_ctx.as_ref(),
                                    stop,
                                ) {
                                    tracing::warn!(
                                        code = Self::classify_topic_error_code(&error),
                                        "WLAN MessageCenter 主线路协商被拒绝: {error:#}"
                                    );
                                }
                            }
                            continue;
                        }
                        let logi_conn_id = logical.logi_conn_id;
                        let local_id = logical.local_id;
                        let remote_id = logical.remote_id;
                        let encrypted = logical.encrypt;
                        match self.handle_logical(
                            auth,
                            account_uid,
                            local_info,
                            registry,
                            logical,
                            stop,
                        ) {
                            Ok(Some(job)) => jobs.push(job),
                            Ok(None) => {}
                            Err(error) => {
                                let detail = format!("{error:#}");
                                tracing::warn!(
                                    logi_conn_id,
                                    local_id,
                                    remote_id,
                                    encrypted,
                                    error = %detail,
                                    "WLAN RPC 路由协商被拒绝"
                                );
                            }
                        }
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                    if let Some(topics) = topics {
                        match self.topic.handle_payload(
                            auth,
                            local_info,
                            topics,
                            packet.data_type,
                            packet.payload,
                            stop,
                        ) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(
                                    code = Self::classify_topic_error_code(&error),
                                    "WLAN MessageCenter 数据被拒绝: {error:#}"
                                );
                                continue;
                            }
                        }
                    }
                    match self.handle_payload(auth, registry, packet.data_type, packet.payload) {
                        Ok(Some(job)) => jobs.push(job),
                        Ok(None) => {}
                        Err(error) => {
                            let detail = format!("{error:#}");
                            tracing::warn!(
                                "WLAN RPC 端口协商被拒绝 (data_type={}): {}",
                                packet.data_type,
                                detail
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        self.poll_local_go(auth, local_info, registry, stop)?;
        if topics.is_some() && !self.topic.ready() {
            self.topic.prepare(auth, local_info)?;
        }
        for route in self.routes.values_mut() {
            if flush_proxy_outbound_for_route(auth, route)? {
                self.last_activity = Instant::now();
            }
        }
        for envelope in publications {
            if !self.topic.ready() {
                continue;
            }
            if stop.is_stopped()
                || !topics.is_some_and(|topics| topics.is_enabled(&envelope.payload().key))
            {
                continue;
            }
            if let Err(error) =
                envelope.submit_with(|envelope| self.topic.send(auth, local_info, envelope, stop))
            {
                tracing::warn!(
                    code = Self::classify_topic_error_code(&error),
                    "WLAN MessageCenter 发布结果未知: {error:#}"
                );
            }
        }
        Ok(jobs)
    }

    fn poll_local_go(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        stop: &StopToken,
    ) -> Result<()> {
        poll_local_p2p_go_routes(
            &mut self.routes,
            &mut self.route_events,
            &mut self.pending_p2p_server_upgrades,
            self.p2p.as_deref(),
            self.host.as_deref(),
            auth,
            local_info,
            registry,
            stop,
        )
    }

    fn reap_expired_routes(
        &mut self,
        auth: &mut AuthenticatedWlan,
        registry: &ServiceRegistry,
        now: Instant,
    ) -> Result<()> {
        let expired: Vec<_> = self
            .routes
            .iter()
            .filter_map(|(&id, route)| {
                // 出站子路由在尚未进入 Socket 阶段前若已在本地关闭租约，下一轮 poll 立即回收并释放路由槽位，
                // 不再等待 30 秒 OPEN_TIMEOUT 阻塞后续重开。
                let locally_closed_pending_outbound = route.direction == ChannelDirection::Outbound
                    && route.stage.is_outbound_pending()
                    && route
                        .sender
                        .as_ref()
                        .is_some_and(|sender| !sender.sender().is_open());
                let established_data = route.stage.is_established_data();
                (!route.alive.load(Ordering::Acquire)
                    || route.lease.as_ref().is_some_and(|lease| !lease.is_open())
                    || registry
                        .admitted_spec(
                            &route.service,
                            AuthenticatedTrust::SameAccount,
                            MediumKind::Wlan,
                        )
                        .is_err()
                    || locally_closed_pending_outbound
                    || (!established_data
                        && (now.duration_since(route.opened_at)
                            >= open_timeout(registry, &route.service, route.direction)
                            || route.sender.as_ref().is_some_and(|sender| !sender.is_current()))))
                .then_some(id)
            })
            .collect();
        for id in expired {
            if let Some(route) = self.routes.get(&id).filter(|route| {
                route.direction == ChannelDirection::Inbound && !route.stage.is_established_data()
            }) {
                tracing::warn!(
                    service = %route.service,
                    stage = stage_name(&route.stage),
                    logi_conn_id = id,
                    "WLAN RPC 入站协商未完成，路由超时或被撤销"
                );
            }
            if let Some(route) = self.routes.get(&id).filter(|route| {
                route.direction == ChannelDirection::Outbound
                    && route.stage.is_outbound_pending()
                    && route
                        .sender
                        .as_ref()
                        .is_some_and(|sender| !sender.sender().is_open())
            }) {
                tracing::debug!(
                    service = %route.service,
                    stage = stage_name(&route.stage),
                    logi_conn_id = id,
                    has_peer_id = route.peer_id.is_some(),
                    "WLAN RPC 未应答出站子路由已在本地关闭，立即回收"
                );
            }
            let failure = self
                .routes
                .get(&id)
                .filter(|route| {
                    route.direction == ChannelDirection::Outbound
                        && !matches!(route.stage, RouteStage::AwaitingSocket)
                        && route.sender.as_ref().is_some_and(PluginRouteGuard::is_current)
                })
                .map(|route| {
                    (
                        route.service.clone(),
                        route.trust_level,
                        route.sender.as_ref().unwrap().sender().lease_id(),
                    )
                });
            if let Some((service, trust_level, lease_id)) = failure {
                tracing::warn!(
                    %service,
                    trust_level,
                    logi_conn_id = id,
                    "WLAN RPC 出站子路由协商超时或被禁用"
                );
                self.route_failed(
                    auth,
                    service,
                    trust_level,
                    None,
                    "WLAN 逻辑路由协商超时或被禁用".into(),
                    lease_id,
                );
            }
            self.close_route(auth, id)?;
        }
        Ok(())
    }

    /// 将 WLAN MessageCenter 拒绝或发布失败归类为稳定 SDK 错误码，供脱敏诊断日志记录。
    fn classify_topic_error_code(error: &anyhow::Error) -> &'static str {
        if let Some(code) = crate::errors::SdkError::classify(error) {
            return code.as_str();
        }
        let text = format!("{error:#}");
        if text.contains("尚未开通") || text.contains("阶段不匹配") || text.contains("已关闭") {
            "invalid_state"
        } else if text.contains("认证")
            || text.contains("未加密")
            || text.contains("D2D")
            || text.contains("aead")
            || text.contains("AEAD")
        {
            "authentication_failed"
        } else if text.contains("unsupported") || text.contains("not a supported") {
            "not_supported"
        } else {
            "invalid_argument"
        }
    }

    fn local_id(&self) -> Result<u8> {
        (1..=u8::MAX)
            .find(|id| {
                *id != self.root_ids.0 && !self.routes.values().any(|route| route.local_id == *id)
            })
            .context("WLAN 逻辑路由 ID 耗尽")
    }

    fn peer_id_available(&self, peer_id: u8) -> bool {
        peer_id != self.root_ids.1
            && !self
                .routes
                .values()
                .any(|route| route.peer_id == Some(peer_id))
    }

    fn close_route(&mut self, auth: &mut AuthenticatedWlan, connection_id: u32) -> Result<()> {
        if let Some(route) = self.routes.remove(&connection_id) {
            if let Some(peer_id) = route.peer_id {
                send_subroute_disconnect(auth.transport(), route.local_id, peer_id, connection_id)?;
            }
        }
        Ok(())
    }

    fn begin_route(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        pending: &mut Option<PendingPluginChannel>,
        stop: &StopToken,
    ) -> Result<()> {
        let pending_ref = pending.as_ref().context("缺少待协商通道请求")?;
        ensure!(pending_ref.sender.is_current(), "出站发送队列已失效");
        ensure!(pending_ref.sender.mark_negotiating(), "出站发送租约已关闭");
        ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
        let spec = registry.admitted_spec(
            &pending_ref.service_name,
            AuthenticatedTrust::SameAccount,
            MediumKind::Wlan,
        )?;
        let profile = registry
            .wlan_wire_profile(&pending_ref.service_name)
            .context("缺少 WLAN 线路配置")?;
        let trust_level = profile.wire_trust(pending_ref.wire_trust)?;
        let client = ChannelRpcClient::new();
        let local_id = self.local_id()?;
        let connection_id = loop {
            let id = random_nonzero_u32();
            if id != self.root_ids.2 && !self.routes.contains_key(&id) {
                break id;
            }
        };
        let app_id = profile.app_id.as_deref().unwrap_or_else(|| {
            pending_ref
                .service_name
                .split(':')
                .next()
                .unwrap_or(&pending_ref.service_name)
        });
        let request = LogiConnRequestFrame {
            further_confirm: profile.further_confirm,
            service_name: pending_ref.service_name.clone(),
            private_data: client.connection_private_data_for_device(
                app_id,
                profile.platform_type,
                profile.proxy_conn_type,
                // 兼容身份可以单独调整可信设备分类，线路系统数据仍与认证类型一致。
                match &self.auth_ctx {
                    Some(ctx) => u16::try_from(ctx.identity.device_type),
                    None => u16::try_from(local_info.device_type),
                }
                .context("通道设备类型超出线路宽度")?,
            ),
            trust_level,
            timeout: profile.wire_timeout_ms,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let (peer_key_index, route_keys) = latest_outbound_d2d(auth, self.auth_ctx.as_ref(), stop)?;
        let outer = encode_client_subroute_open(
            local_id,
            connection_id,
            peer_key_index,
            account_uid,
            local_info,
            request.clone(),
            &route_keys,
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        let pending = pending.take().expect("待协商请求仍属于当前工作者");
        let accept_p2p_upgrade_fallback =
            profile.accepts_p2p_upgrade_request(&pending.service_name);
        self.routes.insert(
            connection_id,
            Route {
                local_id,
                peer_id: None,
                service: spec.canonical_name,
                wire_service: pending.service_name,
                direction: ChannelDirection::Outbound,
                trust_level,
                compatible_socket_response: profile.compatible_socket_response,
                accept_p2p_upgrade_fallback,
                p2p_roles: Vec::new(),
                wire_timeout_ms: profile.wire_timeout_ms,
                keys: route_keys,
                request: Some(request),
                used_fallback_auth: false,
                stage: RouteStage::Handshaking(AuthPhase::AwaitingReciprocal(client)),
                sender: Some(pending.sender),
                lease: None,
                alive: Arc::new(AtomicBool::new(true)),
                opened_at: Instant::now(),
            },
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_logical(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        logical: LogiConnFrame,
        stop: &StopToken,
    ) -> Result<Option<NegotiatedRpc>> {
        let peer_id = u8::try_from(logical.local_id)?;
        ensure!(peer_id != 0 && logical.logi_conn_id != 0, "无效逻辑路由 ID");
        let id = logical.logi_conn_id;
        ensure!(
            !self.direct_root || id == self.root_ids.2,
            "直接业务根不接受其他逻辑路由"
        );
        let inner = if let Some(existing) = self.routes.get(&id) {
            ensure!(
                logical.remote_id == u32::from(existing.local_id)
                    || (existing.stage.allows_zero_remote_id() && logical.remote_id == 0),
                "逻辑线路目的 ID 不匹配 (service={}, stage={})",
                existing.service,
                stage_name(&existing.stage)
            );
            if !existing
                .peer_id
                .map_or_else(|| self.peer_id_available(peer_id), |expected| expected == peer_id)
            {
                let control = decode_protocol_logical_frame(&logical, Some(&existing.keys)).ok();
                let frame = control.as_ref().and_then(|inner| inner.frame.as_ref());
                let status = match frame {
                    Some(Frame::Disconnect(disconnect)) => Some(disconnect.status),
                    _ => None,
                };
                bail!(
                    "逻辑线路对端 ID 不匹配 (service={}, stage={}, frame={}, status={:?}, expected={:?})",
                    existing.service,
                    stage_name(&existing.stage),
                    frame.map_or("unknown", route_stage::frame_name),
                    status,
                    existing.peer_id
                );
            }
            let route_keys = existing.keys.clone();
            let outbound_pending = existing.direction == ChannelDirection::Outbound
                && existing.stage.is_outbound_pre_response();
            let accept_p2p_upgrade_fallback = existing.accept_p2p_upgrade_fallback;
            let inner = match decode_protocol_logical_frame(&logical, Some(&route_keys)) {
                Ok(inner) => inner,
                Err(decode_err) => {
                    if !logical.encrypt && outbound_pending {
                        if let Ok(plain) = decode_protocol_logical_frame(&logical, None) {
                            if plain.upgrade.is_none()
                                && matches!(plain.frame, Some(Frame::Response(ref resp)) if resp.status != 0)
                            {
                                plain
                            } else {
                                // 明文 Response(status == 0) 等降级帧立即失败并回收路由，不悬空等待 30s 超时。
                                let route = self.routes.remove(&id).expect("已检查路由存在");
                                if let Some(lease_id) =
                                    route.sender.as_ref().map(|sender| sender.sender().lease_id())
                                {
                                    self.route_failed(
                                        auth,
                                        route.service.clone(),
                                        route.trust_level,
                                        None,
                                        decode_err.to_string(),
                                        lease_id,
                                    );
                                }
                                return Err(decode_err);
                            }
                        } else {
                            return Err(decode_err);
                        }
                    } else {
                        return Err(decode_err);
                    }
                }
            };
            if inner.upgrade.is_some() {
                let allowed = (accept_p2p_upgrade_fallback
                    && is_benign_p2p_server_query(&inner.upgrade))
                    || (existing.stage.awaits_p2p_server_available()
                        && is_p2p_server_available(&inner.upgrade));
                ensure!(allowed, "WLAN RPC 路由不得隐式切换介质");
            }
            inner
        } else {
            let inner = decode_protocol_logical_frame(&logical, Some(auth.keys()))?;
            if inner.upgrade.is_some() {
                let allow_upgrade_fallback = if let Some(Frame::SyncInfo(sync)) = &inner.frame {
                    registry
                        .wlan_wire_profile(&sync.service_name)
                        .is_some_and(|profile| {
                            profile.accepts_p2p_upgrade_request(&sync.service_name)
                        })
                } else {
                    false
                };
                ensure!(
                    allow_upgrade_fallback && is_benign_p2p_server_query(&inner.upgrade),
                    "WLAN RPC 路由不得隐式切换介质"
                );
            }
            if matches!(inner.frame, Some(Frame::Disconnect(_)))
                || (logical.remote_id != 0 && matches!(inner.frame, Some(Frame::ResponseAck(_))))
            {
                // 忽略已移除（例如已回复 52020 拒绝）或协商超时路由的迟到断开帧与确认帧，避免触发误报冲突。
                return Ok(None);
            }
            ensure!(
                logical.remote_id == 0 && self.peer_id_available(peer_id),
                "新建逻辑线路 ID 冲突"
            );
            ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
            let Some(Frame::SyncInfo(sync)) = inner.frame else {
                bail!("新建路由缺少 SyncInfo");
            };
            return self.accept_route(
                auth,
                account_uid,
                local_info,
                registry,
                peer_id,
                id,
                sync,
                stop,
            );
        };

        if inner.frame.is_none() && inner.upgrade.is_some() {
            if is_p2p_server_available(&inner.upgrade) {
                ensure!(logical.encrypt, "拒绝未加密的 P2P ServerAvailable 升级帧");
                let mut route = self.routes.remove(&id).expect("已检查路由存在");
                let RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request)) =
                    std::mem::replace(&mut route.stage, RouteStage::AwaitingSocket)
                else {
                    bail!("WLAN RPC 路由未处于等待 P2P ServerAvailable 阶段");
                };
                let (config, role_pair_type) = extract_p2p_offer(inner.upgrade)?;
                anyhow::ensure!(
                    route.p2p_roles.contains(&role_pair_type),
                    "ServerAvailable 选择了未协商的 Wi-Fi 直连角色 {role_pair_type}"
                );
                tracing::info!(
                    service = %route.service,
                    wire_service = %route.wire_service,
                    logi_conn_id = id,
                    "WLAN RPC 收到独立加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                );
                self.pending_p2p_upgrades.push(WlanP2pUpgrade {
                    peer_on_lan: self.peer_on_lan(auth),
                    p2p_required_on_lan: registry
                        .wlan_profile(&route.service)
                        .is_some_and(|profile| profile.requires_p2p_on_lan(&route.wire_service)),
                    service_name: route.service.clone(),
                    wire_service: route.wire_service.clone(),
                    local_id: route.local_id,
                    peer_id,
                    logi_conn_id: id,
                    keys: route.keys.clone(),
                    request,
                    config,
                    role_pair_type,
                });
                return Ok(None);
            }
            // 对端在已允许降级的路由上单独补发 P2P ServerQuery 时保持 WLAN 通道不断开。
            return Ok(None);
        }

        let mut route = self.routes.remove(&id).expect("已检查路由存在");
        let lease_id = route.sender.as_ref().map(|sender| sender.sender().lease_id());
        let upgrade = inner.upgrade;
        let frame = inner.frame.context("逻辑协议帧缺少正文")?;
        if let Frame::Disconnect(disconnect) = &frame {
            self.handle_route_disconnect(auth, &route, id, logical.encrypt, disconnect, lease_id);
            return Ok(None);
        }

        let mut rejection = None;
        let auth_ctx = self.auth_ctx.clone();
        let p2p = self.p2p.clone();
        let host = self.host.clone();
        match transition_route_logical_frame(
            auth,
            account_uid,
            local_info,
            registry,
            auth_ctx.as_ref(),
            p2p.as_ref(),
            host.as_deref(),
            &mut self.route_events,
            &mut route,
            peer_id,
            id,
            logical.encrypt,
            lease_id.as_ref(),
            frame,
            upgrade,
            &mut rejection,
            stop,
        ) {
            Ok(LogicalTransitionOutput {
                job,
                keep_route,
                p2p_handoff,
                p2p_server_handoff,
            }) => {
                if let Some(upgrade) = p2p_handoff {
                    self.pending_p2p_upgrades.push(upgrade);
                }
                if let Some(server_upgrade) = p2p_server_handoff {
                    self.pending_p2p_server_upgrades.push(server_upgrade);
                }
                if keep_route {
                    self.routes.insert(id, route);
                }
                Ok(job)
            }
            Err(error) => {
                if let Some(lease_id) = lease_id {
                    self.route_failed(
                        auth,
                        route.service.clone(),
                        route.trust_level,
                        rejection,
                        error.to_string(),
                        lease_id,
                    );
                }
                Err(error)
            }
        }
    }

    fn handle_route_disconnect(
        &mut self,
        auth: &AuthenticatedWlan,
        route: &Route,
        id: u32,
        encrypted: bool,
        disconnect: &crate::wire::netbus_frame::LogiConnDisconnectFrame,
        lease_id: Option<ChannelLeaseId>,
    ) {
        let elapsed_ms = u64::try_from(route.opened_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let was_established = route.stage.is_established_data();
        let stage = stage_name(&route.stage);
        if let Some(lease) = &route.lease {
            lease.close_with_reason(CloseReason::PeerClosed);
        }
        if was_established && disconnect.status == 0 {
            tracing::debug!(
                service = %route.service,
                trust = route.trust_level,
                logi_conn_id = id,
                encrypted,
                status = disconnect.status,
                elapsed_ms,
                "WLAN RPC 对端正常关闭已建立逻辑路由"
            );
        } else {
            tracing::warn!(
                service = %route.service,
                stage,
                trust = route.trust_level,
                logi_conn_id = id,
                encrypted,
                status = disconnect.status,
                reason = %disconnect.reason,
                elapsed_ms,
                "WLAN RPC 对端断开逻辑路由"
            );
            if let Some(lease_id) = lease_id {
                let status = (disconnect.status != 0).then_some(disconnect.status);
                let detail = if disconnect.reason.is_empty() {
                    format!(
                        "对端主动断开逻辑路由 (status={}, elapsed_ms={elapsed_ms})",
                        disconnect.status
                    )
                } else {
                    format!(
                        "对端主动断开逻辑路由 (status={}, elapsed_ms={elapsed_ms}): {}",
                        disconnect.status, disconnect.reason
                    )
                };
                self.route_failed(
                    auth,
                    route.service.clone(),
                    route.trust_level,
                    status,
                    detail,
                    lease_id,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_route(
        &mut self,
        auth: &mut AuthenticatedWlan,
        account_uid: &str,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        peer_id: u8,
        id: u32,
        sync: LogiConnSyncInfoFrame,
        stop: &StopToken,
    ) -> Result<Option<NegotiatedRpc>> {
        let resolution =
            resolve_inbound_sync(auth, account_uid, &sync, self.auth_ctx.as_ref(), stop)
                .with_context(|| {
                    format!(
                        "解析入站子路由 SyncInfo 失败 (service={}, device_key={}, field8_len={}, cred_len={}, sync_trust={}, sync_timeout={})",
                        sync.service_name,
                        sync.device_key,
                        sync.field8_unknown.len(),
                        sync.encrypted_cred.len(),
                        sync.trust_level,
                        sync.timeout,
                    )
                })?;
        let spec = registry
            .admitted_spec(
                &sync.service_name,
                AuthenticatedTrust::SameAccount,
                MediumKind::Wlan,
            )
            .with_context(|| format!("服务未准入: {}", sync.service_name))?;
        let profile = registry
            .wlan_wire_profile(&sync.service_name)
            .with_context(|| format!("缺少 WLAN 线路配置: {}", sync.service_name))?;
        let local_id = self.local_id()?;
        let credential = local_info
            .trusted_group
            .as_ref()
            .context("缺少本机可信设备凭据")?
            .encode_to_vec();

        match resolution {
            InboundSyncResolution::AwaitingRequest {
                local_key_index,
                keys: route_keys,
            } => {
                let sync_trust = if sync.trust_level == 0 {
                    profile.default_wire_trust
                } else {
                    profile.wire_trust(Some(sync.trust_level)).with_context(|| {
                        format!(
                            "SyncInfo 信任等级不被允许: service={} sync_trust={}",
                            sync.service_name, sync.trust_level
                        )
                    })?
                };
                let sync_timeout = if sync.timeout == 0 {
                    profile.wire_timeout_ms
                } else {
                    ensure!(
                        is_accepted_wire_timeout(sync.timeout, profile.wire_timeout_ms),
                        "逻辑 SyncInfo 超时不匹配 (service={}, sync_timeout={}, profile_timeout={})",
                        sync.service_name,
                        sync.timeout,
                        profile.wire_timeout_ms
                    );
                    sync.timeout
                };
                let reciprocal = encode_quick_reciprocal_sync_info(
                    local_id,
                    peer_id,
                    id,
                    account_uid,
                    &sync.service_name,
                    local_key_index,
                    &credential,
                    &route_keys,
                    sync_timeout,
                    sync_trust,
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
                tracing::info!(
                    service = %spec.canonical_name,
                    wire_service = %sync.service_name,
                    logi_conn_id = id,
                    "WLAN RPC 已应答两阶段入站子路由 SyncInfo，等待加密 Request"
                );
                let accept_p2p_upgrade_fallback =
                    profile.accepts_p2p_upgrade_request(&sync.service_name);
                self.routes.insert(
                    id,
                    Route {
                        local_id,
                        peer_id: Some(peer_id),
                        service: spec.canonical_name,
                        wire_service: sync.service_name,
                        direction: ChannelDirection::Inbound,
                        trust_level: sync_trust,
                        compatible_socket_response: false,
                        accept_p2p_upgrade_fallback,
                        wire_timeout_ms: sync_timeout,
                        keys: route_keys,
                        request: None,
                        used_fallback_auth: false,
                        stage: RouteStage::Handshaking(AuthPhase::AwaitingRequest),
                        p2p_roles: Vec::new(),
                        sender: None,
                        alive: Arc::new(AtomicBool::new(true)),
                        opened_at: Instant::now(),
                        lease: None,
                    },
                );
                Ok(None)
            }
            InboundSyncResolution::EmbeddedRequest {
                local_key_index,
                keys: route_keys,
                clear,
            } => {
                profile.wire_trust(Some(sync.trust_level)).with_context(|| {
                    format!(
                        "SyncInfo 信任等级不被允许: service={} sync_trust={}",
                        sync.service_name, sync.trust_level
                    )
                })?;
                ensure!(
                    is_accepted_wire_timeout(sync.timeout, profile.wire_timeout_ms),
                    "逻辑 SyncInfo 超时不匹配 (service={}, sync_timeout={}, profile_timeout={})",
                    sync.service_name,
                    sync.timeout,
                    profile.wire_timeout_ms
                );
                let (request, upgrade) = decode_request(&clear)
                    .map_err(|_| anyhow::anyhow!("解密后的逻辑 Request 无效"))?;
                validate_inbound_request_params(
                    registry,
                    &sync.service_name,
                    &spec.canonical_name,
                    &profile,
                    sync.timeout,
                    sync.trust_level,
                    &request,
                    &upgrade,
                )?;
                let reciprocal = encode_quick_reciprocal_sync_info(
                    local_id,
                    peer_id,
                    id,
                    account_uid,
                    &sync.service_name,
                    local_key_index,
                    &credential,
                    &route_keys,
                    sync.timeout,
                    sync.trust_level,
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
                let accept_p2p_upgrade_fallback =
                    profile.accepts_p2p_upgrade_request(&sync.service_name);
                let mut route = Route {
                    local_id,
                    peer_id: Some(peer_id),
                    service: spec.canonical_name,
                    wire_service: sync.service_name,
                    direction: ChannelDirection::Inbound,
                    trust_level: sync.trust_level,
                    compatible_socket_response: false,
                    accept_p2p_upgrade_fallback,
                    wire_timeout_ms: sync.timeout,
                    keys: route_keys,
                    request: None,
                    used_fallback_auth: false,
                    stage: RouteStage::Handshaking(AuthPhase::AwaitingRequest),
                    p2p_roles: Vec::new(),
                    sender: None,
                    alive: Arc::new(AtomicBool::new(true)),
                    opened_at: Instant::now(),
                    lease: None,
                };
                let local_device_type = self
                    .auth_ctx
                    .as_ref()
                    .map(|ctx| ctx.identity.device_type)
                    .unwrap_or_else(|| u32::try_from(local_info.device_type).unwrap_or_default());
                match admit_and_respond_inbound_request(
                    auth,
                    registry,
                    local_info,
                    local_device_type,
                    self.p2p.as_ref(),
                    self.host.as_deref(),
                    &mut self.route_events,
                    &mut route,
                    &profile,
                    peer_id,
                    id,
                    request,
                    &upgrade,
                    "入站子路由",
                )? {
                    InboundRequestOutcome::DropRoute => Ok(None),
                    InboundRequestOutcome::KeepRoute(job) => {
                        self.routes.insert(id, route);
                        Ok(job)
                    }
                }
            }
        }
    }

    fn handle_payload(
        &mut self,
        auth: &mut AuthenticatedWlan,
        registry: &ServiceRegistry,
        data_type: u8,
        payload: &[u8],
    ) -> Result<Option<NegotiatedRpc>> {
        let (destination, encrypted, body) = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
            decode_phys_reuse_payload_v2(payload)?
        } else {
            let (destination, body) = decode_phys_reuse_payload(payload)?;
            (destination, true, body)
        };
        if let Some((&id, _)) = self.routes.iter().find(|(_, route)| {
            route.local_id == destination && route.stage.is_inbound_channel_payload_ready()
        }) {
            let mut route = self.routes.remove(&id).expect("已检查路由存在");
            let outcome = handle_inbound_channel_payload(
                auth,
                &mut route,
                registry,
                data_type,
                encrypted,
                body,
            );
            let keep = route.alive.load(Ordering::Acquire);
            if keep {
                self.routes.insert(id, route);
            }
            return outcome;
        }
        let Some((&id, _)) = self.routes.iter().find(|(_, route)| {
            route.local_id == destination
                && matches!(route.stage, RouteStage::Handshaking(AuthPhase::AwaitingPort(_)))
        }) else {
            return Ok(None);
        };
        let mut route = self.routes.remove(&id).expect("已检查路由存在");
        let lease_id = route.sender.as_ref().map(|sender| sender.sender().lease_id());
        let RouteStage::Handshaking(AuthPhase::AwaitingPort(client)) = &route.stage else {
            return Ok(None);
        };
        let client = client.clone();
        let result = (|| -> Result<NegotiatedRpc> {
            let clear = if encrypted {
                route.keys.open_inbound(body)?
            } else {
                // HyperOS Channel SDK 在 payload-v2 控制面会以 encrypted=0 下发 ResponseOfPeerPort；
                // 物理会话已过证书认证且子路由已完成 D2D 密钥校验，后续数据 Socket 仍使用随机 transport_key。
                ensure!(
                    data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    "拒绝未加密的 RPC 数据端口应答"
                );
                body.to_vec()
            };
            let peer_ip = auth.transport().peer_addr()?.ip();
            if route.compatible_socket_response {
                client.validate_compatible_open_response(&clear)?;
            } else {
                client.parse_open_response(peer_ip, &clear)?;
            }
            let kind =
                SocketJobKind::Connect(client.clone(), clear, route.compatible_socket_response);
            Ok(complete_route(&mut route, peer_ip, kind))
        })();
        match result {
            Ok(job) => {
                self.routes.insert(id, route);
                Ok(Some(job))
            }
            Err(error) => {
                if let Some(lease_id) = lease_id {
                    self.route_failed(
                        auth,
                        route.service.clone(),
                        route.trust_level,
                        None,
                        error.to_string(),
                        lease_id,
                    );
                }
                Err(error)
            }
        }
    }
}

fn send_packet(auth: &mut AuthenticatedWlan, data_type: u8, outer: &[u8]) -> Result<()> {
    auth.transport()
        .send_message(&encode_trans_packet(data_type, outer)?)
}

fn handle_physical(auth: &mut AuthenticatedWlan, payload: &[u8]) -> Result<()> {
    let outer = decode_miconnect_frame(payload)?;
    let Some(physical) = outer.frame_v0.and_then(|v| v.phys_conn_frame) else {
        return Ok(());
    };
    match physical.frame {
        Some(phys_conn_frame::Frame::KeepAliveRequest(request)) => {
            auth.transport()
                .send_message(&encode_keepalive_response(&request)?)?;
        }
        Some(phys_conn_frame::Frame::DisconnectRequest(request)) => {
            auth.transport()
                .send_message(&encode_disconnect_response(&request)?)?;
            bail!("WLAN 对端关闭物理连接");
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
use route_stage::{GoPhase, InboundAuthTarget};
#[cfg(test)]
mod tests;

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use crate::{
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority},
        session::{
            identity::IdentityStores,
            wlan_auth::{accept_authenticated, connect_authenticated},
        },
        wire::kcp::{KcpWaitWake, XiaomiKcpListener},
    };
    use std::thread;

    #[test]
    fn next_deadline_tracks_heartbeat_idle_timeout_and_event_driven_keepalive() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-rpc-deadline-{}", uuid::Uuid::new_v4()));
        let server_dir = root.join("server");
        let client_dir = root.join("client");
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let stop = StopToken::default();
        let server_stop = stop.clone();

        let server_thread = thread::spawn(move || {
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_dir),
                &server_identity,
                server_stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            let mut auth = accept_authenticated(
                socket,
                &server_identity,
                &server_profile,
                "测试服务端",
                &mut stores,
                &P2pPolicy::default(),
                &server_stop,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut session = WlanRpcSession::new(&auth);
            let info = tests::local_info(&server_identity);
            let registry = ServiceRegistry::default();
            let wake = Arc::new(KcpWaitWake::new().unwrap());
            let stop_wake = Arc::clone(&wake);
            let _stop_wake_guard = server_stop.register_wake(Arc::new(move || stop_wake.notify()));
            while !server_stop.is_stopped() {
                let seen = wake.snapshot();
                let _ = session.poll(&mut auth, &server_identity.uid, &info, &registry, Vec::new(), &server_stop);
                let now = Instant::now();
                let max_wait = session
                    .next_deadline(now)
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(500));
                let wait = auth.transport().next_idle_wait(max_wait);
                auth.transport().wait_readable_or_wake(&wake, seen, wait);
            }
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir),
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let mut auth = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut session = WlanRpcSession::new(&auth);
        let info = tests::local_info(&client_identity);
        let registry = ServiceRegistry::default();

        // 1. 初始 next_deadline 应由 next_heartbeat 决定（约 1s）。
        let now = Instant::now();
        let d = session.next_deadline(now);
        assert!(d <= session.next_heartbeat);
        assert!(d <= session.last_activity + PHYSICAL_IDLE_TIMEOUT);

        // 2. 触发一次心跳后，验证对端回复保活且 last_activity 被刷新。
        session.next_heartbeat = Instant::now();
        session
            .poll(&mut auth, &client_identity.uid, &info, &registry, Vec::new(), &stop)
            .unwrap();
        let before_reply = session.last_activity;
        let wake = Arc::new(KcpWaitWake::new().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let seen = wake.snapshot();
            session
                .poll(&mut auth, &client_identity.uid, &info, &registry, Vec::new(), &stop)
                .unwrap();
            if session.last_activity > before_reply {
                break;
            }
            let wait = auth.transport().next_idle_wait(Duration::from_millis(50));
            auth.transport().wait_readable_or_wake(&wake, seen, wait);
        }
        assert!(
            session.last_activity > before_reply,
            "事件驱动心跳应收到对端保活应答并刷新 last_activity"
        );

        // 3. 验证空闲超时截止时间早于心跳时，next_deadline 反映空闲超时且 poll 报错断线。
        session.last_activity = Instant::now() - PHYSICAL_IDLE_TIMEOUT - Duration::from_millis(10);
        let now = Instant::now();
        assert!(session.next_deadline(now) <= now);
        let err = session
            .poll(&mut auth, &client_identity.uid, &info, &registry, Vec::new(), &stop)
            .err()
            .expect("物理连接空闲超时应返回错误");
        assert!(
            err.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut),
            "物理连接空闲超时应返回 TimedOut: {err:#}"
        );

        stop.signal_stop();
        server_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
