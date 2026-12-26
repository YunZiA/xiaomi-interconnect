//! 已完成证书认证的 WLAN 主逻辑线路上，协商和收发 MessageCenter 主题。
//!
//! 由物理会话唯一轮询者驱动；不自行读取 KCP，不把 RPC 子路由的数据解释为主题。

use super::{
    constants::MESSAGE_CENTER_SYNC_SERVICE,
    route_validation::validate_request,
    shared_routes::{master_message_center_request, send_subroute_accept_response_with_upgrade},
    wlan_auth::AuthenticatedWlan,
    wlan_rpc::{InboundAuth, SubrouteAuthContext},
};
use crate::{
    domain::{
        channel::{AuthenticatedTrust, ChannelDirection, MediumKind},
        failure::{HandshakeError, HandshakeErrorKind},
    },
    driver_api::StopToken,
    message_center::{decode_compatible_topic_sync_records, TopicEnvelope, TopicRegistry, TopicRouteContext},
    wire::{
        logical_channel::{
            decode_connected_payload, decode_connected_payload_v2, decode_typed_module_payload,
            encode_connected_module_payload_v2, encode_protocol_miconnect_frame,
            encode_typed_module_payload, PayloadModule,
        },
        netbus_frame::{
            decode_phys_reuse_payload, decode_phys_reuse_payload_v2,
            logi_conn_inner_frame::Frame, request_inner_frame, LogiConnFrame,
            LogiConnRequestFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{bail, ensure, Context, Result};

mod networking;
pub(crate) use networking::NetworkingUpdate;
use networking::Networking;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    New,
    RequestSent,
    Connected,
    /// 入站快连 `00150323` 根线路在对端确认前收到 `AuthHandshake`，正在执行换钥回退认证。
    Reauthenticating,
    Closed,
}

pub(super) struct WlanTopicSession {
    root_ids: (u8, u8, u32),
    direction: ChannelDirection,
    phase: Phase,
    networking: Networking,
    quick_fallback_request: Option<LogiConnRequestFrame>,
    inbound_auth: Option<InboundAuth>,
    peer_confirmed: bool,
}

impl WlanTopicSession {
    pub(super) fn new(auth: &AuthenticatedWlan) -> Self {
        Self {
            root_ids: auth.route_ids(),
            direction: auth.direction(),
            phase: if auth.root_connected() {
                Phase::Connected
            } else {
                Phase::New
            },
            networking: Networking::default(),
            quick_fallback_request: auth.accepted_mc_quick_request().cloned(),
            inbound_auth: None,
            peer_confirmed: false,
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.connected() && self.networking.ready(self.direction)
    }

    fn connected(&self) -> bool { self.phase == Phase::Connected }

    pub(super) fn take_networking_updates(&mut self) -> Vec<NetworkingUpdate> {
        self.networking.take_updates()
    }

    /// 本地运行代次停止时向已连通的 MessageCenter 根会话发送一次下线通知。
    pub(super) fn notify_shutdown_offline(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_info: &TrustedDeviceInfoFrame,
    ) -> Result<()> {
        if !self.connected() {
            return Ok(());
        }
        self.networking.send_offline_notify(auth, local_info)
    }

    pub(super) fn prepare(&mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame) -> Result<()> {
        ensure!(self.phase != Phase::Closed, "MessageCenter 主线路已关闭");
        if self.connected() {
            return self.networking.poll(auth, local_info);
        }
        if self.phase != Phase::New || self.direction != ChannelDirection::Outbound {
            return Ok(());
        }
        let (local_id, peer_id, connection_id) = self.root_ids;
        let request = request_inner_frame(master_message_center_request());
        let frame = encode_protocol_miconnect_frame(local_id, peer_id, connection_id, &request, Some(auth.keys()))?;
        auth.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame)?)?;
        self.phase = Phase::RequestSent;
        Ok(())
    }

    pub(super) fn handle_logical(
        &mut self,
        auth: &mut AuthenticatedWlan,
        logical: &LogiConnFrame,
        auth_ctx: Option<&SubrouteAuthContext>,
        stop: &StopToken,
    ) -> Result<()> {
        let (local_id, peer_id, connection_id) = self.root_ids;
        let remote_id_ok = logical.remote_id == u32::from(local_id)
            || (!self.peer_confirmed && logical.remote_id == 0);
        ensure!(
            logical.logi_conn_id == connection_id
                && logical.local_id == u32::from(peer_id)
                && remote_id_ok,
            "MessageCenter 主线路 ID 不匹配"
        );
        let inner = auth.decode_logical_frame(logical)?;
        ensure!(inner.upgrade.is_none(), "MessageCenter 主线路不接受隐式介质切换");
        match (self.phase, self.direction, inner.frame.context("MessageCenter 主线路缺少正文")?) {
            (Phase::New, ChannelDirection::Inbound, Frame::Request(request)) => {
                ensure!(logical.encrypt, "MessageCenter 主线路请求无效");
                // 原生入站兼容 master 空私有数据和规范 slave ConfirmInfo；实际物理介质仍是已认证 WLAN。
                validate_request(&request, false, |name| name == MESSAGE_CENTER_SYNC_SERVICE)
                    .map_err(|_| anyhow::anyhow!("MessageCenter 主线路请求参数不匹配"))?;
                let keys = auth.keys().clone();
                send_subroute_accept_response_with_upgrade(auth.transport(), local_id, peer_id, connection_id, &keys, None)?;
                self.phase = Phase::Connected;
            }
            (Phase::Connected, ChannelDirection::Inbound, Frame::AuthHandshake(first))
                if !self.peer_confirmed && self.quick_fallback_request.is_some() =>
            {
                let ctx = auth_ctx.context("MessageCenter 入站快连回退缺少认证上下文")?;
                let mut state = InboundAuth::new(ctx, auth.peer())?;
                let mut next_keys = auth.keys().clone();
                state.advance(
                    auth,
                    local_id,
                    peer_id,
                    connection_id,
                    MESSAGE_CENTER_SYNC_SERVICE,
                    &mut next_keys,
                    first,
                )?;
                auth.replace_root_keys(next_keys, state.local_index(), state.peer_index());
                self.inbound_auth = Some(state);
                // 清除首轮轮询在读到 AuthHandshake 前提前发出的 SyncDeviceInfo，换钥完成后重新发送。
                self.networking = Networking::default();
                self.phase = Phase::Reauthenticating;
            }
            (Phase::Reauthenticating, ChannelDirection::Inbound, Frame::AuthHandshake(next)) => {
                let state = self
                    .inbound_auth
                    .as_mut()
                    .context("MessageCenter 入站回退认证状态丢失")?;
                let mut next_keys = auth.keys().clone();
                state.advance(
                    auth,
                    local_id,
                    peer_id,
                    connection_id,
                    MESSAGE_CENTER_SYNC_SERVICE,
                    &mut next_keys,
                    next,
                )?;
                auth.replace_root_keys(next_keys, state.local_index(), state.peer_index());
            }
            (Phase::Reauthenticating, ChannelDirection::Inbound, Frame::Request(request)) => {
                ensure!(logical.encrypt, "拒绝未加密的 MessageCenter 回退请求");
                validate_request(&request, false, |name| name == MESSAGE_CENTER_SYNC_SERVICE)
                    .map_err(|_| anyhow::anyhow!("MessageCenter 回退请求参数不匹配"))?;
                let ctx = auth_ctx.context("MessageCenter 入站快连回退缺少认证上下文")?;
                let state = self
                    .inbound_auth
                    .take()
                    .context("MessageCenter 入站回退认证状态丢失")?;
                state.finish(auth.peer(), &request, ctx, stop)?;
                let keys = auth.keys().clone();
                send_subroute_accept_response_with_upgrade(
                    auth.transport(),
                    local_id,
                    peer_id,
                    connection_id,
                    &keys,
                    None,
                )?;
                self.quick_fallback_request = None;
                self.peer_confirmed = true;
                self.networking = Networking::default();
                self.phase = Phase::Connected;
            }
            (Phase::Reauthenticating, ChannelDirection::Inbound, Frame::ResponseAck(ack)) => {
                ensure!(
                    logical.encrypt && ack.status == 0,
                    "MessageCenter 回退确认无效"
                );
                let ctx = auth_ctx.context("MessageCenter 入站快连回退缺少认证上下文")?;
                let original = self
                    .quick_fallback_request
                    .take()
                    .context("MessageCenter 入站回退缺少原始请求")?;
                let state = self
                    .inbound_auth
                    .take()
                    .context("MessageCenter 入站回退认证状态丢失")?;
                state.finish(auth.peer(), &original, ctx, stop)?;
                self.peer_confirmed = true;
                self.networking = Networking::default();
                self.phase = Phase::Connected;
            }
            (Phase::Connected, _, Frame::ResponseAck(ack))
                if logical.encrypt && ack.status == 0 =>
            {
                self.peer_confirmed = true;
                self.quick_fallback_request = None;
            }
            (Phase::RequestSent, ChannelDirection::Outbound, Frame::Response(response)) => {
                ensure!(logical.encrypt, "MessageCenter 主线路应答未加密");
                if response.status != 0 {
                    self.phase = Phase::Closed;
                    return Err(HandshakeError::wire_reject(
                        HandshakeErrorKind::AuthenticationFailed,
                        response.status,
                        format!("对端拒绝 MessageCenter 主线路 (status={})", response.status),
                    )
                    .into());
                }
                self.peer_confirmed = true;
                self.phase = Phase::Connected;
            }
            (_, _, Frame::Disconnect(_)) => {
                self.inbound_auth = None;
                self.phase = Phase::Closed;
            }
            _ => bail!(
                "MessageCenter 主线路协商阶段不匹配 (phase={:?}, direction={:?}, frame_type={})",
                self.phase,
                self.direction,
                inner.frame_type
            ),
        }
        Ok(())
    }

    /// 返回是否属于主线路；非主线路仍由物理轮询者交给 RPC 协商器。
    pub(super) fn handle_payload(&mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame,
        topics: &TopicRegistry, data_type: u8, payload: &[u8], stop: &StopToken) -> Result<bool> {
        let (destination, encrypted) = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
            let (dest, enc, _) = decode_phys_reuse_payload_v2(payload)?;
            (dest, enc)
        } else {
            (decode_phys_reuse_payload(payload)?.0, true)
        };
        if destination != self.root_ids.0 { return Ok(false); }
        ensure!(self.connected(), "MessageCenter 主线路尚未开通");
        let (_, clear) = auth.promote_with(encrypted, |keys| {
            if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                // 统一复用 logical_channel 的 payload-v2 解包契约：已通过同账号认证的 WLAN 逻辑根线路上，
                // HyperOS 对 Networking 与 MessageCenter 既可能发送 marker=1（D2D 密文），也可能发送 marker=0（明文规范模块帧）。
                decode_connected_payload_v2(payload, keys)
            } else {
                decode_connected_payload(payload, keys)
            }
        })?;
        let (module, body) = decode_typed_module_payload(&clear)?;
        self.peer_confirmed = true;
        self.quick_fallback_request = None;
        if module == PayloadModule::Networking {
            self.networking.handle(auth, local_info, body)?;
            return Ok(true);
        }
        let route = TopicRouteContext {
            peer: auth.peer_identity().context("MessageCenter 缺少已认证身份")?,
            medium: MediumKind::Wlan,
            direction: self.direction,
            trust: AuthenticatedTrust::SameAccount,
            channel_id: self.root_ids.2,
        };
        for record in decode_compatible_topic_sync_records(body)? {
            stop.check()?;
            for reply in topics.dispatch_authenticated_tracked(&route, record.into(), || stop.check().is_ok())? {
                if topics.is_enabled(&reply.payload().key) {
                    reply.submit_with(|envelope| self.send(auth, local_info, envelope, stop))?;
                }
            }
        }
        Ok(true)
    }

    pub(super) fn send(&self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame,
        envelope: &TopicEnvelope, stop: &StopToken) -> Result<()> {
        stop.check()?;
        ensure!(self.connected(), "MessageCenter 主线路尚未开通");
        let peer = auth.peer_identity().context("MessageCenter 缺少已认证身份")?;
        // 原生目标头使用对端自己公布的线路别名；发送对象始终是当前已认证 KCP 会话，
        // 该标签不能用来选择另一台已认证设备或替代其证书身份。
        let destination = self.networking.destination_alias()
            .or(auth.peer_display().device_id.as_deref()).map(str::to_owned)
            .unwrap_or_else(|| peer.short_id.to_string());
        let sync = envelope.encode_sync(&local_info.device_id, &[destination])?;
        let module = encode_typed_module_payload(PayloadModule::MessageCenter, &sync)?;
        let frame = encode_connected_module_payload_v2(self.root_ids.1, &module, auth.keys())?;
        auth.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &frame)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        driver_api::StopToken,
        identity::{bootstrap::BootstrapPaths, cert_enrol::local_test_identity::TestAuthority},
        session::{
            identity::IdentityStores,
            wlan_auth::{accept_authenticated, connect_authenticated},
        },
        transport::p2p::P2pPolicy,
        wire::{
            kcp::XiaomiKcpListener,
            netbus_frame::{
                decode_miconnect_frame, response_ack_inner_frame, LogiConnResponseAckFrame,
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            },
            trans_packet::decode_trans_packet,
        },
    };
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    fn recv_logical_frame(
        auth: &mut AuthenticatedWlan,
        queue: &mut VecDeque<LogiConnFrame>,
    ) -> LogiConnFrame {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(frame) = queue.pop_front() {
                return frame;
            }
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    queue.extend(
                        decode_miconnect_frame(pkt.payload)
                            .unwrap()
                            .frame_v0
                            .unwrap()
                            .logi_conn_frames,
                    );
                }
            }
            if let Some(frame) = queue.pop_front() {
                return frame;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("等待逻辑帧超时");
    }

    #[test]
    fn inbound_message_center_accepts_encrypted_zero_response_ack_and_rejects_invalid() {
        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-topic-ack-{}", uuid::Uuid::new_v4()));
        let server_root = root.clone();
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_root.join("server")),
                &server_identity,
                stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            let mut auth = accept_authenticated(
                socket,
                &server_identity,
                &server_profile,
                "测试服务端",
                &mut stores,
                &P2pPolicy::default(),
                &stop,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut topic = WlanTopicSession::new(&auth);
            let mut server_queue = VecDeque::new();
            let req = recv_logical_frame(&mut auth, &mut server_queue);
            topic.handle_logical(&mut auth, &req, None, &stop).unwrap();
            let valid_ack = recv_logical_frame(&mut auth, &mut server_queue);
            topic.handle_logical(&mut auth, &valid_ack, None, &stop).unwrap();
            let plain_ack = recv_logical_frame(&mut auth, &mut server_queue);
            assert!(topic.handle_logical(&mut auth, &plain_ack, None, &stop).is_err());
            let bad_status_ack = recv_logical_frame(&mut auth, &mut server_queue);
            assert!(topic.handle_logical(&mut auth, &bad_status_ack, None, &stop).is_err());
        });

        let stop = StopToken::default();
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root.join("client")),
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let mut client = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let (local_id, peer_id, conn_id) = client.route_ids();

        let req = request_inner_frame(master_message_center_request());
        let req_pkt = encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &req, Some(client.keys())).unwrap();
        client.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_pkt).unwrap()).unwrap();
        let mut client_queue = VecDeque::new();
        let _resp = recv_logical_frame(&mut client, &mut client_queue);

        let ack_ok = response_ack_inner_frame(LogiConnResponseAckFrame {
            status: 0,
            private_data: Vec::new(),
            first_sequence: 0,
            options: None,
        });
        let ack_ok_pkt = encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &ack_ok, Some(client.keys())).unwrap();
        client.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_ok_pkt).unwrap()).unwrap();

        let ack_plain_pkt = encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &ack_ok, None).unwrap();
        client.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_plain_pkt).unwrap()).unwrap();

        let ack_bad = response_ack_inner_frame(LogiConnResponseAckFrame {
            status: 1,
            private_data: Vec::new(),
            first_sequence: 0,
            options: None,
        });
        let ack_bad_pkt = encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &ack_bad, Some(client.keys())).unwrap();
        client.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &ack_bad_pkt).unwrap()).unwrap();

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    fn recv_networking_payloads(
        auth: &mut AuthenticatedWlan,
        expected: usize,
        timeout: Duration,
    ) -> Vec<Vec<u8>> {
        let mut received = Vec::new();
        let deadline = Instant::now() + timeout;
        while received.len() < expected && Instant::now() < deadline {
            for msg in auth.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    let clear = if encrypted {
                        auth.keys().open_inbound(body).unwrap()
                    } else {
                        body.to_vec()
                    };
                    let (module, module_body) = decode_typed_module_payload(&clear).unwrap();
                    if module == PayloadModule::Networking {
                        received.push(module_body.to_vec());
                    }
                }
            }
            if received.len() < expected {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        received
    }

    #[test]
    fn shutdown_offline_notify_only_fires_after_device_info_sync() {
        use crate::wire::sync_frame::{
            build_device_offline_notify, parse_device_info_exchange, DeviceInfoExchange,
        };

        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-topic-offline-{}", uuid::Uuid::new_v4()));
        let server_root = root.clone();
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();

        let local_info = TrustedDeviceInfoFrame {
            device_name: "Demo-PC".to_owned(),
            device_type: 4,
            device_id: server_profile.device_id_short_hex(),
            device_id_short: server_profile.device_id_short_hex(),
            build_region: "cn".to_owned(),
            adv_key: vec![0xAB; 32],
            medium_types: 0,
            ..Default::default()
        };
        let server_info = local_info.clone();

        let server = std::thread::spawn(move || {
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_root.join("server")),
                &server_identity,
                stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            let mut auth = accept_authenticated(
                socket,
                &server_identity,
                &server_profile,
                "测试服务端",
                &mut stores,
                &P2pPolicy::default(),
                &stop,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut topic = WlanTopicSession::new(&auth);
            let mut server_queue = VecDeque::new();
            let req = recv_logical_frame(&mut auth, &mut server_queue);
            topic.handle_logical(&mut auth, &req, None, &stop).unwrap();

            // 尚未同步过设备信息前，优雅关闭通知必须是无副作用的空操作。
            topic.notify_shutdown_offline(&mut auth, &server_info).unwrap();
            // 常规 prepare 只发送 SyncDeviceInfo，不发送 ChangeNotify(7)。
            topic.prepare(&mut auth, &server_info).unwrap();
            // 同步过设备信息后，优雅关闭才发送 ChangeNotify(7)。
            topic.notify_shutdown_offline(&mut auth, &server_info).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        });

        let stop = StopToken::default();
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root.join("client")),
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let mut client = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let (local_id, peer_id, conn_id) = client.route_ids();
        let req = request_inner_frame(master_message_center_request());
        let req_pkt = encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &req, Some(client.keys())).unwrap();
        client.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_pkt).unwrap()).unwrap();

        let frames = recv_networking_payloads(&mut client, 2, Duration::from_secs(5));
        assert_eq!(frames.len(), 2, "应依次收到 SyncDeviceInfo 与优雅关闭 ChangeNotify(7)");

        match parse_device_info_exchange(&frames[0]).expect("first frame must be SyncDeviceInfo") {
            DeviceInfoExchange::Request { device } => assert_eq!(device.medium_types, 0),
            _ => panic!("expected first networking frame to be DeviceInfoExchange::Request"),
        }

        let expected_offline = build_device_offline_notify(&local_info).expect("expected offline notify");
        assert_eq!(frames[1], expected_offline);

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn authenticated_wlan_message_center_accepts_v2_marker_zero_and_one_while_rejecting_invalid_frames() {
        use crate::message_center::{
            build_static_topic_sync, encode_addressed_dynamic_topic_message, DynamicTopicRecord,
            StaticTopicRecord, TopicContext, TopicHandler, TopicKey,
        };
        use crate::wire::netbus_frame::{
            encode_phys_reuse_payload, encode_phys_reuse_payload_v2,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
        };
        use crate::wire::sync_frame::build_message_center_sync;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct RecordingHandler {
            received: Mutex<Vec<(TopicKey, Vec<u8>)>>,
            reply_payload: Option<Vec<u8>>,
        }

        impl TopicHandler for RecordingHandler {
            fn on_payload(&self, ctx: &TopicContext, payload: TopicEnvelope) -> Result<()> {
                self.received
                    .lock()
                    .unwrap()
                    .push((payload.key.clone(), payload.extend_data));
                if let Some(reply) = &self.reply_payload {
                    let _ = ctx.reply_tracked(Vec::new(), reply.clone())?;
                }
                Ok(())
            }
        }

        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-topic-v2-{}", uuid::Uuid::new_v4()));
        let server_root = root.clone();
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();

        let server_info = TrustedDeviceInfoFrame {
            device_name: "Demo-PC".to_owned(),
            device_type: 4,
            device_id: server_profile.device_id_short_hex(),
            device_id_short: server_profile.device_id_short_hex(),
            build_region: "cn".to_owned(),
            adv_key: vec![0xAB; 32],
            medium_types: 0,
            ..Default::default()
        };
        let client_short = client_profile.device_id_short_hex();
        let server_short = server_profile.device_id_short_hex();

        let server = std::thread::spawn(move || {
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(
                BootstrapPaths::for_data_dir(&server_root.join("server")),
                &server_identity,
                stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            let mut auth = accept_authenticated(
                socket,
                &server_identity,
                &server_profile,
                "测试服务端",
                &mut stores,
                &P2pPolicy::default(),
                &stop,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut topic = WlanTopicSession::new(&auth);
            let mut server_queue = VecDeque::new();
            let req = recv_logical_frame(&mut auth, &mut server_queue);
            topic.handle_logical(&mut auth, &req, None, &stop).unwrap();

            let topics = TopicRegistry::default();
            let static_handler = Arc::new(RecordingHandler::default());
            let dynamic_handler = Arc::new(RecordingHandler {
                received: Mutex::new(Vec::new()),
                reply_payload: Some(b"ack-reply".to_vec()),
            });
            topics
                .register(TopicKey::Static(2), static_handler.clone())
                .unwrap();
            topics
                .register(
                    TopicKey::Dynamic("notifi_trans".into()),
                    dynamic_handler.clone(),
                )
                .unwrap();

            let dest = auth.route_ids().0;
            let static_sync = build_static_topic_sync(&[StaticTopicRecord {
                topic_id: 2,
                sequence: 1,
                base_data: vec![0x01],
                extend_data: b"plain-clip".to_vec(),
            }])
            .unwrap();
            let static_module =
                encode_typed_module_payload(PayloadModule::MessageCenter, &static_sync).unwrap();
            let v2_plain_static =
                encode_phys_reuse_payload_v2(dest, false, &static_module).unwrap();
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    &v2_plain_static,
                    &stop,
                )
                .unwrap());

            let dynamic_topic = encode_addressed_dynamic_topic_message(
                &DynamicTopicRecord {
                    sequence: 2,
                    topic_name: "notifi_trans".into(),
                    extend_data: b"{\"className\":\"key_callback\"}".to_vec(),
                },
                &client_short,
                &[server_short],
            )
            .unwrap();
            let dynamic_sync = build_message_center_sync(&dynamic_topic).unwrap();
            let dynamic_module =
                encode_typed_module_payload(PayloadModule::MessageCenter, &dynamic_sync).unwrap();
            let v2_plain_dynamic =
                encode_phys_reuse_payload_v2(dest, false, &dynamic_module).unwrap();
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    &v2_plain_dynamic,
                    &stop,
                )
                .unwrap());

            // 构造对端视角加密的 marker=1 载荷（服务端 inbound 密钥对应对端 outbound 密钥）。
            let peer_keys = crate::auth::d2d_cipher::DirectionalD2dKeys {
                outbound: auth.keys().inbound.clone(),
                inbound: auth.keys().outbound.clone(),
            };
            let v2_encrypted =
                encode_connected_module_payload_v2(dest, &static_module, &peer_keys).unwrap();
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    &v2_encrypted,
                    &stop,
                )
                .unwrap());

            // 篡改 marker=1 密文必须被拒绝。
            let mut tampered = v2_encrypted.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0xFF;
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    &tampered,
                    &stop,
                )
                .is_err());

            // type-4 未加密明文必须被拒绝。
            let type4_plain = encode_phys_reuse_payload(dest, &static_module).unwrap();
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
                    &type4_plain,
                    &stop,
                )
                .is_err());

            // marker=0 的非规范损坏正文必须被拒绝。
            let malformed_module =
                encode_typed_module_payload(PayloadModule::MessageCenter, &[0xFF, 0x00]).unwrap();
            let malformed_v2 =
                encode_phys_reuse_payload_v2(dest, false, &malformed_module).unwrap();
            assert!(topic
                .handle_payload(
                    &mut auth,
                    &server_info,
                    &topics,
                    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                    &malformed_v2,
                    &stop,
                )
                .is_err());

            assert_eq!(static_handler.received.lock().unwrap().len(), 2);
            assert_eq!(dynamic_handler.received.lock().unwrap().len(), 1);
            std::thread::sleep(Duration::from_millis(50));
        });

        let stop = StopToken::default();
        let mut stores = IdentityStores::load_for_generation(
            BootstrapPaths::for_data_dir(&root.join("client")),
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let mut client = connect_authenticated(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut stores,
            &P2pPolicy::default(),
            &stop,
            Duration::from_secs(5),
        )
        .unwrap();
        let (local_id, peer_id, conn_id) = client.route_ids();
        let req = request_inner_frame(master_message_center_request());
        let req_pkt =
            encode_protocol_miconnect_frame(local_id, peer_id, conn_id, &req, Some(client.keys()))
                .unwrap();
        client
            .transport()
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_pkt).unwrap())
            .unwrap();

        // 验证服务端对动态 notifi_trans 的回包仍以 marker=1 D2D 加密发出。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_encrypted_reply = false;
        while Instant::now() < deadline && !got_encrypted_reply {
            for msg in client.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    assert!(encrypted, "出站 MessageCenter 回复必须保持 marker=1 加密");
                    let clear = client.keys().open_inbound(body).unwrap();
                    let (module, mc_body) = decode_typed_module_payload(&clear).unwrap();
                    assert_eq!(module, PayloadModule::MessageCenter);
                    let records = decode_compatible_topic_sync_records(mc_body).unwrap();
                    assert_eq!(records.len(), 1);
                    got_encrypted_reply = true;
                    break;
                }
            }
            if !got_encrypted_reply {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(got_encrypted_reply, "应收到服务端加密的 notifi_trans 回包");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn inbound_quick_message_center_recovers_via_auth_handshake_and_resends_networking_sync() {
        use crate::{
            auth::chain::SameAccountClientHandshake,
            identity::x509::verify_xiaomi_leaf_at,
            session::{
                wlan_auth::connect_authenticated_for_peer,
                wlan_rpc::SubrouteAuthContext,
            },
            wire::{
                netbus_frame::{
                    auth_handshake_inner_frame, AuthHandshakeFrame,
                },
                sync_frame::{parse_device_info_exchange, DeviceInfoExchange},
            },
        };

        let authority = TestAuthority::new();
        let (server_profile, server_identity) = authority.identity("fixture-account");
        let (client_profile, client_identity) = authority.identity("fixture-account");
        let root = std::env::temp_dir().join(format!("sdk-topic-quick-fb-{}", uuid::Uuid::new_v4()));
        let server_paths = BootstrapPaths::for_data_dir(&root.join("server"));
        let client_paths = BootstrapPaths::for_data_dir(&root.join("client"));

        // 预置双方可信证书与旧 D2D 密钥，确保入站走快连路径。
        let client_peer = verify_xiaomi_leaf_at(
            &client_identity.leaf_certificate_der().unwrap(),
            &client_identity.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let server_peer = verify_xiaomi_leaf_at(
            &server_identity.leaf_certificate_der().unwrap(),
            &server_identity.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap();
        let old_key = [0x55; 32];
        {
            let mut s_stores = IdentityStores::load_for_generation(
                server_paths.clone(),
                &server_identity,
                StopToken::default(),
            )
            .unwrap();
            s_stores
                .record_device_auth(&server_identity, &client_peer, 11, 22, old_key)
                .unwrap();
            let mut c_stores = IdentityStores::load_for_generation(
                client_paths.clone(),
                &client_identity,
                StopToken::default(),
            )
            .unwrap();
            c_stores
                .record_device_auth(&client_identity, &server_peer, 22, 11, old_key)
                .unwrap();
        }

        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let expected_server =
            crate::netbus::peer::ShortDeviceId::from_cert_did(&server_identity.did).unwrap();
        let server_info = TrustedDeviceInfoFrame {
            device_name: "Demo-PC".to_owned(),
            device_type: 4,
            device_id: server_profile.device_id_short_hex(),
            device_id_short: server_profile.device_id_short_hex(),
            build_region: "cn".to_owned(),
            adv_key: vec![0xAB; 32],
            medium_types: 0,
            ..Default::default()
        };

        let server_paths_bg = server_paths.clone();
        let server_identity_bg = server_identity.clone();
        let server = std::thread::spawn(move || {
            let stop = StopToken::default();
            let mut stores = IdentityStores::load_for_generation(
                server_paths_bg.clone(),
                &server_identity_bg,
                stop.clone(),
            )
            .unwrap();
            let socket = listener.accept(Duration::from_secs(5)).unwrap();
            let mut auth = accept_authenticated(
                socket,
                &server_identity_bg,
                &server_profile,
                "测试服务端",
                &mut stores,
                &P2pPolicy::default(),
                &stop,
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(auth.reused_d2d() && auth.root_connected());
            let mut topic = WlanTopicSession::new(&auth);
            let ctx = SubrouteAuthContext {
                identity: server_identity_bg,
                paths: server_paths_bg,
            };
            // 首轮 prepare 提前发出第一次 SyncDeviceInfo，模拟对端尚未送达 AuthHandshake 时的时序。
            topic.prepare(&mut auth, &server_info).unwrap();

            let mut queue = VecDeque::new();
            let auth1 = recv_logical_frame(&mut auth, &mut queue);
            topic.handle_logical(&mut auth, &auth1, Some(&ctx), &stop).unwrap();
            assert_eq!(topic.phase, Phase::Reauthenticating);
            let auth2 = recv_logical_frame(&mut auth, &mut queue);
            topic.handle_logical(&mut auth, &auth2, Some(&ctx), &stop).unwrap();
            let resent_req = recv_logical_frame(&mut auth, &mut queue);
            topic
                .handle_logical(&mut auth, &resent_req, Some(&ctx), &stop)
                .unwrap();
            assert_eq!(topic.phase, Phase::Connected);
            // 换钥完成后 prepare 必须重新发送 SyncDeviceInfo（因 Networking 已重置）。
            topic.prepare(&mut auth, &server_info).unwrap();

            // 已确认后再次发来 AuthHandshake 必须被拒绝。
            assert!(topic.handle_logical(&mut auth, &auth1, Some(&ctx), &stop).is_err());
            std::thread::sleep(Duration::from_millis(50));
            auth.keys().clone()
        });

        let stop = StopToken::default();
        let mut c_stores = IdentityStores::load_for_generation(
            client_paths,
            &client_identity,
            stop.clone(),
        )
        .unwrap();
        let mut client = connect_authenticated_for_peer(
            endpoint,
            &client_identity,
            &client_profile,
            "测试客户端",
            &mut c_stores,
            &P2pPolicy::default(),
            &stop,
            Some(expected_server),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(client.reused_d2d());
        let (local_id, peer_id, conn_id) = client.route_ids();

        // 模拟手机对快连不认旧索引、发起 Auth-only 回退握手并重发加密 Request。
        let mut hs = SameAccountClientHandshake::new(client_identity.clone(), Vec::new(), None).unwrap();
        let msg1 = hs.start().unwrap();
        let f1 = encode_protocol_miconnect_frame(
            local_id,
            peer_id,
            conn_id,
            &auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: 77,
                data: msg1,
            }),
            None,
        )
        .unwrap();
        client
            .transport()
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &f1).unwrap())
            .unwrap();

        let mut c_queue = VecDeque::new();
        let s_reply1 = recv_logical_frame(&mut client, &mut c_queue);
        let Frame::AuthHandshake(a1) =
            crate::wire::logical_channel::decode_protocol_logical_frame(&s_reply1, None)
                .unwrap()
                .frame
                .unwrap()
        else {
            panic!("预期收到首个 AuthHandshake 回复");
        };
        let msg2 = hs.handle_server_payload(&a1.data).unwrap().unwrap();
        let f2 = encode_protocol_miconnect_frame(
            local_id,
            peer_id,
            conn_id,
            &auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: 77,
                data: msg2,
            }),
            None,
        )
        .unwrap();
        client
            .transport()
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &f2).unwrap())
            .unwrap();

        let s_reply2 = recv_logical_frame(&mut client, &mut c_queue);
        let Frame::AuthHandshake(a2) =
            crate::wire::logical_channel::decode_protocol_logical_frame(&s_reply2, None)
                .unwrap()
                .frame
                .unwrap()
        else {
            panic!("预期收到第二帧 AuthHandshake 回复");
        };
        let _ = hs.handle_server_payload(&a2.data).unwrap();
        let new_session_key = *hs.session_key().unwrap();
        let new_keys = crate::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(new_session_key);

        let req_pkt = encode_protocol_miconnect_frame(
            local_id,
            peer_id,
            conn_id,
            &request_inner_frame(master_message_center_request()),
            Some(&new_keys),
        )
        .unwrap();
        client
            .transport()
            .send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &req_pkt).unwrap())
            .unwrap();

        // 同时接收新密钥加密的 Response(0) 与换钥重置后重发的 SyncDeviceInfo（二者可能在同次 KCP 轮询到达）。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_new_resp = false;
        let mut got_resent_sync = false;
        while (!got_new_resp || !got_resent_sync) && Instant::now() < deadline {
            for msg in client.poll_messages().unwrap() {
                let pkt = decode_trans_packet(&msg).unwrap();
                if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PROTOCOL {
                    for frame in decode_miconnect_frame(pkt.payload)
                        .unwrap()
                        .frame_v0
                        .unwrap()
                        .logi_conn_frames
                    {
                        if let Ok(inner) =
                            crate::wire::logical_channel::decode_protocol_logical_frame(
                                &frame,
                                Some(&new_keys),
                            )
                        {
                            if matches!(inner.frame, Some(Frame::Response(r)) if r.status == 0) {
                                got_new_resp = true;
                            }
                        }
                    }
                } else if pkt.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
                    let (_, encrypted, body) = decode_phys_reuse_payload_v2(pkt.payload).unwrap();
                    let clear = if encrypted {
                        new_keys.open_inbound(body).unwrap()
                    } else {
                        body.to_vec()
                    };
                    let (module, module_body) = decode_typed_module_payload(&clear).unwrap();
                    if module == PayloadModule::Networking
                        && matches!(
                            parse_device_info_exchange(module_body),
                            Ok(DeviceInfoExchange::Request { .. })
                        )
                    {
                        got_resent_sync = true;
                    }
                }
            }
            if !got_new_resp || !got_resent_sync {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(got_new_resp, "应收到新密钥加密的 Response(0)");
        assert!(got_resent_sync, "换钥完成后应重新发送 SyncDeviceInfo");

        let server_keys = server.join().unwrap();
        assert_eq!(server_keys.inbound, new_keys.outbound);
        let _ = std::fs::remove_dir_all(root);
    }
}
