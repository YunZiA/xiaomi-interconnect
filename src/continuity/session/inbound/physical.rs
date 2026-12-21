//! physical responsibilities of the Xiaomi inbound service.
const INBOUND_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
use super::constants::HEARTBEAT_INTERVAL;
use super::constants::WIFI_LAN1_MEDIUM_TYPE;
use super::diagnostics::capture_message;
use super::diagnostics::capture_observed;
use super::diagnostics::print_transport_stats;
use super::identity::local_network_infos;
use super::identity::physical_peer_did_candidates;
use super::identity::PeerDisplayInfo;
use super::identity::SharedIdentityStores;
use super::protocol::linux_monotonic_ms;
use super::protocol::random_nonzero_u32;
use super::protocol::unix_timestamp_ms;
use super::server::SessionWorkerGuard;
use super::session::InboundLogicalSession;
use crate::host::config::AppConfig;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_request;
use crate::continuity::wire::netbus_frame::build_miconnect_physical_disconnect_response;
use crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_response;
use crate::continuity::wire::netbus_frame::build_miconnect_physical_sync_response;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::netbus_frame::phys_conn_frame;
use crate::continuity::wire::netbus_frame::PhysConnFrameType;
use crate::continuity::wire::netbus_frame::PhysConnKeepAliveRequestFrame;
use crate::continuity::wire::netbus_frame::PhysConnSyncDeviceInfoResponseFrame;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL;
use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::wire::trans_packet::decode_trans_packet;
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::continuity::channel_rpc::OutboundClipboardHistory;
use crate::runtime::service_bus::emit_xiaomi_service_diagnostic;
use crate::runtime::service_bus::emit_xiaomi_service_state as emit_service_state;
use crate::runtime::service_bus::XiaomiClipboardCommand;
use crate::runtime::service_bus::XiaomiServiceCommandBus as ServiceCommandBus;
use crate::runtime::service_bus::XiaomiServiceConnectionTracker as ServiceConnectionTracker;
use anyhow::bail;
use anyhow::Context;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Observation {
    /// The phone accepted the locally pushed TrustedDeviceInfo request. Until
    /// this happens HyperOS can keep the PC as a discovery-only peer and drop
    /// universalClipboard publications without an error.
    pub(super) local_device_info_accepted: bool,
    /// The phone returned an authenticated AdvKey after that device-info
    /// exchange. This is the final receiver-gate prerequisite for the
    /// long-lived realtime route.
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
    app_config: Arc<AppConfig>,
    identity: Arc<DeviceIdentity>,
    profile: Arc<LinuxDeviceProfile>,
    stores: SharedIdentityStores,
    local_device_info: Arc<Mutex<TrustedDeviceInfoFrame>>,
    service_commands: Option<Arc<ServiceCommandBus>>,
    connection_tracker: Arc<ServiceConnectionTracker>,
    outbound_clipboards: OutboundClipboardHistory,
    _worker_guard: SessionWorkerGuard,
) {
    let session_result = (|| -> anyhow::Result<()> {
        let initial_device_info = local_device_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (mut logical_session, peer_discovery_device_id) = receive_and_answer_physical_sync(
            &mut session,
            &app_config,
            &identity,
            &profile,
            &stores,
            &initial_device_info,
            Duration::from_secs(10),
            accepted,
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
            outbound_clipboards,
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

pub(super) fn error_chain_contains(error: &anyhow::Error, needle: &str) -> bool {
    error
        .chain()
        .any(|cause| format!("{cause:#}").contains(needle))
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
    app_config: &AppConfig,
    identity: &DeviceIdentity,
    profile: &LinuxDeviceProfile,
    stores: &SharedIdentityStores,
    local_trusted_device_info: &TrustedDeviceInfoFrame,
    timeout: Duration,
    accepted: usize,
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
            let frame = decode_miconnect_frame(packet.payload)
                .context("decode initial Xiaomi physical frame")?;
            let physical = frame
                .frame_v0
                .and_then(|v0| v0.phys_conn_frame)
                .context("initial Xiaomi frame has no physical message")?;
            let frame_type = PhysConnFrameType::try_from(physical.frame_type)
                .context("initial Xiaomi physical frame type is unknown")?;
            let request = match (frame_type, physical.frame) {
                (
                    PhysConnFrameType::SyncDeviceInfoRequest,
                    Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)),
                ) => request,
                _ => continue,
            };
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

            // HyperOS initiators embed either first-contact DeviceAuth or an
            // encrypted quick Request in the physical request. The accepting
            // side returns an empty physical private-data field, then continues
            // the matching logical flow as standalone TransPack messages.
            let peer_on_lan = Some(crate::platform::wifi_p2p::session_peer_on_lan(session));
            let response = PhysConnSyncDeviceInfoResponseFrame {
                timestamp_ms: unix_timestamp_ms()?,
                device_info: Some(super::identity::local_device_info_with_uid(app_config, profile, identity.device_type, &identity.uid, peer_on_lan)),
                local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
                conn_private_data: Vec::new(),
                result_code: 0,
                network_infos: local_network_infos(peer_on_lan),
                field7_unknown: Vec::new(),
            };
            let response = build_miconnect_physical_sync_response(random_nonzero_u32(), response)?;
            let response = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)?;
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
    local_device_info: &Arc<Mutex<TrustedDeviceInfoFrame>>,
    service_commands: Option<&ServiceCommandBus>,
    connection_tracker: &Arc<ServiceConnectionTracker>,
    peer_discovery_device_id: &str,
    mut outbound_clipboards: OutboundClipboardHistory,
) -> anyhow::Result<()> {
    let mut next_heartbeat = Instant::now() + Duration::from_secs(1);
    let mut last_activity = Instant::now();
    let mut service_command_cursor = service_commands
        .map(ServiceCommandBus::subscribe)
        .unwrap_or_default();
    let mut connection_guard = None;
    let mut notification_route: Option<crate::services::notify_trans::ClientRouteGuard> = None;
    let mut notification_rpc_opened = false;
    let mut notification_sequence = 0u8;

    // The inbound session is long-lived: exit only on idle timeout or stop.
    loop {
        if crate::runtime::service_bus::service_stop_requested() {
            break;
        }
        let now = Instant::now();
        if last_activity.elapsed() >= INBOUND_SESSION_IDLE_TIMEOUT {
            break;
        }
        logical_session.poll_failed_p2p_upgrades(session, &outbound_clipboards)?;
        let current_device_info = local_device_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // Do not consume frontend clipboard commands until the phone has
        // acknowledged the TrustedDeviceInfo and AdvKey exchanges. A raw
        // logical connection alone is insufficient on Xiaomi 17: the phone
        // accepts KCP packets but its UniversalClipboard receiver drops them.
        let clipboard_route_ready = logical_session.is_connected()
            && observation.local_device_info_accepted
            && observation.remote_adv_key_received;
        if clipboard_route_ready {
            if let Some(commands) = service_commands {
                for queued in commands.queued_commands_after(&mut service_command_cursor) {
                    let result = match queued.command {
                        XiaomiClipboardCommand::Text(text) => logical_session.send_clipboard_text(
                            session,
                            queued.seq,
                            &text,
                            &mut outbound_clipboards,
                        ),
                        XiaomiClipboardCommand::File {
                            path,
                            file_name,
                            mime_type,
                        } => logical_session.send_clipboard_file(
                            session,
                            queued.seq,
                            &path,
                            &file_name,
                            &mime_type,
                            &mut outbound_clipboards,
                        ),
                        XiaomiClipboardCommand::Files(items) => logical_session
                            .send_clipboard_files(
                                session,
                                queued.seq,
                                &items,
                                &mut outbound_clipboards,
                            ),
                        XiaomiClipboardCommand::RingFind { .. } => Ok(()),
                        XiaomiClipboardCommand::RemoteFileConnect { target_device_id } => {
                            if connection_tracker.claim_command_delivery(
                                peer_discovery_device_id,
                                None,
                                queued.seq,
                            ) {
                                let _ = logical_session.open_remote_file_routes(
                                    session,
                                    &target_device_id,
                                    identity,
                                    stores,
                                    &current_device_info,
                                );
                            }
                            Ok(())
                        }
                        XiaomiClipboardCommand::MirrorCast {
                            target_device_id,
                            start,
                        } => {
                            if start
                                && crate::runtime::plugins::plugin_host()
                                    .is_some_and(|h| h.is_mirror_relay_enabled())
                            {
                                let _ = logical_session.open_mirror_cast_route(
                                    session,
                                    &target_device_id,
                                    identity,
                                    stores,
                                    &current_device_info,
                                );
                            }
                            Ok(())
                        }
                    };
                    match result {
                        Ok(()) => emit_service_state("sent"),
                        Err(_) => emit_service_state("send_failed"),
                    }
                }
            }
        }
        if let Some(notification) = notification_route.as_ref() {
            let messages = notification.poll_sync_messages(
                &current_device_info.device_id, &mut notification_sequence, now,
            )?;
            logical_session.send_notification_messages(session, messages)?;
        }
        let notify_ready_for_rpc = crate::runtime::plugins::plugin_host().is_some_and(|h| {
            h.notify_trans.is_relay_enabled()
                && h.notify_trans.has_encryption_key(peer_discovery_device_id)
        });
        if !notify_ready_for_rpc {
            notification_rpc_opened = false;
        }
        if connection_guard.is_some() && !notification_rpc_opened && notify_ready_for_rpc {
            if logical_session
                .open_notification_trans_route(
                    session,
                    identity,
                    stores,
                    &current_device_info,
                )
                .is_ok()
            {
                notification_rpc_opened = true;
            }
        }
        if now >= next_heartbeat {
            let timestamp_ms =
                linux_monotonic_ms().unwrap_or_else(|| unix_timestamp_ms().unwrap_or(1));
            let heartbeat =
                build_miconnect_physical_keep_alive_request(PhysConnKeepAliveRequestFrame {
                    timestamp_ms,
                    heartbeat_flags: 0,
                    reference_timestamp_ms: 0,
                    field4_unknown: 0,
                })?;
            let heartbeat = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &heartbeat)?;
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
                        &outbound_clipboards,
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
                        &outbound_clipboards,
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
                    emit_xiaomi_service_diagnostic("message_center_ready");
                    connection_guard =
                        Some(connection_tracker.register_inbound_device(peer_discovery_device_id));
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        host.remote_file.set_local_device_id(&current_device_info.device_id);
                        notification_route = Some(host.notify_trans.attach_client_route(peer_discovery_device_id));
                    }
                    notification_rpc_opened = false;
                }
                (true, false) => {
                    notification_route = None;
                    notification_rpc_opened = false;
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
            let response = build_miconnect_physical_keep_alive_response(
                &request,
                linux_monotonic_ms().unwrap_or_else(|| unix_timestamp_ms().unwrap_or(1)),
            )?;
            let response = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)?;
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
            if let Ok(response) = build_miconnect_physical_disconnect_response(&request) {
                if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response) {
                    let _ = session.send_message(&packet);
                }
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
