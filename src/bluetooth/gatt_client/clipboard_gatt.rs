//! BLE GATT Universal Clipboard (`com.milink.service:universalClipboard`) operations.

use anyhow::{bail, Context, Result};
use super::{
    is_high_priority_gatt_pending, gatt_session_lock, GattClient, GattFrameReassembler,
};
use super::clipboard_priority::BackgroundTicket;
use super::GattNotifications;
use crate::bluetooth::bluez_adapter::{Adapter, Address};
use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_clipboard_response_full_text, decode_clipboard_response_status,
    decode_clipboard_response_text, decode_clipboard_thumbnail_text_request,
    decode_proxy_channel_business_packet, derive_proxy_channel_secret_key,
    encode_proxy_channel_business_packets, encode_request_text_content,
    encode_request_thumbnail_info, ClipboardTextRequest, ResponseOfCreateProxyChannel,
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
    encode_logi_conn_inner_frame, encode_phys_reuse_payload_v2,
    logi_conn_inner_frame, request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
    AuthHandshakeFrame, DeviceInfo,
    LogiConnRequestFrame, LogiConnResponseAckFrame,
    LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions, PhysConnFrameType,
    PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::{
    build_adv_key_sync, build_device_info_reply, build_device_info_sync, build_device_offline_notify,
    parse_adv_key_exchange, parse_device_info_exchange, AdvKeyExchange, DeviceInfoExchange,
    TrustedDeviceInfoFrame,
};
use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

#[derive(Debug)]
struct ClipboardGattTransportFailure;

impl std::fmt::Display for ClipboardGattTransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BLE GATT clipboard transport failure")
    }
}

impl std::error::Error for ClipboardGattTransportFailure {}

#[derive(Debug)]
struct ClipboardPollPreempted;

impl std::fmt::Display for ClipboardPollPreempted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BLE clipboard background poll preempted by an advertised update")
    }
}

impl std::error::Error for ClipboardPollPreempted {}

pub(crate) fn is_clipboard_poll_preempted(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ClipboardPollPreempted>().is_some()
}

async fn clipboard_poll_interrupted(ticket: Option<&mut BackgroundTicket>) -> bool {
    if let Some(ticket) = ticket {
        tokio::select! {
            biased;
            _ = ticket.interrupted() => true,
            _ = std::future::ready(()) => false,
        }
    } else {
        false
    }
}

/// WinRT 连接或订阅不可中途取消；失败后仍须识别期间到达的紧急广播。
async fn prioritize_clipboard_error(
    err: anyhow::Error,
    ticket: Option<&mut BackgroundTicket>,
) -> anyhow::Error {
    if !is_clipboard_poll_preempted(&err) && clipboard_poll_interrupted(ticket).await {
        ClipboardPollPreempted.into()
    } else {
        err
    }
}

fn require_proxy_channel(channel_id: u32) -> Result<u32> {
    if channel_id == 0 {
        bail!("phone did not establish a valid clipboard proxy channel");
    }
    Ok(channel_id)
}

fn decode_proxy_response(protocol_type: u8, payload: &[u8]) -> Result<(u32, Vec<u8>)> {
    let (channel_id, key) = if protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL {
        let response = ResponseOfCreateProxyChannel::decode(payload)
            .context("decode clipboard proxy channel response")?;
        // 手机的代理响应在字段 4 为 1 时仍可成功取回正文，不能按 peer-port 状态解释。
        (response.server_channel_id, response.user_security_key)
    } else {
        let response = ResponseOfPeerPort::decode(payload)
            .context("decode clipboard peer port response")?;
        if response.status != 0 {
            bail!("phone rejected clipboard peer port (status {})", response.status);
        }
        (response.server_channel_id, response.user_security_key)
    };
    Ok((require_proxy_channel(channel_id)?, key))
}

fn is_clipboard_transport_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ClipboardGattTransportFailure>().is_some()
}

impl GattClient {
    fn clipboard_transport_error(&self, err: anyhow::Error) -> anyhow::Error {
        #[cfg(target_os = "windows")]
        self.link.invalidate();
        err.context(ClipboardGattTransportFailure)
    }

    async fn recv_clipboard_notification(
        &self,
        stream: &mut GattNotifications,
        ticket: Option<&mut BackgroundTicket>,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(ticket) = ticket {
            let data = tokio::select! {
                biased;
                _ = ticket.interrupted() => None,
                data = stream.recv() => Some(data),
            };
            if let Some(data) = data {
                return Ok(data);
            }
            stream.stop_forwarder().await;
            return Err(self.clipboard_transport_error(ClipboardPollPreempted.into()));
        }
        Ok(stream.recv().await)
    }

    async fn write_clipboard_packet(&self, packet: &[u8], operation: &'static str) -> Result<()> {
        self.write_payload(packet)
            .await
            .map_err(|err| self.clipboard_transport_error(err.context(operation)))
    }

