//! 已认证 WLAN 物理连接上的逻辑子路由协商。
//!
//! 线路协商只负责准入及数据 Socket 交接，不在物理连接线程调用业务 Handler。

use super::{
    constants::{HEARTBEAT_INTERVAL, WIFI_LAN_MEDIUM_GROUP},
    physical::{encode_disconnect_response, encode_keepalive_request, encode_keepalive_response},
    protocol::random_nonzero_u32,
    route_validation::{decode_request, validate_request},
    shared_routes::{encode_client_subroute_open, encode_quick_reciprocal_sync_info,
        send_subroute_accept_response_with_upgrade, send_subroute_disconnect},
    wlan_auth::AuthenticatedWlan,
    wlan_topic::WlanTopicSession,
};
use crate::{
    channel_rpc::{ChannelRpcClient, ChannelRpcServer, ChannelSocketConnection, ChannelSocketJob},
    driver_api::StopToken,
    message_center::{TopicEnvelope, TopicRegistry},
    netbus::session_registry::{PendingPluginChannel, PluginRouteGuard},
    sdk::{
        context::{AuthenticatedTrust, ChannelDirection, MediumKind},
        registry::ServiceRegistry,
        ChannelLeaseId, EngineEvent,
    },
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_protocol_miconnect_frame,
            encode_connected_payload_v2},
        netbus_frame::{
            decode_miconnect_frame,
            decode_phys_reuse_payload, decode_phys_reuse_payload_v2,
            logi_conn_inner_frame::Frame, phys_conn_frame, response_ack_inner_frame,
            LogiConnFrame, LogiConnRequestFrame, LogiConnResponseAckFrame, LogiConnSyncInfoFrame,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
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
}

impl RpcSocketJob {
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
        };
        if result.is_err() {
            self.alive.store(false, Ordering::Release);
        }
        result
    }
}

enum RouteStage {
    AwaitingReciprocal(ChannelRpcClient),
    AwaitingResponse(ChannelRpcClient),
    AwaitingPort(ChannelRpcClient),
    AwaitingAck(ChannelRpcServer),
    Socket,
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
    stage: RouteStage,
    sender: Option<PluginRouteGuard>,
    /// 数据协商任务接管 Guard 后仍保留只读租约，取消请求能中止未完成的 Socket 等待。
    lease: Option<crate::sdk::ChannelSender>,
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
    direct_root: bool,
    routes: HashMap<u32, Route>,
    route_events: Vec<EngineEvent>,
    next_heartbeat: Instant,
    last_activity: Instant,
}

impl WlanRpcSession {
    pub fn new(auth: &AuthenticatedWlan) -> Self {
        let now = Instant::now();
        Self {
            root_ids: auth.route_ids(),
            topic: WlanTopicSession::new(auth),
            direct_root: false,
            routes: HashMap::new(),
            route_events: Vec::new(),
            next_heartbeat: now + Duration::from_secs(1),
            last_activity: now,
        }
    }

