#![allow(unused_imports)]
use super::*;

pub(super) fn send_protocol_packet(
    session: &mut XiaomiKcpSession,
    outer: &[u8],
) -> Result<(), AttemptFailure> {
    let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, outer)
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
    session
        .send_message(&packet)
        .map_err(|_| AttemptFailure::SendLogicalOpen)
}

pub(super) fn linux_master_message_center_request() -> LogiConnRequestFrame {
    LogiConnRequestFrame {
        further_confirm: false,
        service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
        // Native ConnectionClassic::StartConnect leaves this empty for a
        // master. Sending ConfirmInfo(0, 0) advertises a generic slave instead.
        private_data: Vec::new(),
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        request_conn_type: WIFI_LAN_MEDIUM_GROUP,
        field7_enabled: true,
        options: Vec::new(),
    }
}

pub(super) fn validate_message_center_request(request: &LogiConnRequestFrame) -> Result<(), AttemptFailure> {
    let service = supported_logical_service(&request.service_name)
        .ok_or(AttemptFailure::LogicalRouteMismatch)?;

    match service {
        SupportedLogicalService::MessageCenter => {
            if request.trust_level != SAME_ACCOUNT_TRUST_LEVEL
                || request.timeout != LOGICAL_SYNC_TIMEOUT_MS
                || request.request_conn_type != WIFI_LAN_MEDIUM_GROUP
                || !request.field7_enabled
                || !request.options.is_empty()
                || request.further_confirm
            {
                return Err(AttemptFailure::LogicalRouteMismatch);
            }
            if !request.private_data.is_empty() {
                let confirm = ConfirmInfoFrame::decode(request.private_data.as_slice())
                    .map_err(|_| AttemptFailure::DecodeLogical)?;
                if confirm.encode_to_vec() != request.private_data
                    || confirm != ConfirmInfoFrame::generic_local_slave()
                {
                    return Err(AttemptFailure::LogicalRouteMismatch);
                }
            }
        }
        SupportedLogicalService::UniversalClipboard
        | SupportedLogicalService::DistDatabase
        | SupportedLogicalService::MiShare
        | SupportedLogicalService::CrossFileShare
        | SupportedLogicalService::Plugin => {}
    }
    Ok(())
}

pub(super) fn supported_logical_service(service_name: &str) -> Option<SupportedLogicalService> {
    let bare = service_name.rsplit(':').next().unwrap_or(service_name);
    if matches!(
        bare,
        "shared_channel"
            | "deviceprofile"
            | "ringfind"
            | "miMessenger"
            | "miHandoff"
            | "notifi_trans"
            | "NotificationTrans"
            | "aiAction"
    ) {
        return Some(SupportedLogicalService::Plugin);
    }
    if bare == "DistDatabaseService" || service_name.contains("DistDatabaseService") {
        return Some(SupportedLogicalService::DistDatabase);
    }
    if service_name.contains("universalClipboard") {
        return Some(SupportedLogicalService::UniversalClipboard);
    }
    if service_name.contains("CrossFileShare") {
        return Some(SupportedLogicalService::CrossFileShare);
    }
    if service_name.contains("miLyraShare")
        || service_name.contains("milyraShare")
        || service_name.contains("miShare")
        || service_name.contains("mishare")
        || service_name.contains("ExpressChannel")
        || service_name.contains("miOneHopShare")
        || service_name.contains("pcmanager")
        || service_name.contains("Transfer")
        || service_name.contains("Share")
        || service_name.contains("00270525")
        || service_name.contains("00370E2E")
    {
        return Some(SupportedLogicalService::MiShare);
    }
    if service_name.contains("DistDatabaseService") {
        return Some(SupportedLogicalService::DistDatabase);
    }
    match service_name {
        MESSAGE_CENTER_SYNC_SERVICE => Some(SupportedLogicalService::MessageCenter),
        UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE | MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE => {
            Some(SupportedLogicalService::UniversalClipboard)
        }
        _ => None,
    }
}

