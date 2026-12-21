//! WLAN 剪贴板发布业务：先保存反向拉取所需内容，再生成普通 SDK Topic 载荷。

use super::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID;
use crate::continuity::channel_rpc::ClipboardSessionSink;
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    topic::decode_compatible_topic_sync_records, TopicEnvelope, TopicKey,
};
use std::{
    io::{Cursor, Read},
    path::PathBuf,
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 256 * 1024;
const MAX_TOTAL_THUMBNAIL_BYTES: usize = 768 * 1024;

pub(crate) struct ClipboardFilePublication {
    pub(crate) path: PathBuf,
    pub(crate) file_name: String,
    pub(crate) mime_type: String,
}

pub(crate) struct PreparedFiles(Vec<(String, String, Vec<u8>, Vec<u8>)>);

pub(crate) fn prepare_text(
    history: &dyn ClipboardSessionSink,
    text: &str,
) -> Result<TopicEnvelope> {
    topic_from_sync(history.prepare_text_for_command(0, text)?)
}

/// 文件 I/O 在代次提交锁外执行，读取上限防止文件在元数据检查之后增长造成无界分配。
pub(crate) fn read_files(files: Vec<ClipboardFilePublication>) -> Result<PreparedFiles> {
    ensure!((1..=7).contains(&files.len()), "剪贴板文件数量超出线路限制");
    let mut prepared = Vec::with_capacity(files.len());
    let mut thumbnail_bytes = 0usize;
    for item in files {
        let file = std::fs::File::open(&item.path).context("打开剪贴板文件")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && (1..=MAX_FILE_BYTES).contains(&metadata.len()),
            "剪贴板文件大小或类型无效"
        );
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= MAX_FILE_BYTES,
            "剪贴板文件在读取时变化"
        );
        let mut thumbnail = if item.mime_type.starts_with("image/") {
            image_thumbnail(&bytes)
        } else {
            Vec::new()
        };
        if thumbnail_bytes.saturating_add(thumbnail.len()) > MAX_TOTAL_THUMBNAIL_BYTES {
            thumbnail.clear();
        }
        thumbnail_bytes += thumbnail.len();
        prepared.push((item.file_name, item.mime_type, bytes, thumbnail));
    }
    Ok(PreparedFiles(prepared))
}

pub(crate) fn prepare_files(
    history: &dyn ClipboardSessionSink,
    files: PreparedFiles,
) -> Result<TopicEnvelope> {
    let mut files = files.0;
    let sync = if files.len() == 1 {
        let (name, mime, data, thumbnail) = files.pop().unwrap();
        history.prepare_file_for_command(0, &mime, &name, data, thumbnail)?
    } else {
        history.prepare_files_for_command(0, files)?
    };
    topic_from_sync(sync)
}

fn topic_from_sync(sync: Vec<u8>) -> Result<TopicEnvelope> {
    let mut records = decode_compatible_topic_sync_records(&sync)?;
    ensure!(records.len() == 1, "剪贴板发布必须生成一条静态 Topic");
    let envelope = TopicEnvelope::from(records.pop().unwrap());
    ensure!(
        envelope.key == TopicKey::Static(u32::from(UNIVERSAL_CLIPBOARD_TOPIC_ID)),
        "剪贴板发布主题不匹配"
    );
    Ok(envelope)
}

fn image_thumbnail(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() <= MAX_THUMBNAIL_BYTES {
        return bytes.to_vec();
    }
    let Ok(image) = image::load_from_memory(bytes) else {
        return Vec::new();
    };
    let thumbnail = image.thumbnail(320, 320);
    let mut encoded = Cursor::new(Vec::new());
    if thumbnail
        .write_to(&mut encoded, image::ImageFormat::Png)
        .is_ok()
        && encoded.get_ref().len() <= MAX_THUMBNAIL_BYTES
    {
        encoded.into_inner()
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::channel_rpc::{
        channel_message, ChannelResponse, RequestFileContent, RequestTextContent, TEXT_MIME_CODE,
    };
    use crate::services::clipboard::{
        history::OutboundClipboardHistory,
        topic_payload::{MessageDataPayload, TopicMessage, INLINE_TEXT_LIMIT_BYTES},
    };

    fn message(envelope: &TopicEnvelope) -> TopicMessage {
        TopicMessage::from_message_data(&MessageDataPayload {
            base_data: envelope.base_data.clone(),
            extend_data: envelope.extend_data.clone(),
        })
        .unwrap()
    }

    #[test]
    fn long_text_history_is_committed_before_its_topic_is_available() {
        let history = OutboundClipboardHistory::new();
        let text = "x".repeat(INLINE_TEXT_LIMIT_BYTES + 1);
        let first = prepare_text(&history, &text).unwrap();
        let second = prepare_text(&history, "fixture-later").unwrap();
        assert_eq!(second.sequence, (first.sequence + 1) % 16);
        let published = message(&first);
        assert!(published.get_text().is_none());
        let response = history.text_response(RequestTextContent {
            sequence_id: i32::from(published.base.sequence_id),
            item_id: 0,
            mime_type: TEXT_MIME_CODE,
        });
        let Some(channel_message::Body::ResponseTextContent(response)) = response.body else {
            panic!("文本历史响应类型错误");
        };
        assert_eq!(response.response_status, 0);
        assert_eq!(response.text_content, text);
    }

    #[test]
    fn file_topic_uses_same_items_as_reverse_stream_history() {
        let root =
            std::env::temp_dir().join(format!("clipboard-publication-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let history = OutboundClipboardHistory::new();
        let mut inputs = Vec::new();
        for (index, data) in [b"fixture-first".as_slice(), b"fixture-second".as_slice()]
            .into_iter()
            .enumerate()
        {
            let path = root.join(format!("fixture-{index}.bin"));
            std::fs::write(&path, data).unwrap();
            inputs.push(ClipboardFilePublication {
                file_name: format!("fixture-{index}.bin"),
                path,
                mime_type: "application/octet-stream".into(),
            });
        }
        let envelope = prepare_files(&history, read_files(inputs).unwrap()).unwrap();
        let published = message(&envelope);
        let sequence_id = i32::from(published.base.sequence_id);
        let ChannelResponse::File(file) = history.file_content_response(RequestFileContent {
            sequence_id,
            item_id: 1,
        }) else {
            panic!("文件流响应类型错误");
        };
        assert_eq!(file.data.as_ref(), b"fixture-second");
        assert_eq!(file.file_name, "fixture-1.bin");
        let _ = std::fs::remove_dir_all(root);
    }
}
