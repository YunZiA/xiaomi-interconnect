//! Xiaomi MessageCenter static-topic wire protocol.
//!
//! Xiaomi transports a normal MessageCenter publication with one leading data
//! type byte followed by one or more self-delimiting topic records:
//!
//! ```text
//! data_type: u8 = 0
//! repeated static_topic_record {
//!   topic_id: u8
//!   topic_flags: u8 = (base_data_len << 4) | (sequence & 0x0f)
//!   base_data: [u8; base_data_len]
//!   compact_len(extend_data)
//!   extend_data: [u8]
//! }
//! ```
//!
//! The resulting bytes are placed in `MessageCenterFrame.data`, wrapped in a
//! command-4 `SyncNetworkingFrame`, then prefixed with payload module `1`.
//! This module implements only static topic IDs. Dynamic topic ID `0xfe` has an
//! additional name-bearing shape and remains deliberately unsupported.

use super::topic_payload::{MessageDataPayload, TopicMessage, ADVANCED_TEXT_THRESHOLD_BYTES};
use crate::continuity::wire::{
    logical_channel::{decode_typed_module_payload, encode_typed_module_payload, PayloadModule},
    sync_frame::{
        build_message_center_sync, parse_message_center_sync, sync_networking_frame,
        MessageCenterFrame, SyncCommand, SyncNetworkingFrame, MAX_MESSAGE_CENTER_DATA_LEN,
    },
};
use anyhow::{bail, Context};
use prost::Message;

pub const UNIVERSAL_CLIPBOARD_TOPIC_ID: u8 = 2;
pub const RELAY_TOPIC_ID: u8 = 3;
pub const DYNAMIC_TOPIC_ID: u8 = 0xFE;
pub const HEADER_TOPIC_ID: u8 = 0xFF;
pub const MAX_STATIC_BASE_DATA_LEN: usize = 15;
pub const MAX_TOPIC_SEQUENCE: u8 = 15;
pub const NORMAL_MESSAGE_DATA_TYPE: u8 = 0;
const MAX_COMPACT_LENGTH: usize = 0x3FFF;
const MAX_RX_COMPACT_LENGTH: usize = ADVANCED_TEXT_THRESHOLD_BYTES;
const MAX_RX_MESSAGE_CENTER_DATA_LEN: usize = ADVANCED_TEXT_THRESHOLD_BYTES + 32;

/// One configured/static MessageCenter topic record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticTopicRecord {
    pub topic_id: u8,
    pub sequence: u8,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

/// One dynamic (name-bearing) MessageCenter topic record.
///
/// Dynamic records carry `topic_id = 0xFE` and publish the UTF-8 topic name in
/// `base_data` (matching the `notifi_trans` named-topic form Xiaomi emits over
/// `PublisherManager.publish`). The 15-byte static baseData bound still holds;
/// Xiaomi topic names are short ASCII identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicTopicRecord {
    pub sequence: u8,
    pub topic_name: String,
    pub extend_data: Vec<u8>,
}

/// Topic record decoded from a MessageCenter module message: either a static
/// numeric topic or a named dynamic topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicRecord {
    Static(StaticTopicRecord),
    Dynamic(DynamicTopicRecord),
}

impl TopicRecord {
    /// Build a named dynamic record for `topic_name` (e.g. `"notifi_trans"`).
    pub fn named(topic_name: &str, sequence: u8, extend_data: Vec<u8>) -> Self {
        Self::Dynamic(DynamicTopicRecord {
            sequence,
            topic_name: topic_name.to_owned(),
            extend_data,
        })
    }
}

/// A validated `universalClipboard` publication extracted from a logical
/// Xiaomi module payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniversalClipboardMessage {
    /// MessageCenter's four-bit per-topic sequence number.
    pub topic_sequence: u8,
    /// Clipboard-specific `baseData` and `extendData` arrays.
    pub payload: MessageDataPayload,
}

/// Encode one or more static MessageCenter topic records.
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

