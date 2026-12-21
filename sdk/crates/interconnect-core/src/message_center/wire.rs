//! MessageCenter 静态数字与动态名称 Topic 的通用线路格式。
//!
//! 一条发布由 data_type=0 开头，后接一个或多个自描述记录：
//! `topic_id, (base_len << 4) | (sequence & 0x0f), base_data, compact_len, extend_data`。
//! 记录被 command-4 SyncNetworkingFrame / MessageCenterFrame.data 承载。
//! 此模块只解释线路边界，不解析具体业务的 baseData 或 extendData。

use crate::wire::sync_frame::{
        build_message_center_sync, parse_message_center_sync, sync_networking_frame,
        MessageCenterFrame, SyncCommand, SyncNetworkingFrame, MAX_MESSAGE_CENTER_DATA_LEN,
    };
use anyhow::{bail, Context};
use prost::Message;

pub const DYNAMIC_TOPIC_ID: u8 = 0xFE;
pub const HEADER_TOPIC_ID: u8 = 0xFF;
pub const MAX_STATIC_BASE_DATA_LEN: usize = 15;
pub const MAX_TOPIC_SEQUENCE: u8 = 15;
pub const NORMAL_MESSAGE_DATA_TYPE: u8 = 0;
const MAX_COMPACT_LENGTH: usize = 0x3FFF;
// 已验证的对端可能发送超过标准 14 位长度的接收帧；仅放宽接收上限。
const MAX_RX_COMPACT_LENGTH: usize = 20_480;
pub const MAX_RX_MESSAGE_CENTER_DATA_LEN: usize = MAX_RX_COMPACT_LENGTH + 32;

/// 已注册静态数字 Topic 的一条线路记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticTopicRecord {
    pub topic_id: u8,
    pub sequence: u8,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

/// 动态名称 Topic（线路 ID 0xFE）。直接形式的 baseData 承载名称，
/// 0xFF HeaderTopic 形式则从头记录获得名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicTopicRecord {
    pub sequence: u8,
    pub topic_name: String,
    pub extend_data: Vec<u8>,
}

/// MessageCenter 通用 Topic 记录：静态数字 ID 或动态名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicRecord {
    Static(StaticTopicRecord),
    Dynamic(DynamicTopicRecord),
}

impl TopicRecord {
    /// 构造动态名称记录；序号和名称在实际编码时验证。
    pub fn named(topic_name: &str, sequence: u8, extend_data: Vec<u8>) -> Self {
        Self::Dynamic(DynamicTopicRecord {
            sequence,
            topic_name: topic_name.to_owned(),
            extend_data,
        })
    }
}

/// 编码一个或多个直接 Topic 记录（静态 ID 或直接动态名称）。
pub fn encode_static_topic_message(records: &[StaticTopicRecord]) -> anyhow::Result<Vec<u8>> {
    if records.is_empty() {
        bail!("Xiaomi MessageCenter message contains no topic records");
    }

    let mut message = vec![NORMAL_MESSAGE_DATA_TYPE];
    for record in records {
        validate_record_fields(record)?;

        let extend_len = encode_compact_length(record.extend_data.len())?;
        let record_len = 2usize
            .checked_add(record.base_data.len())
            .and_then(|value| value.checked_add(extend_len.len()))
            .and_then(|value| value.checked_add(record.extend_data.len()))
            .context("Xiaomi MessageCenter topic-record length overflow")?;
        let new_message_len = message
            .len()
            .checked_add(record_len)
            .context("Xiaomi MessageCenter message length overflow")?;
        if new_message_len > MAX_MESSAGE_CENTER_DATA_LEN {
            bail!(
                "Xiaomi MessageCenter data is too large: {new_message_len} bytes (max {MAX_MESSAGE_CENTER_DATA_LEN})"
            );
        }

        message.push(record.topic_id);
        message.push(((record.base_data.len() as u8) << 4) | record.sequence);
        message.extend_from_slice(&record.base_data);
        message.extend_from_slice(&extend_len);
        message.extend_from_slice(&record.extend_data);
    }

    Ok(message)
}

/// 解码并验证所有记录，仅返回静态数字 Topic。
pub fn decode_static_topic_message(bytes: &[u8]) -> anyhow::Result<Vec<StaticTopicRecord>> {
    Ok(decode_topic_records(bytes)?
        .into_iter()
        .filter_map(|record| match record {
            TopicRecord::Static(record) => Some(record),
            TopicRecord::Dynamic(_) => None,
        })
        .collect())
}

