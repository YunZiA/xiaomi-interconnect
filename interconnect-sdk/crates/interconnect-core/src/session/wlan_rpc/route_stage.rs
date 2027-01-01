//! WLAN 逻辑子路由分层状态机（4 顶层相位）与状态转移驱动。
//!
//! 顶层相位划分为：
//! - [`RouteStage::Handshaking`]（[`AuthPhase`]）：双向握手、回退认证、端口/确认与 P2P 客户端升级等待；
//! - [`RouteStage::PreparingLocalGo`]（[`GoPhase`]）：本地 Autonomous GO 后台建组与 `ResponseAck` 宽限期；
//! - [`RouteStage::AwaitingSocket`]：独立 KCP 数据 Socket 已协商交接；
//! - [`RouteStage::EstablishedProxy`]：复用父控制连接的活跃代理业务通道。

use super::{
    inbound_auth,
    inbound_channel::{activate_inbound_server, parse_inbound_channel_server, ActiveProxyRoute},
    p2p_upgrade::{
        decide_inbound_p2p_upgrade, is_p2p_server_available, spawn_local_p2p_go_prep,
        try_lan_fallback_response, InboundP2pDecision, PreparedLocalP2pGo, WlanP2pServerUpgrade,
        WlanP2pUpgrade, LOCAL_P2P_GO_ACK_GRACE, LOCAL_P2P_GO_PREP_TIMEOUT,
    },
    send_packet,
    socket_job::{NegotiatedRpc, RpcSocketJob, SocketJobKind},
    subroute_auth::{FallbackAuthState, FallbackProgress, SubrouteAuthContext},
    OPEN_TIMEOUT,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{ChannelRpcClient, ChannelRpcServer},
    driver_api::StopToken,
    events::EngineEvent,
    host_api::HostAdapter,
    netbus::session_registry::PluginRouteGuard,
    service_contract::{
        context::{AuthenticatedTrust, ChannelDirection, MediumKind},
        registry::{ServiceRegistry, WlanChannelProfile},
        ChannelLeaseId,
    },
    session::{
        constants::{LOGICAL_SYNC_TIMEOUT_MS, WIFI_LAN_MEDIUM_GROUP},
        route_validation::validate_request,
        shared_routes::{
            is_accepted_subroute_trust_level, send_subroute_accept_response_with_upgrade,
        },
        wlan_auth::AuthenticatedWlan,
    },
    transport::p2p::{P2pPolicy, P2P_MEDIUM_TYPE},
    wire::{
        logical_channel::{encode_connected_payload_v2, encode_protocol_miconnect_frame},
        netbus_frame::{
            decode_sync_info_embedded_frame, logi_conn_inner_frame::Frame, request_inner_frame,
            response_ack_inner_frame, AuthHandshakeFrame,
            LogiConnRequestFrame, LogiConnResponseAckFrame, LogiConnServerQueryFrame,
            LogiConnUpgradeFrame, WifiP2pConfig, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        sync_frame::TrustedDeviceInfoFrame,
    },
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(super) struct PreparingLocalP2pGo {
    pub(super) request: LogiConnRequestFrame,
    pub(super) server_query: Option<LogiConnServerQueryFrame>,
    pub(super) peer_on_lan: bool,
    pub(super) p2p_required_on_lan: bool,
    pub(super) started_at: Instant,
    pub(super) prep_stop: StopToken,
    pub(super) rx: std::sync::mpsc::Receiver<Result<PreparedLocalP2pGo>>,
    pub(super) holder: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PreparingLocalP2pGo {
    fn drop(&mut self) {
        self.prep_stop.request_stop();
    }
}

pub(super) struct AwaitingAckForLocalP2pGo {
    pub(super) server_available: LogiConnUpgradeFrame,
    pub(super) handoff: WlanP2pServerUpgrade,
    pub(super) sent_at: Instant,
}

/// 入站回退认证完成后需要恢复的目标阶段。
pub(super) enum InboundAuthTarget {
    AwaitingRequest,
    WlanServer(Option<ChannelRpcServer>),
    P2pClient(LogiConnRequestFrame),
    PreparingLocalGo(Box<PreparingLocalP2pGo>),
    AwaitingLocalGoAck(Box<AwaitingAckForLocalP2pGo>),
}

/// 握手与认证相位细分状态。
pub(super) enum AuthPhase {
    AwaitingReciprocal(ChannelRpcClient),
    FallbackAuth(ChannelRpcClient, Box<FallbackAuthState>),
    AwaitingResponse(ChannelRpcClient),
    AwaitingPort(ChannelRpcClient),
    AwaitingRequest,
    AwaitingP2pServerAvailable(LogiConnRequestFrame),
    AwaitingAck(Option<ChannelRpcServer>),
    AwaitingChannelProtocol,
    InboundAuth(InboundAuthTarget, Box<inbound_auth::InboundAuth>),
}

/// 本地 Autonomous GO 后台建组与确认宽限期相位细分状态。
pub(super) enum GoPhase {
    Preparing(Box<PreparingLocalP2pGo>),
    AwaitingAck(Box<AwaitingAckForLocalP2pGo>),
}

/// 逻辑子路由 4 分层顶层相位状态机。
pub(super) enum RouteStage {
    Handshaking(AuthPhase),
    PreparingLocalGo(GoPhase),
    AwaitingSocket,
    EstablishedProxy(Box<ActiveProxyRoute>),
}

impl RouteStage {
    pub(super) fn is_established_data(&self) -> bool {
        matches!(self, Self::AwaitingSocket | Self::EstablishedProxy(_))
    }

    pub(super) fn is_outbound_pending(&self) -> bool {
        matches!(
            self,
            Self::Handshaking(
                AuthPhase::AwaitingReciprocal(_)
                    | AuthPhase::FallbackAuth(..)
                    | AuthPhase::AwaitingResponse(_)
                    | AuthPhase::AwaitingPort(_)
            )
        )
    }

    pub(super) fn is_outbound_pre_response(&self) -> bool {
        matches!(
            self,
            Self::Handshaking(
                AuthPhase::AwaitingReciprocal(_)
                    | AuthPhase::FallbackAuth(..)
                    | AuthPhase::AwaitingResponse(_)
            )
        )
    }

    pub(super) fn allows_zero_remote_id(&self) -> bool {
        matches!(
            self,
            Self::Handshaking(
                AuthPhase::AwaitingReciprocal(_)
                    | AuthPhase::FallbackAuth(..)
                    | AuthPhase::AwaitingRequest
            )
        )
    }

    pub(super) fn awaits_p2p_server_available(&self) -> bool {
        matches!(
            self,
            Self::Handshaking(
                AuthPhase::AwaitingP2pServerAvailable(_)
                    | AuthPhase::InboundAuth(InboundAuthTarget::P2pClient(_), _)
            )
        )
    }

    pub(super) fn is_inbound_channel_payload_ready(&self) -> bool {
        matches!(
            self,
            Self::Handshaking(AuthPhase::AwaitingChannelProtocol) | Self::EstablishedProxy(_)
        )
    }
}

/// 返回子路由协商阶段名称，用于拒绝日志排障。
pub(super) fn stage_name(stage: &RouteStage) -> &'static str {
    match stage {
        RouteStage::Handshaking(AuthPhase::AwaitingReciprocal(_)) => "AwaitingReciprocal",
        RouteStage::Handshaking(AuthPhase::FallbackAuth(..)) => "FallbackAuth",
        RouteStage::Handshaking(AuthPhase::AwaitingResponse(_)) => "AwaitingResponse",
        RouteStage::Handshaking(AuthPhase::AwaitingPort(_)) => "AwaitingPort",
        RouteStage::Handshaking(AuthPhase::AwaitingRequest) => "AwaitingRequest",
        RouteStage::PreparingLocalGo(GoPhase::Preparing(_)) => "PreparingLocalP2pGo",
        RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(_)) => "AwaitingAckForLocalP2pGo",
        RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(_)) => {
            "AwaitingP2pServerAvailable"
        }
        RouteStage::Handshaking(AuthPhase::AwaitingAck(_)) => "AwaitingAck",
        RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol) => "AwaitingChannelProtocol",
        RouteStage::Handshaking(AuthPhase::InboundAuth(..)) => "InboundAuth",
        RouteStage::AwaitingSocket => "Socket",
        RouteStage::EstablishedProxy(_) => "Proxy",
    }
}

