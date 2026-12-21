//! BLE GATT Universal Clipboard (`com.milink.service:universalClipboard`) operations.

#![allow(unused_imports)]
use anyhow::{bail, Context, Result};
use super::{
    decode_ble_data_formatter, decode_fdaa_payload, encode_ble_data_formatter, encode_fdaa_payload,
    is_high_priority_gatt_pending, GattClient, GattFrameReassembler, HighPriorityGattGuard,
    GATT_SESSION_MUTEX,
};
use crate::bluetooth::bluez_adapter::{Adapter, Address};
use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_clipboard_response_full_text, decode_clipboard_response_status,
    decode_clipboard_response_text, decode_clipboard_thumbnail_text_request,
    decode_proxy_channel_business_packet, derive_proxy_channel_secret_key,
    encode_proxy_channel_business_packets, encode_proxy_channel_raw_frame_packets,
    encode_request_text_content, encode_request_thumbnail_info, parse_file_stream_accept,
    parse_file_stream_success, wrap_file_stream_data, wrap_file_stream_state,
    wrap_packet_file_metadata_with_tag, ClipboardTextRequest, ResponseOfCreateProxyChannel,
    ResponseOfPeerPort, UniversalClipboardChannelClient, CHANNEL_PROTOCOL_EXTERNAL_DATA,
    CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::adv_crypto::AdvertisingEncryptor;
