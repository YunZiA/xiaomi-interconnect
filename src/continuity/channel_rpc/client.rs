//! 剪贴板业务 RPC 与宿主落盘；在公共通道客户端上实现具体业务请求。

use super::*;

#[derive(Debug, Clone, Default)]
pub struct ChannelRpcClient(
    interconnect_core::sdk::protocol::channel_rpc::ChannelRpcClient,
    Option<u16>,
);

impl std::ops::Deref for ChannelRpcClient {
    type Target = interconnect_core::sdk::protocol::channel_rpc::ChannelRpcClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 由源设备专用 `universalClipboard` 通道返回的已认证完整文件。
pub struct ReceivedClipboardFile {
    pub file_name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// 将接收到的远端文件原子落盘至受限数据目录；返回的安全路径可直接经服务事件 API 向上游传递。
pub fn persist_received_clipboard_file(
    data_dir: &Path,
    received: ReceivedClipboardFile,
) -> anyhow::Result<(PathBuf, String, String)> {
    let _heavy = crate::host::memory::begin_heavy_work("clipboard_inbound_file_persist");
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

impl ChannelRpcClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// 只绑定设备类型，业务平台与代理类型仍由各通道约定。
    pub(crate) fn for_identity(
        identity: Option<&crate::continuity::identity::cert_enrol::DeviceIdentity>,
    ) -> anyhow::Result<Self> {
        let kind = identity.map(|value| u16::try_from(value.device_type)).transpose()?;
        Ok(Self(Default::default(), kind))
    }

    /// 普通剪贴板通道沿用历史应用声明。
    pub fn connection_private_data(&self) -> Vec<u8> {
        self.connection_private_data_for_app("com.milink.service")
    }

    pub fn connection_private_data_for_app(&self, app_id_or_svc: &str) -> Vec<u8> {
        let app_id = app_id_or_svc.split(':').next().unwrap_or(app_id_or_svc);
        let pc_platform =
            app_id == "com.miui.mishare.connectivity" || app_id_or_svc.contains("DistributedFile");
        let platform = if pc_platform { 2 } else { 1 };
        match self.1 {
            Some(kind) => self.0.connection_private_data_for_device(app_id, platform, 2, kind),
            None => self.0.connection_private_data(app_id, platform, 2),
        }
    }

    pub fn ble_connection_private_data_for_app(&self, app_id: &str) -> Vec<u8> {
        self.connection_private_data_for_app(app_id)
    }

    /// 通过已认证的 SDK 数据通道拉取文件；取消后不可交付部分结果。
    pub(crate) fn fetch_all_files_from_stream(
        &self,
        stream: &mut EncryptedChannelStream<'_>,
        sequence_id: u8,
        advertised_file_name: &str,
        advertised_mime: &str,
        active: impl Fn() -> bool,
    ) -> anyhow::Result<Vec<ReceivedClipboardFile>> {
        anyhow::ensure!(active(), "剪贴板反向路由已关闭");

        let info_request = ChannelMessage {
            message_type: MessageType::RequestFileInfo as i32,
            body: Some(channel_message::Body::RequestFileInfo(RequestFileInfo {
                sequence_id: i32::from(sequence_id),
            })),
        };
        send_channel_message(stream, &info_request)?;
        let info_response = receive_channel_message(stream, &active)?;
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
            anyhow::ensure!(active(), "剪贴板反向路由已关闭");
            let content_request = ChannelMessage {
                message_type: MessageType::RequestFileContent as i32,
                body: Some(channel_message::Body::RequestFileContent(
                    RequestFileContent {
                        sequence_id: i32::from(sequence_id),
                        item_id,
                    },
                )),
            };
            if send_channel_message(stream, &content_request).is_err()
            {
                continue;
            }
            let metadata_packet = match stream.receive_packet_while(BUSINESS_PACKET_TIMEOUT, &active) {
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
                Ok(m) if m.content_len <= MAX_CHANNEL_FILE_LEN => m,
                Err(_) => continue,
                Ok(_) => continue,
            };
            anyhow::ensure!(active(), "剪贴板反向路由已关闭");
            if stream.send_control_packet(&wrap_file_stream_state(metadata.packet_id, 2, 0xffff))
            .is_err()
            {
                continue;
            }
            let mut data = Vec::with_capacity(metadata.content_len);
            if stream.receive_to_writer(
                metadata.packet_id,
                metadata.content_len,
                &mut data,
                |_, _| active(),
            ).is_err() { continue; }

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

        anyhow::ensure!(active(), "剪贴板反向路由已关闭");
        if received_files.is_empty() {
            bail!("failed to receive any Xiaomi clipboard files");
        }
        Ok(received_files)
    }

    #[cfg(test)]
    pub fn fetch_text_item_from_session(
        &self,
        session: &mut XiaomiKcpSession,
        sequence_id: u8,
        item_id: i32,
        mime_code: u8,
    ) -> anyhow::Result<String> {
        let mut stream = EncryptedChannelStream::new(session, self.transport_key());
        self.fetch_text_item_from_stream(&mut stream, sequence_id, item_id, mime_code, || true)
    }

    pub(crate) fn fetch_text_item_from_stream(
        &self,
        stream: &mut EncryptedChannelStream<'_>,
        sequence_id: u8,
        item_id: i32,
        mime_code: u8,
        active: impl Fn() -> bool,
    ) -> anyhow::Result<String> {
        if i32::from(mime_code) == TEXT_AND_HTML_MIME_CODE {
            if let Ok(text) =
                self.request_single_text_item(stream, sequence_id, item_id, TEXT_MIME_CODE as u8, &active)
            {
                return Ok(text);
            }
            return self.request_single_text_item(stream, sequence_id, item_id, HTML_MIME_CODE as u8, &active);
        }
        self.request_single_text_item(stream, sequence_id, item_id, mime_code, active)
    }

    fn request_single_text_item(
        &self,
        stream: &mut EncryptedChannelStream<'_>,
        sequence_id: u8,
        item_id: i32,
        mime_code: u8,
        active: impl Fn() -> bool,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(active(), "剪贴板反向路由已关闭");
        let wire_mime_code = if i32::from(mime_code) == TEXT_AND_HTML_MIME_CODE {
            TEXT_MIME_CODE as u8
        } else {
            mime_code
        };
        let request = ChannelMessage {
            message_type: MessageType::RequestTextContent as i32,
            body: Some(channel_message::Body::RequestTextContent(
                RequestTextContent {
                    sequence_id: i32::from(sequence_id),
                    item_id,
                    mime_type: i32::from(wire_mime_code),
                },
            )),
        };
        send_channel_message(stream, &request)
            .context("text_channel_request_send")?;
        let reply = receive_channel_message(stream, active)
            .context("text_channel_response_receive")?;
        match (reply.message_type, reply.body) {
            (value, Some(channel_message::Body::ResponseTextContent(response)))
                if value == MessageType::ResponseTextContent as i32
                    && response.sequence_id == i32::from(sequence_id)
                    && response.item_id == item_id
                    && response.response_status == 0
                    && !response.text_content.is_empty() =>
            {
                if i32::from(wire_mime_code) == HTML_MIME_CODE {
                    Ok(strip_windows_cf_html_header(&response.text_content))
                } else {
                    Ok(response.text_content)
                }
            }
            _ => bail!("phone rejected Xiaomi clipboard text-content request"),
        }
    }
}

/// 将标准 `RequestThumbnailInfo` 通道消息编码为字节流。
pub fn encode_request_thumbnail_info(timestamp: u64) -> Vec<u8> {
    ChannelMessage {
        message_type: MessageType::RequestThumbnailInfo as i32,
        body: Some(channel_message::Body::RequestThumbnailInfo(
            RequestThumbnailInfo { timestamp },
        )),
    }
    .encode_to_vec()
}

/// 将标准 `RequestTextContent` 通道消息编码为字节流。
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

/// 从字节流解码通道消息（兼容原始 `ChannelMessage` 与业务包信封），并从 `ResponseThumbnailInfo` 或 `ResponseTextContent` 提取文本。
pub fn decode_clipboard_response_text(bytes: &[u8]) -> anyhow::Result<Option<String>> {
    Ok(decode_clipboard_response_text_with_seq_internal(bytes, false)?.map(|(_, text)| text))
}

/// 解码通道消息并仅提取完整文本内容（忽略被截断的缩略预览）。
pub fn decode_clipboard_response_full_text(bytes: &[u8]) -> anyhow::Result<Option<String>> {
    Ok(decode_clipboard_response_full_text_with_seq(bytes)?.map(|(_, text)| text))
}

/// 解码通道消息并提取完整文本内容及其业务序列号（仅检查最新一条缩略图记录，避免回退复活旧历史）。
pub fn decode_clipboard_response_full_text_with_seq(
    bytes: &[u8],
) -> anyhow::Result<Option<(Option<i32>, String)>> {
    decode_clipboard_response_text_with_seq_internal(bytes, true)
}

/// 判断字节流是否为 `ResponseThumbnailInfo` 通道响应（用于结束等待态，即使最新条目非文本或为空）。
pub fn is_clipboard_thumbnail_response(bytes: &[u8]) -> bool {
    let payload = unwrap_packet_bytes(bytes).unwrap_or(bytes);
    let Ok(message) = ChannelMessage::decode(payload) else {
        return false;
    };
    message.message_type == MessageType::ResponseThumbnailInfo as i32
        && matches!(
            message.body,
            Some(channel_message::Body::ResponseThumbnailInfo(_))
        )
}

/// 提取手机端响应状态码，便于调用方区分剪贴板为空（`INFO_NOT_EXIST`）与协议/传输失败。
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

/// 用于拉取 `ResponseThumbnailInfo` 中通告的未完整文本条目的参数；
/// 小米客户端按详情的 `sequence_id`、条目索引及 MIME 编码请求全文。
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
    // 仅检查最新条目（detail_data[0]），避免最新条目为完整短文本时误拉 10 分钟历史中的旧截断长文本。
    let detail = response.detail_data.first()?;
    let text_and_html_code = TEXT_AND_HTML_MIME_CODE;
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
    None
}

pub(crate) fn decode_clipboard_response_text_with_seq_internal(
    bytes: &[u8],
    require_complete: bool,
) -> anyhow::Result<Option<(Option<i32>, String)>> {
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
            let text_and_html_code = TEXT_AND_HTML_MIME_CODE;
            let details: Vec<ThumbnailDetailData> = if require_complete {
                // 仅检查最新条目：当最新条目为截断预览或图片/文件时，绝不回退复活 10 分钟历史里的旧文本。
                response.detail_data.into_iter().take(1).collect()
            } else {
                response.detail_data
            };
            for detail in details {
                let seq = detail.sequence_id;
                for thumb in detail.thumbnail_data {
                    if thumb.mime_type == TEXT_MIME_CODE
                        || thumb.mime_type == HTML_MIME_CODE
                        || thumb.mime_type == text_and_html_code
                        || thumb.mime_type == 0
                    {
                        if require_complete && !thumb.is_complete_data {
                            return Ok(None);
                        }
                        if (!require_complete || thumb.is_complete_data)
                            && !thumb.transfer_data.is_empty()
                        {
                            if let Ok(text) = String::from_utf8(thumb.transfer_data.clone()) {
                                return Ok(Some((Some(seq), text)));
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
                let seq = response.sequence_id;
                let text = if response.mime_type == HTML_MIME_CODE {
                    strip_windows_cf_html_header(&response.text_content)
                } else {
                    response.text_content
                };
                Ok(Some((Some(seq), text)))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// 剥离 `"<html"` 之前的 Windows `CF_HTML` 头部前缀（对齐 `SingleTextRequest.formatHtmlFromWindows` 行为）。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_reverse_clipboard_file_stream_returns_no_partial_result() {
        use std::{sync::{atomic::{AtomicBool, Ordering}, Arc, mpsc}, time::{Duration, Instant}};
        use interconnect_core::driver_api::StopToken;
        let client = ChannelRpcClient::new();
        let mut server = interconnect_core::sdk::protocol::channel_rpc::ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data(),
        ).unwrap();
        let open = server.open_response().unwrap();
        let socket = server.take_socket_job().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let server_alive = alive.clone();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server_worker = std::thread::spawn(move || {
            let mut connection = socket.accept().unwrap();
            let key = connection.transport_key;
            let info_request = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            assert_eq!(ChannelMessage::decode(unwrap_packet_bytes(&info_request).unwrap()).unwrap().message_type,
                MessageType::RequestFileInfo as i32);
            let info_reply = ChannelMessage {
                message_type: MessageType::ResponseFileInfo as i32,
                body: Some(channel_message::Body::ResponseFileInfo(ResponseFileInfo {
                    sequence_id: 7, response_status: 0, file_info_map: Default::default(),
                })),
            };
            send_encrypted_packet(&mut connection.session, &key, &wrap_packet_bytes(&info_reply.encode_to_vec()).unwrap()).unwrap();
            let file_request = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            assert_eq!(ChannelMessage::decode(unwrap_packet_bytes(&file_request).unwrap()).unwrap().message_type,
                MessageType::RequestFileContent as i32);
            send_encrypted_packet(&mut connection.session, &key, &wrap_packet_file_metadata(1024, "application/octet-stream", "fixture.bin").unwrap()).unwrap();
            let permission = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            parse_file_stream_accept(&permission).unwrap();
            accepted_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while server_alive.load(Ordering::Acquire) && Instant::now() < deadline {
                let _ = connection.session.pump_keepalive();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
        let worker_alive = alive.clone();
        let stop = StopToken::default();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key)
                .with_transport_liveness(stop, worker_alive.clone());
            let result = client.fetch_all_files_from_stream(
                &mut stream, 7, "fixture.bin", "application/octet-stream",
                || worker_alive.load(Ordering::Acquire),
            );
            result_tx.send(result.is_err()).unwrap();
        });
        accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        alive.store(false, Ordering::Release);
        assert!(result_rx.recv_timeout(Duration::from_secs(1)).expect("已关闭的反向路由仍在等待十分钟流超时"));
        worker.join().unwrap();
        server_worker.join().unwrap();
    }

    #[test]
    fn distributed_file_services_encode_pc_platform_type() {
        let client = ChannelRpcClient::new();
        for svc in [
            "com.milink.service:DistributedFile",
            "com.milink.service:DistributedFileServer",
        ] {
            let encoded = client.connection_private_data_for_app(svc);
            let info = ChannelUserInfo::decode(encoded.as_slice()).expect("ChannelUserInfo");
            assert_eq!(info.app_id, "com.milink.service");
            assert_eq!(info.platform_type, 2, "远程文件通道必须声明 PC 平台类型");
        }

        // 若错误截断为纯包名而不带服务名，则退化为 Android (1)。
        let bare = client.connection_private_data_for_app("com.milink.service");
        let bare_info = ChannelUserInfo::decode(bare.as_slice()).expect("ChannelUserInfo");
        assert_eq!(bare_info.platform_type, 1);

        // 互传与跨设备剪贴板同样保持规范 app_id 归属。
        for (svc, expected_app_id) in [
            ("com.miui.mishare.connectivity:miShareBasic", "com.miui.mishare.connectivity"),
            ("com.milink.service:universalClipboard", "com.milink.service"),
        ] {
            let encoded = client.connection_private_data_for_app(svc);
            let info = ChannelUserInfo::decode(encoded.as_slice()).expect("ChannelUserInfo");
            assert_eq!(info.app_id, expected_app_id);
        }
    }

    #[test]
    fn thumbnail_decode_uses_only_latest_entry_and_preserves_sequence_id() {
        let make_thumb_msg = |details: Vec<ThumbnailDetailData>| {
            ChannelMessage {
                message_type: MessageType::ResponseThumbnailInfo as i32,
                body: Some(channel_message::Body::ResponseThumbnailInfo(
                    ResponseThumbnailInfo {
                        latest_sequence_id: 0,
                        detail_data: details,
                        response_status: 0,
                    },
                )),
            }
            .encode_to_vec()
        };

        // 1. 最新条目为完整短文本、旧条目为截断长文本：不得误拉旧条目，应直接返回最新短文本及序列号。
        let latest_short_then_old_truncated = make_thumb_msg(vec![
            ThumbnailDetailData {
                sequence_id: 87,
                timestamp: 200,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: TEXT_MIME_CODE,
                    file_name: String::new(),
                    data_size: 0,
                    transfer_data: b"short latest".to_vec(),
                    is_complete_data: true,
                }],
            },
            ThumbnailDetailData {
                sequence_id: 86,
                timestamp: 100,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: TEXT_MIME_CODE,
                    file_name: String::new(),
                    data_size: 500,
                    transfer_data: b"old truncated...".to_vec(),
                    is_complete_data: false,
                }],
            },
        ]);
        assert!(is_clipboard_thumbnail_response(&latest_short_then_old_truncated));
        assert_eq!(
            decode_clipboard_thumbnail_text_request(&latest_short_then_old_truncated),
            None
        );
        assert_eq!(
            decode_clipboard_response_full_text_with_seq(&latest_short_then_old_truncated)
                .unwrap(),
            Some((Some(87), "short latest".to_string()))
        );

        // 2. 最新条目为截断长文本、旧条目为完整短文本：应返回最新条目的续拉参数，且不返回旧短文本。
        let latest_truncated_then_old_short = make_thumb_msg(vec![
            ThumbnailDetailData {
                sequence_id: 88,
                timestamp: 300,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: TEXT_MIME_CODE,
                    file_name: String::new(),
                    data_size: 500,
                    transfer_data: b"new truncated...".to_vec(),
                    is_complete_data: false,
                }],
            },
            ThumbnailDetailData {
                sequence_id: 87,
                timestamp: 200,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: TEXT_MIME_CODE,
                    file_name: String::new(),
                    data_size: 0,
                    transfer_data: b"old short".to_vec(),
                    is_complete_data: true,
                }],
            },
        ]);
        assert_eq!(
            decode_clipboard_thumbnail_text_request(&latest_truncated_then_old_short),
            Some(ClipboardTextRequest {
                sequence_id: 88,
                item_id: 0,
                mime_type: TEXT_MIME_CODE,
            })
        );
        assert_eq!(
            decode_clipboard_response_full_text_with_seq(&latest_truncated_then_old_short)
                .unwrap(),
            None
        );

        // 3. 最新条目为图片（0x9D）、旧条目为旧文本：不复活旧文本，且识别为有效缩略图响应。
        let latest_image_then_old_text = make_thumb_msg(vec![
            ThumbnailDetailData {
                sequence_id: 89,
                timestamp: 400,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: 0x9D,
                    file_name: "sample.png".to_string(),
                    data_size: 1024,
                    transfer_data: vec![0x89, 0x50, 0x4E, 0x47],
                    is_complete_data: false,
                }],
            },
            ThumbnailDetailData {
                sequence_id: 88,
                timestamp: 300,
                thumbnail_data: vec![ThumbnailData {
                    mime_type: TEXT_MIME_CODE,
                    file_name: String::new(),
                    data_size: 0,
                    transfer_data: b"old text".to_vec(),
                    is_complete_data: true,
                }],
            },
        ]);
        assert!(is_clipboard_thumbnail_response(&latest_image_then_old_text));
        assert_eq!(
            decode_clipboard_thumbnail_text_request(&latest_image_then_old_text),
            None
        );
        assert_eq!(
            decode_clipboard_response_full_text_with_seq(&latest_image_then_old_text).unwrap(),
            None
        );

        // 4. ResponseTextContent 保留真实序列号与正文。
        let text_reply = ChannelMessage {
            message_type: MessageType::ResponseTextContent as i32,
            body: Some(channel_message::Body::ResponseTextContent(
                ResponseTextContent {
                    sequence_id: 91,
                    item_id: 0,
                    mime_type: TEXT_MIME_CODE,
                    response_status: 0,
                    text_content: "full text payload".to_string(),
                },
            )),
        }
        .encode_to_vec();
        assert!(!is_clipboard_thumbnail_response(&text_reply));
        assert_eq!(
            decode_clipboard_response_full_text_with_seq(&text_reply).unwrap(),
            Some((Some(91), "full text payload".to_string()))
        );
    }
}
