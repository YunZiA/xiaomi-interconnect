use super::*;

/// Client-side half of Xiaomi's Channel SDK peer-port negotiation. It is used
/// when the phone publishes an image/file and Linux must fetch the bytes from
/// the phone instead of serving bytes to it.
#[derive(Debug, Clone)]
pub struct UniversalClipboardChannelClient {
    pub(crate) client_channel_id: u32,
    pub(crate) transport_key: [u8; 32],
    pub(crate) user_security_key: [u8; 32],
}

/// Fully authenticated file returned by the source device's dedicated
/// universal-clipboard socket.
pub struct ReceivedClipboardFile {
    pub file_name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// Convert a private file-fetch error chain into a closed, data-free
/// diagnostic. The helper process must never put paths, MIME values, packet
/// bytes, or other clipboard data on the service pipe.
pub fn clipboard_file_receive_diagnostic_code(error: &anyhow::Error) -> &'static str {
    let chain = format!("{error:#}");
    if chain.contains("persist received Xiaomi clipboard file") {
        "clipboard_file_persist_failed"
    } else if chain.contains("file_channel_file_info") {
        "clipboard_file_info_failed"
    } else if chain.contains("file_channel_file_metadata") {
        "clipboard_file_metadata_failed"
    } else if chain.contains("file_channel_file_stream") {
        "clipboard_file_stream_failed"
    } else if chain.contains("file_channel_") {
        "clipboard_file_channel_failed"
    } else {
        "clipboard_file_receive_failed"
    }
}

