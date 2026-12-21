//! 小米入站服务的物理会话驱动与 KCP 套接字主循环。
const INBOUND_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
use super::constants::HEARTBEAT_INTERVAL;
use super::diagnostics::capture_message;
use super::diagnostics::capture_observed;
use super::diagnostics::print_transport_stats;
use super::identity::physical_peer_did_candidates;
use super::identity::PeerDisplayInfo;
use super::identity::SharedIdentityStores;
use super::server::SessionWorkerGuard;
use super::session::InboundLogicalSession;
use crate::continuity::sdk::host_adapter::PublishedDeviceInfo;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::netbus_frame::phys_conn_frame;
use crate::continuity::wire::netbus_frame::PhysConnFrameType;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::decode_trans_packet;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::continuity::session::bindings::SessionBindings;
use crate::continuity::session::service_events::XiaomiServiceCommand;
use crate::continuity::session::service_events::XiaomiServiceCommandBus as ServiceCommandBus;
use crate::continuity::session::service_events::XiaomiServiceConnectionTracker as ServiceConnectionTracker;
use anyhow::bail;
use anyhow::Context;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Observation {
    /// 手机已接受本机推送的 TrustedDeviceInfo 请求；在此之前 HyperOS 可能仅将 PC 视为可发现设备并静默丢弃 `universalClipboard` 发布。
    pub(super) local_device_info_accepted: bool,
    /// 手机在该设备信息交换后返回了已认证的 AdvKey；这是长连接实时路由打开接收闸门的最终前置条件。
    pub(super) remote_adv_key_received: bool,
    pub(super) physical_keep_alive_requests: u32,
    pub(super) physical_keep_alive_responses: u32,
    pub(super) logical_protocol_messages: u32,
    pub(super) logical_payload_messages: u32,
    pub(super) logical_outer_frames: u32,
    pub(super) encrypted_logical_outer_frames: u32,
    pub(super) ignored_non_target_logical_frames: u32,
    pub(super) networking_payload_messages: u32,
    pub(super) remote_device_info_messages: u32,
    pub(super) adv_key_messages: u32,
    pub(super) other_networking_payload_messages: u32,
    pub(super) message_center_payload_messages: u32,
    pub(super) clipboard_messages: u32,
    pub(super) clipboard_text_messages: u32,
    pub(super) unknown_transport_messages: u32,
    pub(super) session_index: usize,
    pub(super) capture_sequence: u32,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_inbound_session(
    mut session: XiaomiKcpSession,
    accepted: usize,
    identity: Arc<DeviceIdentity>,
    profile: Arc<LinuxDeviceProfile>,
    stores: SharedIdentityStores,
    local_device_info: Arc<Mutex<PublishedDeviceInfo>>,
    service_commands: Option<Arc<ServiceCommandBus>>,
    connection_tracker: Arc<ServiceConnectionTracker>,
    bindings: SessionBindings,
    _worker_guard: SessionWorkerGuard,
) {
    let session_result = (|| -> anyhow::Result<()> {
        let initial_device_info = local_device_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (mut logical_session, peer_discovery_device_id) = receive_and_answer_physical_sync(
            &mut session,
            &identity,
            &profile,
            &stores,
            &initial_device_info.frame,
            Duration::from_secs(10),
            accepted,
            &bindings.p2p.policy,
        )?;
        println!("第 {accepted} 个会话已解析物理同步，并发出桌面端物理与逻辑响应。");
        print_transport_stats(&session);

        let mut observation = Observation {
            session_index: accepted,
            ..Observation::default()
        };
        let observation_result = observe_established_session(
            &mut session,
            &mut observation,
            &mut logical_session,
            &identity,
            &stores,
            &local_device_info,
            service_commands.as_deref(),
            &connection_tracker,
            &peer_discovery_device_id,
            bindings,
        );
        print_transport_stats(&session);
        if let Err(error) = observation_result {
            if error_chain_has_io_kind(&error, std::io::ErrorKind::ConnectionRefused) {
                bail!("手机在物理握手后关闭了 KCP/UDP 会话");
            }
            return Err(error);
        }
        println!(
            "第 {accepted} 个会话观察完成：保活请求 {}，保活响应 {}，逻辑协议消息 {}，逻辑载荷消息 {}。",
            observation.physical_keep_alive_requests,
            observation.physical_keep_alive_responses,
            observation.logical_protocol_messages,
            observation.logical_payload_messages,
        );
        println!(
            "逻辑外层帧 {}（其中加密帧 {}，忽略非目标服务帧 {}）；Networking 载荷 {}，MessageCenter 载荷 {}，其他传输消息 {}。",
            observation.logical_outer_frames,
            observation.encrypted_logical_outer_frames,
            observation.ignored_non_target_logical_frames,
            observation.networking_payload_messages,
            observation.message_center_payload_messages,
            observation.unknown_transport_messages,
        );
        println!(
            "设备信息消息 {}，AdvKey 消息 {}，其他 Networking 消息 {}；universalClipboard {}，其中已写入 Linux 文本 {}。",
            observation.remote_device_info_messages,
            observation.adv_key_messages,
            observation.other_networking_payload_messages,
            observation.clipboard_messages,
            observation.clipboard_text_messages,
        );
        if observation.logical_protocol_messages == 0 && observation.logical_payload_messages == 0 {
            println!("第 {accepted} 个物理通道已建立，但手机尚未继续发送 MessageCenter 流量。");
        } else if observation.clipboard_text_messages == 0 {
            println!("第 {accepted} 个小米逻辑会话已有流量，但观察期内未收到可写入的文本剪贴板。");
        } else {
            println!("第 {accepted} 个会话已通过小米 MessageCenter 接收并写入 Linux 剪贴板。");
        }
        Ok(())
    })();
    if let Err(error) = session_result {
        println!("入站会话未完成（第 {accepted} 个）：{error:#}");
    }
}

pub(super) fn error_chain_has_io_kind(error: &anyhow::Error, kind: std::io::ErrorKind) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.kind() == kind)
    })
}

