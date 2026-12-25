//! BLE GATT 响铃查找业务（`com.milink.service:shared_channel`）。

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
    business_request, encode_logical_packet, BleBusinessLink, BleOpening, BleProxyChannel, BleBusinessFrame, run_interactive_gatt_retry, BleInteractiveRetryPolicy,
};
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    disconnect_inner_frame,
    encode_logi_conn_inner_frame, logi_conn_inner_frame,
    request_inner_frame, sync_info_inner_frame, LogiConnDisconnectFrame,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, parse_device_info_exchange,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use crate::services::ringfind::packet::{ring_state, RingFindPacket};
use crate::services::shared_channel::protocol::{unwrap_caller_payload, CALLER_RINGFIND_RESPONSE};
use anyhow::{bail, Context, Result};
use std::sync::Arc;
use std::time::Duration;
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

fn should_send_followup_stop(
    is_start: bool,
    payload_sent: bool,
    is_ringing: bool,
    stop_sent: bool,
) -> bool {
    is_start && payload_sent && !is_ringing && !stop_sent
}

/// BLE 响铃会话中新完成同账号证书认证的持久化材料。
pub(crate) struct RingfindLearnedAuth {
    pub(crate) session_key: [u8; 32],
    pub(crate) local_key_index: u32,
    pub(crate) peer_key_index: u32,
    pub(crate) verified_peer: interconnect_core::sdk::protocol::identity::x509::VerifiedXiaomiPeer,
}

#[cfg(test)]
mod tests {
    use super::{decode_ringfind_response, is_stop_or_abort_response, should_send_followup_stop};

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

    #[test]
    fn stop_command_does_not_retrigger_followup_stop_in_wait_loop() {
        // 开始响铃后，一旦本地取消响铃且尚未发过 StopRing，应立即补发一次停止包并锁存 stop_sent。
        assert!(should_send_followup_stop(true, true, false, false));
        assert!(!should_send_followup_stop(true, true, false, true));
        assert!(!should_send_followup_stop(true, true, true, false));
        // 本次指令本身就是 StopRing 时，禁止再从循环中重发第二个 StopRing。
        assert!(!should_send_followup_stop(false, true, false, false));
        assert!(!should_send_followup_stop(false, true, false, true));
    }
}

pub(crate) struct RingfindGattSession(Arc<GattClient>);