    async fn send_clipboard_business_request(
        &self,
        channel_id: u32,
        peer_logical_id: u8,
        key: &[u8; 32],
        request: &[u8],
    ) -> Result<()> {
        let channel_id = require_proxy_channel(channel_id)?;
        let packets = encode_proxy_channel_business_packets(channel_id, key, request)
            .context("encode clipboard proxy request")?;
        for packet in packets {
            let reuse = encode_phys_reuse_payload_v2(peer_logical_id, false, &packet)
                .context("encode clipboard logical payload")?;
            let trans_packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &reuse)
                .context("encode clipboard transport packet")?;
            self.write_clipboard_packet(&trans_packet, "write clipboard business request")
                .await?;
        }
        Ok(())
    }

    async fn send_clipboard_logical_handshake(
        &self,
        channel: &UniversalClipboardChannelClient,
        logi_conn_id: u32,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
    ) -> Result<()> {
        let request = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: "com.milink.service:universalClipboard".to_string(),
            private_data: channel.connection_private_data(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2,
            field7_enabled: true,
            options: Vec::new(),
        });
        let request_bytes = encode_logi_conn_inner_frame(&request)
            .context("encode clipboard logical handshake")?;
        let inner = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys, peer_key_index, local_cred)
        {
            let encrypted_request = keys.seal_outbound(&request_bytes)
                .context("encrypt clipboard logical handshake")?;
            let encrypted_cred = keys.seal_outbound(cred).context("encrypt clipboard credential")?;
            sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: 10_000,
                trust_level: 0x10,
                device_key: key_idx,
                service_name: "com.milink.service:universalClipboard".to_string(),
                uid_feature: UidFeatureInfo::for_account_uid(account_uid).ok(),
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            })
        } else {
            request
        };
        let outer = encode_protocol_miconnect_frame(1, 0, logi_conn_id, &inner, None)
            .context("encode clipboard logical protocol")?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
            .context("encode clipboard logical transport packet")?;
        self.write_clipboard_packet(&packet, "write clipboard logical handshake")
            .await
    }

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
            .unwrap_or(crate::paths::default_device_name())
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
                wifi_capabilities: Some(WifiCapabilites { value: crate::platform::wifi_p2p::wifi_capabilities(Some(false)) }),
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
            ],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };
        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;
        self.write_clipboard_packet(&phys_packet, "write initial physical handshake")
            .await?;
        debug!(%self.address, "Quick-connect handshake sent successfully");
        Ok(channel)
    }

    /// 广播提供 `text_item` 时直接请求指定正文，否则先请求缩略记录。
    /// 根据 `sync_device_info` 决定是否交换设备信息；后台轮询可在安全等待点让出链路。
    pub(crate) async fn pull_long_text_with_key_and_device_info(
        &self,
        sequence_id: u8,
        text_item: Option<(u8, u8)>,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        sync_device_info: bool,
        learned_adv_key: &mut Option<[u8; 32]>,
        mut background: Option<&mut BackgroundTicket>,
    ) -> Result<(String, Option<([u8; 32], u32)>, Option<TrustedDeviceInfoFrame>)> {
        let direct_text_request = text_item.map(|(item_id, mime_code)| ClipboardTextRequest {
            sequence_id: i32::from(sequence_id),
            item_id: i32::from(item_id),
            mime_type: i32::from(mime_code),
        });
        if clipboard_poll_interrupted(background.as_deref_mut()).await {
            return Err(self.clipboard_transport_error(ClipboardPollPreempted.into()));
        }
        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .map_err(|err| self.clipboard_transport_error(err.context("subscribe to clipboard notifications")))?;
        if clipboard_poll_interrupted(background.as_deref_mut()).await {
            notify_stream.stop_forwarder().await;
            return Err(self.clipboard_transport_error(ClipboardPollPreempted.into()));
        }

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
            .context("start clipboard physical handshake")?;
        let mut client_random = initial_channel.user_security_key();
        let mut active_proxy_key = client_random;
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.cloned();
        let logi_conn_id = {
            use rand::Rng;
            loop {
                let v = rand::rng().next_u32() & 0x7FFF_FFFF;
                if v > 100 {
                    break v;
                }
            }
        };
        let logi_conn_id_mc = logi_conn_id.wrapping_add(1).max(101);
        let mut peer_logical_id = 1_u8;
        let mut mc_peer_logical_id: u8 = 0;
        let mut mc_route_requested = false;
        // 最近一次 00150323 请求的发起时刻；超过 3 s 无回复时允许补发一次。
        let mut mc_route_sent_at: Option<std::time::Instant> = None;
        // 00150323 路由已被手机接受后不再补发（回复可能只是慢，不是被忽略）。
        let mut mc_route_accepted = false;
        // 静默窗口后同连接重发逻辑握手的次数上限（1 次）；握手为无响应写，可能空中丢失。
        let mut handshake_repoked = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut learned_session_key: Option<([u8; 32], u32)> = None;
        let mut learned_peer_device_info: Option<TrustedDeviceInfoFrame> = None;
        let read_deadline = Duration::from_secs(14);
        let mut frame_reassembler = GattFrameReassembler::new();

        let mut phys_confirmed = false;
        let mut pending_text_request: Option<ClipboardTextRequest> = None;
        let mut server_channel_id_for_text: u32 = 0;
        let mut got_clipboard_text: Option<String> = None;
        // 探测：BLE 通道是否支持 adv_key 交换（手机侧能力未知，只记录不回写）。
        let mut adv_key_refresh_sent = false;
        let mut adv_key_refresh_result: Option<String> = None;
        let mut adv_key_refresh_deadline: Option<std::time::Instant> = None;
        let mut ble_notif_route: Option<crate::services::notify_trans::ClientRouteGuard> = None;
        let mut ble_notif_seq = 0u8;
        let text_opt = timeout(read_deadline, async {
            loop {
                if let Some(deadline) = adv_key_refresh_deadline {
                    if adv_key_refresh_result.is_none() && std::time::Instant::now() > deadline {
                        info!(
                            %self.address,
                            "BLE adv-key: 3s 内没有回包（手机忽略该请求）"
                        );
                        adv_key_refresh_result = Some("timeout".to_string());
                        adv_key_refresh_deadline = None;
                    }
                }
                let step_timeout = if !phys_confirmed {
                    Duration::from_millis(450)
                } else if got_clipboard_text.as_deref() == Some("")
                    && mc_route_requested
                    && learned_peer_device_info.is_none()
                {
                    Duration::from_secs(3)
                } else if got_clipboard_text.is_some()
                    && ble_notif_route.is_some()
                    && crate::runtime::plugins::plugin_host().is_some_and(|h| {
                        !h.notify_trans.has_encryption_key(
                            learned_peer_device_info
                                .as_ref()
                                .map(|d| d.device_id_short.as_str())
                                .unwrap_or(""),
                        )
                    })
                {
                    Duration::from_millis(2200)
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
                let ticket = if pending_text_request.is_none()
                    && got_clipboard_text.as_deref().map_or(true, str::is_empty)
                {
                    background.as_deref_mut()
                } else {
                    None
                };
                let Some(data) = (match timeout(
                    step_timeout,
                    self.recv_clipboard_notification(&mut notify_stream, ticket),
                ).await {
                    Ok(Ok(Some(d))) => Some(d),
                    Ok(Ok(None)) => {
                        if let Some(text) = got_clipboard_text.take() {
                            return Ok(Some(text));
                        }
                        return Err(self.clipboard_transport_error(
                            anyhow::anyhow!("clipboard notification stream closed"),
                        ));
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        if !phys_confirmed {
                            phys_confirmed = true;
                            info!(%self.address, "PhysConn already in InitialConnectedState; sending logical SyncInfo directly");
                            self.send_clipboard_logical_handshake(
                                &initial_channel, logi_conn_id, d2d_keys, peer_key_index, local_cred,
                            ).await?;
                            continue;
                        }
                        if sync_device_info
                            && local_device_info.is_some()
                            && learned_peer_device_info.is_none()
                            && !mc_route_requested
                        {
                            if let (Some(keys), Some(cred)) = (active_d2d_keys.as_ref(), local_cred)
                            {
                                if let Some(packet) = Self::build_device_info_route_packet(
                                    keys,
                                    cred,
                                    learned_peer_key_index,
                                    logi_conn_id_mc,
                                ) {
                                    mc_route_requested = true;
                                    mc_route_sent_at = Some(std::time::Instant::now());
                                    info!(%self.address, key_idx = learned_peer_key_index, "Opening 00150323 SyncInfo route after quiet window");
                                    let _ = self.write_payload(&packet).await;
                                    continue;
                                }
                            }
                        }
                        None
                    }
                }) else {
                    // 静默窗口内代理未建立且尚未进入/完成 SameAccount 握手：重发一次逻辑握手。
                    if server_channel_id_for_text == 0
                        && !handshake_repoked
                        && learned_session_key.is_none()
                        && handshake
                            .as_ref()
                            .is_none_or(|hs| hs.phase() == SameAccountClientPhase::NotStarted)
                    {
                        handshake_repoked = true;
                        info!(
                            %self.address,
                            "Re-sending clipboard logical handshake after quiet window (proxy not established)"
                        );
                        self.send_clipboard_logical_handshake(
                            &initial_channel,
                            logi_conn_id,
                            active_d2d_keys.as_ref().or(d2d_keys),
                            Some(learned_peer_key_index).or(peer_key_index),
                            local_cred,
                        )
                        .await?;
                        continue;
                    }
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
                                let peer_short_id = if !device.device_id_short.trim().is_empty() {
                                    device.device_id_short.trim().to_ascii_uppercase()
                                } else {
                                    device.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                                };
                                learned_peer_device_info = Some(device);
                                if !peer_short_id.is_empty() {
                                    if let (Some(host), Some(dev_info), Some(keys)) = (
                                        crate::runtime::plugins::plugin_host(),
                                        local_device_info,
                                        active_d2d_keys.as_ref(),
                                    ) {
                                        let guard = ble_notif_route.get_or_insert_with(|| {
                                            host.notify_trans.attach_client_route(&peer_short_id)
                                        });
                                        let dest_id = if mc_peer_logical_id != 0 {
                                            mc_peer_logical_id
                                        } else {
                                            peer_logical_id
                                        };
                                        if let Ok(notif_msgs) = guard.poll_sync_messages(
                                            &dev_info.device_id,
                                            &mut ble_notif_seq,
                                            std::time::Instant::now(),
                                        ) {
                                            for msg_body in notif_msgs {
                                                if let Ok(mod_payload) = encode_typed_module_payload(
                                                    PayloadModule::MessageCenter,
                                                    &msg_body,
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
                                    }
                                }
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
                                    // 有文本但 adv-key 探测还没回包：最多再等 3 秒，避免会话立刻结束
                                    if adv_key_refresh_sent && adv_key_refresh_result.is_none() {
                                        got_clipboard_text = Some(done_text);
                                        continue;
                                    }
                                    return Ok(Some(done_text));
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
                                let peer_short_id = if !device.device_id_short.trim().is_empty() {
                                    device.device_id_short.trim().to_ascii_uppercase()
                                } else {
                                    device.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                                };
                                learned_peer_device_info = Some(device);
                                if !peer_short_id.is_empty() {
                                    if let (Some(host), Some(dev_info), Some(keys)) = (
                                        crate::runtime::plugins::plugin_host(),
                                        local_device_info,
                                        active_d2d_keys.as_ref(),
                                    ) {
                                        let guard = ble_notif_route.get_or_insert_with(|| {
                                            host.notify_trans.attach_client_route(&peer_short_id)
                                        });
                                        let dest_id = if mc_peer_logical_id != 0 {
                                            mc_peer_logical_id
                                        } else {
                                            peer_logical_id
                                        };
                                        if let Ok(notif_msgs) = guard.poll_sync_messages(
                                            &dev_info.device_id,
                                            &mut ble_notif_seq,
                                            std::time::Instant::now(),
                                        ) {
                                            for msg_body in notif_msgs {
                                                if let Ok(mod_payload) = encode_typed_module_payload(
                                                    PayloadModule::MessageCenter,
                                                    &msg_body,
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
                                    }
                                }
                                // 认证前的空结果不一定代表无记录；认证后再查询一次。
                                if direct_text_request.is_none()
                                    && server_channel_id_for_text != 0
                                    && got_clipboard_text.as_deref().is_none_or(str::is_empty)
                                {
                                    got_clipboard_text = None;
                                    info!(%self.address, server_channel_id = server_channel_id_for_text,
                                        "Re-requesting RequestThumbnailInfo after 00150323 auth");
                                    self.send_clipboard_business_request(
                                        server_channel_id_for_text,
                                        peer_logical_id,
                                        &active_proxy_key,
                                        &encode_request_thumbnail_info(0),
                                    ).await?;
                                }
                                // 探测：同一条 00150323 通道上，手机是否支持 adv_key 交换。
                                if !adv_key_refresh_sent {
                                    adv_key_refresh_sent = true;
                                    adv_key_refresh_deadline = Some(
                                        std::time::Instant::now() + Duration::from_secs(3),
                                    );
                                    let dest_id = if mc_peer_logical_id != 0 {
                                        mc_peer_logical_id
                                    } else {
                                        peer_logical_id
                                    };
                                    let body = build_adv_key_sync();
                                    let mut sent = false;
                                    if let (Some(keys), Ok(mod_payload)) =
                                        (active_d2d_keys.as_ref(), encode_typed_module_payload(
                                            PayloadModule::Networking,
                                            &body,
                                        ))
                                    {
                                        if let Ok(connected) = encode_connected_module_payload_v2(
                                            dest_id,
                                            &mod_payload,
                                            keys,
                                        ) {
                                            if let Ok(packet) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                &connected,
                                            ) {
                                                tracing::debug!(
                                                    %self.address,
                                                    "BLE adv-key: 发送 AdvKeyExchange::Request"
                                                );
                                                match self.write_payload(&packet).await {
                                                    Ok(()) => sent = true,
                                                    Err(err) => warn!(%self.address, error = %format!("{err:#}"),
                                                        "BLE adv-key: 请求写入失败"),
                                                }
                                            }
                                        }
                                    }
                                    if !sent {
                                        info!(
                                            %self.address,
                                            "BLE adv-key: 请求编码或写入失败，已放弃"
                                        );
                                        adv_key_refresh_result = Some("send_failed".to_string());
                                        adv_key_refresh_deadline = None;
                                    }
                                }
                                if let Some(done_text) = got_clipboard_text.take() {
                                    // 有文本但 adv-key 探测还没回包：最多再等 3 秒，避免会话立刻结束
                                    if adv_key_refresh_sent && adv_key_refresh_result.is_none() {
                                        got_clipboard_text = Some(done_text);
                                        continue;
                                    }
                                    return Ok(Some(done_text));
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Ok(exchange) = parse_adv_key_exchange(net_body) {
                        match exchange {
                            AdvKeyExchange::Reply { advertised_key } => {
                                let fingerprint =
                                    hex::encode(&advertised_key[..advertised_key.len().min(4)]);
                                let mut is_new = false;
                                if advertised_key.len() == 32 {
                                    let mut key = [0u8; 32];
                                    key.copy_from_slice(&advertised_key);
                                    is_new =
                                        !adv_keys.iter().any(|(known, _)| *known == key);
                                    *learned_adv_key = Some(key);
                                }
                                if is_new {
                                    info!(
                                        %self.address,
                                        key_len = advertised_key.len(),
                                        fingerprint = %fingerprint,
                                        "BLE adv-key: 学到新的对端广播密钥"
                                    );
                                } else {
                                    tracing::debug!(
                                        %self.address,
                                        fingerprint = %fingerprint,
                                        "BLE adv-key: 手机确认密钥未变化"
                                    );
                                }
                                adv_key_refresh_result = Some("reply".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::ReplyError { result } => {
                                info!(
                                    %self.address,
                                    result,
                                    "BLE adv-key: 手机拒绝该请求（ReplyError）"
                                );
                                adv_key_refresh_result = Some("reply_error".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::Request => {
                                info!(
                                    %self.address,
                                    "BLE adv-key: 手机反向请求我们的 key（该通道支持此协议）"
                                );
                                adv_key_refresh_result = Some("request".to_string());
                                adv_key_refresh_deadline = None;
                            }
                        }
                    }
                }
                if let Ok((PayloadModule::MessageCenter, mc_body)) =
                    decode_typed_module_payload(channel_bytes)
                {
                    if let Ok(topic_data) =
                        crate::continuity::wire::sync_frame::parse_message_center_sync(mc_body)
                    {
                        if let Ok(records) =
                            crate::services::clipboard::message_center::decode_topic_records(
                                &topic_data,
                            )
                        {
                            let peer_short_id = learned_peer_device_info
                                .as_ref()
                                .map(|d| {
                                    if !d.device_id_short.trim().is_empty() {
                                        d.device_id_short.trim().to_ascii_uppercase()
                                    } else {
                                        d.device_id.trim().chars().take(8).collect::<String>().to_ascii_uppercase()
                                    }
                                })
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "xiaomi-peer".to_string());
                            let dst_ids = vec![peer_short_id.clone()];
                            let dest_id = if mc_peer_logical_id != 0 {
                                mc_peer_logical_id
                            } else {
                                peer_logical_id
                            };
                            for rec in records {
                                if let crate::services::clipboard::message_center::TopicRecord::Dynamic(dyn_rec) = rec {
                                    info!(
                                        %self.address,
                                        topic = %dyn_rec.topic_name,
                                        seq = dyn_rec.sequence,
                                        payload_len = dyn_rec.extend_data.len(),
                                        "Received dynamic MessageCenter topic record over BLE GATT"
                                    );
                                    for (reply_idx, reply) in crate::runtime::plugins::dispatch_plugin_payload(
                                        &dyn_rec.topic_name,
                                        &peer_short_id,
                                        &dyn_rec.extend_data,
                                    )
                                    .into_iter()
                                    .enumerate()
                                    {
                                        if let (Some(dev_info), Some(keys)) =
                                            (local_device_info, active_d2d_keys.as_ref())
                                        {
                                            let out_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                                sequence: dyn_rec.sequence.wrapping_add(1 + reply_idx as u8) & 0x0f,
                                                topic_name: dyn_rec.topic_name.clone(),
                                                extend_data: reply,
                                            };
                                            if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                                &out_rec,
                                                &dev_info.device_id,
                                                &dst_ids,
                                            ) {
                                                if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                                    if let Ok(mod_payload) = encode_typed_module_payload(
                                                        PayloadModule::MessageCenter,
                                                        &sync_out,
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
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // 1. Check if this is ChannelProtocol RESPONSE_CREATE_PROXY_CHANNEL or RESPONSE_PEER_PORT
                if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                    if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL || proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                        let (server_channel_id, peer_key) =
                            decode_proxy_response(proto.protocol_type, proto.payload)?;
                        if peer_key.len() == 32 {
                            active_proxy_key = derive_proxy_channel_secret_key(&client_random, &peer_key);
                        }
                        server_channel_id_for_text = server_channel_id;
                        if let Some(request) = direct_text_request {
                            pending_text_request = Some(request);
                            info!(
                                %self.address,
                                server_channel_id,
                                sequence_id = request.sequence_id,
                                item_id = request.item_id,
                                mime_type = request.mime_type,
                                "Proxy opened; requesting advertised clipboard item directly"
                            );
                        } else {
                            info!(%self.address, server_channel_id, "Proxy opened; requesting thumbnail metadata");
                        }
                        let business_request = direct_text_request.map_or_else(
                            || encode_request_thumbnail_info(0),
                            |request| encode_request_text_content(
                                request.sequence_id,
                                request.item_id,
                                request.mime_type,
                            ),
                        );
                        self.send_clipboard_business_request(
                            server_channel_id,
                            peer_logical_id,
                            &active_proxy_key,
                            &business_request,
                        ).await?;

                        // 代理通道已打开并发送业务请求后，留出 80ms 间隔再开启 00150323 路由同步设备信息，
                        // 避免与代理请求或逻辑握手应答在同一 GATT 特征上分片交错。
                        if sync_device_info
                            && local_device_info.is_some()
                            && learned_peer_device_info.is_none()
                            && !mc_route_accepted
                            && !mc_route_requested
                        {
                            if let (Some(keys), Some(cred)) = (active_d2d_keys.as_ref(), local_cred)
                            {
                                sleep(Duration::from_millis(80)).await;
                                if let Some(packet) = Self::build_device_info_route_packet(
                                    keys,
                                    cred,
                                    learned_peer_key_index,
                                    logi_conn_id_mc,
                                ) {
                                    mc_route_requested = true;
                                    mc_route_sent_at = Some(std::time::Instant::now());
                                    info!(%self.address, key_idx = learned_peer_key_index, "Opening 00150323 SyncInfo route over BLE GATT for TrustedDeviceInfoFrame exchange");
                                    let _ = self.write_payload(&packet).await;
                                }
                            }
                        }
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA && proto.payload.len() >= 4 {
                        // 2. Check if this is ChannelProtocol EXTERNAL_DATA (ResponseThumbnailInfo / ResponseTextContent from phone!)
                        let raw_external_data = &proto.payload[4..];
                        let decoded_business =
                            decode_proxy_channel_business_packet(raw_external_data, &active_proxy_key);
                        let business_data = decoded_business.as_deref().unwrap_or(raw_external_data);
                        if let Some(response_status) = decode_clipboard_response_status(business_data) {
                            debug!(
                                %self.address,
                                response_status,
                                "Received clipboard channel content response"
                            );
                        }
                        if let Some(summary) =
                            crate::continuity::channel_rpc::describe_clipboard_thumbnail_response(business_data)
                        {
                            debug!(%self.address, %summary, "ResponseThumbnailInfo");
                        }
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
                            self.send_clipboard_business_request(
                                server_channel_id_for_text,
                                peer_logical_id,
                                &active_proxy_key,
                                &req_text,
                            ).await?;
                            continue;
                        }
                        if let Ok(Some(text)) = decode_clipboard_response_full_text(business_data) {
                            if !text.is_empty() {
                                info!(%self.address, len = text.len(), "Successfully received full clipboard text from phone over GATT Channel!");
                                if !mc_route_requested || learned_peer_device_info.is_some() {
                                    return Ok(Some(text));
                                }
                                got_clipboard_text = Some(text);
                            }
                        }
                        if let Some(status) = decode_clipboard_response_status(business_data) {
                            if status != 0 {
                                info!(%self.address, status, "Phone reports no clipboard record");
                                pending_text_request = None;
                                let waiting_notif_key = ble_notif_route.is_some()
                                    && crate::runtime::plugins::plugin_host().is_some_and(|h| {
                                        !h.notify_trans.has_encryption_key(
                                            learned_peer_device_info
                                                .as_ref()
                                                .map(|d| d.device_id_short.as_str())
                                                .unwrap_or(""),
                                        )
                                    });
                                if (!mc_route_requested || learned_peer_device_info.is_some())
                                    && !waiting_notif_key
                                {
                                    return Ok(Some(got_clipboard_text.take().unwrap_or_default()));
                                }
                                if got_clipboard_text.is_none() {
                                    got_clipboard_text = Some(String::new());
                                }
                            }
                        }
                    }
                }
                // Check if this payload contains clipboard text directly
                if let Ok(Some(text)) = decode_clipboard_response_full_text(channel_bytes) {
                    if !text.is_empty() {
                        return Ok(Some(text));
                    }
                }

                // Check if this payload is a MiConnectFrame (SyncInfo or Response)
                if let Ok(mc) = decode_miconnect_frame(payload) {
                    info!(%self.address, "Received MiConnectFrame from phone");
                    if let Some(v0) = &mc.frame_v0 {
                        if let Some(phys) = &v0.phys_conn_frame {
                            if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                                if let Some(text) = got_clipboard_text.take() {
                                    return Ok(Some(text));
                                }
                                return Err(self.clipboard_transport_error(
                                    anyhow::anyhow!("phone sent PhysConn DisconnectRequest"),
                                ));
                            }
                            if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 && !phys_confirmed {
                                phys_confirmed = true;
                                info!(%self.address, "Physical connection confirmed by phone, sending logical SyncInfo");
                                self.send_clipboard_logical_handshake(
                                    &initial_channel, logi_conn_id, d2d_keys, peer_key_index, local_cred,
                                ).await?;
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
                                                            resp.upgrade = crate::platform::wifi_p2p::p2p_query_response(
                                                                needs_p2p,
                                                                emb_inner.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                                                local_ip,
                                                                false,
                                                            );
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
                                                resp.upgrade = crate::platform::wifi_p2p::p2p_query_response(
                                                    needs_p2p,
                                                    in_frame.upgrade.as_ref().and_then(|u| u.server_query.as_ref()),
                                                    local_ip,
                                                    false,
                                                );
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
                                                    crate::platform::wifi_p2p::p2p_upgrade_allowed(false),
                                                    local_short_id
                                                        .clone()
                                                        .unwrap_or_else(|| "442F39E7".to_string()),
                                                    local_device_info
                                                        .map(|d| d.device_id.clone())
                                                        .unwrap_or_default(),
                                                    local_device_info
                                                        .map(|d| d.device_name.clone())
                                                        .unwrap_or_else(|| crate::paths::default_device_name().to_string()),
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
                                            mc_route_accepted = true;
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
                                                    if crate::host::config::take_pending_device_type_cache_evict() {
                                                        if let Ok(off_body) = build_device_offline_notify(dev_info) {
                                                            if let Ok(mod_payload) = encode_typed_module_payload(
                                                                PayloadModule::Networking,
                                                                &off_body,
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
                                            if resp.status != 0 {
                                                bail!("phone rejected clipboard logical channel (status={})", resp.status);
                                            }
                                            let ack_inner = response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &ack_inner, active_d2d_keys.as_ref()) {
                                                if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                    self.write_clipboard_packet(&packet, "acknowledge clipboard logical connection").await?;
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
                                                            self.write_clipboard_packet(&packet, "write clipboard authentication reply").await?;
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
                                                            self.write_clipboard_packet(&packet, "write authenticated clipboard logical request").await?;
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
                                                                self.write_clipboard_packet(&packet, "write initial clipboard DeviceAuth").await?;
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
                                    return Ok(Some(text));
                                }
                            }
                        }
                    }
                }

                let _ = adv_keys;
            }
            if adv_key_refresh_sent && adv_key_refresh_result.is_none() {
                info!(%self.address, "BLE adv-key: 会话结束前未收到回复");
            }
            Ok::<_, anyhow::Error>(got_clipboard_text.take())
        })
        .await;

        if let Some(guard) = ble_notif_route.take() {
            std::mem::forget(guard);
        }
        let text_opt = match text_opt {
            Ok(result) => result?,
            Err(_) => {
                if let Some(text) = got_clipboard_text.take() {
                    return Ok((text, learned_session_key, learned_peer_device_info));
                }
                if learned_session_key.is_some() || learned_peer_device_info.is_some() {
                    return Ok((String::new(), learned_session_key, learned_peer_device_info));
                }
                return Err(self.clipboard_transport_error(anyhow::anyhow!(
                    "Timeout waiting for clipboard response from {}",
                    self.address
                )));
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

        // 仅在代理通道建立后，才可按缩略记录或序列号请求完整文本。
        if server_channel_id_for_text == 0 {
            return Err(self.clipboard_transport_error(anyhow::anyhow!(
                "phone did not establish a clipboard proxy channel"
            )));
        }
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
        self.send_clipboard_business_request(
            server_channel_id_for_text,
            peer_logical_id,
            &active_proxy_key,
            &req_text_bytes,
        ).await?;
        frame_reassembler.clear();
        let text_fallback = timeout(Duration::from_secs(2), async {
            while let Some(data) = self.recv_clipboard_notification(
                &mut notify_stream,
                if pending_text_request.is_none() { background.as_deref_mut() } else { None },
            ).await? {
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
                                // 探测：同一条 00150323 通道上，手机是否支持 adv_key 交换。
                                if !adv_key_refresh_sent {
                                    adv_key_refresh_sent = true;
                                    adv_key_refresh_deadline = Some(
                                        std::time::Instant::now() + Duration::from_secs(3),
                                    );
                                    let body = build_adv_key_sync();
                                    let mut sent = false;
                                    if let Ok(mod_payload) = encode_typed_module_payload(
                                        PayloadModule::Networking,
                                        &body,
                                    ) {
                                        if let Some(keys) = active_d2d_keys.as_ref() {
                                            if let Ok(connected) = encode_connected_module_payload_v2(
                                                mc_peer_logical_id,
                                                &mod_payload,
                                                keys,
                                            ) {
                                                if let Ok(packet) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                    &connected,
                                                ) {
                                                    tracing::debug!(
                                                        %self.address,
                                                        "BLE adv-key: 发送 AdvKeyExchange::Request"
                                                    );
                                                    match self.write_payload(&packet).await {
                                                        Ok(()) => sent = true,
                                                        Err(err) => warn!(%self.address, error = %format!("{err:#}"),
                                                            "BLE adv-key: 请求写入失败"),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !sent {
                                        info!(
                                            %self.address,
                                            "BLE adv-key: 请求编码或写入失败，已放弃"
                                        );
                                        adv_key_refresh_result = Some("send_failed".to_string());
                                        adv_key_refresh_deadline = None;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Ok(exchange) = parse_adv_key_exchange(net_body) {
                        match exchange {
                            AdvKeyExchange::Reply { advertised_key } => {
                                let fingerprint = hex::encode(
                                    &advertised_key[..advertised_key.len().min(4)],
                                );
                                info!(
                                    %self.address,
                                    key_len = advertised_key.len(),
                                    fingerprint = %fingerprint,
                                    "BLE adv-key probe: 手机返回 advertised_key（BLE 支持 adv-key 交换）"
                                );
                                adv_key_refresh_result = Some("reply".to_string());
                                adv_key_refresh_deadline = None;
                                if advertised_key.len() == 32 {
                                    let mut key = [0u8; 32];
                                    key.copy_from_slice(&advertised_key);
                                    *learned_adv_key = Some(key);
                                }
                            }
                            AdvKeyExchange::ReplyError { result } => {
                                info!(
                                    %self.address,
                                    result,
                                    "BLE adv-key: 手机拒绝该请求（ReplyError）"
                                );
                                adv_key_refresh_result = Some("reply_error".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::Request => {
                                info!(
                                    %self.address,
                                    "BLE adv-key: 手机反向请求我们的 key（该通道支持此协议）"
                                );
                                adv_key_refresh_result = Some("request".to_string());
                                adv_key_refresh_deadline = None;
                            }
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
                                return Ok(String::new());
                            }
                        }
                        if let Ok(Some(text)) = decode_clipboard_response_full_text(business_data)
                        {
                            info!(%self.address, len = text.len(), "Received full text content over GATT Channel!");
                            return Ok(text);
                        }
                    }
                }
                if let Ok(Some(text)) = decode_clipboard_response_text(unwrapped) {
                    if !text.is_empty() {
                        return Ok(text);
                    }
                }
                for (key, _) in adv_keys {
                    let decryptor = AdvertisingEncryptor::new(key, 1);
                    if let Some(pt) = decryptor.decrypt_fcc0_payload(unwrapped) {
                        if let Ok(Some(text)) = decode_clipboard_response_text(&pt) {
                            if !text.is_empty() {
                                return Ok(text);
                            }
                        }
                    }
                    if let Some(pt) = decryptor.decrypt(unwrapped) {
                        if let Ok(Some(text)) = decode_clipboard_response_text(&pt) {
                            if !text.is_empty() {
                                return Ok(text);
                            }
                        }
                    }
                }
            }
            Err(self.clipboard_transport_error(anyhow::anyhow!(
                "clipboard notification stream closed while waiting for full text"
            )))
        })
        .await
        .with_context(|| format!("Timeout waiting for full clipboard text from {}", self.address))??;
        Ok((text_fallback, learned_session_key, learned_peer_device_info))
    }

    /// 单次连接并按广告条目拉取正文；周期重拉允许在等待通知时让出链路。
    pub(crate) async fn fetch_long_text(
        adapter: Arc<Adapter>,
        addr: Address,
        sequence_id: u8,
        text_item: Option<(u8, u8)>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        background: Option<&mut BackgroundTicket>,
    ) -> Result<String> {
        let mut ignored_adv_key = None;
        let (text, _, _) = Self::fetch_long_text_with_key_and_device_info(
            adapter,
            addr,
            sequence_id,
            text_item,
            d2d_keys,
            peer_key_index,
            local_cred,
            identity,
            adv_keys,
            None,
            false,
            &mut ignored_adv_key,
            background,
        )
        .await?;
        Ok(text)
    }


    /// 构造 00150323 SyncInfo 路由的完整 GATT 包（TrustedDeviceInfoFrame 交换）。
    ///
    /// LogiConnRequest 嵌入 SyncInfo 的 `field8`，本地凭据经 D2D 会话密钥加密后随帧
    /// 携带；`device_key` 填对端密钥索引。编码失败返回 `None`。该路由与剪贴板代理
    /// 无依赖关系，认证完成即可发起，无需等代理通道就绪。
    fn build_device_info_route_packet(
        keys: &DirectionalD2dKeys,
        local_cred: &(String, Vec<u8>),
        device_key_index: u32,
        logi_conn_id_mc: u32,
    ) -> Option<Vec<u8>> {
        let (account_uid, cred) = local_cred;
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
        let mc_req_bytes = encode_logi_conn_inner_frame(&mc_req).ok()?;
        let encrypted_request = keys.seal_outbound(&mc_req_bytes).ok()?;
        let encrypted_cred = keys.seal_outbound(cred).ok()?;
        let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
        let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: device_key_index,
            service_name: "00150323".to_string(),
            uid_feature,
            encrypted_cred,
            field7_unknown: 0,
            field8_unknown: encrypted_request,
        });
        let frame_bytes =
            encode_protocol_miconnect_frame(2, 0, logi_conn_id_mc, &sync_info, None).ok()?;
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes).ok()
    }

    /// 单次连接并拉取正文，同时返回新学到的 D2D 密钥和对端设备信息。
    pub(crate) async fn fetch_long_text_with_key_and_device_info(
        adapter: Arc<Adapter>,
        addr: Address,
        sequence_id: u8,
        text_item: Option<(u8, u8)>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        local_device_info: Option<TrustedDeviceInfoFrame>,
        sync_device_info: bool,
        learned_adv_key: &mut Option<[u8; 32]>,
        mut background: Option<&mut BackgroundTicket>,
    ) -> Result<(String, Option<([u8; 32], u32)>, Option<TrustedDeviceInfoFrame>)> {
        if is_high_priority_gatt_pending() {
            bail!("Skipped background BLE clipboard pull while interactive GATT task is pending");
        }
        let session_lock = gatt_session_lock(addr);
        let _session_guard = if let Some(ticket) = background.as_deref_mut() {
            tokio::select! {
                biased;
                _ = ticket.interrupted() => return Err(ClipboardPollPreempted.into()),
                guard = session_lock.lock_owned() => guard,
            }
        } else {
            session_lock.lock_owned().await
        };
        if is_high_priority_gatt_pending() {
            bail!("Aborted background BLE clipboard pull to yield to interactive GATT task");
        }
        let mut last_err = None;
        for attempt in 0..2 {
            if clipboard_poll_interrupted(background.as_deref_mut()).await {
                return Err(ClipboardPollPreempted.into());
            }
            let client = match Self::connect(&adapter, addr).await {
                Ok(c) => c,
                Err(err) => {
                    let err = prioritize_clipboard_error(err, background.as_deref_mut()).await;
                    if is_clipboard_poll_preempted(&err) {
                        return Err(err);
                    }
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
                    text_item,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    adv_keys,
                    local_device_info.as_ref(),
                    sync_device_info,
                    learned_adv_key,
                    background.as_deref_mut(),
                )
                .await;
            drop(client);
            match res {
                Ok(val) => return Ok(val),
                Err(err) => {
                    let err = prioritize_clipboard_error(err, background.as_deref_mut()).await;
                    if is_clipboard_poll_preempted(&err) {
                        return Err(err);
                    }
                    let retry = attempt == 0 && is_clipboard_transport_failure(&err);
                    if retry {
                        warn!(%addr, error = %format!("{err:#}"),
                            "Retrying clipboard pull after GATT transport failure");
                        last_err = Some(err);
                        sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    last_err = Some(err);
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("BLE GATT clipboard pull failed")))
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn urgent_advertisement_during_failed_connection_requeues_background() {
        let mut ticket = BackgroundTicket::new();
        let urgent = super::super::clipboard_priority::UrgentClipboardGuard::enter();
        let err = prioritize_clipboard_error(
            anyhow::anyhow!("notification subscription failed"),
            Some(&mut ticket),
        ).await;
        assert!(is_clipboard_poll_preempted(&err));
        drop(urgent);

        let mut next = BackgroundTicket::new();
        let err = prioritize_clipboard_error(
            anyhow::anyhow!("notification subscription failed"),
            Some(&mut next),
        ).await;
        assert!(!is_clipboard_poll_preempted(&err));
    }

    #[test]
    fn proxy_responses_use_their_own_wire_fields() {
        let proxy = ResponseOfCreateProxyChannel {
            server_channel_id: 7,
            status: 1,
            user_security_key: vec![0x11; 32],
            ..Default::default()
        };
        assert_eq!(
            decode_proxy_response(CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, &proxy.encode_to_vec()).unwrap(),
            (7, vec![0x11; 32])
        );

        let peer_port = ResponseOfPeerPort {
            server_channel_id: 9,
            port: 1234,
            user_security_key: vec![0x22; 32],
            ..Default::default()
        };
        assert_eq!(
            decode_proxy_response(CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, &peer_port.encode_to_vec()).unwrap(),
            (9, vec![0x22; 32])
        );
    }

    #[test]
    fn missing_or_rejected_proxy_cannot_open_a_clipboard_channel() {
        let missing = ResponseOfCreateProxyChannel::default();
        assert!(decode_proxy_response(
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
            &missing.encode_to_vec(),
        ).is_err());

        let rejected = ResponseOfPeerPort {
            server_channel_id: 9,
            status: 1,
            ..Default::default()
        };
        assert!(decode_proxy_response(
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
            &rejected.encode_to_vec(),
        ).is_err());
    }

}