/// 解码并验证所有 MessageCenter 记录，同时保留静态与动态 Topic。
pub fn decode_topic_records(bytes: &[u8]) -> anyhow::Result<Vec<TopicRecord>> {
    decode_topic_records_inner(bytes)
}

fn decode_topic_records_inner(bytes: &[u8]) -> anyhow::Result<Vec<TopicRecord>> {
    if bytes.is_empty() {
        bail!("Xiaomi MessageCenter data is empty");
    }
    if bytes.len() > MAX_RX_MESSAGE_CENTER_DATA_LEN {
        bail!(
            "Xiaomi MessageCenter data is too large: {} bytes (max {})",
            bytes.len(),
            MAX_RX_MESSAGE_CENTER_DATA_LEN
        );
    }
    if bytes[0] != NORMAL_MESSAGE_DATA_TYPE {
        bail!(
            "unsupported Xiaomi MessageCenter data type 0x{:02X}",
            bytes[0]
        );
    }

    let mut records = Vec::new();
    let mut offset = 1usize;
    let mut pending_header_topic_name: Option<String> = None;
    let mut has_header_topic = false;
    while offset < bytes.len() {
        if bytes.len() - offset < 2 {
            bail!("truncated Xiaomi MessageCenter topic-record header");
        }

        let topic_id = bytes[offset];
        let flags = bytes[offset + 1];
        offset += 2;

        validate_static_topic_id(topic_id)?;
        let base_len = (flags >> 4) as usize;
        let sequence = flags & 0x0F;
        if (topic_id != HEADER_TOPIC_ID && base_len == 0) || base_len > MAX_STATIC_BASE_DATA_LEN {
            bail!("Xiaomi static topic baseData length {base_len} is invalid");
        }
        let base_end = offset
            .checked_add(base_len)
            .context("Xiaomi MessageCenter baseData length overflow")?;
        if base_end > bytes.len() {
            bail!("truncated Xiaomi MessageCenter baseData");
        }
        let base_data = bytes[offset..base_end].to_vec();
        offset = base_end;

        let (extend_len, extend_prefix_len) = decode_compact_length(&bytes[offset..])
            .context("decode Xiaomi MessageCenter extendData length")?;
        offset = offset
            .checked_add(extend_prefix_len)
            .context("Xiaomi MessageCenter extendData offset overflow")?;
        let extend_end = offset
            .checked_add(extend_len)
            .context("Xiaomi MessageCenter extendData length overflow")?;
        if extend_end > bytes.len() {
            bail!("truncated Xiaomi MessageCenter extendData");
        }
        let extend_data = bytes[offset..extend_end].to_vec();
        offset = extend_end;

        if topic_id == HEADER_TOPIC_ID {
            has_header_topic = true;
            if extend_data.len() < 3 {
                bail!("truncated Xiaomi 0xFF HeaderTopic extendData");
            }
            let hdr_len = extend_data[1] as usize;
            if hdr_len < 2 || hdr_len >= extend_data.len() {
                bail!("invalid Xiaomi 0xFF HeaderTopic header length {hdr_len}");
            }
            let name_len = extend_data[hdr_len] as usize;
            let name_start = hdr_len + 1;
            let name_end = name_start
                .checked_add(name_len)
                .context("Xiaomi 0xFF HeaderTopic topic_name length overflow")?;
            if name_end > extend_data.len() {
                bail!("truncated Xiaomi 0xFF HeaderTopic topic_name");
            }
            validate_dynamic_topic_name(&extend_data[name_start..name_end])?;
            let topic_name = std::str::from_utf8(&extend_data[name_start..name_end])
                .unwrap()
                .to_string();
            pending_header_topic_name = Some(topic_name);
            continue;
        }

        let record = if topic_id == DYNAMIC_TOPIC_ID {
            let topic_name = if let Some(name) = pending_header_topic_name.take() {
                name
            } else {
                validate_dynamic_topic_name(&base_data)?;
                std::str::from_utf8(&base_data).unwrap().to_string()
            };
            TopicRecord::Dynamic(DynamicTopicRecord {
                sequence,
                topic_name,
                extend_data,
            })
        } else {
            let record = StaticTopicRecord {
                topic_id,
                sequence,
                base_data,
                extend_data,
            };
            validate_record_fields(&record)?;
            TopicRecord::Static(record)
        };
        records.push(record);
    }

    if records.is_empty() {
        bail!("Xiaomi MessageCenter message contains no topic records");
    }

    // 无 0xFF 头记录时重新编码，确保直接形式符合规范。
    if !has_header_topic {
        let canonical: Vec<StaticTopicRecord> = records
            .iter()
            .map(|record| match record {
                TopicRecord::Static(r) => r.clone(),
                TopicRecord::Dynamic(d) => StaticTopicRecord {
                    topic_id: DYNAMIC_TOPIC_ID,
                    sequence: d.sequence,
                    base_data: d.topic_name.as_bytes().to_vec(),
                    extend_data: d.extend_data.clone(),
                },
            })
            .collect();
        if bytes.len() <= MAX_MESSAGE_CENTER_DATA_LEN
            && canonical.iter().all(|r| r.extend_data.len() <= MAX_COMPACT_LENGTH)
            && encode_static_topic_message(&canonical)? != bytes
        {
            bail!("Xiaomi MessageCenter topic data is not canonical");
        }
    }

    Ok(records)
}