pub(super) fn open_timeout(
    registry: &ServiceRegistry,
    service: &str,
    direction: ChannelDirection,
) -> Duration {
    if direction == ChannelDirection::Outbound {
        registry
            .wlan_profile(service)
            .map_or(OPEN_TIMEOUT, |profile| profile.outbound_open_timeout)
    } else {
        OPEN_TIMEOUT
    }
}

/// 返回逻辑控制帧类型名称，用于拒绝日志排障。
pub(super) fn frame_name(frame: &Frame) -> &'static str {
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

pub(super) struct Route {
    pub(super) local_id: u8,
    pub(super) peer_id: Option<u8>,
    pub(super) service: String,
    pub(super) wire_service: String,
    pub(super) direction: ChannelDirection,
    pub(super) trust_level: u32,
    pub(super) wire_timeout_ms: u32,
    pub(super) compatible_socket_response: bool,
    pub(super) accept_p2p_upgrade_fallback: bool,
    /// 当前路由已回发给对端的客户端角色集合，用于校验后续 ServerAvailable。
    pub(super) p2p_roles: Vec<i32>,
    pub(super) keys: DirectionalD2dKeys,
    pub(super) request: Option<LogiConnRequestFrame>,
    pub(super) used_fallback_auth: bool,
    pub(super) stage: RouteStage,
    pub(super) sender: Option<PluginRouteGuard>,
    /// 数据协商任务接管 Guard 后仍保留只读租约，取消请求能中止未完成的 Socket 等待。
    pub(super) lease: Option<crate::netbus::session_registry::ChannelSender>,
    pub(super) alive: Arc<AtomicBool>,
    pub(super) opened_at: Instant,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

pub(super) enum InboundRequestOutcome {
    DropRoute,
    KeepRoute(Option<NegotiatedRpc>),
}

pub(super) struct LogicalTransitionOutput {
    pub(super) job: Option<NegotiatedRpc>,
    pub(super) keep_route: bool,
    pub(super) p2p_handoff: Option<WlanP2pUpgrade>,
    pub(super) p2p_server_handoff: Option<WlanP2pServerUpgrade>,
}

/// 提取 ServerAvailable 的入组参数和已选择的角色。角色缺失时兼容旧版默认角色 1。
pub(super) fn extract_p2p_offer(
    upgrade: Option<LogiConnUpgradeFrame>,
) -> Result<(WifiP2pConfig, i32)> {
    let available = upgrade
        .and_then(|frame| frame.server_available)
        .ok_or_else(|| anyhow::anyhow!("P2P ServerAvailable 缺少服务端配置"))?;
    P2pPolicy::extract_server_offer(&available)
}

/// 校验入站 `Request` 的服务名、信任等级、超时与介质参数；不提前绑定数据 Socket，
/// 以便同网回退或 P2P 升级路径按需处理 `private_data`（含 `NfcShareClientInfo` JSON）。
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_inbound_request_params(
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
/// 1. 命中同网回退策略时仅拒绝该 P2P 子路由，保留父级 MessageCenter 会话；
/// 2. 本地 Autonomous GO 在后台建组，成功时由 `Response(0).upgrade` 携带 `ServerAvailable`，失败时复核客户端入组许可；
/// 3. 命中 P2P 客户端升级策略时回发 `ServerQuery` 能力应答并转入 `Handshaking(AuthPhase::AwaitingP2pServerAvailable)`；
/// 4. 其余按普通 WLAN 逻辑路由绑定独立 KCP 数据 Socket。
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_and_respond_inbound_request(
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
        // 桌面日志只保存静态文案和许可的指标，不能依赖 conn_type 字段区分重试介质。
        match request.request_conn_type {
            P2P_MEDIUM_TYPE => tracing::info!(
                wire_service = %route.wire_service,
                logi_conn_id = id,
                conn_type = request.request_conn_type,
                stage = stage_label,
                "WLAN RPC 同网回退试探收到已认证 P2P 请求（32）"
            ),
            WIFI_LAN_MEDIUM_GROUP => tracing::info!(
                wire_service = %route.wire_service,
                logi_conn_id = id,
                conn_type = request.request_conn_type,
                stage = stage_label,
                "WLAN RPC 同网回退试探收到已认证 WLAN 请求（128）"
            ),
            conn_type => tracing::info!(
                wire_service = %route.wire_service,
                logi_conn_id = id,
                conn_type,
                stage = stage_label,
                "WLAN RPC 同网回退试探收到其他介质的已认证请求"
            ),
        }
    }
    if let Some((status, reject)) = try_lan_fallback_response(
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
            &reject,
            Some(&route.keys),
        )?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        tracing::info!(
            service = %route.service,
            wire_service = %route.wire_service,
            logi_conn_id = id,
            status,
            probing,
            "WLAN RPC 已拒绝直连，等待对端重新申请局域网通道"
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
    match decide_inbound_p2p_upgrade(
        profile,
        &route.wire_service,
        p2p.map(Arc::as_ref),
        host,
        &request,
        upgrade,
        local_info,
        auth,
    ) {
        InboundP2pDecision::PrepareLocalGo {
            peer_on_lan,
            server_query,
        } => {
            let p2p_arc = p2p.expect("PrepareLocalGo 必须具备 P2pPolicy");
            let p2p_required_on_lan = profile.requires_p2p_on_lan(&route.wire_service);
            let prep_stop = StopToken::default();
            match spawn_local_p2p_go_prep(
                Arc::clone(p2p_arc),
                request.service_name.clone(),
                peer_on_lan,
                p2p_required_on_lan,
                server_query.clone(),
                local_device_type,
                prep_stop.clone(),
            ) {
                Ok((rx, holder)) => {
                    route.trust_level = request.trust_level;
                    route.wire_timeout_ms = request.timeout;
                    route.request = None;
                    let conn_type = request.request_conn_type;
                    route.stage = RouteStage::PreparingLocalGo(GoPhase::Preparing(Box::new(
                        PreparingLocalP2pGo {
                            request,
                            server_query,
                            peer_on_lan,
                            p2p_required_on_lan,
                            started_at: Instant::now(),
                            prep_stop,
                            rx,
                            holder: Some(holder),
                        },
                    )));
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
                        "启动本地 Autonomous GO 建组线程失败，按策略评估同网回退或客户端入组"
                    );
                    if let Some((status, reject)) = try_lan_fallback_response(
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
                            &reject,
                            Some(&route.keys),
                        )?;
                        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                        tracing::info!(status, logi_conn_id = id, "启动建组线程失败后已回复同网回退");
                        if let Some(peer) = auth.peer_identity() {
                            route_events.push(EngineEvent::InboundLanFallbackTriggered {
                                peer,
                                service_name: route.service.clone(),
                                wire_service: route.wire_service.clone(),
                            });
                        }
                        return Ok(InboundRequestOutcome::DropRoute);
                    }
                    if p2p_arc.allow_client_join_for_service_for_wire(
                        &route.wire_service,
                        peer_on_lan,
                        profile.requires_p2p_on_lan(&route.wire_service),
                    ) {
                        let upgrade_reply = p2p_arc.build_p2p_upgrade_reply_for_service(
                            &route.wire_service,
                            profile.requires_p2p_on_lan(&route.wire_service),
                            server_query.as_ref(),
                            &local_info.ip,
                            peer_on_lan,
                        );
                        route.p2p_roles = P2pPolicy::client_role_pair_types_in_reply(&upgrade_reply);
                        if route.p2p_roles.is_empty() {
                            return Ok(InboundRequestOutcome::DropRoute);
                        }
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
                        route.stage =
                            RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request));
                        return Ok(InboundRequestOutcome::KeepRoute(None));
                    }
                    // 未授权客户端切网入组时立即丢弃升级路由，绝不回发 can_be_client = true。
                    return Ok(InboundRequestOutcome::DropRoute);
                }
            }
        }
        InboundP2pDecision::ClientReply(upgrade_reply) => {
            route.p2p_roles = P2pPolicy::client_role_pair_types_in_reply(&upgrade_reply);
            if route.p2p_roles.is_empty() {
                return Ok(InboundRequestOutcome::DropRoute);
            }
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
            route.stage = RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request));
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
        InboundP2pDecision::None => {
            // P2P 请求不能降级成 `Response(status=0, upgrade=None)`。手机会把这组帧
            // 当成应答成功，继续等待 `ServerAvailable`，直到 15 秒后才报 15006。
            // 仅允许普通回退且非同网必需 P2P 的服务留在当前 WLAN 线路继续普通通道应答；
            // 未开启回退、同网必需 P2P（如 `pcmanager:miNfcShare`）或后端不可用时必须立即丢弃子路由。
            let requested_p2p = request.request_conn_type == P2P_MEDIUM_TYPE
                || upgrade
                    .as_ref()
                    .is_some_and(|frame| frame.server_query.is_some());
            let p2p_backend_unavailable = p2p.is_some_and(|policy| !policy.p2p_supported());
            if requested_p2p
                && (!profile.accept_p2p_upgrade_fallback
                    || profile.requires_p2p_on_lan(&route.wire_service)
                    || p2p_backend_unavailable)
            {
                tracing::warn!(
                    service = %route.service,
                    wire_service = %route.wire_service,
                    logi_conn_id = id,
                    conn_type = request.request_conn_type,
                    "WLAN RPC 未获准 P2P 升级，拒绝发送不带升级信息的成功应答"
                );
                return Ok(InboundRequestOutcome::DropRoute);
            }
        }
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
        RouteStage::Handshaking(AuthPhase::AwaitingAck(server))
    } else {
        RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol)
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