pub(super) fn validate_quick_device_credential(bytes: &[u8]) -> Result<(), AttemptFailure> {
    if sync_frame::validate_credential_feature_bytes(bytes).is_ok() {
        return Ok(());
    }
    let credential =
        TrustedGroupInfoFrame::decode(bytes).map_err(|_| AttemptFailure::DecodeLogical)?;
    if credential.trusted_types & SAME_ACCOUNT_TRUSTED_TYPE == 0
        || credential.same_account_credential.is_empty()
    {
        return Err(AttemptFailure::LogicalRouteMismatch);
    }
    if sync_frame::validate_credential_feature_bytes(&credential.same_account_credential).is_err()
        && credential.encode_to_vec() != bytes
    {
        return Err(AttemptFailure::LogicalRouteMismatch);
    }
    Ok(())
}

pub(super) fn persist_outbound_device_auth(
    data_dir: &Path,
    identity: &DeviceIdentity,
    peer: &VerifiedXiaomiPeer,
    local_key_index: u32,
    peer_key_index: u32,
    shared_session_key: [u8; 32],
) -> anyhow::Result<()> {
    let paths = BootstrapPaths::for_data_dir(data_dir);
    let mut trusted_peers = TrustedPeerStore::load(&paths.trusted_peers, identity)
        .context("load Xiaomi trusted-peer store")?;
    trusted_peers
        .record_account_pair(peer)
        .context("persist authenticated Xiaomi peer")?;
    let mut d2d_store = D2dKeyStore::load(&paths.d2d_keys, identity, &trusted_peers)
        .context("load Xiaomi D2D key store")?;
    d2d_store
        .record_device_auth(
            peer,
            local_key_index,
            peer_key_index,
            shared_session_key,
            &trusted_peers,
        )
        .context("persist authenticated Xiaomi D2D session key")?;
    Ok(())
}

pub(super) fn persist_outbound_adv_key(
    data_dir: &Path,
    identity: &DeviceIdentity,
    peer: &VerifiedXiaomiPeer,
    remote_adv_key: [u8; ADV_KEY_LEN],
) -> anyhow::Result<()> {
    let paths = BootstrapPaths::for_data_dir(data_dir);
    let mut adv_store = AdvKeyStore::load_or_create(&paths.adv_keys, identity)
        .context("load Xiaomi adv-key store")?;
    adv_store
        .record_authenticated_remote(peer, remote_adv_key)
        .context("persist authenticated Xiaomi remote adv-key")?;
    Ok(())
}

pub(super) fn decode_authenticated_request(bytes: &[u8]) -> Result<LogiConnRequestFrame, AttemptFailure> {
    let (req, _) = decode_authenticated_request_with_upgrade(bytes)?;
    Ok(req)
}

pub(super) fn decode_authenticated_request_with_upgrade(
    bytes: &[u8],
) -> Result<
    (
        LogiConnRequestFrame,
        Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
    ),
    AttemptFailure,
> {
    if let Ok(inner) = decode_logi_conn_inner_frame(bytes) {
        let Some(logi_conn_inner_frame::Frame::Request(request)) = inner.frame else {
            return Err(AttemptFailure::DecodeLogical);
        };
        validate_message_center_request(&request)?;
        return Ok((request, inner.upgrade));
    }

    let request = LogiConnRequestFrame::decode(bytes).map_err(|_| AttemptFailure::DecodeLogical)?;
    validate_message_center_request(&request)?;
    Ok((request, None))
}

pub(super) fn connected_payload_destination(trans_data_type: u8, bytes: &[u8]) -> Result<u8, AttemptFailure> {
    match trans_data_type {
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_phys_reuse_payload(bytes)
            .map(|(destination, _)| destination)
            .map_err(|_| AttemptFailure::DecodeApplicationPayload),
        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => decode_phys_reuse_payload_v2(bytes)
            .map(|(destination, _, _)| destination)
            .map_err(|_| AttemptFailure::DecodeApplicationPayload),
        _ => Err(AttemptFailure::DecodeApplicationPayload),
    }
}

pub(super) fn next_peer_route_local_id(
    bootstrap: &LogicalClientState,
    routes: &[PeerInitiatedMessageCenterRoute],
    client_routes: &[ClientInitiatedClipboardRoute],
) -> u8 {
    loop {
        let candidate = random_nonzero_u8();
        if candidate != bootstrap.local_id
            && routes.iter().all(|route| route.local_id != candidate)
            && client_routes
                .iter()
                .all(|route| route.local_id != candidate)
        {
            return candidate;
        }
    }
}

