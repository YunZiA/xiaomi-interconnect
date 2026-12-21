use crate::continuity::channel_rpc::*;
use super::topic_payload::{MimeCode, TopicMessage};
use super::topic_wire::build_universal_clipboard_sync_frame;
use crate::host::config::DEFAULT_MAX_HISTORY as MAX_HISTORY_ITEMS;
use anyhow::{bail, Context};
use prost::Message;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

const THUMBNAIL_RETENTION_WINDOW_MS: u64 = 600_000;
const MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES: usize = 768 * 1024;

#[derive(Clone)]
pub(crate) struct PublishedText {
    pub(crate) sequence_id: u8,
    pub(crate) timestamp_ms: u64,
    pub(crate) text: String,
}

#[derive(Clone)]
pub(crate) struct PublishedFileItem {
    pub(crate) item_id: i32,
    pub(crate) mime_code: i32,
    pub(crate) mime_type: String,
    pub(crate) file_name: String,
    pub(crate) data: Arc<[u8]>,
    pub(crate) thumbnail: Arc<[u8]>,
}

#[derive(Clone)]
pub(crate) struct PublishedFile {
    pub(crate) sequence_id: u8,
    pub(crate) timestamp_ms: u64,
    pub(crate) items: Vec<PublishedFileItem>,
}

impl PublishedFile {
    pub(crate) fn get_item(&self, item_id: i32) -> Option<&PublishedFileItem> {
        self.items.iter().find(|it| it.item_id == item_id)
    }
}

#[derive(Clone)]
pub(crate) enum PublishedClipboard {
    Text(PublishedText),
    File(PublishedFile),
}

impl PublishedClipboard {
    pub(crate) fn sequence_id(&self) -> u8 {
        match self {
            Self::Text(record) => record.sequence_id,
            Self::File(record) => record.sequence_id,
        }
    }

    pub(crate) fn timestamp_ms(&self) -> u64 {
        match self {
            Self::Text(record) => record.timestamp_ms,
            Self::File(record) => record.timestamp_ms,
        }
    }

    pub(crate) fn byte_len(&self) -> usize {
        match self {
            Self::Text(record) => record.text.len(),
            Self::File(record) => record
                .items
                .iter()
                .map(|it| {
                    it.data.len() + it.thumbnail.len() + it.file_name.len() + it.mime_type.len()
                })
                .sum(),
        }
    }
}

/// 可克隆的每会话出站剪贴板目录，供对端专属剪贴板通道按需拉取。
/// 剪贴板内容仅在已认证会话生命周期内常驻内存；Socket 工作线程持有其克隆句柄，
/// 使新发布的记录在处理 RPC 时立即可见。
#[derive(Clone)]
pub struct OutboundClipboardHistory {
    pub(crate) inner: Arc<Mutex<OutboundClipboardHistoryInner>>,
}

#[derive(Clone)]
pub(crate) struct PreparedCommandPublication {
    pub(crate) command_seq: u64,
    pub(crate) message_sequence: u8,
    pub(crate) topic_sequence: u8,
    pub(crate) topic_message: TopicMessage,
}

pub(crate) struct OutboundClipboardHistoryInner {
    image_dir: Option<std::path::PathBuf>,
    pub(crate) next_sequence_id: u8,
    pub(crate) next_topic_sequence: u8,
    pub(crate) records: VecDeque<PublishedClipboard>,
    pub(crate) prepared_commands: VecDeque<PreparedCommandPublication>,
}

impl OutboundClipboardHistoryInner {
    pub(crate) fn total_bytes(&self) -> usize {
        self.records.iter().map(PublishedClipboard::byte_len).sum()
    }