use crate::continuity::wire::logical_channel::{
    decode_connected_raw_payload_v2, decode_protocol_logical_frame, decode_typed_module_payload,
    encode_connected_module_payload_v2, encode_protocol_miconnect_frame,
    encode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    auth_handshake_inner_frame, build_miconnect_physical_sync_request,
    decode_logi_conn_inner_frame, decode_miconnect_frame, decode_phys_reuse_payload_v2,
    disconnect_inner_frame, encode_logi_conn_inner_frame, encode_phys_reuse_payload_v2,
    logi_conn_inner_frame, request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
    AuthHandshakeFrame, DeviceInfo,
    LogiConnDisconnectFrame, LogiConnRequestFrame, LogiConnResponseAckFrame,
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
use tokio_stream::StreamExt;
use tracing::{debug, info, warn};

#[cfg(target_os = "linux")]
impl GattClient {
    /// Perform NetBus logical channel handshake (`LOGI_CONN_REQUEST`) with `medium_type = 2` (BLE).
    pub async fn handshake_universal_clipboard(
        &self,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        local_device_id: Option<&str>,
        local_device_name: Option<&str>,
    ) -> Result<UniversalClipboardChannelClient> {
        info!(%self.address, "Preparing Quick-Connect PHYS_CONN_SYNC_DEVICE_INFO over GATT");
        let channel = UniversalClipboardChannelClient::new();
        let request_frame = LogiConnRequestFrame {
            further_confirm: false,
            service_name: "com.milink.service:universalClipboard".to_string(),
            private_data: channel.connection_private_data(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2, // ConnectMediumType.BLE = 2
            field7_enabled: true,
            options: Vec::new(),
        };
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;

        let conn_private_data = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys, peer_key_index, local_cred)
        {
            let encrypted_request = keys.seal_outbound(&request_inner_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            info!(%self.address, key_idx, bytes = encrypted_request.len(), "Embedding quick-connect SyncInfo with credentials");
            let sync_info = LogiConnSyncInfoFrame {
                timeout: 10_000,
                trust_level: 0x10,
                device_key: key_idx,
                service_name: "com.milink.service:universalClipboard".to_string(),
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            };
            sync_info.encode_to_vec()
        } else {
            Vec::new()
        };

        let device_id = local_device_id
            .filter(|s| !s.is_empty())
            .unwrap_or("442F39E7")
            .to_string();
        let device_name = local_device_name
            .filter(|s| !s.is_empty())
            .unwrap_or("Linux PC")
            .to_string();
        let uid_hash_hex = local_cred
            .map(|(uid, _)| uid.as_str())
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
                device_id,
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name,
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites { value: 0x0078_bcef }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 2,    // ConnectMediumType.BLE = 2
            conn_private_data,       // Inlined Quick Connect SyncInfo!
            request_medium_group: 2, // BLE = 2
            network_infos: vec![
                NetworkInfo {
                    medium_type: 2, // BLE = 2
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
                NetworkInfo {
                    medium_type: 128, // WIFI_LAN = 128
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
                NetworkInfo {
                    medium_type: 32, // WIFI_P2P = 32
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
        debug!(%self.address, "Quick-connect handshake sent successfully");
        Ok(channel)
    }

    /// Pull long text from phone by sending `RequestThumbnailInfo` and `RequestTextContent` and awaiting response.
    pub async fn pull_long_text(
        &self,
        sequence_id: u8,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
    ) -> Result<String> {
        let (text, _) = self
            .pull_long_text_with_key(
                sequence_id,
                d2d_keys,
                peer_key_index,
                local_cred,
                identity,
                adv_keys,
            )
            .await?;
        Ok(text)
    }

    /// Pull long text and also return any newly negotiated `(session_key, peer_key_index)` from `SameAccountClientHandshake`.
    pub async fn pull_long_text_with_key(
        &self,
        sequence_id: u8,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
    ) -> Result<(String, Option<([u8; 32], u32)>)> {
        let (text, learned_key, _peer_info) = self
            .pull_long_text_with_key_and_device_info(
                sequence_id,
                d2d_keys,
                peer_key_index,
                local_cred,
                identity,
                adv_keys,
                None,
            )
            .await?;
        Ok((text, learned_key))
    }

    /// Pull long text, exchange `TrustedDeviceInfoFrame` over `"00150323"` when `local_device_info` is
    /// supplied, and return `(text, learned_session_key, learned_peer_device_info)`.
    pub async fn pull_long_text_with_key_and_device_info(
        &self,
        sequence_id: u8,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        local_device_info: Option<&TrustedDeviceInfoFrame>,
    ) -> Result<(String, Option<([u8; 32], u32)>, Option<TrustedDeviceInfoFrame>)> {
        let notify_stream = self
            .notify_char
            .notify()
            .await
            .context("Failed to subscribe to notify stream")?;
        tokio::pin!(notify_stream);

        // 2. Perform logical handshake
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
        let initial_channel = self
            .handshake_universal_clipboard(
                d2d_keys,
                peer_key_index,
                local_cred,
                local_short_id.as_deref(),
                local_device_info.map(|d| d.device_name.as_str()),
            )
            .await
            .ok();
        let mut client_random = initial_channel
            .as_ref()
            .map(UniversalClipboardChannelClient::user_security_key)
            .unwrap_or([0_u8; 32]);
        let mut active_proxy_key = client_random;
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.cloned();
        let logi_conn_id = {
            use rand::{rngs::OsRng, RngCore};
            loop {
                let v = OsRng.next_u32() & 0x7FFF_FFFF;
                if v > 100 {
                    break v;
                }
            }
        };
        let logi_conn_id_mc = logi_conn_id.wrapping_add(1).max(101);
        let mut peer_logical_id = 1_u8;
        let mut mc_peer_logical_id: u8 = 0;
        let mut mc_route_requested = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut learned_session_key: Option<([u8; 32], u32)> = None;
        let mut learned_peer_device_info: Option<TrustedDeviceInfoFrame> = None;
        let read_deadline = Duration::from_secs(14);
        let mut frame_reassembler = GattFrameReassembler::new();

        let mut phys_confirmed = false;
        let mut pending_text_request: Option<ClipboardTextRequest> = None;
        let mut server_channel_id_for_text: u32 = 0;
        let mut got_clipboard_text: Option<String> = None;
        let text_opt = timeout(read_deadline, async {
            loop {
                let step_timeout = if !phys_confirmed {
                    Duration::from_millis(450)
                } else if got_clipboard_text.is_some() {
                    Duration::from_millis(450)
                } else if server_channel_id_for_text != 0
                    && pending_text_request.is_none()
                    && (!mc_route_requested || learned_peer_device_info.is_some())
                {
                    Duration::from_millis(450)
                } else if server_channel_id_for_text != 0 && pending_text_request.is_none() {
                    Duration::from_millis(1200)
                } else {
                    Duration::from_secs(3)
                };
                let Some(data) = (match timeout(step_timeout, notify_stream.next()).await {
                    Ok(Some(d)) => Some(d),
                    Ok(None) => None,
                    Err(_) => {
                        if !phys_confirmed {
                            phys_confirmed = true;
                            info!(%self.address, "PhysConn already in InitialConnectedState; sending logical SyncInfo directly");
                            let channel = initial_channel
                                .clone()
                                .unwrap_or_else(UniversalClipboardChannelClient::new);
                            client_random = channel.user_security_key();
                            let request_frame = LogiConnRequestFrame {
                                further_confirm: false,
                                service_name: "com.milink.service:universalClipboard".to_string(),
                                private_data: channel.connection_private_data(),
                                trust_level: 0x10,
                                timeout: 10_000,
                                request_conn_type: 2,
                                field7_enabled: true,
                                options: Vec::new(),
                            };
                            let request_inner = request_inner_frame(request_frame);
                            if let Ok(request_inner_bytes) = encode_logi_conn_inner_frame(&request_inner) {
                                if let (Some(keys), Some(key_idx), Some((account_uid, cred))) = (d2d_keys, peer_key_index, local_cred) {
                                    if let (Ok(encrypted_request), Ok(encrypted_cred)) = (keys.seal_outbound(&request_inner_bytes), keys.seal_outbound(cred)) {
                                        let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
                                        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                            timeout: 10_000,
                                            trust_level: 0x10,
                                            device_key: key_idx,
                                            service_name: "com.milink.service:universalClipboard".to_string(),
                                            uid_feature,
                                            encrypted_cred,
                                            field7_unknown: 0,
                                            field8_unknown: encrypted_request,
                                        });
                                        if let Ok(outer) = encode_protocol_miconnect_frame(1, 0, logi_conn_id, &sync_info, None) {
                                            if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                let _ = self.write_payload(&packet).await;
                                            }
                                        }
                                    }
                                } else if let Ok(outer) = encode_protocol_miconnect_frame(1, 0, logi_conn_id, &request_inner, None) {
                                    if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                        let _ = self.write_payload(&packet).await;
                                    }
                                }
                            }
                            continue;
                        }
                        None
                    }
                }) else {
                    break;
                };
                debug!(%self.address, bytes = data.len(), hex = hex::encode(&data), "Received notification payload on GATT notify");
                let Some(raw_payload) = frame_reassembler.feed(&data) else {
                    continue;
                };
                let payload = if raw_payload.len() >= 4 && (raw_payload[1] == 0x04 || raw_payload[0] == 0x09 || raw_payload[0] == 0x11) {
                    &raw_payload[4..]
                } else {
                    crate::continuity::channel_rpc::unwrap_channel_packet(&raw_payload).unwrap_or(&raw_payload)
                };
                debug!(%self.address, bytes = payload.len(), hex = hex::encode(payload), "Processing GATT channel payload");

                let unsealed_buf;
                let channel_bytes = if let Ok((_dest, false, user_data)) = decode_phys_reuse_payload_v2(payload) {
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

                // 0. Check if this is a Networking module payload (TrustedDeviceInfoFrame exchange on 00150323)
                if let Ok((PayloadModule::Networking, net_body)) =
                    decode_typed_module_payload(channel_bytes)
                {
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        match exchange {
                            DeviceInfoExchange::Request { device } => {
                                info!(
                                    %self.address,
                                    peer_ip = %device.ip,
                                    peer_kcp_port = device.kcp_port,
                                    peer_name = %device.device_name,
                                    "Received phone TrustedDeviceInfoFrame request over BLE GATT 00150323!"
                                );
                                learned_peer_device_info = Some(device);
                                if let (Some(dev_info), Some(keys)) =
                                    (local_device_info, active_d2d_keys.as_ref())
                                {
                                    let dest_id = if mc_peer_logical_id != 0 {
                                        mc_peer_logical_id
                                    } else {
                                        peer_logical_id
                                    };
                                    if let Ok(reply_body) =
                                        build_device_info_reply(0, Some(dev_info.clone()))
                                    {
                                        if let Ok(mod_payload) = encode_typed_module_payload(
                                            PayloadModule::Networking,
                                            &reply_body,
                                        ) {
                                            if let Ok(connected) = encode_connected_module_payload_v2(
                                                dest_id,
                                                &mod_payload,
                                                keys,
                                            ) {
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
                                if let Some(done_text) = got_clipboard_text.take() {
                                    return Some(done_text);
                                }
                            }
                            DeviceInfoExchange::Reply { result: 0, device: Some(device) } => {
                                info!(
                                    %self.address,
                                    peer_ip = %device.ip,
                                    peer_ssid = %device.ssid,
                                    peer_kcp_port = device.kcp_port,
                                    wifi_switch = device.wifi_switch,
                                    wifi_status = device.wifi_connect_status,
                                    medium_types = device.medium_types,
                                    peer_name = %device.device_name,
                                    "Received phone TrustedDeviceInfoFrame reply over BLE GATT 00150323!"
                                );
                                learned_peer_device_info = Some(device);
                                if let Some(done_text) = got_clipboard_text.take() {
                                    return Some(done_text);
                                }
                            }
                            _ => {}
                        }
                    }
                }

                // 1. Check if this is ChannelProtocol RESPONSE_CREATE_PROXY_CHANNEL or RESPONSE_PEER_PORT
                if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                    if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL || proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                        let server_channel_id = if let Ok(proxy_resp) = ResponseOfCreateProxyChannel::decode(proto.payload) {
                            if proxy_resp.user_security_key.len() == 32 {
                                active_proxy_key = derive_proxy_channel_secret_key(
                                    &client_random,
                                    &proxy_resp.user_security_key,
                                );
                            }
                            proxy_resp.server_channel_id
                        } else if let Ok(peer_port) = ResponseOfPeerPort::decode(proto.payload) {
                            if peer_port.user_security_key.len() == 32 {
                                active_proxy_key = derive_proxy_channel_secret_key(
                                    &client_random,
                                    &peer_port.user_security_key,
                                );
                            }
                            peer_port.server_channel_id
                        } else {
                            0
                        };
                        server_channel_id_for_text = server_channel_id;
                        info!(%self.address, protocol_type = proto.protocol_type, server_channel_id, "Channel/Proxy opened by phone! Derived GenUserSecretKey and sending RequestThumbnailInfo");

                        // 1. Send RequestThumbnailInfo first wrapped in Packet::FromBytes + FragmentUtils + ChannelProtocol
                        let thumb_req = encode_request_thumbnail_info(0);
                        if let Ok(channel_packets) = encode_proxy_channel_business_packets(
                            server_channel_id,
                            &active_proxy_key,
                            &thumb_req,
                        ) {
                            for channel_packet in channel_packets {
                                if let Ok(reuse) = encode_phys_reuse_payload_v2(
                                    peer_logical_id,
                                    false,
                                    &channel_packet,
                                ) {
                                    if let Ok(tp) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                        &reuse,
                                    ) {
                                        info!(%self.address, bytes = tp.len(), "Writing FragmentUtils external_data RequestThumbnailInfo to GATT");
                                        let _ = self.write_payload(&tp).await;
                                    }
                                }
                            }
                        }

                        // 2. Open 00150323 route to sync TrustedDeviceInfoFrame (WLAN IP + KCP port + adv_key)
                        if !mc_route_requested && local_device_info.is_some() {
                            if let (Some(keys), Some((account_uid, cred))) =
                                (active_d2d_keys.as_ref(), local_cred)
                            {
                                sleep(Duration::from_millis(80)).await;
                                mc_route_requested = true;
                                let mc_req = request_inner_frame(LogiConnRequestFrame {
                                    further_confirm: false,
                                    service_name: "00150323".to_string(),
                                    private_data: Vec::new(),
                                    trust_level: 0x10,
                                    timeout: 10_000,
                                    request_conn_type: 2,
                                    field7_enabled: true,
                                    options: Vec::new(),
                                });
                                if let Ok(mc_req_bytes) = encode_logi_conn_inner_frame(&mc_req) {
                                    if let (Ok(encrypted_request), Ok(encrypted_cred)) =
                                        (keys.seal_outbound(&mc_req_bytes), keys.seal_outbound(cred))
                                    {
                                        let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
                                        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                            timeout: 10_000,
                                            trust_level: 0x10,
                                            device_key: learned_peer_key_index,
                                            service_name: "00150323".to_string(),
                                            uid_feature,
                                            encrypted_cred,
                                            field7_unknown: 0,
                                            field8_unknown: encrypted_request,
                                        });
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            2,
                                            0,
                                            logi_conn_id_mc,
                                            &sync_info,
                                            None,
                                        ) {
                                            if let Ok(packet) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                info!(%self.address, key_idx = learned_peer_key_index, "Opening 00150323 SyncInfo route over BLE GATT for TrustedDeviceInfoFrame exchange");
                                                let _ = self.write_payload(&packet).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA && proto.payload.len() >= 4 {
                        // 2. Check if this is ChannelProtocol EXTERNAL_DATA (ResponseThumbnailInfo / ResponseTextContent from phone!)
                        let raw_external_data = &proto.payload[4..];
                        let decoded_business =
                            decode_proxy_channel_business_packet(raw_external_data, &active_proxy_key);
                        let business_data = decoded_business.as_deref().unwrap_or(raw_external_data);
                        if let Some(request) = decode_clipboard_thumbnail_text_request(business_data) {
                            info!(
                                %self.address,
                                sequence_id = request.sequence_id,
                                item_id = request.item_id,
                                mime_type = request.mime_type,
                                "Thumbnail was truncated, requesting full text content"
                            );
                            pending_text_request = Some(request);
                            let req_text = encode_request_text_content(
                                request.sequence_id,
                                request.item_id,
                                request.mime_type,
                            );
                            if let Ok(channel_packets) = encode_proxy_channel_business_packets(
                                server_channel_id_for_text,
                                &active_proxy_key,
                                &req_text,
                            ) {
                                for channel_packet in channel_packets {
                                    if let Ok(reuse) = encode_phys_reuse_payload_v2(
                                        peer_logical_id,
                                        false,
                                        &channel_packet,
                                    ) {
                                        if let Ok(tp) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &reuse,
                                        ) {
                                            info!(
                                                %self.address,
                                                channel_id = server_channel_id_for_text,
                                                sequence_id = request.sequence_id,
                                                item_id = request.item_id,
                                                mime_type = request.mime_type,
                                                "Sending FragmentUtils full text content request"
                                            );
                                            let _ = self.write_payload(&tp).await;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        if let Ok(Some(text)) = decode_clipboard_response_full_text(business_data) {
                            if !text.is_empty() {
                                info!(%self.address, len = text.len(), "Successfully received full clipboard text from phone over GATT Channel!");
                                if !mc_route_requested || learned_peer_device_info.is_some() {
                                    return Some(text);
                                }
                                got_clipboard_text = Some(text);
                            }
                        }
                        if let Some(status) = decode_clipboard_response_status(business_data) {
                            if status != 0 {
                                info!(%self.address, status, "Phone reports no clipboard record");
                                if pending_text_request.is_none() {
                                    if !mc_route_requested || learned_peer_device_info.is_some() {
                                        return Some(String::new());
                                    }
                                    if got_clipboard_text.is_none() {
                                        got_clipboard_text = Some(String::new());
                                    }
                                }
                            }
                        }
                    }
                }
                // Check if this payload contains clipboard text directly
                if let Ok(Some(text)) = decode_clipboard_response_full_text(channel_bytes) {
                    if !text.is_empty() {
                        return Some(text);
                    }
                }

                // Check if this payload is a MiConnectFrame (SyncInfo or Response)
                if let Ok(mc) = decode_miconnect_frame(payload) {
                    info!(%self.address, "Received MiConnectFrame from phone");
                    if let Some(v0) = &mc.frame_v0 {
                        if let Some(phys) = &v0.phys_conn_frame {
                            if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                                warn!(%self.address, "Phone sent PhysConn DisconnectRequest over GATT clipboard pull");
                                break;
                            }
                            if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 && !phys_confirmed {
                                phys_confirmed = true;
                                info!(%self.address, "Physical connection confirmed by phone, sending logical SyncInfo");
                                let channel = initial_channel
                                    .clone()
                                    .unwrap_or_else(UniversalClipboardChannelClient::new);
                                client_random = channel.user_security_key();
                                let request_frame = LogiConnRequestFrame {
                                    further_confirm: false,
                                    service_name: "com.milink.service:universalClipboard".to_string(),
                                    private_data: channel.connection_private_data(),
                                    trust_level: 0x10,
                                    timeout: 10_000,
                                    request_conn_type: 2, // ConnectMediumType.BLE = 2
                                    field7_enabled: true,
                                    options: Vec::new(),
                                };
                                let request_inner = request_inner_frame(request_frame);
                                if let Ok(request_inner_bytes) = encode_logi_conn_inner_frame(&request_inner) {
                                    if let (Some(keys), Some(key_idx), Some((account_uid, cred))) = (d2d_keys, peer_key_index, local_cred) {
                                        if let (Ok(encrypted_request), Ok(encrypted_cred)) = (keys.seal_outbound(&request_inner_bytes), keys.seal_outbound(cred)) {
                                            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
                                            let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                                timeout: 10_000,
                                                trust_level: 0x10,
                                                device_key: key_idx,
                                                service_name: "com.milink.service:universalClipboard".to_string(),
                                                uid_feature,
                                                encrypted_cred,
                                                field7_unknown: 0,
                                                field8_unknown: encrypted_request,
                                            });
                                            if let Ok(outer) = encode_protocol_miconnect_frame(1, 0, logi_conn_id, &sync_info, None) {
                                                if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                    info!(%self.address, bytes = packet.len(), "Writing logical SyncInfo packet to GATT");
                                                    let _ = self.write_payload(&packet).await;
                                                }
                                            }
                                        }
                                    } else if let Ok(outer) = encode_protocol_miconnect_frame(1, 0, logi_conn_id, &request_inner, None) {
                                        if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                            info!(%self.address, bytes = packet.len(), "Writing plain logical request packet to GATT");
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                }
                            }
                        }
                        for logi in &v0.logi_conn_frames {
                            if logi.local_id != 0 && logi.remote_id == 1 {
                                peer_logical_id = logi.local_id as u8;
                            }
                            // Handle phone-initiated inbound logical routes over BLE GATT (e.g. MiShare P2P upgrade)
                            if (logi.remote_id == 0 || logi.remote_id == 3)
                                && logi.logi_conn_id != logi_conn_id
                                && logi.logi_conn_id != logi_conn_id_mc
                            {
                                if let (Some(keys), Some((account_uid, cred))) =
                                    (active_d2d_keys.as_ref(), local_cred)
                                {
                                    let in_peer_id = (logi.local_id as u8).max(1);
                                    let in_conn_id = logi.logi_conn_id;
                                    let local_ip = local_device_info
                                        .map(|d| d.ip.as_str())
                                        .unwrap_or("");
                                    if let Ok(in_frame) =
                                        decode_protocol_logical_frame(logi, Some(keys))
                                    {
                                        match &in_frame.frame {
                                            Some(logi_conn_inner_frame::Frame::SyncInfo(si)) => {
                                                info!(
                                                    %self.address,
                                                    in_conn_id,
                                                    svc = %si.service_name,
                                                    "Accepted phone-initiated SyncInfo over BLE GATT"
                                                );
                                                if let Ok(recip) =
                                                    crate::continuity::session::shared_routes::encode_quick_reciprocal_sync_info(
                                                        3,
                                                        in_peer_id,
                                                        in_conn_id,
                                                        account_uid,
                                                        &si.service_name,
                                                        learned_peer_key_index.max(1),
                                                        cred,
                                                        keys,
                                                        si.timeout,
                                                        si.trust_level,
                                                    )
                                                {
                                                    if let Ok(pkt) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &recip,
                                                    ) {
                                                        let _ = self.write_payload(&pkt).await;
                                                    }
                                                }
                                                if let Ok(pt) = keys.open_inbound(&si.field8_unknown) {
                                                    if let Ok(emb_inner) =
                                                        decode_logi_conn_inner_frame(&pt)
                                                    {
                                                        if let Some(
                                                            logi_conn_inner_frame::Frame::Request(
                                                                req,
                                                            ),
                                                        ) = emb_inner.frame
                                                        {
                                                            crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                                                                in_conn_id,
                                                                &req.private_data,
                                                                &req.service_name,
                                                            );
                                                            let needs_p2p =
                                                                req.request_conn_type == 32
                                                                    || emb_inner
                                                                        .upgrade
                                                                        .as_ref()
                                                                        .is_some_and(|u| {
                                                                            u.server_query.is_some()
                                                                        });
                                                            let mut resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                                crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                                    status: 0,
                                                                    private_data: Vec::new(),
                                                                    field3_enabled: true,
                                                                    tunnel_capacity: None,
                                                                    description: String::new(),
                                                                },
                                                            );
                                                            if needs_p2p {
                                                                resp.upgrade = Some(crate::platform::wifi_p2p::build_p2p_upgrade_reply_for_query(
                                                                    emb_inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                                                    local_ip,
                                                                ));
                                                            }
                                                            if let Ok(outer) =
                                                                encode_protocol_miconnect_frame(
                                                                    3,
                                                                    in_peer_id,
                                                                    in_conn_id,
                                                                    &resp,
                                                                    Some(keys),
                                                                )
                                                            {
                                                                if let Ok(pkt) = encode_trans_packet(
                                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                                    &outer,
                                                                ) {
                                                                    let _ = self
                                                                        .write_payload(&pkt)
                                                                        .await;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            Some(logi_conn_inner_frame::Frame::Request(req)) => {
                                                crate::platform::wifi_p2p::register_pending_p2p_channel_server(
                                                    in_conn_id,
                                                    &req.private_data,
                                                    &req.service_name,
                                                );
                                                let needs_p2p = req.request_conn_type == 32
                                                    || in_frame
                                                        .upgrade
                                                        .as_ref()
                                                        .is_some_and(|u| u.server_query.is_some());
                                                let mut resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                    crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                        status: 0,
                                                        private_data: Vec::new(),
                                                        field3_enabled: true,
                                                        tunnel_capacity: None,
                                                        description: String::new(),
                                                    },
                                                );
                                                if needs_p2p {
                                                    resp.upgrade = Some(crate::platform::wifi_p2p::build_p2p_upgrade_reply_for_query(
                                                        in_frame.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                                        local_ip,
                                                    ));
                                                }
                                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                                    3,
                                                    in_peer_id,
                                                    in_conn_id,
                                                    &resp,
                                                    Some(keys),
                                                ) {
                                                    if let Ok(pkt) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &outer,
                                                    ) {
                                                        let _ = self.write_payload(&pkt).await;
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                        if let Some(ref upg) = in_frame.upgrade {
                                            if let Some(ref avail) = upg.server_available {
                                                info!(
                                                    %self.address,
                                                    in_conn_id,
                                                    "Received P2P ServerAvailable over BLE GATT; spawning P2P client worker"
                                                );
                                                crate::platform::wifi_p2p::spawn_p2p_client_upgrade_worker(
                                                    avail.clone(),
                                                    3,
                                                    in_peer_id,
                                                    in_conn_id,
                                                    local_short_id
                                                        .clone()
                                                        .unwrap_or_else(|| "442F39E7".to_string()),
                                                    local_device_info
                                                        .map(|d| d.device_id.clone())
                                                        .unwrap_or_default(),
                                                    local_device_info
                                                        .map(|d| d.device_name.clone())
                                                        .unwrap_or_else(|| "Linux PC".to_string()),
                                                    account_uid.clone(),
                                                    keys.clone(),
                                                    None,
                                                    crate::continuity::channel_rpc::OutboundClipboardHistory::new(),
                                                );
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            if let Ok(inner) = decode_protocol_logical_frame(logi, active_d2d_keys.as_ref()) {
                                match &inner.frame {
                                    Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                        if logi.remote_id == 2 {
                                            mc_peer_logical_id = logi.local_id as u8;
                                            info!(%self.address, status = resp.status, mc_peer_logical_id, "Received LogiConnResponse for 00150323! Acknowledging and sending TrustedDeviceInfoFrame");
                                            let ack_inner = response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                                2,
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
                                                    if let Ok(req_body) = build_device_info_sync(dev_info.clone()) {
                                                        if let Ok(mod_payload) = encode_typed_module_payload(
                                                            PayloadModule::Networking,
                                                            &req_body,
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
                                        } else {
                                            info!(%self.address, status = resp.status, "Received LogiConnResponse from phone");
                                            let ack_inner = response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &ack_inner, active_d2d_keys.as_ref()) {
                                                if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                    let _ = self.write_payload(&packet).await;
                                                }
                                            }
                                            info!(%self.address, "LogiConnResponse acknowledged, awaiting ResponseOfPeerPort");
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                        info!(%self.address, key_index = auth.key_index, "Received AuthHandshake from phone, continuing SameAccount handshake");
                                        if auth.key_index != 0 {
                                            learned_peer_key_index = auth.key_index;
                                        }
                                        if let Some(hs) = &mut handshake {
                                            if let Ok(next) = hs.handle_server_payload(&auth.data) {
                                                if let Some(reply_data) = next {
                                                    let auth_reply = auth_handshake_inner_frame(AuthHandshakeFrame {
                                                        key_index: learned_peer_key_index,
                                                        data: reply_data,
                                                    });
                                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &auth_reply, None) {
                                                        if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                            let _ = self.write_payload(&packet).await;
                                                        }
                                                    }
                                                }
                                            }
                                            if hs.phase() == SameAccountClientPhase::Complete {
                                                info!(%self.address, peer_key_index = learned_peer_key_index, "SameAccount handshake complete! Derived session key");
                                                if let Some(sk) = hs.session_key() {
                                                    learned_session_key = Some((*sk, learned_peer_key_index));
                                                    let keys = DirectionalD2dKeys::from_shared_session_key(*sk);
                                                    let channel = UniversalClipboardChannelClient::new();
                                                    client_random = channel.user_security_key();
                                                    let request_frame = LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: "com.milink.service:universalClipboard".to_string(),
                                                        private_data: channel.connection_private_data(),
                                                        trust_level: 0x10,
                                                        timeout: 10_000,
                                                        request_conn_type: 2,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    };
                                                    let request_inner = request_inner_frame(request_frame);
                                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &request_inner, Some(&keys)) {
                                                        if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                            info!(%self.address, bytes = packet.len(), "Writing authenticated LogiConnRequest to GATT");
                                                            let _ = self.write_payload(&packet).await;
                                                        }
                                                    }
                                                    active_d2d_keys = Some(keys);
                                                }
                                            }
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                        if sync_info.device_key == 0 {
                                            info!(%self.address, "Received reciprocal SyncInfo from phone, starting SameAccount DeviceAuth");
                                            if let Some(hs) = &mut handshake {
                                                if hs.phase() == SameAccountClientPhase::NotStarted {
                                                    if let Ok(first_auth_payload) = hs.start() {
                                                        let auth_frame = auth_handshake_inner_frame(AuthHandshakeFrame {
                                                            key_index: 1,
                                                            data: first_auth_payload,
                                                        });
                                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &auth_frame, None) {
                                                            if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                                info!(%self.address, bytes = packet.len(), "Writing first DeviceAuth handshake packet to GATT");
                                                                let _ = self.write_payload(&packet).await;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            info!(%self.address, device_key = sync_info.device_key, "Phone accepted Quick-Connect SyncInfo");
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    if let Some(v0) = mc.frame_v0 {
                        for logi in v0.logi_conn_frames {
                            if let Ok(Some(text)) = decode_clipboard_response_text(&logi.data) {
                                if !text.is_empty() {
                                    return Some(text);
                                }
                            }
                        }
                    }
                }

                let _ = adv_keys;
            }
            got_clipboard_text
        })
        .await;

        let text_opt = match text_opt {
            Ok(opt) => opt,
            Err(_) => {
                if server_channel_id_for_text != 0
                    || learned_session_key.is_some()
                    || learned_peer_device_info.is_some()
                {
                    return Ok((String::new(), learned_session_key, learned_peer_device_info));
                }
                bail!(
                    "Timeout waiting for ResponseThumbnailInfo from {}",
                    self.address
                );
            }
        };

        if let Some(text) = text_opt {
            if !text.is_empty() {
                info!(%self.address, text_len = text.len(), "Successfully retrieved long text via GATT");
            }
            return Ok((text, learned_session_key, learned_peer_device_info));
        }

        if pending_text_request.is_none()
            && (learned_peer_device_info.is_some() || learned_session_key.is_some())
        {
            return Ok((String::new(), learned_session_key, learned_peer_device_info));
        }

        // 5. If thumbnail was empty or truncated, request the full item using
        // the sequence/item/MIME code advertised by the thumbnail.
        let request = pending_text_request.unwrap_or(ClipboardTextRequest {
            sequence_id: i32::from(sequence_id),
            item_id: 0,
            mime_type: 0xEC,
        });
        info!(
            %self.address,
            channel_id = server_channel_id_for_text,
            sequence_id = request.sequence_id,
            item_id = request.item_id,
            mime_type = request.mime_type,
            "Sending full text content request"
        );
        let req_text_bytes = encode_request_text_content(
            request.sequence_id,
            request.item_id,
            request.mime_type,
        );
        if let Ok(channel_packets) = encode_proxy_channel_business_packets(
            server_channel_id_for_text,
            &active_proxy_key,
            &req_text_bytes,
        ) {
            for channel_packet in channel_packets {
                if let Ok(reuse_payload) =
                    encode_phys_reuse_payload_v2(peer_logical_id, false, &channel_packet)
                {
                    if let Ok(trans_packet) =
                        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reuse_payload)
                    {
                        let _ = self.write_payload(&trans_packet).await;
                    }
                }
            }
        }
        frame_reassembler.clear();
        let text_fallback = timeout(Duration::from_secs(2), async {
            while let Some(data) = notify_stream.next().await {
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
                let unwrapped = if let Ok((_dest, false, user_data)) =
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
                    decode_typed_module_payload(unwrapped)
                {
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        match exchange {
                            DeviceInfoExchange::Request { device }
                            | DeviceInfoExchange::Reply {
                                result: 0,
                                device: Some(device),
                            } => {
                                info!(
                                    %self.address,
                                    peer_ip = %device.ip,
                                    peer_kcp_port = device.kcp_port,
                                    peer_name = %device.device_name,
                                    "Received phone TrustedDeviceInfoFrame over BLE GATT 00150323!"
                                );
                                learned_peer_device_info = Some(device);
                            }
                            _ => {}
                        }
                    }
                }
                if let Ok(proto) = decode_channel_protocol(unwrapped) {
                    if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                        && proto.payload.len() >= 4
                    {
                        let raw_external_data = &proto.payload[4..];
                        let decoded_business =
                            decode_proxy_channel_business_packet(raw_external_data, &active_proxy_key);
                        let business_data = decoded_business.as_deref().unwrap_or(raw_external_data);
                        if let Some(status) = decode_clipboard_response_status(business_data) {
                            info!(%self.address, status, "Full text content response status");
                            if status != 0 {
                                return Some(String::new());
                            }
                        }
                        if let Ok(Some(text)) = decode_clipboard_response_full_text(business_data)
                        {
                            if !text.is_empty() {
                                info!(%self.address, len = text.len(), "Received full text content over GATT Channel!");
                                return Some(text);
                            }
                        }
                    }
                }
                if let Ok(Some(text)) = decode_clipboard_response_text(unwrapped) {
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
                for (key, _) in adv_keys {
                    let decryptor = AdvertisingEncryptor::new(key, 1);
                    if let Some(pt) = decryptor.decrypt_fcc0_payload(unwrapped) {
                        if let Ok(Some(text)) = decode_clipboard_response_text(&pt) {
                            if !text.is_empty() {
                                return Some(text);
                            }
                        }
                    }
                    if let Some(pt) = decryptor.decrypt(unwrapped) {
                        if let Ok(Some(text)) = decode_clipboard_response_text(&pt) {
                            if !text.is_empty() {
                                return Some(text);
                            }
                        }
                    }
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        if let Some(text) = text_fallback {
            return Ok((text, learned_session_key, learned_peer_device_info));
        }
        if server_channel_id_for_text != 0 || learned_session_key.is_some() || learned_peer_device_info.is_some() {
            return Ok((String::new(), learned_session_key, learned_peer_device_info));
        }

        bail!(
            "Failed to extract clipboard text from GATT response on {}",
            self.address
        )
    }

    /// One-shot helper to connect, perform handshake, and pull long text.
    pub async fn fetch_long_text(
        adapter: Arc<Adapter>,
        addr: Address,
        sequence_id: u8,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
    ) -> Result<String> {
        let (text, _) = Self::fetch_long_text_with_key(
            adapter,
            addr,
            sequence_id,
            d2d_keys,
            peer_key_index,
            local_cred,
            identity,
            adv_keys,
        )
        .await?;
        Ok(text)
    }

    /// One-shot helper returning both the pulled clipboard text and any newly negotiated D2D key.
    pub async fn fetch_long_text_with_key(
        adapter: Arc<Adapter>,
        addr: Address,
        sequence_id: u8,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
    ) -> Result<(String, Option<([u8; 32], u32)>)> {
        let (text, learned_key, _peer_info) = Self::fetch_long_text_with_key_and_device_info(
            adapter,
            addr,
            sequence_id,
            d2d_keys,
            peer_key_index,
            local_cred,
            identity,
            adv_keys,
            None,
        )
        .await?;
        Ok((text, learned_key))
    }

    /// One-shot helper returning `(text, learned_d2d_key, learned_peer_device_info)`.
    pub async fn fetch_long_text_with_key_and_device_info(
        adapter: Arc<Adapter>,
        addr: Address,
        sequence_id: u8,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        local_device_info: Option<TrustedDeviceInfoFrame>,
    ) -> Result<(String, Option<([u8; 32], u32)>, Option<TrustedDeviceInfoFrame>)> {
        if is_high_priority_gatt_pending() {
            bail!("Skipped background BLE clipboard pull while interactive GATT task is pending");
        }
        let _session_guard = GATT_SESSION_MUTEX.lock().await;
        if is_high_priority_gatt_pending() {
            bail!("Aborted background BLE clipboard pull to yield to interactive GATT task");
        }
        let mut last_err = None;
        for attempt in 0..2 {
            let client = match Self::connect(&adapter, addr).await {
                Ok(c) => c,
                Err(err) => {
                    last_err = Some(err);
                    if attempt == 0 {
                        sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    break;
                }
            };
            let res = client
                .pull_long_text_with_key_and_device_info(
                    sequence_id,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    adv_keys,
                    local_device_info.as_ref(),
                )
                .await;
            match res {
                Ok(val) => return Ok(val),
                Err(err) => {
                    let msg = format!("{err:#}");
                    last_err = Some(err);
                    if attempt == 0
                        && (msg.contains("Not Connected")
                            || msg.contains("Not connected")
                            || msg.contains("DisconnectRequest"))
                    {
                        sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("BLE GATT clipboard pull failed")))
    }

}
