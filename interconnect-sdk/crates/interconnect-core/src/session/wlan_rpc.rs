//! 已认证 WLAN 物理连接上的逻辑子路由协商。
//!
//! 线路协商只负责准入及数据 Socket 交接，不在物理连接线程调用业务 Handler。

mod inbound_auth;
mod inbound_channel;
mod p2p_upgrade;
mod subroute_auth;
pub(in crate::session) use inbound_auth::InboundAuth;
pub(crate) use inbound_channel::ProxyRpcEndpoint;
use inbound_channel::{
    activate_inbound_server, flush_proxy_outbound_for_route, handle_inbound_channel_payload,
    parse_inbound_channel_server, ActiveProxyRoute,
};
pub(crate) use p2p_upgrade::{WlanP2pServerUpgrade, WlanP2pUpgrade};
use p2p_upgrade::{
    decide_inbound_p2p_upgrade, is_p2p_server_available, spawn_local_p2p_go_prep,
    try_lan_fallback_response, InboundP2pDecision, PreparedLocalP2pGo, LOCAL_P2P_GO_ACK_GRACE,
    LOCAL_P2P_GO_PREP_TIMEOUT,
};
pub(in crate::session) use subroute_auth::SubrouteAuthContext;
use subroute_auth::{
    latest_outbound_d2d, resolve_inbound_sync, validate_reciprocal_sync, FallbackAuthState,
    FallbackProgress, InboundSyncResolution,
};

use super::{
    constants::{HEARTBEAT_INTERVAL, LOGICAL_SYNC_TIMEOUT_MS, WIFI_LAN_MEDIUM_GROUP},
    physical::{encode_disconnect_response, encode_keepalive_request, encode_keepalive_response},
    protocol::random_nonzero_u32,
    route_validation::{decode_request, validate_request},
    shared_routes::{
        encode_client_subroute_open, encode_quick_reciprocal_sync_info,
        is_accepted_subroute_trust_level, send_subroute_accept_response_with_upgrade,
        send_subroute_disconnect,
    },
    wlan_auth::AuthenticatedWlan,
    wlan_topic::WlanTopicSession,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{ChannelRpcClient, ChannelRpcServer, ChannelSocketConnection, ChannelSocketJob},
    driver_api::StopToken,
    events::EngineEvent,
    host_api::HostAdapter,
    identity::{bootstrap::BootstrapPaths, cert_enrol::DeviceIdentity},
    message_center::{TopicEnvelope, TopicRegistry},
    netbus::session_registry::{PendingPluginChannel, PluginRouteGuard},
    service_contract::{
        context::{AuthenticatedTrust, ChannelDirection, CloseReason, MediumKind},
        registry::{ServiceRegistry, WlanChannelProfile},
        ChannelLeaseId,
    },
    transport::p2p::{P2pPolicy, P2P_MEDIUM_TYPE},
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_protocol_miconnect_frame,
            encode_connected_payload_v2},
        netbus_frame::{
            decode_miconnect_frame,
            decode_phys_reuse_payload, decode_phys_reuse_payload_v2,
            decode_sync_info_embedded_frame,
            logi_conn_inner_frame::Frame, phys_conn_frame, request_inner_frame,
            response_ack_inner_frame, upgrade_inner_frame,
            LogiConnFrame, LogiConnRequestFrame, LogiConnResponseAckFrame,
            LogiConnServerQueryFrame, LogiConnSyncInfoFrame,
            LogiConnUpgradeFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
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
    net::IpAddr,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    time::{Duration, Instant},
};

const MAX_RPC_ROUTES: usize = 32;
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const PHYSICAL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 已通过逻辑路由准入的通道，只能消费一次数据协商任务。
/// 出站持有原发送队列；入站由引擎在数据协商成功后注册队列。
pub struct NegotiatedRpc {
    pub service_name: String,
    pub direction: ChannelDirection,
    pub trust_level: u32,
    pub sender: Option<PluginRouteGuard>,
    pub alive: Arc<AtomicBool>,
    pub job: RpcSocketJob,
}

/// 持有物理会话已授权的密钥和端口，不在物理连接轮询线程等待 Socket。
pub struct RpcSocketJob {
    kind: SocketJobKind,
    peer_ip: IpAddr,
    alive: Arc<AtomicBool>,
}

enum SocketJobKind {
    Accept(ChannelSocketJob),
    Connect(ChannelRpcClient, Vec<u8>, bool),
    Proxy(ProxyRpcEndpoint),
}

/// 已协商的数据面交接载体：独立 Socket 任务或复用父控制连接的代理通道端点。
pub(crate) enum RpcTransportJob {
    Socket(RpcSocketJob),
    Proxy(ProxyRpcEndpoint),
}

impl RpcSocketJob {
    pub(crate) fn into_transport(self) -> RpcTransportJob {
        match self.kind {
            SocketJobKind::Proxy(endpoint) => RpcTransportJob::Proxy(endpoint),
            kind => RpcTransportJob::Socket(Self {
                kind,
                peer_ip: self.peer_ip,
                alive: self.alive,
            }),
        }
    }

    pub fn complete(self, stop: &StopToken) -> Result<ChannelSocketConnection> {
        self.complete_with_fallback(stop).map(|(connection, _)| connection)
    }

    /// 通过同次已认证端口协商交付可选兼容密钥，不从业务报文推导密钥。
    pub(crate) fn complete_with_fallback(self, stop: &StopToken) -> Result<(ChannelSocketConnection, Option<[u8; 32]>)> {
        let result = match self.kind {
            SocketJobKind::Accept(job) => job.accept_until(self.peer_ip, stop, &self.alive).map(|connection| (connection, None)),
            SocketJobKind::Connect(client, payload, true) => {
                client.connect_compatible_socket(self.peer_ip, &payload, || !stop.is_stopped() && self.alive.load(Ordering::Acquire))
            }
            SocketJobKind::Connect(client, payload, false) => {
                client.connect_socket_until(self.peer_ip, &payload, stop, &self.alive).map(|connection| (connection, None))
            }
            SocketJobKind::Proxy(_) => Err(anyhow::anyhow!("代理通道不使用独立数据 Socket")),
        };
        if result.is_err() {
            self.alive.store(false, Ordering::Release);
        }
        result
    }
}

struct PreparingLocalP2pGo {
    request: LogiConnRequestFrame,
    server_query: Option<LogiConnServerQueryFrame>,
    peer_on_lan: bool,
    started_at: Instant,
    prep_stop: StopToken,
    rx: std::sync::mpsc::Receiver<Result<PreparedLocalP2pGo>>,
    holder: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PreparingLocalP2pGo {
    fn drop(&mut self) {
        self.prep_stop.request_stop();
    }
}

struct AwaitingAckForLocalP2pGo {
    server_available: LogiConnUpgradeFrame,
    handoff: WlanP2pServerUpgrade,
    sent_at: Instant,
}

/// 入站回退认证完成后需要恢复的目标阶段。
enum InboundAuthTarget {
    AwaitingRequest,
    WlanServer(Option<ChannelRpcServer>),
    P2pClient(LogiConnRequestFrame),
    PreparingLocalGo(Box<PreparingLocalP2pGo>),
    AwaitingLocalGoAck(Box<AwaitingAckForLocalP2pGo>),
}

enum RouteStage {
    AwaitingReciprocal(ChannelRpcClient),
    FallbackAuth(ChannelRpcClient, Box<FallbackAuthState>),
    AwaitingResponse(ChannelRpcClient),
    AwaitingPort(ChannelRpcClient),
    AwaitingRequest,
    PreparingLocalP2pGo(Box<PreparingLocalP2pGo>),
    AwaitingAckForLocalP2pGo(Box<AwaitingAckForLocalP2pGo>),
    AwaitingP2pServerAvailable(LogiConnRequestFrame),
    AwaitingAck(Option<ChannelRpcServer>),
    AwaitingChannelProtocol,
    InboundAuth(InboundAuthTarget, Box<inbound_auth::InboundAuth>),
    Socket,
    Proxy(Box<ActiveProxyRoute>),
}

/// 返回子路由协商阶段名称，用于拒绝日志排障。
fn stage_name(stage: &RouteStage) -> &'static str {
    match stage {
        RouteStage::AwaitingReciprocal(_) => "AwaitingReciprocal",
        RouteStage::FallbackAuth(..) => "FallbackAuth",
        RouteStage::AwaitingResponse(_) => "AwaitingResponse",
        RouteStage::AwaitingPort(_) => "AwaitingPort",
        RouteStage::AwaitingRequest => "AwaitingRequest",
        RouteStage::PreparingLocalP2pGo(_) => "PreparingLocalP2pGo",
        RouteStage::AwaitingAckForLocalP2pGo(_) => "AwaitingAckForLocalP2pGo",
        RouteStage::AwaitingP2pServerAvailable(_) => "AwaitingP2pServerAvailable",
        RouteStage::AwaitingAck(_) => "AwaitingAck",
        RouteStage::AwaitingChannelProtocol => "AwaitingChannelProtocol",
        RouteStage::InboundAuth(..) => "InboundAuth",
        RouteStage::Socket => "Socket",
        RouteStage::Proxy(_) => "Proxy",
    }
}

fn open_timeout(registry: &ServiceRegistry, service: &str, direction: ChannelDirection) -> Duration {
    if direction == ChannelDirection::Outbound {
        registry.wlan_profile(service).map_or(OPEN_TIMEOUT, |profile| profile.outbound_open_timeout)
    } else {
        OPEN_TIMEOUT
    }
}

/// 返回逻辑控制帧类型名称，用于拒绝日志排障。
fn frame_name(frame: &Frame) -> &'static str {
    match frame {
        Frame::SyncInfo(_) => "SyncInfo",
        Frame::Request(_) => "Request",
        Frame::Response(_) => "Response",
        Frame::ResponseAck(_) => "ResponseAck",
        Frame::AuthHandshake(_) => "AuthHandshake",
        Frame::Disconnect(_) => "Disconnect",
        Frame::ClientIntroduction(_) => "ClientIntroduction",
        Frame::ClientIntroductionAck(_) => "ClientIntroductionAck",
    }
}

