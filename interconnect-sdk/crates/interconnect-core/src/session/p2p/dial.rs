//! 主动升级到 P2P 后开通独立数据通道。新建逻辑连接与延续 BLE 路由共用认证和端口协商。

use super::inbound::check_network_protection;
use super::{P2pDataChannel, PreparedOutboundLocalGo};
use crate::driver_api::wifi_p2p::{P2pAction, P2pAssociation};
use crate::transport::p2p::{
    connect_control_session_from, encode_physical_open, encode_physical_sync, P2pPhysicalInfo,
    P2pPolicy, P2P_MEDIUM_TYPE, ROLE_PAIR_GC_GO,
};
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{
        decode_channel_protocol, is_kcp_timeout, ChannelRpcClient, ResponseOfPeerPort,
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    },
    driver_api::StopToken,
    errors::{SdkError, SdkErrorCode},
    identity::{cert_enrol::DeviceIdentity, profile::account_hash_for_uid},
    netbus::routes::{accepted_response_ack, NetBusSessionEngine},
    session::ble_business::{
        encode_networking_packet, optional_encrypted_sync_info, resolve_local_short_id,
        BleAuthentication,
    },
    session::{
        constants::{WIFI_LAN1_MEDIUM_TYPE, WIFI_LAN_MEDIUM_GROUP},
        shared_routes::master_message_center_request,
    },
    util::clock::unix_ms,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::{
            decode_connected_payload, decode_connected_payload_v2, decode_connected_raw_payload_v2,
            decode_protocol_logical_frame, decode_typed_module_payload,
            encode_connected_payload_v2, encode_logical_transport_packet,
            encode_protocol_miconnect_frame, PayloadModule,
        },
        netbus_frame::{
            decode_miconnect_frame, decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame,
            logi_conn_inner_frame::Frame, phys_conn_frame, request_inner_frame,
            sync_info_inner_frame, upgrade_inner_frame, LogiConnFrame, LogiConnRequestFrame,
            LogiConnUpgradeFrame, WifiP2pConfig, TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        sync_frame::{
            build_device_info_reply, build_device_info_sync, parse_device_info_exchange,
            DeviceInfoExchange, TrustedDeviceInfoFrame,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

/// 延续已协商的 BLE 路由时必须复用原通道客户端及双方逻辑地址。
pub enum P2pOpening<'a> {
    /// 独立建链。提供本机设备信息时先通过 MessageCenter 交换网络状态。
    New {
        networking: Option<&'a TrustedDeviceInfoFrame>,
    },
    /// local 和 remote 是 BLE 逻辑地址，id 是非零逻辑连接标识。
    Resume { local: u8, remote: u8, id: u32 },
}

/// 一次主动拨号所需的身份和服务策略。认证材料必须来自同一运行代次。
pub struct P2pDial<'a> {
    pub opening: P2pOpening<'a>,
    pub request: LogiConnRequestFrame,
    pub channel: &'a ChannelRpcClient,
    pub identity: Option<&'a DeviceIdentity>,
    pub credential: Option<&'a (String, Vec<u8>)>,
    pub keys: Option<&'a DirectionalD2dKeys>,
    pub peer_key_index: Option<u32>,
    pub fallback_short_id: [u8; 4],
    pub device_name: &'a str,
    pub device_type: u32,
}

struct Route {
    id: u32,
    local: u8,
    remote: u8,
    request: LogiConnRequestFrame,
    used_auth: bool,
}

/// 独立根线路在物理确认后可能需要补发首包，续接线路只需完成引入。
struct ControlOpening {
    root: Option<Route>,
    service: Route,
    introduction: Option<LogiConnUpgradeFrame>,
    first_packet: Option<Vec<u8>>,
    physical: Vec<u8>,
    first_response_timeout: Duration,
    port_timeout: Duration,
    data_timeout: Duration,
    attempts: u8,
}

impl Route {
    fn quick(
        &self,
        auth: &BleAuthentication,
        index: Option<u32>,
        credential: Option<&(String, Vec<u8>)>,
    ) -> Result<Option<Vec<u8>>> {
        let request = request_inner_frame(self.request.clone());
        optional_encrypted_sync_info(
            self.request.timeout,
            self.request.trust_level,
            self.request.service_name.clone(),
            &encode_logi_conn_inner_frame(&request)?,
            auth.active_keys.as_ref(),
            index,
            credential,
        )?
        .map(|sync| {
            encode_protocol_miconnect_frame(
                self.local,
                0,
                self.id,
                &sync_info_inner_frame(sync),
                None,
            )
        })
        .transpose()
    }

