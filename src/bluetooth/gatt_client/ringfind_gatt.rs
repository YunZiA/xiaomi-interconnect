//! BLE GATT RingFind (`com.milink.service:shared_channel`) device alert operations.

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
    decode_phys_reuse_payload_v2, disconnect_inner_frame, encode_logi_conn_inner_frame,
    encode_phys_reuse_payload_v2, logi_conn_inner_frame, request_inner_frame,
    response_ack_inner_frame, sync_info_inner_frame, AuthHandshakeFrame, DeviceInfo,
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
use crate::services::ringfind::packet::{ring_state, RingFindPacket};
use crate::services::shared_channel::protocol::{unwrap_caller_payload, CALLER_RINGFIND_RESPONSE};
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tracing::info;

fn decode_ringfind_response(data: &[u8]) -> Option<RingFindPacket> {
    let (caller_id, payload) = unwrap_caller_payload(data)?;
    if caller_id != CALLER_RINGFIND_RESPONSE {
        return None;
    }
    RingFindPacket::decode(payload)
        .ok()
        .filter(|packet| matches!(packet, RingFindPacket::Response { .. }))
}

fn is_stop_or_abort_response(packet: &RingFindPacket) -> bool {
    packet.is_stop_service_signal()
        || matches!(
            packet,
            RingFindPacket::Response { status, .. }
                if *status == ring_state::IDLE || ring_state::user_message(*status).is_some()
        )
}

#[cfg(test)]
mod tests {
    use super::{decode_ringfind_response, is_stop_or_abort_response};

    #[test]
    fn stop_and_error_responses_close_the_ble_session() {
        for response in [
            &[0x06, 0x01, 0x02, 0x65][..],
            &[0x06, 0x01, 0x01, 0xC9][..],
            &[0x06, 0x01, 0x04, 0x01, 0x30][..],
        ] {
            let packet = decode_ringfind_response(response).expect("RingFind response");
            assert!(is_stop_or_abort_response(&packet));
        }

        let ringing =
            decode_ringfind_response(&[0x06, 0x01, 0x01, 0x64]).expect("ringing response");
        assert!(!is_stop_or_abort_response(&ringing));
        assert!(decode_ringfind_response(&[0x03, 0x01, 0x02, 0x65]).is_none());
    }
}

