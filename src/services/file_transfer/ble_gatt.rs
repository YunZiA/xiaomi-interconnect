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

mod basic;
mod route;
pub(crate) use basic::DirectTarget;
pub(crate) use route::{DirectUnavailable, GattTransfer};
use super::protocol::FileTransferMetaRequest;

pub(crate) struct MiShareGattSession(GattClient);

impl std::ops::Deref for MiShareGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl MiShareGattSession {
    /// 单批直连和同网并发尝试仅用 GATT 协商。文件请求一经发出，本次任务不再交给另一条线路。
    pub async fn send_mishare_file(
        adapter: Arc<BleSessionManager>,
        ft_engine: Arc<super::FileTransferEngine>,
        endpoint: BleEndpoint,
        fallback_short_id: [u8; 4],
        file_path: &std::path::Path,
        meta: &FileTransferMetaRequest,
        local_device_name: &str,
        target: Option<DirectTarget<'_>>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        mut progress_cb: impl FnMut(i64, bool),
        cancel: &(dyn Fn() -> bool + Send + Sync),
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        p2p: &interconnect_core::sdk::P2pPolicy,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<GattTransfer> {
        anyhow::ensure!(
            ft_engine.primary_send_enabled() && !ft_engine.same_account_wlan_only(),
            "当前互传发送身份不支持蓝牙协商"
        );
        // 互传已经开始后不得隐式重复传输，尤其不能重试对端主动拒连。
        let mut connected = false;
        let result = run_interactive_gatt_once(&adapter, endpoint, can_connect, "MiShare", |client| {
            connected = true;
            async move {
                Self(client).send_mishare_file_inner(
                    ft_engine, fallback_short_id, file_path, meta, local_device_name, target,
                    d2d_keys.as_ref(), peer_key_index, local_cred.as_ref(), identity,
                    local_device_info.as_ref(), &mut progress_cb, cancel, p2p, stop,
                ).await
            }
        }).await;
        // 仅在尚未进入认证回调时把底层 GATT 建连失败标为介质不可用。主动拒连、撤销仍按原错误退出。
        if !connected && p2p.has_lan_alternative() && adapter.is_active() && can_connect() {
            debug!("互传 P2P 协商：认证前未能建立蓝牙连接");
            return result.context(DirectUnavailable);
        }
        result
    }

    async fn send_mishare_file_inner(
        &self,
        ft_engine: Arc<super::FileTransferEngine>,
        fallback_short_id: [u8; 4],
        file_path: &std::path::Path,
        meta: &FileTransferMetaRequest,
        local_device_name: &str,
        target: Option<DirectTarget<'_>>,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        mut progress_cb: impl FnMut(i64, bool),
        cancel: &(dyn Fn() -> bool + Send + Sync),
        p2p: &interconnect_core::sdk::P2pPolicy,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<GattTransfer> {
        use crate::continuity::channel_rpc::{
            parse_file_stream_accept,
            parse_file_stream_success, wrap_file_stream_data, wrap_file_stream_state,
            wrap_packet_file_metadata_with_tag,
        };
        use crate::services::file_transfer::protocol::{
            evaluate_mishare_send_request_response, mishare_gatt_close_completion,
            validate_mishare_complete_response, GattCloseCompletion, MiShareFileSendComplete,
            MiShareFileSendCompleteResponse,
            MiShareFileSendProtocol, MiShareFileSendRequestResponse,
            MiShareSendRequestReply, MishareControlSession, MISHARE_TAG_FILE_SEND_CANCEL,
            MISHARE_TAG_FILE_SEND_COMPLETE, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
            MISHARE_TAG_FILE_SEND_ERROR,
            MISHARE_TAG_FILE_SEND_RESPONSE,
        };

        let transfer_id = meta.transfer_id.as_str();
        let peer_on_lan = p2p.has_lan_alternative();
        let direct_only = p2p.requires_p2p_data();
        anyhow::ensure!(!direct_only || target.is_some(), "缺少本次直连的设备身份");
        let allow_ble_fallback = |native: bool| !native && !direct_only && !cancel() && !stop.is_stopped();
        if meta.file_size <= 0 {
            bail!("Cannot send an empty file via MiShare");
        }
        let expected_file_len =
            usize::try_from(meta.file_size).context("MiShare file size exceeds platform usize")?;
        let file_name = meta.file_name.as_str();
        let file_size = meta.file_size;
        let mime_type = meta.mime_type.as_str();

        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .map_err(|error| {
                if peer_on_lan && self.is_active() && !cancel() {
                    debug!("互传 P2P 协商：蓝牙通知订阅失败");
                    error.context(DirectUnavailable)
                } else {
                    error
                }
            })
            .context("互传蓝牙通知订阅失败")?;

        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_device_info.map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::new();
        let mut proxy = BleProxyChannel::new(channel.user_security_key());
        let service_name = super::channel_adapter::MISHARE_SERVICE_NAME.to_owned();
        let mode = identity.as_ref()
            .and_then(|id| crate::host::device_profile::DeviceMode::from_device_type(id.device_type))
            .unwrap_or_default();
        let wire = mode.mishare();
        let native = mode == crate::host::device_profile::DeviceMode::MacBook;
        let mut upgrade = super::ble_upgrade::Upgrade::new(mode);
        let mut basic_route = basic::BasicRoute::default();
        let private_data = channel.connection_private_data_for_device(
            wire.app_id, wire.platform_type, 2, mode.certificate_type().try_into()?,
        );
        // MacBook 先打开 BLE Basic 通道，文件获准后再查询手机的临时网络。
        // 统一经 P2pPolicy 动作级与单源策略引擎判定实际允许声明的角色（client / server），
        // 绝不在仅允许本地 GO 建组时向手机谎称 can_be_client = true。
        let p2p_upgrade = (!native)
            .then(|| p2p.build_p2p_upgrade_query_frame_for_service(&service_name, peer_on_lan))
            .flatten();
        let mut request_p2p = if native {
            p2p.allowed_outbound_p2p_roles(wire.target, peer_on_lan) != (false, false)
        } else {
            p2p_upgrade.is_some()
        };
        if direct_only && !request_p2p {
            debug!("互传 P2P 协商：本机建组和客户端入组均不可用");
            bail!(DirectUnavailable);
        }
        if let Some(query) = p2p_upgrade.as_ref().and_then(|upgrade| upgrade.server_query.as_ref()) {
            basic::log_requested_roles(query);
        }
        anyhow::ensure!(!native || request_p2p, "当前无法直连，请将手机和电脑连接到同一局域网");
        let request_frame = business_request(
            false,
            service_name.clone(),
            private_data,
            0x30,
            15_000,
            if p2p_upgrade.is_some() { 32 } else { 2 },
        );
        let mut request_inner = request_inner_frame(request_frame);
        let mut negotiated_p2p_roles = p2p_upgrade
            .as_ref()
            .map(interconnect_core::sdk::P2pPolicy::client_role_pair_types_in_reply)
            .unwrap_or_default();
        request_inner.upgrade = p2p_upgrade;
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
            p2p.wifi_capabilities(Some(peer_on_lan)),
        ).with_identity(identity.as_ref()).sync_packet()?;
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
        let channel_res: Result<GattTransfer> = async {
            loop {
                stop.check()?;
                anyhow::ensure!(!cancel(), "互传发送已取消");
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
                        let locally_cancelled = cancel();
                        match mishare_gatt_close_completion(
                            stream_finished_at.is_some(),
                            stream_acked_by_phone,
                            complete_sent,
                            locally_cancelled,
                        ) {
                            Some(GattCloseCompletion::PeerConfirmed) => {
                                info!(
                                    %self.endpoint,
                                    %transfer_id,
                                    bytes = file_size.max(0) as u64,
                                    "手机已确认 BLE 文件流并关闭 GATT，按完成收尾"
                                );
                                progress_cb(file_size, true);
                                return Ok(GattTransfer::Bluetooth);
                            }
                            Some(GattCloseCompletion::TerminalFrameSent) => {
                                info!(
                                    %self.endpoint,
                                    %transfer_id,
                                    bytes = file_size.max(0) as u64,
                                    "手机在完整 BLE 文件流后直接关闭 GATT，按完成收尾"
                                );
                                progress_cb(file_size, true);
                                return Ok(GattTransfer::Bluetooth);
                            }
                            None => {
                                warn!(
                                    %self.endpoint,
                                    %transfer_id,
                                    bytes = file_size.max(0) as u64,
                                    "手机在完整 BLE 文件流完成前关闭 GATT"
                                );
                            }
                        }
                        bail!("手机在互传完成前关闭了 BLE GATT 通知流");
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
                            return Ok(GattTransfer::Bluetooth);
                        }
                        if complete_sent {
                            bail!("互传数据已发送，但手机未确认业务完成");
                        }
                        if direct_only && proxy.channel_id() == 0 {
                            debug!("互传 P2P 协商：等待蓝牙直连应答超时");
                            bail!(std::io::Error::new(std::io::ErrorKind::TimedOut, "等待直连协商应答超时"));
                        }
                        bail!("等待手机互传应答超时（{}）", upgrade.waiting_for());
                    }
                };
                let payload_mode = BlePayloadMode::Channel;
                let payload = payload_mode.unwrap(&raw_payload);

                let (verified_route, decoded_payload) =
                    payload_mode.connected_payload_with_route(payload, auth_state.active_keys.as_ref());
                let channel_bytes = decoded_payload.as_ref();

                if let Ok((PayloadModule::Networking, net_body)) =
                    decode_typed_module_payload(channel_bytes)
                {
                    if let Ok(exchange) = parse_device_info_exchange(net_body) {
                        if direct_only && !mishare_route_requested && verified_route == Some(1)
                            && basic::wifi_off(&exchange)
                        {
                            debug!("互传 P2P 协商：手机已关闭 WLAN，未发起直连请求");
                            bail!(DirectUnavailable);
                        }
                        if !direct_only && !mishare_route_requested && !native && verified_route == Some(1)
                            && basic::use_ble_if_wifi_off(&mut request_inner, &exchange)
                        {
                            request_p2p = false;
                            negotiated_p2p_roles.clear();
                            info!("手机已关闭 WLAN，互传使用蓝牙数据通道");
                        }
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
                            if let Some(target) = &target {
                                anyhow::ensure!(verified_route == Some(1), "互传设备信息未通过认证");
                                target.verify(&auth_state, d2d_keys)?;
                            }
                            mishare_route_requested = true;
                            if let (Some(keys), Some((account_uid, cred))) =
                                (auth_state.active_keys.as_ref(), local_cred)
                            {
                                let sync_info = encrypted_sync_info(
                                    15_000, 0x30, service_name.clone(), auth_state.peer_key_index,
                                    keys, account_uid, cred, &encode_logi_conn_inner_frame(&request_inner)?,
                                )?;
                                let sync_info = sync_info_inner_frame(sync_info);
                                let packet = encode_logical_packet(2, 0, logi_conn_id, &sync_info, None)?;
                                self.write_payload(&packet).await?;
                            } else {
                                bail!("缺少互传基础通道认证材料");
                            }
                        }
                    }
                }
                if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                    // 电脑兼容模式的直连协商不能在普通代理上提交文件。MacBook 仍须通过 Basic 请求收件。
                    if direct_only && !native {
                        if matches!(proto.protocol_type,
                            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL | CHANNEL_PROTOCOL_RESPONSE_PEER_PORT)
                            && channel.matches_proxy_destination(&proto)
                        {
                            proxy.accept_response(proto.protocol_type, proto.payload)?;
                            debug!("互传 P2P 协商：手机仅开通普通蓝牙代理，未建立直连");
                            bail!(DirectUnavailable);
                        }
                        continue;
                    }
                    if native && !basic_route.accepts(
                        &raw_payload, verified_route, &channel, &proto, proxy.channel_id() != 0,
                    ) {
                        warn!("忽略未匹配互传基础通道的代理帧");
                        continue;
                    }
                    if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL
                        || proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT
                    {
                        // 普通代理开通应答也可能重发，不能替换活跃密钥或再次请求收件。
                        if proxy.channel_id() != 0 { continue; }
                        let server_channel_id = proxy.accept_response(proto.protocol_type, proto.payload)?;
                        info!(
                            %self.endpoint,
                            server_channel_id,
                            file = %file_name,
                            "MiShare channel opened by phone over BLE GATT! Sending FileSendRequest"
                        );
                        if cancel() { bail!("互传发送已取消"); }
                        if let Some(target) = &target {
                            target.verify(&auth_state, d2d_keys)?;
                        }
                        if direct_only && p2p.allowed_outbound_p2p_roles(wire.target, peer_on_lan) == (false, false) {
                            debug!("互传 P2P 协商：蓝牙代理开通后本机已无可用角色");
                            bail!(DirectUnavailable);
                        }
                        ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::AwaitingAcceptance);
                        upgrade.sent_request()?;
                        if !native { request_p2p = false; }
                        let req_proto = super::FileTransferEngine::file_send_request(meta, local_device_name);
                        if native {
                            let keys = auth_state.active_keys.as_ref().context("互传基础通道尚未认证")?;
                            for packet in proxy.authenticated_business_packets(peer_logical_id, &req_proto, keys)? {
                                self.write_payload(&packet).await?;
                            }
                        } else {
                            for packet in proxy.business_packets(peer_logical_id, &req_proto)? {
                                self.write_payload(&packet?).await?;
                            }
                        }
                        continue;
                    } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                        && proto.payload.len() >= 4
                    {
                        let raw_ext = &proto.payload[4..];
                        let decoded =
                            decode_proxy_channel_business_packet(raw_ext, proxy.key());
                        let business = decoded.as_deref().unwrap_or(raw_ext);

                        if file_meta_sent && !file_stream_sent && parse_file_stream_accept(business).is_ok() {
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

                        if file_stream_sent && parse_file_stream_success(business).is_ok() {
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
                                    if let Some(transfer) = upgrade.accepted(resp.request_id, logi_conn_id, peer_task_id.clone())? {
                                        let keys = auth_state.active_keys.as_ref().context("互传基础通道尚未认证")?;
                                        let (can_client, can_host) =
                                            p2p.allowed_outbound_p2p_roles(wire.target, peer_on_lan);
                                        anyhow::ensure!(
                                            (can_client || can_host) && !cancel(),
                                            "互传直连许可已撤销"
                                        );
                                        let credential = local_cred.context("缺少互传数据通道认证材料")?;
                                        let packet = transfer.packet(p2p, keys, auth_state.peer_key_index, credential)?;
                                        self.write_payload(&packet).await?;
                                        continue;
                                    }
                                    anyhow::ensure!(!direct_only, "本次直连禁止使用蓝牙传输文件");
                                    if !file_meta_sent {
                                        file_meta_sent = true;
                                        ft_engine.set_transfer_phase(transfer_id, super::engine::TransferPhase::Transferring);
                                        info!(%self.endpoint, "Phone accepted FileSendRequest! Sending Packet::FromFile metadata");
                                        let file_meta = wrap_packet_file_metadata_with_tag(
                                            expected_file_len,
                                            mime_type,
                                            file_name,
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
                                    return Ok(GattTransfer::Bluetooth);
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
                                } else if !native {
                                    peer_logical_id = logi.local_id as u8;
                                }
                            }
                            let inner = match decode_protocol_logical_frame(logi, auth_state.active_keys.as_ref()) {
                                Ok(inner) => inner,
                                Err(_) if direct_only && logi.encrypt && (is_mc_frame || logi.logi_conn_id == logi_conn_id) => {
                                    bail!("互传逻辑应答未通过认证");
                                }
                                Err(_) => continue,
                            };
                            {
                                if let Some(keys) = auth_state.active_keys.as_ref() {
                                    if let Some(packet) = upgrade.handle_negotiation(logi, &inner, p2p, keys)? {
                                        self.write_payload(&packet).await?;
                                        continue;
                                    }
                                }
                                basic::check_response(logi, &inner, logi_conn_id, peer_on_lan && !native && request_p2p)?;
                                if let Some(upg) = inner.upgrade.as_ref().filter(|_| request_p2p) {
                                    if let Some(target) = &target {
                                        target.verify(&auth_state, d2d_keys)?;
                                        if !native {
                                            peer_logical_id = basic_route.confirm(logi, logi_conn_id)?;
                                        }
                                    }
                                    if let Some(ref peer_query) = upg.server_query {
                                        if !is_mc_frame
                                            && logi.encrypt
                                            && peer_query.can_be_client_enabled()
                                            && interconnect_core::sdk::P2pPolicy::local_go_role_pair_available(
                                                Some(peer_query),
                                            )
                                            && p2p.allow_host_autonomous_go(wire.target, peer_on_lan)
                                        {
                                            if let Some(keys) = auth_state.active_keys.as_ref() {
                                                if cancel() { bail!("互传发送已取消"); }
                                                let approval = upgrade.take_offer(logi, logi_conn_id)?;
                                                let local_device_type = identity
                                                    .as_ref()
                                                    .map_or(mode.device_type(), |id| id.device_type);
                                                if matches!(
                                                    inner.frame,
                                                    Some(logi_conn_inner_frame::Frame::Response(ref r))
                                                        if r.status == 0
                                                ) {
                                                    let ack_local = if native { 3 } else { basic::LOCAL };
                                                    let ack_remote = if native {
                                                        u8::try_from(logi.local_id).unwrap_or(peer_logical_id)
                                                    } else {
                                                        peer_logical_id
                                                    };
                                                    let _ = auth_state
                                                        .acknowledge(
                                                            self,
                                                            (ack_local, ack_remote, logi.logi_conn_id),
                                                            None,
                                                        )
                                                        .await;
                                                }
                                                use crate::host::logging::{Reason, Stage, Timer};
                                                debug!("互传 P2P 协商：手机可作客户端，开始准备本机建组");
                                                let timer = Timer::start(Stage::P2p);
                                                match interconnect_core::sdk::protocol::p2p::PreparedOutboundLocalGo::prepare(
                                                    p2p,
                                                    wire.target,
                                                    peer_on_lan,
                                                    Some(peer_query),
                                                    local_device_type,
                                                    stop,
                                                ) {
                                                    Ok(prepared) => {
                                                        stop.check()?;
                                                        if cancel() { bail!("互传发送已取消"); }
                                                        let avail_inner = crate::continuity::wire::netbus_frame::upgrade_inner_frame(
                                                            prepared.server_available().clone(),
                                                        );
                                                        let send_local = if native { 3 } else { basic::LOCAL };
                                                        let send_remote = u8::try_from(logi.local_id)
                                                            .ok()
                                                            .filter(|&id| id != 0)
                                                            .unwrap_or(peer_logical_id);
                                                        let avail_pkt = encode_logical_packet(
                                                            send_local,
                                                            send_remote,
                                                            logi.logi_conn_id,
                                                            &avail_inner,
                                                            Some(keys),
                                                        )?;
                                                        self.write_payload(&avail_pkt).await?;
                                                        let result = ft_engine.send_file_via_hosted_p2p_kcp_with_progress(
                                                            prepared,
                                                            file_path,
                                                            meta,
                                                            approval,
                                                            local_device_name,
                                                            fallback_short_id,
                                                            auth_state.active_keys.as_ref(),
                                                            auth_state
                                                                .completed_key()
                                                                .map(|_| auth_state.peer_key_index)
                                                                .or(peer_key_index),
                                                            local_cred,
                                                            identity.as_ref(),
                                                            local_device_info,
                                                            p2p,
                                                            stop,
                                                            cancel,
                                                            &mut progress_cb,
                                                        );
                                                        timer.finish(result.is_err().then_some(Reason::Unavailable));
                                                        match result {
                                                            Ok(_) => {
                                                                progress_cb(file_size, true);
                                                                return Ok(GattTransfer::Hosted);
                                                            }
                                                            Err(error) => route::after_dial_failure(error, allow_ble_fallback(native))?,
                                                        }
                                                    }
                                                    Err(error) => {
                                                        debug!("互传 P2P 协商：本机建组准备失败");
                                                        timer.finish(Some(Reason::Unavailable));
                                                        let error = if peer_on_lan { error.context(DirectUnavailable) } else { error };
                                                        route::after_dial_failure(error, allow_ble_fallback(native))?;
                                                    }
                                                }
                                                continue;
                                            }
                                        }
                                    }
                                    if direct_only && !native && !is_mc_frame && upg.server_available.is_none() {
                                        if let Some(query) = &upg.server_query {
                                            let keys = auth_state.active_keys.as_ref().context("互传直连应答尚未认证")?;
                                            let reply = basic::client_reply(p2p, &service_name, query, peer_on_lan)?;
                                            negotiated_p2p_roles = reply
                                                .upgrade
                                                .as_ref()
                                                .map(interconnect_core::sdk::P2pPolicy::client_role_pair_types_in_reply)
                                                .unwrap_or_default();
                                            let packet = encode_logical_packet(basic::LOCAL, peer_logical_id, logi_conn_id, &reply, Some(keys))?;
                                            self.write_payload(&packet).await?;
                                            debug!("互传 P2P 协商：已回复本机客户端角色，等待手机建组参数");
                                            continue;
                                        }
                                        debug!("互传 P2P 协商：升级帧未提供角色查询或入组参数");
                                    }
                                    if let Some(ref avail) = upg.server_available {
                                        if is_mc_frame
                                            || !logi.encrypt || auth_state.active_keys.is_none()
                                            || !p2p.service_upgrade_allowed(wire.target, peer_on_lan)
                                        {
                                            if peer_on_lan && !native && !is_mc_frame && logi.encrypt
                                                && logi.logi_conn_id == logi_conn_id && auth_state.active_keys.is_some()
                                            {
                                                debug!("互传 P2P 协商：收到手机建组通知，本机未获准以客户端入组");
                                                bail!(DirectUnavailable);
                                            }
                                            bail!("未授权的互传直连请求，请在同一局域网下重试");
                                        }
                                        if let Some(ref srv_cfg) = avail.server_config {
                                            if srv_cfg.wifi_p2p_config.is_some() {
                                                let (p2p_cfg, role_pair_type) =
                                                    interconnect_core::sdk::P2pPolicy::extract_server_offer(avail)?;
                                                if !p2p.allow_client_join_for_service_with_role(
                                                    wire.target,
                                                    peer_on_lan,
                                                    role_pair_type,
                                                ) {
                                                    if peer_on_lan && !native && logi.logi_conn_id == logi_conn_id {
                                                        debug!("互传 P2P 协商：收到手机建组通知，本机未获准以客户端入组");
                                                        bail!(DirectUnavailable);
                                                    }
                                                    bail!("未授权的互传直连请求，请在同一局域网下重试");
                                                }
                                                let approval = upgrade.take_offer(logi, logi_conn_id)?;
                                                let offered_roles = approval
                                                    .as_ref()
                                                    .map_or(negotiated_p2p_roles.as_slice(), |a| a.offered_roles());
                                                anyhow::ensure!(
                                                    offered_roles.contains(&role_pair_type),
                                                    "ServerAvailable 选择了未协商的 Wi-Fi 直连角色 {role_pair_type}"
                                                );
                                                use crate::host::logging::{Reason, Stage, Timer};
                                                debug!("互传 P2P 协商：收到手机建组配置，开始尝试客户端入组");
                                                let timer = Timer::start(Stage::P2p);
                                                let result = ft_engine.send_file_via_p2p_kcp_with_progress(
                                                    &p2p_cfg, role_pair_type, file_path, meta, approval, local_device_name,
                                                    fallback_short_id, auth_state.active_keys.as_ref(),
                                                    auth_state.completed_key().map(|_| auth_state.peer_key_index).or(peer_key_index),
                                                    local_cred, identity.as_ref(),
                                                    local_device_info, p2p, stop, cancel, &mut progress_cb,
                                                );
                                                timer.finish(result.is_err().then_some(Reason::Unavailable));
                                                match result {
                                                    Ok(_) => {
                                                        progress_cb(file_size, true);
                                                        return Ok(GattTransfer::Direct);
                                                    }
                                                    Err(error) => route::after_dial_failure(error, allow_ble_fallback(native))?,
                                                }
                                            } else {
                                                debug!("互传 P2P 协商：手机建组通知缺少 Wi-Fi 直连参数");
                                            }
                                        } else {
                                            debug!("互传 P2P 协商：手机建组通知缺少服务端配置");
                                        }
                                    }
                                }
                                match &inner.frame {
                                    Some(logi_conn_inner_frame::Frame::Response(_)) => {
                                        if is_mc_frame {
                                            let _ = auth_state.acknowledge(self, (1, mc_peer_logical_id, logi_conn_id_mc), local_device_info).await;
                                        } else {
                                            if native {
                                                peer_logical_id = basic_route.confirm(logi, logi_conn_id)?;
                                                info!("互传基础通道已认证，等待代理开通");
                                            }
                                            auth_state.acknowledge(self, (basic::LOCAL, peer_logical_id, logi_conn_id), None).await?;
                                        }
                                    }
                                    Some(frame @ (logi_conn_inner_frame::Frame::AuthHandshake(_) | logi_conn_inner_frame::Frame::SyncInfo(_))) => {
                                        let route = crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, mishare_local_id as u8);
                                        if let Some(packet) = auth_state.handshake_reply(frame, route, true) {
                                            self.write_payload(&packet).await?;
                                        }
                                        if auth_state.pending_open_key().is_some() {
                                            if open_mc_first && route.0 == 1 {
                                                let request = crate::continuity::netbus::ble_session::message_center_request(true);
                                                auth_state.open_authenticated(self, route, &request).await?;
                                            } else {
                                                // 复用本轮介质、角色与通道密钥，只更新认证确认位。
                                                let Some(logi_conn_inner_frame::Frame::Request(open)) = &mut request_inner.frame else {
                                                    bail!("互传基础通道缺少开通请求");
                                                };
                                                open.further_confirm = true;
                                                auth_state.open_authenticated(self, route, &request_inner).await?;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                }
            }
        }
        .await;
        channel_res.context(if direct_only { "Wi-Fi 直连互传失败" } else { "MiShare transfer over BLE GATT failed" })
    }
}
