//! BLE GATT 一键手机个人热点业务通道（`LyraAccountApService`）。
//!
//! 参照 `ringfind/ble_gatt.rs` 实现：
//! - 复用 `BleBusinessLink`、`BleAuthentication`、`BlePhysicalBootstrap` 与 `BleProxyChannel`；
//! - 优先开通 `00150323`（MessageCenter）完成双向 `TrustedDeviceInfoFrame` 交换，并从手机宣告的
//!   `business_services` 动态协商 `LyraAccountApService` 完整服务名与 `app_id`；
//! - 开通热点逻辑子路由时处理 `LogiConnDisconnect`（`52019` 信任等级降级、`15021` 暖机重试并透传错误码），
//!   在收到 `OpenSuccess` 或非零 `OpeningStatus` 后优雅断开连接。

use super::remote_state::BleHotspotAttempt;
use super::{HotspotMessage, HOTSPOT_FULL_SERVICE_NAME, HOTSPOT_SERVICE_NAME};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    decode_channel_protocol, decode_proxy_channel_business_packet, ChannelRpcClient,
    CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
    CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::netbus::ble_session::{
    business_request, encode_logical_packet, encrypted_sync_info, run_interactive_gatt_retry,
    BleAuthentication, BleBusinessFrame, BleBusinessLink, BleInteractiveRetryPolicy, BleOpening,
    BlePayloadMode, BleProxyChannel, BlePhysicalBootstrap,
};
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    disconnect_inner_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame,
    request_inner_frame, sync_info_inner_frame, LogiConnDisconnectFrame,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, parse_device_info_exchange, BusinessServiceInfoFrame,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use anyhow::{bail, Context, Result};
use interconnect_core::driver_api::BleEndpoint;
use interconnect_core::sdk::ble::{BleSessionManager, GattClient};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

/// BLE 热点会话中支持尝试的线路信任等级顺序。
const BLE_HOTSPOT_TRUST_CANDIDATES: [u32; 3] = [0x10, 0x30, 0x28];

/// BLE 热点会话中新完成同账号证书认证的可持久化材料。
pub(crate) struct HotspotLearnedAuth {
    pub(crate) session_key: [u8; 32],
    pub(crate) local_key_index: u32,
    pub(crate) peer_key_index: u32,
    pub(crate) verified_peer: interconnect_core::sdk::protocol::identity::x509::VerifiedXiaomiPeer,
}

/// 从对端 `business_services` 列表中提取 `LyraAccountApService` 的完整服务名（`<package>:<service>`）。
pub(crate) fn extract_hotspot_service_from_frame(
    services: &[BusinessServiceInfoFrame],
) -> Option<String> {
    for svc in services {
        let bare = svc
            .service_name
            .rsplit(':')
            .next()
            .unwrap_or(svc.service_name.as_str());
        if bare == HOTSPOT_SERVICE_NAME {
            if svc.service_name.contains(':') {
                return Some(svc.service_name.clone());
            }
            if !svc.package_name.trim().is_empty() {
                return Some(format!("{}:{}", svc.package_name.trim(), svc.service_name));
            }
            return Some(HOTSPOT_FULL_SERVICE_NAME.to_owned());
        }
    }
    None
}

fn app_id_from_service(service_name: &str) -> &str {
    service_name
        .split(':')
        .next()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("com.xiaomi.hyperConnect")
}

fn is_terminal_open_reply(msg: &HotspotMessage) -> bool {
    matches!(
        msg,
        HotspotMessage::OpenSuccess(_) | HotspotMessage::OpeningStatus { error_status: 1.. }
    )
}

pub(crate) struct HotspotGattSession(Arc<GattClient>);

