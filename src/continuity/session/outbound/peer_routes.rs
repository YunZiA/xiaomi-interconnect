use super::*;
use crate::continuity::session::lan_preference::try_request_mishare_lan_fallback;

fn load_fallback_d2d_records(
    data_dir: &Path,
    target_peer_key_index: u32,
) -> Vec<(u32, u32, DirectionalD2dKeys)> {
    let paths = BootstrapPaths::for_data_dir(data_dir);
    crate::continuity::auth::d2d_store::D2dKeyStore::load_fallback_records(
        &paths.d2d_keys,
        target_peer_key_index,
    )
}

fn load_fallback_d2d_keys(data_dir: &Path) -> Vec<DirectionalD2dKeys> {
    load_fallback_d2d_records(data_dir, 0)
        .into_iter()
        .map(|(_, _, k)| k)
        .collect()
}

fn persist_handshake_auth_key(
    data_dir: &Path,
    identity: &DeviceIdentity,
    handshake: &SameAccountServerHandshake,
    local_key_index: u32,
    peer_key_index: u32,
    session_key: [u8; 32],
) {
    if local_key_index == 0 || peer_key_index == 0 {
        return;
    }
    let peer = handshake.peer().cloned().or_else(|| {
        let resolved = handshake.auth_resolved_peer()?;
        Some(VerifiedXiaomiPeer {
            subject: resolved.subject().ok()?,
            public_key: resolved.public_key_bytes().ok()?,
        })
    });
    let Some(peer) = peer else {
        return;
    };
    if let Err(err) = persist_outbound_device_auth(
        data_dir,
        identity,
        &peer,
        local_key_index,
        peer_key_index,
        session_key,
    ) {
        tracing::warn!(
            ?err,
            local_key_index,
            peer_key_index,
            "Failed to persist subroute Auth D2D key"
        );
    } else {
        tracing::info!(
            local_key_index,
            peer_key_index,
            peer_did = %peer.subject.did,
            "Persisted subroute Auth-stage D2D key for quick-connect reuse"
        );
    }
}