pub(super) fn receive_and_answer_physical_sync(
    session: &mut XiaomiKcpSession,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    stores: &SharedIdentityStores,
    local_trusted_device_info: &TrustedDeviceInfoFrame,
    timeout: Duration,
    accepted: usize,
    p2p: &crate::continuity::transport::p2p::P2pPolicy,
) -> anyhow::Result<(InboundLogicalSession, String)> {
    let deadline = Instant::now() + timeout;
    loop {
        for message in session.poll_messages()? {
            let packet =
                decode_trans_packet(&message).context("decode initial Xiaomi TransPack")?;
            if packet.data_type != TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                capture_message("pre_physical", &message, 0);
                continue;
            }
            let Some(request) = interconnect_core::sdk::protocol::session::physical::decode_wlan_sync_request(packet.payload)
                .context("decode initial Xiaomi physical frame")? else { continue; };
            let peer_device_info = request
                .device_info
                .as_ref()
                .context("phone physical sync request omitted its device identity")?;
            let peer_discovery_device_id = peer_device_info.device_id.clone();
            let peer_did_candidates = physical_peer_did_candidates(peer_device_info)?;
            let peer_display = PeerDisplayInfo::from_physical(peer_device_info);
            capture_message(&format!("physical_sync_request_s{accepted}"), &message, 0);
            capture_message(
                &format!("physical_conn_private_data_s{accepted}"),
                &request.conn_private_data,
                0,
            );
            let mut logical_session = InboundLogicalSession::from_initial_sync(
                &request.conn_private_data,
                &peer_did_candidates,
                peer_display,
                identity.clone(),
                stores,
            )?;
            println!(
                "物理请求结构：私有协商数据 {} 字节，网络信息 {} 项，扩展选项 {}。",
                request.conn_private_data.len(),
                request.network_infos.len(),
                if request.ext_options.is_some() {
                    "存在"
                } else {
                    "不存在"
                },
            );

            let peer_on_lan = Some(crate::continuity::transport::p2p::session_peer_on_lan(session));
            let response = interconnect_core::sdk::protocol::session::physical::encode_wlan_sync_response(
                &local_trusted_device_info.device_name, profile, identity, peer_on_lan, p2p,
            )?;
            session
                .send_message(&response)
                .context("send Xiaomi physical sync response")?;
            logical_session.activate_after_physical_response(
                session,
                &identity.uid,
                local_trusted_device_info,
            )?;
            return Ok((logical_session, peer_discovery_device_id));
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for Xiaomi physical device-info request");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn observe_established_session(
    session: &mut XiaomiKcpSession,
    observation: &mut Observation,
    logical_session: &mut InboundLogicalSession,
    identity: &DeviceIdentity,
    stores: &SharedIdentityStores,
    local_device_info: &Arc<Mutex<PublishedDeviceInfo>>,
    service_commands: Option<&ServiceCommandBus>,
    connection_tracker: &Arc<ServiceConnectionTracker>,
    peer_discovery_device_id: &str,
    bindings: SessionBindings,
) -> anyhow::Result<()> {
    let mut next_heartbeat = Instant::now() + Duration::from_secs(1);
    if let InboundLogicalSession::Connected(route) = logical_session {
        route.route_orchestrator = (bindings.route_orchestrator)();
    }
    let mut last_activity = Instant::now();
    let mut service_command_cursor = service_commands
        .map(ServiceCommandBus::subscribe)
        .unwrap_or_default();
    let mut connection_guard = None;
    let mut route_activities = bindings.route_activities.create(bindings.sessions.clone());
    let mut plugin_registration: Option<crate::continuity::netbus::session_registry::SessionRegistration> = None;
    let initial = local_device_info.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut last_revision = initial.revision;
    let mut last_identity_revision = initial.identity_revision;

    // 入站会话为长连接：仅在空闲超时或收到停止信号时退出。
    loop {
        if service_commands.is_some_and(ServiceCommandBus::is_stopped) {
            break;
        }
        let now = Instant::now();
        if last_activity.elapsed() >= INBOUND_SESSION_IDLE_TIMEOUT {
            break;
        }
        logical_session.poll_failed_p2p_upgrades(session, &bindings)?;
        let current_snapshot = local_device_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let current_device_info = current_snapshot.frame;
        // 必须等手机确认 TrustedDeviceInfo 与 AdvKey 交换后才消费前端剪贴板指令；
        // 仅建立原始逻辑连接在部分 HyperOS 机型上并不足够：手机虽会接收 KCP 包，但 UniversalClipboard 接收端会直接丢弃。
        let clipboard_route_ready = logical_session.is_connected()
            && observation.local_device_info_accepted
            && observation.remote_adv_key_received;
        if clipboard_route_ready {
            if let Err(err) = logical_session.poll_route_plans(
                session,
                identity,
                stores,
                &current_device_info,
                &bindings,
            ) {
                tracing::warn!(?err, "入站会话轮询业务开通计划失败");
            }
            if last_revision != current_snapshot.revision {
                logical_session.republish_device_info(
                    session, &current_device_info,
                    last_identity_revision != current_snapshot.identity_revision,
                )?;
                last_revision = current_snapshot.revision;
                last_identity_revision = current_snapshot.identity_revision;
            }
            if let Some(registration) = plugin_registration.as_ref() {
                if let Some(peer) = logical_session.peer_identity(session.peer_addr().ok()) {
                    let destinations = vec![peer.short_id.to_string()];
                    for publication in registration.take_topics() {
                        if !bindings.topics.is_enabled(&publication.key) || !bindings.sessions.is_active() || bindings.p2p.stop.check().is_err() { continue; }
                        if let Err(error) = publication.encode_sync(&current_device_info.device_id, &destinations)
                            .and_then(|body| logical_session.send_topic_sync(session, &body)) {
                            tracing::warn!(%error, "入站 WLAN MessageCenter 发布未发送");
                        }
                    }
                }
                for pending in crate::continuity::netbus::session_registry::SessionRegistration::take_open_requests(registration) {
                    if !pending.sender.is_current() { continue; }
                    if logical_session.open_plugin_channel(session, identity, stores, &current_device_info, pending, &bindings).is_err() {
                        bindings.events.emit_xiaomi_service_diagnostic("plugin_channel_open_failed");
                    }
                }
            }
            if let Some(commands) = service_commands {
                for queued in commands.queued_commands_after(&mut service_command_cursor) {
                    let result = match queued.command {
                        XiaomiServiceCommand::OpenLogicalChannel { target_device_id, service_name, trust_level, payload } => {
                            if logical_session.matches_target_device(&target_device_id)
                                && connection_tracker.claim_command_delivery(
                                    peer_discovery_device_id,
                                    logical_session.peer_did(),
                                    queued.seq,
                                )
                            {
                                logical_session.open_service_route(
                                    session, &target_device_id, &service_name, trust_level, payload, identity, stores, &current_device_info, &bindings,
                                )
                            } else {
                                Ok(())
                            }
                        }
                        XiaomiServiceCommand::StartRoutePlan { target_device_id, plan_id } => {
                            if logical_session.matches_target_device(&target_device_id)
                                && connection_tracker.claim_command_delivery(
                                    peer_discovery_device_id,
                                    logical_session.peer_did(),
                                    queued.seq,
                                )
                            {
                                if let Err(err) = logical_session.start_route_plan(
                                    session,
                                    &target_device_id,
                                    &plan_id,
                                    identity,
                                    stores,
                                    &current_device_info,
                                    &bindings,
                                ) {
                                    tracing::warn!(%target_device_id, %plan_id, ?err, "入站会话启动业务开通计划失败");
                                }
                            }
                            Ok(())
                        }
                    };
                    match result {
                        Ok(()) => bindings.events.emit_xiaomi_service_state("sent"),
                        Err(_) => bindings.events.emit_xiaomi_service_state("send_failed"),
                    }
                }
            }
        }
        let frames = route_activities.poll_topic_frames(&current_device_info.device_id, now)?;
        logical_session.send_topic_frames(session, frames)?;
        if connection_guard.is_some() {
            for pending in route_activities.due_channel_opens(&current_device_info.device_id, now) {
                let action = pending.action;
                let opened = logical_session.open_service_route(
                    session, &action.device_id, &action.service_name, action.trust_level,
                    action.initial_payload, identity, stores, &current_device_info, &bindings,
                ).is_ok();
                route_activities.complete_open(pending.receipt, opened);
            }
        }
        if now >= next_heartbeat {
            let heartbeat = interconnect_core::sdk::protocol::session::physical::encode_keepalive_request()?;
            session
                .send_message(&heartbeat)
                .context("send Xiaomi physical heartbeat")?;
            next_heartbeat = now + HEARTBEAT_INTERVAL;
        }

        let messages = session.poll_messages()?;
        if !messages.is_empty() {
            last_activity = Instant::now();
        }
        for message in messages {
            let packet = match decode_trans_packet(&message) {
                Ok(packet) => packet,
                Err(_) => {
                    observation.unknown_transport_messages =
                        observation.unknown_transport_messages.saturating_add(1);
                    capture_observed(observation, "invalid_trans", &message);
                    continue;
                }
            };
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    if !handle_physical_packet(session, packet.payload, observation)? {
                        return Ok(());
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    observation.logical_protocol_messages =
                        observation.logical_protocol_messages.saturating_add(1);
                    capture_observed(observation, "logical_protocol", &message);
                    logical_session.handle_logical_protocol(
                        session,
                        packet.payload,
                        observation,
                        identity,
                        stores,
                        &current_device_info,
                        &bindings,
                    )?;
                }
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                    observation.logical_payload_messages =
                        observation.logical_payload_messages.saturating_add(1);
                    let label = if packet.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                        "logical_payload_v2"
                    } else {
                        "logical_payload"
                    };
                    capture_observed(observation, label, &message);
                    logical_session.handle_connected_payload(
                        session,
                        packet.data_type,
                        packet.payload,
                        observation,
                        identity,
                        stores,
                        &current_device_info,
                        &bindings,
                    )?;
                }
                _ => {
                    observation.unknown_transport_messages =
                        observation.unknown_transport_messages.saturating_add(1);
                    capture_observed(observation, "unknown_trans", &message);
                }
            }

            let clipboard_route_ready = logical_session.is_connected()
                && observation.local_device_info_accepted
                && observation.remote_adv_key_received;
            match (connection_guard.is_some(), clipboard_route_ready) {
                (false, true) => {
                    bindings.events.emit_xiaomi_service_diagnostic("message_center_ready");
                    connection_guard =
                        Some(connection_tracker.register_inbound_device(peer_discovery_device_id));
                    {
                        if let InboundLogicalSession::Connected(route) = logical_session {
                            route.route_orchestrator.observe_local_device(&current_device_info.device_id);
                        }
                        if let Some(peer) = logical_session.peer_identity(session.peer_addr().ok()) {
                            let peer_id = peer.short_id.to_string();
                            plugin_registration = bindings.sessions.register_preferred_topics(&peer).ok();
                            if plugin_registration.is_some() {
                                route_activities.attach(&peer);
                            }
                            (bindings.flush_peer)(&peer_id);
                            if let Some(endpoint) = peer.endpoint {
                                bindings.dispatch.observe_endpoint(&peer_id, &endpoint.ip().to_string());
                            }
                        }
                    }
                }
                (true, false) => {
                    route_activities.detach();
                    plugin_registration = None;
                    connection_guard = None;
                },
                _ => {}
            }
        }
        let sleep_ms = if last_activity.elapsed() < Duration::from_millis(200) {
            5
        } else {
            25
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
    Ok(())
}

