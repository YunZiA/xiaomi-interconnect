use super::*;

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
        let channel = ChannelRpcClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), None)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let request = crate::continuity::session::clipboard_subroute::ClipboardSubroute::request(
            &channel,
            MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
            SAME_ACCOUNT_TRUST_LEVEL,
            false,
        );
        let logi_conn_id = random_nonzero_u32();
        let outer = crate::continuity::session::shared_routes::encode_client_subroute_open(
            local_id,
            logi_conn_id,
            peer_key_index,
            account_uid,
            local_device_info,
            request,
            keys,
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)?;
        Ok(Self {
            state: crate::continuity::session::clipboard_subroute::ClipboardSubroute::new(
                local_id,
                logi_conn_id,
                channel,
                fallback_handshake,
                random_nonzero_u32(),
                target,
                peer_ip,
                data_dir,
                source_device_id,
                source_device_name,
                source_device_type,
                String::from(MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE),
                SAME_ACCOUNT_TRUST_LEVEL,
                None,
            ),
            identity: identity.clone(),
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
        let channel = ChannelRpcClient::new();
        let fallback_handshake =
            SameAccountClientHandshake::new(identity.clone(), Vec::new(), trusted_peer)
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let svc = svc_override.to_string();
        let trust = trust_override;
        let request = crate::continuity::session::clipboard_subroute::ClipboardSubroute::request(
            &channel, &svc, trust, true,
        );
        let logi_conn_id = random_nonzero_u32();
        let outer = crate::continuity::session::shared_routes::encode_client_subroute_open(
            local_id,
            logi_conn_id,
            peer_key_index,
            account_uid,
            local_device_info,
            request,
            keys,
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)?;
        Ok(Self {
            state: crate::continuity::session::clipboard_subroute::ClipboardSubroute::new(
                local_id,
                logi_conn_id,
                channel,
                fallback_handshake,
                random_nonzero_u32(),
                ClipboardFetchTarget::Text {
                    sequence_id: 250,
                    item_id: 0,
                    mime_code: 0,
                },
                peer_ip,
                data_dir,
                source_device_id,
                source_device_name,
                source_device_type,
                svc,
                trust,
                Some(payload),
            ),
            identity: identity.clone(),
        })
    }

    pub(super) fn send_fallback_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
    ) -> Result<(), AttemptFailure> {
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let outer = self
            .state
            .encode_fallback_auth(peer_id, payload)
            .map_err(|_| AttemptFailure::SendAuthPayload)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn send_channel_request(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let outer = self
            .state
            .encode_channel_request(peer_id, keys)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn start_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> Result<(), AttemptFailure> {
        let Some(payload) = self
            .state
            .start_fallback()
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?
        else {
            return Ok(());
        };
        self.send_fallback_auth_payload(session, &payload)
    }

    pub(super) fn handle_fallback_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
    ) -> Result<(), AttemptFailure> {
        use crate::continuity::session::clipboard_subroute::FallbackAuthError;
        self.state
            .accept_fallback_key_index(auth.key_index)
            .map_err(|err| match err {
                FallbackAuthError::NotStarted => AttemptFailure::LogicalRouteMismatch,
                FallbackAuthError::ChangedKeyIndex => AttemptFailure::PeerKeyIndexChanged,
            })?;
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
            self.fallback_handshake.complete_after_auth().map_err(|_| {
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

    pub(super) fn send_disconnect(
        &mut self,
        session: &mut XiaomiKcpSession,
    ) -> Result<(), AttemptFailure> {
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
        bindings: &SessionBindings,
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
                        || !crate::continuity::session::shared_routes::is_accepted_subroute_trust_level(
                            sync_info.trust_level,
                            self.trust_level,
                        )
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
                    self.last_reject_status = Some(disc.status);
                    self.last_disconnect_reason = disc.reason;
                    bindings.route_disconnected(&self.service_name, &self.source_device_id);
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
                    tracing::warn!(
                        svc = %self.service_name,
                        logi_conn_id = self.logi_conn_id,
                        status = response.status,
                        desc = %response.description,
                        "出站会话子路由被对端拒绝 (Response)"
                    );
                    self.last_reject_status = Some(response.status);
                    self.last_disconnect_reason = response.description;
                    bindings.route_disconnected(&self.service_name, &self.source_device_id);
                    return Err(AttemptFailure::LogicalOpenRejected(response.status));
                }
                let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
                let ack = crate::continuity::netbus::routes::accepted_response_ack();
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
                self.last_reject_status = Some(disc.status);
                self.last_disconnect_reason = disc.reason;
                bindings.route_disconnected(&self.service_name, &self.source_device_id);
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
        bindings: &SessionBindings,
    ) -> Result<(), AttemptFailure> {
        use crate::continuity::session::clipboard_subroute::ChannelOpenError;
        let plaintext = self
            .state
            .decode_channel_open(trans_data_type, bytes, keys)
            .map_err(|err| match err {
                ChannelOpenError::WrongRoute => AttemptFailure::ApplicationRouteMismatch,
                ChannelOpenError::Decode(_) => AttemptFailure::DecodeApplicationPayload,
            })?;
        self.state
            .consume_channel_open(
                plaintext,
                "xiaomi-shared-channel",
                "出站子路由",
                "xiaomi-clipboard-receiver",
                bindings,
            )
            .map_err(|_| AttemptFailure::DecodeLogical)
    }
}