/// 仅当存在待建组的本地 Autonomous GO 路由时才向无线网卡驱动查询就绪超时，
/// 避免空闲 WLAN 会话每轮触发同步 CoreWiFi/WLAN 驱动查询。
fn resolve_local_go_prep_timeout(has_preparing: bool, p2p: Option<&P2pPolicy>) -> Option<Duration> {
    if !has_preparing {
        return None;
    }
    Some(
        p2p.and_then(P2pPolicy::effective_readiness_timeout)
            .map(|d| d.saturating_add(Duration::from_millis(500)))
            .map_or(LOCAL_P2P_GO_PREP_TIMEOUT, |d| {
                d.max(LOCAL_P2P_GO_PREP_TIMEOUT)
            }),
    )
}

/// 轮询处于后台 Autonomous GO 建组或等待 `ResponseAck` 宽限期的子路由。
#[allow(clippy::too_many_arguments)]
pub(super) fn poll_local_p2p_go_routes(
    routes: &mut HashMap<u32, Route>,
    route_events: &mut Vec<EngineEvent>,
    pending_p2p_server_upgrades: &mut Vec<WlanP2pServerUpgrade>,
    p2p: Option<&P2pPolicy>,
    host: Option<&dyn HostAdapter>,
    auth: &mut AuthenticatedWlan,
    local_info: &TrustedDeviceInfoFrame,
    registry: &ServiceRegistry,
    stop: &StopToken,
) -> Result<()> {
    use std::sync::mpsc::TryRecvError;
    let ids: Vec<u32> = routes
        .iter()
        .filter_map(|(&id, route)| {
            matches!(route.stage, RouteStage::PreparingLocalGo(_)).then_some(id)
        })
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let has_preparing = ids.iter().any(|id| {
        matches!(
            routes.get(id).map(|route| &route.stage),
            Some(RouteStage::PreparingLocalGo(GoPhase::Preparing(_)))
        )
    });
    let prep_timeout =
        resolve_local_go_prep_timeout(has_preparing, p2p).unwrap_or(LOCAL_P2P_GO_PREP_TIMEOUT);
    for id in ids {
        let Some(mut route) = routes.remove(&id) else {
            continue;
        };
        let stage = std::mem::replace(&mut route.stage, RouteStage::AwaitingSocket);
        match stage {
            RouteStage::PreparingLocalGo(GoPhase::Preparing(mut prep)) => {
                if stop.is_stopped() {
                    prep.prep_stop.request_stop();
                    continue;
                }
                let outcome = match prep.rx.try_recv() {
                    Ok(Ok(prepared)) => Some(Ok(prepared)),
                    Ok(Err(error)) => {
                        tracing::warn!(
                            elapsed_ms = prep.started_at.elapsed().as_millis() as u64,
                            "GO 建组轮询：收到后台线程失败结果"
                        );
                        Some(Err(format!("{error:#}")))
                    }
                    Err(TryRecvError::Disconnected) => {
                        tracing::warn!(
                            elapsed_ms = prep.started_at.elapsed().as_millis() as u64,
                            "GO 建组轮询：后台建组线程意外断开"
                        );
                        Some(Err("本地 Autonomous GO 建组线程意外退出".into()))
                    }
                    Err(TryRecvError::Empty) if prep.started_at.elapsed() >= prep_timeout => {
                        tracing::warn!(
                            elapsed_ms = prep.started_at.elapsed().as_millis() as u64,
                            "GO 建组轮询：触发本地等待超时上限"
                        );
                        Some(Err("本地 Autonomous GO 建组超时".into()))
                    }
                    Err(TryRecvError::Empty) => None,
                };
                match outcome {
                    None => {
                        route.stage = RouteStage::PreparingLocalGo(GoPhase::Preparing(prep));
                        routes.insert(id, route);
                    }
                    Some(Ok(prepared)) => {
                        let peer_id = route
                            .peer_id
                            .context("本地 Autonomous GO 缺少对端路由 ID")?;
                        // HyperOS 4 在进入客户端升级状态后会丢弃独立升级帧（项目 issue #4）。
                        // 建组结果随本次加密应答发送，只有换钥后的新请求需要再次下发。
                        send_subroute_accept_response_with_upgrade(
                            auth.transport(),
                            route.local_id,
                            peer_id,
                            id,
                            &route.keys,
                            Some(prepared.server_available.clone()),
                        )
                        .inspect_err(|_| tracing::warn!("GO 协商：携带 ServerAvailable 的应答发送失败"))?;
                        tracing::info!(
                            elapsed_ms = prep.started_at.elapsed().as_millis() as u64,
                            "GO 协商：已发送携带 ServerAvailable 的应答"
                        );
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
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                "WLAN RPC 已在加密应答中下发本地建组参数，直接交接服务端"
                            );
                            pending_p2p_server_upgrades.push(handoff);
                        } else {
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                "WLAN RPC 已在加密应答中下发本地建组参数，等待确认"
                            );
                            route.stage = RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(
                                Box::new(AwaitingAckForLocalP2pGo {
                                    server_available: prepared.server_available,
                                    handoff,
                                    sent_at: Instant::now(),
                                }),
                            ));
                            routes.insert(id, route);
                        }
                    }
                    Some(Err(reason)) => {
                        prep.prep_stop.request_stop();
                        tracing::warn!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            %reason,
                            "本地 Autonomous GO 建组失败或超时，按策略评估同网回退或客户端入组"
                        );
                        let peer_id = route
                            .peer_id
                            .context("P2P 建组失败回退缺少对端路由 ID")?;
                        if let Some((status, reject)) =
                            registry.wlan_profile(&route.service).and_then(|profile| {
                                try_lan_fallback_response(
                                    &route.wire_service,
                                    &profile,
                                    &prep.request,
                                    local_info,
                                    auth,
                                    p2p,
                                    host,
                                )
                            })
                        {
                            let outer = encode_protocol_miconnect_frame(
                                route.local_id,
                                peer_id,
                                id,
                                &reject,
                                Some(&route.keys),
                            )?;
                            send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
                            tracing::info!(
                                service = %route.service,
                                wire_service = %route.wire_service,
                                logi_conn_id = id,
                                status,
                                "本地 Autonomous GO 失败后已回复同网回退"
                            );
                            if let Some(peer) = auth.peer_identity() {
                                route_events.push(EngineEvent::InboundLanFallbackTriggered {
                                    peer,
                                    service_name: route.service.clone(),
                                    wire_service: route.wire_service.clone(),
                                });
                            }
                        } else if let Some(p2p) = p2p.filter(|p| {
                            p.allow_client_join_for_service_for_wire(
                                &route.wire_service,
                                prep.peer_on_lan,
                                prep.p2p_required_on_lan,
                            )
                        }) {
                            let reply = p2p.build_p2p_upgrade_reply_for_service(
                                &route.wire_service,
                                prep.p2p_required_on_lan,
                                prep.server_query.as_ref(),
                                &local_info.ip,
                                prep.peer_on_lan,
                            );
                            route.p2p_roles = P2pPolicy::client_role_pair_types_in_reply(&reply);
                            if route.p2p_roles.is_empty() {
                                continue;
                            }
                            send_subroute_accept_response_with_upgrade(
                                auth.transport(),
                                route.local_id,
                                peer_id,
                                id,
                                &route.keys,
                                Some(reply),
                            )?;
                            route.stage = RouteStage::Handshaking(
                                AuthPhase::AwaitingP2pServerAvailable(prep.request.clone()),
                            );
                            routes.insert(id, route);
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
            RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(state)) => {
                if state.sent_at.elapsed() >= LOCAL_P2P_GO_ACK_GRACE {
                    tracing::info!(
                        elapsed_ms = state.sent_at.elapsed().as_millis() as u64,
                        service = %route.service,
                        wire_service = %route.wire_service,
                        logi_conn_id = id,
                        "WLAN RPC 确认宽限期满，交接已下发参数的本地建组会话"
                    );
                    pending_p2p_server_upgrades.push(state.handoff);
                } else {
                    route.stage = RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(state));
                    routes.insert(id, route);
                }
            }
            other => {
                route.stage = other;
                routes.insert(id, route);
            }
        }
    }
    Ok(())
}