/// 解码标准同步帧；仅保留对已验证超长入站帧的兼容，不放宽发送长度。
pub fn decode_compatible_topic_sync_records(sync_bytes: &[u8]) -> anyhow::Result<Vec<TopicRecord>> {
    let topic_data = match parse_message_center_sync(sync_bytes) {
        Ok(data) => data,
        Err(_) if sync_bytes.len() <= MAX_RX_MESSAGE_CENTER_DATA_LEN + 16 => {
            let decoded = SyncNetworkingFrame::decode(sync_bytes)
                .context("decode Xiaomi MessageCenter sync frame")?;
            if decoded.encode_to_vec() != sync_bytes {
                bail!("Xiaomi MessageCenter sync frame is not canonical");
            }
            match (decoded.command, decoded.frame) {
                (
                    command,
                    Some(sync_networking_frame::Frame::MessageCenter(MessageCenterFrame { data })),
                ) if command == SyncCommand::SyncMessageCenter as i32
                    && !data.is_empty()
                    && data.len() <= MAX_RX_MESSAGE_CENTER_DATA_LEN =>
                {
                    data
                }
                _ => bail!("not a supported Xiaomi MessageCenter sync frame"),
            }
        }
        Err(err) => return Err(err),
    };
    decode_topic_records(&topic_data)
}

/// 生成包含通用静态 Topic 记录的 command-4 同步帧。
pub fn build_static_topic_sync(records: &[StaticTopicRecord]) -> anyhow::Result<Vec<u8>> {
    build_message_center_sync(&encode_static_topic_message(records)?)
}

pub(super) fn validate_dynamic_topic_name(name: &[u8]) -> anyhow::Result<()> {
    let name = std::str::from_utf8(name)
        .map_err(|_| anyhow::anyhow!("Xiaomi dynamic topic name is not UTF-8"))?;
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        bail!("Xiaomi dynamic topic name is invalid");
    }
    Ok(())
}

fn validate_record_fields(record: &StaticTopicRecord) -> anyhow::Result<()> {
    validate_static_topic_id(record.topic_id)?;
    if record.sequence > MAX_TOPIC_SEQUENCE {
        bail!(
            "Xiaomi MessageCenter topic sequence {} exceeds {MAX_TOPIC_SEQUENCE}",
            record.sequence
        );
    }
    if record.base_data.is_empty() || record.base_data.len() > MAX_STATIC_BASE_DATA_LEN {
        bail!(
            "Xiaomi static topic baseData length {} is invalid (expected 1..={MAX_STATIC_BASE_DATA_LEN})",
            record.base_data.len()
        );
    }
    if record.topic_id == DYNAMIC_TOPIC_ID {
        validate_dynamic_topic_name(&record.base_data)?;
    }
    Ok(())
}

fn validate_static_topic_id(topic_id: u8) -> anyhow::Result<()> {
    if topic_id == 0 {
        bail!("unsupported Xiaomi static topic ID 0x{topic_id:02X}");
    }
    Ok(())
}