pub(super) fn dispatch_protocol_payload(
    session: &mut XiaomiKcpSession,
    bytes: &[u8],
    account_uid: &str,
    identity: &DeviceIdentity,
    bootstrap: &mut LogicalClientState,
    message_center: &mut Option<MessageCenterRoute>,
    peer_routes: &mut Vec<PeerInitiatedMessageCenterRoute>,
    client_clipboard_routes: &mut Vec<ClientInitiatedClipboardRoute>,
    local_device_info: &TrustedDeviceInfoFrame,
    outbound_clipboards: &OutboundClipboardHistory,
) -> Result<(), AttemptFailure> {
    let outer = decode_miconnect_frame(bytes).map_err(|_| AttemptFailure::DecodeLogical)?;
    let logical_frames = outer
        .frame_v0
        .ok_or(AttemptFailure::DecodeLogical)?
        .logi_conn_frames;
    for logical in logical_frames {
        if let Some(route) = message_center.as_mut() {
            if route.matches_route(&logical) {
                let keys = bootstrap
                    .keys
                    .as_ref()
                    .ok_or(AttemptFailure::DecodeLogical)?;
                route.handle_logical(logical, keys)?;
                continue;
            }
        }
        if message_center.is_none() && logical.logi_conn_id == bootstrap.logi_conn_id {
            bootstrap.handle_logical(session, logical, account_uid)?;
            continue;
        }
        if let Some(index) = client_clipboard_routes
            .iter()
            .position(|route| route.matches_protocol_route(&logical))
        {
            let keys = bootstrap
                .keys
                .as_ref()
                .ok_or(AttemptFailure::DecodeLogical)?;
            let peer_key_index = bootstrap
                .peer_key_index
                .ok_or(AttemptFailure::DecodeLogical)?;
            let keep = client_clipboard_routes[index].handle_logical(
                session,
                logical,
                account_uid,
                bootstrap.local_key_index,
                peer_key_index,
                keys,
            );
            match keep {
                Ok(false) => {
                    tracing::info!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        "ClientInitiatedClipboardRoute closed cleanly by peer"
                    );
                    client_clipboard_routes.remove(index);
                }
                Ok(true) => {
                    tracing::info!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        phase = ?client_clipboard_routes[index].phase,
                        "ClientInitiatedClipboardRoute advanced"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        ?err,
                        "ClientInitiatedClipboardRoute handle_logical failed"
                    );
                    client_clipboard_routes.remove(index);
                    emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                }
            }
            continue;
        }
        if let Some(index) = peer_routes
            .iter()
            .position(|route| route.matches_route(&logical))
        {
            let keys = bootstrap
                .keys
                .as_ref()
                .ok_or(AttemptFailure::DecodeLogical)?;
            match peer_routes[index].handle_logical(
                session,
                logical,
                local_device_info,
                outbound_clipboards,
                keys,
            ) {
                Ok(false) => {
                    peer_routes.remove(index);
                }
                Ok(true) => {}
                Err(err) => {
                    tracing::warn!(?err, "Peer-initiated subroute handle_logical failed; removing subroute without dropping KCP session");
                    peer_routes.remove(index);
                }
            }
            continue;
        }
        if bootstrap.is_complete() {
            let keys = bootstrap
                .keys
                .as_ref()
                .ok_or(AttemptFailure::DecodeLogical)?;
            let local_id =
                next_peer_route_local_id(bootstrap, peer_routes, client_clipboard_routes);
            let peer_candidates = bootstrap
                .handshake
                .peer()
                .map(TrustedPeerCredential::from_verified)
                .into_iter()
                .collect::<Vec<_>>();
            match PeerInitiatedMessageCenterRoute::accept_initial_sync(
                session,
                &logical,
                account_uid,
                bootstrap.local_key_index,
                bootstrap.peer_key_index,
                local_id,
                local_device_info,
                outbound_clipboards,
                keys,
                identity,
                &peer_candidates,
            ) {
                Ok(Some(route)) => peer_routes.push(route),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(?err, "Peer-initiated subroute accept_initial_sync failed; ignoring subroute");
                }
            }
            // Xiaomi multiplexes unrelated business services over the same
            // physical connection. An unknown route must not tear down the
            // authenticated universal-clipboard route.
            continue;
        }
        continue;
    }
    Ok(())
}

