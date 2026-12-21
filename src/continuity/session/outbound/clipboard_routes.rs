use super::*;

/// 解码共享通道 RingFind 响应；调用方 ID 不匹配或数据格式无效时返回 `None`。
fn decode_shared_channel_ringfind_response(payload: &[u8]) -> Option<(u8, i32)> {
    let (caller_id, body) =
        crate::services::shared_channel::protocol::unwrap_caller_payload(payload)?;
    if caller_id != crate::services::shared_channel::protocol::CALLER_RINGFIND_RESPONSE {
        return None;
    }
    let crate::services::ringfind::packet::RingFindPacket::Response { method, status } =
        crate::services::ringfind::packet::RingFindPacket::decode(body).ok()?
    else {
        return None;
    };
    Some((method, status))
}

/// 将 RingFind 响应写入插件状态；忽略其他调用方、非法数据或尚未初始化的宿主。
fn record_shared_channel_ringfind_response(payload: &[u8]) {
    let Some((method, status)) = decode_shared_channel_ringfind_response(payload) else {
        return;
    };
    let Some(host) = crate::runtime::plugins::plugin_host() else {
        return;
    };
    host.ringfind
        .impl_handle()
        .record_peer_response(method, status);
}


impl ClientInitiatedClipboardRoute {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_id: u8,
        peer_key_index: u32,
        target: ClipboardFetchTarget,
        peer_ip: IpAddr,
        data_dir: PathBuf,
        source_device_id: String,
        source_device_name: String,
        source_device_type: String,
        identity: &DeviceIdentity,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
    ) -> Result<Self, AttemptFailure> {
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .ok_or(AttemptFailure::EncodeLogicalOpen)?
            .encode_to_vec();
        validate_quick_device_credential(&local_credential)?;
        let channel = UniversalClipboardChannelClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            private_data: channel.connection_private_data(),
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let request = encode_logi_conn_inner_frame(&request)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let logi_conn_id = random_nonzero_u32();
        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            // The selector belongs to the receiving phone. It was learned
            // from that phone's authenticated DeviceAuth continuation.
            device_key: peer_key_index,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            uid_feature: Some(
                UidFeatureInfo::for_account_uid(account_uid)
                    .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
            ),
            encrypted_cred: keys
                .seal_outbound(&local_credential)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
            field7_unknown: 0,
            field8_unknown: keys
                .seal_outbound(&request)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
        });
        let outer = encode_protocol_miconnect_frame(local_id, 0, logi_conn_id, &sync_info, None)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)?;
        Ok(Self {
            local_id,
            peer_id: None,
            logi_conn_id,
            phase: ClientClipboardRoutePhase::SyncSent,
            channel,
            fallback_handshake,
            fallback_local_key_index: random_nonzero_u32(),
            fallback_peer_key_index: None,
            route_keys: None,
            target,
            peer_ip,
            data_dir,
            identity: identity.clone(),
            source_device_id,
            source_device_name,
            source_device_type,
            transfer_done: Arc::new(AtomicBool::new(false)),
            disconnect_sent: false,
            service_name: MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE.to_owned(),
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            shared_channel_payload: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_shared_channel(
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_id: u8,
        peer_key_index: u32,
        peer_ip: IpAddr,
        data_dir: PathBuf,
        source_device_id: String,
        source_device_name: String,
        source_device_type: String,
        identity: &DeviceIdentity,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
        trusted_peer: Option<TrustedPeerCredential>,
        payload: Vec<u8>,
        svc_override: &str,
        trust_override: u32,
    ) -> Result<Self, AttemptFailure> {
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .ok_or(AttemptFailure::EncodeLogicalOpen)?
            .encode_to_vec();
        validate_quick_device_credential(&local_credential)?;
        let channel = UniversalClipboardChannelClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), trusted_peer)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let svc = svc_override.to_string();
        let trust = trust_override;
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: svc.clone(),
            private_data: channel.connection_private_data_for_app(&svc),
            trust_level: trust,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let request = encode_logi_conn_inner_frame(&request)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let logi_conn_id = random_nonzero_u32();
        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            trust_level: trust,
            device_key: peer_key_index,
            service_name: svc.clone(),
            uid_feature: Some(
                UidFeatureInfo::for_account_uid(account_uid)
                    .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
            ),
            encrypted_cred: keys
                .seal_outbound(&local_credential)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
            field7_unknown: 0,
            field8_unknown: keys
                .seal_outbound(&request)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?,
        });
        let outer = encode_protocol_miconnect_frame(local_id, 0, logi_conn_id, &sync_info, None)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)?;
        Ok(Self {
            local_id,
            peer_id: None,
            logi_conn_id,
            phase: ClientClipboardRoutePhase::SyncSent,
            channel,
            fallback_handshake,
            fallback_local_key_index: random_nonzero_u32(),
            fallback_peer_key_index: None,
            route_keys: None,
            target: ClipboardFetchTarget::Text {
                sequence_id: 250,
                item_id: 0,
                mime_code: crate::services::clipboard::topic_payload::MimeCode::OctetStream,
            },
            peer_ip,
            data_dir,
            identity: identity.clone(),
            source_device_id,
            source_device_name,
            source_device_type,
            transfer_done: Arc::new(AtomicBool::new(false)),
            disconnect_sent: false,
            service_name: svc,
            trust_level: trust,
            shared_channel_payload: Some(payload),
        })
    }

    pub(super) fn matches_protocol_route(&self, logical: &LogiConnFrame) -> bool {
        logical.logi_conn_id == self.logi_conn_id
            && (logical.remote_id == 0 || logical.remote_id == u32::from(self.local_id))
            && self
                .peer_id
                .is_none_or(|peer_id| logical.local_id == u32::from(peer_id))
    }

    pub(super) fn send_fallback_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
    ) -> Result<(), AttemptFailure> {
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let auth = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.fallback_local_key_index,
            data: payload.to_vec(),
        });
        let outer =
            encode_protocol_miconnect_frame(self.local_id, peer_id, self.logi_conn_id, &auth, None)
                .map_err(|_| AttemptFailure::SendAuthPayload)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn send_channel_request(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: self.service_name.clone(),
            private_data: if self.shared_channel_payload.is_some() {
                self.channel.connection_private_data_for_app(&self.service_name)
            } else {
                self.channel.connection_private_data()
            },
            trust_level: self.trust_level,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &request,
            Some(keys),
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn start_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> Result<(), AttemptFailure> {
        if self.fallback_handshake.phase() != SameAccountClientPhase::NotStarted {
            return Ok(());
        }
        let payload = self
            .fallback_handshake
            .start()
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        self.send_fallback_auth_payload(session, &payload)
    }

    pub(super) fn handle_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
    ) -> Result<(), AttemptFailure> {
        if self.fallback_handshake.phase() == SameAccountClientPhase::NotStarted {
            return Err(AttemptFailure::LogicalRouteMismatch);
        }
        let post_auth = matches!(
            self.fallback_handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if auth.key_index != 0 {
            match self.fallback_peer_key_index {
                Some(index) if index != auth.key_index && !post_auth => {
                    return Err(AttemptFailure::PeerKeyIndexChanged)
                }
                _ => self.fallback_peer_key_index = Some(auth.key_index),
            }
        }
        if let Some(code) = handshake_alert(&auth.data) {
            return Err(AttemptFailure::HandshakeAlert(code));
        }
        let phase = self.fallback_handshake.phase();
        let next = self
            .fallback_handshake
            .handle_server_payload(&auth.data)
            .map_err(|error| {
                AttemptFailure::HandshakeValidationFailed(phase, classify_handshake_error(&error))
            })?;
        if phase == SameAccountClientPhase::WaitAuthServerFinished
            && self.fallback_handshake.uses_trusted_auth()
        {
            self.fallback_handshake
                .complete_after_auth()
                .map_err(|_| {
                    AttemptFailure::HandshakeValidationFailed(
                        SameAccountClientPhase::Complete,
                        HandshakeFailureKind::Other,
                    )
                })?;
        } else if let Some(payload) = next {
            self.send_fallback_auth_payload(session, &payload)?;
        }
        if self.fallback_handshake.phase() == SameAccountClientPhase::Complete
            && self.route_keys.is_none()
        {
            let session_key = *self.fallback_handshake.session_key().ok_or(
                AttemptFailure::HandshakeValidationFailed(
                    SameAccountClientPhase::Complete,
                    HandshakeFailureKind::Other,
                ),
            )?;
            if let (Some(peer), Some(peer_key_index)) =
                (self.fallback_handshake.peer(), self.fallback_peer_key_index)
            {
                let _ = persist_outbound_device_auth(
                    &self.data_dir,
                    &self.identity,
                    peer,
                    self.fallback_local_key_index,
                    peer_key_index,
                    session_key,
                );
            }
            self.route_keys = Some(DirectionalD2dKeys::from_shared_session_key(session_key));
            self.send_channel_request(
                session,
                self.route_keys
                    .as_ref()
                    .expect("reverse clipboard route keys installed above"),
            )?;
            self.phase = ClientClipboardRoutePhase::AwaitingResponse;
        }
        Ok(())
    }

    pub(super) fn active_keys<'a>(&'a self, root_keys: &'a DirectionalD2dKeys) -> &'a DirectionalD2dKeys {
        self.route_keys.as_ref().unwrap_or(root_keys)
    }

    pub(super) fn send_disconnect(&mut self, session: &mut XiaomiKcpSession) -> Result<(), AttemptFailure> {
        if self.disconnect_sent {
            return Ok(());
        }
        let Some(peer_id) = self.peer_id else {
            return Ok(());
        };
        self.disconnect_sent = true;
        let disconnect = disconnect_inner_frame(LogiConnDisconnectFrame {
            status: 0,
            reason: String::new(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &disconnect,
            None,
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn handle_logical(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        account_uid: &str,
        local_key_index: u32,
        peer_key_index: u32,
        keys: &DirectionalD2dKeys,
    ) -> Result<bool, AttemptFailure> {
        if !self.matches_protocol_route(&logical) || logical.local_id == 0 {
            return Err(AttemptFailure::LogicalRouteMismatch);
        }
        let incoming_peer_id =
            u8::try_from(logical.local_id).map_err(|_| AttemptFailure::LogicalRouteMismatch)?;
        self.peer_id.get_or_insert(incoming_peer_id);

        if !logical.encrypt {
            let inner = decode_logi_conn_inner_frame(&logical.data)
                .map_err(|_| AttemptFailure::DecodeLogical)?;
            match inner.frame {
                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                    tracing::info!(
                        svc = %self.service_name,
                        sync_trust = sync_info.trust_level,
                        self_trust = self.trust_level,
                        sync_svc = %sync_info.service_name,
                        dev_key = sync_info.device_key,
                        cred_len = sync_info.encrypted_cred.len(),
                        f8_len = sync_info.field8_unknown.len(),
                        "ClientInitiatedClipboardRoute received SyncInfo from phone"
                    );
                    if sync_info.timeout != LOGICAL_SYNC_TIMEOUT_MS
                        || (sync_info.trust_level != self.trust_level
                            && sync_info.trust_level != 0x10
                            && sync_info.trust_level != 0x20
                            && sync_info.trust_level != 0x30)
                        || !sync_info
                            .uid_feature
                            .as_ref()
                            .is_some_and(|feature| feature.matches_account_uid(account_uid))
                    {
                        return Err(AttemptFailure::LogicalRouteMismatch);
                    }
                    if sync_info.service_name.is_empty()
                        && sync_info.device_key == 0
                        && sync_info.encrypted_cred.is_empty()
                        && sync_info.field8_unknown.is_empty()
                    {
                        self.start_fallback_auth(session)?;
                        return Ok(true);
                    }
                    if (sync_info.device_key != 0
                        && sync_info.device_key != local_key_index
                        && sync_info.device_key != peer_key_index)
                        || supported_logical_service(&sync_info.service_name).is_none()
                    {
                        return Err(AttemptFailure::LogicalRouteMismatch);
                    }
                    if !sync_info.encrypted_cred.is_empty() {
                        let credential = keys
                            .open_inbound(&sync_info.encrypted_cred)
                            .map_err(|_| AttemptFailure::DecodeLogical)?;
                        validate_quick_device_credential(&credential)?;
                    }
                    if let Some(embedded) = decode_sync_info_embedded_frame(&sync_info)
                        .map_err(|_| AttemptFailure::DecodeLogical)?
                    {
                        let Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                            embedded.frame
                        else {
                            return Err(AttemptFailure::UnexpectedLogicalFrame(
                                embedded.frame_type,
                            ));
                        };
                        self.start_fallback_auth(session)?;
                        self.handle_fallback_auth(session, auth)?;
                    } else {
                        self.phase = ClientClipboardRoutePhase::AwaitingResponse;
                    }
                    return Ok(true);
                }
                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                    self.handle_fallback_auth(session, auth)?;
                    return Ok(true);
                }
                Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                    tracing::info!(
                        svc = %self.service_name,
                        logi_conn_id = self.logi_conn_id,
                        status = disc.status,
                        reason = %disc.reason,
                        "ClientInitiatedClipboardRoute received unencrypted Disconnect"
                    );
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        host.mirror_cast
                            .clear_session_for(&self.source_device_id);
                    }
                    return Ok(false);
                }
                _ => {
                    return Err(AttemptFailure::UnexpectedLogicalFrame(inner.frame_type));
                }
            }
        }

        let active_keys = self.active_keys(keys);
        let inner = decode_protocol_logical_frame(&logical, Some(active_keys))
            .map_err(|_| AttemptFailure::DecodeLogical)?;
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Response(response)) => {
                if !matches!(
                    self.phase,
                    ClientClipboardRoutePhase::SyncSent
                        | ClientClipboardRoutePhase::AwaitingResponse
                ) {
                    return Err(AttemptFailure::LogicalRouteMismatch);
                }
                if response.status != 0 {
                    if let Some(host) = crate::runtime::plugins::plugin_host() {
                        host.mirror_cast
                            .clear_session_for(&self.source_device_id);
                    }
                    return Err(AttemptFailure::LogicalOpenRejected(response.status));
                }
                let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
                let ack = response_ack_inner_frame(LogiConnResponseAckFrame {
                    status: 0,
                    private_data: Vec::new(),
                    first_sequence: 0,
                    options: None,
                });
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    peer_id,
                    self.logi_conn_id,
                    &ack,
                    Some(active_keys),
                )
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
                send_protocol_packet(session, &outer)?;
                if self.route_keys.is_some() {
                    if let Ok(req_port_pkt) = self.channel.peer_port_request_protocol() {
                        if let Ok(connected) =
                            crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                peer_id,
                                &req_port_pkt,
                                active_keys,
                            )
                        {
                            if let Ok(tp) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
                            {
                                let _ = session.send_message(&tp);
                            }
                        }
                    }
                }
                self.phase = ClientClipboardRoutePhase::AwaitingChannelOpen;
                Ok(true)
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                tracing::info!(
                    svc = %self.service_name,
                    logi_conn_id = self.logi_conn_id,
                    status = disc.status,
                    reason = %disc.reason,
                    "ClientInitiatedClipboardRoute received encrypted Disconnect"
                );
                if let Some(host) = crate::runtime::plugins::plugin_host() {
                    host.mirror_cast
                        .clear_session_for(&self.source_device_id);
                }
                Ok(false)
            }
            _ => Err(AttemptFailure::UnexpectedLogicalFrame(inner.frame_type)),
        }
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        trans_data_type: u8,
        bytes: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if self.phase != ClientClipboardRoutePhase::AwaitingChannelOpen {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        let active_keys = self.active_keys(keys);
        let (destination, plaintext) = match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, active_keys),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                decode_connected_raw_payload_v2(bytes, active_keys)
            }
            _ => return Err(AttemptFailure::DecodeApplicationPayload),
        }
        .map_err(|_| AttemptFailure::DecodeApplicationPayload)?;
        if destination != self.local_id {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }

        if let Some(sc_payload) = self.shared_channel_payload.clone() {
            tracing::info!(
                dev_id = %self.source_device_id,
                open_len = plaintext.len(),
                open_hex = %hex::encode(&plaintext),
                "shared_channel subroute received channel open payload!"
            );
            let channel = self.channel.clone();
            let peer_ip = self.peer_ip;
            let dev_id = self.source_device_id.clone();
            let svc_name = self.service_name.clone();
            let done = Arc::clone(&self.transfer_done);
            std::thread::Builder::new()
                .name("xiaomi-shared-channel".into())
                .spawn(move || {
                    if let Ok(proto) = crate::continuity::channel_rpc::decode_channel_protocol(&plaintext) {
                        if proto.protocol_type == crate::continuity::channel_rpc::CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                            if let Ok(resp) = crate::continuity::channel_rpc::ResponseOfPeerPort::decode(proto.payload) {
                                if resp.status == 0 && resp.port > 0 && resp.port <= u32::from(u16::MAX) {
                                    let addr = std::net::SocketAddr::new(peer_ip, resp.port as u16);
                                    let user_secret_key = (resp.user_security_key.len() == 32).then(|| {
                                        crate::continuity::channel_rpc::derive_proxy_channel_secret_key(
                                            &channel.user_security_key(),
                                            &resp.user_security_key,
                                        )
                                    });
                                    if let Ok(mut sock) = crate::continuity::wire::kcp::XiaomiKcpSession::connect(addr) {
                                        let _ = sock.send_message(&crate::continuity::channel_rpc::build_negotiation_request(resp.server_channel_id));
                                        if let Ok(neg_reply) = sock.receive_message(std::time::Duration::from_secs(5)) {
                                            if crate::continuity::channel_rpc::parse_negotiation_response(&neg_reply, resp.server_channel_id).is_ok() {
                                                let is_distributed_file_rpc = svc_name == crate::services::remote_file::DISTRIBUTED_FILE_FULL_SERVICE_NAME
                                                    || svc_name.ends_with(":DistributedFile");
                                                let is_distributed_file_data = svc_name == crate::services::remote_file::DISTRIBUTED_FILE_DATA_SERVICE_NAME
                                                    || svc_name.ends_with(":DistributedFileServer");
                                                let is_notify_trans = !is_distributed_file_rpc
                                                    && !is_distributed_file_data
                                                    && sc_payload.starts_with(b"{\"jsonrpc\"");
                                                let is_mirror_cast = svc_name == crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME
                                                    || svc_name.ends_with(":cast")
                                                    || svc_name.ends_with(":car-cast");
                                                let local_dev_id = crate::runtime::plugins::plugin_host()
                                                    .map(|h| h.remote_file.local_device_id())
                                                    .filter(|s| !s.is_empty())
                                                    .unwrap_or_else(|| dev_id.clone());
                                                let has_notify_key = crate::runtime::plugins::plugin_host()
                                                    .is_some_and(|h| h.notify_trans.has_encryption_key(&dev_id));
                                                let sent_initial = if sc_payload.is_empty() || (is_notify_trans && !has_notify_key) {
                                                    true
                                                } else if let Ok(wrapped) = crate::continuity::channel_rpc::wrap_packet_bytes(&sc_payload) {
                                                    if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                        &wrapped,
                                                        &channel.transport_key(),
                                                        crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                    ) {
                                                        for frag in frags {
                                                            let _ = sock.send_message(&frag);
                                                        }
                                                        let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                        true
                                                    } else {
                                                        false
                                                    }
                                                } else {
                                                    false
                                                };
                                                if sent_initial {
                                                    {
                                                        tracing::info!(%dev_id, %addr, is_notify_trans, "Subroute KCP socket ready, entering handler loop...");
                                                        if is_notify_trans {
                                                            let mut sent_sub = has_notify_key;
                                                            let mut sent_ack_and_sub = false;
                                                            let mut installed_enc_num: Option<i32> = None;
                                                            for _ in 0..8 {
                                                                if !sent_sub {
                                                                    for _ in 0..40 {
                                                                        if crate::runtime::plugins::plugin_host()
                                                                            .is_some_and(|h| h.notify_trans.has_encryption_key(&dev_id))
                                                                        {
                                                                            sent_sub = true;
                                                                            let sub_rpc = crate::services::notify_trans::NotifyTransService::build_jsonrpc_subscribe(&local_dev_id);
                                                                            if let Ok(w_sub) = crate::continuity::channel_rpc::wrap_packet_bytes(&sub_rpc) {
                                                                                if let Ok(f_sub) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                    &w_sub,
                                                                                    &channel.transport_key(),
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in f_sub {
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                                                }
                                                                            }
                                                                            break;
                                                                        }
                                                                        std::thread::sleep(std::time::Duration::from_millis(100));
                                                                    }
                                                                    if !sent_sub {
                                                                        break;
                                                                    }
                                                                }
                                                                let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    std::time::Duration::from_secs(4),
                                                                ) else {
                                                                    break;
                                                                };
                                                                let Ok(inner) = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt) else {
                                                                    continue;
                                                                };
                                                                let text = String::from_utf8_lossy(inner);
                                                                tracing::info!(%dev_id, rpc_msg = %text, "NotificationTrans JSON-RPC recv");
                                                                let Ok(val) = serde_json::from_slice::<serde_json::Value>(inner) else {
                                                                    continue;
                                                                };
                                                                if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                                                                    if let Some(req_id) = val.get("id").and_then(|v| v.as_i64()) {
                                                                        let ack_resp = serde_json::to_vec(&serde_json::json!({
                                                                            "jsonrpc": "2.0",
                                                                            "id": req_id,
                                                                            "result": serde_json::Value::Null
                                                                        }))
                                                                        .unwrap_or_default();
                                                                        if let Ok(w_ack) = crate::continuity::channel_rpc::wrap_packet_bytes(&ack_resp) {
                                                                            if let Ok(f_ack) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w_ack,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in f_ack {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                                let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                                            }
                                                                        }
                                                                    }
                                                                    if method.ends_with(".onSuccess") {
                                                                        let param_obj = val.get("params").and_then(|p| {
                                                                            if p.is_array() {
                                                                                p.as_array().and_then(|a| a.first())
                                                                            } else {
                                                                                Some(p)
                                                                            }
                                                                        });
                                                                        if let Some(p) = param_obj {
                                                                            let key_b64 = p.get("encryptionKey").and_then(|v| v.as_str()).unwrap_or("");
                                                                            let enc_num = p.get("encryptionNumber").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                                                                            if let Ok(key) = crate::services::notify_trans::decode_encryption_key(key_b64) {
                                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                                    host.notify_trans.install_peer_encryption_key(&dev_id, key, enc_num);
                                                                                    host.notify_trans.mark_peer_ready(&dev_id);
                                                                                }
                                                                                installed_enc_num = Some(enc_num);
                                                                                tracing::info!(%dev_id, enc_num, "Installed NotificationTrans AES-256-GCM key from phone!");
                                                                            }
                                                                        }
                                                                    } else if method.ends_with(".onResult") {
                                                                        if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                            host.notify_trans.mark_peer_ready(&dev_id);
                                                                        }
                                                                        break;
                                                                    }
                                                                }
                                                                if !sent_ack_and_sub {
                                                                    if let Some(enc_num) = installed_enc_num {
                                                                        sent_ack_and_sub = true;
                                                                        for next_rpc in [
                                                                            crate::services::notify_trans::NotifyTransService::build_jsonrpc_ack_key(&local_dev_id, enc_num),
                                                                            crate::services::notify_trans::NotifyTransService::build_jsonrpc_subscribe(&local_dev_id),
                                                                        ] {
                                                                            if let Ok(w_next) = crate::continuity::channel_rpc::wrap_packet_bytes(&next_rpc) {
                                                                                if let Ok(f_next) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                    &w_next,
                                                                                    &channel.transport_key(),
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in f_next {
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                }
                                                                            }
                                                                        }
                                                                        let _ = sock.wait_send_drained(std::time::Duration::from_secs(3));
                                                                    }
                                                                }
                                                            }
                                                        } else if is_mirror_cast {
                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                host.cast.prepare_for_device(&dev_id);
                                                                host.mirror_cast.set_peer_ip(&dev_id, peer_ip.to_string());
                                                            }
                                                            // Matches Mac LiveScreenConnectionSession.connected(to:):
                                                            // after openMirrorScrren (sent as initial packet), send queryPhoneAuthStatus (ProtoTrust).
                                                            let trust_msg = crate::services::mirror::protocol::MirrorCastMessage::Trust(
                                                                crate::services::mirror::protocol::ProtoTrust::query_phone_auth_status(),
                                                            )
                                                            .encode();
                                                            for init_pkt in [trust_msg] {
                                                                if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&init_pkt) {
                                                                    if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                        &w,
                                                                        &channel.transport_key(),
                                                                        crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                    ) {
                                                                        for frag in frags {
                                                                            let _ = sock.send_message(&frag);
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                            let channel_cipher = crate::continuity::channel_rpc::new_channel_cipher(&channel.transport_key());
                                                            let fallback_cipher = user_secret_key.as_ref().map(crate::continuity::channel_rpc::new_channel_cipher);
                                                            let start_time = std::time::Instant::now();
                                                            let mut last_hb = std::time::Instant::now();
                                                            let mut saw_cast_streaming = false;
                                                            while start_time.elapsed() < std::time::Duration::from_secs(3600) {
                                                                if last_hb.elapsed() >= std::time::Duration::from_secs(2) {
                                                                    last_hb = std::time::Instant::now();
                                                                    let hb = crate::services::mirror::protocol::MirrorCastMessage::Heartbeat.encode();
                                                                    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&hb) {
                                                                        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                            &w,
                                                                            &channel_cipher,
                                                                            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                        ) {
                                                                            for frag in frags {
                                                                                let _ = sock.send_message(&frag);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    let outbound_pkts = host.mirror_cast.drain_outbound_for(&dev_id);
                                                                    if !outbound_pkts.is_empty() {
                                                                        for out_pkt in outbound_pkts {
                                                                            if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&out_pkt) {
                                                                                if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                                    &w,
                                                                                    &channel_cipher,
                                                                                    crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                                ) {
                                                                                    for frag in frags {
                                                                                        let _ = sock.send_message(&frag);
                                                                                    }
                                                                                }
                                                                            }
                                                                        }
                                                                        if sock.pending_send_segments() > crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK {
                                                                            let _ = sock.wait_send_below(
                                                                                crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK,
                                                                                std::time::Duration::from_millis(10),
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_cipher(
                                                                    &mut sock,
                                                                    &channel_cipher,
                                                                    fallback_cipher.as_ref(),
                                                                    std::time::Duration::from_millis(2),
                                                                ) {
                                                                    let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                        .unwrap_or(&pkt);
                                                                    tracing::debug!(
                                                                        %dev_id,
                                                                        inner_len = inner.len(),
                                                                        first_byte = inner.first().copied().unwrap_or(255),
                                                                        "com.xiaomi.mirror:cast received business packet from phone"
                                                                    );
                                                                    let replies = crate::runtime::plugins::dispatch_plugin_payload(
                                                                        "cast",
                                                                        &dev_id,
                                                                        inner,
                                                                    );
                                                                    for reply in replies {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&reply) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                                                                &w,
                                                                                &channel_cipher,
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    let st = host.cast.current_state_for(&dev_id);
                                                                    if matches!(
                                                                        st,
                                                                        crate::services::mirror::session::CastSessionState::Streaming
                                                                    ) {
                                                                        saw_cast_streaming = true;
                                                                    }
                                                                    if host.cast.is_stop_requested_for(&dev_id)
                                                                        || (saw_cast_streaming
                                                                            && matches!(
                                                                                st,
                                                                                crate::services::mirror::session::CastSessionState::Terminated
                                                                                    | crate::services::mirror::session::CastSessionState::Idle
                                                                            ))
                                                                    {
                                                                        break;
                                                                    }
                                                                }
                                                            }
                                                        } else if is_distributed_file_rpc {
                                                            // 等待 DistributedFileServer 数据通道完成 onChannelCreateSuccess 注册后再发送 bootstrap RPC
                                                            std::thread::sleep(std::time::Duration::from_millis(450));
                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                host.remote_file.register_peer(&dev_id, "", &peer_ip.to_string());
                                                                for boot_pkt in host.remote_file.build_session_bootstrap_rpcs() {
                                                                    if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&boot_pkt) {
                                                                        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                            &w,
                                                                            &channel.transport_key(),
                                                                            crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                        ) {
                                                                            for frag in frags {
                                                                                let _ = sock.send_message(&frag);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                let _ = sock.wait_send_drained(std::time::Duration::from_secs(2));
                                                            }
                                                            let start_time = std::time::Instant::now();
                                                            while start_time.elapsed() < std::time::Duration::from_secs(600) {
                                                                if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                    for out_rpc in host.remote_file.drain_outbound_rpc(&dev_id) {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&out_rpc) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_millis(50));
                                                                }
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_fallback(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    user_secret_key.as_ref(),
                                                                    std::time::Duration::from_millis(120),
                                                                ) {
                                                                    let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                        .unwrap_or(&pkt);
                                                                    let replies = crate::runtime::plugins::dispatch_plugin_payload(
                                                                        "DistributedFile",
                                                                        &dev_id,
                                                                        inner,
                                                                    );
                                                                    for reply in replies {
                                                                        if let Ok(w) = crate::continuity::channel_rpc::wrap_packet_bytes(&reply) {
                                                                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments(
                                                                                &w,
                                                                                &channel.transport_key(),
                                                                                crate::continuity::channel_rpc::CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                                                                            ) {
                                                                                for frag in frags {
                                                                                    let _ = sock.send_message(&frag);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                    let _ = sock.wait_send_drained(std::time::Duration::from_millis(200));
                                                                }
                                                            }
                                                        } else if is_distributed_file_data {
                                                            let start_time = std::time::Instant::now();
                                                            while start_time.elapsed() < std::time::Duration::from_secs(600) {
                                                                if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_fallback(
                                                                    &mut sock,
                                                                    &channel.transport_key(),
                                                                    user_secret_key.as_ref(),
                                                                    std::time::Duration::from_millis(200),
                                                                ) {
                                                                    if let Ok(meta) = crate::continuity::channel_rpc::parse_distributed_file_packet_metadata(&pkt) {
                                                                        let _ = crate::continuity::channel_rpc::send_encrypted_packet(
                                                                            &mut sock,
                                                                            &channel.transport_key(),
                                                                            &crate::continuity::channel_rpc::wrap_file_stream_state(meta.packet_id, 2, 0xffff),
                                                                        );
                                                                        if let Ok(file_bytes) = crate::continuity::channel_rpc::receive_distributed_file_stream(
                                                                            &mut sock,
                                                                            &channel.transport_key(),
                                                                            meta.packet_id,
                                                                            meta.content_len,
                                                                        ) {
                                                                            let tag_or_type = if !meta.tag.is_empty() {
                                                                                meta.tag.as_str()
                                                                            } else {
                                                                                meta.content_type.as_str()
                                                                            };
                                                                            tracing::info!(
                                                                                %dev_id,
                                                                                tag = %tag_or_type,
                                                                                bytes = file_bytes.len(),
                                                                                "DistributedFileServer received file stream!"
                                                                            );
                                                                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                                host.remote_file.handle_data_channel_packet(
                                                                                    &dev_id,
                                                                                    tag_or_type,
                                                                                    &file_bytes,
                                                                                );
                                                                            }
                                                                        }
                                                                    } else {
                                                                        let inner = crate::continuity::channel_rpc::unwrap_packet_bytes(&pkt)
                                                                            .unwrap_or(&pkt);
                                                                        if let Some(host) = crate::runtime::plugins::plugin_host() {
                                                                            host.remote_file.handle_data_channel_packet(
                                                                                &dev_id,
                                                                                "",
                                                                                inner,
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        } else {
                                                            if let Ok(reply_pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet(
                                                                &mut sock,
                                                                &channel.transport_key(),
                                                                std::time::Duration::from_secs(5),
                                                            ) {
                                                                if let Ok(inner) = crate::continuity::channel_rpc::unwrap_packet_bytes(&reply_pkt) {
                                                                    tracing::info!(
                                                                        %dev_id,
                                                                        reply_len = inner.len(),
                                                                        reply_utf8 = %String::from_utf8_lossy(inner),
                                                                        "Received subroute response from phone!"
                                                                    );
                                                                    record_shared_channel_ringfind_response(inner);
                                                                }
                                                            }

                                                            if let Ok(notify_pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet(
                                                                &mut sock,
                                                                &channel.transport_key(),
                                                                std::time::Duration::from_millis(800),
                                                            ) {
                                                                if let Ok(inner) = crate::continuity::channel_rpc::unwrap_packet_bytes(&notify_pkt) {
                                                                    tracing::info!(
                                                                        %dev_id,
                                                                        notify_len = inner.len(),
                                                                        notify_utf8 = %String::from_utf8_lossy(inner),
                                                                        "Received subroute second packet from phone!"
                                                                    );
                                                                    record_shared_channel_ringfind_response(inner);
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    done.store(true, Ordering::Release);
                })
                .ok();
            self.phase = ClientClipboardRoutePhase::ChannelOpenConsumed;
            return Ok(());
        }
        crate::continuity::session::shared_routes::spawn_reverse_clipboard_receiver(
            "xiaomi-clipboard-receiver",
            self.channel.clone(),
            self.peer_ip,
            plaintext,
            self.target.clone(),
            self.data_dir.clone(),
            self.source_device_id.clone(),
            self.source_device_name.clone(),
            self.source_device_type.clone(),
            Arc::clone(&self.transfer_done),
        )
        .map_err(|_| AttemptFailure::DecodeLogical)?;
        self.phase = ClientClipboardRoutePhase::ChannelOpenConsumed;
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::decode_shared_channel_ringfind_response;
    use crate::services::ringfind::{
        packet::{method, ring_state, RingFindPacket},
        service::RingFindShareChannelImpl,
    };

    /// Confirms a KCP shared-channel error response reaches UI state and clears ringing.
    #[test]
    fn kcp_ringfind_error_response_updates_peer_status() {
        let implementation = RingFindShareChannelImpl::default();
        implementation.record_peer_response(method::START_RING, ring_state::RINGING);
        assert!(implementation.is_ringing());

        let response = RingFindPacket::Response {
            method: method::START_RING,
            status: ring_state::NOT_SUPPORT,
        }
        .encode();
        let wrapped = crate::services::shared_channel::protocol::wrap_caller_payload(
            crate::services::shared_channel::protocol::CALLER_RINGFIND_RESPONSE,
            &response,
        );
        let (method, status) = decode_shared_channel_ringfind_response(&wrapped).expect("response");
        implementation.record_peer_response(method, status);

        assert_eq!(
            implementation.latest_peer_status(),
            Some((1, ring_state::NOT_SUPPORT))
        );
        assert!(!implementation.is_ringing());
    }
}
