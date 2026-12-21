#![allow(unused_imports)]
use super::*;

impl LogicalClientState {
    pub(super) fn new(
        identity: &DeviceIdentity,
        trusted_peer: Option<crate::continuity::auth::trusted_auth::TrustedPeerCredential>,
    ) -> Result<Self, AttemptFailure> {
        let handshake = SameAccountClientHandshake::new(identity.clone(), Vec::new(), trusted_peer)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
        // Start is called by `initial_private_data`, after the route ids exist.
        if handshake.phase() != SameAccountClientPhase::NotStarted {
            return Err(AttemptFailure::EncodeBootstrap);
        }
        Ok(Self {
            local_id: random_nonzero_u8(),
            peer_id: None,
            logi_conn_id: random_nonzero_u32(),
            local_key_index: random_nonzero_u32(),
            peer_key_index: None,
            handshake,
            keys: None,
            shared_session_key: None,
            auth_frames: 0,
            client_auth_payloads: 0,
        })
    }

    pub(super) fn initial_private_data(&mut self, account_uid: &str) -> Result<Vec<u8>, AttemptFailure> {
        let client_notify = self
            .handshake
            .start()
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
        self.client_auth_payloads = self.client_auth_payloads.saturating_add(1);
        let embedded_auth =
            encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: self.local_key_index,
                data: client_notify,
            }))
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
        let uid_feature = UidFeatureInfo::for_account_uid(account_uid)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
        let sync_info =
            encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: LOGICAL_SYNC_TIMEOUT_MS,
                trust_level: SAME_ACCOUNT_TRUST_LEVEL,
                device_key: 0,
                service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
                uid_feature: Some(uid_feature),
                encrypted_cred: Vec::new(),
                field7_unknown: 0,
                field8_unknown: embedded_auth,
            }))
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
        build_miconnect_logical_frame(self.local_id, 0, self.logi_conn_id, false, &sync_info)
            .map_err(|_| AttemptFailure::EncodeBootstrap)
    }

    pub(super) fn handle_logical(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        account_uid: &str,
    ) -> Result<(), AttemptFailure> {
        let incoming_peer_id =
            u8::try_from(logical.local_id).map_err(|_| AttemptFailure::LogicalRouteMismatch)?;
        if incoming_peer_id == 0
            || logical.logi_conn_id != self.logi_conn_id
            || (logical.remote_id != 0 && logical.remote_id != u32::from(self.local_id))
            || logical.encrypt
        {
            return Err(AttemptFailure::LogicalRouteMismatch);
        }
        match self.peer_id {
            Some(peer_id) if peer_id != incoming_peer_id => {
                return Err(AttemptFailure::LogicalRouteMismatch)
            }
            None => self.peer_id = Some(incoming_peer_id),
            Some(_) => {}
        }

        let inner = decode_logi_conn_inner_frame(&logical.data)
            .map_err(|_| AttemptFailure::DecodeLogical)?;
        let raw_inner_type = inner.frame_type;
        let inner_type = LogiConnInnerType::try_from(raw_inner_type)
            .map_err(|_| AttemptFailure::UnexpectedLogicalFrame(raw_inner_type))?;
        match (inner_type, inner.frame) {
            (
                LogiConnInnerType::AuthHandshake,
                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)),
            ) => self.handle_auth(session, auth),
            (
                LogiConnInnerType::SyncInfo,
                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)),
            ) => {
                if !sync_info
                    .uid_feature
                    .as_ref()
                    .is_some_and(|feature| feature.matches_account_uid(account_uid))
                {
                    return Err(AttemptFailure::PeerSyncAccountMismatch);
                }
                if let Some(embedded) = decode_sync_info_embedded_frame(&sync_info)
                    .map_err(|_| AttemptFailure::DecodeLogical)?
                {
                    let auth = match embedded.frame {
                        Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => auth,
                        _ => {
                            return Err(AttemptFailure::UnexpectedLogicalFrame(embedded.frame_type))
                        }
                    };
                    self.handle_auth(session, auth)?;
                }
                // HyperOS may first return a UID-feature-only reciprocal
                // SyncInfo, then send ServerNotify as a standalone protocol
                // frame. Both forms are valid on this route.
                Ok(())
            }
            (LogiConnInnerType::Disconnect, _) if self.is_complete() => Ok(()),
            (LogiConnInnerType::Disconnect, _) => {
                Err(AttemptFailure::UnexpectedLogicalFrame(raw_inner_type))
            }
            _ => Err(AttemptFailure::UnexpectedLogicalFrame(raw_inner_type)),
        }
    }

    pub(super) fn handle_auth(
        &mut self,
        session: &mut XiaomiKcpSession,
        auth: AuthHandshakeFrame,
    ) -> Result<(), AttemptFailure> {
        self.auth_frames = self.auth_frames.saturating_add(1);
        let post_auth = matches!(
            self.handshake.phase(),
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        );
        if auth.key_index != 0 {
            match self.peer_key_index {
                Some(key_index) if key_index != auth.key_index && !post_auth => {
                    return Err(AttemptFailure::PeerKeyIndexChanged)
                }
                _ => self.peer_key_index = Some(auth.key_index),
            }
        }

        if let Some(code) = handshake_alert(&auth.data) {
            return Err(AttemptFailure::HandshakeAlert(code));
        }
        let phase = self.handshake.phase();
        let next = self
            .handshake
            .handle_server_payload(&auth.data)
            .map_err(|error| {
                AttemptFailure::HandshakeValidationFailed(phase, classify_handshake_error(&error))
            })?;
        if let Some(payload) = next {
            self.send_auth_payload(session, &payload)?;
            self.client_auth_payloads = self.client_auth_payloads.saturating_add(1);
        }
        if self.handshake.phase() == SameAccountClientPhase::Complete && self.keys.is_none() {
            let session_key =
                *self
                    .handshake
                    .session_key()
                    .ok_or(AttemptFailure::HandshakeValidationFailed(
                        SameAccountClientPhase::Complete,
                        HandshakeFailureKind::Other,
                    ))?;
            self.keys = Some(DirectionalD2dKeys::from_shared_session_key(session_key));
            self.shared_session_key = Some(session_key);
        }
        Ok(())
    }

    pub(super) fn send_auth_payload(
        &self,
        session: &mut XiaomiKcpSession,
        handshake_payload: &[u8],
    ) -> Result<(), AttemptFailure> {
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.local_key_index,
            data: handshake_payload.to_vec(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &inner,
            None,
        )
        .map_err(|_| AttemptFailure::SendAuthPayload)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
            .map_err(|_| AttemptFailure::SendAuthPayload)?;
        session
            .send_message(&packet)
            .map_err(|_| AttemptFailure::SendAuthPayload)
    }

    pub(super) fn is_complete(&self) -> bool {
        self.handshake.phase() == SameAccountClientPhase::Complete && self.keys.is_some()
    }
}