/// 驱动已存在子路由上的单条逻辑控制帧状态转移（不含 `Disconnect` 提前分流）。
#[allow(clippy::too_many_arguments)]
pub(super) fn transition_route_logical_frame(
    auth: &mut AuthenticatedWlan,
    account_uid: &str,
    local_info: &TrustedDeviceInfoFrame,
    registry: &ServiceRegistry,
    auth_ctx: Option<&SubrouteAuthContext>,
    p2p: Option<&Arc<P2pPolicy>>,
    host: Option<&dyn HostAdapter>,
    route_events: &mut Vec<EngineEvent>,
    route: &mut Route,
    peer_id: u8,
    id: u32,
    encrypted: bool,
    lease_id: Option<&ChannelLeaseId>,
    frame: Frame,
    upgrade: Option<LogiConnUpgradeFrame>,
    rejection: &mut Option<u32>,
    stop: &StopToken,
) -> Result<LogicalTransitionOutput> {
    let local_device_type = auth_ctx
        .map(|ctx| ctx.identity.device_type)
        .unwrap_or_else(|| u32::try_from(local_info.device_type).unwrap_or_default());
    let mut job = None;
    let mut keep_route = true;
    let mut p2p_handoff = None;
    let mut p2p_server_handoff = None;

    registry.admitted_spec(
        &route.service,
        AuthenticatedTrust::SameAccount,
        MediumKind::Wlan,
    )?;
    let stage = std::mem::replace(&mut route.stage, RouteStage::AwaitingSocket);
    match (stage, frame) {
        (RouteStage::Handshaking(AuthPhase::AwaitingReciprocal(client)), Frame::SyncInfo(sync)) => {
            let service_matches = sync.service_name == route.wire_service
                || (!sync.service_name.is_empty()
                    && registry.wlan_wire_profile(&sync.service_name).is_some()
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
                let ctx = auth_ctx.context("逻辑 SyncInfo 请求回退认证但缺少本机认证上下文")?;
                let (fallback, first_outer) =
                    FallbackAuthState::start(&ctx.identity, route.local_id, peer_id, id)?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &first_outer)?;
                if let Some(embedded) = decode_sync_info_embedded_frame(&sync)? {
                    let Some(Frame::AuthHandshake(embedded_auth)) = embedded.frame else {
                        bail!("回退 SyncInfo 携带了未知内嵌帧");
                    };
                    route.stage = advance_fallback_auth(
                        auth,
                        route,
                        client,
                        fallback,
                        embedded_auth,
                        peer_id,
                        id,
                        ctx,
                        stop,
                    )?;
                } else {
                    route.stage = RouteStage::Handshaking(AuthPhase::FallbackAuth(
                        client,
                        Box::new(fallback),
                    ));
                }
            } else {
                super::subroute_auth::validate_reciprocal_sync(
                    &route.keys,
                    auth.peer(),
                    account_uid,
                    &sync,
                )?;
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
                route.stage = RouteStage::Handshaking(AuthPhase::AwaitingResponse(client));
            }
        }
        (
            RouteStage::Handshaking(AuthPhase::FallbackAuth(client, fallback)),
            Frame::AuthHandshake(auth_frame),
        ) => {
            let ctx = auth_ctx.context("子路由回退认证缺少本机认证上下文")?;
            route.peer_id.get_or_insert(peer_id);
            route.stage = advance_fallback_auth(
                auth,
                route,
                client,
                *fallback,
                auth_frame,
                peer_id,
                id,
                ctx,
                stop,
            )?;
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingResponse(client)), Frame::Response(response)) => {
            if response.status != 0 {
                // HyperOS 在信任等级不匹配等拒绝场景（如 52019）可能返回明文非零 Response，保留错误码供上层回退重试。
                *rejection = Some(response.status);
                bail!(
                    "对端拒绝逻辑路由应答 (status={}): {}",
                    response.status,
                    response.description
                );
            }
            ensure!(encrypted, "拒绝未认证逻辑路由应答");
            let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                status: 0,
                private_data: Vec::new(),
                first_sequence: 0,
                options: None,
            });
            let outer = encode_protocol_miconnect_frame(
                route.local_id,
                peer_id,
                id,
                &ack,
                Some(&route.keys),
            )?;
            send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
            if route.used_fallback_auth {
                let req_port = client.peer_port_request_protocol()?;
                let connected = encode_connected_payload_v2(peer_id, &req_port, &route.keys)?;
                send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)?;
            }
            route.stage = RouteStage::Handshaking(AuthPhase::AwaitingPort(client));
            if let (Some(peer), Some(lease_id)) = (auth.peer_identity(), lease_id.cloned()) {
                lease_id.confirmed();
                route_events.push(EngineEvent::LogicalChannelConfirmed {
                    peer,
                    service_name: route.service.clone(),
                    trust_level: route.trust_level,
                    lease_id,
                });
            }
        }
        (
            RouteStage::Handshaking(
                AuthPhase::AwaitingReciprocal(_) | AuthPhase::FallbackAuth(..),
            ),
            Frame::Response(response),
        ) if response.status != 0 => {
            // 拒绝应答（含明文 52019 等错误码）可以先于对端回传 SyncInfo 或认证完成；成功应答仍须通过完整的加密与凭据检查。
            *rejection = Some(response.status);
            bail!(
                "对端拒绝逻辑路由请求 (status={}): {}",
                response.status,
                response.description
            );
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingRequest), Frame::Request(request)) => {
            ensure!(encrypted, "拒绝未加密的入站子路由请求");
            let profile = registry
                .wlan_profile(&route.service)
                .context("缺少 WLAN 线路配置")?;
            match admit_and_respond_inbound_request(
                auth,
                registry,
                local_info,
                local_device_type,
                p2p,
                host,
                route_events,
                route,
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
        (RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(state)), Frame::ResponseAck(ack)) => {
            tracing::info!(
                elapsed_ms = state.sent_at.elapsed().as_millis() as u64,
                status = ack.status,
                "GO 协商：收到 ResponseAck"
            );
            if !encrypted {
                tracing::warn!("GO 协商：ResponseAck 未加密");
            }
            ensure!(
                encrypted && ack.status == 0,
                "对端拒绝或未认证本地 P2P GO 升级确认"
            );
            tracing::info!(
                service = %route.service,
                wire_service = %route.wire_service,
                logi_conn_id = id,
                "WLAN RPC 收到加密确认，交接本地建组会话"
            );
            p2p_server_handoff = Some(state.handoff);
            keep_route = false;
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingRequest), Frame::AuthHandshake(first)) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                first,
            )?;
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(
                InboundAuthTarget::AwaitingRequest,
                state,
            ));
        }
        (
            RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request)),
            Frame::ResponseAck(ack),
        ) => {
            ensure!(encrypted && ack.status == 0, "对端拒绝或未认证 P2P 升级确认");
            if is_p2p_server_available(&upgrade) {
                let (config, role_pair_type) = extract_p2p_offer(upgrade)?;
                anyhow::ensure!(
                    route.p2p_roles.contains(&role_pair_type),
                    "ServerAvailable 选择了未协商的 Wi-Fi 直连角色 {role_pair_type}"
                );
                let profile = registry
                    .wlan_profile(&route.service)
                    .context("缺少 WLAN 线路配置")?;
                tracing::info!(
                    service = %route.service,
                    wire_service = %route.wire_service,
                    logi_conn_id = id,
                    "WLAN RPC 在 ResponseAck 中收到加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                );
                let interfaces = host.map(HostAdapter::local_interfaces).unwrap_or_default();
                let p2p_required_on_lan = profile.requires_p2p_on_lan(&route.wire_service);
                p2p_handoff = Some(WlanP2pUpgrade {
                    peer_on_lan: crate::transport::p2p::session_peer_on_local_lan(
                        auth.transport(),
                        &interfaces,
                    ),
                    p2p_required_on_lan,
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
                keep_route = false;
            } else {
                // 部分对端先回普通 ResponseAck，再发送独立的 ServerAvailable 帧。
                route.stage =
                    RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request));
            }
        }
        (
            RouteStage::Handshaking(AuthPhase::AwaitingP2pServerAvailable(request)),
            Frame::AuthHandshake(first),
        ) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                first,
            )?;
            route.request = Some(request.clone());
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(
                InboundAuthTarget::P2pClient(request),
                state,
            ));
        }
        (RouteStage::PreparingLocalGo(GoPhase::Preparing(prep)), Frame::AuthHandshake(first)) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                first,
            )?;
            // 保持后台 Autonomous GO 建组线程继续运行，不中断已启动的建组流程；
            // 认证期间 poll_local_p2p_go_routes 会跳过 InboundAuth，避免用旧密钥发包。
            route.request = Some(prep.request.clone());
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(
                InboundAuthTarget::PreparingLocalGo(prep),
                state,
            ));
        }
        (
            RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(go_state)),
            Frame::AuthHandshake(first),
        ) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                first,
            )?;
            // 认证期间暂停 400ms 宽限期计时，待换钥完成后再按新密钥续发。
            route.request = Some(go_state.handoff.request.clone());
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(
                InboundAuthTarget::AwaitingLocalGoAck(go_state),
                state,
            ));
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingAck(server)), Frame::AuthHandshake(first))
            if route.request.is_some() && route.direction == ChannelDirection::Inbound =>
        {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            let mut state = Box::new(inbound_auth::InboundAuth::new(ctx, auth.peer())?);
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                first,
            )?;
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(
                InboundAuthTarget::WlanServer(server),
                state,
            ));
        }
        (
            RouteStage::Handshaking(AuthPhase::InboundAuth(target, mut state)),
            Frame::AuthHandshake(next),
        ) => {
            let route_peer_id = route.peer_id.context("缺少入站对端线路编号")?;
            state.advance(
                auth,
                route.local_id,
                route_peer_id,
                id,
                &route.service,
                &mut route.keys,
                next,
            )?;
            route.stage = RouteStage::Handshaking(AuthPhase::InboundAuth(target, state));
        }
        (
            RouteStage::Handshaking(AuthPhase::InboundAuth(target, state)),
            Frame::Request(request),
        ) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            ensure!(encrypted, "拒绝未加密的入站认证后续请求");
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
                    tracing::info!(
                        service = %route.service,
                        "WLAN 入站设备认证完成，已应答重发请求，等待确认"
                    );
                    route.request = request.further_confirm.then_some(request);
                    route.stage = RouteStage::Handshaking(AuthPhase::AwaitingAck(server));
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
                    route.stage = RouteStage::PreparingLocalGo(GoPhase::Preparing(prep));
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
                        Some(go_state.server_available.clone()),
                    )
                    .inspect_err(|_| tracing::warn!("GO 协商：换钥后重发 ServerAvailable 失败"))?;
                    tracing::info!(
                        elapsed_ms = go_state.sent_at.elapsed().as_millis() as u64,
                        "GO 协商：换钥后已重发 ServerAvailable"
                    );
                    if !request.further_confirm {
                        tracing::info!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            "WLAN 入站认证完成，新密钥加密的应答已携带建组参数"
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
                        route.stage = RouteStage::PreparingLocalGo(GoPhase::AwaitingAck(go_state));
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
                        p2p,
                        host,
                        route_events,
                        route,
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
        (
            RouteStage::Handshaking(AuthPhase::InboundAuth(target, state)),
            Frame::ResponseAck(ack),
        ) => {
            let ctx = auth_ctx.context("入站快速连接回退缺少认证上下文")?;
            ensure!(encrypted && ack.status == 0, "对端拒绝或未认证逻辑路由确认");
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
                    route.stage = RouteStage::Handshaking(AuthPhase::AwaitingAck(server));
                    job = start_accept_or_defer_job(auth, route, registry)?;
                }
                InboundAuthTarget::AwaitingLocalGoAck(mut go_state) => {
                    go_state.handoff.keys = route.keys.clone();
                    tracing::info!(
                        service = %route.service,
                        wire_service = %route.wire_service,
                        logi_conn_id = id,
                        "WLAN 入站认证完成，收到新密钥确认并交接本地建组会话"
                    );
                    p2p_server_handoff = Some(go_state.handoff);
                    keep_route = false;
                }
                InboundAuthTarget::P2pClient(orig_req) => {
                    if is_p2p_server_available(&upgrade) {
                        let (config, role_pair_type) = extract_p2p_offer(upgrade)?;
                        anyhow::ensure!(
                            route.p2p_roles.contains(&role_pair_type),
                            "ServerAvailable 选择了未协商的 Wi-Fi 直连角色 {role_pair_type}"
                        );
                        let profile = registry
                            .wlan_profile(&route.service)
                            .context("缺少 WLAN 线路配置")?;
                        tracing::info!(
                            service = %route.service,
                            wire_service = %route.wire_service,
                            logi_conn_id = id,
                            "WLAN 入站设备认证完成并在 ResponseAck 中收到加密 P2P ServerAvailable，交接至 Wi-Fi Direct 升级"
                        );
                        let interfaces =
                            host.map(HostAdapter::local_interfaces).unwrap_or_default();
                        let p2p_required_on_lan = profile.requires_p2p_on_lan(&route.wire_service);
                        p2p_handoff = Some(WlanP2pUpgrade {
                            peer_on_lan: crate::transport::p2p::session_peer_on_local_lan(
                                auth.transport(),
                                &interfaces,
                            ),
                            p2p_required_on_lan,
                            service_name: route.service.clone(),
                            wire_service: route.wire_service.clone(),
                            local_id: route.local_id,
                            peer_id,
                            logi_conn_id: id,
                            keys: route.keys.clone(),
                            request: orig_req,
                            config,
                            role_pair_type,
                        });
                        keep_route = false;
                    } else {
                        route.stage = RouteStage::Handshaking(
                            AuthPhase::AwaitingP2pServerAvailable(orig_req),
                        );
                    }
                }
                InboundAuthTarget::AwaitingRequest | InboundAuthTarget::PreparingLocalGo(_) => {
                    unreachable!("已在上方提前拒绝")
                }
            }
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingAck(server)), Frame::ResponseAck(ack)) => {
            ensure!(encrypted && ack.status == 0, "对端拒绝或未认证逻辑路由确认");
            route.stage = RouteStage::Handshaking(AuthPhase::AwaitingAck(server));
            job = start_accept_or_defer_job(auth, route, registry)?;
        }
        (RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol), Frame::ResponseAck(ack))
            if encrypted && ack.status == 0 =>
        {
            route.stage = RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol);
        }
        (RouteStage::AwaitingSocket, Frame::ResponseAck(ack)) if encrypted && ack.status == 0 => {
            route.stage = RouteStage::AwaitingSocket;
        }
        (RouteStage::EstablishedProxy(active), Frame::ResponseAck(ack))
            if encrypted && ack.status == 0 =>
        {
            route.stage = RouteStage::EstablishedProxy(active);
        }
        (unexpected_stage, unexpected_frame) => {
            // 不能把未知或迟到的认证帧当成已认证确认；仅记录可公开的拒绝类型，便于区分对端拒绝与本端阶段错误。
            let auth_alert = match &unexpected_frame {
                Frame::AuthHandshake(frame) => crate::session::client_auth::handshake_alert(&frame.data),
                _ => None,
            };
            bail!(
                "逻辑子路由协商阶段不匹配 (service={}, stage={}, frame={}, encrypted={}, auth_alert={:?})",
                route.service,
                stage_name(&unexpected_stage),
                frame_name(&unexpected_frame),
                encrypted,
                auth_alert
            );
        }
    }

    Ok(LogicalTransitionOutput {
        job,
        keep_route,
        p2p_handoff,
        p2p_server_handoff,
    })
}

