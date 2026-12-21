//! 小米/Google 动态照片（`MotionPhoto` / `MicroVideo`）与小米笔记（`.note`）解析及后处理提取器。
//!
//! 协议与解析规则对应 macOS `HyperConnectSDK.framework`：
//! - `MotionPhotoParser`（`LivePhotoConverter.mm` 中 `0x9a2508..0x9a3500`）
//! - `note::NoteData`（`note.pb.cc`，`0x9a4f7c`）与 `HCTransferNoteManager`

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use prost::Message;
use tracing::{debug, info};

/// 小米笔记传输载荷 `note.NoteData`（对应 `lyra/transfer/proto/note/note.pb.cc`）。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct NoteData {
    #[prost(string, tag = "1")]
    pub mime_type: String,
    #[prost(string, tag = "2")]
    pub content: String,
}

impl NoteData {
    pub const MIME_TEXT_NOTE: &'static str = "vnd.android.cursor.item/text_note";

    pub fn new_text_note(content: impl Into<String>) -> Self {
        Self {
            mime_type: Self::MIME_TEXT_NOTE.to_string(),
            content: content.into(),
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    pub fn decode_slice(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes).context("Failed to decode note.NoteData")
    }
}

/// 从小米/Google 动态照片 XMP 元数据块中解析出的内嵌视频偏移信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionPhotoVideoLayout {
    /// GCamera Container Directory 格式（`Item:Mime="video/mp4"`、`Item:Length`、`Item:Padding`）。
    ContainerItem { length: usize, padding: usize },
    /// 旧版 GCamera `GCamera:MicroVideoOffset` 尾部偏移格式。
    MicroVideoOffset { offset: usize },
}

impl MotionPhotoVideoLayout {
    /// 在总长度为 `total_len` 字节的文件中计算内嵌 MP4 的 `(起始偏移, 字节长度)`。
    pub fn resolve_range(&self, total_len: usize) -> Option<(usize, usize)> {
        match *self {
            Self::ContainerItem { length, padding } => {
                if length == 0 {
                    return None;
                }
                let tail = length.checked_add(padding)?;
                if tail >= total_len {
                    return None;
                }
                Some((total_len - tail, length))
            }
            Self::MicroVideoOffset { offset } => {
                if offset == 0 || offset >= total_len {
                    return None;
                }
                Some((total_len - offset, offset))
            }
        }
    }
}

/// 从小米动态照片 JPEG 中分离出的静态图片与内嵌 MP4 视频数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMotionPhoto {
    pub layout: MotionPhotoVideoLayout,
    pub jpeg_bytes: Vec<u8>,
    pub mp4_bytes: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