impl std::ops::Deref for RingfindGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl RingfindGattSession {
    /// 通过认证后的 BLE 共享通道向手机发送开始/停止响铃命令。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_ringfind_command(
        adapter: Arc<BleSessionManager>,
        endpoint: BleEndpoint,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        ring_payload: Vec<u8>,
        is_start: bool,
        attempt: Arc<super::remote_state::BleRingAttempt>,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<Option<RingfindLearnedAuth>> {
        let keys = d2d_keys.as_ref();
        let credential = local_cred.as_ref();
        let local_info = local_device_info.as_ref();
        let ring_payload = &ring_payload;
        run_interactive_gatt_retry(
            &adapter,
            endpoint,
            can_connect,
            BleInteractiveRetryPolicy {
                operation: "RingFind",
                delay: Duration::from_millis(300),
                retry_timeout: true,
            },
            |client| {
                let identity = identity.clone();
                let attempt = attempt.clone();
                async move {
                    Self(client).send_ringfind_command_inner(
                        fallback_short_id,
                        local_device_name,
                        ring_payload,
                        is_start,
                        attempt,
                        keys,
                        peer_key_index,
                        credential,
                        identity,
                        local_info,
                        p2p,
                    ).await
                }
            },
        ).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn maybe_complete_ringfind_auth(
        &self,
        auth_state: &mut BleAuthentication,
        learned_auth: &mut Option<RingfindLearnedAuth>,
        open_mc_first: bool,
        logi: &crate::continuity::wire::netbus_frame::LogiConnFrame,
        is_mc_frame: bool,
        sc_local_id: u8,
        service_name: &str,
        channel: &ChannelRpcClient,
        awaiting_sc_confirm_since: &mut Option<std::time::Instant>,
    ) -> Result<()> {
        if auth_state.pending_open_key().is_none() {
            return Ok(());
        }
        let Some((verified_peer, session_key, local_key_index, peer_key_index)) =
            auth_state.completed_auth()
        else {
            return Ok(());
        };
        *learned_auth = Some(RingfindLearnedAuth {
            session_key,
            local_key_index,
            peer_key_index,
            verified_peer,
        });
        let (route_local_id, route_peer_id, route_conn_id) =
            crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, sc_local_id);
        let req_in = if open_mc_first && route_local_id == 1 {
            crate::continuity::netbus::ble_session::message_center_request(true)
        } else {
            *awaiting_sc_confirm_since = Some(std::time::Instant::now());
            request_inner_frame(business_request(
                true,
                service_name.to_string(),
                channel.ble_connection_private_data_for_app("com.milink.service"),
                0x10,
                10_000,
                2,
            ))
        };
        auth_state.open_authenticated(self, (route_local_id, route_peer_id, route_conn_id), &req_in).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_ringfind_command_inner(
        &self,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        ring_payload: &[u8],
        is_start: bool,
        attempt: Arc<super::remote_state::BleRingAttempt>,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<Option<RingfindLearnedAuth>> {
        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .context("Failed to subscribe to notify stream for BLE RingFind")?;

        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_device_info.map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::for_identity(identity.as_ref())?;
        let mut proxy = BleProxyChannel::new(channel.user_security_key());
        let service_name = "com.milink.service:shared_channel".to_string();
        let request_frame = business_request(
            true,
            service_name.clone(),
            channel.ble_connection_private_data_for_app("com.milink.service"),
            0x10,
            10_000,
            2,
        );
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner =
            crate::continuity::netbus::ble_session::message_center_request(false);
        let open_mc_first = local_device_info.is_some();
        let logi_conn_id_mc = crate::continuity::netbus::routes::NetBusSessionEngine::new_ble_connection_id();
        let mut logi_conn_id = logi_conn_id_mc.wrapping_add(1).max(101);
        let mut sc_local_id = 2_u8;
        let (local_id, connection_id, first) = if open_mc_first {
            (1, logi_conn_id_mc, &mc_request_inner)
        } else {
            (sc_local_id, logi_conn_id, &request_inner)
        };
        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);
        let mut link = BleBusinessLink::prepare(
            &mut auth_state, local_id, connection_id, first,
            10_000, peer_key_index, local_cred, BleOpening::InlineAuth,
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
        ).with_identity(identity.as_ref()).sync_packet()?;
        self.write_payload(&phys_packet).await?;

        let mut learned_auth: Option<RingfindLearnedAuth> = None;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut sc_route_requested = !open_mc_first;
        let mut sc_confirmed = false;
        let mut sc_retry_sent = false;
        let mut awaiting_sc_confirm_since: Option<std::time::Instant> = None;
        let mut payload_sent_at: Option<std::time::Instant> = None;
        let mut stop_sent_at: Option<std::time::Instant> = None;


        loop {
            if !attempt.active() { return Ok(learned_auth); }
            let wait_dur = link.wait_duration(|| if stop_sent_at.is_some() {
                Duration::from_millis(350)
            } else if payload_sent_at.is_some() {
                Duration::from_millis(80)
            } else if awaiting_sc_confirm_since.is_some() && !sc_retry_sent {
                Duration::from_millis(1600)
            } else {
                Duration::from_secs(6)
            });
            let raw_payload = if is_start && payload_sent_at.is_some() && stop_sent_at.is_none() {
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
                        if let Some(packet) = link.opening() { self.write_payload(packet).await?; }
                        continue;
                    }
                    if stop_sent_at.is_some()
                        || payload_sent_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(31))
                    {
                        let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                            status: 0,
                            reason: String::new(),
                        });
                        if let Ok(pkt) = encode_logical_packet(sc_local_id, peer_logical_id, logi_conn_id, &disc, None) {
                            let _ = self.write_payload(&pkt).await;
                        }
                        return Ok(learned_auth);
                    }
                    if payload_sent_at.is_some() {
                        if should_send_followup_stop(
                            is_start,
                            true,
                            !attempt.has_stop_request(),
                            stop_sent_at.is_some(),
                        ) {
                            let ts = chrono::Utc::now().timestamp_millis().to_string();
                            let stop_pkt =
                                crate::services::shared_channel::protocol::wrap_caller_payload(
                                    crate::services::shared_channel::protocol::CALLER_RINGFIND,
                                    &crate::services::ringfind::packet::RingFindPacket::StopRing {
                                        timestamp: ts,
                                    }
                                    .encode(),
                                );
                            info!(%self.endpoint, active_server_channel_id = proxy.channel_id(), "Sending StopRing over active BLE shared_channel");
                            if !attempt.begin_send(true) { return Ok(learned_auth); }
                            for packet in proxy.business_packets(peer_logical_id, &stop_pkt)? {
                                let tp = packet?;
                                self.write_payload(&tp).await?;
                            }
                            attempt.submitted(true);
                            stop_sent_at = Some(std::time::Instant::now());
                        }
                        continue;
                    }
                    if awaiting_sc_confirm_since.is_some() && !sc_retry_sent {
                        sc_retry_sent = true;
                        sc_local_id = 3;
                        logi_conn_id = logi_conn_id.wrapping_add(1).max(101);
                        info!(%self.endpoint, "Retrying BLE shared_channel open after SharedChannelService warm-up");
                        if let (Some(keys), Some((account_uid, cred))) =
                            (auth_state.active_keys.as_ref(), local_cred)
                        {
                            if let Ok(sync_info) = encrypted_sync_info(
                                10_000,
                                0x10,
                                service_name.clone(),
                                auth_state.peer_key_index,
                                keys,
                                account_uid,
                                cred,
                                &request_inner_bytes,
                            ) {
                                let sync_info = sync_info_inner_frame(sync_info);
                                if let Ok(packet) = encode_logical_packet(sc_local_id, 0, logi_conn_id, &sync_info, None) {
                                    let _ = self.write_payload(&packet).await;
                                }
                            }
                        }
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
                    if let DeviceInfoExchange::Request { device } = exchange {
                        info!(%self.endpoint, peer_name = %device.device_name, "BLE RingFind received phone TrustedDeviceInfoFrame request");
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
                    if !sc_route_requested {
                        sc_route_requested = true;
                        awaiting_sc_confirm_since = Some(std::time::Instant::now());
                        if let (Some(keys), Some((account_uid, cred))) =
                            (auth_state.active_keys.as_ref(), local_cred)
                        {
                            if let Ok(sync_info) = encrypted_sync_info(
                                10_000,
                                0x10,
                                service_name.clone(),
                                auth_state.peer_key_index,
                                keys,
                                account_uid,
                                cred,
                                &request_inner_bytes,
                            ) {
                                let sync_info = sync_info_inner_frame(sync_info);
                                if let Ok(packet) = encode_logical_packet(sc_local_id, 0, logi_conn_id, &sync_info, None) {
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
                    info!(%self.endpoint, server_channel_id, "BLE shared_channel opened by phone! Sending RingFind packet");
                    if !attempt.begin_send(false) { return Ok(learned_auth); }
                    for packet in proxy.business_packets(peer_logical_id, ring_payload)? {
                        let tp = packet?;
                        self.write_payload(&tp).await?;
                    }
                    attempt.submitted(false);
                    payload_sent_at = Some(std::time::Instant::now());
                    if !is_start {
                        // 本次发送的就是停止响铃，标记 stop_sent_at 避免等待循环再次触发 StopRing。
                        stop_sent_at = Some(std::time::Instant::now());
                    }
                    continue;
                } else if proto.protocol_type == CHANNEL_PROTOCOL_EXTERNAL_DATA
                    && proto.payload.len() >= 4
                {
                    let raw_ext = &proto.payload[4..];
                    let decoded = decode_proxy_channel_business_packet(raw_ext, proxy.key());
                    let business = decoded.as_deref().unwrap_or(raw_ext);
                    info!(%self.endpoint, reply_hex = %hex::encode(business), "Received BLE shared_channel RingFind reply from phone!");
                    let ringfind_response = decode_ringfind_response(business);
                    if let Some(RingFindPacket::Response { method, status }) =
                        ringfind_response.as_ref()
                    {
                        attempt.response(*method, *status);
                    }
                    let is_stop_or_abort = ringfind_response
                        .as_ref()
                        .is_some_and(is_stop_or_abort_response);
                    if stop_sent_at.is_some() || is_stop_or_abort {
                        let disc = disconnect_inner_frame(LogiConnDisconnectFrame {
                            status: 0,
                            reason: String::new(),
                        });
                        if let Ok(pkt) = encode_logical_packet(sc_local_id, peer_logical_id, logi_conn_id, &disc, None) {
                            let _ = self.write_payload(&pkt).await;
                        }
                        return Ok(learned_auth);
                    }
                }
            }

            if let Some(control) = link.control(payload)? {
                if let Some(packet) = control.opening { self.write_payload(packet).await?; }
                for logi in &control.frames {
                        let is_mc_frame =
                            crate::continuity::netbus::routes::is_ble_message_center_frame(
                                logi,
                                open_mc_first,
                                logi_conn_id_mc,
                                sc_route_requested,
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
                                Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                    info!(%self.endpoint, status = resp.status, remote_id = logi.remote_id, local_id = logi.local_id, "BLE RingFind received LogiConnResponse");
                                    if logi.remote_id == 1 && open_mc_first {
                                        let info = local_device_info.filter(|_| resp.status == 0);
                                        let _ = auth_state.acknowledge(self, (1, mc_peer_logical_id, logi_conn_id_mc), info).await;
                                    } else if resp.status == 0 {
                                        sc_confirmed = true;
                                        awaiting_sc_confirm_since = None;
                                        let route_local_id = (logi.remote_id as u8).max(2);
                                        let _ = auth_state.acknowledge(self, (route_local_id, peer_logical_id, logi.logi_conn_id), None).await;
                                    }
                                }
                                Some(frame @ (logi_conn_inner_frame::Frame::AuthHandshake(_) | logi_conn_inner_frame::Frame::SyncInfo(_))) => {
                                    let route = crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, sc_local_id);
                                    if let Some(packet) = auth_state.handshake_reply(frame, route, true) {
                                        awaiting_sc_confirm_since = None;
                                        self.write_payload(&packet).await?;
                                    } else if matches!(frame, logi_conn_inner_frame::Frame::SyncInfo(sync) if sync.device_key != 0)
                                        && logi.remote_id >= 2 && !sc_confirmed {
                                        awaiting_sc_confirm_since = Some(std::time::Instant::now());
                                    }
                                    self.maybe_complete_ringfind_auth(
                                        &mut auth_state,
                                        &mut learned_auth,
                                        open_mc_first,
                                        logi,
                                        is_mc_frame,
                                        sc_local_id,
                                        &service_name,
                                        &channel,
                                        &mut awaiting_sc_confirm_since,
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
            bail!("BLE GATT RingFind timed out before sending payload");
        }
        Ok(learned_auth)
    }
}