#[allow(clippy::too_many_arguments)]
fn advance_fallback_auth(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    client: ChannelRpcClient,
    mut fallback: FallbackAuthState,
    auth_frame: AuthHandshakeFrame,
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
        FallbackProgress::InProgress => Ok(RouteStage::Handshaking(AuthPhase::FallbackAuth(
            client,
            Box::new(fallback),
        ))),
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
            Ok(RouteStage::Handshaking(AuthPhase::AwaitingResponse(client)))
        }
    }
}

pub(super) fn start_accept_or_defer_job(
    auth: &mut AuthenticatedWlan,
    route: &mut Route,
    registry: &ServiceRegistry,
) -> Result<Option<NegotiatedRpc>> {
    route.request = None;
    let server = match std::mem::replace(
        &mut route.stage,
        RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol),
    ) {
        RouteStage::Handshaking(AuthPhase::AwaitingAck(server)) => server,
        RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol) => None,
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
            route.stage = RouteStage::Handshaking(AuthPhase::AwaitingChannelProtocol);
            Ok(None)
        }
    }
}

pub(super) fn complete_route(
    route: &mut Route,
    peer_ip: IpAddr,
    kind: SocketJobKind,
) -> NegotiatedRpc {
    if !matches!(route.stage, RouteStage::EstablishedProxy(_)) {
        route.stage = RouteStage::AwaitingSocket;
    }
    route.lease = route.sender.as_ref().map(PluginRouteGuard::sender);
    NegotiatedRpc {
        service_name: route.service.clone(),
        direction: route.direction,
        trust_level: route.trust_level,
        sender: route.sender.take(),
        alive: route.alive.clone(),
        job: RpcSocketJob::new(kind, peer_ip, route.alive.clone()),
    }
}