fn extract_attr_digits_after(text: &str, attr_prefix: &str) -> Option<usize> {
    let idx = text.find(attr_prefix)?;
    let rest = &text[idx + attr_prefix.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<usize>().ok()
}

/// 从 `<x:xmpmeta>...</x:xmpmeta>` UTF-8 块中解析 `Item:Mime="video/mp4"` 的 `Item:Length`/`Item:Padding`
/// 或 `GCamera:MicroVideoOffset`，对应 `+[MotionPhotoParser parseVideoInfoFromXMP:]`。
pub fn parse_video_info_from_xmp(xmp: &str) -> Option<MotionPhotoVideoLayout> {
    // 1. Container:Item 格式（主路径与自闭合标签变体）
    if let Some(mime_pos) = xmp.find("Item:Mime=\"video/mp4\"") {
        // 主路径：属性位于 Item:Mime="video/mp4" 之后
        let tail = &xmp[mime_pos..];
        let tail_scope = tail
            .find("</Container:Item>")
            .or_else(|| tail.find("/>"))
            .map(|end| &tail[..end])
            .unwrap_or(tail);
        if let Some(length) = extract_attr_digits_after(tail_scope, "Item:Length=\"") {
            if length > 0 {
                let padding =
                    extract_attr_digits_after(tail_scope, "Item:Padding=\"").unwrap_or(0);
                return Some(MotionPhotoVideoLayout::ContainerItem { length, padding });
            }
        }

        // 变体路径：`<Container:Item ... Item:Mime="video/mp4" ... />` 中 Item:Length 位于 Item:Mime 之前
        let prefix = &xmp[..mime_pos];
        if let Some(tag_start) = prefix.rfind("<Container:Item") {
            let from_tag = &xmp[tag_start..];
            let elem_end = from_tag
                .find("/>")
                .or_else(|| from_tag.find("</Container:Item>"))
                .unwrap_or(from_tag.len());
            let elem = &from_tag[..elem_end];
            if let Some(length) = extract_attr_digits_after(elem, "Item:Length=\"") {
                if length > 0 {
                    let padding = extract_attr_digits_after(elem, "Item:Padding=\"").unwrap_or(0);
                    return Some(MotionPhotoVideoLayout::ContainerItem { length, padding });
                }
            }
        }
    }

    // 2. 回退路径：GCamera:MicroVideoOffset="(\d+)"
    if let Some(offset) = extract_attr_digits_after(xmp, "GCamera:MicroVideoOffset=\"") {
        if offset > 0 {
            return Some(MotionPhotoVideoLayout::MicroVideoOffset { offset });
        }
    }

    None
}

/// 检查字节流是否以合法的 ISO BMFF / MP4 `ftyp` Box 头起始。
pub fn is_valid_mp4_stream(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[4..8] == b"ftyp"
}

/// 从小米/Google 动态照片字节缓冲中提取静态 JPEG 与内嵌 MP4 视频。
pub fn extract_motion_photo_from_bytes(data: &[u8]) -> Result<Option<ExtractedMotionPhoto>> {
    const XMP_START: &[u8] = b"<x:xmpmeta";
    const XMP_END: &[u8] = b"</x:xmpmeta>";

    let mut search_from = 0;
    while let Some(start) = find_subslice(data, XMP_START, search_from) {
        let Some(end_tag) = find_subslice(data, XMP_END, start) else {
            break;
        };
        let end = end_tag + XMP_END.len();
        search_from = end;

        let xmp_str = String::from_utf8_lossy(&data[start..end]);
        let Some(layout) = parse_video_info_from_xmp(&xmp_str) else {
            continue;
        };
        let Some((video_start, video_len)) = layout.resolve_range(data.len()) else {
            bail!("MotionPhoto XMP video range out of bounds");
        };
        let mp4_slice = &data[video_start..video_start + video_len];
        if !is_valid_mp4_stream(mp4_slice) {
            bail!("MotionPhoto embedded video stream does not start with an MP4 ftyp box");
        }
        return Ok(Some(ExtractedMotionPhoto {
            layout,
            jpeg_bytes: data[..video_start].to_vec(),
            mp4_bytes: mp4_slice.to_vec(),
        }));
    }
    Ok(None)
}

/// 检查新落盘的接收文件；若为包含内嵌视频的 JPEG 动态照片，则在同目录写出伴生 `<stem>_motion.mp4` 并返回其路径。
pub fn postprocess_received_file(path: &Path) -> Option<PathBuf> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    if !matches!(ext.as_str(), "jpg" | "jpeg") {
        return None;
    }

    let mut file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    // 动态照片文件体积合理范围：128 B 至 128 MiB
    if metadata.len() < 128 || metadata.len() > 128 * 1024 * 1024 {
        return None;
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut data).ok()?;

    let extracted = match extract_motion_photo_from_bytes(&data) {
        Ok(Some(res)) => res,
        Ok(None) => return None,
        Err(err) => {
            debug!(path = %path.display(), ?err, "Skipped invalid MotionPhoto candidate");
            return None;
        }
    };

    let parent = path.parent()?;
    let stem = path.file_stem()?.to_string_lossy();
    let mut mp4_path = parent.join(format!("{stem}_motion.mp4"));
    let mut counter = 1u32;
    while mp4_path.exists() {
        mp4_path = parent.join(format!("{stem}_motion ({counter}).mp4"));
        counter += 1;
    }

    if let Err(err) = std::fs::write(&mp4_path, &extracted.mp4_bytes) {
        debug!(path = %mp4_path.display(), ?err, "Failed to write extracted MotionPhoto MP4");
        return None;
    }

    info!(
        photo = %path.display(),
        video = %mp4_path.display(),
        video_bytes = extracted.mp4_bytes.len(),
        "Extracted embedded MP4 video from received Xiaomi MotionPhoto"
    );
    Some(mp4_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mp4_bytes() -> Vec<u8> {
        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&20u32.to_be_bytes());
        mp4.extend_from_slice(b"ftypmp42");
        mp4.extend_from_slice(&[0u8; 32]);
        mp4
    }

    #[test]
    fn extracts_motion_photo_with_gcamera_micro_video_offset() {
        let mp4 = sample_mp4_bytes();
        let xmp = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:Description GCamera:MicroVideo="1" GCamera:MicroVideoOffset="{}"/></x:xmpmeta>"#,
            mp4.len()
        );
        let mut jpeg = b"\xFF\xD8\xFF\xE1".to_vec();
        jpeg.extend_from_slice(xmp.as_bytes());
        jpeg.extend_from_slice(b"\xFF\xD9");
        let original_jpeg = jpeg.clone();

        let mut combined = jpeg;
        combined.extend_from_slice(&mp4);

        let extracted = extract_motion_photo_from_bytes(&combined)
            .expect("parse ok")
            .expect("is motion photo");
        assert_eq!(
            extracted.layout,
            MotionPhotoVideoLayout::MicroVideoOffset { offset: mp4.len() }
        );
        assert_eq!(extracted.jpeg_bytes, original_jpeg);
        assert_eq!(extracted.mp4_bytes, mp4);
    }

    #[test]
    fn extracts_motion_photo_with_container_item_and_padding() {
        let mp4 = sample_mp4_bytes();
        let padding = 4usize;
        let xmp = format!(
            r#"<x:xmpmeta><Container:Directory><rdf:Seq><rdf:li><Container:Item Item:Semantic="Primary" Item:Mime="image/jpeg"/></rdf:li><rdf:li><Container:Item Item:Length="{}" Item:Mime="video/mp4" Item:Padding="{}"/></rdf:li></rdf:Seq></Container:Directory></x:xmpmeta>"#,
            mp4.len(),
            padding
        );
        let mut jpeg = b"\xFF\xD8\xFF\xE1".to_vec();
        jpeg.extend_from_slice(xmp.as_bytes());
        jpeg.extend_from_slice(b"\xFF\xD9");
        let original_jpeg = jpeg.clone();

        let mut combined = jpeg;
        combined.extend_from_slice(&mp4);
        combined.extend_from_slice(&vec![0u8; padding]);

        let extracted = extract_motion_photo_from_bytes(&combined)
            .expect("parse ok")
            .expect("is motion photo");
        assert_eq!(
            extracted.layout,
            MotionPhotoVideoLayout::ContainerItem {
                length: mp4.len(),
                padding
            }
        );
        assert_eq!(extracted.jpeg_bytes, original_jpeg);
        assert_eq!(extracted.mp4_bytes, mp4);
    }

    #[test]
    fn note_data_protobuf_roundtrip() {
        let note = NoteData::new_text_note("小米便签跨端内容");
        let encoded = note.encode_to_vec();
        let decoded = NoteData::decode_slice(&encoded).expect("decode NoteData");
        assert_eq!(decoded, note);
    }
}