/// Commits a received remote file under the helper's private data directory.
/// The returned path is safe to pass through the bounded service event API.
pub fn persist_received_clipboard_file(
    data_dir: &Path,
    received: ReceivedClipboardFile,
) -> anyhow::Result<(PathBuf, String, String)> {
    if received.data.is_empty() || received.data.len() > MAX_CHANNEL_FILE_LEN {
        bail!("received Xiaomi clipboard file size is invalid");
    }
    let source_name = Path::new(&received.file_name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("xiaomi-clipboard-file");
    let mut safe_name = source_name
        .chars()
        .filter(|character| !character.is_control())
        .map(|character| {
            if matches!(character, '/' | '\\') {
                '_'
            } else {
                character
            }
        })
        .take(160)
        .collect::<String>();
    safe_name = safe_name.trim().to_owned();
    if safe_name.is_empty() {
        safe_name = "xiaomi-clipboard-file".to_owned();
    }

    let directory = data_dir.join("xiaomi-inbound");
    std::fs::create_dir_all(&directory).context("create Xiaomi inbound file directory")?;
    #[cfg(unix)]
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .context("protect Xiaomi inbound file directory")?;
    let mut random = [0_u8; 4];
    rand::rng().fill_bytes(&mut random);
    let path = directory.join(format!(
        "{}-{}-{safe_name}",
        chrono::Utc::now().timestamp_millis(),
        hex::encode(random),
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&path)
        .context("create received Xiaomi clipboard file")?;
    if let Err(error) = file.write_all(&received.data).and_then(|()| file.flush()) {
        let _ = std::fs::remove_file(&path);
        return Err(error).context("persist received Xiaomi clipboard file");
    }
    Ok((path, safe_name, received.mime_type))
}

impl UniversalClipboardChannelClient {
    pub fn new() -> Self {
        let mut random = [0_u8; 68];
        rand::rng().fill_bytes(&mut random);
        Self {
            client_channel_id: (u32::from_le_bytes(
                random[..4].try_into().expect("four random bytes"),
            ) & 0x7fff_ffff)
                .max(1),
            transport_key: random[4..36].try_into().expect("32-byte transport key"),
            user_security_key: random[36..].try_into().expect("32-byte user security key"),
        }
    }

    /// Private data placed in the authenticated logical Request. The phone
    /// responds with a ChannelProtocol type-3 payload containing its UDP port.
    pub fn connection_private_data(&self) -> Vec<u8> {
        self.connection_private_data_for_app("com.milink.service")
    }

    pub fn connection_private_data_for_app(&self, app_id: &str) -> Vec<u8> {
        self.connection_private_data_with_proxy_type(app_id, 2)
    }

    pub fn ble_connection_private_data_for_app(&self, app_id: &str) -> Vec<u8> {
        self.connection_private_data_with_proxy_type(app_id, 2)
    }

    fn connection_private_data_with_proxy_type(&self, app_id_or_svc: &str, proxy_conn_type: u32) -> Vec<u8> {
        let app_id = app_id_or_svc.split(':').next().unwrap_or(app_id_or_svc);
        let is_pc_platform_required = app_id == "com.miui.mishare.connectivity"
            || app_id_or_svc.contains("DistributedFile");
        let request = RequestOfPeerPort {
            client_channel_id: self.client_channel_id,
            field2_unknown: 0,
            field3_unknown: 0,
            trans_key: self.transport_key.to_vec(),
            user_security_key: self.user_security_key.to_vec(),
        };
        let proxy_request = RequestOfCreateProxyChannel {
            client_channel_id: self.client_channel_id,
            proxy_conn_type,
            status: 0,
            user_security_key: self.user_security_key.to_vec(),
        };
        ChannelUserInfo {
            platform_type: if is_pc_platform_required { 2 } else { 1 },
            app_id: app_id.to_string(),
            app_signature: "C9:00:9D:01:EB:F9:F5:D0:30:2B:C7:1B:2F:E9:AA:9A:47:A4:32:BB:A1:73:08:A3:11:1B:75:D7:B2:14:90:25".to_string(),
            sys_data_rtm: vec![0x08, 0x01],
            system_data: vec![
                0x01, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x15, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x04, 0x00, 0x00, 0xff, 0x00, 0x00, 0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                0x01,
            ],
            ver: 1,
            peer_port_request: request.encode_to_vec(),
            proxy_channel_request: proxy_request.encode_to_vec(),
        }
        .encode_to_vec()
    }

    /// Builds `ChannelProtocol` type 2 (`RequestOfPeerPort`) for non-quick-connect socket channels.
    pub fn peer_port_request_protocol(&self) -> anyhow::Result<Vec<u8>> {
        let request = RequestOfPeerPort {
            client_channel_id: self.client_channel_id,
            field2_unknown: 0,
            field3_unknown: 0,
            trans_key: self.transport_key.to_vec(),
            user_security_key: self.user_security_key.to_vec(),
        };
        encode_channel_protocol(
            CHANNEL_PROTOCOL_REQUEST_PEER_PORT,
            0,
            &request.encode_to_vec(),
        )
    }

    pub fn user_security_key(&self) -> [u8; 32] {
        self.user_security_key
    }

    pub fn transport_key(&self) -> [u8; 32] {
        self.transport_key
    }

    /// Opens the phone-hosted KCP channel and retrieves one advertised item.
    /// `open_payload` is the authenticated raw logical payload sent after the
    /// Request/Response/ResponseAck handshake.
    /// Opens the phone-hosted KCP channel and retrieves all files declared in `ResponseFileInfo`.
        /// Opens the phone-hosted KCP channel and retrieves all files declared in `ResponseFileInfo`.
    pub fn fetch_all_files(
        &self,
        peer_ip: IpAddr,
        open_payload: &[u8],
        sequence_id: u8,
        advertised_file_name: &str,
        advertised_mime: &str,
    ) -> anyhow::Result<Vec<ReceivedClipboardFile>> {
        let endpoint = self.parse_open_response(peer_ip, open_payload)?;
        let mut session = XiaomiKcpSession::connect(endpoint.address)?;
        session.send_message(&build_negotiation_request(endpoint.channel_id))?;
        let negotiation = session.receive_message(NEGOTIATION_TIMEOUT)?;
        parse_negotiation_response(&negotiation, endpoint.channel_id)?;

        let info_request = ChannelMessage {
            message_type: MessageType::RequestFileInfo as i32,
            body: Some(channel_message::Body::RequestFileInfo(RequestFileInfo {
                sequence_id: i32::from(sequence_id),
            })),
        };
        send_channel_message(&mut session, &self.transport_key, &info_request)?;
        let info_response = receive_channel_message(&mut session, &self.transport_key)?;
        let file_info = match (info_response.message_type, info_response.body) {
            (value, Some(channel_message::Body::ResponseFileInfo(response)))
                if value == MessageType::ResponseFileInfo as i32
                    && response.sequence_id == i32::from(sequence_id) =>
            {
                response
            }
            _ => bail!("received invalid Xiaomi clipboard file-info response"),
        };
        if file_info.response_status != 0 {
            return Ok(Vec::new());
        }

        let mut received_files = Vec::new();
        let item_ids: Vec<i32> = if file_info.file_info_map.is_empty() {
            vec![0]
        } else {
            let mut ids: Vec<i32> = file_info.file_info_map.keys().copied().collect();
            ids.sort();
            ids
        };

        for item_id in item_ids {
            let content_request = ChannelMessage {
                message_type: MessageType::RequestFileContent as i32,
                body: Some(channel_message::Body::RequestFileContent(
                    RequestFileContent {
                        sequence_id: i32::from(sequence_id),
                        item_id,
                    },
                )),
            };
            if send_channel_message(&mut session, &self.transport_key, &content_request).is_err() {
                continue;
            }
            let metadata_packet = match receive_encrypted_business_packet(
                &mut session,
                &self.transport_key,
                BUSINESS_PACKET_TIMEOUT,
            ) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if let Ok(payload) = unwrap_packet_bytes(&metadata_packet) {
                if let Ok(ChannelMessage {
                    message_type,
                    body: Some(channel_message::Body::ResponseFileContent(resp)),
                }) = ChannelMessage::decode(payload)
                {
                    if message_type == MessageType::ResponseFileContent as i32
                        && resp.response_status != 0
                    {
                        continue;
                    }
                }
            }
            let metadata = match parse_packet_file_metadata(&metadata_packet) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if send_encrypted_packet(
                &mut session,
                &self.transport_key,
                &wrap_file_stream_state(metadata.packet_id, 2, 0xffff),
            ).is_err() {
                continue;
            }
            let data = match receive_file_stream(
                &mut session,
                &self.transport_key,
                metadata.packet_id,
                metadata.content_len,
            ) {
                Ok(d) => d,
                Err(_) => continue,
            };

            let default_name = if item_id == 0 {
                advertised_file_name.to_owned()
            } else {
                format!("clipboard-item-{sequence_id}-{item_id}")
            };
            let mime_type = if !metadata.content_type.is_empty() {
                metadata.content_type.clone()
            } else {
                advertised_mime.to_owned()
            };
            let file_name = file_info
                .file_info_map
                .get(&item_id)
                .map(|item| item.file_names.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or(default_name);
            received_files.push(ReceivedClipboardFile {
                file_name,
                mime_type,
                data,
            });
        }

        if received_files.is_empty() {
            bail!("failed to receive any Xiaomi clipboard files");
        }
        Ok(received_files)
    }

    pub fn fetch_text_item(
        &self,
        peer_ip: IpAddr,
        open_payload: &[u8],
        sequence_id: u8,
        item_id: i32,
        mime_code: MimeCode,
    ) -> anyhow::Result<String> {
        let endpoint = self
            .parse_open_response(peer_ip, open_payload)
            .context("text_channel_open_response")?;
        let mut session =
            XiaomiKcpSession::connect(endpoint.address).context("text_channel_connect")?;
        session
            .send_message(&build_negotiation_request(endpoint.channel_id))
            .context("text_channel_negotiation_send")?;
        let negotiation = session
            .receive_message(NEGOTIATION_TIMEOUT)
            .context("text_channel_negotiation_receive")?;
        parse_negotiation_response(&negotiation, endpoint.channel_id)
            .context("text_channel_negotiation_parse")?;
        self.fetch_text_item_from_session(&mut session, sequence_id, item_id, mime_code)
    }

    pub fn fetch_text_item_from_session(
        &self,
        session: &mut XiaomiKcpSession,
        sequence_id: u8,
        item_id: i32,
        mime_code: MimeCode,
    ) -> anyhow::Result<String> {
        if mime_code == MimeCode::TextAndHtml {
            if let Ok(text) =
                self.request_single_text_item(session, sequence_id, item_id, MimeCode::Text)
            {
                return Ok(text);
            }
            return self.request_single_text_item(session, sequence_id, item_id, MimeCode::Html);
        }
        self.request_single_text_item(session, sequence_id, item_id, mime_code)
    }

    pub fn request_single_text_item(
        &self,
        session: &mut XiaomiKcpSession,
        sequence_id: u8,
        item_id: i32,
        mime_code: MimeCode,
    ) -> anyhow::Result<String> {
        let wire_mime_code = if mime_code == MimeCode::TextAndHtml {
            MimeCode::Text
        } else {
            mime_code
        };
        let request = ChannelMessage {
            message_type: MessageType::RequestTextContent as i32,
            body: Some(channel_message::Body::RequestTextContent(
                RequestTextContent {
                    sequence_id: i32::from(sequence_id),
                    item_id,
                    mime_type: i32::from(wire_mime_code as u8),
                },
            )),
        };
        send_channel_message(session, &self.transport_key, &request)
            .context("text_channel_request_send")?;
        let reply = receive_channel_message(session, &self.transport_key)
            .context("text_channel_response_receive")?;
        match (reply.message_type, reply.body) {
            (value, Some(channel_message::Body::ResponseTextContent(response)))
                if value == MessageType::ResponseTextContent as i32
                    && response.sequence_id == i32::from(sequence_id)
                    && response.item_id == item_id
                    && response.response_status == 0
                    && !response.text_content.is_empty() =>
            {
                if wire_mime_code == MimeCode::Html {
                    Ok(strip_windows_cf_html_header(&response.text_content))
                } else {
                    Ok(response.text_content)
                }
            }
            _ => bail!("phone rejected Xiaomi clipboard text-content request"),
        }
    }

    pub(crate) fn parse_open_response(
        &self,
        peer_ip: IpAddr,
        bytes: &[u8],
    ) -> anyhow::Result<ChannelSocketEndpoint> {
        let frame = decode_channel_protocol(bytes)?;
        if frame.protocol_type != CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
            bail!("unexpected Xiaomi Channel peer-port response type");
        }
        let response = ResponseOfPeerPort::decode(frame.payload)
            .context("decode Xiaomi Channel peer-port response")?;
        if response.client_channel_id != self.client_channel_id
            || response.server_channel_id == 0
            || response.port == 0
            || response.port > u32::from(u16::MAX)
            || response.sdk_socket != 1
            || response.status != 0
            || response.user_security_key.len() != 32
        {
            bail!("invalid Xiaomi Channel peer-port response");
        }
        Ok(ChannelSocketEndpoint {
            address: SocketAddr::new(peer_ip, response.port as u16),
            channel_id: response.server_channel_id,
        })
    }
}

impl Default for UniversalClipboardChannelClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Encodes a canonical `RequestThumbnailInfo` channel message into bytes.
pub fn encode_request_thumbnail_info(timestamp: u64) -> Vec<u8> {
    ChannelMessage {
        message_type: MessageType::RequestThumbnailInfo as i32,
        body: Some(channel_message::Body::RequestThumbnailInfo(
            RequestThumbnailInfo { timestamp },
        )),
    }
    .encode_to_vec()
}

/// Encodes a canonical `RequestTextContent` channel message into bytes.
pub fn encode_request_text_content(sequence_id: i32, item_id: i32, mime_type: i32) -> Vec<u8> {
    ChannelMessage {
        message_type: MessageType::RequestTextContent as i32,
        body: Some(channel_message::Body::RequestTextContent(
            RequestTextContent {
                sequence_id,
                item_id,
                mime_type,
            },
        )),
    }
    .encode_to_vec()
}

/// Unwraps Xiaomi Channel business packet envelope to retrieve payload.
pub fn unwrap_channel_packet(bytes: &[u8]) -> anyhow::Result<&[u8]> {
    unwrap_packet_bytes(bytes)
}

/// Decodes a channel message from bytes (handling both raw ChannelMessage and packet envelope)
/// and extracts text content from `ResponseThumbnailInfo` or `ResponseTextContent`.
pub fn decode_clipboard_response_text(bytes: &[u8]) -> anyhow::Result<Option<String>> {
    decode_clipboard_response_text_internal(bytes, false)
}

/// Decodes a channel message and extracts only complete text content (ignoring truncated thumbnail previews).
pub fn decode_clipboard_response_full_text(bytes: &[u8]) -> anyhow::Result<Option<String>> {
    decode_clipboard_response_text_internal(bytes, true)
}

/// Extracts the phone's response status so callers can distinguish an empty
/// clipboard (`INFO_NOT_EXIST`) from a protocol/transport failure.
pub fn decode_clipboard_response_status(bytes: &[u8]) -> Option<i32> {
    let payload = unwrap_packet_bytes(bytes).unwrap_or(bytes);
    let message = ChannelMessage::decode(payload).ok()?;
    match message.body? {
        channel_message::Body::ResponseThumbnailInfo(response) => Some(response.response_status),
        channel_message::Body::ResponseTextContent(response) => Some(response.response_status),
        channel_message::Body::ResponseFileInfo(response) => Some(response.response_status),
        channel_message::Body::ResponseFileContent(response) => Some(response.response_status),
        _ => None,
    }
}

/// Parameters for fetching an incomplete text item advertised in a
/// `ResponseThumbnailInfo`. Xiaomi's own client requests the full item with
/// the detail's sequence id, the item index, and that item's MIME code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardTextRequest {
    pub sequence_id: i32,
    pub item_id: i32,
    pub mime_type: i32,
}

pub fn decode_clipboard_thumbnail_text_request(bytes: &[u8]) -> Option<ClipboardTextRequest> {
    let payload = unwrap_packet_bytes(bytes).unwrap_or(bytes);
    let message = ChannelMessage::decode(payload).ok()?;
    if message.message_type != MessageType::ResponseThumbnailInfo as i32 {
        return None;
    }
    let response = match message.body? {
        channel_message::Body::ResponseThumbnailInfo(response) => response,
        _ => return None,
    };
    if response.response_status != 0 {
        return None;
    }
    let text_and_html_code = i32::from(MimeCode::TextAndHtml.as_u8());
    for detail in &response.detail_data {
        for (item_id, thumb) in detail.thumbnail_data.iter().enumerate() {
            if (thumb.mime_type == TEXT_MIME_CODE
                || thumb.mime_type == HTML_MIME_CODE
                || thumb.mime_type == text_and_html_code
                || thumb.mime_type == 0)
                && !thumb.is_complete_data
            {
                let mime_type = if thumb.mime_type == text_and_html_code || thumb.mime_type == 0 {
                    TEXT_MIME_CODE
                } else {
                    thumb.mime_type
                };
                return Some(ClipboardTextRequest {
                    sequence_id: detail.sequence_id,
                    item_id: item_id as i32,
                    mime_type,
                });
            }
        }
    }
    None
}

pub(crate) fn decode_clipboard_response_text_internal(
    bytes: &[u8],
    require_complete: bool,
) -> anyhow::Result<Option<String>> {
    let payload = if let Ok(unwrapped) = unwrap_packet_bytes(bytes) {
        unwrapped
    } else {
        bytes
    };

    let message = ChannelMessage::decode(payload)
        .context("decode Xiaomi universalClipboard channel response")?;

    match (message.message_type, message.body) {
        (value, Some(channel_message::Body::ResponseThumbnailInfo(response)))
            if value == MessageType::ResponseThumbnailInfo as i32 =>
        {
            if response.response_status != 0 {
                return Ok(None);
            }
            let text_and_html_code = i32::from(MimeCode::TextAndHtml.as_u8());
            for (detail_idx, detail) in response.detail_data.into_iter().enumerate() {
                for thumb in detail.thumbnail_data {
                    if thumb.mime_type == TEXT_MIME_CODE
                        || thumb.mime_type == HTML_MIME_CODE
                        || thumb.mime_type == text_and_html_code
                        || thumb.mime_type == 0
                    {
                        if require_complete && !thumb.is_complete_data && detail_idx == 0 {
                            // The newest clipboard entry is truncated; return None so the
                            // caller sends RequestTextContent for it instead of falling
                            // back to an older complete entry in the 10-minute history.
                            return Ok(None);
                        }
                        if (!require_complete || thumb.is_complete_data)
                            && !thumb.transfer_data.is_empty()
                        {
                            if let Ok(text) = String::from_utf8(thumb.transfer_data.clone()) {
                                return Ok(Some(text));
                            }
                        }
                    }
                }
            }
            Ok(None)
        }
        (value, Some(channel_message::Body::ResponseTextContent(response)))
            if value == MessageType::ResponseTextContent as i32 =>
        {
            if response.response_status == 0 && !response.text_content.is_empty() {
                let text = if response.mime_type == HTML_MIME_CODE {
                    strip_windows_cf_html_header(&response.text_content)
                } else {
                    response.text_content
                };
                Ok(Some(text))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Strips any Windows `CF_HTML` header prefix before `"<html"`, matching
/// `SingleTextRequest.formatHtmlFromWindows` (`SingleTextRequest.java:46-58`).
pub fn strip_windows_cf_html_header(text: &str) -> String {
    if let Some(pos) = text.find("<html") {
        if pos > 0 {
            return text[pos..].to_owned();
        }
    }
    text.to_owned()
}


/// 诊断用：把 `ResponseThumbnailInfo` 解成一行摘要（不参与业务逻辑）。
///
/// 输出 `status`、`latest_sequence_id`，以及每个 detail 的
/// `seq` + 每项 `mime/complete/size`，用于判断“为什么没有触发全文拉取”。
pub fn describe_clipboard_thumbnail_response(bytes: &[u8]) -> Option<String> {
    let payload = unwrap_packet_bytes(bytes).unwrap_or(bytes);
    let message = ChannelMessage::decode(payload).ok()?;
    match message.body? {
        channel_message::Body::ResponseThumbnailInfo(response) => {
            let details: Vec<String> = response
                .detail_data
                .iter()
                .map(|detail| {
                    let thumbs: Vec<String> = detail
                        .thumbnail_data
                        .iter()
                        .enumerate()
                        .map(|(index, thumb)| {
                            format!(
                                "item{index}(mime=0x{:X},complete={},size={})",
                                thumb.mime_type, thumb.is_complete_data, thumb.data_size
                            )
                        })
                        .collect();
                    format!("seq={} [{}]", detail.sequence_id, thumbs.join(" "))
                })
                .collect();
            Some(format!(
                "status={} latest_seq={} details={} {}",
                response.response_status,
                response.latest_sequence_id,
                response.detail_data.len(),
                details.join(" | ")
            ))
        }
        _ => None,
    }
}
