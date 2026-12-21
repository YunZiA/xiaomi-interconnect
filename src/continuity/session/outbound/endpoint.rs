use super::*;

pub(super) fn probe_endpoint(
    endpoint: SocketAddr,
    config: &EngineConfig,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    local_adv_key: &[u8; ADV_KEY_LEN],
    local_device_info: &PublishedDeviceInfo,
    clipboard_request: &ClipboardProbeRequest,
    timeout: Duration,
    realtime: Option<&RealtimeSessionContext<'_>>,
) -> Result<(), AttemptFailure> {
    let bindings = realtime.map(|context| (*context.bindings).clone()).unwrap_or_default();
    let mut logical = LogicalClientState::new(identity, None)?;
    let private_data = logical.initial_private_data(&identity.uid)?;
    let physical_request = interconnect_core::sdk::protocol::session::physical::encode_wlan_sync_request(
        &local_device_info.frame.device_name,
        &profile.device_id_short_hex(),
        &identity.uid,
        &private_data,
        Some(crate::continuity::transport::p2p::addr_is_lan(endpoint)),
        &bindings.p2p.policy,
    )
    .map_err(|_| AttemptFailure::EncodeBootstrap)?;

    let mut session =
        XiaomiKcpSession::connect(endpoint).map_err(|_| AttemptFailure::OpenTransport)?;
    bindings.events.emit_xiaomi_service_diagnostic("kcp_connected");
    session
        .send_message(&physical_request)
        .map_err(|_| AttemptFailure::SendBootstrap)?;

    let deadline = Instant::now() + timeout;
    let trace_transport = std::env::var_os("XIAOMI_PROBE_TRACE_TRANSPORT").is_some();
    let mut physical_accepted = false;
    let mut peer_display = RealtimePeerDisplayInfo {
        device_id: realtime.and_then(|ctx| {
            crate::continuity::netbus::peer::ShortDeviceId::from_legacy(ctx.discovery_device_id)
                .map(|id| id.to_string())
        }),
        ..RealtimePeerDisplayInfo::default()
    };
    let mut last_revision = local_device_info.revision;
    let mut last_identity_revision = local_device_info.identity_revision;
    let mut message_center: Option<MessageCenterRoute> = None;
    let mut peer_routes = Vec::<PeerInitiatedMessageCenterRoute>::new();
    let mut client_clipboard_routes = Vec::<ClientInitiatedClipboardRoute>::new();
    let mut route_orchestrator =
        (bindings.route_orchestrator)();
    let realtime_capture =
        realtime.and_then(|context| RealtimeCaptureSession::start(context.discovery_name));
    let mut post_auth = PostAuthState {
        realtime_capture,
        ..PostAuthState::default()
    };
    let mut d2d_persisted = false;
    let mut adv_key_persisted = false;
    let mut next_realtime_heartbeat = Instant::now() + Duration::from_secs(1);
    let mut last_realtime_inbound = Instant::now();
    let mut realtime_command_cursor = realtime
        .map(|context| context.commands.subscribe())
        .unwrap_or_default();
    let mut realtime_connection_guard: Option<XiaomiServiceConnectionGuard> = None;
    let mut route_activities = bindings.route_activities.create(bindings.sessions.clone());
    let mut plugin_registration: Option<crate::continuity::netbus::session_registry::SessionRegistration> = None;

    loop {
        if realtime.is_some_and(|context| context.commands.is_stopped()) {
            break;
        }
        let now = Instant::now();
        let current_snapshot = realtime
            .map(|context| {
                context
                    .local_device_info
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_else(|| local_device_info.clone());
        let local_device_info = &current_snapshot.frame;
        if let Some(keys) = logical.keys.as_ref() {
            for route in &mut peer_routes {
                route.poll_failed_p2p_upgrade(&mut session, &bindings, keys)?;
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
            let heartbeat = interconnect_core::sdk::protocol::session::physical::encode_keepalive_request()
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
                            bindings.events.emit_xiaomi_service_diagnostic("physical_sync_accepted");
                            if !response.conn_private_data.is_empty() {
                                dispatch_protocol_payload(
                                    &mut session,
                                    &response.conn_private_data,
                                    &config.data_dir,
                                    &identity.uid,
                                    identity,
                                    &mut logical,
                                    &mut message_center,
                                    &mut peer_routes,
                                    &mut client_clipboard_routes,
                                    &mut route_orchestrator,
                                    local_device_info,
                                    &bindings,
                                )?;
                            }
                        }
                        (
                            PhysConnFrameType::UpdateDeviceInfo,
                            Some(phys_conn_frame::Frame::UpdateDeviceInfo(update)),
                        ) => {
                            // HyperOS 4 会在路由已接受之后补发此信息刷新帧；它不是新握手，绝不能拆掉存活的 MessageCenter 连接。
                            if let Some(device_info) = update.device_info.as_ref() {
                                peer_display.update_from_physical(device_info);
                            }
                        }
                        (
                            PhysConnFrameType::KeepAliveRequest,
                            Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
                        ) => {
                            let response = interconnect_core::sdk::protocol::session::physical::encode_keepalive_response(&request)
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
                            let response = interconnect_core::sdk::protocol::session::physical::encode_disconnect_response(&request)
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
                        &config.data_dir,
                        &identity.uid,
                        identity,
                        &mut logical,
                        &mut message_center,
                        &mut peer_routes,
                        &mut client_clipboard_routes,
                        &mut route_orchestrator,
                        local_device_info,
                        &bindings,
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
                            logical.handshake.peer(),
                            keys,
                            &bindings,
                        )?;
                    } else if let Some(index) = client_clipboard_routes
                        .iter()
                        .position(|route| route.local_id == destination)
                    {
                        let svc = client_clipboard_routes[index].service_name.clone();
                        let source_dev_id = client_clipboard_routes[index].source_device_id.clone();
                        let trust_level = client_clipboard_routes[index].trust_level;
                        if let Err(err) = client_clipboard_routes[index].handle_connected_payload(
                            packet.data_type,
                            packet.payload,
                            keys,
                            &bindings,
                        ) {
                            tracing::warn!(%svc, dev_id = %source_dev_id, ?err, "出站子路由处理数据载荷失败");
                            client_clipboard_routes.remove(index);
                            if route_orchestrator.manages_service(&svc) {
                                route_orchestrator.on_route_failed(
                                    &svc,
                                    &source_dev_id,
                                    trust_level,
                                    None,
                                    &err.to_string(),
                                );
                            } else {
                                bindings.events.emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                            }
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
                            &bindings,
                            clipboard_request.expected_sha256.as_ref(),
                            &mut post_auth,
                            &mut peer_display,
                            logical.handshake.peer(),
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
                        // 私下保留已认证明文以便诊断意外的 HyperOS 路由 ID，同时既不放行也不在日志中暴露剪贴板内容。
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
                    // 在完整的 AccountPair server-finished 完成对端认证之前，绝不接收任何应用层载荷。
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
            bindings.events.emit_xiaomi_service_diagnostic("message_center_opening");
            route.send_request(&mut session, keys)?;
            message_center = Some(route);
        }

        let identity_changed = current_snapshot.identity_revision != last_identity_revision;
        if !post_auth.device_info_request_sent || current_snapshot.revision != last_revision {
            if let (Some(route), Some(keys)) = (message_center.as_ref(), logical.keys.as_ref()) {
                if route.is_connected() {
                    if !post_auth.device_info_request_sent || identity_changed {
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
                    last_revision = current_snapshot.revision;
                    last_identity_revision = current_snapshot.identity_revision;
                    bindings.events.emit_xiaomi_service_diagnostic("device_info_sent");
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
                    bindings.events.emit_xiaomi_service_diagnostic("adv_key_sent");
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
        // 在当前 HyperOS 版本中，逻辑路由已连接并不等于剪贴板路由已可用：
        // UniversalClipboard 在通过 Networking 合并本机的 TrustedDeviceInfo 与 AdvKey 之前会丢弃入站发布。
        // 若在这些响应到达前就宣告通用 MessageCenter 路由就绪，会导致 UI 放行本地复制、消耗一次性指令，并在手机接收闸门打开前静默丢包。
        //
        // 手机主动打开的专用业务路由只是附加投递路径，无法替代授权本机作为剪贴板源的根 Networking 交换。
        let realtime_route_ready = channel_ready;

        if let Some(context) = realtime {
            match (realtime_connection_guard.is_some(), realtime_route_ready) {
                (false, true) => {
                    bindings.events.emit_xiaomi_service_diagnostic("message_center_ready");
                    realtime_connection_guard = Some(
                        context
                            .connection_tracker
                            .register_outbound_device(context.discovery_device_id),
                    );
                    let peer_id = peer_display
                        .device_id
                        .as_deref()
                        .filter(|id| !id.is_empty())
                        .unwrap_or(context.discovery_device_id);
                    let canonical_id = peer_id.trim().to_ascii_uppercase();
                    {
                        if let Some(peer) = logical.handshake.peer().and_then(|peer| {
                            crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                                Some(peer_id),
                                &peer.subject.did,
                                Some(endpoint),
                            )
                        }) {
                            let peer_id = peer.short_id.to_string();
                            bindings.dispatch.observe_endpoint(&peer_id, &endpoint.ip().to_string());
                            plugin_registration = bindings.sessions.register(&peer).ok();
                            if plugin_registration.is_some() {
                                route_activities.attach(&peer);
                            }
                            (bindings.flush_peer)(&peer_id);
                            route_orchestrator.observe_peer(crate::continuity::session::route_orchestration::RoutePeerContext {
                                local_device_id: &local_device_info.device_id,
                                peer_id: &canonical_id,
                                peer_name: context.discovery_name,
                                endpoint: &endpoint.ip().to_string(),
                            });
                        }
                    }
                    if let Some(capture) = post_auth.realtime_capture {
                        capture.capture_note("route_connected");
                    }
                }
                (true, false) => {
                    route_activities.detach();
                    plugin_registration = None;
                    realtime_connection_guard = None;
                    if let Some(capture) = post_auth.realtime_capture {
                        capture.capture_note("route_disconnected");
                    }
                }
                _ => {}
            }
        }
        if realtime_connection_guard.is_some() {
            if let (Some(registration), Some(route), Some(keys), Some(peer)) = (
                plugin_registration.as_ref(), message_center.as_ref().filter(|route| route.is_connected()),
                logical.keys.as_ref(), logical.handshake.peer(),
            ) {
                if let Some(peer) = crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                    peer_display.device_id.as_deref(), &peer.subject.did, Some(endpoint),
                ) {
                    let destinations = vec![peer.short_id.to_string()];
                    for publication in registration.take_topics() {
                        if !bindings.topics.is_enabled(&publication.key) || !bindings.sessions.is_active() || bindings.p2p.stop.check().is_err() { continue; }
                        if let Ok(body) = publication.encode_sync(&local_device_info.device_id, &destinations) {
                            if let Err(error) = route.send_topic_sync(&mut session, &body, keys) {
                                tracing::warn!(?error, "出站 WLAN MessageCenter 发布未发送");
                            }
                        }
                    }
                }
            }
            if let (
                Some(registration),
                Some(peer_key_index),
                Some(peer),
                Some(keys),
                Some(context),
            ) = (
                plugin_registration.as_ref(),
                logical.peer_key_index,
                logical.handshake.peer(),
                logical.keys.as_ref(),
                realtime,
            ) {
                for pending in
                    crate::continuity::netbus::session_registry::SessionRegistration::take_open_requests(
                        registration,
                    )
                {
                    if !pending.sender.is_current() {
                        continue;
                    }
                    let local_id =
                        next_peer_route_local_id(&logical, &peer_routes, &client_clipboard_routes);
                    let peer_id =
                        crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                            peer_display
                                .device_id
                                .as_deref()
                                .or(Some(context.discovery_device_id)),
                            &peer.subject.did,
                            Some(endpoint),
                        )
                        .map(|identity| identity.short_id.to_string())
                        .unwrap_or_else(|| peer.subject.did.clone());
                    match ClientInitiatedClipboardRoute::open_shared_channel(
                        &mut session,
                        &identity.uid,
                        local_id,
                        peer_key_index,
                        endpoint.ip(),
                        config.data_dir.clone(),
                        peer_id,
                        peer_display.source_name(peer, context.discovery_name),
                        String::from(peer_display.source_type(peer)),
                        identity,
                        local_device_info,
                        keys,
                        None,
                        Vec::new(),
                        &pending.service_name,
                        0x10,
                    ) {
                        Ok(mut route) => {
                            route.plugin_sender = Some(pending.sender);
                            client_clipboard_routes.push(route);
                        }
                        Err(_) => bindings.events.emit_xiaomi_service_diagnostic("plugin_channel_open_failed"),
                    }
                }
            }
            if let (Some(context), Some(peer_key_index), Some(peer), Some(keys)) = (
                realtime, logical.peer_key_index, logical.handshake.peer(), logical.keys.as_ref(),
            ) {
                for pending in route_activities.due_channel_opens(&local_device_info.device_id, now) {
                    let action = pending.action;
                    let opened = if bindings.dispatch.service_enabled(&action.service_name) {
                        let local_id = next_peer_route_local_id(&logical, &peer_routes, &client_clipboard_routes);
                        match ClientInitiatedClipboardRoute::open_shared_channel(
                            &mut session, &identity.uid, local_id, peer_key_index, endpoint.ip(),
                            config.data_dir.clone(), action.device_id, context.discovery_name.to_string(),
                            peer_display.source_type(peer).to_string(), identity, local_device_info,
                            keys, None, action.initial_payload, &action.service_name, action.trust_level,
                        ) {
                            Ok(subroute) => {
                                client_clipboard_routes.push(subroute);
                                true
                            }
                            Err(_) => false,
                        }
                    } else { false };
                    route_activities.complete_open(pending.receipt, opened);
                }
            }
        }

        if let (Some(route), Some(keys)) = (
            message_center.as_ref(),
            logical.keys.as_ref(),
        ) {
            for message in route_activities
                .poll_topic_frames(&local_device_info.device_id, now)
                .map_err(|_| AttemptFailure::SendApplicationPayload)?
            {
                route.send_connected_module(
                    &mut session,
                    PayloadModule::MessageCenter,
                    &message,
                    keys,
                )?;
            }
        }

        let mut route_idx = 0;
        while route_idx < client_clipboard_routes.len() {
            let finished = client_clipboard_routes[route_idx].phase
                == ClientClipboardRoutePhase::ChannelOpenConsumed
                && client_clipboard_routes[route_idx]
                    .transfer_done
                    .load(Ordering::Acquire);
            let timed_out = client_clipboard_routes[route_idx].phase
                != ClientClipboardRoutePhase::ChannelOpenConsumed
                && client_clipboard_routes[route_idx].opened_at.elapsed()
                    >= crate::continuity::session::route_orchestration::PENDING_SUBROUTE_HANDSHAKE_TIMEOUT;
            if finished || timed_out {
                let mut removed_route = client_clipboard_routes.remove(route_idx);
                let _ = removed_route.send_disconnect(&mut session);
                if timed_out {
                    tracing::warn!(
                        svc = %removed_route.service_name,
                        dev_id = %removed_route.source_device_id,
                        phase = ?removed_route.phase,
                        "出站会话子路由握手超时，已清理"
                    );
                    if route_orchestrator.manages_service(
                        &removed_route.service_name,
                    ) {
                        route_orchestrator.on_route_failed(
                            &removed_route.service_name,
                            &removed_route.source_device_id,
                            removed_route.trust_level,
                            None,
                            "handshake timeout",
                        );
                    }
                }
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
                    if !bindings.events.claim_remote_clipboard_fetch(&peer.subject.did, target.sequence_id()) {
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
                                let _ = bindings.events.emit_xiaomi_clipboard_file_start_event(
                                    advertisement.sequence_id,
                                    &advertisement.file_name,
                                    &advertisement.mime_type,
                                    &route.source_device_id,
                                    &route.source_device_name,
                                    &route.source_device_type,
                                );
                            }
                            client_clipboard_routes.push(route);
                            bindings.events.emit_xiaomi_service_diagnostic("clipboard_file_channel_opening");
                        }
                        Err(_) => {
                            bindings.events.emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                        }
                    }
                }
                for queued in context
                    .commands
                    .queued_commands_after(&mut realtime_command_cursor)
                {
                    let matches_command_target = match &queued.command {
                        XiaomiServiceCommand::StartRoutePlan { target_device_id, .. }
                        | XiaomiServiceCommand::OpenLogicalChannel {
                            target_device_id, ..
                        } => {
                            if target_device_id.trim().is_empty() {
                                true
                            } else {
                                let target_canon =
                                    crate::continuity::netbus::peer::canonical_peer_key(
                                        target_device_id,
                                    );
                                let disc_canon =
                                    crate::continuity::netbus::peer::canonical_peer_key(
                                        context.discovery_device_id,
                                    );
                                let did_match = logical.handshake.peer().is_some_and(|peer| {
                                    peer.subject.did.eq_ignore_ascii_case(target_device_id)
                                });
                                let display_match = peer_display
                                    .device_id
                                    .as_deref()
                                    .is_some_and(|id| id.eq_ignore_ascii_case(target_device_id));
                                context
                                    .discovery_device_id
                                    .eq_ignore_ascii_case(target_device_id)
                                    || disc_canon.eq_ignore_ascii_case(&target_canon)
                                    || did_match
                                    || display_match
                            }
                        }
                    };
                    if !matches_command_target {
                        continue;
                    }
                    if !context.connection_tracker.claim_command_delivery(
                            context.discovery_device_id,
                            logical
                                .handshake
                                .peer()
                                .map(|peer| peer.subject.did.as_str()),
                            queued.seq,
                        )
                    {
                        continue;
                    }
                    // 静态主题投递始终属于通用 MessageCenter 路由；专用业务路由是后续用于历史记录和全文请求的原始 protobuf RPC 通道，
                    // 若在其上发送 topic 帧会导致手机收到当前剪贴但无法持久化。
                    let send_result = match queued.command {
                        XiaomiServiceCommand::OpenLogicalChannel {
                            target_device_id,
                            service_name,
                            trust_level,
                            payload,
                        } => {
                            if let (Some(peer_key_index), Some(peer)) =
                                (logical.peer_key_index, logical.handshake.peer())
                            {
                                if bindings.dispatch.service_enabled(&service_name) {
                                    let peers = vec![target_device_id, context.discovery_device_id.to_string(), peer.subject.did.clone()];
                                    bindings.dispatch.observe_endpoint(&peer.subject.did, &endpoint.ip().to_string());
                                    bindings.dispatch.observe_endpoint(context.discovery_device_id, &endpoint.ip().to_string());
                                    bindings.route_opening(&service_name, &peers);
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
                                                payload,
                                                &service_name,
                                                trust_level,
                                            )
                                        {
                                            client_clipboard_routes.push(subroute);
                                        } else {
                                            bindings.route_open_failed(&service_name, &peers);
                                        }
                                }
                            }
                            Ok(())
                        }
                        XiaomiServiceCommand::StartRoutePlan { target_device_id, plan_id } => {
                            if let Some(peer) = logical.handshake.peer() {
                                let canonical_dev_id = crate::continuity::netbus::peer::canonical_peer_key(
                                    peer_display
                                        .device_id
                                        .as_deref()
                                        .filter(|id| !id.trim().is_empty())
                                        .unwrap_or(context.discovery_device_id),
                                );
                                let peer_name = peer_display.source_name(peer, context.discovery_name);
                                if route_orchestrator.request_plan(&plan_id, crate::continuity::session::route_orchestration::RoutePeerContext {
                                    local_device_id: &local_device_info.device_id,
                                    peer_id: &canonical_dev_id,
                                    peer_name: &peer_name,
                                    endpoint: &endpoint.ip().to_string(),
                                }) {
                                    tracing::info!(
                                        dev_id = %canonical_dev_id,
                                        %target_device_id,
                                        peer_ip = %endpoint.ip(),
                                        plan = %plan_id,
                                        "出站 KCP 会话启动业务开通计划"
                                    );
                                }
                            }
                            Ok(())
                        }
                    };
                    match send_result {
                        Ok(()) => {
                            bindings.events.emit_xiaomi_service_state("sent");
                        }
                        Err(error) => {
                            bindings.events.emit_xiaomi_service_state("send_failed");
                            return Err(error);
                        }
                    }
                }
                for action in route_orchestrator.take_due_actions(Instant::now()) {
                    let dev_id = action.device_id;
                    let svc_name = action.service_name.as_str();
                    let trust_lvl = action.trust_level;
                    if let (Some(peer_key_index), Some(peer)) =
                        (logical.peer_key_index, logical.handshake.peer())
                    {
                        let mut r_idx = 0;
                        while r_idx < client_clipboard_routes.len() {
                            if client_clipboard_routes[r_idx].service_name == svc_name {
                                let mut old = client_clipboard_routes.remove(r_idx);
                                let _ = old.send_disconnect(&mut session);
                            } else {
                                r_idx += 1;
                            }
                        }
                        while client_clipboard_routes.len() >= 8 {
                            let mut evicted = client_clipboard_routes.remove(0);
                            let _ = evicted.send_disconnect(&mut session);
                        }
                        let local_id = next_peer_route_local_id(
                            &logical,
                            &peer_routes,
                            &client_clipboard_routes,
                        );
                        tracing::info!(
                            dev_id = %dev_id,
                            svc = %svc_name,
                            trust_lvl,
                            "出站 KCP 会话发起业务计划子路由打开"
                        );
                        match ClientInitiatedClipboardRoute::open_shared_channel(
                            &mut session,
                            &identity.uid,
                            local_id,
                            peer_key_index,
                            endpoint.ip(),
                            config.data_dir.clone(),
                            dev_id.clone(),
                            peer_display.source_name(peer, context.discovery_name),
                            peer_display.source_type(peer).to_string(),
                            identity,
                            local_device_info,
                            keys,
                            None,
                            action.initial_payload,
                            svc_name,
                            trust_lvl,
                        ) {
                            Ok(subroute) => {
                                client_clipboard_routes.push(subroute);
                            }
                            Err(err) => {
                                tracing::warn!(dev_id = %dev_id, svc = %svc_name, ?err, "出站 KCP 会话打开业务计划子路由失败");
                                route_orchestrator.on_route_failed(
                                    svc_name,
                                    &dev_id,
                                    trust_lvl,
                                    None,
                                    &err.to_string(),
                                );
                            }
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
                    bindings.events.mark_wlan_clipboard_delivery();
                    tracing::info!(
                        bytes = text.len(),
                        %source_name,
                        "已接收小米设备剪贴板文本（WLAN/MessageCenter）"
                    );
                    bindings.events.emit_xiaomi_clipboard_event(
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
                let (message_sequence, topic_sequence) = bindings.clipboard.next_sequences();
                let sync = bindings.clipboard.prepare_probe_text(message_sequence, topic_sequence, text)
                    .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                route.send_topic_sync(
                    &mut session,
                    &sync,
                    keys,
                )?;
                bindings.clipboard.record_text(message_sequence, text);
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
            // 保持已认证会话存活，使手机将本机链路地址标记为直连（`direct_connected=true`）；
            // 其通道层仅使用此类直连地址（否则会报错 15011）。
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