    pub(crate) fn trim_for_incoming(&mut self, incoming_bytes: usize) {
        while self.records.len() >= MAX_HISTORY_ITEMS
            || (!self.records.is_empty()
                && self.total_bytes().saturating_add(incoming_bytes) > MAX_OUTBOUND_HISTORY_BYTES)
        {
            self.records.pop_front();
        }
    }
    pub(crate) fn ensure_latest_disk_image_loaded(&mut self, requested_seq: i32) {
        if self
            .records
            .iter()
            .any(|r| matches!(r, PublishedClipboard::File(_)))
        {
            return;
        }
        let Some(img_dir) = &self.image_dir else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(img_dir) else {
            return;
        };
        let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() == 0 || meta.len() > MAX_CHANNEL_FILE_LEN as u64 {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if newest.as_ref().is_none_or(|(prev, _)| modified > *prev) {
                newest = Some((modified, path));
            }
        }
        let Some((_, path)) = newest else {
            return;
        };
        let Ok(data) = std::fs::read(&path) else {
            return;
        };
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clipboard.png")
            .to_string();
        let seq = u8::try_from(requested_seq.clamp(0, 126)).unwrap_or(0);
        let thumb = if data.len() <= 256 * 1024 {
            data.clone()
        } else {
            Vec::new()
        };
        self.records
            .push_back(PublishedClipboard::File(PublishedFile {
                sequence_id: seq,
                timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
                items: vec![PublishedFileItem {
                    item_id: 0,
                    mime_code: i32::from(MimeCode::Png as u8),
                    mime_type: "image/png".to_string(),
                    file_name,
                    data: Arc::from(data),
                    thumbnail: Arc::from(thumb),
                }],
            }));
    }
}

impl Default for OutboundClipboardHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboundClipboardHistory {
    pub fn new() -> Self {
        Self::with_image_dir(None)
    }

    /// 已绑定数据目录的会话才允许读取本地剪贴板图像缓存。
    pub fn with_data_dir(data_dir: &std::path::Path) -> Self {
        Self::with_image_dir(Some(data_dir.join("clipboard_images")))
    }

    fn with_image_dir(image_dir: Option<std::path::PathBuf>) -> Self {
        let seed = chrono::Utc::now().timestamp_millis().unsigned_abs();
        Self {
            inner: Arc::new(Mutex::new(OutboundClipboardHistoryInner {
                image_dir,
                next_sequence_id: (seed % 127) as u8,
                next_topic_sequence: (seed % 16) as u8,
                records: VecDeque::new(),
                prepared_commands: VecDeque::new(),
            })),
        }
    }

    pub(crate) fn lock_inner(&self) -> MutexGuard<'_, OutboundClipboardHistoryInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 分配下一对 `(message_sequence, topic_sequence)`：剪贴板序列号按模 127 递增，
    /// MessageCenter 主题序列号按模 16 递增。
    pub fn next_sequences(&self) -> (u8, u8) {
        let mut inner = self.lock_inner();
        let result = (inner.next_sequence_id, inner.next_topic_sequence);
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        result
    }

    pub fn record_text(&self, sequence_id: u8, text: &str) {
        let mut inner = self.lock_inner();
        // 会话标识由 (源设备 ID, 序列号) 组成，手机侧 2 分钟冲突窗口内不得保留同序列号的重复记录。
        inner
            .records
            .retain(|record| record.sequence_id() != sequence_id);
        inner.trim_for_incoming(text.len());
        inner
            .records
            .push_back(PublishedClipboard::Text(PublishedText {
                sequence_id,
                timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
                text: text.to_owned(),
            }));
    }

    /// 为指定 `command_seq` 分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录文本条目，
    /// 确保跨多个并发连接共享同一序列号。
    pub fn prepare_text_for_command(&self, command_seq: u64, text: &str) -> (u8, u8, TopicMessage) {
        let mut inner = self.lock_inner();
        if command_seq != 0 {
            if let Some(existing) = inner
                .prepared_commands
                .iter()
                .find(|entry| entry.command_seq == command_seq)
            {
                return (
                    existing.message_sequence,
                    existing.topic_sequence,
                    existing.topic_message.clone(),
                );
            }
        }
        let message_sequence = inner.next_sequence_id;
        let topic_sequence = inner.next_topic_sequence;
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        let topic_message = TopicMessage::new_text(message_sequence, text);
        inner
            .records
            .retain(|record| record.sequence_id() != message_sequence);
        inner.trim_for_incoming(text.len());
        inner
            .records
            .push_back(PublishedClipboard::Text(PublishedText {
                sequence_id: message_sequence,
                timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
                text: text.to_owned(),
            }));
        if command_seq != 0 {
            while inner.prepared_commands.len() >= MAX_HISTORY_ITEMS {
                inner.prepared_commands.pop_front();
            }
            inner
                .prepared_commands
                .push_back(PreparedCommandPublication {
                    command_seq,
                    message_sequence,
                    topic_sequence,
                    topic_message: topic_message.clone(),
                });
        }
        (message_sequence, topic_sequence, topic_message)
    }

