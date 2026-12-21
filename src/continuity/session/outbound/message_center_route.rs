use super::*;

impl MessageCenterRoute {
    pub(super) fn from_authenticated_bootstrap(
        bootstrap: &LogicalClientState,
    ) -> Result<Self, AttemptFailure> {
        if !bootstrap.is_complete() {
            return Err(AttemptFailure::EncodeLogicalOpen);
        }
        Ok(Self {
            local_id: bootstrap.local_id,
            peer_id: Some(
                bootstrap
                    .peer_id
                    .ok_or(AttemptFailure::LogicalRouteMismatch)?,
            ),
            logi_conn_id: bootstrap.logi_conn_id,
            phase: MessageCenterRoutePhase::New,
            response_private_data_len: 0,
        })
    }

    pub(super) fn send_request(
        &mut self,
        session: &mut XiaomiKcpSession,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if self.phase != MessageCenterRoutePhase::New {
            return Err(AttemptFailure::UnexpectedLogicalFrame(
                LogiConnInnerType::Request as i32,
            ));
        }

        let request = request_inner_frame(linux_master_message_center_request());
        let peer_id = self.peer_id.ok_or(AttemptFailure::LogicalRouteMismatch)?;
        let outer = encode_protocol_miconnect_frame(
            self.local_id,
            peer_id,
            self.logi_conn_id,
            &request,
            Some(keys),
        )
        .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
            .map_err(|_| AttemptFailure::EncodeLogicalOpen)?;
        session
            .send_message(&packet)
            .map_err(|_| AttemptFailure::SendLogicalOpen)?;
        self.phase = MessageCenterRoutePhase::RequestSent;
        Ok(())
    }

    pub(super) fn matches_route(&self, logical: &LogiConnFrame) -> bool {
        use crate::continuity::netbus::routes::{matches_logical_route, LogicalRouteMatch};
        matches_logical_route(logical, self.local_id, self.peer_id, self.logi_conn_id, LogicalRouteMatch::MessageCenter)
    }

    pub(super) fn handle_logical(
        &mut self,
        logical: LogiConnFrame,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let incoming_peer_id =
            u8::try_from(logical.local_id).map_err(|_| AttemptFailure::LogicalRouteMismatch)?;
        if incoming_peer_id == 0
            || logical.logi_conn_id != self.logi_conn_id
            || logical.remote_id != u32::from(self.local_id)
        {
            return Err(AttemptFailure::LogicalRouteMismatch);
        }
        match self.peer_id {
            Some(peer_id) if peer_id != incoming_peer_id => {
                return Err(AttemptFailure::LogicalRouteMismatch)
            }
            None => self.peer_id = Some(incoming_peer_id),
            Some(_) => {}
        }

        let inner = decode_protocol_logical_frame(&logical, Some(keys))
            .map_err(|_| AttemptFailure::DecodeLogical)?;
        let raw_inner_type = inner.frame_type;
        let inner_type = LogiConnInnerType::try_from(raw_inner_type)
            .map_err(|_| AttemptFailure::UnexpectedLogicalFrame(raw_inner_type))?;
        match (self.phase, inner_type, inner.frame) {
            (
                MessageCenterRoutePhase::RequestSent,
                LogiConnInnerType::Response,
                Some(logi_conn_inner_frame::Frame::Response(response)),
            ) => {
                if response.status != 0 {
                    return Err(AttemptFailure::LogicalOpenRejected(response.status));
                }
                self.response_private_data_len = response.private_data.len();
                // 本地主控（local-master）请求省略私有数据并将 `further_confirm` 设为 `false`。
                // 小米请求方状态机在收到成功响应后直接进入已连接态，刻意不再发送 Ack。
                self.phase = MessageCenterRoutePhase::Connected;
                Ok(())
            }
            (
                _,
                LogiConnInnerType::Disconnect,
                Some(logi_conn_inner_frame::Frame::Disconnect(disconnect)),
            ) => Err(AttemptFailure::LogicalConnectionClosed(disconnect.status)),
            _ => Err(AttemptFailure::UnexpectedLogicalFrame(raw_inner_type)),
        }
    }

