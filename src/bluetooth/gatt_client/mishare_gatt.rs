//! BLE GATT MiShare (`com.miui.mishare.connectivity:miShareBasic`) file streaming operations.

use anyhow::{bail, Context, Result};
use super::{
    GattClient, GattFrameReassembler, HighPriorityGattGuard, gatt_session_lock,
};
use crate::bluetooth::bluez_adapter::{Adapter, Address};
use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_proxy_channel_business_packet,
    derive_proxy_channel_secret_key, encode_proxy_channel_business_packets,
    ResponseOfCreateProxyChannel, ResponseOfPeerPort, UniversalClipboardChannelClient,
    CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
    CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::logical_channel::{
    decode_connected_raw_payload_v2, decode_protocol_logical_frame, decode_typed_module_payload,
    encode_connected_module_payload_v2, encode_protocol_miconnect_frame,
    encode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    auth_handshake_inner_frame, build_miconnect_physical_sync_request, decode_miconnect_frame,
    decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame,
    encode_phys_reuse_payload_v2, logi_conn_inner_frame, request_inner_frame,
    response_ack_inner_frame, sync_info_inner_frame, AuthHandshakeFrame, DeviceInfo,
    LogiConnRequestFrame, LogiConnResponseAckFrame,
    LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions, PhysConnFrameType,
    PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, build_device_info_sync,
    parse_device_info_exchange, DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

impl GattClient {
    /// Send a local file to a Xiaomi phone via MiShare (`com.miui.mishare.connectivity:miShareBasic`)
    /// over the authenticated BLE GATT Continuity Channel (`ResponseOfCreateProxyChannel` / `CHANNEL_PROTOCOL_EXTERNAL_DATA`).
    pub async fn send_mishare_file(
        adapter: Arc<Adapter>,
        addr: Address,
        file_path: &std::path::Path,
        transfer_id: &str,
        local_device_name: &str,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        mut progress_cb: impl FnMut(i64, bool),
        cancel: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<String> {
        let _prio_guard = HighPriorityGattGuard::enter();
        let _session_guard = gatt_session_lock(addr).lock_owned().await;
        let mut last_err = None;
        for attempt in 0..2 {
            let client = Self::connect(&adapter, addr).await?;
            let res = client
                .send_mishare_file_inner(
                    file_path,
                    transfer_id,
                    local_device_name,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    local_device_info.as_ref(),
                    &mut progress_cb,
                    cancel.as_ref(),
                )
                .await;
            match res {
                Ok(channel) => return Ok(channel),
                Err(err) => {
                    let msg = format!("{err:#}");
                    last_err = Some(err);
                    if attempt == 0 && msg.contains("DisconnectRequest") {
                        sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("MiShare BLE GATT transfer failed")))
    }

    async fn send_mishare_file_inner(
        &self,
        file_path: &std::path::Path,
        transfer_id: &str,
        local_device_name: &str,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        mut progress_cb: impl FnMut(i64, bool),
        cancel: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<String> {
        use crate::continuity::channel_rpc::{
            encode_proxy_channel_raw_frame_packets, parse_file_stream_accept,
            parse_file_stream_success, wrap_file_stream_data, wrap_file_stream_state,
            wrap_packet_file_metadata_with_tag,
        };
        use crate::services::file_transfer::protocol::{
            try_handle_mishare_control_frame_for_peer, MiShareFileInfo, MiShareFileSendComplete,
            MiShareFileSendProtocol, MiShareFileSendRequest, MiShareFileSendRequestResponse,
            MISHARE_TAG_FILE_SEND_CANCEL, MISHARE_TAG_FILE_SEND_COMPLETE,
            MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE, MISHARE_TAG_FILE_SEND_ERROR,
            MISHARE_TAG_FILE_SEND_REQUEST, MISHARE_TAG_FILE_SEND_RESPONSE,
        };

        let meta =
            crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
                file_path,
                transfer_id,
            )
            .with_context(|| format!("Failed to prepare outbound metadata for {}", file_path.display()))?;
        if meta.file_size <= 0 {
            bail!("Cannot send an empty file via MiShare");
        }
        let expected_file_len =
            usize::try_from(meta.file_size).context("MiShare file size exceeds platform usize")?;
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let mime_type = meta.mime_type.clone();
        let sha256_hash = meta.sha256_hash.clone();

        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .context("Failed to subscribe to notify stream for MiShare")?;

        let local_short_id = local_device_info
            .map(|d| d.device_id.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                identity.as_ref().and_then(|id| {
                    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
                    let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
                    (bytes.len() >= 4).then(|| {
                        format!(
                            "{:02X}{:02X}{:02X}{:02X}",
                            bytes[0], bytes[1], bytes[2], bytes[3]
                        )
                    })
                })
            });
        let channel = UniversalClipboardChannelClient::new();
        let mut active_proxy_key = channel.user_security_key();
        let service_name = "com.miui.mishare.connectivity:miShareBasic".to_string();
        let mc_service_name = "00150323".to_string();
        // BLE remains the route when policy suppresses Wi-Fi Direct; request type 32 is P2P.
        let p2p_upgrade = crate::platform::wifi_p2p::p2p_upgrade_allowed(false)
            .then(crate::platform::wifi_p2p::build_p2p_upgrade_query_frame);
        let request_frame = LogiConnRequestFrame {
            further_confirm: false,
            service_name: service_name.clone(),
            private_data: channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: if p2p_upgrade.is_some() { 32 } else { 2 },
            field7_enabled: true,
            options: Vec::new(),
        };
        let mut request_inner = request_inner_frame(request_frame);
        request_inner.upgrade = p2p_upgrade;
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: mc_service_name.clone(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2,
            field7_enabled: true,
            options: Vec::new(),
        });
        let mc_request_inner_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;
        let open_mc_first = local_device_info.is_some();
        let conn_private_data = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys, peer_key_index, local_cred)
        {
            let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
                (mc_service_name.clone(), 0x10, &mc_request_inner_bytes)
            } else {
                (service_name.clone(), 0x30, &request_inner_bytes)
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            LogiConnSyncInfoFrame {
                timeout: 15_000,
                trust_level: first_trust,
                device_key: key_idx,
                service_name: first_svc,
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            }
            .encode_to_vec()
        } else {
            Vec::new()
        };
        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(u)))
            .unwrap_or_default();

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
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
                wifi_capabilities: Some(WifiCapabilites { value: crate::platform::wifi_p2p::wifi_capabilities(Some(false)) }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 2,
            conn_private_data,
            request_medium_group: 2,
            network_infos: vec![
                NetworkInfo {
                    medium_type: 2,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
                NetworkInfo {
                    medium_type: 128,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
            ],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };
        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;
        self.write_payload(&phys_packet).await?;

        let identity_for_hs = identity.clone();
        let mut handshake =
            identity.clone().and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.cloned();
        let logi_conn_id_mc = {
            use rand::Rng;
            loop {
                let v = rand::rng().next_u32() & 0x7FFF_FFFF;
                if v > 100 {
                    break v;
                }
            }
        };
        let logi_conn_id = logi_conn_id_mc.wrapping_add(1).max(101);
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut phys_confirmed = false;
        let mut mishare_route_requested = !open_mc_first;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut server_channel_id: u32 = 0;
        let mut frame_reassembler = GattFrameReassembler::new();
        let mut file_meta_sent = false;
        let mut file_stream_sent = false;
        let mut stream_finished_at: Option<std::time::Instant> = None;
        let mut stream_acked_by_phone = false;
        let mut complete_sent = false;
        let file_id = "1".to_string();
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let channel_res: Result<String> = async {
            loop {
                let wait_dur = if !phys_confirmed {
                    Duration::from_millis(450)
                } else if stream_acked_by_phone {
                    Duration::from_millis(2500)
                } else if stream_finished_at.is_some() {
                    Duration::from_secs(3)
                } else {
                    Duration::from_secs(35)
                };
                let Some(data) = (match timeout(wait_dur, notify_stream.recv()).await {
                    Ok(Some(d)) => Some(d),
                    Ok(None) => None,
                    Err(_) => {
                        if !phys_confirmed {
                            phys_confirmed = true;
                            info!(%self.address, open_mc_first, "PhysConn already in InitialConnectedState for MiShare; sending logical SyncInfo directly");
                            let (first_local_id, first_conn_id, first_svc, first_trust, first_req_inner, first_req_bytes) = if open_mc_first {
                                (1_u8, logi_conn_id_mc, mc_service_name.clone(), 0x10, &mc_request_inner, &mc_request_inner_bytes)
                            } else {
                                (2_u8, logi_conn_id, service_name.clone(), 0x30, &request_inner, &request_inner_bytes)
                            };
                            if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
                                (d2d_keys, peer_key_index, local_cred)
                            {
                                if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                    keys.seal_outbound(first_req_bytes),
                                    keys.seal_outbound(cred),
                                ) {
                                    let uid_feature =
                                        UidFeatureInfo::for_account_uid(account_uid).ok();
                                    let sync_info =
                                        sync_info_inner_frame(LogiConnSyncInfoFrame {
                                            timeout: 15_000,
                                            trust_level: first_trust,
                                            device_key: key_idx,
                                            service_name: first_svc,
                                            uid_feature,
                                            encrypted_cred,
                                            field7_unknown: 0,
                                            field8_unknown: encrypted_request,
                                        });
                                    if let Ok(outer) = encode_protocol_miconnect_frame(
                                        first_local_id,
                                        0,
                                        first_conn_id,
                                        &sync_info,
                                        None,
                                    ) {
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &outer,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                }
                            } else if let Ok(outer) = encode_protocol_miconnect_frame(
                                first_local_id,
                                0,
                                first_conn_id,
                                first_req_inner,
                                None,
                            ) {
                                if let Ok(packet) = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                    &outer,
                                ) {
                                    let _ = self.write_payload(&packet).await;
                                }
                            }
                            continue;
                        }
                        if stream_finished_at.is_some() && !complete_sent {
                            complete_sent = true;
                            stream_acked_by_phone = true;
                            info!(%self.address, "Sending deferred MiShare FileSendComplete after stream timeout");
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
                            for pkt in encode_proxy_channel_business_packets(
                                server_channel_id,
                                &active_proxy_key,
                                &comp_proto,
                            )? {
                                let reuse =
                                    encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                                let tp = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                    &reuse,
                                )?;
                                self.write_stream_payload(&tp).await?;
                            }
                            continue;
                        }
                        if stream_acked_by_phone {
                            progress_cb(file_size, true);
                            return Ok("蓝牙".to_string());
                        }
                        None
                    }
                }) else {
                    break;
                };
                debug!(%self.address, bytes = data.len(), hex = hex::encode(&data), "MiShare GATT notify");
                let Some(raw_payload) = frame_reassembler.feed(&data) else {
                    continue;
                };
                let payload = if let Ok(tp) = decode_trans_packet(&raw_payload) {
                    tp.payload
                } else if raw_payload.len() >= 4
                    && (raw_payload[1] == 0x04
                        || raw_payload[0] == 0x09
                        || raw_payload[0] == 0x11)
                {
                    &raw_payload[4..]
                } else {
                    crate::continuity::channel_rpc::unwrap_channel_packet(&raw_payload)
                        .unwrap_or(&raw_payload)
                };

                let unsealed_buf;
                let channel_bytes = if let Ok((_dest, false, user_data)) =
                    decode_phys_reuse_payload_v2(payload)
                {
                    user_data
                } else if let Some(keys) = active_d2d_keys.as_ref() {
                    if let Ok((_dest, plaintext)) =
                        decode_connected_raw_payload_v2(payload, keys)
                    {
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
                        match exchange {
                            DeviceInfoExchange::Request { device } => {
                                info!(%self.address, peer_name = %device.device_name, "MiShare GATT received phone TrustedDeviceInfoFrame request");
                                if let (Some(dev_info), Some(keys)) =
                                    (local_device_info, active_d2d_keys.as_ref())
                                {
                                    if let Ok(reply_body) =
                                        build_device_info_reply(0, Some(dev_info.clone()))
                                    {
                                        if let Ok(mod_payload) = encode_typed_module_payload(
                                            PayloadModule::Networking,
                                            &reply_body,
                                        ) {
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
                                                    let _ = self.write_payload(&tp).await;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            DeviceInfoExchange::Reply {
                                result: 0,
                                device: Some(device),
                            } => {
                                info!(%self.address, peer_name = %device.device_name, "MiShare GATT received phone TrustedDeviceInfoFrame reply! Now opening miShareBasic channel");
                            }
                            _ => {}
                        }
                        if !mishare_route_requested {
                            mishare_route_requested = true;
                            if let (Some(keys), Some((account_uid, cred))) =
                                (active_d2d_keys.as_ref(), local_cred)
                            {
                                if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                    keys.seal_outbound(&request_inner_bytes),
                                    keys.seal_outbound(cred),
                                ) {
                                    let uid_feature =
                                        UidFeatureInfo::for_account_uid(account_uid).ok();
                                    let sync_info =
                                        sync_info_inner_frame(LogiConnSyncInfoFrame {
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
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &outer,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                    if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL
                        || proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT
                    {
                        if let Ok(proxy_resp) = ResponseOfCreateProxyChannel::decode(proto.payload)
                        {
                            if proxy_resp.user_security_key.len() == 32 {
                                active_proxy_key = derive_proxy_channel_secret_key(
                                    &channel.user_security_key(),
                                    &proxy_resp.user_security_key,
                                );
                            }
                            server_channel_id = proxy_resp.server_channel_id;
                        } else if let Ok(peer_port) = ResponseOfPeerPort::decode(proto.payload) {
                            if peer_port.user_security_key.len() == 32 {
                                active_proxy_key = derive_proxy_channel_secret_key(
                                    &channel.user_security_key(),
                                    &peer_port.user_security_key,
                                );
                            }
                            server_channel_id = peer_port.server_channel_id;
                        }
                        info!(
                            %self.address,
                            server_channel_id,
                            file = %file_name,
                            "MiShare channel opened by phone over BLE GATT! Sending FileSendRequest"
                        );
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
                                    hash: sha256_hash.clone(),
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
                        for pkt in encode_proxy_channel_business_packets(
                            server_channel_id,
                            &active_proxy_key,
                            &req_proto,
                        )? {
                            let reuse =
                                encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                            let tp =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reuse)?;
                            self.write_payload(&tp).await?;
                        }
                        continue;
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                        && proto.payload.len() >= 4
                    {
                        let raw_ext = &proto.payload[4..];
                        let decoded =
                            decode_proxy_channel_business_packet(raw_ext, &active_proxy_key);
                        let business = decoded.as_deref().unwrap_or(raw_ext);

                        if parse_file_stream_accept(business).is_ok() && !file_stream_sent {
                            file_stream_sent = true;
                            info!(%self.address, "Phone accepted MiShare Packet::FromFile! Streaming file chunks over GATT");
                            let outbound_file = std::fs::File::open(file_path)
                                .with_context(|| format!("Failed to open outbound file {}", file_path.display()))?;
                            let mut file_reader =
                                std::io::BufReader::with_capacity(64 * 1024, outbound_file);
                            let mut chunk_buf = [0u8; 800];
                            let mut offset = 0usize;
                            loop {
                                if cancel() {
                                    bail!("MiShare transfer cancelled by user");
                                }
                                let n = crate::services::file_transfer::engine::read_full_chunk(
                                    &mut file_reader,
                                    &mut chunk_buf,
                                )
                                .with_context(|| format!("Failed to read outbound file {}", file_path.display()))?;
                                if n == 0 {
                                    break;
                                }
                                let block = wrap_file_stream_data(0, offset, &chunk_buf[..n])?;
                                for pkt in encode_proxy_channel_raw_frame_packets(
                                    server_channel_id,
                                    &active_proxy_key,
                                    &block,
                                )? {
                                    let reuse = encode_phys_reuse_payload_v2(
                                        peer_logical_id,
                                        false,
                                        &pkt,
                                    )?;
                                    let tp = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &reuse,
                                    )?;
                                    self.write_stream_payload(&tp).await?;
                                }
                                offset += n;
                                progress_cb(offset as i64, false);
                            }
                            if offset != expected_file_len {
                                bail!(
                                    "Outbound file length changed during MiShare GATT transfer (expected {expected_file_len}, sent {offset})"
                                );
                            }
                            let end_state = wrap_file_stream_state(0, 3, 0xffff);
                            for pkt in encode_proxy_channel_raw_frame_packets(
                                server_channel_id,
                                &active_proxy_key,
                                &end_state,
                            )? {
                                let reuse =
                                    encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                                let tp = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                    &reuse,
                                )?;
                                self.write_stream_payload(&tp).await?;
                            }
                            stream_finished_at = Some(std::time::Instant::now());
                        }

                        if parse_file_stream_success(business).is_ok() {
                            stream_acked_by_phone = true;
                            if !complete_sent {
                                complete_sent = true;
                                info!(%self.address, "Phone confirmed MiShare file stream! Sending FileSendComplete");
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
                                for pkt in encode_proxy_channel_business_packets(
                                    server_channel_id,
                                    &active_proxy_key,
                                    &comp_proto,
                                )? {
                                    let reuse =
                                        encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                                    let tp = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &reuse,
                                    )?;
                                    self.write_stream_payload(&tp).await?;
                                }
                            }
                            continue;
                        }
                        if let Ok(mishare_proto) = MiShareFileSendProtocol::decode(business) {
                            match mishare_proto.tag {
                                MISHARE_TAG_FILE_SEND_RESPONSE => {
                                    let resp = MiShareFileSendRequestResponse::decode(
                                        &mishare_proto.body[..],
                                    )?;
                                    if resp.reject_reason != 0 {
                                        bail!(
                                            "手机拒绝了隔空互传请求 (reject_reason={})",
                                            resp.reject_reason
                                        );
                                    }
                                    if !file_meta_sent {
                                        file_meta_sent = true;
                                        info!(%self.address, "Phone accepted FileSendRequest! Sending Packet::FromFile metadata");
                                        let file_meta = wrap_packet_file_metadata_with_tag(
                                            expected_file_len,
                                            &mime_type,
                                            &file_name,
                                            &file_id,
                                        )?;
                                        for pkt in encode_proxy_channel_raw_frame_packets(
                                            server_channel_id,
                                            &active_proxy_key,
                                            &file_meta,
                                        )? {
                                            let reuse = encode_phys_reuse_payload_v2(
                                                peer_logical_id,
                                                false,
                                                &pkt,
                                            )?;
                                            let tp = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                &reuse,
                                            )?;
                                            self.write_payload(&tp).await?;
                                        }
                                    }
                                }
                                MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE => {
                                    info!(%self.address, "Phone sent FileSendCompleteResponse! MiShare BLE transfer complete");
                                    progress_cb(file_size, true);
                                    sleep(Duration::from_millis(250)).await;
                                    return Ok("蓝牙".to_string());
                                }
                                MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR => {
                                    if let Some(reply_bytes) =
                                        try_handle_mishare_control_frame_for_peer(business, true)
                                    {
                                        for pkt in encode_proxy_channel_business_packets(
                                            server_channel_id,
                                            &active_proxy_key,
                                            &reply_bytes,
                                        )? {
                                            let reuse = encode_phys_reuse_payload_v2(
                                                peer_logical_id,
                                                false,
                                                &pkt,
                                            )?;
                                            let tp = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                &reuse,
                                            )?;
                                            let _ = self.write_payload(&tp).await;
                                        }
                                    }
                                    bail!("手机取消或中止了隔空互传 (tag={})", mishare_proto.tag);
                                }
                                _ => {
                                    if let Some(reply_bytes) =
                                        try_handle_mishare_control_frame_for_peer(business, true)
                                    {
                                        for pkt in encode_proxy_channel_business_packets(
                                            server_channel_id,
                                            &active_proxy_key,
                                            &reply_bytes,
                                        )? {
                                            let reuse = encode_phys_reuse_payload_v2(
                                                peer_logical_id,
                                                false,
                                                &pkt,
                                            )?;
                                            let tp = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                &reuse,
                                            )?;
                                            self.write_payload(&tp).await?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if let Ok(mc) = decode_miconnect_frame(payload) {
                    if let Some(v0) = &mc.frame_v0 {
                        if let Some(phys) = &v0.phys_conn_frame {
                            if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                                bail!("Phone sent PhysConn DisconnectRequest before MiShare completed");
                            }
                            if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 && !phys_confirmed {
                                phys_confirmed = true;
                                info!(%self.address, open_mc_first, "Physical connection confirmed by phone for MiShare, sending logical SyncInfo");
                                let (first_local_id, first_conn_id, first_svc, first_trust, first_req_inner, first_req_bytes) = if open_mc_first {
                                    (1_u8, logi_conn_id_mc, mc_service_name.clone(), 0x10, &mc_request_inner, &mc_request_inner_bytes)
                                } else {
                                    (2_u8, logi_conn_id, service_name.clone(), 0x30, &request_inner, &request_inner_bytes)
                                };
                                if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
                                    (d2d_keys, peer_key_index, local_cred)
                                {
                                    if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                        keys.seal_outbound(first_req_bytes),
                                        keys.seal_outbound(cred),
                                    ) {
                                        let uid_feature =
                                            UidFeatureInfo::for_account_uid(account_uid).ok();
                                        let sync_info =
                                            sync_info_inner_frame(LogiConnSyncInfoFrame {
                                                timeout: 15_000,
                                                trust_level: first_trust,
                                                device_key: key_idx,
                                                service_name: first_svc,
                                                uid_feature,
                                                encrypted_cred,
                                                field7_unknown: 0,
                                                field8_unknown: encrypted_request,
                                            });
                                        if let Ok(outer) = encode_protocol_miconnect_frame(
                                            first_local_id,
                                            0,
                                            first_conn_id,
                                            &sync_info,
                                            None,
                                        ) {
                                            if let Ok(packet) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &outer,
                                            ) {
                                                let _ = self.write_payload(&packet).await;
                                            }
                                        }
                                    }
                                } else if let Ok(outer) = encode_protocol_miconnect_frame(
                                    first_local_id,
                                    0,
                                    first_conn_id,
                                    first_req_inner,
                                    None,
                                ) {
                                    if let Ok(packet) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = self.write_payload(&packet).await;
                                    }
                                }
                            }
                        }
                        let mishare_local_id: u32 = if open_mc_first { 2 } else { 1 };
                        for logi in &v0.logi_conn_frames {
                            let is_mc_frame = open_mc_first
                                && (logi.remote_id == 1
                                    || logi.logi_conn_id == logi_conn_id_mc
                                    || (logi.remote_id == 0 && !mishare_route_requested));
                            if logi.local_id != 0 && logi.remote_id != 0 {
                                if is_mc_frame {
                                    mc_peer_logical_id = logi.local_id as u8;
                                } else {
                                    peer_logical_id = logi.local_id as u8;
                                }
                            }
                            if let Ok(inner) =
                                decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
                            {
                                if let Some(ref upg) = inner.upgrade {
                                    if let Some(ref avail) = upg.server_available {
                                        if let Some(ref srv_cfg) = avail.server_config {
                                            if let Some(ref p2p_cfg) = srv_cfg.wifi_p2p_config {
                                                if let Some(ref kcp_srv) = p2p_cfg.kcp_server {
                                                    let remote_ip: std::net::IpAddr = kcp_srv
                                                        .ip_addr
                                                        .trim()
                                                        .parse()
                                                        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 49, 1)));
                                                    let remote_port = kcp_srv.port as u16;
                                                    let target_addr = std::net::SocketAddr::new(remote_ip, remote_port);
                                                    info!(%self.address, %target_addr, "Phone offered P2P Group Owner! Connecting Wi-Fi Direct and upgrading to KCP...");
                                                    match crate::platform::wifi_p2p::connect_to_phone_p2p_group(p2p_cfg) {
                                                        Ok((_local_p2p_ip, guard)) => {
                                                            info!(%self.address, "Associated with phone P2P Group Owner! Streaming file over P2P KCP session...");
                                                            let ft_engine = crate::services::file_transfer::FileTransferEngine::new(
                                                                crate::paths::default_data_directory().join("downloads")
                                                            );
                                                            let transfer_res = ft_engine.send_file_via_continuity_kcp_with_progress(
                                                                target_addr,
                                                                file_path,
                                                                transfer_id,
                                                                local_device_name,
                                                                d2d_keys.cloned(),
                                                                peer_key_index,
                                                                local_cred.cloned(),
                                                                identity.clone(),
                                                                local_device_info.cloned(),
                                                                |done, complete| progress_cb(done, complete),
                                                            );
                                                            drop(guard);
                                                            match transfer_res {
                                                                Ok(_) => {
                                                                    info!(%self.address, "Outbound MiShare file transfer completed over Wi-Fi P2P KCP!");
                                                                    progress_cb(file_size, true);
                                                                    return Ok("Wi-Fi 直连".to_string());
                                                                }
                                                                Err(e) => {
                                                                    warn!(%self.address, ?e, "P2P KCP transfer failed, falling back to BLE GATT streaming");
                                                                }
                                                            }
                                                        }
                                                        Err(e) => {
                                                            warn!(%self.address, ?e, "Failed to connect to phone P2P Group Owner; continuing with BLE GATT fallback");
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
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
                                                if let Ok(packet) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                    &frame_bytes,
                                                ) {
                                                    let _ = self.write_payload(&packet).await;
                                                }
                                            }
                                            if resp.status == 0 {
                                                if let (Some(dev_info), Some(keys)) =
                                                    (local_device_info, active_d2d_keys.as_ref())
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
                                                                    let _ = self
                                                                        .write_payload(&tp)
                                                                        .await;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            if resp.status != 0 {
                                                bail!(
                                                    "Phone rejected MiShare logical channel (status={})",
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
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                                2,
                                                peer_logical_id,
                                                logi_conn_id,
                                                &ack_inner,
                                                active_d2d_keys.as_ref(),
                                            ) {
                                                if let Ok(packet) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                    &frame_bytes,
                                                ) {
                                                    let _ = self.write_payload(&packet).await;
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
                                                        key_index: learned_peer_key_index,
                                                        data: reply_data,
                                                    });
                                                let route_local_id = if is_mc_frame {
                                                    1
                                                } else if logi.remote_id != 0 {
                                                    logi.remote_id as u8
                                                } else {
                                                    mishare_local_id as u8
                                                };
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
                                                    if let Ok(packet) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &frame_bytes,
                                                    ) {
                                                        let _ = self.write_payload(&packet).await;
                                                    }
                                                }
                                            }
                                            if hs.phase() == SameAccountClientPhase::Complete {
                                                if let Some(sk) = hs.session_key() {
                                                    let keys =
                                                        DirectionalD2dKeys::from_shared_session_key(
                                                            *sk,
                                                        );
                                                    let route_local_id = if is_mc_frame {
                                                        1
                                                    } else if logi.remote_id != 0 {
                                                        logi.remote_id as u8
                                                    } else {
                                                        mishare_local_id as u8
                                                    };
                                                    let route_peer_id = (logi.local_id as u8).max(1);
                                                    let route_conn_id = logi.logi_conn_id;
                                                    let req_in = if open_mc_first && route_local_id == 1 {
                                                        request_inner_frame(LogiConnRequestFrame {
                                                            further_confirm: true,
                                                            service_name: mc_service_name.clone(),
                                                            private_data: Vec::new(),
                                                            trust_level: 0x10,
                                                            timeout: 10_000,
                                                            request_conn_type: 2,
                                                            field7_enabled: true,
                                                            options: Vec::new(),
                                                        })
                                                    } else {
                                                        request_inner_frame(LogiConnRequestFrame {
                                                            further_confirm: true,
                                                            service_name: service_name.clone(),
                                                            private_data: channel
                                                                .connection_private_data_for_app("com.miui.mishare.connectivity"),
                                                            trust_level: 0x30,
                                                            timeout: 15_000,
                                                            request_conn_type: 2,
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
                                                        if let Ok(packet) = encode_trans_packet(
                                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                            &frame_bytes,
                                                        ) {
                                                            let _ =
                                                                self.write_payload(&packet).await;
                                                        }
                                                    }
                                                    active_d2d_keys = Some(keys);
                                                }
                                            }
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                        if sync_info.device_key == 0 {
                                            if handshake.as_ref().is_none_or(|hs| {
                                                hs.phase() != SameAccountClientPhase::NotStarted
                                            }) {
                                                handshake =
                                                    identity_for_hs.as_ref().and_then(|id| {
                                                        SameAccountClientHandshake::new(
                                                            id.clone(),
                                                            Vec::new(),
                                                            None,
                                                        )
                                                        .ok()
                                                    });
                                            }
                                            if let Some(hs) = &mut handshake {
                                                if hs.phase() == SameAccountClientPhase::NotStarted
                                                {
                                                    if let Ok(first_auth) = hs.start() {
                                                        let auth_frame = auth_handshake_inner_frame(
                                                            AuthHandshakeFrame {
                                                                key_index: 1,
                                                                data: first_auth,
                                                            },
                                                        );
                                                        let route_local_id = if is_mc_frame {
                                                            1
                                                        } else if logi.remote_id != 0 {
                                                            logi.remote_id as u8
                                                        } else {
                                                            mishare_local_id as u8
                                                        };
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
                                                            if let Ok(packet) = encode_trans_packet(
                                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                                &frame_bytes,
                                                            ) {
                                                                let _ = self
                                                                    .write_payload(&packet)
                                                                    .await;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                        if logi.logi_conn_id == logi_conn_id {
                                            bail!(
                                                "目标设备关闭了蓝牙隔空互传通道 (code={})，请确保目标手机与电脑处于同一局域网或点亮手机屏幕开启发现",
                                                disc.reason
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            bail!("MiShare BLE GATT channel closed before transfer completed")
        }
        .await;
        channel_res.context("MiShare transfer over BLE GATT failed")
    }

}
