//! WLAN 剪贴板发布业务：先保存反向拉取所需内容，再生成普通 SDK Topic 载荷。

use super::history::StagedClipboardFile;
use super::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID;
use crate::continuity::channel_rpc::{ChannelStreamSource, ClipboardSessionSink};
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    topic::decode_compatible_topic_sync_records, TopicEnvelope, TopicKey,
};
use std::{
    io::{BufReader, Cursor, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 256 * 1024;
const MAX_TOTAL_THUMBNAIL_BYTES: usize = 768 * 1024;
const MAX_EXTERNAL_THUMB_DIM: u32 = 8192;
const MAX_EXTERNAL_THUMB_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct ClipboardFilePublication {
    pub(crate) path: PathBuf,
    pub(crate) file_name: String,
    pub(crate) mime_type: String,
    pub(crate) precomputed_thumbnail: Option<Vec<u8>>,
}

pub(crate) struct PreparedFiles(Vec<(String, String, ChannelStreamSource, Vec<u8>)>);

pub(crate) fn prepare_text(
    history: &dyn ClipboardSessionSink,
    text: &str,
) -> Result<TopicEnvelope> {
    topic_from_sync(history.prepare_text_for_command(0, text)?)
}

/// 逐个将待发布文件暂存为不可变磁盘快照（或无数据目录时的纯内存字节），
/// 并在单次迭代内完成受限缩略图生成后立即释放解码缓冲，避免多文件峰值叠加。
pub(crate) fn stage_files(
    staging_dir: Option<&Path>,
    immutable_roots: &[PathBuf],
    files: Vec<ClipboardFilePublication>,
) -> Result<PreparedFiles> {
    let _heavy = crate::host::memory::begin_heavy_work("clipboard_stage_files");
    ensure!((1..=7).contains(&files.len()), "剪贴板文件数量超出线路限制");
    let mut prepared = Vec::with_capacity(files.len());
    let mut thumbnail_bytes = 0usize;
    for item in files {
        let source = if let Some(dir) = staging_dir {
            StagedClipboardFile::stage_from_path(dir, &item.path, immutable_roots, MAX_FILE_BYTES)?
                .into_stream_source()
        } else {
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
            ChannelStreamSource::Bytes(Arc::from(bytes))
        };

        let remaining_budget = MAX_TOTAL_THUMBNAIL_BYTES.saturating_sub(thumbnail_bytes);
        let thumbnail = if let Some(precomputed) = item.precomputed_thumbnail {
            if precomputed.len() <= MAX_THUMBNAIL_BYTES && precomputed.len() <= remaining_budget {
                precomputed
            } else {
                Vec::new()
            }
        } else if item.mime_type.starts_with("image/") && remaining_budget > 0 {
            let thumb = match &source {
                ChannelStreamSource::Bytes(bytes) => image_thumbnail_from_bytes(bytes),
                ChannelStreamSource::File { path, len, .. } => {
                    image_thumbnail_from_file(path, *len)
                }
            };
            if thumb.len() <= remaining_budget {
                thumb
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        thumbnail_bytes += thumbnail.len();
        prepared.push((item.file_name, item.mime_type, source, thumbnail));
    }
    Ok(PreparedFiles(prepared))
}

pub(crate) fn prepare_files(
    history: &dyn ClipboardSessionSink,
    files: PreparedFiles,
) -> Result<TopicEnvelope> {
    let sync = history.prepare_stream_files_for_command(0, files.0)?;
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

fn external_image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_EXTERNAL_THUMB_DIM);
    limits.max_image_height = Some(MAX_EXTERNAL_THUMB_DIM);
    limits.max_alloc = Some(MAX_EXTERNAL_THUMB_ALLOC_BYTES);
    limits
}

fn encode_thumbnail_png(image: image::DynamicImage) -> Vec<u8> {
    let thumbnail = image.thumbnail(320, 320);
    drop(image);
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

fn image_thumbnail_from_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() <= MAX_THUMBNAIL_BYTES {
        if let Ok(reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
            if let Ok((w, h)) = reader.into_dimensions() {
                if w > 0 && h > 0 && w <= 320 && h <= 320 {
                    return bytes.to_vec();
                }
            }
        }
    }
    let Ok(mut reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return Vec::new();
    };
    reader.limits(external_image_decode_limits());
    let Ok(image) = reader.decode() else {
        return Vec::new();
    };
    encode_thumbnail_png(image)
}

pub(super) fn image_thumbnail_from_file(path: &Path, byte_len: usize) -> Vec<u8> {
    if byte_len <= MAX_THUMBNAIL_BYTES {
        return std::fs::read(path)
            .ok()
            .filter(|bytes| bytes.len() <= MAX_THUMBNAIL_BYTES)
            .map(|bytes| image_thumbnail_from_bytes(&bytes))
            .unwrap_or_default();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(mut reader) = image::ImageReader::new(BufReader::new(file)).with_guessed_format() else {
        return Vec::new();
    };
    reader.limits(external_image_decode_limits());
    let Ok(image) = reader.decode() else {
        return Vec::new();
    };
    encode_thumbnail_png(image)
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
                precomputed_thumbnail: None,
            });
        }
        let envelope = prepare_files(&history, stage_files(None, &[], inputs).unwrap()).unwrap();
        let published = message(&envelope);
        let sequence_id = i32::from(published.base.sequence_id);
        let ChannelResponse::File(file) = history.file_content_response(RequestFileContent {
            sequence_id,
            item_id: 1,
        }) else {
            panic!("文件流响应类型错误");
        };
        let mut received = Vec::new();
        file.open_reader().unwrap().read_to_end(&mut received).unwrap();
        assert_eq!(received.as_slice(), b"fixture-second");
        assert_eq!(file.file_name, "fixture-1.bin");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn small_file_with_large_dimensions_is_downsampled_and_bomb_is_rejected() {
        use image::codecs::png::PngEncoder;
        use image::{ExtendedColorType, ImageEncoder};

        // 1. 1920 × 1080 纯色 PNG 体积 < 256 KiB，必须下采样为 <= 320 × 320，而非原图直通。
        let rgba = vec![0x33u8; 1920 * 1080 * 4];
        let mut hd_png = Vec::new();
        PngEncoder::new(&mut hd_png)
            .write_image(&rgba, 1920, 1080, ExtendedColorType::Rgba8)
            .unwrap();
        assert!(hd_png.len() < MAX_THUMBNAIL_BYTES);
        let thumb = image_thumbnail_from_bytes(&hd_png);
        assert!(!thumb.is_empty());
        let (tw, th) = image::ImageReader::with_format(Cursor::new(&thumb), image::ImageFormat::Png)
            .into_dimensions()
            .unwrap();
        assert_eq!((tw, th), (320, 180));

        // 2. 10000 × 10000 超限 PNG（超 8192 × 8192 与 64 MiB Limits）必须安全返回空缩略图。
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc: u32 = 0xffff_ffff;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            !crc
        }
        fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(chunk_type);
            out.extend_from_slice(data);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }
        let mut bomb = Vec::with_capacity(69);
        bomb.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&10_000u32.to_be_bytes());
        ihdr.extend_from_slice(&10_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut bomb, b"IHDR", &ihdr);
        push_chunk(&mut bomb, b"IDAT", &[]);
        push_chunk(&mut bomb, b"IEND", &[]);
        assert_eq!(
            image::ImageReader::with_format(Cursor::new(&bomb), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (10_000, 10_000)
        );
        assert!(image_thumbnail_from_bytes(&bomb).is_empty());
    }
}