    /// 为指定 `command_seq` 分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录单文件条目，
    /// 确保跨多个并发连接共享同一序列号。
    pub fn prepare_file_for_command(
        &self,
        command_seq: u64,
        mime_code: MimeCode,
        mime_type: &str,
        file_name: &str,
        data: Vec<u8>,
        thumbnail: Vec<u8>,
    ) -> anyhow::Result<(u8, u8, TopicMessage)> {
        if data.is_empty() || data.len() > MAX_CHANNEL_FILE_LEN {
            bail!("Xiaomi clipboard file must contain 1..={MAX_CHANNEL_FILE_LEN} bytes");
        }
        if file_name.is_empty() || mime_type.is_empty() {
            bail!("Xiaomi clipboard file metadata is incomplete");
        }
        let mut inner = self.lock_inner();
        if command_seq != 0 {
            if let Some(existing) = inner
                .prepared_commands
                .iter()
                .find(|entry| entry.command_seq == command_seq)
            {
                return Ok((
                    existing.message_sequence,
                    existing.topic_sequence,
                    existing.topic_message.clone(),
                ));
            }
        }
        let message_sequence = inner.next_sequence_id;
        let topic_sequence = inner.next_topic_sequence;
        let topic_message = TopicMessage::new_file(message_sequence, file_name, mime_code)?;
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        inner
            .records
            .retain(|record| record.sequence_id() != message_sequence);
        let incoming_bytes = data.len() + thumbnail.len() + file_name.len() + mime_type.len();
        inner.trim_for_incoming(incoming_bytes);
        inner
            .records
            .push_back(PublishedClipboard::File(PublishedFile {
                sequence_id: message_sequence,
                timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
                items: vec![PublishedFileItem {
                    item_id: 0,
                    mime_code: i32::from(mime_code as u8),
                    mime_type: mime_type.to_owned(),
                    file_name: file_name.to_owned(),
                    data: Arc::from(data),
                    thumbnail: Arc::from(thumbnail),
                }],
            }));
        if command_seq != 0 {
            while inner.prepared_commands.len() >= MAX_HISTORY_ITEMS {
                inner.prepared_commands.pop_front();
            }
            inner
                .prepared_commands
                .push_back(PreparedCommandPublication {
                    command_seq,
                    message_sequence,
                    topic_sequence,
                    topic_message: topic_message.clone(),
                });
        }
        Ok((message_sequence, topic_sequence, topic_message))
    }

    /// 为多文件剪贴板发布分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录全部文件项。
    pub fn prepare_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, u8, Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<(u8, u8, TopicMessage)> {
        if files.is_empty() {
            anyhow::bail!("Xiaomi clipboard file publication requires at least one file");
        }
        let mut inner = self.lock_inner();
        if command_seq != 0 {
            if let Some(prepared) = inner
                .prepared_commands
                .iter()
                .find(|item| item.command_seq == command_seq)
            {
                return Ok((
                    prepared.message_sequence,
                    prepared.topic_sequence,
                    prepared.topic_message.clone(),
                ));
            }
        }

        let message_sequence = inner.next_sequence_id;
        let topic_sequence = inner.next_topic_sequence;
        let items: Vec<(String, MimeCode)> = files
            .iter()
            .map(|(file_name, _, code, _, _)| {
                let mime_code = MimeCode::try_from(*code).unwrap_or(MimeCode::OctetStream);
                (file_name.clone(), mime_code)
            })
            .collect();
        let topic_message = TopicMessage::new_files(message_sequence, &items)?;
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        inner
            .records
            .retain(|record| record.sequence_id() != message_sequence);
        let incoming_bytes: usize = files
            .iter()
            .map(|(name, _, _, data, thumb)| name.len() + data.len() + thumb.len() + 64)
            .sum();
        inner.trim_for_incoming(incoming_bytes);
        let items: Vec<PublishedFileItem> = files
            .into_iter()
            .enumerate()
            .map(
                |(idx, (file_name, mime_type, mime_code, data, thumbnail))| PublishedFileItem {
                    item_id: idx as i32,
                    mime_code: i32::from(mime_code),
                    mime_type,
                    file_name,
                    data: Arc::from(data),
                    thumbnail: Arc::from(thumbnail),
                },
            )
            .collect();
        inner
            .records
            .push_back(PublishedClipboard::File(PublishedFile {
                sequence_id: message_sequence,
                timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
                items,
            }));
        if command_seq != 0 {
            while inner.prepared_commands.len() >= MAX_HISTORY_ITEMS {
                inner.prepared_commands.pop_front();
            }
            inner
                .prepared_commands
                .push_back(PreparedCommandPublication {
                    command_seq,
                    message_sequence,
                    topic_sequence,
                    topic_message: topic_message.clone(),
                });
        }
        Ok((message_sequence, topic_sequence, topic_message))
    }