impl GattClient {
    /// Send a RingFind (`StartRing` / `StopRing`) command to a Xiaomi phone over BLE GATT
    /// (`com.milink.service:shared_channel` + `ResponseOfCreateProxyChannel`).
    pub async fn send_ringfind_command(
        adapter: Arc<Adapter>,
        addr: Address,
        local_device_name: &str,
        ring_payload: Vec<u8>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        ringfind_impl: Arc<crate::services::ringfind::service::RingFindShareChannelImpl>,
    ) -> Result<Option<([u8; 32], u32)>> {
        let _prio_guard = HighPriorityGattGuard::enter();
        let _session_guard = gatt_session_lock(addr).lock_owned().await;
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
                .send_ringfind_command_inner(
                    local_device_name,
                    &ring_payload,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    local_device_info.as_ref(),
                    Arc::clone(&ringfind_impl),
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
                            || msg.contains("DisconnectRequest")
                            || msg.contains("timed out"))
                    {
                        sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("BLE GATT RingFind command failed")))
    }

    async fn send_ringfind_command_inner(
        &self,
        local_device_name: &str,
        ring_payload: &[u8],
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        ringfind_impl: Arc<crate::services::ringfind::service::RingFindShareChannelImpl>,
    ) -> Result<Option<([u8; 32], u32)>> {
        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .context("Failed to subscribe to notify stream for BLE RingFind")?;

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
        let service_name = "com.milink.service:shared_channel".to_string();
        let mc_service_name = "00150323".to_string();
        let request_frame = LogiConnRequestFrame {
            further_confirm: true,
            service_name: service_name.clone(),
            private_data: channel.ble_connection_private_data_for_app("com.milink.service"),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2,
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
                (service_name.clone(), 0x10, &request_inner_bytes)
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            LogiConnSyncInfoFrame {
                timeout: 10_000,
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
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.cloned();
        let mut learned_session_key: Option<([u8; 32], u32)> = None;
        let logi_conn_id_mc = {
            use rand::Rng;
            loop {
                let v = rand::rng().next_u32() & 0x7FFF_FFFF;
                if v > 100 {
                    break v;
                }
            }
        };
        let mut logi_conn_id = logi_conn_id_mc.wrapping_add(1).max(101);
        let mut sc_local_id = 2_u8;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut phys_confirmed = false;
        let mut sc_route_requested = !open_mc_first;
        let mut sc_confirmed = false;
        let mut sc_retry_sent = false;
        let mut awaiting_sc_confirm_since: Option<std::time::Instant> = None;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut frame_reassembler = GattFrameReassembler::new();
        let mut payload_sent_at: Option<std::time::Instant> = None;
        let mut stop_sent_at: Option<std::time::Instant> = None;
        let mut active_server_channel_id: u32 = 0;

        loop {
            let wait_dur = if !phys_confirmed {
                Duration::from_millis(450)
            } else if stop_sent_at.is_some() {
                Duration::from_millis(350)
            } else if payload_sent_at.is_some() {
                Duration::from_millis(80)
            } else if awaiting_sc_confirm_since.is_some() && !sc_retry_sent {
                Duration::from_millis(1600)
            } else {
                Duration::from_secs(6)
            };
            let Some(data) = (match timeout(wait_dur, notify_stream.recv()).await {
                Ok(Some(d)) => Some(d),
                Ok(None) => None,
                Err(_) => {
                    if !phys_confirmed {
                        phys_confirmed = true;
                        info!(%self.address, "PhysConn already in InitialConnectedState; sending logical SyncInfo directly");
                        let (first_local_id, first_conn_id, first_svc, first_trust, first_req_inner, first_req_bytes) =
                            if open_mc_first {
                                (1_u8, logi_conn_id_mc, mc_service_name.clone(), 0x10, &mc_request_inner, &mc_request_inner_bytes)
                            } else {
                                (sc_local_id, logi_conn_id, service_name.clone(), 0x10, &request_inner, &request_inner_bytes)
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
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 10_000,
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
                    if stop_sent_at.is_some()
                        || payload_sent_at
                            .is_some_and(|t| t.elapsed() >= Duration::from_secs(31))
                    {
                        let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                            status: 0,
                            reason: String::new(),
                        });
                        if let Ok(fb) = encode_protocol_miconnect_frame(
                            sc_local_id,
                            peer_logical_id,
                            logi_conn_id,
                            &disc,
                            None,
                        ) {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &fb)
                            {
                                let _ = self.write_payload(&pkt).await;
                            }
                        }
                        return Ok(learned_session_key);
                    }
                    if payload_sent_at.is_some() {
                        if !ringfind_impl.is_ringing() && stop_sent_at.is_none() {
                            let ts = chrono::Utc::now().timestamp_millis().to_string();
                            let stop_pkt = crate::services::shared_channel::protocol::wrap_caller_payload(
                                crate::services::shared_channel::protocol::CALLER_RINGFIND,
                                &crate::services::ringfind::packet::RingFindPacket::StopRing {
                                    timestamp: ts,
                                }
                                .encode(),
                            );
                            info!(%self.address, active_server_channel_id, "Sending StopRing over active BLE shared_channel");
                            for pkt in encode_proxy_channel_business_packets(
                                active_server_channel_id,
                                &active_proxy_key,
                                &stop_pkt,
                            )? {
                                let reuse =
                                    encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                                let tp = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                    &reuse,
                                )?;
                                self.write_payload(&tp).await?;
                            }
                            stop_sent_at = Some(std::time::Instant::now());
                        }
                        continue;
                    }
                    if awaiting_sc_confirm_since.is_some() && !sc_retry_sent {
                        sc_retry_sent = true;
                        sc_local_id = 3;
                        logi_conn_id = logi_conn_id.wrapping_add(1).max(101);
                        info!(%self.address, "Retrying BLE shared_channel open after SharedChannelService warm-up");
                        if let (Some(keys), Some((account_uid, cred))) =
                            (active_d2d_keys.as_ref(), local_cred)
                        {
                            if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                keys.seal_outbound(&request_inner_bytes),
                                keys.seal_outbound(cred),
                            ) {
                                let uid_feature =
                                    UidFeatureInfo::for_account_uid(account_uid).ok();
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 10_000,
                                    trust_level: 0x10,
                                    device_key: learned_peer_key_index,
                                    service_name: service_name.clone(),
                                    uid_feature,
                                    encrypted_cred,
                                    field7_unknown: 0,
                                    field8_unknown: encrypted_request,
                                });
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    sc_local_id,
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
                        continue;
                    }
                    None
                }
            }) else {
                break;
            };
            let Some(raw_payload) = frame_reassembler.feed(&data) else {
                continue;
            };
            let payload = if let Ok(tp) = decode_trans_packet(&raw_payload) {
                tp.payload
            } else if raw_payload.len() >= 4
                && (raw_payload[1] == 0x04 || raw_payload[0] == 0x09 || raw_payload[0] == 0x11)
            {
                &raw_payload[4..]
            } else {
                crate::continuity::channel_rpc::unwrap_channel_packet(&raw_payload)
                    .unwrap_or(&raw_payload)
            };

            let unsealed_buf;
            let channel_bytes =
                if let Ok((_dest, false, user_data)) = decode_phys_reuse_payload_v2(payload) {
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
                    if let DeviceInfoExchange::Request { device } = exchange {
                        info!(%self.address, peer_name = %device.device_name, "BLE RingFind received phone TrustedDeviceInfoFrame request");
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
                                    if let Ok(connected) = encode_connected_module_payload_v2(
                                        mc_peer_logical_id,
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
                    }
                    if !sc_route_requested {
                        sc_route_requested = true;
                        awaiting_sc_confirm_since = Some(std::time::Instant::now());
                        if let (Some(keys), Some((account_uid, cred))) =
                            (active_d2d_keys.as_ref(), local_cred)
                        {
                            if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                keys.seal_outbound(&request_inner_bytes),
                                keys.seal_outbound(cred),
                            ) {
                                let uid_feature =
                                    UidFeatureInfo::for_account_uid(account_uid).ok();
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 10_000,
                                    trust_level: 0x10,
                                    device_key: learned_peer_key_index,
                                    service_name: service_name.clone(),
                                    uid_feature,
                                    encrypted_cred,
                                    field7_unknown: 0,
                                    field8_unknown: encrypted_request,
                                });
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    sc_local_id,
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
                    let mut server_channel_id = 0_u32;
                    if let Ok(proxy_resp) = ResponseOfCreateProxyChannel::decode(proto.payload) {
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
                    active_server_channel_id = server_channel_id;
                    info!(%self.address, server_channel_id, "BLE shared_channel opened by phone! Sending RingFind packet");
                    for pkt in encode_proxy_channel_business_packets(
                        server_channel_id,
                        &active_proxy_key,
                        ring_payload,
                    )? {
                        let reuse = encode_phys_reuse_payload_v2(peer_logical_id, false, &pkt)?;
                        let tp = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reuse)?;
                        self.write_payload(&tp).await?;
                    }
                    payload_sent_at = Some(std::time::Instant::now());
                    continue;
                } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                    && proto.payload.len() >= 4
                {
                    let raw_ext = &proto.payload[4..];
                    let decoded = decode_proxy_channel_business_packet(raw_ext, &active_proxy_key);
                    let business = decoded.as_deref().unwrap_or(raw_ext);
                    info!(%self.address, reply_hex = %hex::encode(business), "Received BLE shared_channel RingFind reply from phone!");
                    let ringfind_response = decode_ringfind_response(business);
                    if let Some(RingFindPacket::Response { method, status }) =
                        ringfind_response.as_ref()
                    {
                        ringfind_impl.record_peer_response(*method, *status);
                    }
                    let is_stop_or_abort = ringfind_response
                        .as_ref()
                        .is_some_and(is_stop_or_abort_response);
                    if stop_sent_at.is_some() || is_stop_or_abort {
                        ringfind_impl.stop_ring();
                        let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                            status: 0,
                            reason: String::new(),
                        });
                        if let Ok(fb) = encode_protocol_miconnect_frame(
                            sc_local_id,
                            peer_logical_id,
                            logi_conn_id,
                            &disc,
                            None,
                        ) {
                            if let Ok(pkt) =
                                encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &fb)
                            {
                                let _ = self.write_payload(&pkt).await;
                            }
                        }
                        return Ok(learned_session_key);
                    }
                }
            }

            if let Ok(mc) = decode_miconnect_frame(payload) {
                if let Some(v0) = &mc.frame_v0 {
                    if let Some(phys) = &v0.phys_conn_frame {
                        if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                            bail!("Phone sent PhysConn DisconnectRequest during BLE RingFind");
                        }
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 && !phys_confirmed {
                            phys_confirmed = true;
                            let (first_local_id, first_conn_id, first_svc, first_trust, first_req_inner, first_req_bytes) =
                                if open_mc_first {
                                    (1_u8, logi_conn_id_mc, mc_service_name.clone(), 0x10, &mc_request_inner, &mc_request_inner_bytes)
                                } else {
                                    (sc_local_id, logi_conn_id, service_name.clone(), 0x10, &request_inner, &request_inner_bytes)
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
                                    let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                        timeout: 10_000,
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
                    for logi in &v0.logi_conn_frames {
                        let is_mc_frame = open_mc_first
                            && (logi.remote_id == 1
                                || logi.logi_conn_id == logi_conn_id_mc
                                || (logi.remote_id == 0 && !sc_route_requested));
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
                            match &inner.frame {
                                Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                    info!(%self.address, status = resp.status, remote_id = logi.remote_id, local_id = logi.local_id, "BLE RingFind received LogiConnResponse");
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
                                                                let _ =
                                                                    self.write_payload(&tp).await;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else if resp.status == 0 {
                                        sc_confirmed = true;
                                        awaiting_sc_confirm_since = None;
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        let route_local_id = (logi.remote_id as u8).max(2);
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            route_local_id,
                                            peer_logical_id,
                                            logi.logi_conn_id,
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
                                                sc_local_id
                                            };
                                            let route_peer_id = (logi.local_id as u8).max(1);
                                            let route_conn_id = logi.logi_conn_id;
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                                route_local_id,
                                                route_peer_id,
                                                route_conn_id,
                                                &auth_reply,
                                                None,
                                            ) {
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
                                                learned_session_key =
                                                    Some((*sk, learned_peer_key_index));
                                                let keys =
                                                    DirectionalD2dKeys::from_shared_session_key(
                                                        *sk,
                                                    );
                                                let route_local_id = if is_mc_frame {
                                                    1
                                                } else if logi.remote_id != 0 {
                                                    logi.remote_id as u8
                                                } else {
                                                    sc_local_id
                                                };
                                                let route_peer_id = (logi.local_id as u8).max(1);
                                                let route_conn_id = logi.logi_conn_id;
                                                let req_in = if open_mc_first && route_local_id == 1
                                                {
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
                                                    awaiting_sc_confirm_since =
                                                        Some(std::time::Instant::now());
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: service_name.clone(),
                                                        private_data: channel
                                                            .ble_connection_private_data_for_app(
                                                                "com.milink.service",
                                                            ),
                                                        trust_level: 0x10,
                                                        timeout: 10_000,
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
                                                        let _ = self.write_payload(&packet).await;
                                                    }
                                                }
                                                active_d2d_keys = Some(keys);
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                    info!(%self.address, device_key = sync_info.device_key, svc = %sync_info.service_name, remote_id = logi.remote_id, local_id = logi.local_id, "BLE RingFind received LogiConnSyncInfo");
                                    if sync_info.device_key == 0 {
                                        awaiting_sc_confirm_since = None;
                                        if handshake.as_ref().is_none_or(|hs| {
                                            hs.phase() != SameAccountClientPhase::NotStarted
                                        }) {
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
                                                    let route_local_id = if is_mc_frame {
                                                        1
                                                    } else if logi.remote_id != 0 {
                                                        logi.remote_id as u8
                                                    } else {
                                                        sc_local_id
                                                    };
                                                    let route_peer_id =
                                                        (logi.local_id as u8).max(1);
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
                                                            let _ =
                                                                self.write_payload(&packet).await;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else if logi.remote_id >= 2 && !sc_confirmed {
                                        awaiting_sc_confirm_since = Some(std::time::Instant::now());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        if payload_sent_at.is_none() {
            bail!("BLE GATT RingFind timed out before sending payload");
        }
        Ok(learned_session_key)
    }
}