/// Decode and strictly validate all static MessageCenter records.
pub fn decode_static_topic_message(bytes: &[u8]) -> anyhow::Result<Vec<StaticTopicRecord>> {
    Ok(decode_topic_records(bytes)?
        .into_iter()
        .filter_map(|record| match record {
            TopicRecord::Static(record) => Some(record),
            TopicRecord::Dynamic(_) => None,
        })
        .collect())
}

/// Decode and strictly validate all MessageCenter records, retaining both
/// static numeric topics and `0xFE` dynamic named topics.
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

    // Re-encode for the canonical roundtrip check when no 0xFF header topic was present.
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

/// Build the command-4 MessageCenter sync-frame body for one
/// `universalClipboard` publication.
///
/// This is the form used after a caller has already selected logical payload
/// module `MessageCenter`. It does not include the module byte, NetBus logical
/// framing, D2D encryption, KCP, or UDP transport.
pub fn build_universal_clipboard_sync_frame(
    topic_sequence: u8,
    payload: &MessageDataPayload,
) -> anyhow::Result<Vec<u8>> {
    // Validate clipboard-specific MIME and base/extend semantics first.
    TopicMessage::from_message_data(payload).context("validate universalClipboard payload")?;

    let topic_data = encode_static_topic_message(&[StaticTopicRecord {
        topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
        sequence: topic_sequence,
        base_data: payload.base_data.clone(),
        extend_data: payload.extend_data.clone(),
    }])?;
    build_message_center_sync(&topic_data)
}

/// Parse a command-4 MessageCenter sync-frame body and extract the
/// `universalClipboard` publication record.
pub fn parse_universal_clipboard_sync_frame(
    sync_bytes: &[u8],
) -> anyhow::Result<UniversalClipboardMessage> {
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
    let records = decode_static_topic_message(&topic_data)?;
    let record = records
        .into_iter()
        .find(|r| r.topic_id == UNIVERSAL_CLIPBOARD_TOPIC_ID)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "expected universalClipboard topic ID {UNIVERSAL_CLIPBOARD_TOPIC_ID} in MessageCenter frame"
            )
        })?;
    let payload = MessageDataPayload {
        base_data: record.base_data,
        extend_data: record.extend_data,
    };
    TopicMessage::from_message_data(&payload).context("validate universalClipboard payload")?;

    Ok(UniversalClipboardMessage {
        topic_sequence: record.sequence,
        payload,
    })
}

/// Build the complete logical payload delivered to Xiaomi's authenticated
/// `universalClipboard` service. This does not include NetBus logical/physical
/// framing, encryption, KCP, or UDP transport.
pub fn build_universal_clipboard_logical_payload(
    topic_sequence: u8,
    payload: &MessageDataPayload,
) -> anyhow::Result<Vec<u8>> {
    let sync_frame = build_universal_clipboard_sync_frame(topic_sequence, payload)?;
    encode_typed_module_payload(PayloadModule::MessageCenter, &sync_frame)
}

/// Parse a complete logical module payload for `universalClipboard`.
pub fn parse_universal_clipboard_logical_payload(
    bytes: &[u8],
) -> anyhow::Result<UniversalClipboardMessage> {
    let (module, sync_bytes) = decode_typed_module_payload(bytes)?;
    if module != PayloadModule::MessageCenter {
        bail!("Xiaomi logical payload is not a MessageCenter module");
    }
    parse_universal_clipboard_sync_frame(sync_bytes)
}