    /// 解析单条已认证原始业务通道报文，返回符合 Android `Packet.fromBytes` 预期的 protobuf 响应。
    /// 作为旧版逻辑业务路由的兼容入口；文件流需走专用 Socket 通道，因此不通过该纯字节接口返回。
    pub fn handle_request(&self, bytes: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(match self.handle_channel_request(bytes)? {
            Some(ChannelResponse::Bytes(bytes)) => Some(bytes),
            Some(ChannelResponse::File(file_item)) => {
                if std::env::var_os("XIAOMI_CHANNEL_TRACE").is_some() {
                    eprintln!(
                        "TRACE Xiaomi logical file request item_id={} len={}",
                        file_item.item_id,
                        file_item.data.len()
                    );
                }
                None
            }
            None => None,
        })
    }

    pub(crate) fn handle_channel_request(
        &self,
        bytes: &[u8],
    ) -> anyhow::Result<Option<ChannelResponse>> {
        let request = ChannelMessage::decode(bytes)
            .context("decode Xiaomi universalClipboard business request")?;
        let response = match (request.message_type, request.body) {
            (value, Some(channel_message::Body::RequestThumbnailInfo(request)))
                if value == MessageType::RequestThumbnailInfo as i32 =>
            {
                self.thumbnail_response(request.timestamp)
            }
            (value, Some(channel_message::Body::RequestTextContent(request)))
                if value == MessageType::RequestTextContent as i32 =>
            {
                self.text_response(request)
            }
            (value, Some(channel_message::Body::RequestFileInfo(request)))
                if value == MessageType::RequestFileInfo as i32 =>
            {
                self.file_info_response(request)
            }
            (value, Some(channel_message::Body::RequestFileContent(request)))
                if value == MessageType::RequestFileContent as i32 =>
            {
                return Ok(Some(self.file_content_response(request)));
            }
            _ => return Ok(None),
        };
        Ok(Some(ChannelResponse::Bytes(response.encode_to_vec())))
    }

    pub(crate) fn thumbnail_response(&self, after_timestamp_ms: u64) -> ChannelMessage {
        let inner = self.lock_inner();
        let latest_sequence_id = inner
            .records
            .back()
            .map(|r| i32::from(r.sequence_id()))
            .unwrap_or(0);
        let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
        let min_timestamp_ms = if now_ms > 0 {
            after_timestamp_ms.max(now_ms.saturating_sub(THUMBNAIL_RETENTION_WINDOW_MS))
        } else {
            after_timestamp_ms
        };
        let mut cumulative_thumbnail_bytes = 0usize;
        let detail_data: Vec<ThumbnailDetailData> = inner
            .records
            .iter()
            .filter(|record| record.timestamp_ms() > min_timestamp_ms)
            .map(|record| match record {
                PublishedClipboard::Text(record) => {
                    let utf16: Vec<u16> = record.text.encode_utf16().collect();
                    let complete = utf16.len() <= THUMBNAIL_TEXT_CHARS;
                    let preview =
                        String::from_utf16_lossy(&utf16[..utf16.len().min(THUMBNAIL_TEXT_CHARS)]);
                    ThumbnailDetailData {
                        sequence_id: i32::from(record.sequence_id),
                        timestamp: record.timestamp_ms,
                        thumbnail_data: vec![ThumbnailData {
                            mime_type: TEXT_MIME_CODE,
                            file_name: String::new(),
                            data_size: 0,
                            transfer_data: preview.into_bytes(),
                            is_complete_data: complete,
                        }],
                    }
                }
                PublishedClipboard::File(record) => ThumbnailDetailData {
                    sequence_id: i32::from(record.sequence_id),
                    timestamp: record.timestamp_ms,
                    thumbnail_data: record
                        .items
                        .iter()
                        .map(|it| {
                            let transfer_data = if !it.thumbnail.is_empty()
                                && cumulative_thumbnail_bytes.saturating_add(it.thumbnail.len())
                                    <= MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES
                            {
                                cumulative_thumbnail_bytes += it.thumbnail.len();
                                it.thumbnail.as_ref().to_vec()
                            } else {
                                Vec::new()
                            };
                            ThumbnailData {
                                mime_type: it.mime_code,
                                file_name: it.file_name.clone(),
                                data_size: u64::try_from(it.data.len()).unwrap_or(u64::MAX),
                                transfer_data,
                                is_complete_data: it.file_name.is_empty()
                                    && !it.thumbnail.is_empty(),
                            }
                        })
                        .collect(),
                },
            })
            .collect();
        let response_status = if detail_data.is_empty() { 1 } else { 0 };
        ChannelMessage {
            message_type: MessageType::ResponseThumbnailInfo as i32,
            body: Some(channel_message::Body::ResponseThumbnailInfo(
                ResponseThumbnailInfo {
                    latest_sequence_id,
                    detail_data,
                    response_status,
                },
            )),
        }
    }