struct Route {
    local_id: u8,
    peer_id: Option<u8>,
    service: String,
    wire_service: String,
    direction: ChannelDirection,
    trust_level: u32,
    wire_timeout_ms: u32,
    compatible_socket_response: bool,
    accept_p2p_upgrade_fallback: bool,
    keys: DirectionalD2dKeys,
    request: Option<LogiConnRequestFrame>,
    used_fallback_auth: bool,
    stage: RouteStage,
    sender: Option<PluginRouteGuard>,
    /// 数据协商任务接管 Guard 后仍保留只读租约，取消请求能中止未完成的 Socket 等待。
    lease: Option<crate::netbus::session_registry::ChannelSender>,
    alive: Arc<AtomicBool>,
    opened_at: Instant,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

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
    pub(crate) fn with_p2p(
        mut self,
        p2p: Arc<P2pPolicy>,
        host: Arc<dyn HostAdapter>,
    ) -> Self {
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
    pub(crate) fn initialize_direct_root(&mut self, auth: &mut AuthenticatedWlan, request: LogiConnRequestFrame, registry: &ServiceRegistry) -> Result<Option<NegotiatedRpc>> {
        ensure!(!self.direct_root && self.routes.is_empty() && auth.direction() == ChannelDirection::Inbound
            && auth.root_connected() && !auth.is_message_center_root(), "直接业务根线路未通过认证或已初始化");
        let spec = registry.admitted_spec(&request.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
        let profile = registry.wlan_profile(&request.service_name).context("直接业务根缺少线路配置")?;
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
            (RouteStage::AwaitingP2pServerAvailable(request), None)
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
                RouteStage::AwaitingAck(server)
            } else {
                RouteStage::AwaitingChannelProtocol
            };
            (
                next_stage,
                (auth.reused_d2d() && further_confirm).then_some(request),
            )
        };
        let mut route = Route {
            local_id, peer_id: Some(peer_id),
            service: spec.canonical_name, wire_service: wire_service_name,
            direction: ChannelDirection::Inbound,
            trust_level: request_trust_level, wire_timeout_ms: request_timeout,
            compatible_socket_response: false,
            accept_p2p_upgrade_fallback: profile.accept_p2p_upgrade_fallback,
            keys: auth.keys().clone(),
            request: stored_request,
            used_fallback_auth: false,
            stage,
            sender: None, lease: None, alive: Arc::new(AtomicBool::new(true)), opened_at: Instant::now(),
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

    fn route_failed(&mut self, auth: &AuthenticatedWlan, service_name: String, trust_level: u32, status: Option<u32>, detail: String, lease_id: ChannelLeaseId) {
        lease_id.failed(status, detail.clone());
        if let Some(peer) = auth.peer_identity() {
            self.route_events.push(EngineEvent::LogicalChannelFailed { peer, service_name, trust_level, status, detail, lease_id });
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
        self.poll_inner(auth, account_uid, local_info, registry, requests, None, Vec::new(), stop)
    }

    /// 主逻辑线路已完成 MessageCenter 协商时，调用者可以取出当前代次待发送主题。
    pub fn topic_ready(&self) -> bool { self.topic.ready() }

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
        self.poll_inner(auth, account_uid, local_info, registry, requests, Some(topics), publications, stop)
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
        ensure!(self.root_ids == auth.route_ids(), "逻辑会话与已认证物理连接不匹配");
        ensure!(auth.peer().subject.matches_account(account_uid), "逻辑会话账号与已认证证书不匹配");
        ensure!(!self.direct_root || (topics.is_none() && requests.is_empty() && publications.is_empty()),
            "直接业务根不能承载 MessageCenter 活动");
        let now = Instant::now();
        ensure!(
            now.duration_since(self.last_activity) < PHYSICAL_IDLE_TIMEOUT,
            std::io::Error::new(std::io::ErrorKind::TimedOut, "WLAN 物理连接空闲超时")
        );
        if topics.is_some() {
            self.topic.prepare(auth, local_info)?;
        }
        self.poll_local_p2p_go_routes(auth, local_info, registry, stop)?;
        for route in self.routes.values_mut() {
            if flush_proxy_outbound_for_route(auth, route)? {
                self.last_activity = Instant::now();
            }
        }

        let expired: Vec<_> = self.routes.iter().filter_map(|(&id, route)| {
            // 出站子路由在尚未进入 Socket 阶段前若已在本地关闭租约，下一轮 poll 立即回收并释放路由槽位，
            // 不再等待 30 秒 OPEN_TIMEOUT 阻塞后续重开。
            let locally_closed_pending_outbound = route.direction == ChannelDirection::Outbound
                && matches!(
                    route.stage,
                    RouteStage::AwaitingReciprocal(_)
                        | RouteStage::FallbackAuth(..)
                        | RouteStage::AwaitingResponse(_)
                        | RouteStage::AwaitingPort(_)
                )
                && route
                    .sender
                    .as_ref()
                    .is_some_and(|sender| !sender.sender().is_open());
            let established_data = matches!(route.stage, RouteStage::Socket | RouteStage::Proxy(_));
            (!route.alive.load(Ordering::Acquire)
                || route.lease.as_ref().is_some_and(|lease| !lease.is_open())
                || registry.admitted_spec(&route.service, AuthenticatedTrust::SameAccount, MediumKind::Wlan).is_err()
                || locally_closed_pending_outbound
                || (!established_data
                    && (now.duration_since(route.opened_at) >= open_timeout(registry, &route.service, route.direction)
                        || route.sender.as_ref().is_some_and(|sender| !sender.is_current()))))
                .then_some(id)
        }).collect();
        for id in expired {
            if let Some(route) = self.routes.get(&id).filter(|route|
                route.direction == ChannelDirection::Inbound
                    && !matches!(route.stage, RouteStage::Socket | RouteStage::Proxy(_))) {
                tracing::warn!(service = %route.service, stage = stage_name(&route.stage),
                    logi_conn_id = id, "WLAN RPC 入站协商未完成，路由超时或被撤销");
            }
            if let Some(route) = self.routes.get(&id).filter(|route| {
                route.direction == ChannelDirection::Outbound
                    && matches!(
                        route.stage,
                        RouteStage::AwaitingReciprocal(_)
                            | RouteStage::FallbackAuth(..)
                            | RouteStage::AwaitingResponse(_)
                            | RouteStage::AwaitingPort(_)
                    )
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
            let failure = self.routes.get(&id).filter(|route| route.direction == ChannelDirection::Outbound
                && !matches!(route.stage, RouteStage::Socket)
                && route.sender.as_ref().is_some_and(PluginRouteGuard::is_current))
                .map(|route| (route.service.clone(), route.trust_level, route.sender.as_ref().unwrap().sender().lease_id()));
            if let Some((service, trust_level, lease_id)) = failure {
                tracing::warn!(%service, trust_level, logi_conn_id = id, "WLAN RPC 出站子路由协商超时或被禁用");
                self.route_failed(auth, service, trust_level, None, "WLAN 逻辑路由协商超时或被禁用".into(), lease_id);
            }
            self.close_route(auth, id)?;
        }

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
            let trust = request.wire_trust.or_else(|| registry.wlan_profile(&service).map(|profile| profile.default_wire_trust)).unwrap_or(0x10);
            let mut pending = Some(request);
            if let Err(error) = self.begin_route(auth, account_uid, local_info, registry, &mut pending, stop) {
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
                        match self.handle_logical(auth, account_uid, local_info, registry, logical, stop) {
                            Ok(Some(job)) => jobs.push(job),
                            Ok(None) => {}
                            Err(error) => {
                                let detail = format!("{error:#}");
                                tracing::warn!(
                                    "WLAN RPC 路由协商被拒绝 (logi_conn_id={}, local_id={}, remote_id={}, encrypted={}): {}",
                                    logi_conn_id,
                                    local_id,
                                    remote_id,
                                    encrypted,
                                    detail
                                );
                            }
                        }
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                    if let Some(topics) = topics {
                        match self.topic.handle_payload(auth, local_info, topics, packet.data_type, packet.payload, stop) {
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
        self.poll_local_p2p_go_routes(auth, local_info, registry, stop)?;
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
            if stop.is_stopped() || !topics.is_some_and(|topics| topics.is_enabled(&envelope.payload().key)) {
                continue;
            }
            if let Err(error) = envelope.submit_with(|envelope| self.topic.send(auth, local_info, envelope, stop)) {
                tracing::warn!(
                    code = Self::classify_topic_error_code(&error),
                    "WLAN MessageCenter 发布结果未知: {error:#}"
                );
            }
        }
        Ok(jobs)
    }

    /// 轮询处于后台 Autonomous GO 建组或等待 `ResponseAck` 宽限期的子路由。
    fn poll_local_p2p_go_routes(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_info: &TrustedDeviceInfoFrame,
        registry: &ServiceRegistry,
        stop: &StopToken,
    ) -> Result<()> {
        use std::sync::mpsc::TryRecvError;
        let prep_timeout = self
            .p2p
            .as_deref()
            .and_then(P2pPolicy::effective_readiness_timeout)
            .map(|d| d.saturating_add(Duration::from_millis(500)))
            .map_or(LOCAL_P2P_GO_PREP_TIMEOUT, |d| {
                d.max(LOCAL_P2P_GO_PREP_TIMEOUT)
            });
        let ids: Vec<u32> = self
            .routes
            .iter()
            .filter_map(|(&id, route)| {
                matches!(
                    route.stage,
                    RouteStage::PreparingLocalP2pGo(_) | RouteStage::AwaitingAckForLocalP2pGo(_)
                )
                .then_some(id)
            })
            .collect();
        for id in ids {
            let Some(mut route) = self.routes.remove(&id) else {
                continue;
            };
            let stage = std::mem::replace(&mut route.stage, RouteStage::Socket);
            match stage {
                RouteStage::PreparingLocalP2pGo(mut prep) => {
                    if stop.is_stopped() {
                        prep.prep_stop.request_stop();
                        continue;
                    }
                    let outcome = match prep.rx.try_recv() {
                        Ok(Ok(prepared)) => Some(Ok(prepared)),
                        Ok(Err(error)) => Some(Err(format!("{error:#}"))),
                        Err(TryRecvError::Disconnected) => {
                            Some(Err("本地 Autonomous GO 建组线程意外退出".into()))
                        }
                        Err(TryRecvError::Empty) if prep.started_at.elapsed() >= prep_timeout => {
                            Some(Err("本地 Autonomous GO 建组超时".into()))
                        }
                        Err(TryRecvError::Empty) => None,
                    };
                    match outcome {
                        None => {
                            route.stage = RouteStage::PreparingLocalP2pGo(prep);
                            self.routes.insert(id, route);
                        }
                        Some(Ok(prepared)) => {
                            let peer_id = route.peer_id.context("本地 Autonomous GO 缺少对端路由 ID")?;
                            send_subroute_accept_response_with_upgrade(
                                auth.transport(),
                                route.local_id,
                                peer_id,
                                id,
                                &route.keys,
                                None,
                            )?;
                            let further_confirm = prep.request.further_confirm;
                            let handoff = WlanP2pServerUpgrade {
                                service_name: route.service.clone(),
                                wire_service: route.wire_service.clone(),
                                local_id: route.local_id,
                                peer_id,
                                logi_conn_id: id,
                                keys: route.keys.clone(),
                                request: prep.request.clone(),
                                local_addr: prepared.local_addr,
                                listener: prepared.listener,
                                go_guard: crate::session::p2p::LocalP2pGoGuard::new(
                                    prepared.release_tx,
                                    prep.holder.take(),
                                ),
                            };
                            if !further_confirm {
                                let outer = encode_protocol_miconnect_frame(
                                    route.local_id,
                                    peer_id,
                                    id,
                                    &upgrade_inner_frame(prepared.server_available),
                                    Some(&route.keys),
                                )?;
                                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                                tracing::info!(
                                    service = %route.service,
                                    wire_service = %route.wire_service,
                                    logi_conn_id = id,
                                    "WLAN RPC 本地 Autonomous GO 就绪，已发送 Response(0) 与独立加密 ServerAvailable"
                                );
                                self.pending_p2p_server_upgrades.push(handoff);
                            } else {
                                tracing::info!(
                                    service = %route.service,
                                    wire_service = %route.wire_service,
                                    logi_conn_id = id,
                                    "WLAN RPC 本地 Autonomous GO 就绪，已发送 Response(0)，等待 ResponseAck"
                                );
                                route.stage = RouteStage::AwaitingAckForLocalP2pGo(Box::new(
                                    AwaitingAckForLocalP2pGo {
                                        server_available: prepared.server_available,
                                        handoff,
                                        sent_at: Instant::now(),
                                    },
                                ));
                                self.routes.insert(id, route);
                            }
                        }
                        Some(Err(reason)) => {
                            prep.prep_stop.request_stop();
                            tracing::warn!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                %reason,
                                "本地 Autonomous GO 建组失败或超时，按策略评估同网 52020 回退或客户端入组"
                            );
                            let peer_id = route.peer_id.context("P2P 建组失败回退缺少对端路由 ID")?;
                            if let Some(reject_52020) = registry
                                .wlan_profile(&route.service)
                                .and_then(|profile| {
                                    try_lan_fallback_response(
                                        &route.wire_service,
                                        &profile,
                                        &prep.request,
                                        local_info,
                                        auth,
                                        self.p2p.as_deref(),
                                        self.host.as_deref(),
                                    )
                                })
                            {
                                let outer = encode_protocol_miconnect_frame(
                                    route.local_id,
                                    peer_id,
                                    id,
                                    &reject_52020,
                                    Some(&route.keys),
                                )?;
                                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                                tracing::info!(
                                    service = %route.service,
                                    wire_service = %route.wire_service,
                                    logi_conn_id = id,
                                    status = p2p_upgrade::CHANNEL_NOT_SUPPORTED,
                                    "本地 Autonomous GO 失败后已回复 52020 同网回退"
                                );
                                if let Some(peer) = auth.peer_identity() {
                                    self.route_events.push(EngineEvent::InboundLanFallbackTriggered {
                                        peer,
                                        service_name: route.service.clone(),
                                        wire_service: route.wire_service.clone(),
                                    });
                                }
                            } else if let Some(p2p) = self.p2p.as_deref().filter(|p| {
                                p.allow_client_join_for_service(
                                    &prep.request.service_name,
                                    prep.peer_on_lan,
                                )
                            }) {
                                let reply = p2p.build_p2p_upgrade_reply_for_query(
                                    prep.server_query.as_ref(),
                                    &local_info.ip,
                                );
                                send_subroute_accept_response_with_upgrade(
                                    auth.transport(),
                                    route.local_id,
                                    peer_id,
                                    id,
                                    &route.keys,
                                    Some(reply),
                                )?;
                                route.stage =
                                    RouteStage::AwaitingP2pServerAvailable(prep.request.clone());
                                self.routes.insert(id, route);
                            } else {
                                // 未授权客户端切网入组时立即丢弃升级路由，绝不回发 can_be_client = true。
                                tracing::warn!(
                                    service = %route.service,
                                    wire_service = %route.wire_service,
                                    logi_conn_id = id,
                                    "本地 Autonomous GO 失败且策略未授权客户端切网入组，立即丢弃升级路由"
                                );
                            }
                        }
                    }
                }
                RouteStage::AwaitingAckForLocalP2pGo(state) => {
                    if state.sent_at.elapsed() >= LOCAL_P2P_GO_ACK_GRACE {
                        let peer_id = route
                            .peer_id
                            .context("本地 Autonomous GO 下发 ServerAvailable 缺少对端路由 ID")?;
                        let outer = encode_protocol_miconnect_frame(
                            route.local_id,
                            peer_id,
                            id,
                            &upgrade_inner_frame(state.server_available),
                            Some(&route.keys),
                        )?;
                        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                        tracing::info!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            "WLAN RPC ResponseAck 宽限期满，已主动下发独立加密 ServerAvailable"
                        );
                        self.pending_p2p_server_upgrades.push(state.handoff);
                    } else {
                        route.stage = RouteStage::AwaitingAckForLocalP2pGo(state);
                        self.routes.insert(id, route);
                    }
                }
                other => {
                    route.stage = other;
                    self.routes.insert(id, route);
                }
            }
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
        (1..=u8::MAX).find(|id| *id != self.root_ids.0
            && !self.routes.values().any(|route| route.local_id == *id))
            .context("WLAN 逻辑路由 ID 耗尽")
    }

    fn peer_id_available(&self, peer_id: u8) -> bool {
        peer_id != self.root_ids.1
            && !self.routes.values().any(|route| route.peer_id == Some(peer_id))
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
        &mut self, auth: &mut AuthenticatedWlan, account_uid: &str,
        local_info: &TrustedDeviceInfoFrame, registry: &ServiceRegistry,
        pending: &mut Option<PendingPluginChannel>,
        stop: &StopToken,
    ) -> Result<()> {
        let pending_ref = pending.as_ref().context("缺少待协商通道请求")?;
        ensure!(pending_ref.sender.is_current(), "出站发送队列已失效");
        ensure!(pending_ref.sender.mark_negotiating(), "出站发送租约已关闭");
        ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
        let spec = registry.admitted_spec(&pending_ref.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
        let profile = registry.wlan_profile(&pending_ref.service_name).context("缺少 WLAN 线路配置")?;
        let trust_level = profile.wire_trust(pending_ref.wire_trust)?;
        let client = ChannelRpcClient::new();
        let local_id = self.local_id()?;
        let connection_id = loop {
            let id = random_nonzero_u32();
            if id != self.root_ids.2 && !self.routes.contains_key(&id) {
                break id;
            }
        };
        let app_id = profile.app_id.as_deref().unwrap_or_else(|| pending_ref.service_name.split(':').next().unwrap_or(&pending_ref.service_name));
        let request = LogiConnRequestFrame {
            further_confirm: profile.further_confirm,
            service_name: pending_ref.service_name.clone(),
            private_data: client.connection_private_data_for_device(
                app_id, profile.platform_type, profile.proxy_conn_type,
                // 兼容身份可以单独调整可信设备分类，线路系统数据仍与认证类型一致。
                match &self.auth_ctx {
                    Some(ctx) => u16::try_from(ctx.identity.device_type),
                    None => u16::try_from(local_info.device_type),
                }.context("通道设备类型超出线路宽度")?,
            ),
            trust_level,
            timeout: profile.wire_timeout_ms,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let (peer_key_index, route_keys) = latest_outbound_d2d(auth, self.auth_ctx.as_ref(), stop)?;
        let outer = encode_client_subroute_open(
            local_id, connection_id, peer_key_index, account_uid,
            local_info, request.clone(), &route_keys,
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        let pending = pending.take().expect("待协商请求仍属于当前工作者");
        self.routes.insert(connection_id, Route {
            local_id, peer_id: None, service: spec.canonical_name,
            wire_service: pending.service_name, direction: ChannelDirection::Outbound,
            trust_level, compatible_socket_response: profile.compatible_socket_response,
            accept_p2p_upgrade_fallback: profile.accept_p2p_upgrade_fallback,
            wire_timeout_ms: profile.wire_timeout_ms,
            keys: route_keys,
            request: Some(request),
            used_fallback_auth: false,
            stage: RouteStage::AwaitingReciprocal(client), sender: Some(pending.sender),
            lease: None,
            alive: Arc::new(AtomicBool::new(true)), opened_at: Instant::now(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_logical(
        &mut self, auth: &mut AuthenticatedWlan, account_uid: &str,
        local_info: &TrustedDeviceInfoFrame, registry: &ServiceRegistry,
        logical: LogiConnFrame,
        stop: &StopToken,
    ) -> Result<Option<NegotiatedRpc>> {
        let peer_id = u8::try_from(logical.local_id)?;
        ensure!(peer_id != 0 && logical.logi_conn_id != 0, "无效逻辑路由 ID");
        let id = logical.logi_conn_id;
        ensure!(!self.direct_root || id == self.root_ids.2, "直接业务根不接受其他逻辑路由");
        let inner = if let Some(existing) = self.routes.get(&id) {
            ensure!(
                logical.remote_id == u32::from(existing.local_id)
                    || (matches!(
                        existing.stage,
                        RouteStage::AwaitingReciprocal(_)
                            | RouteStage::FallbackAuth(..)
                            | RouteStage::AwaitingRequest
                    ) && logical.remote_id == 0),
                "逻辑线路目的 ID 不匹配 (service={}, stage={})",
                existing.service, stage_name(&existing.stage)
            );
            if !existing.peer_id.map_or_else(|| self.peer_id_available(peer_id), |expected| expected == peer_id) {
                let control = decode_protocol_logical_frame(&logical, Some(&existing.keys)).ok();
                let frame = control.as_ref().and_then(|inner| inner.frame.as_ref());
                let status = match frame {
                    Some(Frame::Disconnect(disconnect)) => Some(disconnect.status),
                    _ => None,
                };
                bail!(
                    "逻辑线路对端 ID 不匹配 (service={}, stage={}, frame={}, status={:?}, expected={:?})",
                    existing.service, stage_name(&existing.stage), frame.map_or("unknown", frame_name),
                    status, existing.peer_id
                );
            }
            let route_keys = existing.keys.clone();
            let outbound_pending = existing.direction == ChannelDirection::Outbound
                && matches!(
                    existing.stage,
                    RouteStage::AwaitingReciprocal(_)
                        | RouteStage::FallbackAuth(..)
                        | RouteStage::AwaitingResponse(_)
                );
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
                let awaiting_server_available = matches!(
                    existing.stage,
                    RouteStage::AwaitingP2pServerAvailable(_)
                        | RouteStage::InboundAuth(InboundAuthTarget::P2pClient(_), _)
                );
                let allowed = (accept_p2p_upgrade_fallback
                    && is_benign_p2p_server_query(&inner.upgrade))
                    || (awaiting_server_available && is_p2p_server_available(&inner.upgrade));
                ensure!(allowed, "WLAN RPC 路由不得隐式切换介质");
            }
            inner
        } else {
            let inner = decode_protocol_logical_frame(&logical, Some(auth.keys()))?;
            if inner.upgrade.is_some() {
                let allow_upgrade_fallback = if let Some(Frame::SyncInfo(sync)) = &inner.frame {
                    registry
                        .wlan_profile(&sync.service_name)
                        .is_some_and(|profile| profile.accept_p2p_upgrade_fallback)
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
            ensure!(logical.remote_id == 0 && self.peer_id_available(peer_id), "新建逻辑线路 ID 冲突");
            ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
            let Some(Frame::SyncInfo(sync)) = inner.frame else { bail!("新建路由缺少 SyncInfo") };
            return self.accept_route(auth, account_uid, local_info, registry, peer_id, id, sync, stop);
        };

        if inner.frame.is_none() && inner.upgrade.is_some() {
            if is_p2p_server_available(&inner.upgrade) {
                ensure!(logical.encrypt, "拒绝未加密的 P2P ServerAvailable 升级帧");
                let mut route = self.routes.remove(&id).expect("已检查路由存在");
                let RouteStage::AwaitingP2pServerAvailable(request) =
                    std::mem::replace(&mut route.stage, RouteStage::Socket)
                else {
                    bail!("WLAN RPC 路由未处于等待 P2P ServerAvailable 阶段");
                };
                let config = extract_p2p_config(inner.upgrade)?;
                tracing::info!(
                    service = %route.service,
                    wire_service = %route.wire_service,
                    logi_conn_id = id,
                    "WLAN RPC 收到独立加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                );
                self.pending_p2p_upgrades.push(WlanP2pUpgrade {
                    peer_on_lan: self.peer_on_lan(auth),
                    service_name: route.service.clone(),
                    wire_service: route.wire_service.clone(),
                    local_id: route.local_id,
                    peer_id,
                    logi_conn_id: id,
                    keys: route.keys.clone(),
                    request,
                    config,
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
            let elapsed_ms =
                u64::try_from(route.opened_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            let was_socket_stage = matches!(route.stage, RouteStage::Socket | RouteStage::Proxy(_));
            let stage = stage_name(&route.stage);
            if let Some(lease) = &route.lease {
                lease.close_with_reason(CloseReason::PeerClosed);
            }
            if was_socket_stage && disconnect.status == 0 {
                tracing::debug!(
                    service = %route.service,
                    trust = route.trust_level,
                    logi_conn_id = id,
                    encrypted = logical.encrypt,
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
                    encrypted = logical.encrypt,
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
            return Ok(None);
        }
        let mut rejection = None;
        let mut keep_route = true;
        let auth_ctx = self.auth_ctx.clone();
        let p2p = self.p2p.clone();
        let host = self.host.clone();
        let local_device_type = auth_ctx
            .as_ref()
            .map(|ctx| ctx.identity.device_type)
            .unwrap_or_else(|| u32::try_from(local_info.device_type).unwrap_or_default());
        let mut p2p_handoff: Option<WlanP2pUpgrade> = None;
        let mut p2p_server_handoff: Option<WlanP2pServerUpgrade> = None;
        let result = (|| -> Result<Option<NegotiatedRpc>> {
            let mut job = None;
            registry.admitted_spec(&route.service, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
            let stage = std::mem::replace(&mut route.stage, RouteStage::Socket);
            match (stage, frame) {
            (RouteStage::AwaitingReciprocal(client), Frame::SyncInfo(sync)) => {
                let service_matches = sync.service_name == route.wire_service
                    || (!sync.service_name.is_empty()
                        && registry
                            .admitted_spec(
                                &sync.service_name,
                                AuthenticatedTrust::SameAccount,
                                MediumKind::Wlan,
                            )
                            .is_ok_and(|spec| spec.canonical_name == route.service));
                route.peer_id = Some(peer_id);
                if sync.device_key == 0 && sync.encrypted_cred.is_empty() {
                    ensure!(
                        sync.uid_feature
                            .as_ref()
                            .is_some_and(|uid| uid.matches_account_uid(account_uid)),
                        "逻辑 SyncInfo 账号不匹配"
                    );
                    ensure!(
                        sync.service_name.is_empty() || service_matches,
                        "回传 SyncInfo 服务或方向不匹配"
                    );
                    let ctx = auth_ctx
                        .as_ref()
                        .context("逻辑 SyncInfo 请求回退认证但缺少本机认证上下文")?;
                    let (fallback, first_outer) =
                        FallbackAuthState::start(&ctx.identity, route.local_id, peer_id, id)?;
                    send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &first_outer)?;
                    if let Some(embedded) = decode_sync_info_embedded_frame(&sync)? {
                        let Some(Frame::AuthHandshake(embedded_auth)) = embedded.frame else {
                            bail!("回退 SyncInfo 携带了未知内嵌帧");
                        };
                        route.stage = advance_fallback_auth(
                            auth,
                            &mut route,
                            client,
                            fallback,
                            embedded_auth,
                            peer_id,
                            id,
                            ctx,
                            stop,
                        )?;
                    } else {
                        route.stage = RouteStage::FallbackAuth(client, Box::new(fallback));
                    }
                } else {
                    validate_reciprocal_sync(&route.keys, auth.peer(), account_uid, &sync)?;
                    let service_ok = sync.service_name.is_empty() || service_matches;
                    let trust_ok = sync.trust_level == 0
                        || is_accepted_subroute_trust_level(sync.trust_level, route.trust_level);
                    let timeout_ok = sync.timeout == 0
                        || is_accepted_wire_timeout(sync.timeout, route.wire_timeout_ms);
                    ensure!(
                        service_ok && trust_ok && timeout_ok && sync.field8_unknown.is_empty(),
                        "回传 SyncInfo 服务或方向不匹配 (route_svc={}, sync_svc={}, sync_trust={}, route_trust={}, sync_timeout={}, f8_len={})",
                        route.service,
                        sync.service_name,
                        sync.trust_level,
                        route.trust_level,
                        sync.timeout,
                        sync.field8_unknown.len()
                    );
                    route.stage = RouteStage::AwaitingResponse(client);
                }
            }
            (RouteStage::FallbackAuth(client, fallback), Frame::AuthHandshake(auth_frame)) => {
                let ctx = auth_ctx
                    .as_ref()
                    .context("子路由回退认证缺少本机认证上下文")?;
                route.peer_id.get_or_insert(peer_id);
                route.stage = advance_fallback_auth(
                    auth,
                    &mut route,
                    client,
                    *fallback,
                    auth_frame,
                    peer_id,
                    id,
                    ctx,
                    stop,
                )?;
            }
            (RouteStage::AwaitingResponse(client), Frame::Response(response)) => {
                if response.status != 0 {
                    // HyperOS 在信任等级不匹配等拒绝场景（如 52019）可能返回明文非零 Response，保留错误码供上层回退重试。
                    rejection = Some(response.status);
                    bail!("对端拒绝逻辑路由应答 (status={}): {}", response.status, response.description);
                }
                ensure!(logical.encrypt, "拒绝未认证逻辑路由应答");
                let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0, private_data: Vec::new(), first_sequence: 0, options: None,
                });
                let outer = encode_protocol_miconnect_frame(
                    route.local_id, peer_id, id, &ack, Some(&route.keys),
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                if route.used_fallback_auth {
                    let req_port = client.peer_port_request_protocol()?;
                    let connected = encode_connected_payload_v2(peer_id, &req_port, &route.keys)?;
                    send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)?;
                }
                route.stage = RouteStage::AwaitingPort(client);
                if let (Some(peer), Some(lease_id)) = (auth.peer_identity(), lease_id.clone()) {
                    lease_id.confirmed();
                    self.route_events.push(EngineEvent::LogicalChannelConfirmed { peer, service_name: route.service.clone(), trust_level: route.trust_level, lease_id });
                }
            }
            (RouteStage::AwaitingReciprocal(_) | RouteStage::FallbackAuth(..), Frame::Response(response)) if response.status != 0 => {
                // 拒绝应答（含明文 52019 等错误码）可以先于对端回传 SyncInfo 或认证完成；成功应答仍须通过完整的加密与凭据检查。
                rejection = Some(response.status);
                bail!("对端拒绝逻辑路由请求 (status={}): {}", response.status, response.description);
            }
            (RouteStage::AwaitingRequest, Frame::Request(request)) => {
                ensure!(logical.encrypt, "拒绝未加密的入站子路由请求");
                let profile = registry
                    .wlan_profile(&route.service)
                    .context("缺少 WLAN 线路配置")?;
                match admit_and_respond_inbound_request(
                    auth,
                    registry,
                    local_info,
                    local_device_type,
                    p2p.as_ref(),
                    host.as_deref(),
                    &mut self.route_events,
                    &mut route,
                    &profile,
                    peer_id,
                    id,
                    request,
                    &upgrade,
                    "两阶段入站子路由",
                )? {
                    InboundRequestOutcome::DropRoute => keep_route = false,
                    InboundRequestOutcome::KeepRoute(next_job) => job = next_job,
                }
            }
            (RouteStage::AwaitingAckForLocalP2pGo(state), Frame::ResponseAck(ack)) => {
                ensure!(
                    logical.encrypt && ack.status == 0,
                    "对端拒绝或未认证本地 P2P GO 升级确认"
                );
                let outer = encode_protocol_miconnect_frame(
                    route.local_id,
                    peer_id,
                    id,
                    &upgrade_inner_frame(state.server_available),
                    Some(&route.keys),
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                tracing::info!(
                    service = %route.service,
                    wire_service = %route.wire_service,
                    logi_conn_id = id,
                    "WLAN RPC 收到加密 ResponseAck，已下发独立加密 ServerAvailable 并交接本地 Autonomous GO 会话"
                );
                p2p_server_handoff = Some(state.handoff);
                keep_route = false;
            }
            (RouteStage::AwaitingRequest, Frame::AuthHandshake(first)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, first)?;
                route.stage = RouteStage::InboundAuth(InboundAuthTarget::AwaitingRequest, state);
            }
            (RouteStage::AwaitingP2pServerAvailable(request), Frame::ResponseAck(ack)) => {
                ensure!(logical.encrypt && ack.status == 0, "对端拒绝或未认证 P2P 升级确认");
                if is_p2p_server_available(&upgrade) {
                    let config = extract_p2p_config(upgrade)?;
                    tracing::info!(
                        service = %route.service,
                        wire_service = %route.wire_service,
                        logi_conn_id = id,
                        "WLAN RPC 在 ResponseAck 中收到加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                    );
                    let interfaces = host.as_deref().map(HostAdapter::local_interfaces).unwrap_or_default();
                    p2p_handoff = Some(WlanP2pUpgrade {
                        peer_on_lan: crate::transport::p2p::session_peer_on_local_lan(
                            auth.transport(),
                            &interfaces,
                        ),
                        service_name: route.service.clone(),
                        wire_service: route.wire_service.clone(),
                        local_id: route.local_id,
                        peer_id,
                        logi_conn_id: id,
                        keys: route.keys.clone(),
                        request,
                        config,
                    });
                    keep_route = false;
                } else {
                    // 部分对端先回普通 ResponseAck，再发送独立的 ServerAvailable 帧。
                    route.stage = RouteStage::AwaitingP2pServerAvailable(request);
                }
            }
            (RouteStage::AwaitingP2pServerAvailable(request), Frame::AuthHandshake(first)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, first)?;
                route.request = Some(request.clone());
                route.stage = RouteStage::InboundAuth(InboundAuthTarget::P2pClient(request), state);
            }
            (RouteStage::PreparingLocalP2pGo(prep), Frame::AuthHandshake(first)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, first)?;
                // 保持后台 Autonomous GO 建组线程继续运行，不中断已启动的建组流程；
                // 认证期间 poll_local_p2p_go_routes 会跳过 InboundAuth，避免用旧密钥发包。
                route.request = Some(prep.request.clone());
                route.stage =
                    RouteStage::InboundAuth(InboundAuthTarget::PreparingLocalGo(prep), state);
            }
            (RouteStage::AwaitingAckForLocalP2pGo(go_state), Frame::AuthHandshake(first)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, first)?;
                // 认证期间暂停 400ms 宽限期计时，待换钥完成后再按新密钥续发。
                route.request = Some(go_state.handoff.request.clone());
                route.stage =
                    RouteStage::InboundAuth(InboundAuthTarget::AwaitingLocalGoAck(go_state), state);
            }
            (RouteStage::AwaitingAck(server), Frame::AuthHandshake(first))
                if route.request.is_some() && route.direction == ChannelDirection::Inbound =>
            {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, first)?;
                route.stage =
                    RouteStage::InboundAuth(InboundAuthTarget::WlanServer(server), state);
            }
            (RouteStage::InboundAuth(target, mut state), Frame::AuthHandshake(next)) => {
                let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
                state.advance(auth, route.local_id, route_peer_id, id, &route.service, &mut route.keys, next)?;
                route.stage = RouteStage::InboundAuth(target, state);
            }
            (RouteStage::InboundAuth(target, state), Frame::Request(request)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                ensure!(logical.encrypt, "拒绝未加密的入站认证后续请求");
                if let Some(original) = route.request.take() {
                    ensure!(request == original, "入站回退认证后请求发生变化");
                }
                state.finish(auth.peer(), &request, ctx, stop)?;
                match target {
                    InboundAuthTarget::WlanServer(server) => {
                        send_subroute_accept_response_with_upgrade(
                            auth.transport(),
                            route.local_id,
                            peer_id,
                            id,
                            &route.keys,
                            None,
                        )?;
                        tracing::info!(service = %route.service, "WLAN 入站设备认证完成，已应答重发请求，等待确认");
                        route.request = request.further_confirm.then_some(request);
                        route.stage = RouteStage::AwaitingAck(server);
                    }
                    InboundAuthTarget::PreparingLocalGo(mut prep) => {
                        prep.request = request;
                        if let Some(q) = upgrade.as_ref().and_then(|u| u.server_query.clone()) {
                            prep.server_query = Some(q);
                        }
                        tracing::info!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            "WLAN 入站设备认证完成，恢复等待后台本地 Autonomous GO 建组就绪"
                        );
                        route.stage = RouteStage::PreparingLocalP2pGo(prep);
                    }
                    InboundAuthTarget::AwaitingLocalGoAck(mut go_state) => {
                        go_state.handoff.keys = route.keys.clone();
                        go_state.handoff.request = request.clone();
                        send_subroute_accept_response_with_upgrade(
                            auth.transport(),
                            route.local_id,
                            peer_id,
                            id,
                            &route.keys,
                            None,
                        )?;
                        if !request.further_confirm {
                            let outer = encode_protocol_miconnect_frame(
                                route.local_id,
                                peer_id,
                                id,
                                &upgrade_inner_frame(go_state.server_available),
                                Some(&route.keys),
                            )?;
                            send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                "WLAN 入站设备认证完成，已用新密钥发送 Response(0) 与独立加密 ServerAvailable"
                            );
                            p2p_server_handoff = Some(go_state.handoff);
                            keep_route = false;
                        } else {
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                "WLAN 入站设备认证完成，已用新密钥重发 Response(0)，等待 ResponseAck"
                            );
                            go_state.sent_at = Instant::now();
                            route.stage = RouteStage::AwaitingAckForLocalP2pGo(go_state);
                        }
                    }
                    InboundAuthTarget::AwaitingRequest | InboundAuthTarget::P2pClient(_) => {
                        let profile = registry
                            .wlan_profile(&route.service)
                            .context("缺少 WLAN 线路配置")?;
                        match admit_and_respond_inbound_request(
                            auth,
                            registry,
                            local_info,
                            local_device_type,
                            p2p.as_ref(),
                            host.as_deref(),
                            &mut self.route_events,
                            &mut route,
                            &profile,
                            peer_id,
                            id,
                            request,
                            &upgrade,
                            "两阶段入站设备认证后",
                        )? {
                            InboundRequestOutcome::DropRoute => keep_route = false,
                            InboundRequestOutcome::KeepRoute(next_job) => job = next_job,
                        }
                    }
                }
            }
            (RouteStage::InboundAuth(target, state), Frame::ResponseAck(ack)) => {
                let ctx = auth_ctx.as_ref().context("入站快速连接回退缺少认证上下文")?;
                ensure!(logical.encrypt && ack.status == 0, "对端拒绝或未认证逻辑路由确认");
                if matches!(
                    target,
                    InboundAuthTarget::AwaitingRequest | InboundAuthTarget::PreparingLocalGo(_)
                ) {
                    bail!("入站回退认证尚未发送 Response，拒绝提前确认");
                }
                let original = route.request.take().context("入站认证缺少原始请求")?;
                state.finish(auth.peer(), &original, ctx, stop)?;
                match target {
                    InboundAuthTarget::WlanServer(server) => {
                        tracing::info!(service = %route.service, "WLAN 入站设备认证完成，收到加密确认");
                        route.stage = RouteStage::AwaitingAck(server);
                        job = start_accept_or_defer_job(auth, &mut route, registry)?;
                    }
                    InboundAuthTarget::AwaitingLocalGoAck(mut go_state) => {
                        go_state.handoff.keys = route.keys.clone();
                        let outer = encode_protocol_miconnect_frame(
                            route.local_id,
                            peer_id,
                            id,
                            &upgrade_inner_frame(go_state.server_available),
                            Some(&route.keys),
                        )?;
                        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                        tracing::info!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            "WLAN 入站设备认证完成并收到新密钥 ResponseAck，已下发独立加密 ServerAvailable"
                        );
                        p2p_server_handoff = Some(go_state.handoff);
                        keep_route = false;
                    }
                    InboundAuthTarget::P2pClient(orig_req) => {
                        if is_p2p_server_available(&upgrade) {
                            let config = extract_p2p_config(upgrade)?;
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                "WLAN 入站设备认证完成并在 ResponseAck 中收到加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                            );
                            let interfaces = host.as_deref().map(HostAdapter::local_interfaces).unwrap_or_default();
                            p2p_handoff = Some(WlanP2pUpgrade {
                                peer_on_lan: crate::transport::p2p::session_peer_on_local_lan(
                                    auth.transport(),
                                    &interfaces,
                                ),
                                service_name: route.service.clone(),
                                wire_service: route.wire_service.clone(),
                                local_id: route.local_id,
                                peer_id,
                                logi_conn_id: id,
                                keys: route.keys.clone(),
                                request: orig_req,
                                config,
                            });
                            keep_route = false;
                        } else {
                            route.stage = RouteStage::AwaitingP2pServerAvailable(orig_req);
                        }
                    }
                    InboundAuthTarget::AwaitingRequest | InboundAuthTarget::PreparingLocalGo(_) => {
                        unreachable!("已在上方提前拒绝")
                    }
                }
            }
            (RouteStage::AwaitingAck(server), Frame::ResponseAck(ack)) => {
                ensure!(logical.encrypt && ack.status == 0, "对端拒绝或未认证逻辑路由确认");
                route.stage = RouteStage::AwaitingAck(server);
                job = start_accept_or_defer_job(auth, &mut route, registry)?;
            }
            (RouteStage::AwaitingChannelProtocol, Frame::ResponseAck(ack))
                if logical.encrypt && ack.status == 0 =>
            {
                route.stage = RouteStage::AwaitingChannelProtocol;
            }
            (RouteStage::Socket, Frame::ResponseAck(ack)) if logical.encrypt && ack.status == 0 => {
                route.stage = RouteStage::Socket;
            }
            (RouteStage::Proxy(active), Frame::ResponseAck(ack))
                if logical.encrypt && ack.status == 0 =>
            {
                route.stage = RouteStage::Proxy(active);
            }
            (unexpected_stage, unexpected_frame) => {
                // 不能把未知或迟到的认证帧当成已认证确认；仅记录可公开的拒绝类型，便于区分对端拒绝与本端阶段错误。
                let auth_alert = match &unexpected_frame {
                    Frame::AuthHandshake(frame) => super::client_auth::handshake_alert(&frame.data),
                    _ => None,
                };
                bail!(
                    "逻辑子路由协商阶段不匹配 (service={}, stage={}, frame={}, encrypted={}, auth_alert={:?})",
                    route.service, stage_name(&unexpected_stage), frame_name(&unexpected_frame), logical.encrypt, auth_alert
                );
            }
            }
            Ok(job)
        })();
        match result {
            Ok(job) => {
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
                    self.route_failed(auth, route.service.clone(), route.trust_level, rejection, error.to_string(), lease_id);
                }
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_route(
        &mut self, auth: &mut AuthenticatedWlan, account_uid: &str,
        local_info: &TrustedDeviceInfoFrame, registry: &ServiceRegistry,
        peer_id: u8, id: u32, sync: LogiConnSyncInfoFrame,
        stop: &StopToken,
    ) -> Result<Option<NegotiatedRpc>> {
        let resolution = resolve_inbound_sync(auth, account_uid, &sync, self.auth_ctx.as_ref(), stop)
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
            .admitted_spec(&sync.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)
            .with_context(|| format!("服务未准入: {}", sync.service_name))?;
        let profile = registry
            .wlan_profile(&sync.service_name)
            .with_context(|| format!("缺少 WLAN 线路配置: {}", sync.service_name))?;
        let local_id = self.local_id()?;
        let credential = local_info.trusted_group.as_ref()
            .context("缺少本机可信设备凭据")?.encode_to_vec();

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
                        accept_p2p_upgrade_fallback: profile.accept_p2p_upgrade_fallback,
                        wire_timeout_ms: sync_timeout,
                        keys: route_keys,
                        request: None,
                        used_fallback_auth: false,
                        stage: RouteStage::AwaitingRequest,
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
                profile
                    .wire_trust(Some(sync.trust_level))
                    .with_context(|| format!("SyncInfo 信任等级不被允许: service={} sync_trust={}", sync.service_name, sync.trust_level))?;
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
                    local_id, peer_id, id, account_uid, &sync.service_name,
                    local_key_index, &credential, &route_keys, sync.timeout, sync.trust_level,
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
                let mut route = Route {
                    local_id,
                    peer_id: Some(peer_id),
                    service: spec.canonical_name,
                    wire_service: sync.service_name,
                    direction: ChannelDirection::Inbound,
                    trust_level: sync.trust_level,
                    compatible_socket_response: false,
                    accept_p2p_upgrade_fallback: profile.accept_p2p_upgrade_fallback,
                    wire_timeout_ms: sync.timeout,
                    keys: route_keys,
                    request: None,
                    used_fallback_auth: false,
                    stage: RouteStage::AwaitingRequest,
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
            route.local_id == destination
                && matches!(
                    route.stage,
                    RouteStage::AwaitingChannelProtocol | RouteStage::Proxy(_)
                )
        }) {
            let mut route = self.routes.remove(&id).expect("已检查路由存在");
            let outcome =
                handle_inbound_channel_payload(auth, &mut route, registry, data_type, encrypted, body);
            let keep = route.alive.load(Ordering::Acquire);
            if keep {
                self.routes.insert(id, route);
            }
            return outcome;
        }
        let Some((&id, _)) = self.routes.iter().find(|(_, route)| route.local_id == destination && matches!(route.stage, RouteStage::AwaitingPort(_))) else {
            return Ok(None);
        };
        let mut route = self.routes.remove(&id).expect("已检查路由存在");
        let lease_id = route.sender.as_ref().map(|sender| sender.sender().lease_id());
        let RouteStage::AwaitingPort(client) = &route.stage else { return Ok(None); };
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
            let kind = SocketJobKind::Connect(client.clone(), clear, route.compatible_socket_response);
            Ok(complete_route(&mut route, peer_ip, kind))
        })();
        match result {
            Ok(job) => {
                self.routes.insert(id, route);
                Ok(Some(job))
            }
            Err(error) => {
                if let Some(lease_id) = lease_id {
                    self.route_failed(auth, route.service.clone(), route.trust_level, None, error.to_string(), lease_id);
                }
                Err(error)
            }
        }
    }
}

enum InboundRequestOutcome {
    DropRoute,
    KeepRoute(Option<NegotiatedRpc>),
}

fn extract_p2p_config(
    upgrade: Option<LogiConnUpgradeFrame>,
) -> Result<crate::wire::netbus_frame::WifiP2pConfig> {
    upgrade
        .and_then(|frame| frame.server_available)
        .and_then(|available| available.server_config)
        .and_then(|config| config.wifi_p2p_config)
        .ok_or_else(|| anyhow::anyhow!("P2P ServerAvailable 缺少 Wi-Fi Direct 入组配置"))
}

/// 校验入站 `Request` 的服务名、信任等级、超时与介质参数；不提前绑定数据 Socket，
/// 以便 `52020` 同网回退或 P2P 升级路径按需处理 `private_data`（含 `NfcShareClientInfo` JSON）。
#[allow(clippy::too_many_arguments)]
fn validate_inbound_request_params(
    registry: &ServiceRegistry,
    sync_service: &str,
    canonical_service: &str,
    profile: &WlanChannelProfile,
    sync_timeout: u32,
    sync_trust: u32,
    request: &LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
) -> Result<()> {
    validate_request(request, false, |service| {
        service == sync_service
            || registry
                .admitted_spec(service, AuthenticatedTrust::SameAccount, MediumKind::Wlan)
                .is_ok_and(|matched| matched.canonical_name == canonical_service)
    })
    .map_err(|_| {
        anyhow::anyhow!(
            "逻辑 Request 与 SyncInfo 不匹配 (sync_svc={}, req_svc={})",
            sync_service,
            request.service_name
        )
    })?;
    profile.wire_trust(Some(request.trust_level)).with_context(|| {
        format!(
            "Request 信任等级不被允许: service={} req_trust={}",
            request.service_name, request.trust_level
        )
    })?;
    ensure!(
        is_accepted_wire_timeout(request.timeout, profile.wire_timeout_ms)
            && is_accepted_route_request_params(request, upgrade, profile, false),
        "逻辑 Request 参数不符合已声明 WLAN 策略 (service={}, conn_type={}, sync_timeout={}, req_timeout={}, sync_trust={}, req_trust={}, has_upgrade={}, options_len={})",
        request.service_name,
        request.request_conn_type,
        sync_timeout,
        request.timeout,
        sync_trust,
        request.trust_level,
        upgrade.is_some(),
        request.options.len()
    );
    Ok(())
}

/// 统一处理已解密入站 `Request`：
/// 1. 命中同网 `52020` 快速回退策略时仅拒绝该 P2P 子路由，保留父级 MessageCenter 会话；
/// 2. 命中本地 Autonomous GO 策略时启动非阻塞后台建组（成功后发 `Response(0)` + `ServerAvailable`，失败回落客户端模式）；
/// 3. 命中 P2P 客户端升级策略时回发 `ServerQuery` 能力应答并转入 `AwaitingP2pServerAvailable`；
/// 4. 其余按普通 WLAN 逻辑路由绑定独立 KCP 数据 Socket。
#[allow(clippy::too_many_arguments)]
fn admit_and_respond_inbound_request(
    auth: &mut AuthenticatedWlan,
    registry: &ServiceRegistry,
    local_info: &TrustedDeviceInfoFrame,
    local_device_type: u32,
    p2p: Option<&Arc<P2pPolicy>>,
    host: Option<&dyn HostAdapter>,
    route_events: &mut Vec<EngineEvent>,
    route: &mut Route,
    profile: &WlanChannelProfile,
    peer_id: u8,
    id: u32,
    request: LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
    stage_label: &str,
) -> Result<InboundRequestOutcome> {
    validate_inbound_request_params(
        registry,
        &route.wire_service,
        &route.service,
        profile,
        route.wire_timeout_ms,
        route.trust_level,
        &request,
        upgrade,
    )?;
    let probing = profile.lan_fallback_probe_wire_service.as_deref() == Some(&route.wire_service);
    if probing {
        tracing::info!(
            wire_service = %route.wire_service,
            logi_conn_id = id,
            conn_type = request.request_conn_type,
            stage = stage_label,
            "WLAN RPC 同网回退试探收到已认证请求"
        );
    }
    if let Some(reject_52020) = try_lan_fallback_response(
        &route.wire_service,
        profile,
        &request,
        local_info,
        auth,
        p2p.map(Arc::as_ref),
        host,
    ) {
        let outer = encode_protocol_miconnect_frame(
            route.local_id,
            peer_id,
            id,
            &reject_52020,
            Some(&route.keys),
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        tracing::info!(
            service = %route.service,
            wire_service = %route.wire_service,
            logi_conn_id = id,
            status = p2p_upgrade::CHANNEL_NOT_SUPPORTED,
            probing,
            "WLAN RPC 已回复 52020，等待对端重新申请局域网通道"
        );
        if let Some(peer) = auth.peer_identity() {
            route_events.push(EngineEvent::InboundLanFallbackTriggered {
                peer,
                service_name: route.service.clone(),
                wire_service: route.wire_service.clone(),
            });
        }
        return Ok(InboundRequestOutcome::DropRoute);
    }
    match decide_inbound_p2p_upgrade(profile, &route.wire_service, p2p.map(Arc::as_ref), host, &request, upgrade, local_info, auth) {
        InboundP2pDecision::PrepareLocalGo {
            peer_on_lan,
            server_query,
        } => {
            let p2p_arc = p2p.expect("PrepareLocalGo 必须具备 P2pPolicy");
            let prep_stop = StopToken::default();
            match spawn_local_p2p_go_prep(
                Arc::clone(p2p_arc),
                request.service_name.clone(),
                peer_on_lan,
                server_query.clone(),
                local_device_type,
                prep_stop.clone(),
            ) {
                Ok((rx, holder)) => {
                    route.trust_level = request.trust_level;
                    route.wire_timeout_ms = request.timeout;
                    route.request = None;
                    let conn_type = request.request_conn_type;
                    route.stage = RouteStage::PreparingLocalP2pGo(Box::new(PreparingLocalP2pGo {
                        request,
                        server_query,
                        peer_on_lan,
                        started_at: Instant::now(),
                        prep_stop,
                        rx,
                        holder: Some(holder),
                    }));
                    tracing::info!(
                        service = %route.service,
                        wire_service = %route.wire_service,
                        logi_conn_id = id,
                        conn_type,
                        stage = stage_label,
                        "WLAN RPC 已启动后台本地 Autonomous GO 建组，待就绪后再回复 Response"
                    );
                    return Ok(InboundRequestOutcome::KeepRoute(None));
                }
                Err(error) => {
                    tracing::warn!(
                        service = %route.service,
                        logi_conn_id = id,
                        %error,
                        "启动本地 Autonomous GO 建组线程失败，按策略评估同网 52020 回退或客户端入组"
                    );
                    if let Some(reject_52020) = try_lan_fallback_response(
                        &route.wire_service,
                        profile,
                        &request,
                        local_info,
                        auth,
                        Some(p2p_arc.as_ref()),
                        host,
                    ) {
                        let outer = encode_protocol_miconnect_frame(
                            route.local_id,
                            peer_id,
                            id,
                            &reject_52020,
                            Some(&route.keys),
                        )?;
                        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                        if let Some(peer) = auth.peer_identity() {
                            route_events.push(EngineEvent::InboundLanFallbackTriggered {
                                peer,
                                service_name: route.service.clone(),
                                wire_service: route.wire_service.clone(),
                            });
                        }
                        return Ok(InboundRequestOutcome::DropRoute);
                    }
                    if p2p_arc.allow_client_join_for_service(&request.service_name, peer_on_lan) {
                        let upgrade_reply = p2p_arc.build_p2p_upgrade_reply_for_query(
                            server_query.as_ref(),
                            &local_info.ip,
                        );
                        send_subroute_accept_response_with_upgrade(
                            auth.transport(),
                            route.local_id,
                            peer_id,
                            id,
                            &route.keys,
                            Some(upgrade_reply),
                        )?;
                        route.trust_level = request.trust_level;
                        route.wire_timeout_ms = request.timeout;
                        route.request = None;
                        route.stage = RouteStage::AwaitingP2pServerAvailable(request);
                        return Ok(InboundRequestOutcome::KeepRoute(None));
                    }
                    // 未授权客户端切网入组时立即丢弃升级路由，绝不回发 can_be_client = true。
                    return Ok(InboundRequestOutcome::DropRoute);
                }
            }
        }
        InboundP2pDecision::ClientReply(upgrade_reply) => {
            send_subroute_accept_response_with_upgrade(
                auth.transport(),
                route.local_id,
                peer_id,
                id,
                &route.keys,
                Some(upgrade_reply),
            )?;
            route.trust_level = request.trust_level;
            route.wire_timeout_ms = request.timeout;
            route.request = None;
            let conn_type = request.request_conn_type;
            route.stage = RouteStage::AwaitingP2pServerAvailable(request);
            tracing::info!(
                service = %route.service,
                wire_service = %route.wire_service,
                logi_conn_id = id,
                conn_type,
                stage = stage_label,
                "WLAN RPC 已应答 P2P ServerQuery，等待对端下发 ServerAvailable"
            );
            return Ok(InboundRequestOutcome::KeepRoute(None));
        }
        InboundP2pDecision::None => {}
    }
    let server = parse_inbound_channel_server(&request.private_data, &route.service, registry)?;
    send_subroute_accept_response_with_upgrade(
        auth.transport(),
        route.local_id,
        peer_id,
        id,
        &route.keys,
        None,
    )?;
    let further_confirm = request.further_confirm;
    let conn_type = request.request_conn_type;
    let has_channel_request = server.is_some();
    route.trust_level = request.trust_level;
    route.wire_timeout_ms = request.timeout;
    route.request = further_confirm.then_some(request);
    route.stage = if further_confirm || has_channel_request {
        RouteStage::AwaitingAck(server)
    } else {
        RouteStage::AwaitingChannelProtocol
    };
    tracing::info!(
        service = %route.service,
        wire_service = %route.wire_service,
        logi_conn_id = id,
        further_confirm,
        conn_type,
        has_channel_request,
        has_server_query = upgrade.is_some(),
        stage = stage_label,
        "WLAN RPC 已应答入站子路由请求"
    );
    let job = if further_confirm {
        None
    } else {
        start_accept_or_defer_job(auth, route, registry)?
    };
    Ok(InboundRequestOutcome::KeepRoute(job))
}

#[allow(clippy::too_many_arguments)]
fn advance_fallback_auth(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    client: ChannelRpcClient,
    mut fallback: FallbackAuthState,
    auth_frame: crate::wire::netbus_frame::AuthHandshakeFrame,
    peer_id: u8,
    connection_id: u32,
    auth_ctx: &SubrouteAuthContext,
    stop: &StopToken,
) -> Result<RouteStage> {
    let (reply_outer, progress) = fallback.advance(
        auth_frame,
        auth.peer(),
        (route.local_id, peer_id, connection_id),
        auth_ctx,
        stop,
    )?;
    if let Some(outer) = reply_outer {
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
    }
    match progress {
        FallbackProgress::InProgress => Ok(RouteStage::FallbackAuth(client, Box::new(fallback))),
        FallbackProgress::Completed(new_keys) => {
            route.keys = new_keys;
            route.used_fallback_auth = true;
            let req = route
                .request
                .clone()
                .context("子路由回退认证缺少原始请求")?;
            let outer = encode_protocol_miconnect_frame(
                route.local_id,
                peer_id,
                connection_id,
                &request_inner_frame(req),
                Some(&route.keys),
            )?;
            send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
            Ok(RouteStage::AwaitingResponse(client))
        }
    }
}

fn start_accept_or_defer_job(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    registry: &ServiceRegistry,
) -> Result<Option<NegotiatedRpc>> {
    route.request = None;
    let server = match std::mem::replace(&mut route.stage, RouteStage::AwaitingChannelProtocol) {
        RouteStage::AwaitingAck(server) => server,
        RouteStage::AwaitingChannelProtocol => None,
        other => {
            route.stage = other;
            bail!("入站逻辑路由未就绪");
        }
    };
    match server {
        Some(server) => Ok(Some(activate_inbound_server(
            auth,
            route,
            server,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            registry,
        )?)),
        None => {
            route.stage = RouteStage::AwaitingChannelProtocol;
            Ok(None)
        }
    }
}

fn complete_route(route: &mut Route, peer_ip: IpAddr, kind: SocketJobKind) -> NegotiatedRpc {
    if !matches!(route.stage, RouteStage::Proxy(_)) {
        route.stage = RouteStage::Socket;
    }
    route.lease = route.sender.as_ref().map(PluginRouteGuard::sender);
    NegotiatedRpc {
        service_name: route.service.clone(),
        direction: route.direction,
        trust_level: route.trust_level,
        sender: route.sender.take(),
        alive: route.alive.clone(),
        job: RpcSocketJob { kind, peer_ip, alive: route.alive.clone() },
    }
}

fn send_packet(auth: &mut AuthenticatedWlan, data_type: u8, outer: &[u8]) -> Result<()> {
    auth.transport().send_message(&encode_trans_packet(data_type, outer)?)
}

fn handle_physical(auth: &mut AuthenticatedWlan, payload: &[u8]) -> Result<()> {
    let outer = decode_miconnect_frame(payload)?;
    let Some(physical) = outer.frame_v0.and_then(|v| v.phys_conn_frame) else { return Ok(()); };
    match physical.frame {
        Some(phys_conn_frame::Frame::KeepAliveRequest(request)) => {
            auth.transport().send_message(&encode_keepalive_response(&request)?)?;
        }
        Some(phys_conn_frame::Frame::DisconnectRequest(request)) => {
            auth.transport().send_message(&encode_disconnect_response(&request)?)?;
            bail!("WLAN 对端关闭物理连接");
        }
        _ => {}
    }
    Ok(())
}

/// 为测试端 `auth` 分配 `N` 个不与本端根线路 `route_ids().0` 冲突的非零子路由 `local_id`。
#[cfg(test)]
fn test_subroute_local_ids<const N: usize>(auth: &AuthenticatedWlan) -> [u8; N] {
    let root_local = auth.route_ids().0;
    let mut iter = (1..=u8::MAX).filter(|&id| id != root_local);
    std::array::from_fn(|_| iter.next().expect("测试子路由 local_id 耗尽"))
}

/// 按 `auth` 记录的对端根线路 `route_ids().1` 分配 `N` 个不冲突的模拟对端子路由 `peer_id`。
#[cfg(test)]
fn test_peer_subroute_ids<const N: usize>(auth: &AuthenticatedWlan) -> [u8; N] {
    let root_peer = auth.route_ids().1;
    let mut iter = (1..=u8::MAX).filter(|&id| id != root_peer);
    std::array::from_fn(|_| iter.next().expect("测试对端子路由 peer_id 耗尽"))
}

/// 分配 `N` 个从 `base` 起递增且不与根线路 `route_ids().2` 冲突的非零 `logi_conn_id`。
#[cfg(test)]
fn test_subroute_conn_ids<const N: usize>(auth: &AuthenticatedWlan, base: u32) -> [u32; N] {
    let root_conn = auth.route_ids().2;
    let mut iter = (base..=u32::MAX).filter(|&id| id != 0 && id != root_conn);
    std::array::from_fn(|_| iter.next().expect("测试子路由 logi_conn_id 耗尽"))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod local_close_reap_tests {
    use super::*;
    use crate::{
        channel_rpc::{
            receive_encrypted_business_packet_with_fallback, send_encrypted_packet,
            unwrap_packet_bytes, wrap_packet_bytes,
        },
        identity::{
            bootstrap::BootstrapPaths,
            cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity},
        },
        netbus::session_registry::{PluginRoutes, RoutePolicy},
        sdk::{
            ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler, ServiceSpec,
            TrustPolicy,
        },
        session::{
            identity::IdentityStores,
            wlan_auth::{accept_authenticated, connect_authenticated},
        },
        transport::p2p::P2pPolicy,
        wire::{
            kcp::XiaomiKcpListener,
            sync_frame::{
                build_same_account_certificate_credential, TrustedGroupInfoFrame,
                SAME_ACCOUNT_TRUSTED_TYPE,
            },
        },
    };
    use std::{sync::mpsc, thread};

    const REAP_SERVICE: &str = "fixture.pkg:fixture-reap-rpc";

    struct NoopHandler;
    impl RpcChannelHandler for NoopHandler {
        fn on_message(&self, _: &ChannelContext, _: &[u8]) -> Result<Vec<Vec<u8>>> {
            unreachable!("逻辑协商不得直接调用业务处理器");
        }
    }

    fn test_local_info(identity: &DeviceIdentity) -> TrustedDeviceInfoFrame {
        TrustedDeviceInfoFrame {
            trusted_group: Some(TrustedGroupInfoFrame {
                trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
                same_account_credential: build_same_account_certificate_credential(identity)
                    .unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn test_registry() -> ServiceRegistry {
        let registry = ServiceRegistry::default();
        registry
            .register_rpc(
                ServiceSpec {
                    canonical_name: REAP_SERVICE.into(),
                    aliases: vec![],
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy: TrustPolicy::SameAccount,
                        medium_policy: MediumPolicy::WlanOnly,
                        idle_timeout: Duration::from_secs(30),
                    },
                    mdns_extensions: vec![],
                },
                Arc::new(NoopHandler),
            )
            .unwrap();
        registry
    }

    #[test]
    fn closing_sender_in_awaiting_reciprocal_reaps_route_immediately_and_allows_clean_reopen() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!(
            "sdk-rpc-reap-local-close-{}",
            uuid::Uuid::new_v4()
        ));
        let server_dir = root.join("server");
        let client_dir = root.join("client");
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();
        let (release_server_tx, release_server_rx) = mpsc::channel();
        let (server_ready_tx, server_ready_rx) = mpsc::channel();

        let server = thread::spawn(move || {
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
            // 故意延迟消费首个出站子路由，验证客户端本地关闭租约后能在下一轮 poll 立即回收。
            release_server_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            thread::sleep(Duration::from_millis(20));
            let _ = auth.poll_messages();
            server_ready_tx.send(()).unwrap();

            let mut session = WlanRpcSession::new(&auth);
            let info = test_local_info(&server_identity);
            let reg = test_registry();
            let deadline = Instant::now() + Duration::from_secs(5);
            let job = loop {
                let jobs = session
                    .poll(
                        &mut auth,
                        &server_identity.uid,
                        &info,
                        &reg,
                        Vec::new(),
                        &server_stop,
                    )
                    .unwrap();
                if let Some(job) = jobs.into_iter().next() {
                    break job;
                }
                assert!(Instant::now() < deadline, "服务端等待新子路由协商超时");
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(job.service_name, REAP_SERVICE);
            let mut data = job.job.complete(&server_stop).unwrap();
            let message = receive_encrypted_business_packet_with_fallback(
                &mut data.session,
                &data.transport_key,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(unwrap_packet_bytes(&message).unwrap(), b"fixture-reopened");
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir),
            &client_identity,
            client_stop.clone(),
        )
        .unwrap();
        let mut auth = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &client_stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let peer = auth.peer_identity().unwrap();
        let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
        let info = test_local_info(&client_identity);
        let reg = test_registry();
        let mut session = WlanRpcSession::new(&auth);

        // 发起第一条出站子路由并确认停留在 AwaitingReciprocal。
        let first_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
        let first_sender = first_guard.sender();
        let jobs = session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                vec![PendingPluginChannel {
                    service_name: REAP_SERVICE.into(),
                    sender: first_guard,
                    wire_trust: None,
                }],
                &client_stop,
            )
            .unwrap();
        assert!(jobs.is_empty());
        assert_eq!(session.routes.len(), 1);
        assert!(matches!(
            session.routes.values().next().unwrap().stage,
            RouteStage::AwaitingReciprocal(_)
        ));

        // 本地关闭未应答租约后，下一次 poll 必须立即移除该路由，不得悬空等待 30 秒 OPEN_TIMEOUT。
        first_sender.close();
        let jobs = session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                Vec::new(),
                &client_stop,
            )
            .unwrap();
        assert!(jobs.is_empty());
        assert!(session.routes.is_empty(), "本地关闭的未应答出站子路由应立即回收");
        assert!(
            session.take_route_events().is_empty(),
            "本地主动关闭未应答子路由不应产生误报失败事件"
        );

        // 回收后立即重新发起新的出站子路由，应能正常完成握手并收发业务数据。
        release_server_tx.send(()).unwrap();
        server_ready_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        let second_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
        let mut pending = vec![PendingPluginChannel {
            service_name: REAP_SERVICE.into(),
            sender: second_guard,
            wire_trust: None,
        }];
        let deadline = Instant::now() + Duration::from_secs(5);
        let job = loop {
            let jobs = session
                .poll(
                    &mut auth,
                    &client_identity.uid,
                    &info,
                    &reg,
                    std::mem::take(&mut pending),
                    &client_stop,
                )
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                break job;
            }
            assert!(Instant::now() < deadline, "重开出站子路由协商超时");
            thread::sleep(Duration::from_millis(5));
        };
        let mut data = job.job.complete(&client_stop).unwrap();
        send_encrypted_packet(
            &mut data.session,
            &data.transport_key,
            &wrap_packet_bytes(b"fixture-reopened").unwrap(),
        )
        .unwrap();
        data.session
            .wait_send_drained(Duration::from_secs(2))
            .unwrap();

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn socket_disconnect_status_zero_closes_lease_without_failure_while_handshake_disconnect_fails()
    {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!(
            "sdk-rpc-disconnect-stage-{}",
            uuid::Uuid::new_v4()
        ));
        let server_dir = root.join("server");
        let client_dir = root.join("client");
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();
        let (part1_done_tx, part1_done_rx) = mpsc::channel();
        let (send_socket_disc_tx, send_socket_disc_rx) = mpsc::channel();

        let server = thread::spawn(move || {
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

            // 阶段 1：收到首个出站 SyncInfo 后，直接回复 Disconnect(status=0) 模拟握手阶段断开。
            let first_logical = loop {
                let msg = auth
                    .transport()
                    .receive_message(Duration::from_secs(5))
                    .unwrap();
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    let mut frames = decode_miconnect_frame(pkt.payload)
                        .unwrap()
                        .frame_v0
                        .unwrap()
                        .logi_conn_frames;
                    if let Some(frame) = frames.pop() {
                        break frame;
                    }
                }
            };
            let client_local_id = u8::try_from(first_logical.local_id).unwrap();
            let server_local_id = if auth.route_ids().0 == 10 { 11 } else { 10 };
            let disc = crate::wire::netbus_frame::disconnect_inner_frame(Default::default());
            let disc_outer = encode_protocol_miconnect_frame(
                server_local_id,
                client_local_id,
                first_logical.logi_conn_id,
                &disc,
                Some(auth.keys()),
            )
            .unwrap();
            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &disc_outer).unwrap();
            part1_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            // 阶段 2：正常完成第二条出站子路由握手，进入 Socket 阶段后再发送 Disconnect(status=0)。
            let mut session = WlanRpcSession::new(&auth);
            let info = test_local_info(&server_identity);
            let reg = test_registry();
            let deadline = Instant::now() + Duration::from_secs(5);
            let _job = loop {
                let jobs = session
                    .poll(
                        &mut auth,
                        &server_identity.uid,
                        &info,
                        &reg,
                        Vec::new(),
                        &server_stop,
                    )
                    .unwrap();
                if let Some(job) = jobs.into_iter().next() {
                    break job;
                }
                assert!(Instant::now() < deadline, "服务端等待第二条子路由握手超时");
                thread::sleep(Duration::from_millis(5));
            };
            let (&conn_id, route) = session.routes.iter().next().unwrap();
            let (s_local_id, c_peer_id) = (route.local_id, route.peer_id.unwrap());
            send_socket_disc_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let socket_disc = encode_protocol_miconnect_frame(
                s_local_id,
                c_peer_id,
                conn_id,
                &crate::wire::netbus_frame::disconnect_inner_frame(Default::default()),
                Some(auth.keys()),
            )
            .unwrap();
            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &socket_disc).unwrap();
            auth.transport()
                .wait_send_drained(Duration::from_secs(2))
                .unwrap();
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir),
            &client_identity,
            client_stop.clone(),
        )
        .unwrap();
        let mut auth = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &client_stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let peer = auth.peer_identity().unwrap();
        let routes = PluginRoutes::new(Arc::new(RoutePolicy::default()));
        let info = test_local_info(&client_identity);
        let reg = test_registry();
        let mut session = WlanRpcSession::new(&auth);

        // 阶段 1：握手阶段收到 Disconnect 必须发出 LogicalChannelFailed。
        let first_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
        let first_sender = first_guard.sender();
        session
            .poll(
                &mut auth,
                &client_identity.uid,
                &info,
                &reg,
                vec![PendingPluginChannel {
                    service_name: REAP_SERVICE.into(),
                    sender: first_guard,
                    wire_trust: None,
                }],
                &client_stop,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.routes.is_empty() {
            session
                .poll(
                    &mut auth,
                    &client_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &client_stop,
                )
                .unwrap();
            assert!(Instant::now() < deadline, "等待握手阶段 Disconnect 超时");
            thread::sleep(Duration::from_millis(5));
        }
        let handshake_events = session.take_route_events();
        assert!(
            handshake_events.iter().any(|event| matches!(
                event,
                EngineEvent::LogicalChannelFailed { service_name, .. }
                    if service_name == REAP_SERVICE
            )),
            "握手阶段收到 Disconnect 应触发 LogicalChannelFailed"
        );
        assert!(!first_sender.is_open());
        part1_done_tx.send(()).unwrap();

        // 阶段 2：Socket 阶段收到 Disconnect(status=0) 仅关闭租约（PeerClosed），不得触发 LogicalChannelFailed。
        let second_guard = routes.register(&peer.short_id.to_string(), REAP_SERVICE);
        let second_sender = second_guard.sender();
        let mut pending = vec![PendingPluginChannel {
            service_name: REAP_SERVICE.into(),
            sender: second_guard,
            wire_trust: None,
        }];
        let deadline = Instant::now() + Duration::from_secs(5);
        let _socket_job = loop {
            let jobs = session
                .poll(
                    &mut auth,
                    &client_identity.uid,
                    &info,
                    &reg,
                    std::mem::take(&mut pending),
                    &client_stop,
                )
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                break job;
            }
            assert!(Instant::now() < deadline, "等待第二条子路由进入 Socket 阶段超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(
            session.routes.values().next().map(|route| &route.stage),
            Some(RouteStage::Socket)
        ));
        let _ = session.take_route_events();
        send_socket_disc_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.routes.is_empty() {
            session
                .poll(
                    &mut auth,
                    &client_identity.uid,
                    &info,
                    &reg,
                    Vec::new(),
                    &client_stop,
                )
                .unwrap();
            assert!(Instant::now() < deadline, "等待 Socket 阶段 Disconnect 超时");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            second_sender.snapshot().close_reason,
            Some(CloseReason::PeerClosed),
            "Socket 阶段收到正常 Disconnect 应以 PeerClosed 关闭租约"
        );
        let socket_events = session.take_route_events();
        assert!(
            !socket_events
                .iter()
                .any(|event| matches!(event, EngineEvent::LogicalChannelFailed { .. })),
            "Socket 阶段正常 Disconnect(status=0) 不得触发 LogicalChannelFailed"
        );

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inbound_deferred_proxy_channel_exchanges_multifragment_rpc_and_rejects_stream_proxy() {
        use crate::{
            channel_rpc::{
                decode_channel_protocol, encode_channel_protocol,
                encode_proxy_channel_business_packets, RequestOfCreateProxyChannel,
                ResponseOfCreateProxyChannel, CHANNEL_PROTOCOL_EXTERNAL_DATA,
                CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL,
                CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
            },
            sdk::{EncryptedChannelStream, StreamChannelHandler, StreamContext},
        };

        struct NoopStream;
        impl StreamChannelHandler for NoopStream {
            fn on_stream(&self, _: StreamContext, _: EncryptedChannelStream<'_>) -> Result<()> {
                Ok(())
            }
        }

        const STREAM_SVC: &str = "fixture.pkg:fixture-stream-no-proxy";
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-rpc-proxy-{}", uuid::Uuid::new_v4()));
        let server_dir = root.join("server");
        let client_dir = root.join("client");
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server_stop = StopToken::default();
        let client_stop = StopToken::default();

        let server = thread::spawn(move || {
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
            let reg = test_registry();
            reg.register_stream(
                ServiceSpec {
                    canonical_name: STREAM_SVC.into(),
                    aliases: vec![],
                    capability_mask: 0,
                    profile: ChannelProfile {
                        trust_policy: TrustPolicy::SameAccount,
                        medium_policy: MediumPolicy::WlanOnly,
                        idle_timeout: Duration::from_secs(30),
                    },
                    mdns_extensions: vec![],
                },
                Arc::new(NoopStream),
            )
            .unwrap();
            let info = test_local_info(&server_identity);
            let mut session = WlanRpcSession::new(&auth);
            let deadline = Instant::now() + Duration::from_secs(5);
            let proxy_job = loop {
                let jobs = session
                    .poll(&mut auth, &server_identity.uid, &info, &reg, Vec::new(), &server_stop)
                    .unwrap();
                if let Some(job) = jobs.into_iter().next() {
                    break job;
                }
                assert!(Instant::now() < deadline, "等待延迟代理通道协商超时");
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(proxy_job.service_name, REAP_SERVICE);
            let RpcTransportJob::Proxy(proxy) = proxy_job.job.into_transport() else {
                panic!("预期返回 Proxy 通道端点");
            };

            let received = loop {
                session
                    .poll(&mut auth, &server_identity.uid, &info, &reg, Vec::new(), &server_stop)
                    .unwrap();
                if let Ok(msg) = proxy.inbound_rx.try_recv() {
                    break msg;
                }
                assert!(Instant::now() < deadline, "等待代理多分片业务载荷超时");
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(received.len(), 2048);
            assert!(received.iter().all(|&b| b == 0x5A));
            proxy.outbound_tx.send(b"proxy-reply-ok".to_vec()).unwrap();

            let flush_until = Instant::now() + Duration::from_millis(250);
            while Instant::now() < flush_until {
                let jobs = session
                    .poll(&mut auth, &server_identity.uid, &info, &reg, Vec::new(), &server_stop)
                    .unwrap();
                assert!(jobs.is_empty(), "Stream 服务延迟代理请求不得产生数据任务");
                thread::sleep(Duration::from_millis(5));
            }
        });

        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&client_dir),
            &client_identity,
            client_stop.clone(),
        )
        .unwrap();
        let mut auth = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &client_stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let info = test_local_info(&client_identity);
        let keys = auth.keys().clone();

        // 1. 客户端以空 private_data 打开 RPC 子路由（延迟协商）。
        let [client_local_id, stream_local_id] = super::test_subroute_local_ids(&auth);
        let [conn_id, stream_conn_id] = super::test_subroute_conn_ids(&auth, 4242);
        let req = LogiConnRequestFrame {
            further_confirm: false,
            service_name: REAP_SERVICE.into(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let open = encode_client_subroute_open(
            client_local_id,
            conn_id,
            auth.key_indices().1,
            &client_identity.uid,
            &info,
            req,
            &keys,
        )
        .unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &open).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut server_local_id = None;
        let mut accepted = false;
        while !accepted {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    continue;
                }
                for frame in decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames
                {
                    if frame.logi_conn_id != conn_id {
                        continue;
                    }
                    let inner = decode_protocol_logical_frame(&frame, Some(&keys)).unwrap();
                    match inner.frame {
                        Some(Frame::SyncInfo(_)) => server_local_id = Some(frame.local_id as u8),
                        Some(Frame::Response(r)) => {
                            assert_eq!(r.status, 0);
                            accepted = true;
                        }
                        _ => {}
                    }
                }
            }
            assert!(Instant::now() < deadline, "等待延迟协商 Response(0) 超时");
            thread::sleep(Duration::from_millis(5));
        }
        let server_local_id = server_local_id.unwrap();

        // 2. 在 LOGICAL_PAYLOAD_V2 上发送延迟 ChannelProtocol(5) 代理通道请求。
        let proxy_req = RequestOfCreateProxyChannel {
            client_channel_id: 77,
            user_security_key: vec![0x33; 32],
            ..Default::default()
        };
        let proto_req = encode_channel_protocol(
            CHANNEL_PROTOCOL_REQUEST_CREATE_PROXY_CHANNEL,
            0,
            &proxy_req.encode_to_vec(),
        )
        .unwrap();
        let req_v2 = encode_connected_payload_v2(server_local_id, &proto_req, &keys).unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &req_v2).unwrap();

        let proxy_resp = 'wait_resp: loop {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (dest, enc, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    if dest == client_local_id {
                        let clear = if enc {
                            keys.open_inbound(body).unwrap()
                        } else {
                            body.to_vec()
                        };
                        let proto = decode_channel_protocol(&clear).unwrap();
                        assert_eq!(
                            proto.protocol_type,
                            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL
                        );
                        break 'wait_resp ResponseOfCreateProxyChannel::decode(proto.payload)
                            .unwrap();
                    }
                }
            }
            assert!(Instant::now() < deadline, "等待 ResponseOfCreateProxyChannel 超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(proxy_resp.client_channel_id, 77);
        assert_eq!(proxy_resp.status, 0);
        assert_ne!(proxy_resp.server_channel_id, 0);

        // 3. 发送 2048 字节多分片 EXTERNAL_DATA，验证服务端重组并收到回复。
        let big_payload = vec![0x5Au8; 2048];
        let packets =
            encode_proxy_channel_business_packets(proxy_resp.server_channel_id, &[0; 32], &big_payload)
                .unwrap();
        assert!(packets.len() >= 3, "2048 字节载荷应拆分为多个 EXTERNAL_DATA 分片");
        for pkt in packets {
            let v2 = encode_connected_payload_v2(server_local_id, &pkt, &keys).unwrap();
            send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &v2).unwrap();
        }

        let got_reply = 'wait_reply: loop {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (dest, enc, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    if dest == client_local_id {
                        let clear = if enc {
                            keys.open_inbound(body).unwrap()
                        } else {
                            body.to_vec()
                        };
                        let proto = decode_channel_protocol(&clear).unwrap();
                        if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA {
                            let decoded = crate::channel_rpc::decode_proxy_channel_business_packet(
                                &proto.payload[4..],
                                &[0; 32],
                            )
                            .unwrap();
                            break 'wait_reply decoded;
                        }
                    }
                }
            }
            assert!(Instant::now() < deadline, "等待代理通道业务回包超时");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(got_reply, b"proxy-reply-ok");

        // 4. Stream 服务尝试走延迟 ChannelProtocol(5) 代理通道必须被服务端拒绝。
        let stream_req = LogiConnRequestFrame {
            further_confirm: false,
            service_name: STREAM_SVC.into(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let stream_open = encode_client_subroute_open(
            stream_local_id,
            stream_conn_id,
            auth.key_indices().1,
            &client_identity.uid,
            &info,
            stream_req,
            &keys,
        )
        .unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &stream_open).unwrap();
        let mut stream_server_local = None;
        let mut stream_accepted = false;
        while !stream_accepted {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type != TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    continue;
                }
                for frame in decode_miconnect_frame(pkt.payload)
                    .unwrap()
                    .frame_v0
                    .unwrap()
                    .logi_conn_frames
                {
                    if frame.logi_conn_id != stream_conn_id {
                        continue;
                    }
                    let inner = decode_protocol_logical_frame(&frame, Some(&keys)).unwrap();
                    match inner.frame {
                        Some(Frame::SyncInfo(_)) => stream_server_local = Some(frame.local_id as u8),
                        Some(Frame::Response(r)) if r.status == 0 => stream_accepted = true,
                        _ => {}
                    }
                }
            }
            assert!(Instant::now() < deadline, "等待 Stream 延迟协商 Response(0) 超时");
            thread::sleep(Duration::from_millis(5));
        }
        let bad_v2 =
            encode_connected_payload_v2(stream_server_local.unwrap(), &proto_req, &keys).unwrap();
        send_packet(&mut auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &bad_v2).unwrap();

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// 判断线路超时值是否满足当前 WLAN 配置文件或 HyperOS 客户端常规协商超时（10s/15s/20s）。
pub(super) fn is_accepted_wire_timeout(timeout: u32, profile_timeout: u32) -> bool {
    timeout == profile_timeout || matches!(timeout, LOGICAL_SYNC_TIMEOUT_MS | 15_000 | 20_000)
}

/// 检查升级帧是否仅为可安全忽略的 P2P `ServerQuery` 试探，拒绝已包含切网凭证或地址的帧。
fn is_benign_p2p_server_query(upgrade: &Option<LogiConnUpgradeFrame>) -> bool {
    match upgrade {
        None => true,
        Some(frame) => {
            frame.server_query.is_some()
                && frame.server_available.is_none()
                && frame.client_introduction.is_none()
                && frame.client_introduction_ack.is_none()
        }
    }
}

/// 按服务声明的 WLAN 策略校验 `LogiConnRequestFrame` 的介质位掩码、升级帧及选项。
pub(super) fn is_accepted_route_request_params(
    request: &LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
    profile: &WlanChannelProfile,
    exact_direct_root_medium: bool,
) -> bool {
    if !request.field7_enabled {
        return false;
    }
    if profile.accept_p2p_upgrade_fallback {
        let medium_ok = if exact_direct_root_medium {
            (request.request_conn_type & (WIFI_LAN_MEDIUM_GROUP | P2P_MEDIUM_TYPE)) != 0
        } else {
            // 已认证 WLAN 物理会话上的子路由，HyperOS 可能传 0 表示复用当前物理连接。
            request.request_conn_type == 0
                || (request.request_conn_type & (WIFI_LAN_MEDIUM_GROUP | P2P_MEDIUM_TYPE)) != 0
        };
        medium_ok && is_benign_p2p_server_query(upgrade)
    } else {
        let medium_ok = if exact_direct_root_medium {
            request.request_conn_type == WIFI_LAN_MEDIUM_GROUP
        } else {
            request.request_conn_type == 0 || (request.request_conn_type & WIFI_LAN_MEDIUM_GROUP) != 0
        };
        medium_ok && upgrade.is_none() && request.options.is_empty()
    }
}
