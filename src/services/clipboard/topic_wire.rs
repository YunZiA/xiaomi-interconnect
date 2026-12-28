//! 剪贴板业务的 MessageCenter Topic 适配，不属于 SDK 通用线路。

use super::topic_payload::{MessageDataPayload, TopicMessage};
use anyhow::Context;
use interconnect_core::sdk::topic::{
    build_static_topic_sync, decode_compatible_topic_sync_records, StaticTopicRecord, TopicRecord,
};
pub const UNIVERSAL_CLIPBOARD_TOPIC_ID: u8 = 2;

/// 校验剪贴板业务载荷后交给通用静态 Topic 编码。
pub fn build_universal_clipboard_sync_frame(
    topic_sequence: u8,
    payload: &MessageDataPayload,
) -> anyhow::Result<Vec<u8>> {
    TopicMessage::from_message_data(payload).context("validate universalClipboard payload")?;
    build_static_topic_sync(&[StaticTopicRecord {
        topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
        sequence: topic_sequence,
        base_data: payload.base_data.clone(),
        extend_data: payload.extend_data.clone(),
    }])
}

/// 从已解密的同步帧中选取剪贴板静态 Topic，保留既有超长入站兼容边界。
pub(super) fn universal_clipboard_record(sync_bytes: &[u8]) -> anyhow::Result<Option<StaticTopicRecord>> {
    Ok(decode_compatible_topic_sync_records(sync_bytes)?.into_iter().find_map(|record| match record {
            TopicRecord::Static(record) if record.topic_id == UNIVERSAL_CLIPBOARD_TOPIC_ID => Some(record),
            _ => None,
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::clipboard::topic_payload::{MimeCode, INLINE_TEXT_LIMIT_BYTES};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct UniversalClipboardMessage {
        topic_sequence: u8,
        payload: MessageDataPayload,
    }

    fn parse_universal_clipboard_sync_frame(
        sync_bytes: &[u8],
    ) -> anyhow::Result<UniversalClipboardMessage> {
        let record = universal_clipboard_record(sync_bytes)?.ok_or_else(|| {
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

    #[test]
    fn clipboard_text_boundary_preserves_inline_and_reverse_fetch() {
        for length in [2, INLINE_TEXT_LIMIT_BYTES, INLINE_TEXT_LIMIT_BYTES + 1] {
            let text = "x".repeat(length);
            let message = TopicMessage::new_text(8, &text);
            let frame = build_universal_clipboard_sync_frame(15, &message.to_message_data().unwrap()).unwrap();
            let parsed = parse_universal_clipboard_sync_frame(&frame).unwrap();
            assert_eq!(parsed.topic_sequence, 15);
            let decoded = TopicMessage::from_message_data(&parsed.payload).unwrap();
            if length <= INLINE_TEXT_LIMIT_BYTES {
                assert_eq!(decoded.get_text(), Some(text.as_str()));
                assert!(!decoded.base.is_need_advance_channel);
            } else {
                assert_eq!(decoded.get_text(), None);
                assert!(decoded.base.is_need_advance_channel);
                assert_eq!(decoded.needs_remote_text_fetch_item(), Some((0, MimeCode::Text)));
            }
        }
    }

    #[test]
    fn file_metadata_and_mixed_topics_survive_sdk_codec() {
        let payload = TopicMessage::new_file(7, "fixture.png", MimeCode::Png).unwrap().to_message_data().unwrap();
        let frame = build_static_topic_sync(&[
            StaticTopicRecord { topic_id: 0xfe, sequence: 1, base_data: b"fixture.topic".to_vec(), extend_data: vec![9] },
            StaticTopicRecord { topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID, sequence: 3, base_data: payload.base_data, extend_data: payload.extend_data },
        ]).unwrap();
        assert_eq!(decode_compatible_topic_sync_records(&frame).unwrap().len(), 2);
        let publication = parse_universal_clipboard_sync_frame(&frame).unwrap();
        assert_eq!(publication.topic_sequence, 3);
        let decoded = TopicMessage::from_message_data(&publication.payload).unwrap();
        assert!(!decoded.base.is_need_advance_channel);
        let file = decoded.get_file().unwrap();
        assert_eq!(file.sequence_id, 7);
        assert_eq!(file.mime_code, MimeCode::Png);
        assert_eq!(file.file_name, "fixture.png");
    }
}
