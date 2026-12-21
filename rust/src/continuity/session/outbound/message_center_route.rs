#![allow(unused_imports)]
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
        logical.logi_conn_id == self.logi_conn_id
            && logical.remote_id == u32::from(self.local_id)
            && self
                .peer_id
                .is_none_or(|peer_id| logical.local_id == u32::from(peer_id))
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
                // The local-master request omits private data and sets
                // `further_confirm = false`.
                // Xiaomi's requester state machine moves directly to connected
                // after a successful response and intentionally sends no Ack.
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
        // Current Xiaomi MessageCenter routes negotiate native `payload-v2`.
        // Its second prefix byte is the D2D-encryption marker and must be `1`.
        let connected = encode_connected_module_payload_v2(peer_id, &module_payload, keys)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        let packet = encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        session
            .send_message(&packet)
            .map_err(|_| AttemptFailure::SendApplicationPayload)
    }

    pub(super) fn send_clipboard_text(
        &self,
        session: &mut XiaomiKcpSession,
        text: &str,
        message_sequence: u8,
        topic_sequence: u8,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let payload = TopicMessage::new_text(message_sequence, text)
            .to_message_data()
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, &payload)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        self.send_connected_module(session, PayloadModule::MessageCenter, &sync_frame, keys)
    }

    pub(super) fn send_clipboard_topic_message(
        &self,
        session: &mut XiaomiKcpSession,
        topic_sequence: u8,
        topic_message: &TopicMessage,
        keys: &DirectionalD2dKeys,
    ) -> Result<(), AttemptFailure> {
        let payload = topic_message
            .to_message_data()
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, &payload)
            .map_err(|_| AttemptFailure::SendApplicationPayload)?;
        self.send_connected_module(session, PayloadModule::MessageCenter, &sync_frame, keys)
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
        keys: &DirectionalD2dKeys,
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
                            crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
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
                                crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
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
                                if let crate::continuity::wire::sync_frame::ParsedChangeNotification::DeviceInfo(device) = change {
                                    peer_display.update_from_trusted(&device);
                                    crate::continuity::session::ipc_bus::emit_xiaomi_service_device_metadata(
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
                // A MessageCenter route also carries unrelated static topics.
                // Treat only a strict command-4/topic-2 frame as universal
                // clipboard, and never log the recovered clipboard bytes.
                if let Ok(publication) = parse_universal_clipboard_sync_frame(body) {
                    post_auth.clipboard_messages_received =
                        post_auth.clipboard_messages_received.saturating_add(1);
                    if let Ok(message) = TopicMessage::from_message_data(&publication.payload) {
                        if let Some(text) = message.get_text() {
                            post_auth.clipboard_text_messages_received =
                                post_auth.clipboard_text_messages_received.saturating_add(1);
                            if expected_clipboard_sha256
                                .is_some_and(|expected| sha256_bytes(text.as_bytes()) == *expected)
                            {
                                post_auth.clipboard_expected_match = true;
                            }
                            while post_auth.received_clipboard_texts.len()
                                >= MAX_BUFFERED_REMOTE_CLIPBOARDS
                            {
                                post_auth.received_clipboard_texts.pop_front();
                            }
                            post_auth
                                .received_clipboard_texts
                                .push_back(text.to_owned());
                        } else if let Some((item_id, mime_code)) =
                            message.needs_remote_text_fetch_item()
                        {
                            let target = ClipboardFetchTarget::Text {
                                sequence_id: message.base.sequence_id,
                                item_id: item_id as i32,
                                mime_code,
                            };
                            post_auth
                                .received_clipboard_fetches
                                .retain(|pending| pending.sequence_id() != target.sequence_id());
                            while post_auth.received_clipboard_fetches.len()
                                >= MAX_BUFFERED_REMOTE_CLIPBOARDS
                            {
                                post_auth.received_clipboard_fetches.pop_front();
                            }
                            post_auth.received_clipboard_fetches.push_back(target);
                        } else if let Some(file) = message.get_file() {
                            // MessageCenter contains metadata only. Queue the
                            // authenticated announcement so the main session
                            // loop can open a reverse Channel SDK route without
                            // blocking this packet decoder.
                            let target = ClipboardFetchTarget::File(file);
                            post_auth
                                .received_clipboard_fetches
                                .retain(|pending| pending.sequence_id() != target.sequence_id());
                            while post_auth.received_clipboard_fetches.len()
                                >= MAX_BUFFERED_REMOTE_CLIPBOARDS
                            {
                                post_auth.received_clipboard_fetches.pop_front();
                            }
                            post_auth.received_clipboard_fetches.push_back(target);
                        } else {
                            // Keep unsupported image/pseudo-MIME publications
                            // observable without exposing their payload. In
                            // particular, 0xEE is Xiaomi's Bitmap entry and
                            // is intentionally not treated as an ordinary
                            // filename-bearing file until its advanced-channel
                            // semantics are confirmed.
                            let diagnostic = if message.base.mime_codes.contains(&MimeCode::Bitmap)
                            {
                                "clipboard_bitmap_unsupported"
                            } else {
                                "clipboard_mime_unsupported"
                            };
                            emit_xiaomi_service_diagnostic(diagnostic);
                        }
                    }
                } else if let Ok(topic_data) =
                    crate::continuity::wire::sync_frame::parse_message_center_sync(body)
                {
                    tracing::info!(
                        topic_len = topic_data.len(),
                        topic_hex = %hex::encode(&topic_data),
                        "Received non-clipboard MessageCenter sync frame"
                    );
                    if let Ok(records) =
                        crate::services::clipboard::message_center::decode_topic_records(
                            &topic_data,
                        )
                    {
                        let peer_key = peer_display
                            .device_name
                            .as_deref()
                            .unwrap_or("xiaomi-peer");
                        let dst_ids: Vec<String> = peer_display
                            .device_id
                            .iter()
                            .cloned()
                            .collect();
                        for rec in records {
                            if let crate::services::clipboard::message_center::TopicRecord::Dynamic(dyn_rec) = rec {
                                tracing::info!(
                                    topic = %dyn_rec.topic_name,
                                    seq = dyn_rec.sequence,
                                    utf8 = %String::from_utf8_lossy(&dyn_rec.extend_data),
                                    "Received dynamic MessageCenter topic record"
                                );
                                for reply in crate::runtime::plugins::dispatch_plugin_payload(
                                    &dyn_rec.topic_name,
                                    peer_key,
                                    &dyn_rec.extend_data,
                                ) {
                                    let out_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                        sequence: dyn_rec.sequence.wrapping_add(1) & 0x0f,
                                        topic_name: dyn_rec.topic_name.clone(),
                                        extend_data: reply,
                                    };
                                    if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                        &out_rec,
                                        &local_device_info.device_id,
                                        &dst_ids,
                                    ) {
                                        if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                            let _ = self.send_connected_module(
                                                session,
                                                PayloadModule::MessageCenter,
                                                &sync_out,
                                                keys,
                                            );
                                        }
                                    }
                                }
                                if dyn_rec.topic_name == crate::services::notify_trans::TOPIC {
                                    if let Ok(entity) = crate::services::notify_trans::MessageEntity::decode(&dyn_rec.extend_data) {
                                        if entity.class_name == crate::services::notify_trans::constants::CLASS_KEY_CALLBACK {
                                            if let Some(sub_pkt) = crate::services::notify_trans::NotifyTransService::build_client_init_packets().into_iter().nth(1) {
                                                let sub_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                                    sequence: dyn_rec.sequence.wrapping_add(2) & 0x0f,
                                                    topic_name: crate::services::notify_trans::TOPIC.to_string(),
                                                    extend_data: sub_pkt,
                                                };
                                                if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                                    &sub_rec,
                                                    &local_device_info.device_id,
                                                    &dst_ids,
                                                ) {
                                                    if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                                        let _ = self.send_connected_module(
                                                            session,
                                                            PayloadModule::MessageCenter,
                                                            &sync_out,
                                                            keys,
                                                        );
                                                    }
                                                }
                                            }
                                        } else if entity.class_name == crate::services::notify_trans::constants::CLASS_SUB_CALLBACK {
                                            let code = entity.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
                                            if code == -2 {
                                                if post_auth.notify_sub_retries_left > 0 {
                                                    post_auth.notify_sub_retry_at = Some(Instant::now() + Duration::from_secs(3));
                                                    tracing::info!(
                                                        retries_left = post_auth.notify_sub_retries_left,
                                                        "Phone returned code=-2 (waiting for notification permission dialog on phone); scheduling retry in 3s"
                                                    );
                                                }
                                            } else if code == 1 {
                                                if let Some(first_dst) = dst_ids.first() {
                                                    crate::services::notify_trans::NotifyTransService::mark_device_type_migrated(first_dst);
                                                }
                                                post_auth.notify_sub_retry_at = None;
                                                post_auth.notify_sub_retries_left = 0;
                                                tracing::info!("Phone NotificationTrans subscription succeeded (code=1)!");
                                                let query_rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                                                    sequence: dyn_rec.sequence.wrapping_add(1) & 0x0f,
                                                    topic_name: crate::services::notify_trans::TOPIC.to_string(),
                                                    extend_data: crate::services::notify_trans::NotifyTransService::build_client_query_packet(),
                                                };
                                                if let Ok(encoded_topic) = crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                                                    &query_rec,
                                                    &local_device_info.device_id,
                                                    &dst_ids,
                                                ) {
                                                    if let Ok(sync_out) = crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic) {
                                                        let _ = self.send_connected_module(
                                                            session,
                                                            PayloadModule::MessageCenter,
                                                            &sync_out,
                                                            keys,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    tracing::info!(
                        body_len = body.len(),
                        body_hex = %hex::encode(body),
                        "Received unrecognized MessageCenter payload"
                    );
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