impl std::ops::Deref for HotspotGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl HotspotGattSession {
    /// 通过认证后的 BLE GATT 通道向手机发送开启/关闭个人热点指令。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_hotspot_command(
        adapter: Arc<BleSessionManager>,
        endpoint: BleEndpoint,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        initial_service_name: String,
        hotspot_payload: Vec<u8>,
        is_open: bool,
        attempt: Arc<BleHotspotAttempt>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<Option<HotspotLearnedAuth>> {
        let keys = d2d_keys.as_ref();
        let credential = local_cred.as_ref();
        let local_info = local_device_info.as_ref();
        let hotspot_payload = &hotspot_payload;
        let initial_service = &initial_service_name;
        run_interactive_gatt_retry(
            &adapter,
            endpoint,
            can_connect,
            BleInteractiveRetryPolicy {
                operation: "Hotspot",
                delay: Duration::from_millis(300),
                retry_timeout: true,
            },
            |client| {
                let identity = identity.clone();
                let attempt = attempt.clone();
                let service_name = initial_service.clone();
                async move {
                    Self(client)
                        .send_hotspot_command_inner(
                            fallback_short_id,
                            local_device_name,
                            service_name,
                            hotspot_payload,
                            is_open,
                            attempt,
                            keys,
                            peer_key_index,
                            credential,
                            identity,
                            local_info,
                            p2p,
                        )
                        .await
                }
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn maybe_complete_auth(
        &self,
        auth_state: &mut BleAuthentication,
        learned_auth: &mut Option<HotspotLearnedAuth>,
        open_mc_first: bool,
        logi: &crate::continuity::wire::netbus_frame::LogiConnFrame,
        is_mc_frame: bool,
        ap_local_id: u8,
        service_name: &str,
        trust_level: u32,
        channel: &ChannelRpcClient,
        awaiting_ap_confirm_since: &mut Option<Instant>,
    ) -> Result<()> {
        if auth_state.pending_open_key().is_none() {
            return Ok(());
        }
        let Some((verified_peer, session_key, local_key_index, peer_key_index)) =
            auth_state.completed_auth()
        else {
            return Ok(());
        };
        *learned_auth = Some(HotspotLearnedAuth {
            session_key,
            local_key_index,
            peer_key_index,
            verified_peer,
        });
        let (route_local_id, route_peer_id, route_conn_id) =
            crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, ap_local_id);
        let req_in = if open_mc_first && route_local_id == 1 {
            crate::continuity::netbus::ble_session::message_center_request(true)
        } else {
            *awaiting_ap_confirm_since = Some(Instant::now());
            let app_id = app_id_from_service(service_name);
            request_inner_frame(business_request(
                true,
                service_name.to_owned(),
                channel.ble_connection_private_data_for_app(app_id),
                trust_level,
                10_000,
                2,
            ))
        };
        auth_state
            .open_authenticated(self, (route_local_id, route_peer_id, route_conn_id), &req_in)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_hotspot_sync_open(
        &self,
        auth_state: &BleAuthentication,
        local_cred: Option<&(String, Vec<u8>)>,
        channel: &ChannelRpcClient,
        service_name: &str,
        trust_level: u32,
        ap_local_id: u8,
        logi_conn_id: u32,
    ) -> Result<()> {
        let app_id = app_id_from_service(service_name);
        let req_frame = business_request(
            true,
            service_name.to_owned(),
            channel.ble_connection_private_data_for_app(app_id),
            trust_level,
            10_000,
            2,
        );
        let req_inner = request_inner_frame(req_frame);
        let req_inner_bytes = encode_logi_conn_inner_frame(&req_inner)?;
        if let (Some(keys), Some((account_uid, cred))) =
            (auth_state.active_keys.as_ref(), local_cred)
        {
            let sync_info = encrypted_sync_info(
                10_000,
                trust_level,
                service_name.to_owned(),
                auth_state.peer_key_index,
                keys,
                account_uid,
                cred,
                &req_inner_bytes,
            )?;
            let sync_info = sync_info_inner_frame(sync_info);
            let packet = encode_logical_packet(ap_local_id, 0, logi_conn_id, &sync_info, None)?;
            self.write_payload(&packet).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_hotspot_command_inner(
        &self,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        mut service_name: String,
        hotspot_payload: &[u8],
        is_open: bool,
        attempt: Arc<BleHotspotAttempt>,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<Option<HotspotLearnedAuth>> {
        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .context("订阅 BLE 热点通知流失败")?;

        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_device_info.map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::for_identity(identity.as_ref())?;
        let mut proxy = BleProxyChannel::new(channel.user_security_key());
        let mut trust_idx = 0usize;
        let mut current_trust = BLE_HOTSPOT_TRUST_CANDIDATES[trust_idx];

        let initial_req = request_inner_frame(business_request(
            true,
            service_name.clone(),
            channel.ble_connection_private_data_for_app(app_id_from_service(&service_name)),
            current_trust,
            10_000,
            2,
        ));
        let mc_request_inner =
            crate::continuity::netbus::ble_session::message_center_request(false);
        let open_mc_first = local_device_info.is_some();
        let logi_conn_id_mc =
            crate::continuity::netbus::routes::NetBusSessionEngine::new_ble_connection_id();
        let mut logi_conn_id = logi_conn_id_mc.wrapping_add(1).max(101);
        let mut ap_local_id = 2_u8;
        let (local_id, connection_id, first) = if open_mc_first {
            (1, logi_conn_id_mc, &mc_request_inner)
        } else {
            (ap_local_id, logi_conn_id, &initial_req)
        };
        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);
        let mut link = BleBusinessLink::prepare(
            &mut auth_state,
            local_id,
            connection_id,
            first,
            10_000,
            peer_key_index,
            local_cred,
            BleOpening::InlineAuth,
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
        )
        .with_identity(identity.as_ref())
        .sync_packet()?;
        self.write_payload(&phys_packet).await?;

        let mut learned_auth: Option<HotspotLearnedAuth> = None;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut ap_route_requested = !open_mc_first;
        let mut ap_confirmed = false;
        let mut ap_warmup_retried = false;
        let mut awaiting_ap_confirm_since: Option<Instant> = None;
        let mut payload_sent_at: Option<Instant> = None;
        let mut close_sent_at: Option<Instant> = None;

        loop {
            if !attempt.active() {
                return Ok(learned_auth);
            }
            let wait_dur = link.wait_duration(|| {
                if close_sent_at.is_some() {
                    Duration::from_millis(350)
                } else if payload_sent_at.is_some() {
                    Duration::from_millis(120)
                } else if awaiting_ap_confirm_since.is_some() && !ap_warmup_retried {
                    Duration::from_millis(1600)
                } else {
                    Duration::from_secs(6)
                }
            });
            let raw_payload = if is_open && payload_sent_at.is_some() && close_sent_at.is_none() {
                tokio::select! {
                    biased;
                    _ = attempt.notify.notified() => BleBusinessFrame::Timeout,
                    frame = link.reader.receive(&mut notify_stream, wait_dur, |_| {}) => frame,
                }
            } else {
                link.reader.receive(&mut notify_stream, wait_dur, |_| {}).await
            };
            let raw_payload = match raw_payload {
                BleBusinessFrame::Frame(payload) => payload,
                BleBusinessFrame::Partial => continue,
                BleBusinessFrame::Closed => break,
                BleBusinessFrame::Timeout => {
                    if link.on_timeout() {
                        if let Some(packet) = link.opening() {
                            self.write_payload(packet).await?;
                        }
                        continue;
                    }
                    if close_sent_at.is_some() {
                        let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                            status: 0,
                            reason: String::new(),
                        });
                        if let Ok(pkt) = encode_logical_packet(
                            ap_local_id,
                            peer_logical_id,
                            logi_conn_id,
                            &disc,
                            None,
                        ) {
                            let _ = self.write_payload(&pkt).await;
                        }
                        return Ok(learned_auth);
                    }
                    if let Some(sent_at) = payload_sent_at {
                        if is_open && attempt.has_close_request() && close_sent_at.is_none() {
                            let close_frame = HotspotMessage::RequestCloseHotspot.encode();
                            if !attempt.begin_send(true) {
                                return Ok(learned_auth);
                            }
                            for packet in proxy.business_packets(peer_logical_id, &close_frame)? {
                                let tp = packet?;
                                self.write_payload(&tp).await?;
                            }
                            close_sent_at = Some(Instant::now());
                            continue;
                        }
                        if sent_at.elapsed() >= Duration::from_secs(20) {
                            bail!("等待手机 BLE 热点响应超时");
                        }
                        continue;
                    }
                    if awaiting_ap_confirm_since.is_some() && !ap_warmup_retried {
                        ap_warmup_retried = true;
                        ap_local_id = ap_local_id.saturating_add(1).max(3);
                        logi_conn_id = logi_conn_id.wrapping_add(1).max(101);
                        info!(
                            %self.endpoint,
                            service = %service_name,
                            trust = current_trust,
                            "BLE 热点逻辑路由暖机重试"
                        );
                        let _ = self
                            .send_hotspot_sync_open(
                                &auth_state,
                                local_cred,
                                &channel,
                                &service_name,
                                current_trust,
                                ap_local_id,
                                logi_conn_id,
                            )
                            .await;
                        continue;
                    }
                    break;
                }
            };

            let payload_mode = BlePayloadMode::Channel;
            let payload = payload_mode.unwrap(&raw_payload);
            let decoded_payload =
                payload_mode.connected_payload(payload, auth_state.active_keys.as_ref());
            let channel_bytes = decoded_payload.as_ref();

            if let Ok((PayloadModule::Networking, net_body)) =
                decode_typed_module_payload(channel_bytes)
            {
                if let Ok(exchange) = parse_device_info_exchange(net_body) {
                    let peer_device = match &exchange {
                        DeviceInfoExchange::Request { device } => Some(device),
                        DeviceInfoExchange::Reply { device, .. } => device.as_ref(),
                    };
                    if let Some(device) = peer_device {
                        if let Some(advertised) =
                            extract_hotspot_service_from_frame(&device.business_services)
                        {
                            if advertised != service_name {
                                info!(
                                    %self.endpoint,
                                    advertised = %advertised,
                                    "BLE 热点协商采用对端宣告的服务名"
                                );
                                service_name = advertised.clone();
                            }
                            attempt.record_peer_service(advertised);
                        }
                    }
                    if let DeviceInfoExchange::Request { .. } = exchange {
                        if let (Some(dev_info), Some(keys)) =
                            (local_device_info, auth_state.active_keys.as_ref())
                        {
                            if let Ok(reply_body) =
                                build_device_info_reply(0, Some(dev_info.clone()))
                            {
                                if let Ok(tp) =
                                    crate::continuity::netbus::ble_session::encode_networking_packet(
                                        mc_peer_logical_id,
                                        &reply_body,
                                        keys,
                                    )
                                {
                                    let _ = self.write_payload(&tp).await;
                                }
                            }
                        }
                    }
                    if !ap_route_requested {
                        ap_route_requested = true;
                        awaiting_ap_confirm_since = Some(Instant::now());
                        let _ = self
                            .send_hotspot_sync_open(
                                &auth_state,
                                local_cred,
                                &channel,
                                &service_name,
                                current_trust,
                                ap_local_id,
                                logi_conn_id,
                            )
                            .await;
                    }
                }
            }

            if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL
                    || proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT
                {
                    let server_channel_id =
                        proxy.accept_response(proto.protocol_type, proto.payload)?;
                    info!(
                        %self.endpoint,
                        server_channel_id,
                        is_open,
                        "BLE 热点通道已就绪，开始发送热点控制帧"
                    );
                    if !attempt.begin_send(false) {
                        return Ok(learned_auth);
                    }
                    for packet in proxy.business_packets(peer_logical_id, hotspot_payload)? {
                        let tp = packet?;
                        self.write_payload(&tp).await?;
                    }
                    payload_sent_at = Some(Instant::now());
                    if !is_open {
                        close_sent_at = Some(Instant::now());
                    }
                    continue;
                } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                    && proto.payload.len() >= 4
                {
                    let raw_ext = &proto.payload[4..];
                    let decoded = decode_proxy_channel_business_packet(raw_ext, proxy.key());
                    let business = decoded.as_deref().unwrap_or(raw_ext);
                    if let Ok(msg) = attempt.on_inbound_payload(business) {
                        if close_sent_at.is_some() || is_terminal_open_reply(&msg) {
                            let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                                status: 0,
                                reason: String::new(),
                            });
                            if let Ok(pkt) = encode_logical_packet(
                                ap_local_id,
                                peer_logical_id,
                                logi_conn_id,
                                &disc,
                                None,
                            ) {
                                let _ = self.write_payload(&pkt).await;
                            }
                            return Ok(learned_auth);
                        }
                    }
                }
            }

            if let Some(control) = link.control(payload)? {
                if let Some(packet) = control.opening {
                    self.write_payload(packet).await?;
                }
                for logi in &control.frames {
                    let is_mc_frame =
                        crate::continuity::netbus::routes::is_ble_message_center_frame(
                            logi,
                            open_mc_first,
                            logi_conn_id_mc,
                            ap_route_requested,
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
                        match &inner.frame {
                            Some(logi_conn_inner_frame::Frame::Disconnect(disc))
                                if !is_mc_frame =>
                            {
                                let status = disc.status;
                                attempt.record_route_status(status);
                                if status == 52019
                                    && trust_idx + 1 < BLE_HOTSPOT_TRUST_CANDIDATES.len()
                                {
                                    trust_idx += 1;
                                    current_trust = BLE_HOTSPOT_TRUST_CANDIDATES[trust_idx];
                                    ap_local_id = ap_local_id.saturating_add(1).max(3);
                                    logi_conn_id = logi_conn_id.wrapping_add(1).max(101);
                                    awaiting_ap_confirm_since = Some(Instant::now());
                                    info!(
                                        %self.endpoint,
                                        next_trust = current_trust,
                                        "BLE 热点路由收到 52019，切换下一信任等级重试"
                                    );
                                    let _ = self
                                        .send_hotspot_sync_open(
                                            &auth_state,
                                            local_cred,
                                            &channel,
                                            &service_name,
                                            current_trust,
                                            ap_local_id,
                                            logi_conn_id,
                                        )
                                        .await;
                                    continue;
                                }
                                if status == 15021 && open_mc_first && !ap_warmup_retried {
                                    ap_warmup_retried = true;
                                    ap_local_id = ap_local_id.saturating_add(1).max(3);
                                    logi_conn_id = logi_conn_id.wrapping_add(1).max(101);
                                    awaiting_ap_confirm_since = Some(Instant::now());
                                    info!(
                                        %self.endpoint,
                                        "BLE 热点路由收到 15021，等待暖机后重试一次"
                                    );
                                    tokio::time::sleep(Duration::from_millis(1500)).await;
                                    let _ = self
                                        .send_hotspot_sync_open(
                                            &auth_state,
                                            local_cred,
                                            &channel,
                                            &service_name,
                                            current_trust,
                                            ap_local_id,
                                            logi_conn_id,
                                        )
                                        .await;
                                    continue;
                                }
                                if disc.reason.is_empty() {
                                    bail!("手机拒绝 BLE 热点逻辑路由 (status={status})");
                                }
                                bail!(
                                    "手机拒绝 BLE 热点逻辑路由 (status={status}): {}",
                                    disc.reason
                                );
                            }
                            Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                if logi.remote_id == 1 && open_mc_first {
                                    let info = local_device_info.filter(|_| resp.status == 0);
                                    let _ = auth_state
                                        .acknowledge(
                                            self,
                                            (1, mc_peer_logical_id, logi_conn_id_mc),
                                            info,
                                        )
                                        .await;
                                } else if resp.status == 0 {
                                    ap_confirmed = true;
                                    awaiting_ap_confirm_since = None;
                                    let route_local_id = (logi.remote_id as u8).max(2);
                                    let _ = auth_state
                                        .acknowledge(
                                            self,
                                            (route_local_id, peer_logical_id, logi.logi_conn_id),
                                            None,
                                        )
                                        .await;
                                } else {
                                    attempt.record_route_status(resp.status);
                                }
                            }
                            Some(
                                frame @ (logi_conn_inner_frame::Frame::AuthHandshake(_)
                                | logi_conn_inner_frame::Frame::SyncInfo(_)),
                            ) => {
                                let route = crate::continuity::netbus::ble_session::reply_route(
                                    logi,
                                    is_mc_frame,
                                    ap_local_id,
                                );
                                if let Some(packet) = auth_state.handshake_reply(frame, route, true)
                                {
                                    awaiting_ap_confirm_since = None;
                                    self.write_payload(&packet).await?;
                                } else if matches!(
                                    frame,
                                    logi_conn_inner_frame::Frame::SyncInfo(sync) if sync.device_key != 0
                                ) && logi.remote_id >= 2
                                    && !ap_confirmed
                                {
                                    awaiting_ap_confirm_since = Some(Instant::now());
                                }
                                self.maybe_complete_auth(
                                    &mut auth_state,
                                    &mut learned_auth,
                                    open_mc_first,
                                    logi,
                                    is_mc_frame,
                                    ap_local_id,
                                    &service_name,
                                    current_trust,
                                    &channel,
                                    &mut awaiting_ap_confirm_since,
                                )
                                .await?;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if payload_sent_at.is_none() {
            bail!("BLE GATT 热点通道建立超时，未能发出热点控制请求");
        }
        Ok(learned_auth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::hotspot::OpenHotspotSuccessPayload;

    #[test]
    fn extracts_peer_advertised_hotspot_service_name() {
        let services = vec![
            BusinessServiceInfoFrame {
                service_name: "shared_channel".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
            BusinessServiceInfoFrame {
                service_name: "LyraAccountApService".into(),
                package_name: "com.milink.service".into(),
                service_data: vec![1],
                flag: 0,
                customized_app_name: String::new(),
            },
        ];
        assert_eq!(
            extract_hotspot_service_from_frame(&services).as_deref(),
            Some("com.milink.service:LyraAccountApService")
        );
        assert_eq!(
            app_id_from_service("com.milink.service:LyraAccountApService"),
            "com.milink.service"
        );
    }

    #[test]
    fn terminal_open_reply_distinguishes_progress_from_success_and_error() {
        assert!(!is_terminal_open_reply(&HotspotMessage::OpeningStatus {
            error_status: 0,
        }));
        assert!(is_terminal_open_reply(&HotspotMessage::OpeningStatus {
            error_status: 3,
        }));
        assert!(is_terminal_open_reply(&HotspotMessage::OpenSuccess(
            OpenHotspotSuccessPayload {
                auto_type: 0,
                battery: 80,
                encrypt_type: 2,
                frequency_band: 2,
                ssid: "ExamplePhoneAP".into(),
                password: "fixture-password".into(),
            }
        )));
    }
}