pub(super) fn handle_physical_packet(
    session: &mut XiaomiKcpSession,
    payload: &[u8],
    observation: &mut Observation,
) -> anyhow::Result<bool> {
    let frame = match decode_miconnect_frame(payload) {
        Ok(frame) => frame,
        Err(_) => return Ok(true),
    };
    let Some(physical) = frame.frame_v0.and_then(|v0| v0.phys_conn_frame) else {
        return Ok(true);
    };
    let Ok(frame_type) = PhysConnFrameType::try_from(physical.frame_type) else {
        return Ok(true);
    };
    match (frame_type, physical.frame) {
        (
            PhysConnFrameType::KeepAliveRequest,
            Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
        ) => {
            observation.physical_keep_alive_requests =
                observation.physical_keep_alive_requests.saturating_add(1);
            let response = interconnect_core::sdk::protocol::session::physical::encode_keepalive_response(&request)?;
            session.send_message(&response)?;
        }
        (
            PhysConnFrameType::KeepAliveResponse,
            Some(phys_conn_frame::Frame::KeepAliveResponse(_)),
        ) => {
            observation.physical_keep_alive_responses =
                observation.physical_keep_alive_responses.saturating_add(1);
        }
        (
            PhysConnFrameType::DisconnectRequest,
            Some(phys_conn_frame::Frame::DisconnectRequest(request)),
        ) => {
            if let Ok(packet) = interconnect_core::sdk::protocol::session::physical::encode_disconnect_response(&request) {
                let _ = session.send_message(&packet);
            }
            return Ok(false);
        }
        (
            PhysConnFrameType::DisconnectResponse,
            Some(phys_conn_frame::Frame::DisconnectResponse(_)),
        ) => {
            return Ok(false);
        }
        _ => {}
    }
    Ok(true)
}
