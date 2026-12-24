//! BLE GATT 小米互传文件数据面（`com.miui.mishare.connectivity:miShareBasic`）。

use interconnect_core::driver_api::BleEndpoint;
use interconnect_core::sdk::ble::{BleSessionManager, GattClient};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_proxy_channel_business_packet,
    ChannelRpcClient, CHANNEL_PROTOCOL_EXTERNAL_DATA,
    CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::netbus::ble_session::{
    encrypted_sync_info, BlePhysicalBootstrap, BleAuthentication, BlePayloadMode,
    business_request, encode_logical_packet, BleBusinessLink, BleOpening, BleProxyChannel, BleBusinessFrame, run_interactive_gatt_once,
};
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    encode_logi_conn_inner_frame,
    logi_conn_inner_frame, request_inner_frame,
    sync_info_inner_frame,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, parse_device_info_exchange,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use anyhow::{bail, Context, Result};
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, info, warn};

pub(crate) struct MiShareGattSession(GattClient);

impl std::ops::Deref for MiShareGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl MiShareGattSession {
    /// 通过已认证的 BLE GATT 互联通道向手机流式发送本地文件。
    pub async fn send_mishare_file(
        adapter: Arc<BleSessionManager>,
        ft_engine: Arc<super::FileTransferEngine>,
        endpoint: BleEndpoint,
        fallback_short_id: [u8; 4],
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
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        p2p: &interconnect_core::sdk::P2pPolicy,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<String> {
        // 互传已经开始后不得隐式重复传输，尤其不能重试对端主动拒连。
        run_interactive_gatt_once(&adapter, endpoint, can_connect, "MiShare", |client| async move {
            Self(client)
            .send_mishare_file_inner(
                ft_engine,
                fallback_short_id,
                file_path,
                transfer_id,
                local_device_name,
                d2d_keys.as_ref(),
                peer_key_index,
                local_cred.as_ref(),
                identity,
                local_device_info.as_ref(),
                &mut progress_cb,
                cancel.as_ref(),
                p2p,
                stop,
            )
            .await
        }).await
    }

    async fn send_mishare_file_inner(
        &self,
        ft_engine: Arc<super::FileTransferEngine>,
        fallback_short_id: [u8; 4],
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
        p2p: &interconnect_core::sdk::P2pPolicy,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<String> {
        use crate::continuity::channel_rpc::{
            parse_file_stream_accept,
            parse_file_stream_success, wrap_file_stream_data, wrap_file_stream_state,
            wrap_packet_file_metadata_with_tag,
        };
        use crate::services::file_transfer::protocol::{
            evaluate_mishare_send_request_response, validate_mishare_complete_response,
            MiShareFileInfo, MiShareFileSendComplete, MiShareFileSendCompleteResponse,
            MiShareFileSendProtocol, MiShareFileSendRequest, MiShareFileSendRequestResponse,
            MiShareSendRequestReply, MishareControlSession, MISHARE_TAG_FILE_SEND_CANCEL,
            MISHARE_TAG_FILE_SEND_COMPLETE, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
            MISHARE_TAG_FILE_SEND_ERROR, MISHARE_TAG_FILE_SEND_REQUEST,
            MISHARE_TAG_FILE_SEND_RESPONSE,
        };

        let meta = crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
            file_path,
            transfer_id,
        )
        .with_context(|| {
            format!(
                "Failed to prepare outbound metadata for {}",
                file_path.display()
            )
        })?;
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

        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_device_info.map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::new();
        let mut proxy = BleProxyChannel::new(channel.user_security_key());
        let service_name = "com.miui.mishare.connectivity:miShareBasic".to_string();
        // 策略禁用 Wi-Fi Direct 时保留 BLE 路由；请求介质 32 表示 P2P。
        let p2p_upgrade = p2p.p2p_upgrade_allowed(false)
            .then(|| p2p.build_p2p_upgrade_query_frame());
        let request_frame = business_request(
            false,
            service_name.clone(),
            channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
            0x30,
            15_000,
            if p2p_upgrade.is_some() { 32 } else { 2 },
        );
        let mut request_inner = request_inner_frame(request_frame);
        request_inner.upgrade = p2p_upgrade;
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner =
            crate::continuity::netbus::ble_session::message_center_request(false);
        let open_mc_first = local_device_info.is_some();
        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);
        let logi_conn_id_mc = crate::continuity::netbus::routes::NetBusSessionEngine::new_ble_connection_id();
        let logi_conn_id = logi_conn_id_mc.wrapping_add(1).max(101);
        let (local_id, connection_id, first) = if open_mc_first {
            (1, logi_conn_id_mc, &mc_request_inner)
        } else {
            (2, logi_conn_id, &request_inner)
        };
        let mut link = BleBusinessLink::prepare(
            &mut auth_state, local_id, connection_id, first,
            15_000, peer_key_index, local_cred, BleOpening::Request,
        )?;
        let account_uid = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()));

        let phys_packet = BlePhysicalBootstrap::new(
            local_short_id,
            crate::paths::device_name_or_default(local_device_name),
            account_uid,
            link.take_private_data(),
            false,
            p2p.wifi_capabilities(Some(false)),
        ).sync_packet()?;
        self.write_payload(&phys_packet).await?;

        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut mishare_route_requested = !open_mc_first;

        let mut control = MishareControlSession::default();
        let mut file_meta_sent = false;
        let mut peer_task_id: Option<String> = None;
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
                let wait_dur = link.wait_duration(|| if stream_acked_by_phone {
                    Duration::from_millis(2500)
                } else if stream_finished_at.is_some() {
                    Duration::from_secs(3)
                } else {
                    Duration::from_secs(35)
                });
                let raw_payload = match link.reader.receive(&mut notify_stream, wait_dur, |data| debug!(%self.endpoint, bytes = data.len(), "MiShare GATT notify")).await {
                    BleBusinessFrame::Frame(payload) => payload,
                    BleBusinessFrame::Partial => continue,
                    BleBusinessFrame::Closed => {
                        if stream_acked_by_phone && complete_sent && !cancel() {
                            info!(
                                %self.endpoint,
                                %transfer_id,
                                "手机已确认 BLE 文件流接收完成，未额外返回 FileSendCompleteResponse（或已关闭通道），按完成收尾"
                            );
                            progress_cb(file_size, true);
                            return Ok("蓝牙".to_string());
                        }
                        break;
                    }
                    BleBusinessFrame::Timeout => {
                        if link.on_timeout() {
                            if let Some(packet) = link.opening() { self.write_payload(packet).await?; }
                            continue;
                        }
                        if stream_finished_at.is_some() && !complete_sent {
                            complete_sent = true;
                            ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::AwaitingConfirmation);
                            info!(%self.endpoint, "Sending deferred MiShare FileSendComplete after stream timeout");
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
                            for packet in proxy.business_packets(peer_logical_id, &comp_proto)? {
                                let tp = packet?;
                                self.write_stream_payload(&tp).await?;
                            }
                            continue;
                        }
                        if stream_acked_by_phone && complete_sent && !cancel() {
                            info!(
                                %self.endpoint,
                                %transfer_id,
                                "手机已确认 BLE 文件流接收完成，未额外返回 FileSendCompleteResponse（或已关闭通道），按完成收尾"
                            );
                            progress_cb(file_size, true);
                            return Ok("蓝牙".to_string());
                        }
                        if complete_sent {
                            bail!("互传数据已发送，但手机未确认业务完成");
                        }
                        break;
                    }
                };
                let payload_mode = BlePayloadMode::Channel;
                let payload = payload_mode.unwrap(&raw_payload);

                let decoded_payload = payload_mode.connected_payload(payload, auth_state.active_keys.as_ref());
                let channel_bytes = decoded_payload.as_ref();

                if let Ok((PayloadModule::Networking, net_body)) =
                    decode_typed_module_payload(channel_bytes)
                {
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        match exchange {
                            DeviceInfoExchange::Request { device } => {
                                info!(%self.endpoint, peer_name = %device.device_name, "MiShare GATT received phone TrustedDeviceInfoFrame request");
                                if let (Some(dev_info), Some(keys)) =
                                    (local_device_info, auth_state.active_keys.as_ref())
                                {
                                    if let Ok(reply_body) =
                                        build_device_info_reply(0, Some(dev_info.clone()))
                                    {
                                        if let Ok(tp) = crate::continuity::netbus::ble_session::encode_networking_packet(mc_peer_logical_id, &reply_body, keys) {
                                            let _ = self.write_payload(&tp).await;
                                        }
                                    }
                                }
                            }
                            DeviceInfoExchange::Reply {
                                result: 0,
                                device: Some(device),
                            } => {
                                info!(%self.endpoint, peer_name = %device.device_name, "MiShare GATT received phone TrustedDeviceInfoFrame reply! Now opening miShareBasic channel");
                            }
                            _ => {}
                        }
                        if !mishare_route_requested {
                            mishare_route_requested = true;
                            if let (Some(keys), Some((account_uid, cred))) =
                                (auth_state.active_keys.as_ref(), local_cred)
                            {
                                if let Ok(sync_info) = encrypted_sync_info(
        15_000, 0x30, service_name.clone(), auth_state.peer_key_index, keys, account_uid, cred, &request_inner_bytes,
    ) {
        let sync_info = sync_info_inner_frame(sync_info);
                                    if let Ok(packet) = encode_logical_packet(2, 0, logi_conn_id, &sync_info, None) {
                                        let _ = self.write_payload(&packet).await;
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
                        let server_channel_id = proxy.accept_response(proto.protocol_type, proto.payload)?;
                        info!(
                            %self.endpoint,
                            server_channel_id,
                            file = %file_name,
                            "MiShare channel opened by phone over BLE GATT! Sending FileSendRequest"
                        );
                        if cancel() { bail!("互传发送已取消"); }
                        ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::AwaitingAcceptance);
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
                        for packet in proxy.business_packets(peer_logical_id, &req_proto)? {
                            let tp = packet?;
                            self.write_payload(&tp).await?;
                        }
                        continue;
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                        && proto.payload.len() >= 4
                    {
                        let raw_ext = &proto.payload[4..];
                        let decoded =
                            decode_proxy_channel_business_packet(raw_ext, proxy.key());
                        let business = decoded.as_deref().unwrap_or(raw_ext);

                        if parse_file_stream_accept(business).is_ok() && !file_stream_sent {
                            file_stream_sent = true;
                            info!(%self.endpoint, "Phone accepted MiShare Packet::FromFile! Streaming file chunks over GATT");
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
                                for packet in proxy.raw_packets(peer_logical_id, &block)? {
                                    let tp = packet?;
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
                            for packet in proxy.raw_packets(peer_logical_id, &end_state)? {
                                let tp = packet?;
                                self.write_stream_payload(&tp).await?;
                            }
                            stream_finished_at = Some(std::time::Instant::now());
                        }

                        if parse_file_stream_success(business).is_ok() {
                            stream_acked_by_phone = true;
                            if !complete_sent {
                                complete_sent = true;
                                ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::AwaitingConfirmation);
                                info!(%self.endpoint, "Phone confirmed MiShare file stream! Sending FileSendComplete");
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
                                for packet in proxy.business_packets(peer_logical_id, &comp_proto)? {
                                    let tp = packet?;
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
                                    match evaluate_mishare_send_request_response(transfer_id, &resp)
                                    {
                                        MiShareSendRequestReply::Rejected(reason) => {
                                            ft_engine.mark_rejected(transfer_id, &reason);
                                            bail!(
                                                "手机拒绝了隔空互传请求 (reject_reason={reason})"
                                            );
                                        }
                                        MiShareSendRequestReply::Accepted {
                                            peer_task_id: accepted_task_id,
                                        } => {
                                            peer_task_id = accepted_task_id;
                                        }
                                    }
                                    if !file_meta_sent {
                                        file_meta_sent = true;
                                        ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::Transferring);
                                        info!(%self.endpoint, "Phone accepted FileSendRequest! Sending Packet::FromFile metadata");
                                        let file_meta = wrap_packet_file_metadata_with_tag(
                                            expected_file_len,
                                            &mime_type,
                                            &file_name,
                                            &file_id,
                                        )?;
                                        for packet in proxy.raw_packets(peer_logical_id, &file_meta)? {
                                            let tp = packet?;
                                            self.write_payload(&tp).await?;
                                        }
                                    }
                                }
                                MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE => {
                                    let response = MiShareFileSendCompleteResponse::decode(mishare_proto.body.as_slice())?;
                                    if !complete_sent || cancel() { continue; }
                                    validate_mishare_complete_response(
                                        transfer_id,
                                        peer_task_id.as_deref(),
                                        &response,
                                    )?;
                                    info!(%self.endpoint, "Phone sent FileSendCompleteResponse! MiShare BLE transfer complete");
                                    progress_cb(file_size, true);
                                    sleep(Duration::from_millis(250)).await;
                                    return Ok("蓝牙".to_string());
                                }
                                MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR => {
                                    if let Some(reply_bytes) =
                                        control.handle(&ft_engine, business, None, || !cancel() && !stop.is_stopped())
                                    {
                                        for packet in proxy.business_packets(peer_logical_id, &reply_bytes)? {
                                            let tp = packet?;
                                            let _ = self.write_payload(&tp).await;
                                        }
                                    }
                                    bail!("手机取消或中止了隔空互传 (tag={})", mishare_proto.tag);
                                }
                                _ => {
                                    if let Some(reply_bytes) =
                                        control.handle(&ft_engine, business, None, || !cancel() && !stop.is_stopped())
                                    {
                                        for packet in proxy.business_packets(peer_logical_id, &reply_bytes)? {
                                            let tp = packet?;
                                            self.write_payload(&tp).await?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(inbound) = link.control(payload)? {
                        if let Some(packet) = inbound.opening { self.write_payload(packet).await?; }
                        let mishare_local_id: u32 = if open_mc_first { 2 } else { 1 };
                        for logi in &inbound.frames {
                            let is_mc_frame = crate::continuity::netbus::routes::is_ble_message_center_frame(
                                logi, open_mc_first, logi_conn_id_mc, mishare_route_requested,
                            );
                            if logi.local_id != 0 && logi.remote_id != 0 {
                                if is_mc_frame {
                                    mc_peer_logical_id = logi.local_id as u8;
                                } else {
                                    peer_logical_id = logi.local_id as u8;
                                }
                            }
                            if let Ok(inner) =
                                decode_protocol_logical_frame(logi, auth_state.active_keys.as_ref())
                            {
                                if let Some(ref upg) = inner.upgrade {
                                    if let Some(ref avail) = upg.server_available {
                                        if let Some(ref srv_cfg) = avail.server_config {
                                            if let Some(ref p2p_cfg) = srv_cfg.wifi_p2p_config {
                                                let result = ft_engine.send_file_via_p2p_kcp_with_progress(
                                                    p2p_cfg, file_path, transfer_id, local_device_name,
                                                    fallback_short_id, auth_state.active_keys.as_ref(),
                                                    auth_state.completed_key().map(|_| auth_state.peer_key_index).or(peer_key_index),
                                                    local_cred, identity.as_ref(),
                                                    local_device_info, p2p, stop, cancel, &mut progress_cb,
                                                );
                                                match result {
                                                    Ok(_) => {
                                                        progress_cb(file_size, true);
                                                        return Ok("Wi-Fi 直连".to_string());
                                                    }
                                                    Err(error) if cancel() || stop.is_stopped()
                                                        || error.is::<super::engine::MishareBusinessPhaseError>() => return Err(error),
                                                    Err(error) => {
                                                        warn!(%error, "互传 P2P 尚未进入业务阶段，继续 BLE 传输");
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                match &inner.frame {
                                    Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                        if logi.remote_id == 1 && open_mc_first {
                                            let info = local_device_info.filter(|_| resp.status == 0);
                                            let _ = auth_state.acknowledge(self, (1, mc_peer_logical_id, logi_conn_id_mc), info).await;
                                        } else {
                                            if resp.status != 0 {
                                                bail!(
                                                    "Phone rejected MiShare logical channel (status={})",
                                                    resp.status
                                                );
                                            }
                                            let _ = auth_state.acknowledge(self, (2, peer_logical_id, logi_conn_id), None).await;
                                        }
                                    }
                                    Some(frame @ (logi_conn_inner_frame::Frame::AuthHandshake(_) | logi_conn_inner_frame::Frame::SyncInfo(_))) => {
                                        let route = crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, mishare_local_id as u8);
                                        if let Some(packet) = auth_state.handshake_reply(frame, route, true) {
                                            self.write_payload(&packet).await?;
                                        }
                                        if auth_state.pending_open_key().is_some() {
                                            let request = if open_mc_first && route.0 == 1 {
                                                crate::continuity::netbus::ble_session::message_center_request(true)
                                            } else {
                                                request_inner_frame(business_request(
                                                    true, service_name.clone(),
                                                    channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
                                                    0x30, 15_000, 2,
                                                ))
                                            };
                                            auth_state.open_authenticated(self, route, &request).await?;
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
            bail!("MiShare BLE GATT channel closed before transfer completed")
        }
        .await;
        channel_res.context("MiShare transfer over BLE GATT failed")
    }
}