    pub(crate) fn text_response(&self, request: RequestTextContent) -> ChannelMessage {
        let inner = self.lock_inner();
        let text = (request.item_id == 0
            && (request.mime_type == TEXT_MIME_CODE || request.mime_type == HTML_MIME_CODE))
            .then(|| {
                inner
                    .records
                    .iter()
                    .rev()
                    .find_map(|record| match record {
                        PublishedClipboard::Text(record)
                            if i32::from(record.sequence_id) == request.sequence_id =>
                        {
                            Some(record)
                        }
                        _ => None,
                    })
                    .or_else(|| match inner.records.back() {
                        Some(PublishedClipboard::Text(record)) => Some(record),
                        _ => None,
                    })
            })
            .flatten();
        let response = match text {
            Some(record) => ResponseTextContent {
                sequence_id: request.sequence_id,
                item_id: request.item_id,
                mime_type: request.mime_type,
                response_status: 0,
                text_content: record.text.clone(),
            },
            None => ResponseTextContent {
                sequence_id: request.sequence_id,
                item_id: request.item_id,
                mime_type: request.mime_type,
                response_status: 1,
                text_content: String::new(),
            },
        };
        ChannelMessage {
            message_type: MessageType::ResponseTextContent as i32,
            body: Some(channel_message::Body::ResponseTextContent(response)),
        }
    }

    pub(crate) fn file_info_response(&self, request: RequestFileInfo) -> ChannelMessage {
        let mut inner = self.lock_inner();
        inner.ensure_latest_disk_image_loaded(request.sequence_id);
        let file = inner
            .records
            .iter()
            .rev()
            .find_map(|record| match record {
                PublishedClipboard::File(record)
                    if i32::from(record.sequence_id) == request.sequence_id =>
                {
                    Some(record)
                }
                _ => None,
            })
            .or_else(|| {
                inner.records.iter().rev().find_map(|record| match record {
                    PublishedClipboard::File(record) => Some(record),
                    _ => None,
                })
            });
        let (response_status, file_info_map) = match file {
            Some(file) => {
                let map = file
                    .items
                    .iter()
                    .map(|it| {
                        (
                            it.item_id,
                            FileInfo {
                                file_names: it.file_name.clone(),
                                file_sizes: u64::try_from(it.data.len()).unwrap_or(u64::MAX),
                            },
                        )
                    })
                    .collect();
                (0, map)
            }
            None => (1, HashMap::new()),
        };
        ChannelMessage {
            message_type: MessageType::ResponseFileInfo as i32,
            body: Some(channel_message::Body::ResponseFileInfo(ResponseFileInfo {
                sequence_id: request.sequence_id,
                response_status,
                file_info_map,
            })),
        }
    }

