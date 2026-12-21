//! BLE GATT 剪贴板业务（`com.milink.service:universalClipboard`）。

mod trusted_networking;

use super::ble_priority::BackgroundTicket;
use interconnect_core::driver_api::{BleAddress as Address, GattNotifications};
use interconnect_core::sdk::ble::{BleSessionManager, GattClient, GattFrameReassembler};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_clipboard_response_full_text, decode_clipboard_response_status,
    decode_clipboard_response_text, decode_clipboard_thumbnail_text_request,
    decode_proxy_channel_business_packet, derive_proxy_channel_secret_key,
    encode_proxy_channel_business_packets, encode_request_text_content,
    encode_request_thumbnail_info, ChannelRpcClient, ClipboardTextRequest,
    CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
    CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
#[cfg(test)]
use crate::continuity::channel_rpc::{ResponseOfCreateProxyChannel, ResponseOfPeerPort};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::netbus::ble_session::{
    encrypted_sync_info, optional_encrypted_sync_info, BlePhysicalBootstrap, BleAuthentication, BlePayloadMode,
};
use crate::continuity::wire::adv_crypto::AdvertisingEncryptor;
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, encode_connected_module_payload_v2,
    encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    decode_logi_conn_inner_frame, decode_miconnect_frame, decode_phys_reuse_payload_v2,
    encode_logi_conn_inner_frame, encode_phys_reuse_payload_v2, logi_conn_inner_frame,
    request_inner_frame, sync_info_inner_frame, LogiConnRequestFrame, PhysConnFrameType,
    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::{
    build_adv_key_sync, build_device_info_reply, build_device_info_sync,
    build_device_offline_notify, parse_adv_key_exchange, parse_device_info_exchange,
    AdvKeyExchange, DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use crate::continuity::wire::trans_packet::encode_trans_packet;
use anyhow::{bail, Context, Result};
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

use interconnect_core::sdk::ble::GattPeerDisconnected;

pub(crate) fn is_clipboard_peer_disconnected(err: &anyhow::Error) -> bool {
    interconnect_core::sdk::ble::is_gatt_peer_disconnected(err)
}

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
    if !is_clipboard_peer_disconnected(&err)
        && !is_clipboard_poll_preempted(&err)
        && clipboard_poll_interrupted(ticket).await
    {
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

use crate::continuity::netbus::ble_session::decode_proxy_response;

fn is_clipboard_transport_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ClipboardGattTransportFailure>()
        .is_some()
}

pub(crate) struct ClipboardGattSession(GattClient);

impl std::ops::Deref for ClipboardGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ClipboardGattSession {
    fn clipboard_transport_error(&self, err: anyhow::Error) -> anyhow::Error {
        self.invalidate_link();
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
        channel: &ChannelRpcClient,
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
        let packet =
            crate::continuity::netbus::routes::NetBusSessionEngine::encode_ble_logical_open(
                1,
                logi_conn_id,
                "com.milink.service:universalClipboard",
                0x10,
                10_000,
                &request,
                d2d_keys,
                peer_key_index,
                local_cred,
            )
            .context("encode clipboard logical transport packet")?;
        self.write_clipboard_packet(&packet, "write clipboard logical handshake")
            .await
    }

    /// 使用 BLE 介质（medium_type = 2）发起 NetBus 逻辑通道握手。
    pub async fn handshake_universal_clipboard(
        &self,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        local_device_id: &str,
        local_device_name: Option<&str>,
        wifi_capabilities: u32,
    ) -> Result<ChannelRpcClient> {
        info!(%self.endpoint, "Preparing Quick-Connect PHYS_CONN_SYNC_DEVICE_INFO over GATT");
        let channel = ChannelRpcClient::new();
        let request_frame = LogiConnRequestFrame {
            further_confirm: false,
            service_name: "com.milink.service:universalClipboard".to_string(),
            private_data: channel.connection_private_data(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2, // 对应 ConnectMediumType.BLE = 2
            field7_enabled: true,
            options: Vec::new(),
        };
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;

        let conn_private_data = optional_encrypted_sync_info(10_000, 0x10,
            "com.milink.service:universalClipboard".into(), &request_inner_bytes,
            d2d_keys, peer_key_index, local_cred)?
            .map(|sync| sync.encode_to_vec()).unwrap_or_default();

        let device_id = local_device_id.to_string();
        let device_name = local_device_name
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::paths::default_device_name())
            .to_string();
        let phys_packet = BlePhysicalBootstrap::new(
            device_id,
            &device_name,
            local_cred.map(|(uid, _)| uid.as_str()),
            conn_private_data,
            false,
            wifi_capabilities,
        ).sync_packet()?;
        self.write_clipboard_packet(&phys_packet, "write initial physical handshake")
            .await?;
        debug!(%self.endpoint, "Quick-connect handshake sent successfully");
        Ok(channel)
    }

    /// 广播提供 `text_item` 时直接请求指定正文，否则先请求缩略记录。
    /// 根据 `sync_device_info` 决定是否交换设备信息；后台轮询可在安全等待点让出链路。
    pub(crate) async fn pull_long_text_with_key_and_device_info(
        &self,
        data_dir: &std::path::Path,
        fallback_short_id: [u8; 4],
        topics: &BleTopicServices,
        sequence_id: u8,
        text_item: Option<(u8, u8)>,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        sync_device_info: bool,
        claim_identity_eviction: &(dyn Fn() -> bool + Send + Sync),
        learned_adv_key: &mut Option<[u8; 32]>,
        mut background: Option<&mut BackgroundTicket>,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(
        String,
        Option<([u8; 32], u32)>,
        Option<TrustedDeviceInfoFrame>,
    )> {
        let direct_text_request = text_item.map(|(item_id, mime_code)| ClipboardTextRequest {
            sequence_id: i32::from(sequence_id),
            item_id: i32::from(item_id),
            mime_type: i32::from(mime_code),
        });
        if clipboard_poll_interrupted(background.as_deref_mut()).await {
            return Err(self.clipboard_transport_error(ClipboardPollPreempted.into()));
        }
        let mut notify_stream = self.subscribe_notifications().await.map_err(|err| {
            self.clipboard_transport_error(err.context("subscribe to clipboard notifications"))
        })?;
        if clipboard_poll_interrupted(background.as_deref_mut()).await {
            notify_stream.stop_forwarder().await;
            return Err(self.clipboard_transport_error(ClipboardPollPreempted.into()));
        }

        // 发起逻辑通道握手
        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            None,
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let initial_channel = self
            .handshake_universal_clipboard(
                d2d_keys,
                peer_key_index,
                local_cred,
                &local_short_id,
                local_device_info.map(|d| d.device_name.as_str()),
                topics.bindings.p2p.policy.wifi_capabilities(Some(false)),
            )
            .await
            .context("start clipboard physical handshake")?;
        let mut client_random = initial_channel.user_security_key();
        let mut active_proxy_key = client_random;
        let local_did = identity.as_ref().map(|id| id.did.clone()).unwrap_or_default();
        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);
        use crate::continuity::netbus::routes::NetBusSessionEngine;
        let logi_conn_id = NetBusSessionEngine::new_ble_connection_id();
        let logi_conn_id_mc = logi_conn_id.wrapping_add(1).max(101);
        let mut peer_logical_id = 1_u8;
        let mut mc_peer_logical_id: u8 = 0;
        let mut mc_route_requested = false;
        // 最近一次 00150323 请求的发起时刻；超过 3 s 无回复时允许补发一次。
        let mut mc_route_sent_at: Option<std::time::Instant> = None;
        // 00150323 路由已被手机接受后不再补发（回复可能只是慢，不是被忽略）。
        let mut mc_route_accepted = false;
        let mut mc_topic_authenticated = false;
        // 静默窗口后同连接重发逻辑握手的次数上限（1 次）；握手为无响应写，可能空中丢失。
        let mut handshake_repoked = false;
        let mut learned_session_key: Option<([u8; 32], u32)> = None;
        let mut learned_peer_device_info: Option<TrustedDeviceInfoFrame> = None;
        let read_deadline = Duration::from_secs(14);
        let mut frame_reassembler = GattFrameReassembler::new();

        let mut engine = NetBusSessionEngine::default();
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
                            %self.endpoint,
                            "BLE adv-key: 3s 内没有回包（手机忽略该请求）"
                        );
                        adv_key_refresh_result = Some("timeout".to_string());
                        adv_key_refresh_deadline = None;
                    }
                }
                let step_timeout = if engine.awaiting_physical_sync() {
                    NetBusSessionEngine::BLE_PHYSICAL_SYNC_TIMEOUT
                } else if got_clipboard_text.as_deref() == Some("")
                    && mc_route_requested
                    && learned_peer_device_info.is_none()
                {
                    Duration::from_secs(3)
                } else if got_clipboard_text.is_some()
                    && ble_notif_route.is_some()
                    && !topics.notify.has_encryption_key(
                            learned_peer_device_info
                                .as_ref()
                                .map(|d| d.device_id_short.as_str())
                                .unwrap_or(""),
                        )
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
                        if engine.on_physical_sync_timeout() {
                            info!(%self.endpoint, "PhysConn already in InitialConnectedState; sending logical SyncInfo directly");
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
                            if let (Some(keys), Some(cred)) = (auth_state.active_keys.as_ref(), local_cred)
                            {
                                if let Some(packet) = Self::build_device_info_route_packet(
                                    keys,
                                    cred,
                                    auth_state.peer_key_index,
                                    logi_conn_id_mc,
                                ) {
                                    mc_route_requested = true;
                                    mc_route_sent_at = Some(std::time::Instant::now());
                                    info!(%self.endpoint, key_idx = auth_state.peer_key_index, "Opening 00150323 SyncInfo route after quiet window");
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
                        && auth_state.not_started()
                    {
                        handshake_repoked = true;
                        info!(
                            %self.endpoint,
                            "Re-sending clipboard logical handshake after quiet window (proxy not established)"
                        );
                        self.send_clipboard_logical_handshake(
                            &initial_channel,
                            logi_conn_id,
                            auth_state.active_keys.as_ref().or(d2d_keys),
                            Some(auth_state.peer_key_index).or(peer_key_index),
                            local_cred,
                        )
                        .await?;
                        continue;
                    }
                    break;
                };
                debug!(%self.endpoint, bytes = data.len(), hex = hex::encode(&data), "Received notification payload on GATT notify");
                let Some(raw_payload) = frame_reassembler.feed(&data) else {
                    continue;
                };
                let payload_mode = BlePayloadMode::LegacyInitial;
                let payload = payload_mode.unwrap(&raw_payload);
                debug!(%self.endpoint, bytes = payload.len(), hex = hex::encode(payload), "Processing GATT channel payload");

                let decoded_payload = payload_mode.connected_payload(payload, auth_state.active_keys.as_ref());
                let channel_bytes = decoded_payload.as_ref();

                // 处理 Networking 模块载荷（00150323 路由上的 TrustedDeviceInfoFrame 交换）
                if let Ok((PayloadModule::Networking, net_body)) =
                    decode_typed_module_payload(channel_bytes)
                {
                    if mc_topic_authenticated && can_connect() && self.is_active() {
                        trusted_networking::record_adv_key(data_dir, identity.as_ref(), &auth_state, d2d_keys,
                            topics, payload, channel_bytes, net_body);
                    }
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        match exchange {
                            DeviceInfoExchange::Request { device } => {
                                info!(
                                    %self.endpoint,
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
                                        Some(&topics.notify),
                                        local_device_info,
                                        auth_state.active_keys.as_ref(),
                                    ) {
                                        let guard = ble_notif_route.get_or_insert_with(|| {
                                            host.attach_client_route(&peer_short_id)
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
                                    (local_device_info, auth_state.active_keys.as_ref())
                                {
                                    let dest_id = if mc_peer_logical_id != 0 {
                                        mc_peer_logical_id
                                    } else {
                                        peer_logical_id
                                    };
                                    if let Ok(reply_body) =
                                        build_device_info_reply(0, Some(dev_info.clone()))
                                    {
                                        if let Ok(tp) = crate::continuity::netbus::ble_session::encode_networking_packet(dest_id, &reply_body, keys) {
    let _ = self.write_payload(&tp).await;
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
                                    %self.endpoint,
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
                                        Some(&topics.notify),
                                        local_device_info,
                                        auth_state.active_keys.as_ref(),
                                    ) {
                                        let guard = ble_notif_route.get_or_insert_with(|| {
                                            host.attach_client_route(&peer_short_id)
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
                                    info!(%self.endpoint, server_channel_id = server_channel_id_for_text,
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
                                        (auth_state.active_keys.as_ref(), encode_typed_module_payload(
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
                                                    %self.endpoint,
                                                    "BLE adv-key: 发送 AdvKeyExchange::Request"
                                                );
                                                match self.write_payload(&packet).await {
                                                    Ok(()) => sent = true,
                                                    Err(err) => warn!(%self.endpoint, error = %format!("{err:#}"),
                                                        "BLE adv-key: 请求写入失败"),
                                                }
                                            }
                                        }
                                    }
                                    if !sent {
                                        info!(
                                            %self.endpoint,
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
                                        %self.endpoint,
                                        key_len = advertised_key.len(),
                                        fingerprint = %fingerprint,
                                        "BLE adv-key: 学到新的对端广播密钥"
                                    );
                                } else {
                                    tracing::debug!(
                                        %self.endpoint,
                                        fingerprint = %fingerprint,
                                        "BLE adv-key: 手机确认密钥未变化"
                                    );
                                }
                                adv_key_refresh_result = Some("reply".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::ReplyError { result } => {
                                info!(
                                    %self.endpoint,
                                    result,
                                    "BLE adv-key: 手机拒绝该请求（ReplyError）"
                                );
                                adv_key_refresh_result = Some("reply_error".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::Request => {
                                info!(
                                    %self.endpoint,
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
                    use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind, TopicRouteContext};
                    use interconnect_core::sdk::topic::{decode_compatible_topic_sync_records, TopicRecord};
                    // 只在已认证 Topic 线路上收发命名主题。兼容解包可能返回未经加密的原始数据，
                    // 因此重新验证线路头及 D2D 密文，不能使用展示设备信息推断可信身份。
                    let active = || can_connect() && self.is_active() && topics.bindings.sessions.is_active() && topics.bindings.p2p.stop.check().is_ok();
                    if mc_topic_authenticated && active() {
                        if let (Some(keys), Some(dev_info), Ok((2, true, encrypted))) =
                            (auth_state.active_keys.as_ref(), local_device_info, decode_phys_reuse_payload_v2(payload)) {
                            let peer = auth_state.completed_peer().and_then(|peer| {
                                let key = DirectionalD2dKeys::from_shared_session_key(auth_state.completed_key()?);
                                (key.inbound == keys.inbound && key.outbound == keys.outbound).then(|| {
                                    crate::continuity::netbus::peer::PeerIdentity::from_authenticated(None, &peer.subject.did, None)
                                }).flatten()
                            }).or_else(|| {
                                d2d_keys.filter(|initial| initial.inbound == keys.inbound && initial.outbound == keys.outbound)
                                    .and(topics.cached_peer.clone())
                            });
                            let verified = keys.open_inbound(encrypted).is_ok_and(|clear| clear == channel_bytes);
                            if let (Some(peer), true, Ok(records)) = (peer, verified, decode_compatible_topic_sync_records(mc_body)) {
                                let route = TopicRouteContext { peer, medium: MediumKind::Ble, direction: ChannelDirection::Outbound,
                                    trust: AuthenticatedTrust::SameAccount, channel_id: logi_conn_id_mc };
                                let destinations = vec![route.peer.short_id.to_string()];
                                for record in records {
                                    if let TopicRecord::Dynamic(record) = record {
                                        if let Ok(replies) = topics.bindings.dispatch_named_topic(&route, record, active) {
                                            for reply in replies {
                                                if !active() { break; }
                                                let packet = reply.encode_sync(&dev_info.device_id, &destinations)
                                                    .and_then(|body| encode_typed_module_payload(PayloadModule::MessageCenter, &body))
                                                    .and_then(|module| encode_connected_module_payload_v2(mc_peer_logical_id, &module, keys))
                                                    .and_then(|body| encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &body));
                                                if let Ok(packet) = packet { let _ = self.write_payload(&packet).await; }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // 处理代理通道创建响应（RESPONSE_CREATE_PROXY_CHANNEL / RESPONSE_PEER_PORT）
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
                                %self.endpoint,
                                server_channel_id,
                                sequence_id = request.sequence_id,
                                item_id = request.item_id,
                                mime_type = request.mime_type,
                                "Proxy opened; requesting advertised clipboard item directly"
                            );
                        } else {
                            info!(%self.endpoint, server_channel_id, "Proxy opened; requesting thumbnail metadata");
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
                            if let (Some(keys), Some(cred)) = (auth_state.active_keys.as_ref(), local_cred)
                            {
                                sleep(Duration::from_millis(80)).await;
                                if let Some(packet) = Self::build_device_info_route_packet(
                                    keys,
                                    cred,
                                    auth_state.peer_key_index,
                                    logi_conn_id_mc,
                                ) {
                                    mc_route_requested = true;
                                    mc_route_sent_at = Some(std::time::Instant::now());
                                    info!(%self.endpoint, key_idx = auth_state.peer_key_index, "Opening 00150323 SyncInfo route over BLE GATT for TrustedDeviceInfoFrame exchange");
                                    let _ = self.write_payload(&packet).await;
                                }
                            }
                        }
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA && proto.payload.len() >= 4 {
                        // 处理代理通道数据响应（EXTERNAL_DATA：ResponseThumbnailInfo / ResponseTextContent）
                        let raw_external_data = &proto.payload[4..];
                        let decoded_business =
                            decode_proxy_channel_business_packet(raw_external_data, &active_proxy_key);
                        let business_data = decoded_business.as_deref().unwrap_or(raw_external_data);
                        if let Some(response_status) = decode_clipboard_response_status(business_data) {
                            debug!(
                                %self.endpoint,
                                response_status,
                                "Received clipboard channel content response"
                            );
                        }
                        if let Some(summary) =
                            crate::continuity::channel_rpc::describe_clipboard_thumbnail_response(business_data)
                        {
                            debug!(%self.endpoint, %summary, "ResponseThumbnailInfo");
                        }
                        if let Some(request) = decode_clipboard_thumbnail_text_request(business_data) {
                            info!(
                                %self.endpoint,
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
                                info!(%self.endpoint, len = text.len(), "Successfully received full clipboard text from phone over GATT Channel!");
                                if !mc_route_requested || learned_peer_device_info.is_some() {
                                    return Ok(Some(text));
                                }
                                got_clipboard_text = Some(text);
                            }
                        }
                        if let Some(status) = decode_clipboard_response_status(business_data) {
                            if status != 0 {
                                info!(%self.endpoint, status, "Phone reports no clipboard record");
                                pending_text_request = None;
                                let waiting_notif_key = ble_notif_route.is_some()
                                    && !topics.notify.has_encryption_key(
                                            learned_peer_device_info
                                                .as_ref()
                                                .map(|d| d.device_id_short.as_str())
                                                .unwrap_or(""),
                                        );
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
                // 识别直接携带的剪贴板正文。
                if let Ok(Some(text)) = decode_clipboard_response_full_text(channel_bytes) {
                    if !text.is_empty() {
                        return Ok(Some(text));
                    }
                }

                // 识别 MiConnectFrame 中的 SyncInfo 或 Response。
                if let Ok(mc) = decode_miconnect_frame(payload) {
                    info!(%self.endpoint, "Received MiConnectFrame from phone");
                    if let Some(v0) = &mc.frame_v0 {
                        if let Some(phys) = &v0.phys_conn_frame {
                            if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                                if let Some(text) = got_clipboard_text.take() {
                                    return Ok(Some(text));
                                }
                                return Err(GattPeerDisconnected.into());
                            }
                            if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 && engine.on_physical_sync_response() {
                                info!(%self.endpoint, "Physical connection confirmed by phone, sending logical SyncInfo");
                                self.send_clipboard_logical_handshake(
                                    &initial_channel, logi_conn_id, d2d_keys, peer_key_index, local_cred,
                                ).await?;
                            }
                        }
                        for logi in &v0.logi_conn_frames {
                            if logi.local_id != 0 && logi.remote_id == 1 {
                                peer_logical_id = logi.local_id as u8;
                            }
                            // 接收手机主动打开的逻辑路由，例如 MiShare 的 P2P 升级。
                            if (logi.remote_id == 0 || logi.remote_id == 3)
                                && logi.logi_conn_id != logi_conn_id
                                && logi.logi_conn_id != logi_conn_id_mc
                            {
                                if let (Some(keys), Some((account_uid, cred))) =
                                    (auth_state.active_keys.as_ref(), local_cred)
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
                                                    %self.endpoint,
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
                                                        auth_state.peer_key_index.max(1),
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
                                                            topics.bindings.p2p.handoff.register_pending_p2p_channel_server(
                                                                crate::continuity::transport::p2p::P2pHandoffKey::ble_outbound(self.endpoint.peripheral_id.clone(), in_conn_id),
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
                                                            resp.upgrade = topics.bindings.p2p.policy.p2p_query_response(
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
                                                topics.bindings.p2p.handoff.register_pending_p2p_channel_server(
                                                    crate::continuity::transport::p2p::P2pHandoffKey::ble_outbound(self.endpoint.peripheral_id.clone(), in_conn_id),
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
                                                resp.upgrade = topics.bindings.p2p.policy.p2p_query_response(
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
                                                    %self.endpoint,
                                                    in_conn_id,
                                                    "Received P2P ServerAvailable over BLE GATT; spawning P2P client worker"
                                                );
                                                crate::continuity::transport::p2p::spawn_p2p_client_upgrade_worker(
                                                    data_dir.to_path_buf(),
                                                    avail.clone(),
                                                    3,
                                                    in_peer_id,
                                                    in_conn_id,
                                                    topics.bindings.p2p.policy.p2p_upgrade_allowed(false),
                                                    local_short_id.clone(),
                                                    local_did.clone(),
                                                    local_device_info
                                                        .map(|d| d.device_name.clone())
                                                        .unwrap_or_else(|| crate::paths::default_device_name().to_string()),
                                                    account_uid.clone(),
                                                    keys.clone(),
                                                    Some(crate::continuity::transport::p2p::P2pHandoffKey::ble_outbound(self.endpoint.peripheral_id.clone(), in_conn_id)),
                                                    None,
                                                    None,
                                                    None,
                                                    None,
                                                    &topics.bindings,
                                                );
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            if let Ok(inner) = decode_protocol_logical_frame(logi, auth_state.active_keys.as_ref()) {
                                match &inner.frame {
                                    Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                        if logi.remote_id == 2 {
                                            mc_peer_logical_id = logi.local_id as u8;
                                            info!(%self.endpoint, status = resp.status, mc_peer_logical_id, "Received LogiConnResponse for 00150323! Acknowledging and sending TrustedDeviceInfoFrame");
                                            mc_route_accepted = true;
                                            mc_topic_authenticated = resp.status == 0 && logi.encrypt
                                                && logi.logi_conn_id == logi_conn_id_mc && logi.local_id == u32::from(mc_peer_logical_id)
                                                && mc_peer_logical_id != 0;
                                            let ack_inner = crate::continuity::netbus::routes::accepted_response_ack();
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                                2,
                                                mc_peer_logical_id,
                                                logi_conn_id_mc,
                                                &ack_inner,
                                                auth_state.active_keys.as_ref(),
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
                                                    (local_device_info, auth_state.active_keys.as_ref())
                                                {
                                                    if claim_identity_eviction() {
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
                                                        if let Ok(tp) = crate::continuity::netbus::ble_session::encode_networking_packet(mc_peer_logical_id, &req_body, keys) {
    let _ = self.write_payload(&tp).await;
}
                                                    }
                                                }
                                            }
                                        } else {
                                            info!(%self.endpoint, status = resp.status, "Received LogiConnResponse from phone");
                                            if resp.status != 0 {
                                                bail!("phone rejected clipboard logical channel (status={})", resp.status);
                                            }
                                            let ack_inner = crate::continuity::netbus::routes::accepted_response_ack();
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &ack_inner, auth_state.active_keys.as_ref()) {
                                                if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                    self.write_clipboard_packet(&packet, "acknowledge clipboard logical connection").await?;
                                                }
                                            }
                                            info!(%self.endpoint, "LogiConnResponse acknowledged, awaiting ResponseOfPeerPort");
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                        info!(%self.endpoint, key_index = auth.key_index, "Received AuthHandshake from phone, continuing SameAccount handshake");
                                        if let Some(auth_reply) = auth_state.receive(&auth) {
                                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &auth_reply, None) {
                                                        if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                            self.write_clipboard_packet(&packet, "write clipboard authentication reply").await?;
                                                        }
                                                    }
                                                }
                                        if let Some(sk) = auth_state.completed_key() {
                                                    learned_session_key = Some((sk, auth_state.peer_key_index));
                                                    let keys = DirectionalD2dKeys::from_shared_session_key(sk);
                                                    let channel = ChannelRpcClient::new();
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
                                                            info!(%self.endpoint, bytes = packet.len(), "Writing authenticated LogiConnRequest to GATT");
                                                            self.write_clipboard_packet(&packet, "write authenticated clipboard logical request").await?;
                                                        }
                                                    }
                                                    auth_state.active_keys = Some(keys);
                                                }
                                    }
                                    Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                        if sync_info.device_key == 0 {
                                            info!(%self.endpoint, "Received reciprocal SyncInfo from phone, starting SameAccount DeviceAuth");
                                            if let Some(auth_frame) = auth_state.start_from_sync(false) {
                                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(1, peer_logical_id, logi_conn_id, &auth_frame, None) {
                                                            if let Ok(packet) = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes) {
                                                                info!(%self.endpoint, bytes = packet.len(), "Writing first DeviceAuth handshake packet to GATT");
                                                                self.write_clipboard_packet(&packet, "write initial clipboard DeviceAuth").await?;
                                                            }
                                                        }
                                                    }
                                        } else {
                                            info!(%self.endpoint, device_key = sync_info.device_key, "Phone accepted Quick-Connect SyncInfo");
                                        }
                                    }
                                    Some(logi_conn_inner_frame::Frame::Disconnect(_)) if logi.logi_conn_id == logi_conn_id_mc => {
                                        mc_topic_authenticated = false;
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
                info!(%self.endpoint, "BLE adv-key: 会话结束前未收到回复");
            }
            Ok::<_, anyhow::Error>(got_clipboard_text.take())
        })
        .await;

        // 本次 GATT 拉取结束，释放通知路由；后续连接可以重新协商密钥。
        drop(ble_notif_route.take());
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
                    self.endpoint
                )));
            }
        };

        if let Some(text) = text_opt {
            if !text.is_empty() {
                info!(%self.endpoint, text_len = text.len(), "Successfully retrieved long text via GATT");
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
            %self.endpoint,
            channel_id = server_channel_id_for_text,
            sequence_id = request.sequence_id,
            item_id = request.item_id,
            mime_type = request.mime_type,
            "Sending full text content request"
        );
        let req_text_bytes =
            encode_request_text_content(request.sequence_id, request.item_id, request.mime_type);
        self.send_clipboard_business_request(
            server_channel_id_for_text,
            peer_logical_id,
            &active_proxy_key,
            &req_text_bytes,
        )
        .await?;
        frame_reassembler.clear();
        let text_fallback = timeout(Duration::from_secs(2), async {
            while let Some(data) = self.recv_clipboard_notification(
                &mut notify_stream,
                if pending_text_request.is_none() { background.as_deref_mut() } else { None },
            ).await? {
                let Some(raw_payload) = frame_reassembler.feed(&data) else {
                    continue;
                };
                let payload_mode = BlePayloadMode::Channel;
                let payload = payload_mode.unwrap(&raw_payload);

                // 回退正文阶段同样尊重对端主动断开，不等通知流关闭后再按传输故障重试。
                if decode_miconnect_frame(payload).ok()
                    .and_then(|frame| frame.frame_v0?.phys_conn_frame)
                    .is_some_and(|phys| phys.frame_type == PhysConnFrameType::DisconnectRequest as i32)
                {
                    return Err(GattPeerDisconnected.into());
                }

                let decoded_payload = payload_mode.connected_payload(payload, auth_state.active_keys.as_ref());
                let unwrapped = decoded_payload.as_ref();
                if let Ok((PayloadModule::Networking, net_body)) =
                    decode_typed_module_payload(unwrapped)
                {
                    if mc_topic_authenticated && can_connect() && self.is_active() {
                        trusted_networking::record_adv_key(data_dir, identity.as_ref(), &auth_state, d2d_keys,
                            topics, payload, unwrapped, net_body);
                    }
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        match exchange {
                            DeviceInfoExchange::Request { device }
                            | DeviceInfoExchange::Reply {
                                result: 0,
                                device: Some(device),
                            } => {
                                info!(
                                    %self.endpoint,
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
                                        if let Some(keys) = auth_state.active_keys.as_ref() {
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
                                                        %self.endpoint,
                                                        "BLE adv-key: 发送 AdvKeyExchange::Request"
                                                    );
                                                    match self.write_payload(&packet).await {
                                                        Ok(()) => sent = true,
                                                        Err(err) => warn!(%self.endpoint, error = %format!("{err:#}"),
                                                            "BLE adv-key: 请求写入失败"),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !sent {
                                        info!(
                                            %self.endpoint,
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
                                    %self.endpoint,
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
                                    %self.endpoint,
                                    result,
                                    "BLE adv-key: 手机拒绝该请求（ReplyError）"
                                );
                                adv_key_refresh_result = Some("reply_error".to_string());
                                adv_key_refresh_deadline = None;
                            }
                            AdvKeyExchange::Request => {
                                info!(
                                    %self.endpoint,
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
                            info!(%self.endpoint, status, "Full text content response status");
                            if status != 0 {
                                return Ok(String::new());
                            }
                        }
                        if let Ok(Some(text)) = decode_clipboard_response_full_text(business_data)
                        {
                            info!(%self.endpoint, len = text.len(), "Received full text content over GATT Channel!");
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
        .with_context(|| format!("Timeout waiting for full clipboard text from {}", self.endpoint))??;
        Ok((text_fallback, learned_session_key, learned_peer_device_info))
    }

    /// 单次连接并按广告条目拉取正文；周期重拉允许在等待通知时让出链路。
    pub(crate) async fn fetch_long_text(
        adapter: Arc<BleSessionManager>,
        data_dir: &std::path::Path,
        fallback_short_id: [u8; 4],
        topics: &BleTopicServices,
        addr: Address,
        sequence_id: u8,
        text_item: Option<(u8, u8)>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        adv_keys: &[([u8; 32], String)],
        background: Option<&mut BackgroundTicket>,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<String> {
        let mut ignored_adv_key = None;
        let (text, _, _, _) = Self::fetch_long_text_with_key_and_device_info(
            adapter,
            data_dir,
            fallback_short_id,
            topics,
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
            &|| false,
            &mut ignored_adv_key,
            background,
            can_connect,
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
        let mc_req = crate::continuity::netbus::ble_session::message_center_request(false);
        let mc_req_bytes = encode_logi_conn_inner_frame(&mc_req).ok()?;
        let sync_info = sync_info_inner_frame(
            encrypted_sync_info(
                10_000,
                0x10,
                "00150323".to_string(),
                device_key_index,
                keys,
                account_uid,
                cred,
                &mc_req_bytes,
            )
            .ok()?,
        );
        let frame_bytes =
            encode_protocol_miconnect_frame(2, 0, logi_conn_id_mc, &sync_info, None).ok()?;
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame_bytes).ok()
    }

    /// 单次连接并拉取正文，同时返回新学到的 D2D 密钥、对端设备信息及实际 LE 地址。
    pub(crate) async fn fetch_long_text_with_key_and_device_info(
        adapter: Arc<BleSessionManager>,
        data_dir: &std::path::Path,
        fallback_short_id: [u8; 4],
        topics: &BleTopicServices,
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
        claim_identity_eviction: &(dyn Fn() -> bool + Send + Sync),
        learned_adv_key: &mut Option<[u8; 32]>,
        mut background: Option<&mut BackgroundTicket>,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(
        String,
        Option<([u8; 32], u32)>,
        Option<TrustedDeviceInfoFrame>,
        Address,
    )> {
        if adapter.is_interactive_pending() {
            bail!("Skipped background BLE clipboard pull while interactive GATT task is pending");
        }
        let _session_guard = if let Some(ticket) = background.as_deref_mut() {
            tokio::select! {
                biased;
                _ = ticket.interrupted() => return Err(ClipboardPollPreempted.into()),
                guard = adapter.acquire(addr) => guard?,
            }
        } else {
            adapter.acquire(addr).await?
        };
        if adapter.is_interactive_pending() {
            bail!("Aborted background BLE clipboard pull to yield to interactive GATT task");
        }
        let mut last_err = None;
        for attempt in 0..2 {
            // 等待设备锁或重试期间账号、广播类型和端点可能已变化，必须重新准入。
            if !can_connect() {
                bail!("BLE clipboard peer is no longer eligible for automatic connection");
            }
            if clipboard_poll_interrupted(background.as_deref_mut()).await {
                return Err(ClipboardPollPreempted.into());
            }
            let client = match adapter.connect(addr, can_connect).await {
                Ok(c) => Self(c),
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
            if !can_connect() {
                bail!("BLE clipboard peer admission changed during connection");
            }
            let actual_addr = client.endpoint.address.unwrap_or(addr);
            let res = client
                .pull_long_text_with_key_and_device_info(
                    data_dir,
                    fallback_short_id,
                    topics,
                    sequence_id,
                    text_item,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    adv_keys,
                    local_device_info.as_ref(),
                    sync_device_info,
                    claim_identity_eviction,
                    learned_adv_key,
                    background.as_deref_mut(),
                    can_connect,
                )
                .await;
            drop(client);
            match res {
                Ok((text, d2d, peer_info)) => return Ok((text, d2d, peer_info, actual_addr)),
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
    async fn explicit_peer_disconnect_is_neither_transport_retry_nor_preemption() {
        let err = prioritize_clipboard_error(GattPeerDisconnected.into(), None).await;
        assert!(is_clipboard_peer_disconnected(&err));
        assert!(!is_clipboard_transport_failure(&err));
        assert!(!is_clipboard_poll_preempted(&err));
    }

    #[tokio::test]
    async fn urgent_advertisement_during_failed_connection_requeues_background() {
        let priority = super::super::ble_priority::ClipboardPriority::new();
        let mut ticket = priority.ticket();
        let urgent = priority.enter();
        let err = prioritize_clipboard_error(
            anyhow::anyhow!("notification subscription failed"),
            Some(&mut ticket),
        )
        .await;
        assert!(is_clipboard_poll_preempted(&err));
        drop(urgent);

        let mut next = priority.ticket();
        let err = prioritize_clipboard_error(
            anyhow::anyhow!("notification subscription failed"),
            Some(&mut next),
        )
        .await;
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
            decode_proxy_response(
                CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
                &proxy.encode_to_vec()
            )
            .unwrap(),
            (7, vec![0x11; 32])
        );

        let peer_port = ResponseOfPeerPort {
            server_channel_id: 9,
            port: 1234,
            user_security_key: vec![0x22; 32],
            ..Default::default()
        };
        assert_eq!(
            decode_proxy_response(
                CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
                &peer_port.encode_to_vec()
            )
            .unwrap(),
            (9, vec![0x22; 32])
        );
    }

    #[test]
    fn missing_or_rejected_proxy_cannot_open_a_clipboard_channel() {
        let missing = ResponseOfCreateProxyChannel::default();
        assert!(decode_proxy_response(
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
            &missing.encode_to_vec(),
        )
        .is_err());

        let rejected = ResponseOfPeerPort {
            server_channel_id: 9,
            status: 1,
            ..Default::default()
        };
        assert!(decode_proxy_response(
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
            &rejected.encode_to_vec(),
        )
        .is_err());
    }
}

/// BLE MessageCenter 业务路由能力由当前运行实例注入。
pub(crate) struct BleTopicServices {
    pub(crate) bindings: crate::continuity::session::bindings::SessionBindings,
    pub(crate) notify: Arc<crate::services::notify_trans::NotifyTransService>,
    pub(crate) cached_peer: Option<crate::continuity::netbus::peer::PeerIdentity>,
}
