//! 基于 Continuity KCP 通道的 MiShare 出站文件传输实现。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use tracing::info;

use super::{FileTransferEngine, TransferProgress};

impl FileTransferEngine {
    /// 通过局域网或 Wi-Fi Direct 的 Continuity KCP 通道向小米设备发送本地文件
    /// （`com.miui.mishare.connectivity:miShareBasic` -> `ResponseOfPeerPort` -> KCP 数据会话）。
    pub fn send_file_via_continuity_kcp(
        &self,
        target_kcp_addr: std::net::SocketAddr,
        file_path: &Path,
        transfer_id: &str,
        local_device_name: &str,
        d2d_keys: Option<crate::continuity::auth::d2d_cipher::DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<crate::continuity::identity::cert_enrol::DeviceIdentity>,
        local_device_info: Option<crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame>,
    ) -> Result<TransferProgress> {
        self.send_file_via_continuity_kcp_with_progress(
            target_kcp_addr,
            file_path,
            transfer_id,
            local_device_name,
            d2d_keys,
            peer_key_index,
            local_cred,
            identity,
            local_device_info,
            |_, _| {},
        )
    }

    /// 与 [`Self::send_file_via_continuity_kcp`] 相同，但额外通过 `on_progress` 同步回调实时字节进度
    /// （例如供 BLE GATT 升级到 Wi-Fi Direct P2P KCP 时回传给外层进度追踪器）。
    #[allow(clippy::too_many_arguments)]
    pub fn send_file_via_continuity_kcp_with_progress<F>(
        &self,
        target_kcp_addr: std::net::SocketAddr,
        file_path: &Path,
        transfer_id: &str,
        local_device_name: &str,
        d2d_keys: Option<crate::continuity::auth::d2d_cipher::DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<crate::continuity::identity::cert_enrol::DeviceIdentity>,
        local_device_info: Option<crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame>,
        mut on_progress: F,
    ) -> Result<TransferProgress>
    where
        F: FnMut(i64, bool),
    {
        use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
        use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
        use crate::continuity::channel_rpc::{
            build_negotiation_request, decode_channel_protocol,
            encode_encrypted_fragments_with_cipher, new_channel_cipher, parse_file_stream_accept,
            parse_file_stream_success, parse_negotiation_response,
            receive_encrypted_business_packet_with_cipher, unwrap_packet_bytes,
            wrap_file_stream_data, wrap_packet_bytes, wrap_packet_file_metadata_with_tag,
            ResponseOfPeerPort, UniversalClipboardChannelClient, CHANNEL_FILE_DATA_CHUNK_LEN,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
        };
        use crate::continuity::wire::kcp::XiaomiKcpSession;
        use crate::continuity::wire::logical_channel::{
            decode_connected_raw_payload_v2, decode_protocol_logical_frame,
            decode_typed_module_payload, encode_connected_module_payload_v2,
            encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule,
        };
        use crate::continuity::wire::netbus_frame::{
            auth_handshake_inner_frame, build_miconnect_logical_frame,
            build_miconnect_physical_sync_request, decode_miconnect_frame,
            decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame, logi_conn_inner_frame,
            request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
            AuthHandshakeFrame, DeviceInfo, LogiConnRequestFrame, LogiConnResponseAckFrame,
            LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions,
            PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        };
        use crate::continuity::wire::sync_frame::{
            build_device_info_reply, build_device_info_sync,
            parse_device_info_exchange, DeviceInfoExchange,
        };
        use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
        use super::protocol::{
            try_handle_mishare_control_frame_for_peer, MiShareFileInfo, MiShareFileSendComplete,
            MiShareFileSendProtocol, MiShareFileSendRequest, MiShareFileSendRequestResponse,
            MISHARE_TAG_FILE_SEND_COMPLETE, MISHARE_TAG_FILE_SEND_REQUEST,
            MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use prost::Message;

        let meta = Self::prepare_outbound_meta(file_path, transfer_id)
            .with_context(|| format!("Failed to prepare outbound metadata for {}", file_path.display()))?;
        if meta.file_size <= 0 {
            bail!("Cannot send an empty file via MiShare");
        }
        let expected_file_len =
            usize::try_from(meta.file_size).context("MiShare file size exceeds platform usize")?;
        self.begin_outbound_progress(&meta);
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let mime_type = meta.mime_type.clone();
        let sha256_hash = meta.sha256_hash.clone();

        let local_short_id = identity.as_ref().and_then(|id| {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
            let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
            (bytes.len() >= 4).then(|| {
                format!(
                    "{:02X}{:02X}{:02X}{:02X}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                )
            })
        });
        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.as_ref().map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(u)))
            .unwrap_or_default();
        let channel = UniversalClipboardChannelClient::new();
        let transport_key = channel.transport_key();
        let service_name = "com.miui.mishare.connectivity:miShareBasic".to_string();
        let mc_service_name = "00150323".to_string();
        let request_frame = LogiConnRequestFrame {
            further_confirm: false,
            service_name: service_name.clone(),
            private_data: channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: 128, // WIFI_LAN = 128
            field7_enabled: true,
            options: Vec::new(),
        };
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: mc_service_name.clone(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 128,
            field7_enabled: true,
            options: Vec::new(),
        });
        let mc_request_inner_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;
        let open_mc_first = local_device_info.is_some();
        let logi_conn_id_mc = 300_u32;
        let logi_conn_id = 301_u32;
        let first_conn_id = if open_mc_first { logi_conn_id_mc } else { logi_conn_id };
        let conn_private_data = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys.as_ref(), peer_key_index, local_cred.as_ref())
        {
            let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
                (mc_service_name.clone(), 0x10, &mc_request_inner_bytes)
            } else {
                (service_name.clone(), 0x30, &request_inner_bytes)
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            let sync_inner = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: if open_mc_first { 10_000 } else { 15_000 },
                trust_level: first_trust,
                device_key: key_idx,
                service_name: first_svc,
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            }))?;
            build_miconnect_logical_frame(1, 0, first_conn_id, false, &sync_inner)?
        } else {
            Vec::new()
        };

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: local_short_id.unwrap_or_else(|| "442F39E7".to_string()),
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name: if local_device_name.is_empty() {
                    crate::paths::default_device_name().to_string()
                } else {
                    local_device_name.to_string()
                },
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites {
                    value: crate::platform::wifi_p2p::wifi_capabilities(None),
                }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 256,
            conn_private_data: conn_private_data.clone(),
            request_medium_group: 128,
            network_infos: vec![NetworkInfo {
                medium_type: 256,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            }],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };
        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;

        let mut ctrl_session = XiaomiKcpSession::connect(target_kcp_addr)
            .context("Failed to connect KCP control session to Xiaomi phone")?;
        ctrl_session.send_message(&phys_packet)?;

        let identity_for_hs = identity.clone();
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.clone();
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut mishare_route_requested = !open_mc_first;
        let mut mishare_used_auth_handshake = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut peer_port_endpoint: Option<(u16, u32)> = None;
        let ctrl_start = std::time::Instant::now();
        let ctrl_deadline = ctrl_start + std::time::Duration::from_secs(12);
        let mut got_any_ctrl_packet = false;

        while std::time::Instant::now() < ctrl_deadline && peer_port_endpoint.is_none() {
            if !got_any_ctrl_packet
                && ctrl_start.elapsed() >= std::time::Duration::from_millis(2500)
            {
                bail!("Timed out waiting for initial KCP control response from {target_kcp_addr}");
            }
            let Ok(msg) = ctrl_session.receive_message(std::time::Duration::from_millis(250)) else {
                continue;
            };
            got_any_ctrl_packet = true;
            let payload = if let Ok(tp) = decode_trans_packet(&msg) {
                tp.payload
            } else {
                &msg
            };
            let unsealed_buf;
            let channel_bytes = if let Ok((_dest, false, user_data)) =
                decode_phys_reuse_payload_v2(payload)
            {
                user_data
            } else if let Some(keys) = active_d2d_keys.as_ref() {
                if let Ok((_dest, plaintext)) = decode_connected_raw_payload_v2(payload, keys) {
                    unsealed_buf = plaintext;
                    unsealed_buf.as_slice()
                } else {
                    payload
                }
            } else {
                payload
            };
            if let Ok((PayloadModule::Networking, net_body)) =
                decode_typed_module_payload(channel_bytes)
            {
                if let Ok(exchange) = parse_device_info_exchange(net_body) {
                    if let DeviceInfoExchange::Request { .. } = exchange {
                        if let (Some(dev_info), Some(keys)) =
                            (local_device_info.as_ref(), active_d2d_keys.as_ref())
                        {
                            if let Ok(reply_body) =
                                build_device_info_reply(0, Some(dev_info.clone()))
                            {
                                if let Ok(mod_payload) =
                                    encode_typed_module_payload(PayloadModule::Networking, &reply_body)
                                {
                                    if let Ok(connected) = encode_connected_module_payload_v2(
                                        mc_peer_logical_id,
                                        &mod_payload,
                                        keys,
                                    ) {
                                        if let Ok(tp) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &connected,
                                        ) {
                                            let _ = ctrl_session.send_message(&tp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !mishare_route_requested {
                        mishare_route_requested = true;
                        if let (Some(keys), Some((account_uid, cred))) =
                            (active_d2d_keys.as_ref(), local_cred.as_ref())
                        {
                            if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                keys.seal_outbound(&request_inner_bytes),
                                keys.seal_outbound(cred),
                            ) {
                                let uid_feature =
                                    UidFeatureInfo::for_account_uid(account_uid).ok();
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 15_000,
                                    trust_level: 0x30,
                                    device_key: learned_peer_key_index,
                                    service_name: service_name.clone(),
                                    uid_feature,
                                    encrypted_cred,
                                    field7_unknown: 0,
                                    field8_unknown: encrypted_request,
                                });
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    2,
                                    0,
                                    logi_conn_id,
                                    &sync_info,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                    if let Ok(resp) = ResponseOfPeerPort::decode(proto.payload) {
                        if resp.status == 0 && resp.port > 0 && resp.port <= u32::from(u16::MAX) {
                            peer_port_endpoint = Some((resp.port as u16, resp.server_channel_id));
                            break;
                        }
                    }
                }
            }
            if let Ok(mc) = decode_miconnect_frame(payload) {
                if let Some(v0) = &mc.frame_v0 {
                    let mut all_logi_frames = v0.logi_conn_frames.clone();
                    if let Some(phys) = &v0.phys_conn_frame {
                        if let Some(
                            crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(
                                resp,
                            ),
                        ) = &phys.frame
                        {
                            if !resp.conn_private_data.is_empty() {
                                if let Ok(inner_mc) = decode_miconnect_frame(&resp.conn_private_data) {
                                    if let Some(inner_v0) = inner_mc.frame_v0 {
                                        all_logi_frames.extend(inner_v0.logi_conn_frames);
                                    }
                                }
                            }
                        }
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32
                            && all_logi_frames.is_empty()
                        {
                            if !conn_private_data.is_empty() {
                                if let Ok(pkt) = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                    &conn_private_data,
                                ) {
                                    let _ = ctrl_session.send_message(&pkt);
                                }
                            } else {
                                let first_req_in = if open_mc_first {
                                    &mc_request_inner
                                } else {
                                    &request_inner
                                };
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    1,
                                    0,
                                    first_conn_id,
                                    first_req_in,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            }
                        }
                    }
                    let mishare_local_id: u32 = if open_mc_first { 2 } else { 1 };
                    for logi in &all_logi_frames {
                        let is_mc_frame = open_mc_first
                            && (logi.remote_id == 1 || logi.logi_conn_id == logi_conn_id_mc);
                        let is_mishare_frame = logi.remote_id == mishare_local_id
                            || logi.logi_conn_id == logi_conn_id;
                        if !is_mc_frame && !is_mishare_frame {
                            continue;
                        }
                        if logi.local_id != 0 {
                            if is_mc_frame {
                                mc_peer_logical_id = logi.local_id as u8;
                            } else if is_mishare_frame {
                                peer_logical_id = logi.local_id as u8;
                            }
                        }
                        if let Ok(inner) =
                            decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
                        {
                            match &inner.frame {
                                Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                    if logi.remote_id == 1 && open_mc_first {
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            1,
                                            mc_peer_logical_id,
                                            logi_conn_id_mc,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if resp.status == 0 {
                                            if let (Some(dev_info), Some(keys)) =
                                                (local_device_info.as_ref(), active_d2d_keys.as_ref())
                                            {
                                                if let Ok(req_body) =
                                                    build_device_info_sync(dev_info.clone())
                                                {
                                                    if let Ok(mod_payload) =
                                                        encode_typed_module_payload(
                                                            PayloadModule::Networking,
                                                            &req_body,
                                                        )
                                                    {
                                                        if let Ok(connected) =
                                                            encode_connected_module_payload_v2(
                                                                mc_peer_logical_id,
                                                                &mod_payload,
                                                                keys,
                                                            )
                                                        {
                                                            if let Ok(tp) = encode_trans_packet(
                                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                                &connected,
                                                            ) {
                                                                let _ = ctrl_session.send_message(&tp);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        if resp.status != 0 {
                                            bail!(
                                                "Phone rejected MiShare KCP logical channel (status={})",
                                                resp.status
                                            );
                                        }
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        let local_route_id = if open_mc_first { 2 } else { 1 };
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            local_route_id,
                                            peer_logical_id,
                                            logi_conn_id,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if mishare_used_auth_handshake {
                                            if let (Ok(req_port_pkt), Some(keys)) = (
                                                channel.peer_port_request_protocol(),
                                                active_d2d_keys.as_ref(),
                                            ) {
                                                if let Ok(connected) =
                                                    crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                        peer_logical_id,
                                                        &req_port_pkt,
                                                        keys,
                                                    )
                                                {
                                                    if let Ok(tp) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                        &connected,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&tp);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                    if auth.key_index != 0 {
                                        learned_peer_key_index = auth.key_index;
                                    }
                                    if let Some(hs) = &mut handshake {
                                        if let Ok(Some(reply_data)) =
                                            hs.handle_server_payload(&auth.data)
                                        {
                                            let auth_reply =
                                                auth_handshake_inner_frame(AuthHandshakeFrame {
                                                    key_index: 1,
                                                    data: reply_data,
                                                });
                                            let route_local_id = (logi.remote_id as u8).max(1);
                                            let route_peer_id = (logi.local_id as u8).max(1);
                                            let route_conn_id = logi.logi_conn_id;
                                            if let Ok(frame_bytes) =
                                                encode_protocol_miconnect_frame(
                                                    route_local_id,
                                                    route_peer_id,
                                                    route_conn_id,
                                                    &auth_reply,
                                                    None,
                                                )
                                            {
                                                if let Ok(pkt) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                    &frame_bytes,
                                                ) {
                                                    let _ = ctrl_session.send_message(&pkt);
                                                }
                                            }
                                        }
                                        if hs.phase() == SameAccountClientPhase::Complete {
                                            if let Some(sk) = hs.session_key() {
                                                let keys =
                                                    DirectionalD2dKeys::from_shared_session_key(
                                                        *sk,
                                                    );
                                                let route_local_id = (logi.remote_id as u8).max(1);
                                                let route_peer_id = (logi.local_id as u8).max(1);
                                                let route_conn_id = logi.logi_conn_id;
                                                let req_in = if open_mc_first && route_local_id == 1 {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: mc_service_name.clone(),
                                                        private_data: Vec::new(),
                                                        trust_level: 0x10,
                                                        timeout: 10_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                } else {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: service_name.clone(),
                                                        private_data: channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
                                                        trust_level: 0x30,
                                                        timeout: 15_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                };
                                                if let Ok(frame_bytes) =
                                                    encode_protocol_miconnect_frame(
                                                        route_local_id,
                                                        route_peer_id,
                                                        route_conn_id,
                                                        &req_in,
                                                        Some(&keys),
                                                    )
                                                {
                                                    if let Ok(pkt) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &frame_bytes,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&pkt);
                                                    }
                                                }
                                                active_d2d_keys = Some(keys);
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                    if sync_info.device_key == 0 {
                                        if logi.logi_conn_id == logi_conn_id {
                                            mishare_used_auth_handshake = true;
                                        }
                                        if handshake
                                            .as_ref()
                                            .is_none_or(|hs| hs.phase() != SameAccountClientPhase::NotStarted)
                                        {
                                            handshake = identity_for_hs.as_ref().and_then(|id| {
                                                SameAccountClientHandshake::new(
                                                    id.clone(),
                                                    Vec::new(),
                                                    None,
                                                )
                                                .ok()
                                            });
                                        }
                                        if let Some(hs) = &mut handshake {
                                            if hs.phase() == SameAccountClientPhase::NotStarted {
                                                if let Ok(first_auth) = hs.start() {
                                                    let auth_frame = auth_handshake_inner_frame(
                                                        AuthHandshakeFrame {
                                                            key_index: 1,
                                                            data: first_auth,
                                                        },
                                                    );
                                                    let route_local_id = (logi.remote_id as u8).max(1);
                                                    let route_peer_id = (logi.local_id as u8).max(1);
                                                    let route_conn_id = logi.logi_conn_id;
                                                    if let Ok(frame_bytes) =
                                                        encode_protocol_miconnect_frame(
                                                            route_local_id,
                                                            route_peer_id,
                                                            route_conn_id,
                                                            &auth_frame,
                                                            None,
                                                        )
                                                    {
                                                        if let Ok(pkt) = encode_trans_packet(
                                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                            &frame_bytes,
                                                        ) {
                                                            let _ = ctrl_session.send_message(&pkt);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                    bail!(
                                        "目标设备关闭了隔空互传 KCP 通道 (code={})",
                                        disc.reason
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let (data_port, server_channel_id) = peer_port_endpoint
            .context("Timed out waiting for ResponseOfPeerPort on MiShare KCP control channel")?;
        let data_addr = std::net::SocketAddr::new(target_kcp_addr.ip(), data_port);
        info!(%data_addr, server_channel_id, "Connecting MiShare KCP data session to phone");
        // 优先复用控制会话已验证可达的本机源网卡地址，避免多网卡或虚拟网卡环境下数据套接字走偏路由。
        let mut data_session = ctrl_session
            .local_addr()
            .ok()
            .filter(|local| !local.ip().is_unspecified() && local.is_ipv4() == data_addr.is_ipv4())
            .and_then(|local| {
                XiaomiKcpSession::bind_and_connect(
                    std::net::SocketAddr::new(local.ip(), 0),
                    data_addr,
                )
                .ok()
            })
            .map(Ok)
            .unwrap_or_else(|| XiaomiKcpSession::connect(data_addr))
            .context("Failed to connect MiShare KCP data session")?;
        data_session.send_message(&build_negotiation_request(server_channel_id))?;
        let neg_reply = data_session.receive_message(std::time::Duration::from_secs(10))?;
        parse_negotiation_response(&neg_reply, server_channel_id)?;

        let now_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let file_id = "1".to_string();
        let req_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: if local_device_name.is_empty() {
                    crate::paths::default_device_name().to_string()
                } else {
                    local_device_name.to_string()
                },
                job_id: transfer_id.to_string(),
                thumbnail: Vec::new(),
                file_info: vec![MiShareFileInfo {
                    name: file_name.clone(),
                    size: file_size,
                    id: file_id.clone(),
                    hash: sha256_hash,
                    mime_type: mime_type.clone(),
                    create_time: now_sec,
                    modify_time: now_sec,
                    thumb: Vec::new(),
                    is_support: true,
                    thumb_info: Vec::new(),
                }],
                action: String::new(),
                android_action: String::new(),
                extend_param: String::new(),
                text: String::new(),
                pkg_name: "com.miui.mishare.connectivity".to_string(),
                title: String::new(),
                sub_title: String::new(),
                param: String::new(),
                version: 1,
                action_v2: String::new(),
                link: String::new(),
            }
            .encode_to_vec(),
            version: 1,
        }
        .encode_to_vec();
        let data_cipher = new_channel_cipher(&transport_key);
        for frag in encode_encrypted_fragments_with_cipher(
            &wrap_packet_bytes(&req_proto)?,
            &data_cipher,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.send_message(&frag)?;
        }

        // 最多等待 30 秒让手机端用户确认接收（FileSendRequestResponse tag = 2）
        let accept_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if self.is_cancelled(transfer_id) {
                self.clear_cancel(transfer_id);
                if let Ok(wrapped_cancel) = wrap_packet_bytes(
                    &super::protocol::encode_mishare_cancel_frame(transfer_id),
                ) {
                    if let Ok(fragments) = encode_encrypted_fragments_with_cipher(
                        &wrapped_cancel,
                        &data_cipher,
                        CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                    ) {
                        for fragment in fragments {
                            let _ = data_session.send_message(&fragment);
                        }
                    }
                }
                info!(%transfer_id, "MiShare outbound request cancelled while waiting for phone confirmation");
                bail!("MiShare transfer cancelled by user");
            }
            if std::time::Instant::now() >= accept_deadline {
                bail!("等待手机确认接收超时");
            }
            let pkt = receive_encrypted_business_packet_with_cipher(
                &mut data_session,
                &data_cipher,
                None,
                std::time::Duration::from_secs(5),
            )?;
            let inner = unwrap_packet_bytes(&pkt)?;
            let proto = MiShareFileSendProtocol::decode(inner)?;
            if proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                let resp = MiShareFileSendRequestResponse::decode(&proto.body[..])?;
                if resp.reject_reason != 0 {
                    bail!("手机拒绝了隔空互传请求 (reject_reason={})", resp.reject_reason);
                }
                break;
            } else if let Some(reply_bytes) = try_handle_mishare_control_frame_for_peer(inner, true) {
                for frag in encode_encrypted_fragments_with_cipher(
                    &wrap_packet_bytes(&reply_bytes)?,
                    &data_cipher,
                    CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                )? {
                    data_session.send_message(&frag)?;
                }
            }
        }

        // 发送 Packet::FromFile 元数据并按 KCP 高水位流水线流式发送分块（避免整文件驻留内存及逐块停等）
        let file_meta = wrap_packet_file_metadata_with_tag(
            expected_file_len,
            &mime_type,
            &file_name,
            &file_id,
        )?;
        for frag in encode_encrypted_fragments_with_cipher(
            &file_meta,
            &data_cipher,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.send_message(&frag)?;
        }
        let control = receive_encrypted_business_packet_with_cipher(
            &mut data_session,
            &data_cipher,
            None,
            std::time::Duration::from_secs(10),
        )?;
        parse_file_stream_accept(&control)?;
        // 所有控制面握手、手机接收确认及 `Packet::FromFile` 流协商均以标准参数完成后，
        // 仅在文件分块流阶段启用本地 BDP 自适应扩窗与快速重传，确保手机端协议握手零变动。
        data_session.enable_bulk_stream_mode();

        let outbound_file = std::fs::File::open(file_path)
            .with_context(|| format!("Failed to open outbound file {}", file_path.display()))?;
        let mut file_reader = std::io::BufReader::with_capacity(1024 * 1024, outbound_file);
        let mut chunk_buf = vec![0u8; CHANNEL_FILE_DATA_CHUNK_LEN];
        let mut offset = 0usize;
        let mut last_progress_at = std::time::Instant::now();
        loop {
            if self.is_cancelled(transfer_id) {
                self.clear_cancel(transfer_id);
                if let Ok(wrapped_cancel) = wrap_packet_bytes(
                    &super::protocol::encode_mishare_cancel_frame(transfer_id),
                ) {
                    if let Ok(fragments) = encode_encrypted_fragments_with_cipher(
                        &wrapped_cancel,
                        &data_cipher,
                        CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                    ) {
                        for fragment in fragments {
                            let _ = data_session.send_message(&fragment);
                        }
                    }
                }
                info!(%transfer_id, "MiShare outbound transfer cancelled by user; cancel sent to phone");
                bail!("MiShare transfer cancelled by user");
            }
            let n = super::read_full_chunk(&mut file_reader, &mut chunk_buf)
                .with_context(|| format!("Failed to stream outbound file {}", file_path.display()))?;
            if n == 0 {
                break;
            }
            let block = wrap_file_stream_data(0, offset, &chunk_buf[..n])?;
            for frag in encode_encrypted_fragments_with_cipher(
                &block,
                &data_cipher,
                CHANNEL_FRAGMENT_PLAINTEXT_LEN,
            )? {
                data_session.wait_for_bulk_send_slot(std::time::Duration::from_secs(30))?;
                data_session.send_message(&frag)?;
            }
            offset += n;
            if offset >= expected_file_len
                || last_progress_at.elapsed() >= std::time::Duration::from_millis(50)
            {
                last_progress_at = std::time::Instant::now();
                self.update_outbound_progress(transfer_id, offset as i64, false);
                on_progress(offset as i64, false);
            }
        }
        if offset != expected_file_len {
            bail!(
                "Outbound file length changed during MiShare transfer (expected {expected_file_len}, sent {offset})"
            );
        }
        let completed = crate::continuity::channel_rpc::wrap_file_stream_state(0, 3, 0xffff);
        for frag in encode_encrypted_fragments_with_cipher(
            &completed,
            &data_cipher,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.wait_for_bulk_send_slot(std::time::Duration::from_secs(30))?;
            data_session.send_message(&frag)?;
        }
        data_session.wait_send_drained(std::time::Duration::from_secs(30))?;
        let finish_control = receive_encrypted_business_packet_with_cipher(
            &mut data_session,
            &data_cipher,
            None,
            std::time::Duration::from_secs(15),
        )?;
        parse_file_stream_success(&finish_control)?;
        let comp_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE,
            body: MiShareFileSendComplete {
                request_id: 1,
                job_id: transfer_id.to_string(),
            }
            .encode_to_vec(),
            version: 1,
        }
        .encode_to_vec();
        for frag in encode_encrypted_fragments_with_cipher(
            &wrap_packet_bytes(&comp_proto)?,
            &data_cipher,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.send_message(&frag)?;
        }
        // HyperOS 收到 `FileSendComplete` 后可能回发 `CompleteResponse`，也可能直接关闭数据端口；
        // 短暂排空并尝试读取可选应答即可，不再固定休眠拖慢收尾。
        let _ = data_session.wait_send_drained(std::time::Duration::from_millis(800));
        let _ = receive_encrypted_business_packet_with_cipher(
            &mut data_session,
            &data_cipher,
            None,
            std::time::Duration::from_millis(500),
        );
        let _ = data_session.wait_send_drained(std::time::Duration::from_millis(150));
        self.update_outbound_progress(transfer_id, file_size, true);
        on_progress(file_size, true);
        self.get_progress(transfer_id)
            .ok_or_else(|| anyhow::anyhow!("MiShare transfer progress missing"))
    }
}