    fn introduce(
        &self,
        session: &mut XiaomiKcpSession,
        intro: LogiConnUpgradeFrame,
        keys: &DirectionalD2dKeys,
    ) -> Result<()> {
        // 独立引入帧结束对端升级计时，携带同一引入信息的确认帧推进原逻辑路由。
        let mut ack = accepted_response_ack();
        ack.upgrade = Some(intro.clone());
        for inner in [upgrade_inner_frame(intro), ack] {
            session.send_message(&encode_logical_transport_packet(
                self.local,
                self.remote,
                self.id,
                &inner,
                Some(keys),
            )?)?;
        }
        Ok(())
    }

    fn matches(&self, frame: &LogiConnFrame) -> bool {
        frame.logi_conn_id == self.id
            && (frame.remote_id == 0 || frame.remote_id == u32::from(self.local))
    }
}

impl P2pDial<'_> {
    fn prepare_control(
        &self,
        policy: &P2pPolicy,
        config: &WifiP2pConfig,
        association: &P2pAssociation,
        auth: &BleAuthentication,
    ) -> Result<ControlOpening> {
        let short_id = resolve_local_short_id(
            None,
            self.identity.map(|id| id.did.as_str()),
            self.fallback_short_id,
        );
        let uid = self
            .identity
            .map(|id| id.uid.as_str())
            .or_else(|| self.credential.map(|cred| cred.0.as_str()));
        let hash = uid
            .filter(|uid| !uid.is_empty())
            .map(|uid| hex::encode_upper(account_hash_for_uid(uid)))
            .unwrap_or_default();
        let info = P2pPhysicalInfo {
            device_id: &short_id,
            device_name: self.device_name,
            device_type: self.device_type,
            account_hash: &hash,
            wifi_capabilities: policy.wifi_capabilities(Some(false)),
            timestamp_ms: unix_ms(),
        };
        match self.opening {
            P2pOpening::New { networking } => {
                // 业务已在 BLE 明确协商直连时，物理帧和新建的根、子路由都使用介质 32。
                // 旧独立根请求沿用 256 / 128，即使底层已连接临时网络。
                let (medium, group) = if self.request.request_conn_type == P2P_MEDIUM_TYPE {
                    (P2P_MEDIUM_TYPE, P2P_MEDIUM_TYPE)
                } else {
                    (WIFI_LAN1_MEDIUM_TYPE, WIFI_LAN_MEDIUM_GROUP)
                };
                let id = NetBusSessionEngine::new_ble_connection_id();
                let root = networking.map(|_| Route {
                    local: 1,
                    remote: 1,
                    id,
                    used_auth: false,
                    request: LogiConnRequestFrame {
                        request_conn_type: group,
                        ..master_message_center_request()
                    },
                });
                let service = Route {
                    local: if root.is_some() { 2 } else { 1 },
                    remote: 1,
                    id: if root.is_some() { id + 1 } else { id },
                    used_auth: false,
                    request: self.request.clone(),
                };
                let first = root.as_ref().unwrap_or(&service);
                let private = first
                    .quick(auth, self.peer_key_index, self.credential)?
                    .unwrap_or_default();
                let first_packet = Some(if private.is_empty() {
                    encode_logical_transport_packet(
                        1,
                        0,
                        first.id,
                        &request_inner_frame(first.request.clone()),
                        auth.active_keys.as_ref(),
                    )?
                } else {
                    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &private)?
                });
                Ok(ControlOpening {
                    root,
                    service,
                    introduction: None,
                    first_packet,
                    physical: encode_physical_open(&info, medium, group, private)?,
                    first_response_timeout: Duration::from_millis(2500),
                    port_timeout: Duration::from_secs(12),
                    data_timeout: Duration::from_secs(10),
                    attempts: 1,
                })
            }
            P2pOpening::Resume { local, remote, id } => {
                let introduction = policy.client_introduction_for(
                    association,
                    &short_id,
                    config.channel,
                    info.wifi_capabilities,
                );
                Ok(ControlOpening {
                    root: None,
                    service: Route {
                        local,
                        remote,
                        id,
                        used_auth: false,
                        request: self.request.clone(),
                    },
                    first_packet: None,
                    introduction: Some(introduction),
                    physical: encode_physical_sync(&info)?,
                    first_response_timeout: Duration::from_secs(6),
                    port_timeout: Duration::from_secs(15),
                    data_timeout: Duration::from_secs(5),
                    attempts: 12,
                })
            }
        }
    }

    /// 同步入组并完成端口和数据协商。check 负责业务取消，learned 只接收完整握手产物。
    /// 返回前发生的任何失败都释放本次关联，成功后租约由数据通道持有。
    pub fn connect(
        &self,
        policy: &P2pPolicy,
        config: &WifiP2pConfig,
        endpoint: SocketAddr,
        stop: &StopToken,
        check: impl Fn() -> Result<()>,
        learned: impl FnMut(([u8; 32], u32)) -> Result<()>,
    ) -> Result<P2pDataChannel> {
        self.connect_with_role(policy, config, ROLE_PAIR_GC_GO, endpoint, stop, check, learned)
    }

    /// 按已协商出的直连角色同步入组并完成端口与数据协商。
    #[allow(clippy::too_many_arguments)]
    pub fn connect_with_role(
        &self,
        policy: &P2pPolicy,
        config: &WifiP2pConfig,
        role_pair_type: i32,
        endpoint: SocketAddr,
        stop: &StopToken,
        check: impl Fn() -> Result<()>,
        mut learned: impl FnMut(([u8; 32], u32)) -> Result<()>,
    ) -> Result<P2pDataChannel> {
        stop.check()?;
        let session_stop = policy.register_active_p2p_session(stop);
        let check = || {
            session_stop.check()?;
            check()
        };
        session_stop.check()?;
        ensure!(endpoint.port() != 0, "P2P KCP 端口为零");
        ensure!(self.device_type != 0 && self.identity.is_none_or(|id| id.device_type == self.device_type),
            "直连设备类型缺失或与认证身份不匹配");
        if let P2pOpening::Resume { local, remote: _, id } = self.opening {
            ensure!(local != 0 && id != 0, "P2P 续接缺少 BLE 路由地址");
        }
        ensure!(policy.p2p_upgrade_allowed(false), "Wi-Fi Direct 升级不可用");
        let role_pair_type = (role_pair_type != 0)
            .then_some(role_pair_type)
            .unwrap_or(ROLE_PAIR_GC_GO);
        let action = policy
            .preferred_client_join_action_for_role(role_pair_type, false)
            .ok_or_else(|| {
                anyhow::anyhow!("本机没有可执行协商角色 {role_pair_type} 的 Wi-Fi 直连入组动作")
            })?;
        let mut protection = policy.begin_network_protection_for(action);
        policy.require_lan_baseline(&protection)?;
        let mut user_switched_wifi = false;
        let _handshake = policy.begin_p2p_handshake();
        let association = policy.join_for_service_with_role(
            &self.request.service_name,
            false,
            config,
            role_pair_type,
            &session_stop,
            &check,
        )?;
        check()?;
        check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
        let mut auth =
            BleAuthentication::new(self.identity.cloned(), self.keys, self.peer_key_index);
        let mut opening = self.prepare_control(policy, config, &association, &auth)?;
        let mut control = connect_control_session_from(
            Some(association.local_addr),
            endpoint,
            opening.attempts,
            Duration::from_millis(200),
            check,
        )?;
        control.send_message(&opening.physical)?;
        tracing::info!("P2P KCP 控制连接已建立，已发送物理同步请求");
        let mut service = opening.service;
        let mut mc = opening.root;
        let start = Instant::now();
        let mut received = false;
        let mut requested = mc.is_none();
        let mut introduced_at: Option<Instant> = None;
        let mut port_request_sent = false;
        loop {
            check()?;
            check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
            if start.elapsed() >= opening.port_timeout {
                tracing::warn!(
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "等待 P2P 业务端口超时"
                );
                bail!(SdkError::new(SdkErrorCode::Timeout, "等待 P2P 业务端口超时"));
            }
            if !received && start.elapsed() >= opening.first_response_timeout {
                tracing::warn!(
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "等待 P2P 控制响应超时"
                );
                bail!(SdkError::new(SdkErrorCode::Timeout, "等待 P2P 控制响应超时"));
            }
            let msg = match control.receive_message(Duration::from_millis(250)) {
                Ok(msg) => msg,
                Err(error) if is_kcp_timeout(&error) => {
                    // 续接模式下部分机型等待客户端在升级引入后显式发送 RequestOfPeerPort。
                    if matches!(self.opening, P2pOpening::Resume { .. })
                        && !port_request_sent
                        && service.remote != 0
                        && introduced_at
                            .is_some_and(|at| at.elapsed() >= Duration::from_millis(1200))
                    {
                        if let Some(keys) = auth.active_keys.as_ref() {
                            let data = encode_connected_payload_v2(
                                service.remote,
                                &self.channel.peer_port_request_protocol()?,
                                keys,
                            )?;
                            control.send_message(&encode_trans_packet(
                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                &data,
                            )?)?;
                            port_request_sent = true;
                            tracing::info!("P2P 续接静默窗口到期，主动请求业务数据端口");
                        }
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            received = true;
            check()?;
            let packet = decode_trans_packet(&msg).ok();
            let payload = packet.map_or(msg.as_slice(), |packet| packet.payload);
            let kind = packet.map(|packet| packet.data_type);
            let clear = match (kind, auth.active_keys.as_ref()) {
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD), Some(keys)) => {
                    decode_connected_payload(payload, keys).ok()
                }
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2), Some(keys)) => {
                    decode_connected_raw_payload_v2(payload, keys)
                        .or_else(|_| decode_connected_payload_v2(payload, keys))
                        .ok()
                }
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2), None) => {
                    decode_phys_reuse_payload_v2(payload).ok().and_then(
                        |(dest, encrypted, data)| (!encrypted).then(|| (dest, data.to_vec())),
                    )
                }
                _ => None,
            };
            // 已标明负载类型的帧必须按对应版本解包，不能把失败的密文重新解释为裸端口响应。
            if clear.is_none()
                && matches!(
                    kind,
                    Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2)
                )
            {
                continue;
            }
            let (destination, body) = clear
                .as_ref()
                .map(|(dest, body)| (Some(*dest), body.as_slice()))
                .unwrap_or((None, payload));
            if let Ok(proto) = decode_channel_protocol(body) {
                if requested
                    && proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT
                    && destination.is_none_or(|dest| dest == service.local)
                {
                    self.channel.validate_compatible_open_response(body)?;
                    let port = ResponseOfPeerPort::decode(proto.payload)?;
                    tracing::info!(
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "收到 P2P 业务数据端口应答"
                    );
                    let address = SocketAddr::new(endpoint.ip(), u16::try_from(port.port)?);
                    let active = super::data::ActiveRoute {
                        local: service.local,
                        id: service.id,
                        keys: auth.active_keys,
                    };
                    let mut channel = P2pDataChannel::negotiate(
                        control,
                        association,
                        active,
                        session_stop.clone(),
                        self.channel,
                        address,
                        port.server_channel_id,
                        opening.data_timeout,
                        check,
                    )?;
                    check_network_protection(
                        policy,
                        &mut protection,
                        action,
                        &mut user_switched_wifi,
                    )?;
                    if !user_switched_wifi && action == P2pAction::JoinConcurrentGc {
                        policy.record_concurrent_session_verified(action);
                    }
                    channel.attach_protection(
                        policy.spawn_protection_watchdog(
                            protection,
                            action,
                            session_stop,
                            Duration::from_millis(250),
                        ),
                        std::sync::Arc::clone(policy.rate_coordinator()),
                    );
                    return Ok(channel);
                }
            }
            if let (Some(root), Some(keys), Ok((PayloadModule::Networking, body))) =
                (&mc, &auth.active_keys, decode_typed_module_payload(body))
            {
                if destination.is_some_and(|dest| dest != root.local) {
                    continue;
                }
                if let Ok(exchange) = parse_device_info_exchange(body) {
                    if let (
                        DeviceInfoExchange::Request { .. },
                        P2pOpening::New {
                            networking: Some(info),
                        },
                    ) = (exchange, &self.opening)
                    {
                        let reply = build_device_info_reply(0, Some((*info).clone()))?;
                        control.send_message(&encode_networking_packet(
                            root.remote,
                            &reply,
                            keys,
                        )?)?;
                    }
                    if !requested {
                        let quick = service
                            .quick(&auth, Some(auth.peer_key_index), self.credential)?
                            .context("缺少 P2P 子路由快连凭据")?;
                        control.send_message(&encode_trans_packet(
                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                            &quick,
                        )?)?;
                        requested = true;
                    }
                }
            }
            if clear.is_some() {
                continue;
            }
            let Some(mut v0) = decode_miconnect_frame(payload)
                .ok()
                .and_then(|mc| mc.frame_v0)
            else {
                continue;
            };
            if let Some(physical) = v0.phys_conn_frame {
                match physical.frame {
                    Some(phys_conn_frame::Frame::DisconnectRequest(_)) => {
                        bail!("对端已断开 P2P 控制连接")
                    }
                    Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)) => {
                        ensure!(
                            response.result_code == 0,
                            "对端拒绝 P2P 物理同步，状态码 {}",
                            response.result_code
                        );
                        tracing::info!("收到 P2P 物理同步应答");
                        if let Some(embedded) = decode_miconnect_frame(&response.conn_private_data)
                            .ok()
                            .and_then(|mc| mc.frame_v0)
                        {
                            v0.logi_conn_frames.extend(embedded.logi_conn_frames);
                        }
                        if let (Some(keys), Some(intro)) =
                            (&auth.active_keys, opening.introduction.take())
                        {
                            service.introduce(&mut control, intro, keys)?;
                            introduced_at = Some(Instant::now());
                            tracing::info!("已发送 P2P ClientIntroduction 升级引入帧");
                        }
                        if v0.logi_conn_frames.is_empty() {
                            if let Some(packet) = opening.first_packet.take() {
                                control.send_message(&packet)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            for frame in &v0.logi_conn_frames {
                let root = mc.as_mut().filter(|route| route.matches(frame));
                let is_root = root.is_some();
                if !is_root && !service.matches(frame) {
                    continue;
                }
                self.handle_logical(
                    &mut control,
                    root.unwrap_or(&mut service),
                    is_root,
                    frame,
                    &mut auth,
                    &mut port_request_sent,
                    &mut learned,
                )?;
            }
        }
    }

    /// 作为本地 Autonomous GO 服务端接收对端手机连入 KCP 控制端口并完成出站业务数据通道协商。
    ///
    /// 用于本机仅允许并发建组（不支持并发入组或禁止切网）的出站互传/投屏场景；
    /// 成功返回后 `P2pDataChannel` 持有 `LocalP2pGoGuard` 与主网保护看门狗直至业务结束。
    pub fn accept_hosted(
        &self,
        policy: &P2pPolicy,
        mut hosted: PreparedOutboundLocalGo,
        stop: &StopToken,
        check: impl Fn() -> Result<()>,
        mut learned: impl FnMut(([u8; 32], u32)) -> Result<()>,
    ) -> Result<P2pDataChannel> {
        use crate::wire::netbus_frame::{
            build_miconnect_physical_sync_response, DeviceInfo, LogiConnClientIntroductionAckFrame,
            NetworkInfo, OptionalBool, PhysConnSyncDeviceInfoResponseFrame, WifiCapabilites,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        };
        use std::io::ErrorKind;

        stop.check()?;
        let session_stop = policy.register_active_p2p_session(stop);
        let check = || {
            session_stop.check()?;
            check()
        };
        session_stop.check()?;
        ensure!(
            self.device_type != 0
                && self
                    .identity
                    .is_none_or(|id| id.device_type == self.device_type),
            "直连设备类型缺失或与认证身份不匹配"
        );
        if let P2pOpening::Resume {
            local,
            remote: _,
            id,
        } = self.opening
        {
            ensure!(local != 0 && id != 0, "P2P 续接缺少 BLE 路由地址");
        }
        let action = P2pAction::HostAutonomousGo;
        let mut protection = policy.begin_network_protection_for(action);
        policy.require_lan_baseline(&protection)?;
        let mut user_switched_wifi = false;
        let _handshake = policy.begin_p2p_handshake();

        let accept_deadline = Instant::now() + Duration::from_secs(18);
        let mut control = loop {
            check()?;
            check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
            let remaining = accept_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(SdkError::new(SdkErrorCode::Timeout, "等待手机接入本机 Autonomous GO KCP 控制端口超时"));
            }
            match hosted
                .listener
                .accept_next(remaining.min(Duration::from_millis(250)))
            {
                Ok(session) => break session,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == ErrorKind::TimedOut) => {}
                Err(error) => return Err(error),
            }
        };
        let peer_endpoint = control.peer_addr()?;
        let association = P2pAssociation {
            local_addr: std::net::IpAddr::V4(hosted.local_addr),
            interface: hosted.interface,
            guard: Box::new(hosted.go_guard),
        };
        let mut auth =
            BleAuthentication::new(self.identity.cloned(), self.keys, self.peer_key_index);
        let mut opening =
            self.prepare_control(policy, &WifiP2pConfig::default(), &association, &auth)?;
        let short_id = resolve_local_short_id(
            None,
            self.identity.map(|id| id.did.as_str()),
            self.fallback_short_id,
        );
        let uid = self
            .identity
            .map(|id| id.uid.as_str())
            .or_else(|| self.credential.map(|cred| cred.0.as_str()))
            .unwrap_or("");
        let account_hash = if uid.is_empty() {
            String::new()
        } else {
            hex::encode_upper(account_hash_for_uid(uid))
        };
        let mut service = opening.service;
        let mut mc = opening.root;
        let start = Instant::now();
        let mut received = false;
        let mut requested = mc.is_none();
        let mut introduced_at: Option<Instant> = None;
        let mut port_request_sent = false;
        loop {
            check()?;
            check_network_protection(policy, &mut protection, action, &mut user_switched_wifi)?;
            if start.elapsed() >= opening.port_timeout {
                bail!(SdkError::new(SdkErrorCode::Timeout, "等待本地 Autonomous GO 业务数据端口超时"));
            }
            if !received && start.elapsed() >= opening.first_response_timeout {
                bail!(SdkError::new(SdkErrorCode::Timeout, "等待手机在本地 Autonomous GO 上发送物理同步超时"));
            }
            let msg = match control.receive_message(Duration::from_millis(250)) {
                Ok(msg) => msg,
                Err(error) if is_kcp_timeout(&error) => {
                    if matches!(self.opening, P2pOpening::Resume { .. })
                        && !port_request_sent
                        && service.remote != 0
                        && introduced_at
                            .is_some_and(|at| at.elapsed() >= Duration::from_millis(1200))
                    {
                        if let Some(keys) = auth.active_keys.as_ref() {
                            let data = encode_connected_payload_v2(
                                service.remote,
                                &self.channel.peer_port_request_protocol()?,
                                keys,
                            )?;
                            control.send_message(&encode_trans_packet(
                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                &data,
                            )?)?;
                            port_request_sent = true;
                        }
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            received = true;
            check()?;
            let packet = decode_trans_packet(&msg).ok();
            let payload = packet.map_or(msg.as_slice(), |packet| packet.payload);
            let kind = packet.map(|packet| packet.data_type);
            let clear = match (kind, auth.active_keys.as_ref()) {
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD), Some(keys)) => {
                    decode_connected_payload(payload, keys).ok()
                }
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2), Some(keys)) => {
                    decode_connected_raw_payload_v2(payload, keys)
                        .or_else(|_| decode_connected_payload_v2(payload, keys))
                        .ok()
                }
                (Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2), None) => {
                    decode_phys_reuse_payload_v2(payload).ok().and_then(
                        |(dest, encrypted, data)| (!encrypted).then(|| (dest, data.to_vec())),
                    )
                }
                _ => None,
            };
            if clear.is_none()
                && matches!(
                    kind,
                    Some(TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2)
                )
            {
                continue;
            }
            let (destination, body) = clear
                .as_ref()
                .map(|(dest, body)| (Some(*dest), body.as_slice()))
                .unwrap_or((None, payload));
            if let Ok(proto) = decode_channel_protocol(body) {
                if requested
                    && proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT
                    && destination.is_none_or(|dest| dest == service.local)
                {
                    self.channel.validate_compatible_open_response(body)?;
                    let port = ResponseOfPeerPort::decode(proto.payload)?;
                    let address = SocketAddr::new(peer_endpoint.ip(), u16::try_from(port.port)?);
                    let active = super::data::ActiveRoute {
                        local: service.local,
                        id: service.id,
                        keys: auth.active_keys,
                    };
                    let mut channel = P2pDataChannel::negotiate(
                        control,
                        association,
                        active,
                        session_stop.clone(),
                        self.channel,
                        address,
                        port.server_channel_id,
                        opening.data_timeout,
                        check,
                    )?;
                    check_network_protection(
                        policy,
                        &mut protection,
                        action,
                        &mut user_switched_wifi,
                    )?;
                    if !user_switched_wifi {
                        policy.record_concurrent_session_verified(action);
                    }
                    channel.attach_protection(
                        policy.spawn_protection_watchdog(
                            protection,
                            action,
                            session_stop,
                            Duration::from_millis(250),
                        ),
                        std::sync::Arc::clone(policy.rate_coordinator()),
                    );
                    return Ok(channel);
                }
            }
            if let (Some(root), Some(keys), Ok((PayloadModule::Networking, body))) =
                (&mc, &auth.active_keys, decode_typed_module_payload(body))
            {
                if destination.is_some_and(|dest| dest != root.local) {
                    continue;
                }
                if let Ok(exchange) = parse_device_info_exchange(body) {
                    if let (
                        DeviceInfoExchange::Request { .. },
                        P2pOpening::New {
                            networking: Some(info),
                        },
                    ) = (exchange, &self.opening)
                    {
                        let reply = build_device_info_reply(0, Some((*info).clone()))?;
                        control.send_message(&encode_networking_packet(
                            root.remote,
                            &reply,
                            keys,
                        )?)?;
                    }
                    if !requested {
                        let quick = service
                            .quick(&auth, Some(auth.peer_key_index), self.credential)?
                            .context("缺少 P2P 子路由快连凭据")?;
                        control.send_message(&encode_trans_packet(
                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                            &quick,
                        )?)?;
                        requested = true;
                    }
                }
            }
            if clear.is_some() {
                continue;
            }
            let Some(v0) = decode_miconnect_frame(payload)
                .ok()
                .and_then(|mc| mc.frame_v0)
            else {
                continue;
            };
            if let Some(physical) = v0.phys_conn_frame {
                match physical.frame {
                    Some(phys_conn_frame::Frame::DisconnectRequest(_)) => {
                        bail!("对端已断开本地 Autonomous GO 控制连接")
                    }
                    Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(_)) => {
                        let response = build_miconnect_physical_sync_response(
                            1,
                            PhysConnSyncDeviceInfoResponseFrame {
                                timestamp_ms: unix_ms(),
                                device_info: Some(DeviceInfo {
                                    device_id: short_id.clone(),
                                    device_name: self.device_name.to_owned(),
                                    device_type: self.device_type,
                                    has_temp_device_id: !account_hash.is_empty(),
                                    temp_device_id: account_hash.clone(),
                                    wifi_capabilities: Some(WifiCapabilites {
                                        value: policy.wifi_capabilities(Some(false)),
                                    }),
                                    ..Default::default()
                                }),
                                local_medium_type: P2P_MEDIUM_TYPE,
                                result_code: 0,
                                network_infos: vec![NetworkInfo {
                                    medium_type: P2P_MEDIUM_TYPE,
                                    state: 0,
                                    connected: true,
                                    is_owner: Some(OptionalBool { value: true }),
                                }],
                                ..Default::default()
                            },
                        )?;
                        control.send_message(&encode_trans_packet(
                            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                            &response,
                        )?)?;
                        if let Some(packet) = opening.first_packet.take() {
                            control.send_message(&packet)?;
                        }
                    }
                    _ => {}
                }
            }
            for frame in &v0.logi_conn_frames {
                if service.matches(frame) && frame.encrypt {
                    if let Ok(inner) =
                        decode_protocol_logical_frame(frame, auth.active_keys.as_ref())
                    {
                        if inner
                            .upgrade
                            .as_ref()
                            .and_then(|u| u.client_introduction.as_ref())
                            .is_some()
                        {
                            if let Ok(remote) = u8::try_from(frame.local_id) {
                                if remote != 0 {
                                    service.remote = remote;
                                }
                            }
                            if let Some(keys) = auth.active_keys.as_ref() {
                                let ack = LogiConnUpgradeFrame {
                                    frame_type: 4,
                                    server_available: None,
                                    server_query: None,
                                    client_introduction: None,
                                    client_introduction_ack: Some(
                                        LogiConnClientIntroductionAckFrame {
                                            device_id: short_id.clone(),
                                        },
                                    ),
                                };
                                control.send_message(&encode_logical_transport_packet(
                                    service.local,
                                    service.remote,
                                    service.id,
                                    &upgrade_inner_frame(ack),
                                    Some(keys),
                                )?)?;
                            }
                            introduced_at = Some(Instant::now());
                            continue;
                        }
                    }
                }
                let root = mc.as_mut().filter(|route| route.matches(frame));
                let is_root = root.is_some();
                if !is_root && !service.matches(frame) {
                    continue;
                }
                self.handle_logical(
                    &mut control,
                    root.unwrap_or(&mut service),
                    is_root,
                    frame,
                    &mut auth,
                    &mut port_request_sent,
                    &mut learned,
                )?;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_logical(
        &self,
        control: &mut XiaomiKcpSession,
        route: &mut Route,
        is_root: bool,
        frame: &LogiConnFrame,
        auth: &mut BleAuthentication,
        port_request_sent: &mut bool,
        learned: &mut impl FnMut(([u8; 32], u32)) -> Result<()>,
    ) -> Result<()> {
        let inner = match decode_protocol_logical_frame(frame, auth.active_keys.as_ref()) {
            Ok(inner) => inner,
            Err(_) => {
                // HyperOS 拒绝业务路由或重置升级时可能返回明文非零 Response，立即透出避免空等 15 秒。
                if !frame.encrypt {
                    if let Ok(plain) = decode_protocol_logical_frame(frame, None) {
                        if let Some(Frame::Response(ref response)) = plain.frame {
                            if response.status != 0 {
                                tracing::warn!(
                                    status = response.status,
                                    "P2P 业务通道返回明文拒绝应答"
                                );
                                bail!("P2P 业务通道被拒绝，状态码 {}", response.status);
                            }
                        }
                        if plain.upgrade.as_ref().is_some_and(|u| u.frame_type == 5) {
                            tracing::warn!("对端重置了 P2P 升级协商");
                            bail!("对端重置了 P2P 升级协商");
                        }
                    }
                }
                return Ok(());
            }
        };
        if frame.local_id != 0 {
            route.remote = u8::try_from(frame.local_id)?;
        }
        let address = (
            u8::try_from(frame.remote_id)?.max(1),
            u8::try_from(frame.local_id)?.max(1),
            frame.logi_conn_id,
        );
        if let Some(upgrade) = &inner.upgrade {
            if upgrade.frame_type == 5 {
                tracing::warn!("对端重置了 P2P 升级协商");
                bail!("对端重置了 P2P 升级协商");
            }
        }
        let is_intro_ack = inner
            .upgrade
            .as_ref()
            .is_some_and(|u| u.client_introduction_ack.is_some() || u.frame_type == 4)
            || matches!(inner.frame, Some(Frame::ClientIntroductionAck(_)));
        if is_intro_ack {
            tracing::info!("收到 P2P ClientIntroductionAck 确认");
            if inner.frame.is_none() || matches!(inner.frame, Some(Frame::ClientIntroductionAck(_))) {
                control.send_message(&encode_logical_transport_packet(
                    route.local,
                    route.remote,
                    route.id,
                    &accepted_response_ack(),
                    auth.active_keys.as_ref(),
                )?)?;
                if !is_root && !*port_request_sent && route.remote != 0 {
                    if let Some(keys) = &auth.active_keys {
                        let data = encode_connected_payload_v2(
                            route.remote,
                            &self.channel.peer_port_request_protocol()?,
                            keys,
                        )?;
                        control.send_message(&encode_trans_packet(
                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                            &data,
                        )?)?;
                        *port_request_sent = true;
                    }
                }
            }
        }
        match inner.frame {
            Some(Frame::Response(response)) => {
                if !is_root && response.status != 0 {
                    tracing::warn!(
                        count = u64::from(response.status),
                        "P2P 业务通道被拒绝"
                    );
                    bail!("P2P 业务通道被拒绝，状态码 {}", response.status);
                }
                control.send_message(&encode_logical_transport_packet(
                    route.local,
                    route.remote,
                    route.id,
                    &accepted_response_ack(),
                    auth.active_keys.as_ref(),
                )?)?;
                if let Some(keys) = &auth.active_keys {
                    if is_root && response.status == 0 {
                        if let P2pOpening::New {
                            networking: Some(info),
                        } = &self.opening
                        {
                            control.send_message(&encode_networking_packet(
                                route.remote,
                                &build_device_info_sync((*info).clone())?,
                                keys,
                            )?)?;
                        }
                    } else if !is_root
                        && !*port_request_sent
                        && route.remote != 0
                        && (route.used_auth || matches!(self.opening, P2pOpening::Resume { .. }))
                    {
                        let data = encode_connected_payload_v2(
                            route.remote,
                            &self.channel.peer_port_request_protocol()?,
                            keys,
                        )?;
                        control.send_message(&encode_trans_packet(
                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                            &data,
                        )?)?;
                        *port_request_sent = true;
                    }
                }
            }
            Some(Frame::SyncInfo(sync)) if sync.device_key == 0 => {
                route.used_auth = true;
                if let Some(packet) = auth.start_from_sync_packet(true, address) {
                    control.send_message(&packet)?;
                }
            }
            Some(Frame::AuthHandshake(handshake)) => {
                if let Some(mut reply) = auth.receive(&handshake) {
                    // 兼容控制线路回复本机索引 1，对端索引仅用于后续快连。
                    if let Some(Frame::AuthHandshake(reply)) = &mut reply.frame {
                        reply.key_index = 1;
                    }
                    control.send_message(&encode_logical_transport_packet(
                        address.0, address.1, address.2, &reply, None,
                    )?)?;
                }
                if let Some(key) = auth.pending_open_key() {
                    learned((key, auth.peer_key_index))?;
                    let keys = DirectionalD2dKeys::from_shared_session_key(key);
                    let mut request = route.request.clone();
                    request.further_confirm = true;
                    control.send_message(&encode_logical_transport_packet(
                        address.0,
                        address.1,
                        address.2,
                        &request_inner_frame(request),
                        Some(&keys),
                    )?)?;
                    auth.install_opened_keys(keys);
                }
            }
            Some(Frame::Disconnect(disconnect)) => {
                bail!("对端关闭 P2P 逻辑连接 {}", disconnect.reason)
            }
            _ => {}
        }
        Ok(())
    }
}
