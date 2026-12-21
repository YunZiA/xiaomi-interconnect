//! 处理手机写入本机 BlueZ GATT Server 的 `MiConnectFrame`（设备信息同步与 P2P 升级）。

use crate::runtime::Runtime;
use std::sync::Arc;

struct GattServerRouteState {
    handshake: crate::continuity::auth::chain::SameAccountServerHandshake,
    local_key_index: u32,
    peer_key_index: u32,
    local_route_id: u8,
    peer_route_id: u8,
}

static GATT_SERVER_HANDSHAKES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u32, GattServerRouteState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static NEXT_GATT_LOCAL_ROUTE_ID: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(3);

/// Handle an inbound `MiConnectFrame` written by a Xiaomi phone to our BlueZ `GattServer`
/// (`0xFCC0` / `0xFDAA`), answering physical device-info syncs and logical P2P medium upgrades.
pub(super) async fn handle_inbound_gatt_miconnect_frame(
    runtime: &Arc<Runtime>,
    mc: crate::continuity::wire::netbus_frame::MiConnectFrame,
) {
    use crate::continuity::wire::logical_channel::{
        decode_protocol_logical_frame, encode_protocol_miconnect_frame,
    };
    use crate::continuity::wire::netbus_frame::{
        auth_handshake_inner_frame, build_miconnect_physical_sync_response,
        decode_logi_conn_inner_frame, decode_miconnect_frame, logi_conn_inner_frame,
        phys_conn_frame, response_inner_frame, AuthHandshakeFrame, DeviceInfo,
        LogiConnResponseFrame, NetworkInfo, OptionalBool, PhysConnSyncDeviceInfoResponseFrame,
        WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
    };
    use crate::continuity::wire::trans_packet::encode_trans_packet;
    use prost::Message as _;
    let Some(v0) = mc.frame_v0 else {
        return;
    };
    let data_dir = runtime.config.data_dir.clone();
    let identity =
        crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
    let raw_cred = identity.as_ref().and_then(|id| {
        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
    });
    let local_device_info = identity
        .as_ref()
        .zip(raw_cred.clone())
        .map(|(id, cred)| {
            let mut info = runtime.build_local_trusted_device_info(id, cred);
            if crate::platform::wifi_p2p::p2p_advertise_medium_for(Some(false)) {
                info.medium_types |= 32;
                info.online_codes.insert(32, info.state_version);
            }
            info
        });
    let local_short_id = hex::encode_upper(runtime.local_ble_short_id());
    let uid_str = identity.as_ref().map(|i| i.uid.as_str()).unwrap_or("");
    let uid_hash_hex = if !uid_str.is_empty() {
        hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(uid_str))
    } else {
        String::new()
    };
    let reset_and_send_gatt_notify = |pkt: &[u8], reset_seq: bool| {
        if let Ok(guard) = runtime.transport.ble_gatt_server.lock() {
            if let Some(srv) = guard.as_ref() {
                srv.send_notify_opt(pkt, reset_seq);
            }
        }
    };
    let send_gatt_notify = |pkt: &[u8]| reset_and_send_gatt_notify(pkt, false);

    let mut all_logi_frames = v0.logi_conn_frames;
    if let Some(phys) = v0.phys_conn_frame {
        if let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(req)) = phys.frame {
            tracing::info!("Received inbound PhysConnSyncDeviceInfoRequestFrame on GATT Server");
            if !req.conn_private_data.is_empty() {
                if let Ok(inner_mc) = decode_miconnect_frame(&req.conn_private_data) {
                    if let Some(in_v0) = inner_mc.frame_v0 {
                        all_logi_frames.extend(in_v0.logi_conn_frames);
                    }
                } else if let Ok(si) =
                    crate::continuity::wire::netbus_frame::LogiConnSyncInfoFrame::decode(
                        &req.conn_private_data[..],
                    )
                {
                    let inner = crate::continuity::wire::netbus_frame::sync_info_inner_frame(si);
                    if let Ok(data) =
                        crate::continuity::wire::netbus_frame::encode_logi_conn_inner_frame(&inner)
                    {
                        all_logi_frames.push(crate::continuity::wire::netbus_frame::LogiConnFrame {
                            local_id: 1,
                            remote_id: 0,
                            logi_conn_id: 1,
                            encrypt: false,
                            data,
                        });
                    }
                }
            }
            let phys_resp = PhysConnSyncDeviceInfoResponseFrame {
                timestamp_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1),
                device_info: Some(DeviceInfo {
                    field1_unknown: 0,
                    device_id: local_short_id.clone(),
                    has_temp_device_id: !uid_hash_hex.is_empty(),
                    temp_device_id: uid_hash_hex,
                    device_type: 4,
                    device_name: runtime.device_name(),
                    field7_unknown: 0,
                    field8_unknown: String::new(),
                    group_id: 0,
                    wifi_capabilities: Some(WifiCapabilites { value: crate::platform::wifi_p2p::wifi_capabilities(Some(false)) }),
                    field11_unknown: None,
                    field12_unknown: None,
                    field13_unknown: 0,
                    field14_unknown: 0,
                    field15_unknown: String::new(),
                    field16_unknown: String::new(),
                }),
                local_medium_type: 2,
                conn_private_data: Vec::new(),
                result_code: 0,
                network_infos: vec![
                    NetworkInfo {
                        medium_type: 2,
                        state: 0,
                        connected: true,
                        is_owner: Some(OptionalBool { value: false }),
                    },
                    NetworkInfo {
                        medium_type: 32,
                        state: 0,
                        connected: true,
                        is_owner: Some(OptionalBool { value: false }),
                    },
                ],
                field7_unknown: Vec::new(),
            };
            if let Ok(resp_frame) = build_miconnect_physical_sync_response(1, phys_resp) {
                if let Ok(pkt) = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &resp_frame)
                {
                    reset_and_send_gatt_notify(&pkt, true);
                }
            }
        }
    }

    // Collect candidate D2D keys for decrypting logical frames
    let mut candidate_keys = Vec::new();
    for (sk, idx) in runtime.transport.ble_learned_d2d.lock().unwrap().values() {
        candidate_keys.push((
            crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*sk),
            *idx,
        ));
    }
    let d2d_path = data_dir.join("xiaomi").join("d2d-keys.json");
    if let Ok(bytes) = std::fs::read(&d2d_path) {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(records) = val.get("records").and_then(|v| v.as_object()) {
                for rec in records.values() {
                    if let Some(sk_b64) = rec.get("shared_session_key_b64").and_then(|v| v.as_str())
                    {
                        if let Ok(sk) =
                            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, sk_b64)
                        {
                            if sk.len() == 32 {
                                let mut arr = [0u8; 32];
                                arr.copy_from_slice(&sk);
                                let l_idx = rec
                                    .get("local_key_index")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(1) as u32;
                                candidate_keys.push((
                                    crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(arr),
                                    l_idx,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    for logi in all_logi_frames {
        let in_conn_id = logi.logi_conn_id.max(1);
        let (route_local_id, route_peer_id) = {
            let guard = GATT_SERVER_HANDSHAKES.lock().unwrap();
            if let Some(st) = guard.get(&in_conn_id) {
                let p_id = if logi.local_id != 0 {
                    logi.local_id as u8
                } else {
                    st.peer_route_id
                };
                (st.local_route_id, p_id)
            } else {
                let l_id = if logi.remote_id != 0 {
                    logi.remote_id as u8
                } else {
                    let raw = NEXT_GATT_LOCAL_ROUTE_ID
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if raw < 3 || raw > 250 { 3 } else { raw }
                };
                let p_id = (logi.local_id as u8).max(1);
                (l_id, p_id)
            }
        };
        let in_peer_id = route_peer_id;
        let mut matched_key_pair = None;
        let mut decoded_inner = None;
        if logi.encrypt {
            for (cand_k, l_idx) in &candidate_keys {
                if let Ok(inner) = decode_protocol_logical_frame(&logi, Some(cand_k)) {
                    matched_key_pair = Some((cand_k.clone(), *l_idx));
                    decoded_inner = Some(inner);
                    break;
                }
            }
            if decoded_inner.is_none() {
                tracing::warn!(
                    in_conn_id,
                    local_id = logi.local_id,
                    remote_id = logi.remote_id,
                    data_len = logi.data.len(),
                    "Failed to decrypt inbound encrypted LogiConnFrame on GATT Server"
                );
            }
        } else if let Ok(inner) = decode_protocol_logical_frame(&logi, None) {
            decoded_inner = Some(inner);
        }
        let Some(inner) = decoded_inner else {
            continue;
        };
        let local_ip = local_device_info
            .as_ref()
            .map(|d| d.ip.as_str())
            .unwrap_or("");

        match &inner.frame {
            Some(logi_conn_inner_frame::Frame::SyncInfo(si)) => {
                tracing::info!(
                    in_conn_id,
                    route_local_id,
                    in_peer_id,
                    service_name = %si.service_name,
                    device_key = si.device_key,
                    trust_level = si.trust_level,
                    field8_len = si.field8_unknown.len(),
                    "Received LogiConnSyncInfoFrame on GATT Server"
                );
                if matched_key_pair.is_none() {
                    for (cand_k, l_idx) in &candidate_keys {
                        if (!si.field8_unknown.is_empty()
                            && cand_k.open_inbound(&si.field8_unknown).is_ok())
                            || (!si.encrypted_cred.is_empty()
                                && cand_k.open_inbound(&si.encrypted_cred).is_ok())
                        {
                            matched_key_pair = Some((cand_k.clone(), *l_idx));
                            break;
                        }
                    }
                }
                if let (Some((keys, l_idx)), Some(dev_info)) =
                    (matched_key_pair.as_ref(), local_device_info.as_ref())
                {
                    let echo_key_idx = if si.device_key != 0 {
                        si.device_key
                    } else {
                        (*l_idx).max(1)
                    };
                    if let Some(cred) = dev_info.trusted_group.as_ref().map(|g| g.encode_to_vec()) {
                        if let Ok(recip) =
                            crate::continuity::session::shared_routes::encode_quick_reciprocal_sync_info(
                                route_local_id,
                                in_peer_id,
                                in_conn_id,
                                uid_str,
                                &si.service_name,
                                echo_key_idx,
                                &cred,
                                keys,
                                si.timeout,
                                si.trust_level,
                            )
                        {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &recip)
                            {
                                send_gatt_notify(&pkt);
                            }
                        }
                    }
                    if let Ok(pt) = keys.open_inbound(&si.field8_unknown) {
                        if let Ok(emb_inner) = decode_logi_conn_inner_frame(&pt) {
                            if let Some(logi_conn_inner_frame::Frame::Request(req)) =
                                emb_inner.frame
                            {
                                crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                                    in_conn_id,
                                    &req.private_data,
                                    &req.service_name,
                                );
                                let needs_p2p = req.request_conn_type == 32
                                    || emb_inner
                                        .upgrade
                                        .as_ref()
                                        .is_some_and(|u| u.server_query.is_some());
                                let mut resp = response_inner_frame(LogiConnResponseFrame {
                                    status: 0,
                                    private_data: Vec::new(),
                                    field3_enabled: true,
                                    tunnel_capacity: None,
                                    description: String::new(),
                                });
                                resp.upgrade = crate::platform::wifi_p2p::p2p_query_response(
                                    needs_p2p,
                                    emb_inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                    local_ip,
                                    false,
                                );
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    route_local_id,
                                    in_peer_id,
                                    in_conn_id,
                                    &resp,
                                    Some(keys),
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        send_gatt_notify(&pkt);
                                    }
                                }
                                if req.service_name == "00150323" {
                                    if let Ok(sync_body) =
                                        crate::continuity::wire::sync_frame::build_device_info_sync(
                                            dev_info.clone(),
                                        )
                                    {
                                        if let Ok(mod_payload) =
                                            crate::continuity::wire::logical_channel::encode_typed_module_payload(
                                                crate::continuity::wire::logical_channel::PayloadModule::Networking,
                                                &sync_body,
                                            )
                                        {
                                            if let Ok(connected) =
                                                crate::continuity::wire::logical_channel::encode_connected_module_payload_v2(
                                                    in_peer_id,
                                                    &mod_payload,
                                                    keys,
                                                )
                                            {
                                                if let Ok(tp) = encode_trans_packet(
                                                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                    &connected,
                                                ) {
                                                    send_gatt_notify(&tp);
                                                }
                                            }
                                        }
                                    }
                                }
                                if resp.upgrade.is_none() && !req.private_data.is_empty() {
                                    if let Some(mut srv) =
                                        crate::platform::wifi_p2p::take_failed_p2p_channel_server(
                                            in_conn_id,
                                        )
                                    {
                                        if let Ok(open_bytes) = srv.open_response() {
                                            if let Ok(connected) =
                                                crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                    in_peer_id,
                                                    &open_bytes,
                                                    keys,
                                                )
                                            {
                                                if let Ok(pkt) = encode_trans_packet(
                                                     crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                    &connected,
                                                ) {
                                                    send_gatt_notify(&pkt);
                                                }
                                            }
                                            let _ = srv.start_socket_worker(
                                                crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(id) = &identity {
                    let peer_cands = crate::continuity::auth::peer_store::TrustedPeerStore::load(
                        &crate::runtime::BootstrapPaths::for_data_dir(&data_dir).trusted_peers,
                        id,
                    )
                    .map(|s| s.credentials().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                    let local_k_idx = rand::random::<u32>().max(1);
                    if let Ok(mut hs) =
                        crate::continuity::auth::chain::SameAccountServerHandshake::with_peer_candidates(
                            id.clone(),
                            Vec::new(),
                            None,
                            peer_cands,
                        )
                    {
                        if let Ok(recip) =
                            crate::continuity::session::shared_routes::encode_auth_reciprocal_sync_info(
                                route_local_id,
                                in_peer_id,
                                in_conn_id,
                                uid_str,
                                &si.service_name,
                            )
                        {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &recip)
                            {
                                send_gatt_notify(&pkt);
                            }
                        }
                        if si.device_key == 0 && !si.field8_unknown.is_empty() {
                            if let Ok(emb_inner) = decode_logi_conn_inner_frame(&si.field8_unknown) {
                                if let Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) =
                                    emb_inner.frame
                                {
                                    if let Ok(reply) = hs.handle_client_payload(&auth.data) {
                                        let resp_inner = auth_handshake_inner_frame(
                                            AuthHandshakeFrame {
                                                key_index: local_k_idx,
                                                data: reply,
                                            },
                                        );
                                        if let Ok(outer) = encode_protocol_miconnect_frame(
                                            route_local_id,
                                            in_peer_id,
                                            in_conn_id,
                                            &resp_inner,
                                            None,
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &outer,
                                            ) {
                                                send_gatt_notify(&pkt);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        GATT_SERVER_HANDSHAKES.lock().unwrap().insert(
                            in_conn_id,
                            GattServerRouteState {
                                handshake: hs,
                                local_key_index: local_k_idx,
                                peer_key_index: si.device_key,
                                local_route_id: route_local_id,
                                peer_route_id: in_peer_id,
                            },
                        );
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                if let Some(id) = &identity {
                    let mut hs_guard = GATT_SERVER_HANDSHAKES.lock().unwrap();
                    let state = hs_guard.entry(in_conn_id).or_insert_with(|| {
                        let peer_cands = crate::continuity::auth::peer_store::TrustedPeerStore::load(
                            &crate::runtime::BootstrapPaths::for_data_dir(&data_dir).trusted_peers,
                            id,
                        )
                        .map(|s| s.credentials().cloned().collect::<Vec<_>>())
                        .unwrap_or_default();
                        let local_k_idx = rand::random::<u32>().max(1);
                        let hs = crate::continuity::auth::chain::SameAccountServerHandshake::with_peer_candidates(
                            id.clone(),
                            Vec::new(),
                            None,
                            peer_cands,
                        )
                        .expect("SameAccountServerHandshake init");
                        GattServerRouteState {
                            handshake: hs,
                            local_key_index: local_k_idx,
                            peer_key_index: auth.key_index,
                            local_route_id: route_local_id,
                            peer_route_id: in_peer_id,
                        }
                    });
                    if auth.key_index != 0 {
                        state.peer_key_index = auth.key_index;
                    }
                    let local_k_idx = state.local_key_index;
                    let peer_k_idx = state.peer_key_index.max(1);
                    let l_route_id = state.local_route_id;
                    let p_route_id = state.peer_route_id;
                    match state.handshake.handle_client_payload(&auth.data) {
                        Ok(reply) => {
                            if let Some(sk) = state
                                .handshake
                                .session_key()
                                .or_else(|| state.handshake.auth_session_key())
                                .or_else(|| state.handshake.d2d_key())
                                .copied()
                            {
                                runtime
                                    .transport
                                    .ble_learned_d2d
                                    .lock()
                                    .unwrap()
                                    .insert(format!("GATT_{in_conn_id}"), (sk, local_k_idx));
                                if let Some(peer_cred) = state.handshake.auth_resolved_peer() {
                                    let peer_did = peer_cred.did.clone();
                                    crate::runtime::sync::save_peer_d2d_key(
                                        &data_dir,
                                        &peer_did,
                                        sk,
                                        peer_k_idx,
                                        Some(local_k_idx),
                                    );
                                }
                                tracing::info!(
                                    in_conn_id,
                                    local_k_idx,
                                    peer_k_idx,
                                    "Completed GATT Server DeviceAuth stage and saved D2D session key"
                                );
                            }
                            let resp_inner = auth_handshake_inner_frame(AuthHandshakeFrame {
                                key_index: local_k_idx,
                                data: reply,
                            });
                            if let Ok(outer) = encode_protocol_miconnect_frame(
                                l_route_id,
                                p_route_id,
                                in_conn_id,
                                &resp_inner,
                                None,
                            ) {
                                if let Ok(pkt) =
                                    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                                {
                                    send_gatt_notify(&pkt);
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                in_conn_id,
                                ?err,
                                "GATT Server SameAccountServerHandshake failed on AuthHandshake"
                            );
                        }
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::Request(req)) => {
                let needs_p2p = req.request_conn_type == 32
                    || inner
                        .upgrade
                        .as_ref()
                        .is_some_and(|u| u.server_query.is_some());
                tracing::info!(
                    in_conn_id,
                    route_local_id,
                    in_peer_id,
                    service_name = %req.service_name,
                    request_conn_type = req.request_conn_type,
                    needs_p2p,
                    has_keys = matched_key_pair.is_some(),
                    "Received LogiConnRequestFrame on GATT Server"
                );
                if let Some((keys, _)) = matched_key_pair.as_ref() {
                    crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                        in_conn_id,
                        &req.private_data,
                        &req.service_name,
                    );
                    let mut resp = response_inner_frame(LogiConnResponseFrame {
                        status: 0,
                        private_data: Vec::new(),
                        field3_enabled: true,
                        tunnel_capacity: None,
                        description: String::new(),
                    });
                    resp.upgrade = crate::platform::wifi_p2p::p2p_query_response(
                        needs_p2p,
                        inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                        local_ip,
                        false,
                    );
                    if let Ok(outer) = encode_protocol_miconnect_frame(
                        route_local_id,
                        in_peer_id,
                        in_conn_id,
                        &resp,
                        Some(keys),
                    ) {
                        if let Ok(pkt) =
                            encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                        {
                            send_gatt_notify(&pkt);
                        }
                    }
                    if req.service_name == "00150323" {
                        if let Some(dev_info) = local_device_info.as_ref() {
                            if let Ok(sync_body) =
                                crate::continuity::wire::sync_frame::build_device_info_sync(
                                    dev_info.clone(),
                                )
                            {
                                if let Ok(mod_payload) =
                                    crate::continuity::wire::logical_channel::encode_typed_module_payload(
                                        crate::continuity::wire::logical_channel::PayloadModule::Networking,
                                        &sync_body,
                                    )
                                {
                                    if let Ok(connected) =
                                        crate::continuity::wire::logical_channel::encode_connected_module_payload_v2(
                                            in_peer_id,
                                            &mod_payload,
                                            keys,
                                        )
                                    {
                                        if let Ok(tp) = encode_trans_packet(
                                            crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &connected,
                                        ) {
                                            send_gatt_notify(&tp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if resp.upgrade.is_none() && !req.private_data.is_empty() {
                        if let Some(mut srv) =
                            crate::platform::wifi_p2p::take_failed_p2p_channel_server(in_conn_id)
                        {
                            if let Ok(open_bytes) = srv.open_response() {
                                if let Ok(connected) =
                                    crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                        in_peer_id,
                                        &open_bytes,
                                        keys,
                                    )
                                {
                                    if let Ok(pkt) = encode_trans_packet(
                                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &connected,
                                    ) {
                                        send_gatt_notify(&pkt);
                                    }
                                }
                                let _ = srv.start_socket_worker(
                                    crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                                );
                            }
                        }
                    }
                }
            }
            Some(logi_conn_inner_frame::Frame::ResponseAck(_ack)) => {
                if inner.upgrade.as_ref().and_then(|u| u.server_available.as_ref()).is_none() {
                    if let Some((keys, _)) = matched_key_pair.as_ref() {
                        if let Some(mut srv) =
                            crate::platform::wifi_p2p::take_failed_p2p_channel_server(in_conn_id)
                        {
                            if let Ok(open_bytes) = srv.open_response() {
                                if let Ok(connected) =
                                    crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                        in_peer_id,
                                        &open_bytes,
                                        keys,
                                    )
                                {
                                    if let Ok(pkt) = encode_trans_packet(
                                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &connected,
                                    ) {
                                        send_gatt_notify(&pkt);
                                    }
                                }
                                let _ = srv.start_socket_worker(
                                    crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let effective_keys = matched_key_pair
            .as_ref()
            .map(|(k, _)| k.clone())
            .or_else(|| candidate_keys.first().map(|(k, _)| k.clone()));
        if let (Some(upg), Some(keys)) = (inner.upgrade.as_ref(), effective_keys.as_ref()) {
            if let Some(avail) = &upg.server_available {
                tracing::info!(
                    in_conn_id,
                    "Received P2P ServerAvailable on GATT Server; spawning P2P client upgrade worker"
                );
                crate::platform::wifi_p2p::spawn_p2p_client_upgrade_worker(
                    avail.clone(),
                    route_local_id,
                    in_peer_id,
                    in_conn_id,
                    crate::platform::wifi_p2p::p2p_upgrade_allowed(false),
                    local_short_id.clone(),
                    identity.as_ref().map(|i| i.did.clone()).unwrap_or_default(),
                    runtime.device_name(),
                    uid_str.to_string(),
                    keys.clone(),
                    None,
                    crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                );
            }
        }
    }
}

/// Handle an inbound encrypted logical payload (`TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2` / `V1`)
/// written to our BlueZ `GattServer`, such as `TrustedDeviceInfoFrame` (`00150323`) requests.
pub(super) async fn handle_inbound_gatt_logical_payload(
    runtime: &Arc<Runtime>,
    inner_tp: &[u8],
) -> bool {
    use crate::continuity::wire::logical_channel::{
        decode_connected_payload, decode_connected_raw_payload_v2, decode_typed_module_payload,
        encode_connected_module_payload_v2, encode_typed_module_payload, PayloadModule,
    };
    use crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
    use crate::continuity::wire::sync_frame::{
        build_device_info_reply, build_device_info_sync, parse_device_info_exchange,
        DeviceInfoExchange,
    };
    use crate::continuity::wire::trans_packet::encode_trans_packet;

    if inner_tp.len() < 4 {
        return false;
    }
    let data_dir = runtime.config.data_dir.clone();
    let mut candidate_keys = Vec::new();
    for (sk, idx) in runtime.transport.ble_learned_d2d.lock().unwrap().values() {
        candidate_keys.push((
            crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(*sk),
            *idx,
        ));
    }
    let d2d_path = data_dir.join("xiaomi").join("d2d-keys.json");
    if let Ok(bytes) = std::fs::read(&d2d_path) {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(records) = val.get("records").and_then(|v| v.as_object()) {
                for rec in records.values() {
                    if let Some(sk_b64) = rec.get("shared_session_key_b64").and_then(|v| v.as_str())
                    {
                        if let Ok(sk) =
                            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, sk_b64)
                        {
                            if sk.len() == 32 {
                                let mut arr = [0u8; 32];
                                arr.copy_from_slice(&sk);
                                let l_idx = rec
                                    .get("local_key_index")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(1) as u32;
                                candidate_keys.push((
                                    crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(arr),
                                    l_idx,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut decrypted = None;
    for (cand_k, _) in &candidate_keys {
        if let Ok((dest_id, pt)) = decode_connected_raw_payload_v2(inner_tp, cand_k)
            .or_else(|_| decode_connected_payload(inner_tp, cand_k))
        {
            decrypted = Some((dest_id, pt, cand_k.clone()));
            break;
        }
    }
    let Some((dest_local_id, plaintext, keys)) = decrypted else {
        return false;
    };
    let in_peer_id = {
        let guard = GATT_SERVER_HANDSHAKES.lock().unwrap();
        guard
            .values()
            .find(|st| st.local_route_id == dest_local_id)
            .map(|st| st.peer_route_id)
            .unwrap_or(1)
    };

    let send_gatt_notify = |pkt: &[u8]| {
        if let Ok(guard) = runtime.transport.ble_gatt_server.lock() {
            if let Some(srv) = guard.as_ref() {
                srv.send_notify_opt(pkt, false);
            }
        }
    };

    match decode_typed_module_payload(&plaintext) {
        Ok((PayloadModule::Networking, net_body)) => {
            let Ok(exchange) = parse_device_info_exchange(net_body) else {
                return false;
            };
            match exchange {
                DeviceInfoExchange::Request { device } => {
                    let peer_short_id = if !device.device_id_short.trim().is_empty() {
                        device.device_id_short.trim().to_ascii_uppercase()
                    } else {
                        device.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                    };
                    tracing::info!(
                        peer_id = %peer_short_id,
                        peer_name = %device.device_name,
                        peer_ip = %device.ip,
                        peer_kcp_port = device.kcp_port,
                        peer_ssid = %device.ssid,
                        "Received phone TrustedDeviceInfoFrame request on GATT Server!"
                    );
                    crate::runtime::service_bus::emit_xiaomi_service_device_metadata(
                        &peer_short_id,
                        &device,
                    );
                    let identity =
                        crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
                    let raw_cred = identity.as_ref().and_then(|id| {
                        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id)
                            .ok()
                    });
                    if let Some((id, cred)) = identity.as_ref().zip(raw_cred) {
                        let dev_info = runtime.build_local_trusted_device_info(id, cred);
                        if let Ok(reply_body) = build_device_info_reply(0, Some(dev_info.clone())) {
                            if let Ok(mod_payload) =
                                encode_typed_module_payload(PayloadModule::Networking, &reply_body)
                            {
                                if let Ok(connected) =
                                    encode_connected_module_payload_v2(in_peer_id, &mod_payload, &keys)
                                {
                                    if let Ok(tp) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &connected,
                                    ) {
                                        send_gatt_notify(&tp);
                                    }
                                }
                            }
                        }
                        if let Ok(sync_body) = build_device_info_sync(dev_info.clone()) {
                            if let Ok(mod_payload) =
                                encode_typed_module_payload(PayloadModule::Networking, &sync_body)
                            {
                                if let Ok(connected) =
                                    encode_connected_module_payload_v2(in_peer_id, &mod_payload, &keys)
                                {
                                    if let Ok(tp) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &connected,
                                    ) {
                                        send_gatt_notify(&tp);
                                    }
                                }
                            }
                        }
                        if !peer_short_id.is_empty() {
                            if let Some(host) = crate::runtime::plugins::plugin_host() {
                                if host.notify_trans.is_relay_enabled() {
                                    let guard = host.notify_trans.attach_client_route(&peer_short_id);
                                    let mut notif_seq = 0u8;
                                    if let Ok(notif_msgs) = guard.poll_sync_messages(
                                        &dev_info.device_id,
                                        &mut notif_seq,
                                        std::time::Instant::now(),
                                    ) {
                                        for msg_body in notif_msgs {
                                            if let Ok(mod_payload) = encode_typed_module_payload(
                                                PayloadModule::MessageCenter,
                                                &msg_body,
                                            ) {
                                                if let Ok(connected) =
                                                    encode_connected_module_payload_v2(
                                                        in_peer_id,
                                                        &mod_payload,
                                                        &keys,
                                                    )
                                                {
                                                    if let Ok(tp) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                        &connected,
                                                    ) {
                                                        send_gatt_notify(&tp);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    std::mem::forget(guard);
                                }
                            }
                        }
                    }
                    true
                }
                DeviceInfoExchange::Reply {
                    device: Some(device),
                    ..
                } => {
                    let peer_short_id = if !device.device_id_short.trim().is_empty() {
                        device.device_id_short.trim().to_ascii_uppercase()
                    } else {
                        device.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                    };
                    tracing::info!(
                        peer_id = %peer_short_id,
                        peer_name = %device.device_name,
                        peer_ip = %device.ip,
                        peer_kcp_port = device.kcp_port,
                        peer_ssid = %device.ssid,
                        "Received phone TrustedDeviceInfoFrame reply on GATT Server!"
                    );
                    crate::runtime::service_bus::emit_xiaomi_service_device_metadata(
                        &peer_short_id,
                        &device,
                    );
                    if !peer_short_id.is_empty() {
                        let identity =
                            crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
                        let raw_cred = identity.as_ref().and_then(|id| {
                            crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id)
                                .ok()
                        });
                        if let (Some(host), Some((id, cred))) = (
                            crate::runtime::plugins::plugin_host(),
                            identity.as_ref().zip(raw_cred),
                        ) {
                            if host.notify_trans.is_relay_enabled() {
                                let dev_info = runtime.build_local_trusted_device_info(id, cred);
                                let guard = host.notify_trans.attach_client_route(&peer_short_id);
                                let mut notif_seq = 0u8;
                                if let Ok(notif_msgs) = guard.poll_sync_messages(
                                    &dev_info.device_id,
                                    &mut notif_seq,
                                    std::time::Instant::now(),
                                ) {
                                    for msg_body in notif_msgs {
                                        if let Ok(mod_payload) = encode_typed_module_payload(
                                            PayloadModule::MessageCenter,
                                            &msg_body,
                                        ) {
                                            if let Ok(connected) =
                                                encode_connected_module_payload_v2(
                                                    in_peer_id,
                                                    &mod_payload,
                                                    &keys,
                                                )
                                            {
                                                if let Ok(tp) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                    &connected,
                                                ) {
                                                    send_gatt_notify(&tp);
                                                }
                                            }
                                        }
                                    }
                                }
                                std::mem::forget(guard);
                            }
                        }
                    }
                    true
                }
                _ => true,
            }
        }
        Ok((PayloadModule::MessageCenter, mc_body)) => {
            let Ok(topic_data) =
                crate::continuity::wire::sync_frame::parse_message_center_sync(mc_body)
            else {
                return false;
            };
            let Ok(records) =
                crate::services::clipboard::message_center::decode_topic_records(&topic_data)
            else {
                return false;
            };
            let identity =
                crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
            let raw_cred = identity.as_ref().and_then(|id| {
                crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id)
                    .ok()
            });
            let local_dev_id = identity
                .as_ref()
                .zip(raw_cred)
                .map(|(id, cred)| runtime.build_local_trusted_device_info(id, cred).device_id)
                .unwrap_or_else(|| hex::encode_upper(runtime.local_ble_short_id()));
            let peer_short_id = runtime
                .transport
                .ble_authenticated_devices
                .lock()
                .unwrap()
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "xiaomi-peer".to_string());
            let dst_ids = vec![peer_short_id.clone()];
            for rec in records {
                if let crate::services::clipboard::message_center::TopicRecord::Dynamic(dyn_rec) = rec {
                    tracing::info!(
                        topic = %dyn_rec.topic_name,
                        seq = dyn_rec.sequence,
                        payload_len = dyn_rec.extend_data.len(),
                        "Received dynamic MessageCenter topic record on GATT Server"
                    );
                    for (reply_idx, reply) in crate::runtime::plugins::dispatch_plugin_payload(
                        &dyn_rec.topic_name,
                        &peer_short_id,
                        &dyn_rec.extend_data,
                    )
                    .into_iter()
                    .enumerate()
                    {
                        let out_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                            sequence: dyn_rec.sequence.wrapping_add(1 + reply_idx as u8) & 0x0f,
                            topic_name: dyn_rec.topic_name.clone(),
                            extend_data: reply,
                        };
                        if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                            &out_rec,
                            &local_dev_id,
                            &dst_ids,
                        ) {
                            if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                if let Ok(mod_payload) = encode_typed_module_payload(
                                    PayloadModule::MessageCenter,
                                    &sync_out,
                                ) {
                                    if let Ok(connected) = encode_connected_module_payload_v2(
                                        in_peer_id,
                                        &mod_payload,
                                        &keys,
                                    ) {
                                        if let Ok(tp) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &connected,
                                        ) {
                                            send_gatt_notify(&tp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            true
        }
        _ => false,
    }
}