    pub(super) fn send_connected_module(
        &self,
        session: &mut XiaomiKcpSession,
        module: PayloadModule,
        body: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        if self.phase != MessageCenterRoutePhase::Connected {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        let peer_id = self
            .peer_id
            .ok_or(AttemptFailure::ApplicationRouteMismatch)?;
        let module_payload = encode_typed_module_payload(module, body)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        // 当前小米 MessageCenter 路由协商原生 `payload-v2`，其第二个前缀字节为 D2D 加密标记且必须为 `1`。
        let connected = encode_connected_module_payload_v2(peer_id, &module_payload, keys)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        session
            .send_message(&packet)
            .map_err(|_| AttemptFailure::SendApplicationPayload)
    }

    /// 发布业务已编码的 command-4 Topic 同步帧；不解释具体业务载荷。
    pub(super) fn send_topic_sync(
        &self,
        session: &mut XiaomiKcpSession,
        sync_frame: &[u8],
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        self.send_connected_module(session, PayloadModule::MessageCenter, sync_frame, keys)
    }

    pub(super) fn handle_connected_payload(
        &self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        bytes: &[u8],
        local_adv_key: &[u8; ADV_KEY_LEN],
        local_device_info: &TrustedDeviceInfoFrame,
        expected_clipboard_sha256: Option<&[u8; 32]>,
        post_auth: &mut PostAuthState,
        peer_display: &mut RealtimePeerDisplayInfo,
        authenticated_peer: Option<&crate::continuity::identity::x509::VerifiedXiaomiPeer>,
        keys: &DirectionalD2dKeys,
        bindings: &SessionBindings,
    ) -> Result<(), AttemptFailure> {
        if self.phase != MessageCenterRoutePhase::Connected {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        let (destination_local_id, plaintext) = match trans_data_type {
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => decode_connected_payload(bytes, keys),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => decode_connected_payload_v2(bytes, keys),
            _ => return Err(AttemptFailure::DecodeApplicationPayload),
        }
        .map_err(|_| AttemptFailure::DecodeApplicationPayload)?;
        if destination_local_id != self.local_id {
            return Err(AttemptFailure::ApplicationRouteMismatch);
        }
        let (module, body) = decode_typed_module_payload(&plaintext)
            .map_err(|_| AttemptFailure::DecodeApplicationPayload)?;
        match module {
            PayloadModule::Networking => {
                post_auth.networking_payloads_received =
                    post_auth.networking_payloads_received.saturating_add(1);
                if let Ok(exchange) = parse_device_info_exchange(body) {
                    if let Some(dir) = std::env::var_os("XIAOMI_PROBE_CAPTURE_DEVICE_INFO") {
                        let kind = match exchange {
                            DeviceInfoExchange::Request { .. } => "request",
                            DeviceInfoExchange::Reply { .. } => "reply",
                        };
                        let _ = std::fs::write(
                            std::path::Path::new(&dir)
                                .join(format!("phone_device_info_{kind}.bin")),
                            body,
                        );
                    }
                    match exchange {
                        DeviceInfoExchange::Request { device } => {
                            peer_display.update_from_trusted(&device);
                            bindings.events.emit_xiaomi_service_device_metadata(
                                &device.device_id,
                                &device,
                            );
                            post_auth.remote_device_info_received = true;
                            if let Ok(advertised_key) =
                                <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice())
                            {
                                post_auth.remote_adv_key.get_or_insert(advertised_key);
                                post_auth
                                    .remote_adv_key_received_at
                                    .get_or_insert_with(Instant::now);
                            }
                            let reply = build_device_info_reply(0, Some(local_device_info.clone()))
                                .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                            self.send_connected_module(
                                session,
                                PayloadModule::Networking,
                                &reply,
                                keys,
                            )?;
                            post_auth.local_device_info_replied = true;
                        }
                        DeviceInfoExchange::Reply { result, device } => {
                            if result != 0 {
                                return Err(AttemptFailure::DeviceInfoRejected(result));
                            }
                            post_auth.device_info_reply_result = Some(result);
                            if let Some(device) = device {
                                peer_display.update_from_trusted(&device);
                                bindings.events.emit_xiaomi_service_device_metadata(
                                    &device.device_id,
                                    &device,
                                );
                                post_auth.remote_device_info_received = true;
                                if let Ok(advertised_key) =
                                    <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice())
                                {
                                    post_auth.remote_adv_key.get_or_insert(advertised_key);
                                    post_auth
                                        .remote_adv_key_received_at
                                        .get_or_insert_with(Instant::now);
                                }
                            }
                        }
                    }
                } else {
                    match parse_adv_key_exchange(body) {
                        Ok(AdvKeyExchange::Request) => {
                            let reply = build_adv_key_reply(0, Some(local_adv_key))
                                .map_err(|_| AttemptFailure::SendApplicationPayload)?;
                            self.send_connected_module(
                                session,
                                PayloadModule::Networking,
                                &reply,
                                keys,
                            )?;
                            post_auth.local_adv_key_sent = true;
                        }
                        Ok(AdvKeyExchange::Reply { advertised_key }) => {
                            post_auth.remote_adv_key = Some(advertised_key);
                            post_auth
                                .remote_adv_key_received_at
                                .get_or_insert_with(Instant::now);
                        }
                        Ok(AdvKeyExchange::ReplyError { result }) => {
                            return Err(AttemptFailure::AdvKeyRejected(result));
                        }
                        Err(_) => {
                            if let Ok(change) =
                                crate::continuity::wire::sync_frame::parse_change_notify(body)
                            {
                                match change {
                                    crate::continuity::wire::sync_frame::ParsedChangeNotification::ScreenState { state } => {
                                        tracing::info!(screen_state = state, "Peer screen state updated via ChangeNotify");
                                        if let Some(device_id) = peer_display.device_id.as_deref() {
                                            bindings.events.emit_xiaomi_service_screen_state(device_id, state);
                                        }
                                    }
                                    crate::continuity::wire::sync_frame::ParsedChangeNotification::DeviceInfo(device) => {
                                        peer_display.update_from_trusted(&device);
                                        bindings.events.emit_xiaomi_service_device_metadata(
                                            &device.device_id,
                                            &device,
                                        );
                                        post_auth.remote_device_info_received = true;
                                        if let Ok(advertised_key) =
                                            <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice())
                                        {
                                            post_auth.remote_adv_key.get_or_insert(advertised_key);
                                            post_auth
                                                .remote_adv_key_received_at
                                                .get_or_insert_with(Instant::now);
                                        }
                                    }
                                    _ => {}
                                }
                            } else {
                                tracing::info!(
                                    len = body.len(),
                                    hex = %hex::encode(body),
                                    "Outbound MessageCenter received other Networking payload"
                                );
                                post_auth.other_networking_payloads_received = post_auth
                                    .other_networking_payloads_received
                                    .saturating_add(1);
                            }
                        }
                    }
                }
            }
            PayloadModule::MessageCenter => {
                post_auth.message_center_payloads_received =
                    post_auth.message_center_payloads_received.saturating_add(1);
                if let Some(capture) = post_auth.realtime_capture {
                    capture.capture_bytes("message_center_body", body);
                }
                use interconnect_core::sdk::{AuthenticatedTrust, ChannelDirection, MediumKind, TopicRouteContext};
                use interconnect_core::sdk::topic::{decode_compatible_topic_sync_records, TopicRecord};
                let peer = authenticated_peer.and_then(|peer| crate::continuity::netbus::peer::PeerIdentity::from_authenticated(
                    peer_display.device_id.as_deref(), &peer.subject.did, session.peer_addr().ok(),
                ));
                let Some(peer) = peer else { return Ok(()); };
                let route = TopicRouteContext { peer, medium: MediumKind::Wlan, direction: ChannelDirection::Outbound,
                    trust: AuthenticatedTrust::SameAccount, channel_id: self.logi_conn_id };
                let active = || self.is_connected() && bindings.sessions.is_active() && bindings.p2p.stop.check().is_ok();
                // 已认证静态主题交给注册 Handler，旧物理循环只消费内联或反向拉取动作。
                match bindings.clipboard.dispatch_topic(&bindings.topics, &route, body, &active) {
                    Ok(Some(action)) => {
                        post_auth.clipboard_messages_received = post_auth.clipboard_messages_received.saturating_add(1);
                        match action {
                            ClipboardTopicAction::InlineText { sequence_id, text } => {
                                tracing::info!(
                                    bytes = text.len(), sequence_id,
                                    "MessageCenter 收到剪贴板内联文本"
                                );
                                post_auth.clipboard_text_messages_received =
                                    post_auth.clipboard_text_messages_received.saturating_add(1);
                                if expected_clipboard_sha256.is_some_and(|expected| sha256_bytes(text.as_bytes()) == *expected) {
                                    post_auth.clipboard_expected_match = true;
                                }
                                while post_auth.received_clipboard_texts.len() >= MAX_BUFFERED_REMOTE_CLIPBOARDS {
                                    post_auth.received_clipboard_texts.pop_front();
                                }
                                post_auth.received_clipboard_texts.push_back(text);
                            }
                            ClipboardTopicAction::Fetch(target) => {
                                // 反向数据通道由主循环按已认证公告打开，不能阻塞当前包解码。
                                post_auth.received_clipboard_fetches.retain(|pending| pending.sequence_id() != target.sequence_id());
                                while post_auth.received_clipboard_fetches.len() >= MAX_BUFFERED_REMOTE_CLIPBOARDS {
                                    post_auth.received_clipboard_fetches.pop_front();
                                }
                                post_auth.received_clipboard_fetches.push_back(target);
                            }
                            ClipboardTopicAction::Unsupported { diagnostic } => {
                                bindings.events.emit_xiaomi_service_diagnostic(diagnostic);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(%error, "MessageCenter 非剪贴板业务出版载荷");
                    }
                }
                // 一个同步帧可以同时携带剪贴板和命名主题；命名主题不依赖剪贴板解析结果。
                if let Ok(records) = decode_compatible_topic_sync_records(body) {
                    let dst_ids = vec![route.peer.short_id.to_string()];
                    for record in records {
                        if let TopicRecord::Dynamic(record) = record {
                            match bindings.dispatch_named_topic(&route, record, active) {
                                Ok(replies) => for reply in replies {
                                    if let Ok(sync_out) = reply.encode_sync(&local_device_info.device_id, &dst_ids) {
                                        let _ = self.send_connected_module(session, PayloadModule::MessageCenter, &sync_out, keys);
                                    }
                                },
                                Err(error) => tracing::debug!(%error, "MessageCenter 命名主题未处理"),
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn request_sent(&self) -> bool {
        self.phase != MessageCenterRoutePhase::New
    }

    pub(super) fn is_connected(&self) -> bool {
        self.phase == MessageCenterRoutePhase::Connected
    }
}

