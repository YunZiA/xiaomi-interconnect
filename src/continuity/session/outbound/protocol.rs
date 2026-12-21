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
    interconnect_core::sdk::protocol::session::shared_routes::master_message_center_request()
}

pub(super) fn validate_message_center_request(
    request: &LogiConnRequestFrame,
) -> Result<(), AttemptFailure> {
    use crate::continuity::session::route_validation::{validate_request, RouteValidationError};
    validate_request(request, true).map_err(|err| match err {
        RouteValidationError::Decode => AttemptFailure::DecodeLogical,
        RouteValidationError::Mismatch => AttemptFailure::LogicalRouteMismatch,
    })
}

pub(super) use crate::continuity::netbus::service::supported_logical_service;

pub(super) fn validate_quick_device_credential(bytes: &[u8]) -> Result<(), AttemptFailure> {
    use crate::continuity::session::route_validation::{
        validate_quick_credential, RouteValidationError,
    };
    validate_quick_credential(bytes, true).map_err(|err| match err {
        RouteValidationError::Decode => AttemptFailure::DecodeLogical,
        RouteValidationError::Mismatch => AttemptFailure::LogicalRouteMismatch,
    })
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

pub(super) fn decode_authenticated_request_with_upgrade(
    bytes: &[u8],
) -> Result<
    (
        LogiConnRequestFrame,
        Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame>,
    ),
    AttemptFailure,
> {
    let (request, upgrade) = crate::continuity::session::route_validation::decode_request(bytes)
        .map_err(|_| AttemptFailure::DecodeLogical)?;
    validate_message_center_request(&request)?;
    Ok((request, upgrade))
}

pub(super) fn connected_payload_destination(
    trans_data_type: u8,
    bytes: &[u8],
) -> Result<u8, AttemptFailure> {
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
    data_dir: &Path,
    account_uid: &str,
    identity: &DeviceIdentity,
    bootstrap: &mut LogicalClientState,
    message_center: &mut Option<MessageCenterRoute>,
    peer_routes: &mut Vec<PeerInitiatedMessageCenterRoute>,
    client_clipboard_routes: &mut Vec<ClientInitiatedClipboardRoute>,
    route_orchestrator: &mut Box<dyn crate::continuity::session::route_orchestration::RouteOrchestrator>,
    local_device_info: &TrustedDeviceInfoFrame,
    bindings: &SessionBindings,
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
            let prev_phase = client_clipboard_routes[index].phase;
            let svc = client_clipboard_routes[index].service_name.clone();
            let trust_level = client_clipboard_routes[index].trust_level;
            let source_dev_id = client_clipboard_routes[index].source_device_id.clone();
            let keep = client_clipboard_routes[index].handle_logical(
                session,
                logical,
                account_uid,
                bootstrap.local_key_index,
                peer_key_index,
                keys,
                bindings,
            );
            match keep {
                Ok(false) => {
                    tracing::info!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        "ClientInitiatedClipboardRoute closed cleanly by peer"
                    );
                    let removed = client_clipboard_routes.remove(index);
                    if prev_phase != ClientClipboardRoutePhase::ChannelOpenConsumed
                        && route_orchestrator.manages_service(
                            &svc,
                        )
                    {
                        route_orchestrator.on_route_failed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                            removed.last_reject_status,
                            &removed.last_disconnect_reason,
                        );
                    }
                }
                Ok(true) => {
                    tracing::info!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        phase = ?client_clipboard_routes[index].phase,
                        "ClientInitiatedClipboardRoute advanced"
                    );
                    if client_clipboard_routes[index].phase
                        == ClientClipboardRoutePhase::AwaitingChannelOpen
                        && prev_phase != ClientClipboardRoutePhase::AwaitingChannelOpen
                    {
                        route_orchestrator.on_route_confirmed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        svc = %client_clipboard_routes[index].service_name,
                        logi_conn_id = client_clipboard_routes[index].logi_conn_id,
                        ?err,
                        "ClientInitiatedClipboardRoute handle_logical failed"
                    );
                    let removed = client_clipboard_routes.remove(index);
                    if prev_phase != ClientClipboardRoutePhase::ChannelOpenConsumed
                        && route_orchestrator.manages_service(
                            &svc,
                        )
                    {
                        let reject_status = match err {
                            AttemptFailure::LogicalOpenRejected(code) => Some(code),
                            _ => removed.last_reject_status,
                        };
                        let reason = if removed.last_disconnect_reason.is_empty() {
                            err.to_string()
                        } else {
                            removed.state.last_disconnect_reason.clone()
                        };
                        route_orchestrator.on_route_failed(
                            &svc,
                            &source_dev_id,
                            trust_level,
                            reject_status,
                            &reason,
                        );
                    } else if !route_orchestrator.manages_service(&svc) {
                        bindings.events.emit_xiaomi_service_diagnostic("clipboard_file_receive_failed");
                    }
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
                bindings,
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
            let business_peer = bootstrap.handshake.peer().and_then(|peer| {
                crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                    None,
                    &peer.subject.did,
                    session.peer_addr().ok(),
                )
            });
            match PeerInitiatedMessageCenterRoute::accept_initial_sync(
                session,
                &logical,
                data_dir,
                account_uid,
                bootstrap.local_key_index,
                bootstrap.peer_key_index,
                local_id,
                local_device_info,
                bindings,
                keys,
                identity,
                &peer_candidates,
                business_peer,
                bootstrap.handshake.peer().and_then(|peer| crate::continuity::session::confirmation_liveness::verified_same_account(&peer.subject, account_uid)).map(str::to_owned),
            ) {
                Ok(Some(route)) => {
                    prune_peer_routes(peer_routes, Instant::now());
                    peer_routes.push(route);
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        "Peer-initiated subroute accept_initial_sync failed; ignoring subroute"
                    );
                }
            }
            // 小米会在同一物理连接上复用多个互不相关的业务服务；遇到未知路由绝不能拆毁已认证的通用剪贴板路由。
            continue;
        }
        continue;
    }
    Ok(())
}

/// 清理超时未完成握手的对端路由并限制并发容量，避免未关闭的 `ChannelRpcServer` 持续占用端口。
fn prune_peer_routes(peer_routes: &mut Vec<PeerInitiatedMessageCenterRoute>, now: Instant) {
    const MAX_PEER_ROUTES: usize = 16;
    peer_routes.retain(|existing| !existing.is_stale_unopened(now));
    while peer_routes.len() >= MAX_PEER_ROUTES {
        let evict_idx = evict_overflow_index(peer_routes.iter().map(|r| r.service));
        peer_routes.remove(evict_idx);
    }
}

/// 超限时优先淘汰最早的非 `MessageCenter` 子路由，尽量保活基础通道。
fn evict_overflow_index(services: impl Iterator<Item = SupportedLogicalService>) -> usize {
    services
        .enumerate()
        .find(|(_, svc)| *svc != SupportedLogicalService::MessageCenter)
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

#[cfg(test)]
mod peer_route_pruning_tests {
    use super::{evict_overflow_index, SupportedLogicalService};

    #[test]
    fn evict_overflow_prefers_non_message_center_route() {
        let services = [
            SupportedLogicalService::MessageCenter,
            SupportedLogicalService::UniversalClipboard,
            SupportedLogicalService::MessageCenter,
        ];
        assert_eq!(evict_overflow_index(services.into_iter()), 1);

        let all_mc = [
            SupportedLogicalService::MessageCenter,
            SupportedLogicalService::MessageCenter,
        ];
        assert_eq!(evict_overflow_index(all_mc.into_iter()), 0);
    }
}