impl PeerInitiatedMessageCenterRoute {
    /// 已认证 Request 中的业务服务名，用于插件分发。
    fn peer_service_name(&self) -> &str {
        if matches!(
            self.service,
            SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase
        ) {
            &self.service_name
        } else {
            ""
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept_initial_sync(
        session: &mut XiaomiKcpSession,
        logical: &LogiConnFrame,
        data_dir: &Path,
        account_uid: &str,
        local_key_index: u32,
        _peer_key_index: Option<u32>,
        local_id: u8,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
        keys: &DirectionalD2dKeys,
        identity: &DeviceIdentity,
        peer_candidates: &[TrustedPeerCredential],
        business_peer: Option<crate::continuity::netbus::peer::PeerIdentity>,
        business_account: Option<String>,
    ) -> Result<Option<Self>, AttemptFailure> {
        if logical.local_id == 0 || logical.logi_conn_id == 0 {
            return Ok(None);
        }
        let inner = match decode_protocol_logical_frame(logical, Some(keys)) {
            Ok(inner) => inner,
            Err(_) => match decode_protocol_logical_frame(logical, None) {
                Ok(inner) => inner,
                Err(_) => return Ok(None),
            },
        };
        let peer_id =
            u8::try_from(logical.local_id).map_err(|_| AttemptFailure::LogicalRouteMismatch)?;
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                let Some(sync_service) = supported_logical_service(&sync_info.service_name) else {
                    return Ok(None);
                };
                if !sync_info
                    .uid_feature
                    .as_ref()
                    .is_some_and(|feature| feature.matches_account_uid(account_uid))
                {
                    return Ok(None);
                }
                let mut has_embedded_request = false;
                let mut channel_server = None;
                let mut matched_fallback_keys: Option<DirectionalD2dKeys> = None;
                let mut matched_local_key_index: Option<u32> = None;
                let fallback_records = load_fallback_d2d_records(data_dir, sync_info.device_key);
                let mut decrypted_field8 = keys.open_inbound(&sync_info.field8_unknown).ok();
                if decrypted_field8.is_none() && !sync_info.field8_unknown.is_empty() {
                    for (l_idx, _p_idx, cand) in &fallback_records {
                        if let Ok(pt) = cand.open_inbound(&sync_info.field8_unknown) {
                            decrypted_field8 = Some(pt);
                            matched_fallback_keys = Some(cand.clone());
                            if *l_idx != 0 {
                                matched_local_key_index = Some(*l_idx);
                            }
                            break;
                        }
                    }
                }
                let mut cred_verified_with_keys = false;
                if !sync_info.encrypted_cred.is_empty() {
                    if keys.open_inbound(&sync_info.encrypted_cred).is_ok() {
                        cred_verified_with_keys = true;
                        if matched_local_key_index.is_none() && sync_info.device_key != 0 {
                            for (l_idx, p_idx, cand) in &fallback_records {
                                if *p_idx == sync_info.device_key
                                    && *l_idx != 0
                                    && cand.open_inbound(&sync_info.encrypted_cred).is_ok()
                                {
                                    matched_local_key_index = Some(*l_idx);
                                    break;
                                }
                            }
                        }
                    } else if matched_fallback_keys.is_none() {
                        for (l_idx, _p_idx, cand) in &fallback_records {
                            if cand.open_inbound(&sync_info.encrypted_cred).is_ok() {
                                matched_fallback_keys = Some(cand.clone());
                                if *l_idx != 0 {
                                    matched_local_key_index = Some(*l_idx);
                                }
                                break;
                            }
                        }
                    }
                }
                let auth_local_key_index = random_nonzero_u32();
                let mut embedded_auth_reply: Option<(u32, Vec<u8>)> = None;
                let mut server_handshake: Option<SameAccountServerHandshake> = None;
                let mut embedded_upgrade = None;
                let mut embedded_conn_type = 0_u32;
                let (service, service_name, phase) = if let Some(request_plaintext) =
                    decrypted_field8
                {
                    if let Ok((request, req_upgrade)) =
                        decode_authenticated_request_with_upgrade(&request_plaintext)
                    {
                        if let Some(service) = supported_logical_service(&request.service_name) {
                            has_embedded_request = true;
                            embedded_upgrade = req_upgrade;
                            embedded_conn_type = request.request_conn_type;
                            if service != SupportedLogicalService::MessageCenter
                                && !request.private_data.is_empty()
                            {
                                channel_server =
                                    ChannelRpcServer::from_connection_private_data_for_service(
                                        &request.private_data,
                                        matches!(
                                            service,
                                            SupportedLogicalService::MiShare
                                                | SupportedLogicalService::CrossFileShare
                                        ),
                                    )
                                    .ok();
                            }
                            let needs_p2p = embedded_conn_type == 32
                                || embedded_upgrade
                                    .as_ref()
                                    .is_some_and(|u| u.server_query.is_some());
                            let is_mishare = matches!(
                                service,
                                SupportedLogicalService::MiShare
                                    | SupportedLogicalService::CrossFileShare
                            );
                            // 只有真的会回 upgrade 帧时才等 ResponseAck：不回帧时手机不会发 ack。
                            let upgrading = needs_p2p
                                && bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                                    is_mishare,
                                    crate::continuity::transport::p2p::session_peer_on_lan(session),
                                );
                            let phase = if request.further_confirm || upgrading {
                                PeerInitiatedRoutePhase::AwaitingResponseAck
                            } else {
                                PeerInitiatedRoutePhase::Connected
                            };
                            (service, request.service_name, phase)
                        } else {
                            (
                                sync_service,
                                sync_info.service_name.clone(),
                                PeerInitiatedRoutePhase::Connected,
                            )
                        }
                    } else {
                        (
                            sync_service,
                            sync_info.service_name.clone(),
                            PeerInitiatedRoutePhase::Connected,
                        )
                    }
                } else {
                    if let Ok(inner_emb) = decode_logi_conn_inner_frame(&sync_info.field8_unknown) {
                        if let Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                            inner_emb.frame
                        {
                            if let Ok(mut hs) = SameAccountServerHandshake::with_peer_candidates(
                                identity.clone(),
                                Vec::new(),
                                None,
                                peer_candidates.to_vec(),
                            ) {
                                if let Ok(reply) = hs.handle_client_payload(&auth.data) {
                                    if let Some(sk) = hs
                                        .session_key()
                                        .or_else(|| hs.auth_session_key())
                                        .or_else(|| hs.d2d_key())
                                    {
                                        persist_handshake_auth_key(
                                            data_dir,
                                            identity,
                                            &hs,
                                            auth_local_key_index,
                                            auth.key_index,
                                            *sk,
                                        );
                                        matched_fallback_keys =
                                            Some(DirectionalD2dKeys::from_shared_session_key(*sk));
                                    }
                                    embedded_auth_reply = Some((auth_local_key_index, reply));
                                    server_handshake = Some(hs);
                                }
                            }
                        }
                    }
                    (
                        sync_service,
                        sync_info.service_name.clone(),
                        PeerInitiatedRoutePhase::Connected,
                    )
                };
                tracing::info!(
                    logi_conn_id = logical.logi_conn_id,
                    %service_name,
                    device_key = sync_info.device_key,
                    trust_level = sync_info.trust_level,
                    cred_len = sync_info.encrypted_cred.len(),
                    field8_len = sync_info.field8_unknown.len(),
                    has_embedded_request,
                    used_fallback_key = matched_fallback_keys.is_some(),
                    has_embedded_auth = embedded_auth_reply.is_some(),
                    "Accepted peer-initiated logical SyncInfo on outbound KCP session"
                );
                // 能在这个 KCP 会话上建立逻辑路由，说明对端就在同一局域网：记一笔，
                // 让设备信息不再声明 Wi-Fi P2P（手机就不会来问升级）。
                if crate::continuity::transport::p2p::session_peer_on_lan(session) {
                    bindings.p2p.policy.note_lan_peer_visible();
                }

                let mut route = Self {
                    state: crate::continuity::session::peer_subroute::PeerSubroute {
                        data_dir: data_dir.to_path_buf(),
                        local_id,
                        peer_id,
                        logi_conn_id: logical.logi_conn_id,
                        service,
                        service_name: service_name.clone(),
                        phase,
                        opened_at: Instant::now(),
                        channel_server,
                        channel_server_opened: false,
                        identity: identity.clone(),
                        peer_candidates: peer_candidates.to_vec(),
                        auth_local_key_index,
                        server_handshake,
                        derived_keys: matched_fallback_keys,
                        business_peer: business_peer.clone(),
                        business_account: business_account.clone(),
                    },
                };
                let effective_keys = route.derived_keys.clone().unwrap_or_else(|| keys.clone());
                let has_valid_quick_key =
                    has_embedded_request || cred_verified_with_keys || route.derived_keys.is_some();
                if (sync_info.device_key == 0 && sync_info.encrypted_cred.is_empty())
                    || !has_valid_quick_key
                {
                    let reciprocal = crate::continuity::session::shared_routes::encode_auth_reciprocal_sync_info(
                        route.local_id,
                        route.peer_id,
                        route.logi_conn_id,
                        account_uid,
                        &service_name,
                    )
                    .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
                    send_protocol_packet(session, &reciprocal)?;
                } else {
                    let reply_key_index = matched_local_key_index.unwrap_or(local_key_index);
                    route.send_reciprocal_sync(
                        session,
                        account_uid,
                        &service_name,
                        reply_key_index,
                        sync_info.timeout,
                        sync_info.trust_level,
                        local_device_info,
                        &effective_keys,
                        logical.encrypt,
                    )?;
                }
                if let Some((auth_key_idx, auth_reply)) = embedded_auth_reply {
                    let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                        key_index: if auth_key_idx != 0 {
                            auth_key_idx
                        } else {
                            route.auth_local_key_index
                        },
                        data: auth_reply,
                    });
                    let outer = encode_protocol_miconnect_frame(
                        route.local_id,
                        route.peer_id,
                        route.logi_conn_id,
                        &inner,
                        None,
                    )
                    .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
                    send_protocol_packet(session, &outer)?;
                }
                if has_embedded_request {
                    if try_request_mishare_lan_fallback(
                        session,
                        &route.service_name,
                        embedded_conn_type,
                        local_device_info,
                        (route.local_id, route.peer_id, route.logi_conn_id),
                        &effective_keys,
                        bindings.p2p.policy.p2p_preference(),
                    )
                    .map_err(|_| AttemptFailure::SendLogicalOpen)?
                    {
                        return Ok(None);
                    }
                    let needs_p2p = embedded_conn_type == 32
                        || embedded_upgrade
                            .as_ref()
                            .is_some_and(|u| u.server_query.is_some());
                    let is_mishare = matches!(
                        route.service,
                        SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                    );
                    let upgrade_reply =
                        bindings.p2p.policy.p2p_query_response_for_service(
                            is_mishare,
                            needs_p2p,
                            embedded_upgrade
                                .as_ref()
                                .and_then(|u| u.server_query.as_ref()),
                            &local_device_info.ip,
                            crate::continuity::transport::p2p::session_peer_on_lan(session),
                        );
                    route.send_accept_response_with_upgrade(
                        session,
                        &effective_keys,
                        upgrade_reply,
                    )?;
                    if route.is_connected()
                        && route.service == SupportedLogicalService::MessageCenter
                    {
                        route.send_initial_networking(
                            session,
                            local_device_info,
                            &effective_keys,
                        )?;
                    }
                    if route.is_connected() && route.channel_server.is_some() {
                        route.send_clipboard_channel_open(
                            session,
                            bindings,
                            &effective_keys,
                        )?;
                    }
                }
                Ok(Some(route))
            }
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                if validate_message_center_request(&request).is_err() {
                    return Ok(None);
                }
                if try_request_mishare_lan_fallback(
                    session,
                    &request.service_name,
                    request.request_conn_type,
                    local_device_info,
                    (local_id, peer_id, logical.logi_conn_id),
                    keys,
                    bindings.p2p.policy.p2p_preference(),
                )
                .map_err(|_| AttemptFailure::SendLogicalOpen)?
                {
                    return Ok(None);
                }
                let Some(service) = supported_logical_service(&request.service_name) else {
                    return Ok(None);
                };
                let mut channel_server = None;
                if service != SupportedLogicalService::MessageCenter
                    && !request.private_data.is_empty()
                {
                    channel_server = ChannelRpcServer::from_connection_private_data_for_service(
                        &request.private_data,
                        matches!(
                            service,
                            SupportedLogicalService::MiShare
                                | SupportedLogicalService::CrossFileShare
                        ),
                    )
                    .ok();
                }
                let phase = if request.further_confirm {
                    PeerInitiatedRoutePhase::AwaitingResponseAck
                } else {
                    PeerInitiatedRoutePhase::Connected
                };
                let mut route = Self {
                    state: crate::continuity::session::peer_subroute::PeerSubroute {
                        data_dir: data_dir.to_path_buf(),
                        local_id,
                        peer_id,
                        logi_conn_id: logical.logi_conn_id,
                        service,
                        service_name: request.service_name,
                        phase,
                        opened_at: Instant::now(),
                        channel_server,
                        channel_server_opened: false,
                        identity: identity.clone(),
                        peer_candidates: peer_candidates.to_vec(),
                        auth_local_key_index: random_nonzero_u32(),
                        server_handshake: None,
                        derived_keys: None,
                        business_peer,
                        business_account,
                    },
                };
                route.send_accept_response(session, keys)?;
                if route.is_connected() && route.service == SupportedLogicalService::MessageCenter {
                    route.send_initial_networking(session, local_device_info, keys)?;
                }
                if route.is_connected() && route.channel_server.is_some() {
                    route.send_clipboard_channel_open(session, bindings, keys)?;
                }
                Ok(Some(route))
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_reciprocal_sync(
        &self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        peer_service: &str,
        local_key_index: u32,
        timeout: u32,
        trust_level: u32,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
        encrypt_frame: bool,
    ) -> Result<(), AttemptFailure> {
        let local_credential = local_device_info
            .trusted_group
            .as_ref()
            .ok_or(AttemptFailure::EncodeLogicalOpen)?
            .encode_to_vec();
        validate_quick_device_credential(&local_credential)?;
        let encrypted_cred = keys
            .seal_outbound(&local_credential)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let uid_feature = UidFeatureInfo::for_account_uid(account_uid)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let inner = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: if timeout != 0 {
                timeout
            } else {
                LOGICAL_SYNC_TIMEOUT_MS
            },
            trust_level: if trust_level != 0 {
                trust_level
            } else {
                SAME_ACCOUNT_TRUST_LEVEL
            },
            device_key: local_key_index,
            service_name: peer_service.to_owned(),
            uid_feature: Some(uid_feature),
            encrypted_cred,
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        });
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            &inner,
            encrypt_frame.then_some(keys),
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn send_accept_response(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        self.send_accept_response_with_upgrade(session, keys, None)
    }

    pub(super) fn send_accept_response_with_upgrade(
        &self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
        upgrade: Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
    ) -> Result<(), AttemptFailure> {
        let effective_keys = self.derived_keys.as_ref().unwrap_or(keys);
        let mut response = response_inner_frame(LogiConnResponseFrame {
            status: 0,
            private_data: Vec::new(),
            field3_enabled: true,
            tunnel_capacity: None,
            description: String::new(),
        });
        response.upgrade = upgrade;
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            self.peer_id,
            self.logi_conn_id,
            &response,
            Some(effective_keys),
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        send_protocol_packet(session, &outer)
    }

    pub(super) fn send_initial_networking(
        &self,
        session: &mut XiaomiKcpSession,
        local_device_info: &TrustedDeviceInfoFrame,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let route = self.as_connected_route();
        if let Ok(offline) = build_device_offline_notify(local_device_info) {
            let _ = route.send_connected_module(session, PayloadModule::Networking, &offline, keys);
        }
        let device = build_device_info_sync(local_device_info.clone())
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        route.send_connected_module(session, PayloadModule::Networking, &device, keys)?;
        route.send_connected_module(
            session,
            PayloadModule::Networking,
            &build_adv_key_sync(),
            keys,
        )
    }

    pub(super) fn send_clipboard_channel_open(
        &mut self,
        session: &mut XiaomiKcpSession,
        bindings: &SessionBindings,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if self.channel_server_opened {
            return Ok(());
        }
        if self.channel_server.is_none() {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        self.state
            .open_channel(session, keys, bindings)
            .map_err(|_| AttemptFailure::SendApplicationPayload)
    }

    /// P2P 建链失败后，复用原路由把剪贴板通道重新开放在 WLAN 上。
    pub(super) fn poll_failed_p2p_upgrade(
        &mut self,
        session: &mut XiaomiKcpSession,
        bindings: &SessionBindings,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if self.state.reclaim_failed_upgrade(bindings) {
            self.send_clipboard_channel_open(session, bindings, keys)?;
        }
        Ok(())
    }

    pub(super) fn send_connected_raw(
        &self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        plaintext: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        self.state
            .send_connected(session, trans_data_type, plaintext, keys)
            .map_err(|_| AttemptFailure::SendApplicationPayload)
    }

    pub(super) fn handle_logical(
        &mut self,
        session: &mut XiaomiKcpSession,
        logical: LogiConnFrame,
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
        keys: &DirectionalD2dKeys,
    ) -> Result<bool, AttemptFailure> {
        if !self.matches_route(&logical) {
            return Err(AttemptFailure::LogicalRouteMismatch);
        }
        if logical.local_id != 0 && self.peer_id != logical.local_id as u8 {
            self.peer_id = logical.local_id as u8;
        }
        let inner = if logical.encrypt {
            let mut candidate_keys: Vec<DirectionalD2dKeys> = Vec::new();
            if let Some(dk) = self.derived_keys.as_ref() {
                candidate_keys.push(dk.clone());
            }
            candidate_keys.push(keys.clone());
            if let Some(hs) = self.server_handshake.as_ref() {
                for sk in [hs.session_key(), hs.auth_session_key(), hs.d2d_key()]
                    .into_iter()
                    .flatten()
                {
                    candidate_keys.push(DirectionalD2dKeys::from_shared_session_key(*sk));
                }
            }
            candidate_keys.extend(load_fallback_d2d_keys(&self.data_dir));
            let mut matched_keys: Option<DirectionalD2dKeys> = None;
            let mut decoded_inner = None;
            for cand in &candidate_keys {
                if let Ok(inner) = decode_protocol_logical_frame(&logical, Some(cand)) {
                    matched_keys = Some(cand.clone());
                    decoded_inner = Some(inner);
                    break;
                }
            }
            if let Some(mk) = matched_keys {
                self.derived_keys = Some(mk);
            }
            decoded_inner.ok_or(AttemptFailure::DecodeLogical)?
        } else {
            decode_protocol_logical_frame(&logical, None)
                .map_err(|_| AttemptFailure::DecodeLogical)?
        };
        let effective_keys = self.derived_keys.clone().unwrap_or_else(|| keys.clone());
        tracing::info!(
            logi_conn_id = self.logi_conn_id,
            frame_type = inner.frame_type,
            has_upgrade = inner.upgrade.is_some(),
            encrypted = logical.encrypt,
            "Outbound KCP peer route received logical protocol frame"
        );
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(request)) => {
                if let Some(hs) = self.server_handshake.as_mut() {
                    let _ = hs.complete_after_auth();
                }
                validate_message_center_request(&request)?;
                if try_request_mishare_lan_fallback(
                    session,
                    &request.service_name,
                    request.request_conn_type,
                    local_device_info,
                    (self.local_id, self.peer_id, self.logi_conn_id),
                    &effective_keys,
                    bindings.p2p.policy.p2p_preference(),
                )
                .map_err(|_| AttemptFailure::SendLogicalOpen)?
                {
                    return Ok(false);
                }
                let service = supported_logical_service(&request.service_name)
                    .ok_or(AttemptFailure::LogicalRouteMismatch)?;
                self.service = service;
                self.service_name = request.service_name.clone();
                if service != SupportedLogicalService::MessageCenter
                    && !request.private_data.is_empty()
                {
                    self.channel_server =
                        ChannelRpcServer::from_connection_private_data_for_service(
                            &request.private_data,
                            matches!(
                                service,
                                SupportedLogicalService::MiShare
                                    | SupportedLogicalService::CrossFileShare
                            ),
                        )
                        .ok();
                    self.channel_server_opened = false;
                }
                let needs_p2p = request.request_conn_type == 32
                    || inner
                        .upgrade
                        .as_ref()
                        .is_some_and(|u| u.server_query.is_some());
                if needs_p2p {
                    // 记录手机这次到底问了什么：字段组合决定它是否接受“不升级”。
                    if let Some(query) =
                        inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref())
                    {
                        let pair = query.p2p_role_pair.as_ref();
                        let client_config = query.client_config.as_ref();
                        tracing::info!(
                            logi_conn_id = self.logi_conn_id,
                            request_conn_type = request.request_conn_type,
                            role_select_type = query.role_select_type,
                            can_be_client = query.can_be_client,
                            can_be_server = ?query.can_be_server,
                            medium = client_config.map(|c| c.medium_type).unwrap_or(0),
                            frequency = client_config.map(|c| c.frequency).unwrap_or(0),
                            band_or_cap = client_config.map(|c| format!("{:#x}", c.band_or_cap)).unwrap_or_default(),
                            pair_count = pair.map(|p| p.role_pairs.len()).unwrap_or(0),
                            pair_medium = pair.map(|p| p.medium_type).unwrap_or(0),
                            "Phone requested a Wi-Fi Direct upgrade"
                        );
                        if let Some(pair) = pair.and_then(|p| p.role_pairs.first()) {
                            tracing::info!(
                                logi_conn_id = self.logi_conn_id,
                                role_pair_type = pair.role_pair_type,
                                priority = pair.priority,
                                can_be_client = pair.can_be_client,
                                can_be_server = pair.can_be_server,
                                client_network_card_type = pair.client_network_card_type,
                                client_link_trans_mode = pair.client_link_trans_mode,
                                server_network_card_type = pair.server_network_card_type,
                                server_link_trans_mode = pair.server_link_trans_mode,
                                "Phone P2P role pair"
                            );
                        }
                    }
                }
                // 只有准备升级时才携带 upgrade，不能用 ServerQuery/ACK 代替明确的回退响应。
                // 原生互传的严格同网回退已在前面处理；其余请求按服务和平台能力决定，
                // 电脑模式互传即使同网也保留 P2P，剪贴板等业务可继续使用 WLAN。
                let is_mishare = matches!(
                    self.service,
                    SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                );
                let upgrade_reply =
                    bindings.p2p.policy.p2p_query_response_for_service(
                        is_mishare,
                        needs_p2p,
                        inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                        &local_device_info.ip,
                        crate::continuity::transport::p2p::session_peer_on_lan(session),
                    );
                let upgrading = upgrade_reply.is_some();
                self.send_accept_response_with_upgrade(session, &effective_keys, upgrade_reply)?;
                self.phase = if request.further_confirm || upgrading {
                    PeerInitiatedRoutePhase::AwaitingResponseAck
                } else {
                    PeerInitiatedRoutePhase::Connected
                };
                if self.is_connected() && self.service == SupportedLogicalService::MessageCenter {
                    self.send_initial_networking(session, local_device_info, &effective_keys)?;
                }
                if self.is_connected() && self.channel_server.is_some() {
                    self.send_clipboard_channel_open(
                        session,
                        bindings,
                        &effective_keys,
                    )?;
                }
                return Ok(true);
            }
            Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                tracing::info!(
                    logi_conn_id = self.logi_conn_id,
                    status = disc.status,
                    reason = %disc.reason,
                    "Outbound KCP peer route received Disconnect frame"
                );
                return Ok(false);
            }
            Some(logi_conn_inner_frame::Frame::ResponseAck(ack)) => {
                if ack.status != 0 {
                    return Err(AttemptFailure::LogicalOpenRejected(ack.status));
                }
                if let Some(ref upgrade) = inner.upgrade {
                    if let Some(ref avail) = upgrade.server_available {
                        tracing::info!(
                            logi_conn_id = self.logi_conn_id,
                            "Received P2P ServerAvailable in ResponseAck on outbound peer route; connecting to phone P2P GO"
                        );
                        crate::continuity::transport::p2p::spawn_p2p_client_upgrade_worker(
                            self.data_dir.clone(),
                            avail.clone(),
                            self.local_id,
                            self.peer_id,
                            self.logi_conn_id,
                            bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                                matches!(
                                    self.service,
                                    SupportedLogicalService::MiShare
                                        | SupportedLogicalService::CrossFileShare
                                ),
                                crate::continuity::transport::p2p::session_peer_on_lan(session),
                            ),
                            local_device_info.device_id_short.clone(),
                            self.identity.did.clone(),
                            local_device_info.device_name.clone(),
                            self.identity.uid.clone(),
                            effective_keys.clone(),
                            self.business_peer.as_ref().map(|peer| crate::continuity::transport::p2p::P2pHandoffKey::wlan(peer, self.logi_conn_id)),
                            Some(self.service_name.clone()),
                            self.business_peer.clone(),
                            self.business_account.clone(),
                            self.channel_server.take(),
                            bindings,
                        );
                        self.channel_server_opened = true;
                        self.phase = PeerInitiatedRoutePhase::Connected;
                        return Ok(true);
                    }
                }
                self.phase = PeerInitiatedRoutePhase::Connected;
                if self.service == SupportedLogicalService::MessageCenter {
                    self.send_initial_networking(session, local_device_info, &effective_keys)?;
                } else if self.channel_server.is_some() {
                    self.send_clipboard_channel_open(
                        session,
                        bindings,
                        &effective_keys,
                    )?;
                }
                return Ok(true);
            }
            _ => {}
        }
        if let Some(ref upgrade) = inner.upgrade {
            tracing::info!(
                logi_conn_id = self.logi_conn_id,
                frame_type = upgrade.frame_type,
                has_available = upgrade.server_available.is_some(),
                has_query = upgrade.server_query.is_some(),
                has_intro = upgrade.client_introduction.is_some(),
                "Received LOGICAL_CONN_UPGRADE on outbound KCP peer route"
            );
            if let Some(ref avail) = upgrade.server_available {
                crate::continuity::transport::p2p::spawn_p2p_client_upgrade_worker(
                    self.data_dir.clone(),
                    avail.clone(),
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    bindings.p2p.policy.p2p_upgrade_allowed_for_service(
                        matches!(
                            self.service,
                            SupportedLogicalService::MiShare
                                | SupportedLogicalService::CrossFileShare
                        ),
                        crate::continuity::transport::p2p::session_peer_on_lan(session),
                    ),
                    local_device_info.device_id_short.clone(),
                    self.identity.did.clone(),
                    local_device_info.device_name.clone(),
                    self.identity.uid.clone(),
                    effective_keys.clone(),
                    self.business_peer.as_ref().map(|peer| crate::continuity::transport::p2p::P2pHandoffKey::wlan(peer, self.logi_conn_id)),
                    Some(self.service_name.clone()),
                    self.business_peer.clone(),
                    self.business_account.clone(),
                    self.channel_server.take(),
                    bindings,
                );
                self.channel_server_opened = true;
                self.phase = PeerInitiatedRoutePhase::Connected;
                return Ok(true);
            }
            if upgrade.server_query.is_some() {
                let is_mishare = matches!(
                    self.service,
                    SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
                );
                let reply = bindings.p2p.policy.p2p_query_response_for_service(
                    is_mishare,
                    true,
                    upgrade.server_query.as_ref(),
                    &local_device_info.ip,
                    crate::continuity::transport::p2p::session_peer_on_lan(session),
                );
                let Some(reply) = reply else {
                    // 不升级时不回任何 upgrade 帧：手机把任何 upgrade 帧都当成“正在接入”，
                    // 回拒绝要多等 9.2 s，连 ack 一起回 15.0 s。若仍待 ResponseAck，保留等待态。
                    if self.phase != PeerInitiatedRoutePhase::AwaitingResponseAck {
                        self.phase = PeerInitiatedRoutePhase::Connected;
                    }
                    return Ok(true);
                };
                let reply_inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(reply);
                let outer = encode_protocol_miconnect_frame(
                    self.local_id,
                    self.peer_id,
                    self.logi_conn_id,
                    &reply_inner,
                    Some(&effective_keys),
                )
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
                send_protocol_packet(session, &outer)?;
                self.phase = PeerInitiatedRoutePhase::AwaitingResponseAck;
                return Ok(true);
            }
            let ack = crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                frame_type: 4,
                server_available: None,
                server_query: None,
                client_introduction: None,
                client_introduction_ack: Some(
                    crate::continuity::wire::netbus_frame::LogiConnClientIntroductionAckFrame {
                        device_id: self.identity.did.clone(),
                    },
                ),
            };
            let ack_inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(ack);
            let outer = encode_protocol_miconnect_frame(
                self.local_id,
                self.peer_id,
                self.logi_conn_id,
                &ack_inner,
                Some(&effective_keys),
            )
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
            send_protocol_packet(session, &outer)?;
            self.phase = PeerInitiatedRoutePhase::Connected;
            if self.channel_server.is_some() {
                self.send_clipboard_channel_open(session, bindings, &effective_keys)?;
            }
            return Ok(true);
        }
        match inner.frame {
            Some(logi_conn_inner_frame::Frame::Request(_))
            | Some(logi_conn_inner_frame::Frame::ResponseAck(_)) => Ok(true),
            Some(logi_conn_inner_frame::Frame::Disconnect(_)) => Ok(false),
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                let handshake = match self.state.server_handshake.as_mut() {
                    Some(existing) => existing,
                    None => {
                        let created = SameAccountServerHandshake::with_peer_candidates(
                            self.state.identity.clone(),
                            Vec::new(),
                            None,
                            self.state.peer_candidates.clone(),
                        )
                        .map_err(|_| AttemptFailure::DecodeLogical)?;
                        self.state.server_handshake.insert(created)
                    }
                };
                let response = handshake
                    .handle_client_payload(&auth.data)
                    .map_err(|_| AttemptFailure::DecodeLogical)?;
                let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                    key_index: self.state.auth_local_key_index,
                    data: response,
                });
                let outer = encode_protocol_miconnect_frame(
                    self.state.local_id,
                    self.state.peer_id,
                    self.state.logi_conn_id,
                    &inner,
                    Some(keys),
                )
                .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
                send_protocol_packet(session, &outer)?;
                if let Some(session_key) = handshake
                    .session_key()
                    .or_else(|| handshake.d2d_key())
                    .or_else(|| handshake.auth_session_key())
                {
                    persist_handshake_auth_key(
                        &self.state.data_dir,
                        &self.state.identity,
                        handshake,
                        self.state.auth_local_key_index,
                        auth.key_index,
                        *session_key,
                    );
                    self.state.derived_keys =
                        Some(DirectionalD2dKeys::from_shared_session_key(*session_key));
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_connected_payload(
        &mut self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        bytes: &[u8],
        local_adv_key: &[u8; ADV_KEY_LEN],
        local_device_info: &TrustedDeviceInfoFrame,
        bindings: &SessionBindings,
        expected_clipboard_sha256: Option<&[u8; 32]>,
        post_auth: &mut PostAuthState,
        peer_display: &mut RealtimePeerDisplayInfo,
        authenticated_peer: Option<&VerifiedXiaomiPeer>,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if !self.is_connected() {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        let effective_keys = self.derived_keys.clone().unwrap_or_else(|| keys.clone());
        if self.service != SupportedLogicalService::MessageCenter {
            let decode_with = |cand: &DirectionalD2dKeys| match trans_data_type {
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, cand),
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => decode_connected_raw_payload_v2(bytes, cand)
                    .or_else(|_| decode_connected_payload_v2(bytes, cand)),
                _ => Err(anyhow::anyhow!("unsupported transport type")),
            };
            let mut decoded = decode_with(&effective_keys).ok();
            if decoded.is_none() {
                if let Ok(res) = decode_with(keys) {
                    self.derived_keys = Some(keys.clone());
                    decoded = Some(res);
                } else {
                    for cand in load_fallback_d2d_keys(&self.data_dir) {
                        if let Ok(res) = decode_with(&cand) {
                            self.derived_keys = Some(cand);
                            decoded = Some(res);
                            break;
                        }
                    }
                }
            }
            let (_dest, plaintext) = decoded.ok_or(AttemptFailure::DecodeApplicationPayload)?;
            let effective_keys = self.derived_keys.clone().unwrap_or_else(|| keys.clone());
            let is_mishare = matches!(
                self.service,
                SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare
            );
            if let Ok(Some(new_server)) =
                ChannelRpcServer::from_channel_protocol_request(&plaintext, is_mishare)
            {
                if self
                    .channel_server
                    .as_ref()
                    .is_none_or(|existing| !existing.matches_socket_request(&new_server))
                {
                    self.channel_server = Some(new_server);
                }
                self.channel_server_opened = false;
                self.send_clipboard_channel_open(session, bindings, &effective_keys)?;
                return Ok(());
            }
            let (payload_to_handle, is_proxy_external_data) = if let Some(inner_pt) = self
                .channel_server
                .as_ref()
                .and_then(|s| s.decode_external_data(&plaintext))
            {
                (inner_pt, true)
            } else {
                (plaintext, false)
            };
            if bindings.inline_business.contains(self.peer_service_name()) {
                let proxy_only = self.service == SupportedLogicalService::UniversalClipboard;
                if proxy_only && !is_proxy_external_data {
                    return Ok(());
                }
                let authenticated_account = self.business_account.as_deref().filter(|account| *account == self.identity.uid);
                if let Some(resp_packet) =
                    bindings.inline_business.dispatch(
                        crate::continuity::session::inline_business::InlineRouteContext {
                            service_name: self.peer_service_name(),
                            peer: self.business_peer.as_ref(),
                            authenticated_account,
                            channel_id: self.logi_conn_id,
                            medium: interconnect_core::sdk::MediumKind::Wlan,
                        },
                        &payload_to_handle,
                        || crate::continuity::session::confirmation_liveness::route_alive(
                            session, &effective_keys, self.local_id, self.logi_conn_id, &bindings.p2p.stop,
                        ),
                    )
                {
                    if is_proxy_external_data {
                        if let Some(server) = self.channel_server.as_ref() {
                            if let Ok(packets) = server.encode_external_data_packets(&resp_packet) {
                                for pkt in packets {
                                    self.send_connected_raw(
                                        session,
                                        trans_data_type,
                                        &pkt,
                                        &effective_keys,
                                    )?;
                                }
                                return Ok(());
                            }
                        }
                    }
                    if proxy_only {
                        return Ok(());
                    }
                    self.send_connected_raw(
                        session,
                        trans_data_type,
                        &resp_packet,
                        &effective_keys,
                    )?;
                }
                return Ok(());
            }
            if self.service == SupportedLogicalService::UniversalClipboard {
                return Ok(());
            }
            if matches!(
                self.service,
                SupportedLogicalService::Plugin | SupportedLogicalService::DistDatabase
            ) {
                let Some(peer_key) = authenticated_peer
                    .and_then(|peer| {
                        crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                            peer_display.device_id.as_deref(),
                            &peer.subject.did,
                            session.peer_addr().ok(),
                        )
                    })
                    .map(|identity| identity.short_id.to_string())
                else {
                    return Err(AttemptFailure::ApplicationRouteMismatch);
                };
                if let Ok(addr) = session.peer_addr() {
                    bindings.dispatch.observe_endpoint(&peer_key, &addr.ip().to_string());
                }
                for reply in bindings.dispatch.dispatch(
                    self.peer_service_name(),
                    &peer_key,
                    &payload_to_handle,
                ) {
                    if is_proxy_external_data {
                        if let Some(server) = self.channel_server.as_ref() {
                            if let Ok(packets) = server.encode_external_data_packets(&reply) {
                                for pkt in packets {
                                    self.send_connected_raw(
                                        session,
                                        trans_data_type,
                                        &pkt,
                                        &effective_keys,
                                    )?;
                                }
                                continue;
                            }
                        }
                    }
                    self.send_connected_raw(session, trans_data_type, &reply, &effective_keys)?;
                }
                return Ok(());
            }
            return Ok(());
        }
        self.as_connected_route().handle_connected_payload(
            session,
            trans_data_type,
            bytes,
            local_adv_key,
            local_device_info,
            expected_clipboard_sha256,
            post_auth,
            peer_display,
            authenticated_peer,
            &effective_keys,
            bindings,
        )
    }

    pub(super) fn as_connected_route(&self) -> MessageCenterRoute {
        MessageCenterRoute {
            local_id: self.local_id,
            peer_id: Some(self.peer_id),
            logi_conn_id: self.logi_conn_id,
            phase: MessageCenterRoutePhase::Connected,
            response_private_data_len: 0,
        }
    }
}