    pub(crate) fn file_content_response(&self, request: RequestFileContent) -> ChannelResponse {
        let mut inner = self.lock_inner();
        inner.ensure_latest_disk_image_loaded(request.sequence_id);
        let item = inner
            .records
            .iter()
            .rev()
            .find_map(|record| match record {
                PublishedClipboard::File(record)
                    if i32::from(record.sequence_id) == request.sequence_id =>
                {
                    record.get_item(request.item_id).cloned()
                }
                _ => None,
            })
            .or_else(|| {
                inner.records.iter().rev().find_map(|record| match record {
                    PublishedClipboard::File(record) => record
                        .get_item(request.item_id)
                        .or_else(|| record.items.first())
                        .cloned(),
                    _ => None,
                })
            });
        match item {
            Some(item) => ChannelResponse::File(ChannelStreamPayload {
                item_id: item.item_id,
                mime_type: item.mime_type,
                file_name: item.file_name,
                data: item.data,
            }),
            None => ChannelResponse::Bytes(
                ChannelMessage {
                    message_type: MessageType::ResponseFileContent as i32,
                    body: Some(channel_message::Body::ResponseFileContent(
                        ResponseFileContent {
                            sequence_id: request.sequence_id,
                            item_id: request.item_id,
                            response_status: 1,
                        },
                    )),
                }
                .encode_to_vec(),
            ),
        }
    }
}

impl ClipboardSessionSink for OutboundClipboardHistory {
    fn next_sequences(&self) -> (u8, u8) {
        OutboundClipboardHistory::next_sequences(self)
    }
    fn record_text(&self, sequence_id: u8, text: &str) {
        OutboundClipboardHistory::record_text(self, sequence_id, text);
    }
    fn prepare_text_for_command(&self, command_seq: u64, text: &str) -> anyhow::Result<Vec<u8>> {
        let (_, topic_sequence, message) = OutboundClipboardHistory::prepare_text_for_command(self, command_seq, text);
        build_universal_clipboard_sync_frame(topic_sequence, &message.to_message_data()?)
    }
    fn prepare_probe_text(&self, message_sequence: u8, topic_sequence: u8, text: &str) -> anyhow::Result<Vec<u8>> {
        build_universal_clipboard_sync_frame(topic_sequence, &TopicMessage::new_text(message_sequence, text).to_message_data()?)
    }
    fn prepare_file_for_command(
        &self,
        command_seq: u64,
        mime_type: &str,
        file_name: &str,
        data: Vec<u8>,
        thumbnail: Vec<u8>,
    ) -> anyhow::Result<Vec<u8>> {
        let mime_code = MimeCode::from_file_mime_or_default(mime_type);
        let (_, topic_sequence, message) = OutboundClipboardHistory::prepare_file_for_command(
            self,
            command_seq,
            mime_code,
            mime_type,
            file_name,
            data,
            thumbnail,
        )?;
        build_universal_clipboard_sync_frame(topic_sequence, &message.to_message_data()?)
    }
    fn prepare_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<Vec<u8>> {
        let files = files.into_iter().map(|(name, mime_type, data, thumbnail)| {
            let mime_code = MimeCode::from_file_mime_or_default(&mime_type) as u8;
            (name, mime_type, mime_code, data, thumbnail)
        }).collect();
        let (_, topic_sequence, message) = OutboundClipboardHistory::prepare_files_for_command(self, command_seq, files)?;
        build_universal_clipboard_sync_frame(topic_sequence, &message.to_message_data()?)
    }
    fn dispatch_topic(&self, topics: &interconnect_core::sdk::TopicRegistry, route: &interconnect_core::sdk::TopicRouteContext,
        sync_frame: &[u8], active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>> {
        super::topic_handler::dispatch_sync(topics, route, sync_frame, active)
    }
    fn dispatch_topic_record(&self, topics: &interconnect_core::sdk::TopicRegistry, route: &interconnect_core::sdk::TopicRouteContext,
        record: interconnect_core::sdk::TopicEnvelope, active: &dyn Fn() -> bool) -> anyhow::Result<Option<ClipboardTopicAction>> {
        super::topic_handler::dispatch_record(topics, route, record, active)
    }
    fn handle_channel_request(&self, bytes: &[u8]) -> anyhow::Result<Option<ChannelResponse>> {
        OutboundClipboardHistory::handle_channel_request(self, bytes)
    }
}