/// 按已验证的 0xFF HeaderTopicConfig + 0xFE DynamicTopic 形式编码寻址动态记录。
///
/// 来源：原生 `libmicontinuity.so` 中 `MessageProtocolParser::PrependHeaderTopic`、
/// `TopicFormatProtocolToByteBuffer`、`AnalysisProtocolDataEx` 与 `NeedNotifyHyperDevice`：
/// 1. 0xFF 记录的 base_len 为 0，extendData 承载 MessageTopicHeaderFrame：
///    `[0x00, 0x02, topic_len, topic_bytes.., src_len, src_bytes.., dst_count, (dst_len, dst_bytes..)*]`。
/// 2. 0xFE 记录的 baseData 为 `[0x00]`，业务字节放在 extendData。
pub fn encode_addressed_dynamic_topic_message(
    record: &DynamicTopicRecord,
    src_device_id: &str,
    dst_device_ids: &[String],
) -> anyhow::Result<Vec<u8>> {
    validate_dynamic_topic_name(record.topic_name.as_bytes())?;
    if record.sequence > MAX_TOPIC_SEQUENCE {
        bail!("Xiaomi MessageCenter topic sequence exceeds {MAX_TOPIC_SEQUENCE}");
    }
    anyhow::ensure!(record.topic_name.len() <= u8::MAX as usize, "动态 Topic 名称超出头记录长度");
    anyhow::ensure!(src_device_id.len() <= u8::MAX as usize, "动态 Topic 来源 ID 过长");
    anyhow::ensure!(dst_device_ids.len() <= u8::MAX as usize && dst_device_ids.iter().all(|id| id.len() <= u8::MAX as usize), "动态 Topic 目标列表过长");
    let mut header_payload = Vec::with_capacity(32);
    header_payload.push(0x00);
    header_payload.push(0x02);
    header_payload.push(record.topic_name.len() as u8);
    header_payload.extend_from_slice(record.topic_name.as_bytes());
    header_payload.push(src_device_id.len() as u8);
    header_payload.extend_from_slice(src_device_id.as_bytes());
    header_payload.push(dst_device_ids.len() as u8);
    for dst in dst_device_ids {
        header_payload.push(dst.len() as u8);
        header_payload.extend_from_slice(dst.as_bytes());
    }
    let hdr_extend_len = encode_compact_length(header_payload.len())?;
    let body_extend_len = encode_compact_length(record.extend_data.len())?;

    let mut message = Vec::with_capacity(
        1 + 2 + hdr_extend_len.len() + header_payload.len() + 3 + body_extend_len.len() + record.extend_data.len(),
    );
    message.push(NORMAL_MESSAGE_DATA_TYPE);
    // 头记录 0xFF 无 baseData。
    message.push(HEADER_TOPIC_ID);
    message.push(record.sequence & 0x0F);
    message.extend_from_slice(&hdr_extend_len);
    message.extend_from_slice(&header_payload);
    // 0xFE 记录携带实际载荷。
    message.push(DYNAMIC_TOPIC_ID);
    message.push((1u8 << 4) | (record.sequence & 0x0F));
    message.push(0x00);
    message.extend_from_slice(&body_extend_len);
    message.extend_from_slice(&record.extend_data);
    anyhow::ensure!(message.len() <= MAX_MESSAGE_CENTER_DATA_LEN, "Xiaomi MessageCenter data is too large");
    Ok(message)
}

/// 0..126 使用单字节；127..16383 使用规范的 base-128 双字节形式。
fn encode_compact_length(value: usize) -> anyhow::Result<Vec<u8>> {
    if value > MAX_COMPACT_LENGTH {
        bail!("Xiaomi MessageCenter compact length {value} exceeds {MAX_COMPACT_LENGTH}");
    }
    if value < 127 {
        return Ok(vec![value as u8]);
    }
    Ok(vec![((value & 0x7F) as u8) | 0x80, (value >> 7) as u8])
}

