use super::*;

pub(super) fn probe_endpoint(
    endpoint: SocketAddr,
    config: &AppConfig,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    local_adv_key: &[u8; ADV_KEY_LEN],
    local_device_info: &TrustedDeviceInfoFrame,
    clipboard_request: &ClipboardProbeRequest,
    timeout: Duration,
    realtime: Option<&RealtimeSessionContext<'_>>,
) -> Result<(), AttemptFailure> {
    let local_phys_conn_id = random_nonzero_u32();
    let mut logical = LogicalClientState::new(identity, None)?;
    let private_data = logical.initial_private_data(&identity.uid)?;
    let physical_request = make_physical_request(
        config,
        &profile.device_id_short_hex(),
        &identity.uid,
        &private_data,
        Some(crate::platform::wifi_p2p::addr_is_lan(endpoint)),
    )
    .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let physical_request =
        build_miconnect_physical_sync_request(local_phys_conn_id, physical_request)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let physical_request =
        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &physical_request)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;

    let mut session =
        XiaomiKcpSession::connect(endpoint).map_err(|_| AttemptFailure::OpenTransport)?;
    emit_xiaomi_service_diagnostic("kcp_connected");
    session
        .send_message(&physical_request)
        .map_err(|_| AttemptFailure::SendBootstrap)?;

    let deadline = Instant::now() + timeout;
    let trace_transport = std::env::var_os("XIAOMI_PROBE_TRACE_TRANSPORT").is_some();
    let mut physical_accepted = false;
    let mut peer_display = RealtimePeerDisplayInfo {
        device_id: realtime.and_then(|ctx| {
            let id = ctx.discovery_device_id.trim();
            (!id.is_empty()).then(|| id.chars().take(8).collect::<String>().to_ascii_uppercase())
        }),
        ..RealtimePeerDisplayInfo::default()
    };
    let mut last_sent_device_type = local_device_info.device_type;
    let mut last_sent_business_services = local_device_info.business_services.clone();
    let mut message_center: Option<MessageCenterRoute> = None;
    let mut peer_routes = Vec::<PeerInitiatedMessageCenterRoute>::new();
    let mut client_clipboard_routes = Vec::<ClientInitiatedClipboardRoute>::new();
    let realtime_capture =
        realtime.and_then(|context| RealtimeCaptureSession::start(context.discovery_name));
    let mut post_auth = PostAuthState {
        realtime_capture,
        ..PostAuthState::default()
    };
    let outbound_clipboards = realtime
        .map(|context| context.outbound_clipboards.clone())
        .unwrap_or_else(OutboundClipboardHistory::new);
    let mut d2d_persisted = false;
    let mut adv_key_persisted = false;
    let mut next_realtime_heartbeat = Instant::now() + Duration::from_secs(1);
    let mut last_realtime_inbound = Instant::now();
    let mut realtime_command_cursor = realtime
        .map(|context| context.commands.subscribe())
        .unwrap_or_default();
    let mut realtime_connection_guard: Option<XiaomiServiceConnectionGuard> = None;
    let mut notification_route: Option<crate::services::notify_trans::ClientRouteGuard> = None;
    let mut notification_rpc_opened = false;
    let mut notification_sequence = 0u8;

    loop {
        if realtime.is_some() && crate::runtime::service_bus::service_stop_requested() {
            break;
        }
        let now = Instant::now();
        let current_device_info = realtime
            .map(|context| {
                context
                    .local_device_info
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_else(|| local_device_info.clone());
        let local_device_info = &current_device_info;
        if let Some(keys) = logical.keys.as_ref() {
            for route in &mut peer_routes {
                route.poll_failed_p2p_upgrade(&mut session, &outbound_clipboards, keys)?;
            }
        }
        if realtime.is_none() && now >= deadline {
            break;
        }
        if realtime.is_some() && realtime_connection_guard.is_none() && now >= deadline {
            break;
        }
        if realtime_connection_guard.is_some()
            && now.duration_since(last_realtime_inbound) >= REALTIME_IDLE_TIMEOUT
        {
            return Err(AttemptFailure::ReceiveTransport);
        }
        if realtime.is_some() && physical_accepted && now >= next_realtime_heartbeat {
            let timestamp_ms =
                linux_monotonic_ms().unwrap_or_else(|| unix_timestamp_ms().unwrap_or(1));
            let heartbeat =
                build_miconnect_physical_keep_alive_request(PhysConnKeepAliveRequestFrame {
                    timestamp_ms,
                    heartbeat_flags: 0,
                    reference_timestamp_ms: 0,
                    field4_unknown: 0,
                })
                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
            let heartbeat = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &heartbeat)
                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
            session
                .send_message(&heartbeat)
                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
            next_realtime_heartbeat = now + REALTIME_HEARTBEAT_INTERVAL;
        }

        let messages = session
            .poll_messages()
            .map_err(|_| AttemptFailure::ReceiveTransport)?;
        for message in messages {
            last_realtime_inbound = Instant::now();
            let packet =
                decode_trans_packet(&message).map_err(|_| AttemptFailure::DecodeEnvelope)?;
            if trace_transport {
                eprintln!(
                    "TRACE Xiaomi RX: data_type={}, payload_len={}, authenticated={}, logical_connected={}",
                    packet.data_type,
                    packet.payload.len(),
                    yes_no(logical.is_complete()),
                    yes_no(
                        message_center
                            .as_ref()
                            .is_some_and(MessageCenterRoute::is_connected)
                    ),
                );
            }
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    let frame = decode_miconnect_frame(packet.payload).map_err(|error| {
                        if let Some(path) = std::env::var_os("XIAOMI_PROBE_CAPTURE_BAD_FRAME") {
                            let _ = std::fs::write(path, packet.payload);
                        }
                        if std::env::var_os("XIAOMI_PROBE_DEBUG").is_some() {
                            eprintln!(
                                "物理帧严格校验失败（已接受={}，认证阶段={:?}）：{error:#}",
                                yes_no(physical_accepted),
                                logical.handshake.phase(),
                            );
                        }
                        AttemptFailure::DecodePhysical
                    })?;
                    let physical = frame
                        .frame_v0
                        .and_then(|v0| v0.phys_conn_frame)
                        .ok_or(AttemptFailure::DecodePhysical)?;
                    let frame_type = PhysConnFrameType::try_from(physical.frame_type)
                        .map_err(|_| AttemptFailure::UnexpectedPhysicalFrame)?;
                    match (frame_type, physical.frame) {
                        (
                            PhysConnFrameType::SyncDeviceInfoResponse,
                            Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)),
                        ) => {
                            if response.result_code != 0 {
                                return Err(AttemptFailure::PhysicalRejected(response.result_code));
                            }
                            let device_info = response
                                .device_info
                                .ok_or(AttemptFailure::MissingPhysicalDeviceInfo)?;
                            peer_display.update_from_physical(&device_info);
                            physical_accepted = true;
                            emit_xiaomi_service_diagnostic("physical_sync_accepted");
                            if !response.conn_private_data.is_empty() {
                                dispatch_protocol_payload(
                                    &mut session,
                                    &response.conn_private_data,
                                    &identity.uid,
                                    identity,
                                    &mut logical,
                                    &mut message_center,
                                    &mut peer_routes,
                                    &mut client_clipboard_routes,
                                    local_device_info,
                                    &outbound_clipboards,
                                )?;
                            }
                        }
                        (
                            PhysConnFrameType::UpdateDeviceInfo,
                            Some(phys_conn_frame::Frame::UpdateDeviceInfo(update)),
                        ) => {
                            // HyperOS 4 sends this informational refresh after
                            // the route is already accepted. It is not a new
                            // handshake and must not tear down the live
                            // MessageCenter connection.
                            if let Some(device_info) = update.device_info.as_ref() {
                                peer_display.update_from_physical(device_info);
                            }
                        }
                        (
                            PhysConnFrameType::KeepAliveRequest,
                            Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
                        ) => {
                            let now_ms = linux_monotonic_ms()
                                .unwrap_or_else(|| unix_timestamp_ms().unwrap_or(1));
                            let response =
                                build_miconnect_physical_keep_alive_response(&request, now_ms)
                                    .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            let response =
                                encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)
                                    .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            session
                                .send_message(&response)
                                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                        }
                        (
                            PhysConnFrameType::KeepAliveResponse,
                            Some(phys_conn_frame::Frame::KeepAliveResponse(_)),
                        ) => {}
                        (
                            PhysConnFrameType::DisconnectRequest,
                            Some(phys_conn_frame::Frame::DisconnectRequest(request)),
                        ) => {
                            let response = build_miconnect_physical_disconnect_response(&request)
                                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            let response =
                                encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)
                                    .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            session
                                .send_message(&response)
                                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            if realtime.is_some() {
                                return Err(AttemptFailure::ReceiveTransport);
                            }
                        }
                        (
                            PhysConnFrameType::DisconnectResponse,
                            Some(phys_conn_frame::Frame::DisconnectResponse(_)),
                        ) => {
                            if realtime.is_some() {
                                return Err(AttemptFailure::ReceiveTransport);
                            }
                        }
                        _ => return Err(AttemptFailure::UnexpectedPhysicalFrame),
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    if let Some(capture) = post_auth.realtime_capture {
                        capture.capture_bytes("logical_protocol", packet.payload);
                    }
                    dispatch_protocol_payload(
                        &mut session,
                        packet.payload,
                        &identity.uid,
                        identity,
                        &mut logical,
                        &mut message_center,
                        &mut peer_routes,
                        &mut client_clipboard_routes,
                        local_device_info,
                        &outbound_clipboards,
                    )?;
                }
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2
                    if logical.is_complete() =>
                {
                    let destination =
                        connected_payload_destination(packet.data_type, packet.payload)?;
                    let keys = logical
                        .keys
                        .as_ref()
                        .ok_or(AttemptFailure::DecodeApplicationPayload)?;
                    if let Some(route) = message_center
                        .as_ref()
                        .filter(|route| route.is_connected() && route.local_id == destination)
                    {
                        route.handle_connected_payload(
                            &mut session,
                            packet.data_type,
                            packet.payload,
                            local_adv_key,
                            local_device_info,
                            clipboard_request.expected_sha256.as_ref(),
                            &mut post_auth,
                            &mut peer_display,
                            keys,
                        )?;
                    } else if let Some(route) = client_clipboard_routes
                        .iter_mut()
                        .find(|route| route.local_id == destination)
                    {
                        if route
                            .handle_connected_payload(packet.data_type, packet.payload, keys)
                            .is_err()
                        {
                            emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                        }
                    } else if let Some(route) = peer_routes
                        .iter_mut()
                        .find(|route| route.local_id == destination)
                    {
                        if let Err(err) = route.handle_connected_payload(
                            &mut session,
                            packet.data_type,
                            packet.payload,
                            local_adv_key,
                            local_device_info,
                            &outbound_clipboards,
                            clipboard_request.expected_sha256.as_ref(),
                            &mut post_auth,
                            &mut peer_display,
                            keys,
                        ) {
                            tracing::warn!(
                                logi_conn_id = route.logi_conn_id,
                                service_name = %route.service_name,
                                ?err,
                                "Peer-initiated subroute handle_connected_payload failed; ignoring payload error"
                            );
                        }
                    } else if let Some(capture) = post_auth.realtime_capture {
                        // Preserve the authenticated plaintext privately so an
                        // unexpected HyperOS route id can be diagnosed without
                        // accepting it or exposing clipboard contents in logs.
                        let decoded = match packet.data_type {
                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => {
                                decode_connected_payload(packet.payload, keys)
                            }
                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                                decode_connected_payload_v2(packet.payload, keys)
                            }
                            _ => unreachable!("logical payload type checked by match arm"),
                        };
                        if let Ok((_, plaintext)) = decoded {
                            capture.capture_bytes("unmatched_logical_payload", &plaintext);
                        }
                    }
                }
                _ => {
                    // No application payload is accepted before the full
                    // AccountPair server-finished has authenticated the peer.
                }
            }
        }

        if realtime.is_some() && logical.is_complete() && !d2d_persisted {
            if let (Some(peer), Some(peer_key_index), Some(shared_session_key)) = (
                logical.handshake.peer(),
                logical.peer_key_index,
                logical.shared_session_key,
            ) {
                let _ = persist_outbound_device_auth(
                    &config.data_dir,
                    identity,
                    peer,
                    logical.local_key_index,
                    peer_key_index,
                    shared_session_key,
                );
                d2d_persisted = true;
            }
        }

        if realtime.is_some() && !adv_key_persisted {
            if let (Some(peer), Some(remote_adv_key)) =
                (logical.handshake.peer(), post_auth.remote_adv_key)
            {
                let _ = persist_outbound_adv_key(&config.data_dir, identity, peer, remote_adv_key);
                adv_key_persisted = true;
            }
        }

        if physical_accepted && logical.is_complete() && message_center.is_none() {
            let keys = logical
                .keys
                .as_ref()
                .ok_or(AttemptFailure::EncodeLogicalOpen)?;
            let mut route = MessageCenterRoute::from_authenticated_bootstrap(&logical)?;
            emit_xiaomi_service_diagnostic("message_center_opening");
            route.send_request(&mut session, keys)?;
            message_center = Some(route);
        }

        let device_type_changed = local_device_info.device_type != last_sent_device_type;
        let services_changed = local_device_info.business_services != last_sent_business_services;
        if !post_auth.device_info_request_sent || device_type_changed || services_changed {
            if let (Some(route), Some(keys)) = (message_center.as_ref(), logical.keys.as_ref()) {
                if route.is_connected() {
                    if !post_auth.device_info_request_sent || device_type_changed {
                        let _ = crate::host::config::take_pending_device_type_cache_evict();
                        if let Ok(offline) = build_device_offline_notify(local_device_info) {
                            let _ = route.send_connected_module(
                                &mut session,
                                PayloadModule::Networking,
                                &offline,
                                keys,
                            );
                        }
                    }
                    let sync = build_device_info_sync(local_device_info.clone())
                        .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                    route.send_connected_module(
                        &mut session,
                        PayloadModule::Networking,
                        &sync,
                        keys,
                    )?;
                    post_auth.device_info_request_sent = true;
                    last_sent_device_type = local_device_info.device_type;
                    last_sent_business_services = local_device_info.business_services.clone();
                    emit_xiaomi_service_diagnostic("device_info_sent");
                }
            }
        }

        if !post_auth.adv_request_sent {
            if let (Some(route), Some(keys)) = (message_center.as_ref(), logical.keys.as_ref()) {
                if route.is_connected() && post_auth.device_info_reply_result == Some(0) {
                    route.send_connected_module(
                        &mut session,
                        PayloadModule::Networking,
                        &build_adv_key_sync(),
                        keys,
                    )?;
                    post_auth.adv_request_sent = true;
                    emit_xiaomi_service_diagnostic("adv_key_sent");
                }
            }
        }
        let adv_grace_complete = post_auth.local_adv_key_sent
            || post_auth
                .remote_adv_key_received_at
                .is_some_and(|received_at| received_at.elapsed() >= ADV_KEY_REPLY_GRACE);
        let channel_ready = physical_accepted
            && logical.is_complete()
            && message_center
                .as_ref()
                .is_some_and(MessageCenterRoute::is_connected)
            && post_auth.device_info_reply_result == Some(0)
            && post_auth.remote_adv_key.is_some()
            && adv_grace_complete;
        // A connected logical route is not yet a usable clipboard route on
        // current HyperOS builds. UniversalClipboard drops incoming
        // publications until it has merged this PC's TrustedDeviceInfo and
        // AdvKey through Networking. Advertising the generic MessageCenter
        // route as ready before those replies arrive makes the UI accept a
        // local copy, consumes the one-shot service command, and silently
        // sends it before the phone's receiver gate is open.
        //
        // The phone-opened dedicated business route is only an additional
        // delivery path; it cannot replace the authenticated root Networking
        // exchange that authorizes this PC as a clipboard source.
        let realtime_route_ready = channel_ready;

        if let Some(context) = realtime {
            match (realtime_connection_guard.is_some(), realtime_route_ready) {
                (false, true) => {
                    emit_xiaomi_service_diagnostic("message_center_ready");
                    realtime_connection_guard = Some(
                        context
                            .connection_tracker
                            .register_outbound_device(context.discovery_device_id),
                    );
                    let peer_id = peer_display.device_id.as_deref()
                        .filter(|id| !id.is_empty()).unwrap_or(context.discovery_device_id);
                    let canonical_id = peer_id.trim().to_ascii_uppercase();
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        notification_route = Some(host.notify_trans.attach_client_route(&canonical_id));
                        host.remote_file.set_local_device_id(&local_device_info.device_id);
                        host.remote_file.register_peer(
                            &canonical_id,
                            context.discovery_name,
                            &endpoint.ip().to_string(),
                        );
                    }
                    notification_rpc_opened = false;
                    if let Some(capture) = post_auth.realtime_capture {
                        capture.capture_note("route_connected");
                    }
                }
                (true, false) => {
                    notification_route = None;
                    notification_rpc_opened = false;
                    realtime_connection_guard = None;
                    if let Some(capture) = post_auth.realtime_capture {
                        capture.capture_note("route_disconnected");
                    }
                }
                _ => {}
            }
        }
        if realtime_connection_guard.is_some() {
            if let Some(context) = realtime {
                let peer_id = peer_display
                    .device_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .unwrap_or(context.discovery_device_id);
                let canonical_id = peer_id.trim().to_ascii_uppercase();
                let notify_ready_for_rpc = crate::runtime::plugins::plugin_host().is_some_and(|h| {
                    h.notify_trans.is_relay_enabled()
                        && h.notify_trans.has_encryption_key(&canonical_id)
                });
                if !notify_ready_for_rpc {
                    notification_rpc_opened = false;
                } else if !notification_rpc_opened {
                    if let (Some(peer_key_index), Some(peer), Some(keys)) =
                        (logical.peer_key_index, logical.handshake.peer(), logical.keys.as_ref())
                    {
                        let sub_rpc =
                            crate::services::notify_trans::NotifyTransService::build_jsonrpc_subscribe(
                                &local_device_info.device_id,
                            );
                        let local_id = next_peer_route_local_id(
                            &logical,
                            &peer_routes,
                            &client_clipboard_routes,
                        );
                        if let Ok(subroute) = ClientInitiatedClipboardRoute::open_shared_channel(
                            &mut session,
                            &identity.uid,
                            local_id,
                            peer_key_index,
                            endpoint.ip(),
                            config.data_dir.clone(),
                            canonical_id,
                            context.discovery_name.to_string(),
                            peer_display.source_type(peer).to_string(),
                            identity,
                            local_device_info,
                            keys,
                            None,
                            sub_rpc,
                            "com.milink.service:NotificationTrans",
                            0x10_u32,
                        ) {
                            client_clipboard_routes.push(subroute);
                            notification_rpc_opened = true;
                        }
                    }
                }
            }
        }

        if let (Some(notification), Some(route), Some(keys)) =
            (notification_route.as_ref(), message_center.as_ref(), logical.keys.as_ref())
        {
            for message in notification.poll_sync_messages(
                &local_device_info.device_id, &mut notification_sequence, now,
            ).map_err(|_| AttemptFailure::SendApplicationPayload)? {
                route.send_connected_module(&mut session, PayloadModule::MessageCenter, &message, keys)?;
            }
        }

        let mut route_idx = 0;
        while route_idx < client_clipboard_routes.len() {
            if client_clipboard_routes[route_idx].phase
                == ClientClipboardRoutePhase::ChannelOpenConsumed
                && client_clipboard_routes[route_idx]
                    .transfer_done
                    .load(Ordering::Acquire)
            {
                let mut finished_route = client_clipboard_routes.remove(route_idx);
                let _ = finished_route.send_disconnect(&mut session);
            } else {
                route_idx += 1;
            }
        }

        if realtime_route_ready {
            if let Some(context) = realtime {
                let keys = logical
                    .keys
                    .as_ref()
                    .ok_or(AttemptFailure::SendApplicationPayload)?;
                while client_clipboard_routes.len() >= 8 {
                    let Some(index) = client_clipboard_routes.iter().position(|route| {
                        route.phase == ClientClipboardRoutePhase::ChannelOpenConsumed
                    }) else {
                        break;
                    };
                    let mut evicted = client_clipboard_routes.remove(index);
                    let _ = evicted.send_disconnect(&mut session);
                }
                while client_clipboard_routes.len() < 8 {
                    let Some(target) = post_auth.received_clipboard_fetches.pop_front() else {
                        break;
                    };
                    if client_clipboard_routes
                        .iter()
                        .any(|route| route.target.sequence_id() == target.sequence_id())
                    {
                        continue;
                    }
                    let peer = logical.handshake.peer().ok_or(
                        AttemptFailure::HandshakeValidationFailed(
                            SameAccountClientPhase::Complete,
                            HandshakeFailureKind::Other,
                        ),
                    )?;
                    if !claim_remote_clipboard_fetch(&peer.subject.did, target.sequence_id()) {
                        continue;
                    }
                    let source_device_name = peer_display.source_name(peer, context.discovery_name);
                    let source_device_type = peer_display.source_type(peer).to_owned();
                    let peer_key_index = logical
                        .peer_key_index
                        .ok_or(AttemptFailure::DecodeLogical)?;
                    let local_id =
                        next_peer_route_local_id(&logical, &peer_routes, &client_clipboard_routes);
                    match ClientInitiatedClipboardRoute::open(
                        &mut session,
                        &identity.uid,
                        local_id,
                        peer_key_index,
                        target,
                        endpoint.ip(),
                        config.data_dir.clone(),
                        peer.subject.did.clone(),
                        source_device_name,
                        source_device_type,
                        identity,
                        local_device_info,
                        keys,
                    ) {
                        Ok(route) => {
                            if let ClipboardFetchTarget::File(ref advertisement) = route.target {
                                let _ = emit_xiaomi_clipboard_file_start_event(
                                    advertisement.sequence_id,
                                    &advertisement.file_name,
                                    advertisement.mime_code.to_mime_str(),
                                    &route.source_device_id,
                                    &route.source_device_name,
                                    &route.source_device_type,
                                );
                            }
                            client_clipboard_routes.push(route);
                            emit_xiaomi_service_diagnostic("clipboard_file_channel_opening");
                        }
                        Err(_) => {
                            emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                        }
                    }
                }
                for queued in context
                    .commands
                    .queued_commands_after(&mut realtime_command_cursor)
                {
                    let is_subroute_command = matches!(
                        queued.command,
                        XiaomiClipboardCommand::RingFind { .. }
                            | XiaomiClipboardCommand::MirrorCast { .. }
                            | XiaomiClipboardCommand::RemoteFileConnect { .. }
                    );
                    if (!is_subroute_command
                        && context
                            .connection_tracker
                            .has_inbound_route(context.discovery_device_id))
                        || !context.connection_tracker.claim_command_delivery(
                            context.discovery_device_id,
                            logical.handshake.peer().map(|peer| peer.subject.did.as_str()),
                            queued.seq,
                        )
                    {
                        continue;
                    }
                    // Static-topic delivery always belongs to the generic
                    // MessageCenter route. The dedicated business route is a
                    // raw protobuf RPC channel used afterwards for history and
                    // full-text requests; sending topic frames on it makes the
                    // phone receive the current clip but fail to persist it.
                    let route = message_center
                        .as_ref()
                        .filter(|route| route.is_connected());
                    let send_result = match queued.command {
                        XiaomiClipboardCommand::Text(text) => {
                            let route = route.ok_or(AttemptFailure::ApplicationRouteMismatch)?;
                            let (_message_sequence, topic_sequence, topic_message) =
                                outbound_clipboards.prepare_text_for_command(queued.seq, &text);
                            route.send_clipboard_topic_message(
                                &mut session,
                                topic_sequence,
                                &topic_message,
                                keys,
                            )
                        }
                        XiaomiClipboardCommand::File {
                            path,
                            file_name,
                            mime_type,
                        } => {
                            let route = route.ok_or(AttemptFailure::ApplicationRouteMismatch)?;
                            let mime_code = MimeCode::from_file_mime_or_default(&mime_type);
                            let data = load_realtime_clipboard_file(&path)
                                .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                            let thumbnail = mime_type
                                .starts_with("image/")
                                .then(|| image_thumbnail(&data))
                                .unwrap_or_default();
                            // Register the bytes before publishing the
                            // MessageCenter announcement. A phone may open
                            // the dedicated Channel SDK route immediately
                            // after receiving that announcement; recording
                            // afterwards creates a race where RequestFileInfo
                            // sees no matching sequence and the phone gets a
                            // filename without content.
                            let (_message_sequence, topic_sequence, topic_message) =
                                outbound_clipboards
                                    .prepare_file_for_command(
                                        queued.seq,
                                        mime_code,
                                        &mime_type,
                                        &file_name,
                                        data,
                                        thumbnail,
                                    )
                                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                            route.send_clipboard_topic_message(
                                &mut session,
                                topic_sequence,
                                &topic_message,
                                keys,
                            )
                        }
                        XiaomiClipboardCommand::Files(files) => {
                            let route = route.ok_or(AttemptFailure::ApplicationRouteMismatch)?;
                            let mut prepared = Vec::with_capacity(files.len());
                            for item in &files {
                                let mime_code =
                                    MimeCode::from_file_mime_or_default(&item.mime_type);
                                let data = load_realtime_clipboard_file(&item.path)
                                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                                let thumbnail = item
                                    .mime_type
                                    .starts_with("image/")
                                    .then(|| image_thumbnail(&data))
                                    .unwrap_or_default();
                                prepared.push((
                                    item.file_name.clone(),
                                    item.mime_type.clone(),
                                    mime_code as u8,
                                    data,
                                    thumbnail,
                                ));
                            }
                            let (_message_sequence, topic_sequence, topic_message) =
                                outbound_clipboards
                                    .prepare_files_for_command(queued.seq, prepared)
                                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                            route.send_clipboard_topic_message(
                                &mut session,
                                topic_sequence,
                                &topic_message,
                                keys,
                            )
                        }
                        XiaomiClipboardCommand::RingFind {
                            target_device_id,
                            start,
                        } => {
                            if let (Some(peer_key_index), Some(peer)) =
                                (logical.peer_key_index, logical.handshake.peer())
                            {
                                let matches_target = target_device_id.is_empty()
                                    || context
                                        .discovery_device_id
                                        .eq_ignore_ascii_case(&target_device_id)
                                    || peer.subject.did.eq_ignore_ascii_case(&target_device_id);
                                if matches_target {
                                    let ts = chrono::Utc::now().timestamp_millis().to_string();
                                    let ring_pkt = if start {
                                        crate::services::ringfind::packet::RingFindPacket::StartRing {
                                            user_name: identity.uid.clone(),
                                            device_name: local_device_info.device_name.clone(),
                                            timestamp: ts,
                                        }
                                    } else {
                                        crate::services::ringfind::packet::RingFindPacket::StopRing {
                                            timestamp: ts,
                                        }
                                    };
                                    let wrapped_pkt = crate::services::shared_channel::protocol::wrap_caller_payload(
                                        crate::services::shared_channel::protocol::CALLER_RINGFIND,
                                        &ring_pkt.encode(),
                                    );
                                    for (svc_name, tr) in [
                                        ("com.milink.service:shared_channel", 0x30_u32),
                                    ] {
                                        let local_id = next_peer_route_local_id(
                                            &logical,
                                            &peer_routes,
                                            &client_clipboard_routes,
                                        );
                                        if let Ok(subroute) =
                                            ClientInitiatedClipboardRoute::open_shared_channel(
                                                &mut session,
                                                &identity.uid,
                                                local_id,
                                                peer_key_index,
                                                endpoint.ip(),
                                                config.data_dir.clone(),
                                                peer.subject.did.clone(),
                                                context.discovery_name.to_string(),
                                                "phone".to_string(),
                                                identity,
                                                local_device_info,
                                                keys,
                                                None,
                                                wrapped_pkt.clone(),
                                                svc_name,
                                                tr,
                                            )
                                        {
                                            client_clipboard_routes.push(subroute);
                                        }
                                    }
                                }
                            }
                            Ok(())
                        }
                        XiaomiClipboardCommand::MirrorCast {
                            target_device_id,
                            start,
                        } => {
                            if let (Some(peer_key_index), Some(peer)) =
                                (logical.peer_key_index, logical.handshake.peer())
                            {
                                let matches_target = target_device_id.is_empty()
                                    || context
                                        .discovery_device_id
                                        .eq_ignore_ascii_case(&target_device_id)
                                    || peer.subject.did.eq_ignore_ascii_case(&target_device_id);
                                if matches_target
                                    && start
                                    && crate::runtime::plugins::plugin_host()
                                        .is_some_and(|h| h.is_mirror_relay_enabled())
                                {
                                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                                        host.mirror_cast.set_peer_ip(
                                            &peer.subject.did,
                                            endpoint.ip().to_string(),
                                        );
                                        host.mirror_cast.set_peer_ip(
                                            context.discovery_device_id,
                                            endpoint.ip().to_string(),
                                        );
                                        host.mirror_cast.mark_subroute_opening(&target_device_id);
                                        host.mirror_cast
                                            .mark_subroute_opening(context.discovery_device_id);
                                        host.mirror_cast.mark_subroute_opening(&peer.subject.did);
                                    }
                                    let session_id_ms = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(1);
                                    let hs_pkt = crate::services::mirror::protocol::MirrorCastMessage::ScreenAction(
                                        crate::services::mirror::protocol::ProtoScreenAction::open_mirror_screen(
                                            session_id_ms,
                                            0,
                                            0,
                                            0,
                                        ),
                                    )
                                    .encode();
                                    let local_id = next_peer_route_local_id(
                                        &logical,
                                        &peer_routes,
                                        &client_clipboard_routes,
                                    );
                                    if let Ok(subroute) =
                                        ClientInitiatedClipboardRoute::open_shared_channel(
                                            &mut session,
                                            &identity.uid,
                                            local_id,
                                            peer_key_index,
                                            endpoint.ip(),
                                            config.data_dir.clone(),
                                            peer.subject.did.clone(),
                                            context.discovery_name.to_string(),
                                            "phone".to_string(),
                                            identity,
                                            local_device_info,
                                            keys,
                                            None,
                                            hs_pkt,
                                            crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME,
                                            crate::services::mirror::protocol::MIRROR_CAST_TRUST_LEVEL,
                                        )
                                    {
                                        client_clipboard_routes.push(subroute);
                                    }
                                }
                            }
                            Ok(())
                        }
                        XiaomiClipboardCommand::RemoteFileConnect { target_device_id } => {
                            if let (Some(peer_key_index), Some(peer)) =
                                (logical.peer_key_index, logical.handshake.peer())
                            {
                                let matches_target = target_device_id.is_empty()
                                    || context
                                        .discovery_device_id
                                        .eq_ignore_ascii_case(&target_device_id)
                                    || peer.subject.did.eq_ignore_ascii_case(&target_device_id);
                                if matches_target {
                                    let canonical_dev_id = peer_display
                                        .device_id
                                        .as_deref()
                                        .filter(|id| !id.trim().is_empty())
                                        .unwrap_or(context.discovery_device_id)
                                        .trim()
                                        .to_ascii_uppercase();
                                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                                        host.remote_file.set_local_device_id(&local_device_info.device_id);
                                        host.remote_file.register_peer(
                                            &canonical_dev_id,
                                            context.discovery_name,
                                            &endpoint.ip().to_string(),
                                        );
                                    }
                                    for (svc_name, payload_bytes, trust_lvl) in [
                                        (
                                            crate::services::remote_file::DISTRIBUTED_FILE_DATA_SERVICE_NAME,
                                            Vec::new(),
                                            0x10_u32,
                                        ),
                                        (
                                            crate::services::remote_file::DISTRIBUTED_FILE_FULL_SERVICE_NAME,
                                            Vec::new(),
                                            0x10_u32,
                                        ),
                                    ] {
                                        let local_id = next_peer_route_local_id(
                                            &logical,
                                            &peer_routes,
                                            &client_clipboard_routes,
                                        );
                                        if let Ok(subroute) =
                                            ClientInitiatedClipboardRoute::open_shared_channel(
                                                &mut session,
                                                &identity.uid,
                                                local_id,
                                                peer_key_index,
                                                endpoint.ip(),
                                                config.data_dir.clone(),
                                                canonical_dev_id.clone(),
                                                context.discovery_name.to_string(),
                                                "phone".to_string(),
                                                identity,
                                                local_device_info,
                                                keys,
                                                None,
                                                payload_bytes,
                                                svc_name,
                                                trust_lvl,
                                            )
                                        {
                                            client_clipboard_routes.push(subroute);
                                        }
                                    }
                                }
                            }
                            Ok(())
                        }
                    };
                    match send_result {
                        Ok(()) => {
                            emit_xiaomi_service_state("sent");
                        }
                        Err(error) => {
                            emit_xiaomi_service_state("send_failed");
                            return Err(error);
                        }
                    }
                }
                let peer =
                    logical
                        .handshake
                        .peer()
                        .ok_or(AttemptFailure::HandshakeValidationFailed(
                            SameAccountClientPhase::Complete,
                            HandshakeFailureKind::Other,
                        ))?;
                if !peer.subject.matches_account(&identity.uid) {
                    return Err(AttemptFailure::PeerSyncAccountMismatch);
                }
                let source_name = peer_display.source_name(peer, context.discovery_name);
                let source_type = peer_display.source_type(peer);
                while let Some(text) = post_auth.received_clipboard_texts.pop_front() {
                    crate::runtime::sync::mark_wlan_clipboard_delivery();
                    tracing::info!(
                        bytes = text.len(),
                        %source_name,
                        "已接收小米设备剪贴板文本（WLAN/MessageCenter）"
                    );
                    emit_xiaomi_clipboard_event(
                        &text,
                        &peer.subject.did,
                        &source_name,
                        source_type,
                    )
                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                }
            }
        }

        if channel_ready && !post_auth.ready_signaled {
            if let Some(ready_file) = clipboard_request.ready_file.as_deref() {
                write_ready_signal(ready_file)
                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
            }
            if clipboard_request.enabled() {
                println!("小米剪贴板逻辑通道已就绪。");
                let _ = std::io::stdout().flush();
            }
            post_auth.ready_signaled = true;
        }

        if channel_ready && post_auth.clipboard_sent_at.is_none() {
            if let (Some(text), Some(route), Some(keys)) = (
                clipboard_request.send_text.as_deref(),
                message_center.as_ref(),
                logical.keys.as_ref(),
            ) {
                let (message_sequence, topic_sequence) = outbound_clipboards.next_sequences();
                route.send_clipboard_text(
                    &mut session,
                    text,
                    message_sequence,
                    topic_sequence,
                    keys,
                )?;
                outbound_clipboards.record_text(message_sequence, text);
                post_auth.clipboard_sent_at = Some(Instant::now());
                println!(
                    "已通过小米 MessageCenter 发送剪贴板文本（UTF-8 字节数={}）。",
                    text.len()
                );
                let _ = std::io::stdout().flush();
            }
        }

        let clipboard_send_complete = clipboard_request.send_text.is_none()
            || post_auth
                .clipboard_sent_at
                .is_some_and(|sent_at| sent_at.elapsed() >= clipboard_request.settle_time);
        let clipboard_receive_complete =
            clipboard_request.expected_sha256.is_none() || post_auth.clipboard_expected_match;
        let operation_complete = if clipboard_request.enabled() {
            clipboard_send_complete && clipboard_receive_complete
        } else {
            true
        };

        if realtime.is_none() && channel_ready && operation_complete {
            let peer = logical.handshake.peer().cloned().ok_or(
                AttemptFailure::HandshakeValidationFailed(
                    SameAccountClientPhase::Complete,
                    HandshakeFailureKind::Other,
                ),
            )?;
            if !peer.subject.matches_account(&identity.uid) {
                return Err(AttemptFailure::PeerSyncAccountMismatch);
            }
            // Hold the authenticated session open so the phone marks our
            // link address as directly connected (direct_connected=true);
            // its channel layer only uses such addresses (15011 otherwise).
            let hold_seconds = std::env::var("XIAOMI_PROBE_HOLD_SECONDS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(seconds) = hold_seconds {
                println!("保持已认证连接 {seconds} 秒，让手机标记本机地址为直连…");
                let deadline = Instant::now() + Duration::from_secs(seconds);
                while Instant::now() < deadline {
                    let messages = session
                        .poll_messages()
                        .map_err(|_| AttemptFailure::ReceiveTransport)?;
                    drop(messages);
                    thread::sleep(Duration::from_millis(500));
                }
                println!("保持结束。");
            }
            if post_auth.remote_adv_key.is_none() {
                return Err(AttemptFailure::DecodeApplicationPayload);
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }

    if trace_transport {
        let stats = session.transport_stats();
        eprintln!(
            "TRACE Xiaomi KCP summary: received_datagrams={}, received_udp_bytes={}, sent_datagrams={}, sent_udp_bytes={}, sent_ack_segments={}, sent_push_segments={}, pending_send_segments={}",
            stats.received_datagrams,
            stats.received_udp_bytes,
            stats.sent_datagrams,
            stats.sent_udp_bytes,
            stats.sent_ack_segments,
            stats.sent_push_segments,
            stats.pending_send_segments,
        );
    }

    Err(AttemptFailure::Timeout {
        physical_accepted,
        auth_frames: logical.auth_frames,
        client_auth_payloads: logical.client_auth_payloads,
        phase: logical.handshake.phase(),
        peer_acknowledged: session.pending_send_segments() == 0,
        logical_request_sent: message_center
            .as_ref()
            .is_some_and(MessageCenterRoute::request_sent),
        logical_connected: message_center
            .as_ref()
            .is_some_and(MessageCenterRoute::is_connected),
        device_info_request_sent: post_auth.device_info_request_sent,
        device_info_reply_received: post_auth.device_info_reply_result == Some(0),
        remote_device_info_received: post_auth.remote_device_info_received,
        adv_request_sent: post_auth.adv_request_sent,
        remote_adv_key_received: post_auth.remote_adv_key.is_some(),
        local_adv_key_sent: post_auth.local_adv_key_sent,
        clipboard_sent: post_auth.clipboard_sent_at.is_some(),
        clipboard_messages_received: post_auth.clipboard_messages_received,
        clipboard_expected_match: post_auth.clipboard_expected_match,
    })
}