    /// 认证入口已接受非 MessageCenter 根 Request 后，将此根线路交由相同的 Socket 协商器。
    /// 直接业务根不消费主题、其他业务请求或 Networking 状态。
    pub(crate) fn initialize_direct_root(&mut self, auth: &mut AuthenticatedWlan, request: LogiConnRequestFrame, registry: &ServiceRegistry) -> Result<Option<NegotiatedRpc>> {
        ensure!(!self.direct_root && self.routes.is_empty() && auth.direction() == ChannelDirection::Inbound
            && auth.root_connected() && !auth.is_message_center_root(), "直接业务根线路未通过认证或已初始化");
        let spec = registry.admitted_spec(&request.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
        let profile = registry.wlan_profile(&request.service_name).context("直接业务根缺少线路配置")?;
        profile.wire_trust(Some(request.trust_level))?;
        ensure!(request.timeout == profile.wire_timeout_ms && request.request_conn_type == WIFI_LAN_MEDIUM_GROUP
            && request.field7_enabled && request.options.is_empty(), "直接业务根线路参数不匹配");
        let server = ChannelRpcServer::from_connection_private_data(&request.private_data)?;
        ensure!(server.listener.is_some(), "直接业务根请求没有独立数据 Socket");
        let (local_id, peer_id, id) = auth.route_ids();
        let mut route = Route {
            local_id, peer_id: Some(peer_id),
            service: spec.canonical_name, wire_service: request.service_name,
            direction: ChannelDirection::Inbound,
            trust_level: request.trust_level, wire_timeout_ms: request.timeout,
            compatible_socket_response: false, stage: RouteStage::AwaitingAck(server),
            sender: None, lease: None, alive: Arc::new(AtomicBool::new(true)), opened_at: Instant::now(),
        };
        let job = if request.further_confirm { None } else { Some(start_accept_job(auth, &mut route)?) };
        self.direct_root = true;
        self.routes.insert(id, route);
        Ok(job)
    }

    pub(crate) fn direct_root_finished(&self) -> bool {
        self.direct_root && !self.routes.contains_key(&self.root_ids.2)
    }

    pub(crate) fn take_route_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.route_events)
    }

    fn route_failed(&mut self, auth: &AuthenticatedWlan, service_name: String, trust_level: u32, status: Option<u32>, detail: String, lease_id: ChannelLeaseId) {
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
        publications: Vec<TopicEnvelope>,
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
        publications: Vec<TopicEnvelope>,
        stop: &StopToken,
    ) -> Result<Vec<NegotiatedRpc>> {
        stop.check()?;
        ensure!(self.root_ids == auth.route_ids(), "逻辑会话与已认证物理连接不匹配");
        ensure!(auth.peer().subject.matches_account(account_uid), "逻辑会话账号与已认证证书不匹配");
        ensure!(!self.direct_root || (topics.is_none() && requests.is_empty() && publications.is_empty()),
            "直接业务根不能承载 MessageCenter 活动");
        let now = Instant::now();
        ensure!(now.duration_since(self.last_activity) < PHYSICAL_IDLE_TIMEOUT, "WLAN 物理连接空闲超时");
        if topics.is_some() {
            self.topic.prepare(auth, local_info)?;
        }

        let expired: Vec<_> = self.routes.iter().filter_map(|(&id, route)| {
            (!route.alive.load(Ordering::Acquire)
                || route.lease.as_ref().is_some_and(|lease| !lease.is_open())
                || registry.admitted_spec(&route.service, AuthenticatedTrust::SameAccount, MediumKind::Wlan).is_err()
                || (!matches!(route.stage, RouteStage::Socket)
                    && (now.duration_since(route.opened_at) >= OPEN_TIMEOUT
                        || route.sender.as_ref().is_some_and(|sender| !sender.is_current()))))
                .then_some(id)
        }).collect();
        for id in expired {
            let failure = self.routes.get(&id).filter(|route| route.direction == ChannelDirection::Outbound
                && !matches!(route.stage, RouteStage::Socket)
                && route.sender.as_ref().is_some_and(PluginRouteGuard::is_current))
                .map(|route| (route.service.clone(), route.trust_level, route.sender.as_ref().unwrap().sender().lease_id()));
            self.close_route(auth, id)?;
            if let Some((service, trust_level, lease_id)) = failure {
                self.route_failed(auth, service, trust_level, None, "WLAN 逻辑路由协商超时或被禁用".into(), lease_id);
            }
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
            if let Err(error) = self.begin_route(auth, account_uid, local_info, registry, request) {
                self.route_failed(auth, service, trust, None, error.to_string(), lease_id);
                tracing::warn!("WLAN RPC 出站子路由未开通: {error:#}");
            }
        }
        let mut jobs = Vec::new();
        for message in auth.poll_messages()? {
            stop.check()?;
            let packet = decode_trans_packet(&message)?;
            self.last_activity = Instant::now();
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    handle_physical(auth, packet.payload)?;
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    let outer = decode_miconnect_frame(packet.payload)?;
                    for logical in outer.frame_v0.context("缺少逻辑线路外层")?.logi_conn_frames {
                        if logical.logi_conn_id == self.root_ids.2 && !self.direct_root {
                            if topics.is_some() {
                                if let Err(error) = self.topic.handle_logical(auth, &logical) {
                                    tracing::warn!("WLAN MessageCenter 主线路协商被拒绝: {error:#}");
                                }
                            }
                            continue;
                        }
                        match self.handle_logical(auth, account_uid, local_info, registry, logical) {
                            Ok(Some(job)) => jobs.push(job),
                            Ok(None) => {}
                            Err(error) => tracing::warn!("WLAN RPC 路由协商被拒绝: {error:#}"),
                        }
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                    if let Some(topics) = topics {
                        match self.topic.handle_payload(auth, local_info, topics, packet.data_type, packet.payload, stop) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!("WLAN MessageCenter 数据被拒绝: {error:#}");
                                continue;
                            }
                        }
                    }
                    match self.handle_payload(auth, packet.data_type, packet.payload) {
                        Ok(Some(job)) => jobs.push(job),
                        Ok(None) => {}
                        Err(error) => tracing::warn!("WLAN RPC 端口协商被拒绝: {error:#}"),
                    }
                }
                _ => {}
            }
        }
        for envelope in publications {
            if !self.topic.ready() {
                continue;
            }
            if !topics.is_some_and(|topics| topics.is_enabled(&envelope.key)) {
                continue;
            }
            if let Err(error) = self.topic.send(auth, local_info, &envelope, stop) {
                tracing::warn!("WLAN MessageCenter 发布未发送: {error:#}");
            }
        }
        Ok(jobs)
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
        pending: PendingPluginChannel,
    ) -> Result<()> {
        ensure!(pending.sender.is_current(), "出站发送队列已失效");
        ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
        let spec = registry.admitted_spec(&pending.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
        let profile = registry.wlan_profile(&pending.service_name).context("缺少 WLAN 线路配置")?;
        let trust_level = profile.wire_trust(pending.wire_trust)?;
        let client = ChannelRpcClient::new();
        let local_id = self.local_id()?;
        let connection_id = loop {
            let id = random_nonzero_u32();
            if id != self.root_ids.2 && !self.routes.contains_key(&id) {
                break id;
            }
        };
        let app_id = profile.app_id.as_deref().unwrap_or_else(|| pending.service_name.split(':').next().unwrap_or(&pending.service_name));
        let request = LogiConnRequestFrame {
            further_confirm: profile.further_confirm,
            service_name: pending.service_name.clone(),
            private_data: client.connection_private_data(app_id, profile.platform_type, profile.proxy_conn_type),
            trust_level,
            timeout: profile.wire_timeout_ms,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        };
        let outer = encode_client_subroute_open(
            local_id, connection_id, auth.key_indices().1, account_uid,
            local_info, request, auth.keys(),
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        self.routes.insert(connection_id, Route {
            local_id, peer_id: None, service: spec.canonical_name,
            wire_service: pending.service_name, direction: ChannelDirection::Outbound,
            trust_level, compatible_socket_response: profile.compatible_socket_response,
            wire_timeout_ms: profile.wire_timeout_ms,
            stage: RouteStage::AwaitingReciprocal(client), sender: Some(pending.sender),
            lease: None,
            alive: Arc::new(AtomicBool::new(true)), opened_at: Instant::now(),
        });
        Ok(())
    }

    fn handle_logical(
        &mut self, auth: &mut AuthenticatedWlan, account_uid: &str,
        local_info: &TrustedDeviceInfoFrame, registry: &ServiceRegistry,
        logical: LogiConnFrame,
    ) -> Result<Option<NegotiatedRpc>> {
        let peer_id = u8::try_from(logical.local_id)?;
        ensure!(peer_id != 0 && logical.logi_conn_id != 0, "无效逻辑路由 ID");
        let id = logical.logi_conn_id;
        ensure!(!self.direct_root || id == self.root_ids.2, "直接业务根不接受其他逻辑路由");
        let inner = decode_protocol_logical_frame(&logical, Some(auth.keys()))?;
        ensure!(inner.upgrade.is_none(), "WLAN RPC 路由不得隐式切换介质");
        if let Some(existing) = self.routes.get(&id) {
            ensure!(logical.remote_id == u32::from(existing.local_id), "逻辑线路目的 ID 不匹配");
            ensure!(existing.peer_id.map_or_else(|| self.peer_id_available(peer_id), |expected| expected == peer_id),
                "逻辑线路对端 ID 不匹配");
        } else {
            ensure!(logical.remote_id == 0 && self.peer_id_available(peer_id), "新建逻辑线路 ID 冲突");
            ensure!(self.routes.len() < MAX_RPC_ROUTES, "逻辑子路由数量达到上限");
            let Some(Frame::SyncInfo(sync)) = inner.frame else { bail!("新建路由缺少 SyncInfo") };
            return self.accept_route(auth, account_uid, local_info, registry, peer_id, id, sync);
        }

        let mut route = self.routes.remove(&id).expect("已检查路由存在");
        let lease_id = route.sender.as_ref().map(|sender| sender.sender().lease_id());
        let frame = inner.frame.context("逻辑协议帧缺少正文")?;
        if let Frame::Disconnect(disconnect) = &frame {
            if let Some(lease_id) = lease_id {
                self.route_failed(auth, route.service.clone(), route.trust_level,
                    logical.encrypt.then_some(disconnect.status),
                    "对端拒绝逻辑路由".into(), lease_id);
            }
            return Ok(None);
        }
        let mut rejection = None;
        let result = (|| -> Result<Option<NegotiatedRpc>> {
            let mut job = None;
            registry.admitted_spec(&route.service, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
            match (&route.stage, frame) {
            (RouteStage::AwaitingReciprocal(client), Frame::SyncInfo(sync)) => {
                validate_sync(auth, account_uid, &sync, auth.key_indices().1)?;
                ensure!(sync.service_name == route.wire_service
                    && sync.trust_level == route.trust_level
                    && sync.timeout == route.wire_timeout_ms
                    && sync.field8_unknown.is_empty(), "回传 SyncInfo 服务或方向不匹配");
                route.peer_id = Some(peer_id);
                route.stage = RouteStage::AwaitingResponse(client.clone());
            }
            (RouteStage::AwaitingResponse(client), Frame::Response(response)) => {
                ensure!(logical.encrypt, "拒绝未认证逻辑路由应答");
                if response.status != 0 {
                    rejection = Some(response.status);
                    bail!("对端拒绝逻辑路由应答");
                }
                let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0, private_data: Vec::new(), first_sequence: 0, options: None,
                });
                let outer = encode_protocol_miconnect_frame(
                    route.local_id, peer_id, id, &ack, Some(auth.keys()),
                )?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                route.stage = RouteStage::AwaitingPort(client.clone());
                if let (Some(peer), Some(lease_id)) = (auth.peer_identity(), lease_id.clone()) {
                    self.route_events.push(EngineEvent::LogicalChannelConfirmed { peer, service_name: route.service.clone(), trust_level: route.trust_level, lease_id });
                }
            }
            (RouteStage::AwaitingReciprocal(_), Frame::Response(response)) if logical.encrypt && response.status != 0 => {
                // 拒绝应答可以先于对端回传 SyncInfo，但成功应答仍须通过完整的凭据检查。
                rejection = Some(response.status);
                bail!("对端拒绝逻辑路由请求");
            }
            (RouteStage::AwaitingAck(_), Frame::ResponseAck(ack)) => {
                ensure!(logical.encrypt && ack.status == 0, "对端拒绝或未认证逻辑路由确认");
                job = Some(start_accept_job(auth, &mut route)?);
            }
            (RouteStage::Socket, Frame::ResponseAck(ack)) if logical.encrypt && ack.status == 0 => {}
            _ => bail!("逻辑子路由协商阶段不匹配"),
            }
            Ok(job)
        })();
        match result {
            Ok(job) => {
                self.routes.insert(id, route);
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
    ) -> Result<Option<NegotiatedRpc>> {
        validate_sync(auth, account_uid, &sync, auth.key_indices().0)?;
        let spec = registry.admitted_spec(&sync.service_name, AuthenticatedTrust::SameAccount, MediumKind::Wlan)?;
        let profile = registry.wlan_profile(&sync.service_name).context("缺少 WLAN 线路配置")?;
        profile.wire_trust(Some(sync.trust_level))?;
        ensure!(sync.timeout == profile.wire_timeout_ms, "逻辑 SyncInfo 超时不匹配");
        let clear = auth.keys().open_inbound(&sync.field8_unknown)?;
        let (request, upgrade) = decode_request(&clear)
            .map_err(|_| anyhow::anyhow!("解密后的逻辑 Request 无效"))?;
        validate_request(&request, true, |service| service == sync.service_name)
            .map_err(|_| anyhow::anyhow!("逻辑 Request 与 SyncInfo 不匹配"))?;
        ensure!(upgrade.is_none() && request.request_conn_type == WIFI_LAN_MEDIUM_GROUP
            && request.timeout == sync.timeout && request.trust_level == sync.trust_level
            && request.field7_enabled && request.options.is_empty(),
            "逻辑 Request 参数不符合已声明 WLAN 策略");
        let server = ChannelRpcServer::from_connection_private_data(&request.private_data)?;
        // 只交付真实 KCP Socket，不将代理通道误当成独立数据连接。
        ensure!(server.listener.is_some(), "WLAN RPC 请求没有独立数据 Socket");

        let local_id = self.local_id()?;
        let credential = local_info.trusted_group.as_ref()
            .context("缺少本机可信设备凭据")?.encode_to_vec();
        let reciprocal = encode_quick_reciprocal_sync_info(
            local_id, peer_id, id, account_uid, &sync.service_name,
            auth.key_indices().0, &credential, auth.keys(), sync.timeout, sync.trust_level,
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?;
        let keys = auth.keys().clone();
        send_subroute_accept_response_with_upgrade(auth.transport(), local_id, peer_id, id, &keys, None)?;
        let mut route = Route {
            local_id, peer_id: Some(peer_id),
            service: spec.canonical_name, wire_service: sync.service_name,
            direction: ChannelDirection::Inbound, stage: RouteStage::AwaitingAck(server),
            trust_level: sync.trust_level, compatible_socket_response: false,
            wire_timeout_ms: sync.timeout,
            sender: None, alive: Arc::new(AtomicBool::new(true)), opened_at: Instant::now(),
            lease: None,
        };
        let job = if request.further_confirm { None } else { Some(start_accept_job(auth, &mut route)?) };
        self.routes.insert(id, route);
        Ok(job)
    }

    fn handle_payload(
        &mut self, auth: &mut AuthenticatedWlan, data_type: u8, payload: &[u8],
    ) -> Result<Option<NegotiatedRpc>> {
        let (destination, encrypted, body) = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
            decode_phys_reuse_payload_v2(payload)?
        } else {
            let (destination, body) = decode_phys_reuse_payload(payload)?;
            (destination, true, body)
        };
        let Some((&id, _)) = self.routes.iter().find(|(_, route)| route.local_id == destination && matches!(route.stage, RouteStage::AwaitingPort(_))) else {
            return Ok(None);
        };
        let mut route = self.routes.remove(&id).expect("已检查路由存在");
        let lease_id = route.sender.as_ref().map(|sender| sender.sender().lease_id());
        let RouteStage::AwaitingPort(client) = &route.stage else { return Ok(None); };
        let client = client.clone();
        let result = (|| -> Result<NegotiatedRpc> {
            ensure!(encrypted, "拒绝未加密的 RPC 数据端口应答");
            let clear = auth.keys().open_inbound(body)?;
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

fn validate_sync(
    auth: &AuthenticatedWlan, account_uid: &str, sync: &LogiConnSyncInfoFrame, key_index: u32,
) -> Result<()> {
    ensure!(key_index != 0 && sync.device_key == key_index, "逻辑 SyncInfo 密钥索引不匹配");
    ensure!(sync.uid_feature.as_ref().is_some_and(|uid| uid.matches_account_uid(account_uid)),
        "逻辑 SyncInfo 账号不匹配");
    let credential = auth.keys().open_inbound(&sync.encrypted_cred)?;
    super::quick_auth::validate_peer_credential(&credential, auth.peer(), !auth.reused_d2d())
}

fn start_accept_job(auth: &mut AuthenticatedWlan, route: &mut Route) -> Result<NegotiatedRpc> {
    let RouteStage::AwaitingAck(server) = &mut route.stage else {
        bail!("入站逻辑路由未就绪");
    };
    let response = server.open_response()?;
    let peer_id = route.peer_id.context("缺少对端逻辑路由 ID")?;
    let payload = encode_connected_payload_v2(peer_id, &response, auth.keys())?;
    let socket = server.take_socket_job().context("数据 Socket 已交付")?;
    send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload)?;
    let peer_ip = auth.transport().peer_addr()?.ip();
    Ok(complete_route(route, peer_ip, SocketJobKind::Accept(socket)))
}

fn complete_route(route: &mut Route, peer_ip: IpAddr, kind: SocketJobKind) -> NegotiatedRpc {
    route.stage = RouteStage::Socket;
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

#[cfg(test)]
mod tests;