fn validate_dynamic_topic_name(name: &[u8]) -> anyhow::Result<()> {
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
/// Encode one dynamic (named) topic record into a MessageCenter module message.
///
/// The topic name is published in `base_data` with `topic_id = 0xFE`.
pub fn encode_dynamic_topic_message(record: &DynamicTopicRecord) -> anyhow::Result<Vec<u8>> {
    if record.topic_name.is_empty() || record.topic_name.len() > MAX_STATIC_BASE_DATA_LEN {
        bail!(
            "Xiaomi dynamic topic name length {} is invalid (1..={MAX_STATIC_BASE_DATA_LEN})",
            record.topic_name.len()
        );
    }
    if record.sequence > MAX_TOPIC_SEQUENCE {
        bail!("Xiaomi MessageCenter topic sequence exceeds {MAX_TOPIC_SEQUENCE}");
    }
    let static_like = StaticTopicRecord {
        topic_id: DYNAMIC_TOPIC_ID,
        sequence: record.sequence,
        base_data: record.topic_name.as_bytes().to_vec(),
        extend_data: record.extend_data.clone(),
    };
    encode_static_topic_message(&[static_like])
}

/// Encode one dynamic (named) topic record using Xiaomi's native `0xFF`
/// (`HeaderTopicConfig`) + `0xFE` (`DynamicTopic`) two-record wire format.
///
/// Native `libmicontinuity.so` (`MessageProtocolParser::PrependHeaderTopic` +
/// `TopicFormatProtocolToByteBuffer` / `AnalysisProtocolDataEx` /
/// `NeedNotifyHyperDevice`) requires:
/// 1. Record `0xFF` (`base_len = 0`) carrying `MessageTopicHeaderFrame`:
///    `[0x00, 0x02, topic_len, topic_bytes.., src_len, src_bytes.., dst_count, (dst_len, dst_bytes..)*]`
/// 2. Record `0xFE` (`base_data = [0x00]`) carrying the payload in `extend_data`.
pub fn encode_addressed_dynamic_topic_message(
    record: &DynamicTopicRecord,
    src_device_id: &str,
    dst_device_ids: &[String],
) -> anyhow::Result<Vec<u8>> {
    validate_dynamic_topic_name(record.topic_name.as_bytes())?;
    if record.sequence > MAX_TOPIC_SEQUENCE {
        bail!("Xiaomi MessageCenter topic sequence exceeds {MAX_TOPIC_SEQUENCE}");
    }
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
    // Record 1: 0xFF HeaderTopic (base_len = 0)
    message.push(HEADER_TOPIC_ID);
    message.push(record.sequence & 0x0F);
    message.extend_from_slice(&hdr_extend_len);
    message.extend_from_slice(&header_payload);
    // Record 2: 0xFE DynamicTopic (base_data = [0x00])
    message.push(DYNAMIC_TOPIC_ID);
    message.push((1u8 << 4) | (record.sequence & 0x0F));
    message.push(0x00);
    message.extend_from_slice(&body_extend_len);
    message.extend_from_slice(&record.extend_data);
    Ok(message)
}

/// Xiaomi's current MessageCenter encoder uses one byte for values below 127
/// and a canonical two-byte base-128 representation for 127 through 16383.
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
    use super::super::topic_payload::{MessageDataPayload, TopicMessage};

    #[test]
    fn compact_lengths_match_recovered_native_boundary() {
        assert_eq!(encode_compact_length(0).unwrap(), [0x00]);
        assert_eq!(encode_compact_length(126).unwrap(), [0x7E]);
        assert_eq!(encode_compact_length(127).unwrap(), [0xFF, 0x00]);
        assert_eq!(encode_compact_length(128).unwrap(), [0x80, 0x01]);
        assert_eq!(encode_compact_length(16_383).unwrap(), [0xFF, 0x7F]);
        assert!(encode_compact_length(16_384).is_err());

        assert_eq!(decode_compact_length(&[0x7E]).unwrap(), (126, 1));
        assert_eq!(decode_compact_length(&[0xFF, 0x00]).unwrap(), (127, 2));
        assert_eq!(decode_compact_length(&[0x80, 0x01]).unwrap(), (128, 2));
        assert!(decode_compact_length(&[0x7F]).is_err());
        assert!(decode_compact_length(&[0xFE, 0x00]).is_err());
        assert!(decode_compact_length(&[0x80]).is_err());
        assert!(decode_compact_length(&[0x80, 0x80]).is_err());
    }

    #[test]
    fn relay_fixture_matches_observed_static_topic_shape() {
        let bytes = encode_static_topic_message(&[StaticTopicRecord {
            topic_id: RELAY_TOPIC_ID,
            sequence: 12,
            base_data: vec![0x42],
            extend_data: vec![0; 10],
        }])
        .unwrap();

        assert_eq!(bytes.len(), 15);
        assert_eq!(&bytes[..5], &[0x00, 0x03, 0x1C, 0x42, 0x0A]);
        assert_eq!(decode_static_topic_message(&bytes).unwrap()[0].sequence, 12);
    }

    #[test]
    fn captured_universal_clipboard_shape_round_trips() {
        let record = StaticTopicRecord {
            topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 7,
            base_data: vec![0x0B, 0xEC],
            extend_data: vec![0; 35],
        };

        let bytes = encode_static_topic_message(&[record.clone()]).unwrap();
        assert_eq!(bytes.len(), 41);
        assert_eq!(&bytes[..3], &[0x00, 0x02, 0x27]);
        assert_eq!(decode_static_topic_message(&bytes).unwrap(), vec![record]);
    }

    #[test]
    fn universal_clipboard_fixture_matches_observed_lengths() {
        let payload = MessageDataPayload {
            base_data: vec![0x0B, 0xEC],
            extend_data: vec![0; 60],
        };
        let topic_data = encode_static_topic_message(&[StaticTopicRecord {
            topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 5,
            base_data: payload.base_data.clone(),
            extend_data: payload.extend_data.clone(),
        }])
        .unwrap();

        assert_eq!(topic_data.len(), 66);
        assert_eq!(&topic_data[..6], &[0x00, 0x02, 0x25, 0x0B, 0xEC, 0x3C]);

        let logical = build_universal_clipboard_logical_payload(5, &payload).unwrap();
        assert_eq!(logical.len(), 73);
        assert_eq!(
            &logical[..13],
            &[0x01, 0x08, 0x04, 0x42, 0x44, 0x0A, 0x42, 0x00, 0x02, 0x25, 0x0B, 0xEC, 0x3C]
        );

        let parsed = parse_universal_clipboard_logical_payload(&logical).unwrap();
        assert_eq!(parsed.topic_sequence, 5);
        assert_eq!(parsed.payload, payload);
    }

    #[test]
    fn real_text_round_trips_through_all_confirmed_layers() {
        let topic = TopicMessage::new_text(9, "Hello 你好");
        let payload = topic.to_message_data().unwrap();
        let logical = build_universal_clipboard_logical_payload(9, &payload).unwrap();
        let parsed = parse_universal_clipboard_logical_payload(&logical).unwrap();
        let parsed_topic = TopicMessage::from_message_data(&parsed.payload).unwrap();

        assert_eq!(parsed.topic_sequence, 9);
        assert_eq!(parsed_topic.get_text(), Some("Hello 你好"));
        assert_eq!(parsed_topic.base.sequence_id, 9);
    }

    #[test]
    fn rejects_dynamic_topics_malformed_lengths_and_wrong_module() {
        assert!(encode_static_topic_message(&[StaticTopicRecord {
            topic_id: DYNAMIC_TOPIC_ID,
            sequence: 0,
            base_data: vec![1],
            extend_data: vec![],
        }])
        .is_err());
        assert!(decode_static_topic_message(&[0x7F]).is_err());
        assert!(decode_static_topic_message(&[0x00]).is_err());
        assert!(decode_static_topic_message(&[0x00, 0x02, 0x10, 0x01]).is_err());

        let networking = encode_typed_module_payload(PayloadModule::Networking, b"x").unwrap();
        assert!(parse_universal_clipboard_logical_payload(&networking).is_err());
    }

    #[test]
    fn rejects_multiple_or_non_clipboard_topic_records() {
        let record = StaticTopicRecord {
            topic_id: RELAY_TOPIC_ID,
            sequence: 1,
            base_data: vec![0x42],
            extend_data: vec![0],
        };
        let topic_data = encode_static_topic_message(&[record.clone(), record]).unwrap();
        let sync = build_message_center_sync(&topic_data).unwrap();
        let logical = encode_typed_module_payload(PayloadModule::MessageCenter, &sync).unwrap();
        assert!(parse_universal_clipboard_logical_payload(&logical).is_err());

        let single_relay = encode_static_topic_message(&[StaticTopicRecord {
            topic_id: RELAY_TOPIC_ID,
            sequence: 1,
            base_data: vec![0x42],
            extend_data: vec![0],
        }])
        .unwrap();
        let sync = build_message_center_sync(&single_relay).unwrap();
        let logical = encode_typed_module_payload(PayloadModule::MessageCenter, &sync).unwrap();
        assert!(parse_universal_clipboard_logical_payload(&logical).is_err());

        let clip_payload = TopicMessage::new_text(3, "multi-record").to_message_data().unwrap();
        let mixed_topic_data = encode_static_topic_message(&[
            StaticTopicRecord {
                topic_id: RELAY_TOPIC_ID,
                sequence: 1,
                base_data: vec![0x42],
                extend_data: vec![0],
            },
            StaticTopicRecord {
                topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
                sequence: 4,
                base_data: clip_payload.base_data.clone(),
                extend_data: clip_payload.extend_data.clone(),
            },
        ])
        .unwrap();
        let mixed_sync = build_message_center_sync(&mixed_topic_data).unwrap();
        let mixed_logical =
            encode_typed_module_payload(PayloadModule::MessageCenter, &mixed_sync).unwrap();
        let parsed = parse_universal_clipboard_logical_payload(&mixed_logical).unwrap();
        assert_eq!(parsed.topic_sequence, 4);
        assert_eq!(parsed.payload, clip_payload);
    }

    #[test]
    fn dynamic_named_topic_records_roundtrip() {
        let record = DynamicTopicRecord {
            sequence: 5,
            topic_name: "notifi_trans".to_owned(),
            extend_data: br#"{"className":"noti_trans","methodName":"query"}"#.to_vec(),
        };
        let encoded = encode_dynamic_topic_message(&record).unwrap();
        let records = decode_topic_records(&encoded).unwrap();
        assert_eq!(records.len(), 1);
        match &records[0] {
            TopicRecord::Dynamic(decoded) => assert_eq!(decoded, &record),
            other => panic!("expected dynamic record, got {other:?}"),
        }
        // Static-only view drops dynamic records.
        assert!(decode_static_topic_message(&encoded).unwrap().is_empty());

        // Invalid names fail closed on the encode path.
        for bad_name in ["", "noti fi", "noti\u{fffd}trans"] {
            let bad = DynamicTopicRecord {
                sequence: 0,
                topic_name: bad_name.to_owned(),
                extend_data: vec![1],
            };
            assert!(encode_dynamic_topic_message(&bad).is_err());
        }
        let too_long = DynamicTopicRecord {
            sequence: 0,
            topic_name: "x".repeat(16),
            extend_data: vec![1],
        };
        assert!(encode_dynamic_topic_message(&too_long).is_err());
    }

    #[test]
    fn rx_accepts_extend_data_up_to_20480_bytes() {
        let extend_len = ADVANCED_TEXT_THRESHOLD_BYTES;
        let mut bytes = vec![
            NORMAL_MESSAGE_DATA_TYPE,
            UNIVERSAL_CLIPBOARD_TOPIC_ID,
            (2u8 << 4) | 3,
            0x02,
            0xEC,
            ((extend_len & 0x7F) as u8) | 0x80,
            (((extend_len >> 7) & 0x7F) as u8) | 0x80,
            (extend_len >> 14) as u8,
        ];
        bytes.extend(std::iter::repeat_n(b'a', extend_len));
        let records = decode_static_topic_message(&bytes).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].extend_data.len(), ADVANCED_TEXT_THRESHOLD_BYTES);
    }
}
