//! MiShare 专用文件元数据与业务标签解释；公共 TLV 原语由 SDK 提供。

use crate::continuity::channel_rpc::{
    parse_tlv_bytes, parse_tlv_u32, parse_tlv_u64, FILE_PACKET_SECURITY_ENABLED, FILE_PACKET_TYPE,
    MAX_MISHARE_STREAM_FILE_LEN,
};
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
    if bytes.len() < 80 || bytes.len() > 100 + 255 + 1024 + 255 {
        bail!("invalid Xiaomi MiShare Packet::FromFile length");
    }
    let root_len = usize::try_from(u32::from_be_bytes(bytes[4..8].try_into().unwrap()))?;
    let node_len = usize::try_from(u32::from_be_bytes(bytes[14..18].try_into().unwrap()))?;
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || root_len != bytes.len() - 8
        || bytes[8..10] != FILE_PACKET_TYPE.to_be_bytes()
        || bytes[10..14] != [0x01, 0x00, 0x00, FILE_PACKET_TYPE as u8]
        || node_len != bytes.len() - 18
    {
        bail!("invalid Xiaomi MiShare Packet::FromFile envelope");
    }

    let mut offset = 18usize;
    let packet_id = parse_tlv_u32(bytes, &mut offset, 0)?;
    if parse_tlv_u32(bytes, &mut offset, 1)? != FILE_PACKET_SECURITY_ENABLED {
        bail!("invalid Xiaomi MiShare file security marker");
    }
    if bytes.get(offset..offset + 4) != Some(&[0x01, 0x01, 0, 2][..]) {
        bail!("invalid Xiaomi MiShare file payload choice");
    }
    let choice_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset + 4..offset + 8)
            .context("truncated Xiaomi MiShare file choice length")?
            .try_into()
            .unwrap(),
    ))?;
    if choice_len != bytes.len().saturating_sub(offset + 8) {
        bail!("invalid Xiaomi MiShare file choice length");
    }
    offset += 8;
    if bytes.get(offset..offset + 6) != Some(&[0, 0, 0x01, 0, 0, 0][..]) {
        bail!("invalid Xiaomi MiShare file choice alternative");
    }
    offset += 6;
    let fields_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset..offset + 4)
            .context("truncated Xiaomi MiShare file fields length")?
            .try_into()
            .unwrap(),
    ))?;
    offset += 4;
    if fields_len != bytes.len().saturating_sub(offset) {
        bail!("invalid Xiaomi MiShare file fields length");
    }

    let raw_content_len = parse_tlv_u64(bytes, &mut offset, 0)?;
    let content_len = if raw_content_len == u64::MAX || raw_content_len == 0 {
        fallback_len.unwrap_or(0)
    } else {
        usize::try_from(raw_content_len)?
    };
    if content_len == 0 || (content_len as u64) > MAX_MISHARE_STREAM_FILE_LEN {
        bail!("invalid Xiaomi MiShare file content length");
    }
    // 即使业务不使用 content_type，也必须消耗并校验 UTF-8，保持后续 TLV 偏移准确。
    let _content_type = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 1, 255)?.to_vec())
        .context("Xiaomi MiShare file content type is not UTF-8")?;
    let file_name = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 2, 1024)?.to_vec())
        .context("Xiaomi MiShare file name is not UTF-8")?;
    let tag = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 3, 255)?.to_vec())
        .context("Xiaomi MiShare file tag is not UTF-8")?;
    if offset != bytes.len() {
        bail!("invalid Xiaomi MiShare trailing file metadata");
    }
    Ok(ReceivedMiShareFileMetadata {
        packet_id,
        content_len,
        file_name,
        tag,
    })
}