fn decode_compact_length(bytes: &[u8]) -> anyhow::Result<(usize, usize)> {
    let first = *bytes
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing Xiaomi MessageCenter compact length"))?;
    if first & 0x80 == 0 {
        let value = first as usize;
        if value >= 127 {
            bail!("non-canonical one-byte Xiaomi MessageCenter compact length");
        }
        return Ok((value, 1));
    }

    let second = *bytes
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("truncated Xiaomi MessageCenter compact length"))?;
    if second & 0x80 != 0 {
        let third = *bytes
            .get(2)
            .ok_or_else(|| anyhow::anyhow!("truncated Xiaomi MessageCenter compact length"))?;
        if third & 0x80 != 0 {
            bail!("unsupported Xiaomi MessageCenter compact length wider than three bytes");
        }
        let value =
            ((first & 0x7F) as usize) | (((second & 0x7F) as usize) << 7) | ((third as usize) << 14);
        if value <= MAX_COMPACT_LENGTH || value > MAX_RX_COMPACT_LENGTH {
            bail!("non-canonical Xiaomi MessageCenter compact length {value}");
        }
        return Ok((value, 3));
    }
    let value = ((first & 0x7F) as usize) | ((second as usize) << 7);
    if value < 127 || value > MAX_COMPACT_LENGTH {
        bail!("non-canonical Xiaomi MessageCenter compact length {value}");
    }
    let canonical = encode_compact_length(value)?;
    if bytes.get(..canonical.len()) != Some(canonical.as_slice()) {
        bail!("non-canonical Xiaomi MessageCenter compact length");
    }
    Ok((value, canonical.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_static_and_direct_dynamic_records_use_same_canonical_format() {
        let records = [
            StaticTopicRecord { topic_id: 7, sequence: 3, base_data: vec![0x55], extend_data: b"a".to_vec() },
            StaticTopicRecord { topic_id: DYNAMIC_TOPIC_ID, sequence: 15, base_data: b"topic".to_vec(), extend_data: b"b".to_vec() },
        ];
        let bytes = encode_static_topic_message(&records).unwrap();
        assert_eq!(bytes, [
            0, 7, 0x13, 0x55, 1, b'a', 0xfe, 0x5f, b't', b'o', b'p', b'i', b'c', 1, b'b',
        ]);
        assert_eq!(decode_topic_records(&bytes).unwrap(), [
            TopicRecord::Static(records[0].clone()),
            TopicRecord::named("topic", 15, b"b".to_vec()),
        ]);
        assert_eq!(decode_static_topic_message(&bytes).unwrap(), [records[0].clone()]);
    }

    #[test]
    fn addressed_dynamic_header_preserves_native_two_record_layout() {
        let record = DynamicTopicRecord { sequence: 4, topic_name: "test".into(), extend_data: vec![0xaa, 0xbb] };
        let bytes = encode_addressed_dynamic_topic_message(&record, "src", &["dst".into()]).unwrap();
        assert_eq!(bytes, [
            0, 0xff, 4, 16, 0, 2, 4, b't', b'e', b's', b't', 3, b's', b'r', b'c', 1, 3, b'd', b's', b't',
            0xfe, 0x14, 0, 2, 0xaa, 0xbb,
        ]);
        assert_eq!(decode_topic_records(&bytes).unwrap(), [TopicRecord::Dynamic(record)]);
    }

    #[test]
    fn proven_oversize_receive_does_not_expand_send_length() {
        let extend = vec![b'x'; 20_480];
        let mut payload = vec![0, 7, 0x13, 0x55, 0x80, 0xa0, 0x01];
        payload.extend_from_slice(&extend);
        let sync = SyncNetworkingFrame {
            command: SyncCommand::SyncMessageCenter as i32,
            frame: Some(sync_networking_frame::Frame::MessageCenter(MessageCenterFrame { data: payload })),
            ..Default::default()
        }.encode_to_vec();
        let record = StaticTopicRecord { topic_id: 7, sequence: 3, base_data: vec![0x55], extend_data: extend };
        assert_eq!(decode_compatible_topic_sync_records(&sync).unwrap(), [TopicRecord::Static(record.clone())]);
        assert!(encode_static_topic_message(&[record]).is_err());
    }

    #[test]
    fn invalid_lengths_and_overflowing_addressed_identifiers_are_rejected() {
        assert!(decode_topic_records(&[0, 7, 0x11, 0x55, 127]).is_err());
        assert!(decode_topic_records(&[0, 7, 0x11, 0x55, 0x80, 0]).is_err());
        let record = DynamicTopicRecord { sequence: 1, topic_name: "a".repeat(256), extend_data: vec![] };
        assert!(encode_addressed_dynamic_topic_message(&record, "src", &[]).is_err());
    }
}