/// 判断线路超时值是否满足当前 WLAN 配置文件或 HyperOS 客户端常规协商超时（10s/15s/20s）。
pub(in crate::session) fn is_accepted_wire_timeout(timeout: u32, profile_timeout: u32) -> bool {
    timeout == profile_timeout || matches!(timeout, LOGICAL_SYNC_TIMEOUT_MS | 15_000 | 20_000)
}

/// 检查升级帧是否仅为可安全忽略的 P2P `ServerQuery` 试探，拒绝已包含切网凭证或地址的帧。
pub(super) fn is_benign_p2p_server_query(upgrade: &Option<LogiConnUpgradeFrame>) -> bool {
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
pub(in crate::session) fn is_accepted_route_request_params(
    request: &LogiConnRequestFrame,
    upgrade: &Option<LogiConnUpgradeFrame>,
    profile: &WlanChannelProfile,
    exact_direct_root_medium: bool,
) -> bool {
    if !request.field7_enabled || !profile.permits_wire_service(&request.service_name) {
        return false;
    }
    if profile.accepts_p2p_upgrade_request(&request.service_name) {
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

#[cfg(test)]
mod tests {
    use super::{extract_p2p_offer, resolve_local_go_prep_timeout};
    use crate::driver_api::{
        wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState, WifiInterfaceInfo,
            WifiP2pDriver,
        },
        StopToken,
    };
    use crate::transport::p2p::{P2pPolicy, P2pPreference, ROLE_PAIR_GC_GO};
    use crate::wire::netbus_frame::{
        ConnectMediumServerConfig, KcpConfig, LogiConnServerAvailableFrame,
        LogiConnUpgradeFrame, WifiP2pConfig,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    struct CountingWifiDriver {
        wifi_info_calls: Arc<AtomicUsize>,
    }

    impl WifiP2pDriver for CountingWifiDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities::default()
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            self.wifi_info_calls.fetch_add(1, Ordering::SeqCst);
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                mac_addr: "02:00:00:00:00:01".into(),
                frequency_mhz: 5180,
                interface: None,
            })
        }

        fn join_group(
            &self,
            _config: &P2pJoinConfig,
            _stop: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("unused in test")
        }
    }

    #[test]
    fn idle_local_go_poll_does_not_query_wifi_driver() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = Arc::new(CountingWifiDriver {
            wifi_info_calls: Arc::clone(&calls),
        });
        let policy = P2pPolicy::new(driver, P2pPreference::Auto);

        assert!(resolve_local_go_prep_timeout(false, Some(&policy)).is_none());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "无 PreparingLocalGo 路由时不得触发无线驱动查询"
        );

        assert!(resolve_local_go_prep_timeout(true, Some(&policy)).is_some());
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "存在 PreparingLocalGo 路由时应正常查询就绪超时"
        );
    }

    #[test]
    fn p2p_offer_uses_outer_kcp_endpoint_when_nested_endpoint_is_missing() {
        let frame = LogiConnUpgradeFrame {
            frame_type: 1,
            server_available: Some(LogiConnServerAvailableFrame {
                server_config: Some(ConnectMediumServerConfig {
                    kcp_config: Some(KcpConfig {
                        ip_addr: "192.0.2.1".into(),
                        port: 12345,
                    }),
                    wifi_p2p_config: Some(WifiP2pConfig::default()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let (config, role_pair_type) = extract_p2p_offer(Some(frame)).unwrap();
        assert_eq!(role_pair_type, ROLE_PAIR_GC_GO);
        assert_eq!(
            config.kcp_server.unwrap().ip_addr,
            "192.0.2.1"
        );
    }
}
