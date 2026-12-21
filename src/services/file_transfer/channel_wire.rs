//! MiShare 专用文件元数据与业务标签解释；公共 TLV 原语由 SDK 提供。

use crate::continuity::channel_rpc::MAX_MISHARE_STREAM_FILE_LEN;
use interconnect_core::sdk::protocol::channel_rpc::decode_file_packet_fields;
use anyhow::{bail, Context};

pub(crate) struct ReceivedMiShareFileMetadata {
    pub(crate) packet_id: u32,
    pub(crate) content_len: usize,
    pub(crate) file_name: String,
    pub(crate) tag: String,
}

/// 解析互传的 `Packet::FromFile`（`T1.l` / `Packet.fromFileStream`）；长度 -1 时由请求提供，
/// MIME 可为空且字段 3 为任务标签。
pub(crate) fn parse_mishare_packet_file_metadata(
    bytes: &[u8],
    fallback_len: Option<usize>,
) -> anyhow::Result<ReceivedMiShareFileMetadata> {
    let fields = decode_file_packet_fields(bytes, 255)?;
    let raw_content_len = fields.raw_content_len;
    let content_len = if raw_content_len == u64::MAX || raw_content_len == 0 {
        fallback_len.unwrap_or(0)
    } else {
        usize::try_from(raw_content_len)?
    };
    if content_len == 0 || (content_len as u64) > MAX_MISHARE_STREAM_FILE_LEN {
        bail!("invalid Xiaomi MiShare file content length");
    }
    // 互传仍要求全部字符串是有效 UTF-8，即使不使用 MIME。
    let _content_type = std::str::from_utf8(fields.content_type)
        .context("Xiaomi MiShare file content type is not UTF-8")?;
    let file_name = String::from_utf8(fields.file_name.to_vec())
        .context("Xiaomi MiShare file name is not UTF-8")?;
    let tag = String::from_utf8(fields.tag.to_vec())
        .context("Xiaomi MiShare file tag is not UTF-8")?;
    Ok(ReceivedMiShareFileMetadata {
        packet_id: fields.packet_id,
        content_len,
        file_name,
        tag,
    })
}
