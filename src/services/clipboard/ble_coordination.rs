//! 纯蓝牙链路下的剪贴板协调、零通道内联同步与 BLE 通道回退。
//!
//! 实现 HyperOS 阶梯降级策略：
//! 1. 文本 <= 20 KiB：零通道广播内联同步（`BaseMessage` + `ExtendMessage`）。
//! 2. 文本 > 20 KiB：回退至 BLE GATT 代理通道（`ConnectMediumType.BLE = 2`）分片拉取。
//! 3. 文件/图片流：BLE 下门控拦截并提示开启 Wi-Fi。

use anyhow::{bail, Result};
use tracing::debug;

use crate::services::clipboard::topic_payload::{
    BaseMessage, ExtendMessage,
};

/// 已认证广播的剪贴板事件，或已确认不含剪贴板的其他静态主题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundBleClipboard {
    /// 直接从 BLE 广播中提取的内联文本。
    InlineText {
        text: String,
        source_name: String,
        sequence_id: u8,
    },
    /// 广播携带剪贴板文本公告，但完整正文需经 GATT 通道按需拉取。
    RequiresGattPull {
        source_name: String,
        sequence_id: u8,
        item_id: u8,
        mime_code: u8,
    },
    /// 消息完整解析且含其他静态主题，但没有剪贴板主题。
    UnrelatedTopics,
}

/// 蓝牙剪贴板同步解析与协调器。
#[derive(Default)]
pub struct BleClipboardCoordinator {}

impl BleClipboardCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 解析入站 BLE 消息：若无需高级通道则返回内联文本，否则返回 `Ok(None)` 交由调用方走 GATT 拉取。
    pub fn process_inbound_inline(
        &self,
        base_data: &[u8],
        extend_data: &[u8],
    ) -> Result<Option<String>> {
        if base_data.is_empty() {
            bail!("Empty baseData in BLE inbound message");
        }

        let base = BaseMessage::parse(base_data)?;
        debug!(
            sequence_id = base.sequence_id,
            is_advanced = base.is_need_advance_channel,
            "Decoded inbound BaseMessage over BLE"
        );

        if !base.is_need_advance_channel && !extend_data.is_empty() {
            let extend = ExtendMessage::parse(extend_data, &base.mime_codes)?;
            if let Some(text) = extend.utf8_text() {
                Ok(Some(text.to_string()))
            } else {
                let text = std::str::from_utf8(extend_data)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|_| String::from_utf8_lossy(extend_data).to_string());
                Ok(Some(text))
            }
        } else {
            // 需要高级通道，调用方应通过 BLE 通道拉取完整正文
            Ok(None)
        }
    }

    /// 解密 FCC0 A2 载荷；仅完整解析且不含剪贴板主题时判定为其他主题。
    /// 认证失败、结构不明或剪贴板主题无法解析时返回 `None`，保留回退拉取。
    pub fn try_decrypt_fcc0_event(
        &self,
        a2_payload: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<InboundBleClipboard> {
        let mut decrypted_any = false;
        for (key, device_name) in adv_keys {
            let decryptor = crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(key, 1);
            if let Some(pt) = decryptor.decrypt_fcc0_payload(a2_payload) {
                decrypted_any = true;
                tracing::debug!(
                    key_prefix = %hex::encode(&key[..2]),
                    pt_len = pt.len(),
                    pt_prefix = %hex::encode(&pt[..pt.len().min(12)]),
                    "FCC0 A2 已通过 GCM 校验"
                );
                let wrapped = if pt.first() == Some(&0) {
                    pt
                } else {
                    let mut w = Vec::with_capacity(pt.len() + 1);
                    w.push(0x00);
                    w.extend_from_slice(&pt);
                    w
                };
                use crate::continuity::wire::message_center::TopicRecord;
                if let Ok(records) =
                    crate::continuity::wire::message_center::decode_topic_records(&wrapped)
                {
                    if records.iter().all(|record| {
                        matches!(record, TopicRecord::Static(record)
                            if record.topic_id != crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID)
                    }) {
                        return Some(InboundBleClipboard::UnrelatedTopics);
                    }
                    for record in records {
                        let TopicRecord::Static(record) = record else {
                            continue;
                        };
                        if record.topic_id
                            == crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID
                        {
                            let payload = crate::services::clipboard::topic_payload::MessageDataPayload {
                                base_data: record.base_data,
                                extend_data: record.extend_data,
                            };
                            if let Ok(topic) =
                                crate::services::clipboard::topic_payload::TopicMessage::from_message_data(&payload)
                            {
                                let seq = topic.base.sequence_id;
                                if let Some(text) = topic.get_text() {
                                    if !text.is_empty() {
                                        return Some(InboundBleClipboard::InlineText {
                                            text: text.to_string(),
                                            source_name: device_name.clone(),
                                            sequence_id: seq,
                                        });
                                    }
                                }
                                if topic.requires_thumbnail_fetch() {
                                    if let Some((item_index, mime_code)) = topic.needs_remote_text_fetch_item() {
                                        return Some(InboundBleClipboard::RequiresGattPull {
                                            source_name: device_name.clone(),
                                            sequence_id: seq,
                                            item_id: u8::try_from(item_index).ok()?,
                                            mime_code: mime_code as u8,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        tracing::debug!(
            keys = adv_keys.len(),
            decrypted_any,
            a2_len = a2_payload.len(),
            a2_prefix = %hex::encode(&a2_payload[..a2_payload.len().min(16)]),
            "FCC0 A2 解密尝试结束（decrypted_any=false 表示没有一把 key 通过 GCM tag 校验）"
        );
        None
    }

    /// 从 FCC0 或旧版 FDAA 广播中提取剪贴板事件或已确认的其他主题。
    pub fn try_decrypt_advertisement_event(
        &self,
        raw_bytes: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<InboundBleClipboard> {
        // 1. 检查 raw_bytes 是否包含 0xFCC0 Tag 0xA2 载荷
        for i in 0..raw_bytes.len().saturating_sub(2) {
            if raw_bytes[i] == 0xA2 {
                let len = raw_bytes[i + 1] as usize;
                if i + 2 + len <= raw_bytes.len() && len >= 8 {
                    let cand = &raw_bytes[i + 2..i + 2 + len];
                    if let Some(res) = self.try_decrypt_fcc0_event(cand, adv_keys) {
                        return Some(res);
                    }
                }
            }
        }
        if raw_bytes.len() >= 8 {
            if let Some(res) = self.try_decrypt_fcc0_event(raw_bytes, adv_keys) {
                return Some(res);
            }
        }

        // 2. 检查旧版 0x038F Tag 7 (apps_data)，或按 msg_type 0x00 偏移试探解密
        let overhead = crate::continuity::wire::adv_crypto::ENCRYPT_OVERHEAD;
        if raw_bytes.len() < overhead + 3 {
            return None;
        }
        let parsed_apps_data = interconnect_core::sdk::ble::XiaomiBleAdvertisement::parse(
            interconnect_core::driver_api::BleAddress::default(),
            None,
            raw_bytes,
        )
        .and_then(|adv| adv.apps_data);

        for (key, device_name) in adv_keys {
            let decryptor = crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(key, 1);
            if let Some(apps_data) = parsed_apps_data.as_deref() {
                if apps_data.len() >= overhead + 3 {
                    if let Some(plaintext) = decryptor.decrypt(apps_data) {
                        if let Some(ev) = Self::extract_clipboard_from_decrypted(&plaintext, device_name) {
                            return Some(ev);
                        }
                    }
                }
            }
            for offset in 0..raw_bytes.len().saturating_sub(overhead + 2) {
                if raw_bytes[offset] != 0x00 {
                    continue;
                }
                let max_len = raw_bytes.len() - offset;
                for len in (overhead + 3)..=max_len {
                    let candidate = &raw_bytes[offset..offset + len];
                    if let Some(plaintext) = decryptor.decrypt(candidate) {
                        if let Some(ev) = Self::extract_clipboard_from_decrypted(&plaintext, device_name) {
                            return Some(ev);
                        }
                    }
                }
            }
        }
        None
    }

    /// GATT 入站只认证完整广告格式密文，不在任意业务载荷中试探子串边界。
    pub(crate) fn try_decrypt_exact_advertisement_event(&self, bytes: &[u8], key: &[u8; 32], source_did: &str) -> Option<InboundBleClipboard> {
        // BLE 扩展广告的最大数据长度，避免在不受信任的 GATT 写入中进行大报文广告解密。
        if bytes.is_empty() || bytes.len() > 1650 { return None; }
        let keys = [(*key, source_did.to_string())];
        if let Some(event) = self.try_decrypt_fcc0_event(bytes, &keys) { return Some(event); }
        let decryptor = crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(key, 1);
        if let Some(plaintext) = decryptor.decrypt(bytes) {
            if let Some(event) = Self::extract_clipboard_from_decrypted(&plaintext, source_did) { return Some(event); }
        }
        let parsed = interconnect_core::sdk::ble::XiaomiBleAdvertisement::parse(interconnect_core::driver_api::BleAddress::default(), None, bytes)?;
        if let Some(payload) = parsed.fcc0_a2_payload.as_deref() { return self.try_decrypt_fcc0_event(payload, &keys); }
        let plaintext = decryptor.decrypt(parsed.apps_data.as_deref()?)?;
        Self::extract_clipboard_from_decrypted(&plaintext, source_did)
    }

    fn extract_clipboard_from_decrypted(
        plaintext: &[u8],
        device_name: &str,
    ) -> Option<InboundBleClipboard> {
        if plaintext.len() <= 7 {
            return None;
        }
        let topic_bytes = &plaintext[7..];
        let records =
            crate::continuity::wire::message_center::decode_static_topic_message(topic_bytes)
                .ok()?;
        for record in records {
            if record.topic_id
                == crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID
            {
                let payload = crate::services::clipboard::topic_payload::MessageDataPayload {
                    base_data: record.base_data,
                    extend_data: record.extend_data,
                };
                if let Ok(topic) =
                    crate::services::clipboard::topic_payload::TopicMessage::from_message_data(
                        &payload,
                    )
                {
                    let seq = topic.base.sequence_id;
                    if let Some(text) = topic.get_text() {
                        if !text.is_empty() {
                            return Some(InboundBleClipboard::InlineText {
                                text: text.to_string(),
                                source_name: device_name.to_owned(),
                                sequence_id: seq,
                            });
                        }
                    }
                    if topic.requires_thumbnail_fetch() {
                        if let Some((item_index, mime_code)) = topic.needs_remote_text_fetch_item() {
                            return Some(InboundBleClipboard::RequiresGattPull {
                                source_name: device_name.to_owned(),
                                sequence_id: seq,
                                item_id: u8::try_from(item_index).ok()?,
                                mime_code: mime_code as u8,
                            });
                        }
                    }
                }
            }
        }
        None
    }

    /// 尝试使用已知设备广播密钥解密原始 BLE 广播字节（兼容 0xFCC0 扩展广播与 0xFDAA 旧版报文），
    /// 并仅在内联包含文本时返回 `(文本, 来源设备名)`。
    pub fn try_decrypt_advertisement(
        &self,
        raw_bytes: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<(String, String)> {
        match self.try_decrypt_advertisement_event(raw_bytes, adv_keys)? {
            InboundBleClipboard::InlineText {
                text, source_name, ..
            } => Some((text, source_name)),
            InboundBleClipboard::RequiresGattPull { .. } | InboundBleClipboard::UnrelatedTopics => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::wire::adv_crypto::AdvertisingEncryptor;
    use interconnect_core::sdk::topic::{encode_static_topic_message, StaticTopicRecord};
    use crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID;
    use crate::services::clipboard::topic_payload::TopicMessage;

    fn encrypt_topics(records: &[StaticTopicRecord]) -> Vec<u8> {
        let encoded = encode_static_topic_message(records).unwrap();
        AdvertisingEncryptor::new(&[7; 32], 1).encrypt_fcc0_payload(&encoded[1..])
    }

    fn unrelated_topic() -> StaticTopicRecord {
        StaticTopicRecord {
            topic_id: 3,
            sequence: 14,
            base_data: vec![0x66],
            extend_data: vec![0; 10],
        }
    }

    #[test]
    fn only_authenticated_known_other_topics_skip_clipboard_fallback() {
        let encrypted = encrypt_topics(&[unrelated_topic()]);
        let coordinator = BleClipboardCoordinator::new();
        assert_eq!(
            coordinator.try_decrypt_fcc0_event(&encrypted, &[([7; 32], "phone".into())]),
            Some(InboundBleClipboard::UnrelatedTopics),
        );
        assert_eq!(
            coordinator.try_decrypt_fcc0_event(&encrypted, &[([8; 32], "phone".into())]),
            None,
        );

        let dynamic_topic = encrypt_topics(&[
            unrelated_topic(),
            StaticTopicRecord {
                topic_id: crate::continuity::wire::message_center::DYNAMIC_TOPIC_ID,
                sequence: 1,
                base_data: b"unknown".to_vec(),
                extend_data: vec![],
            },
        ]);
        assert_eq!(
            coordinator.try_decrypt_fcc0_event(&dynamic_topic, &[([7; 32], "phone".into())]),
            None,
        );

        let malformed_clipboard = encrypt_topics(&[StaticTopicRecord {
            topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 1,
            base_data: vec![0],
            extend_data: vec![],
        }]);
        assert_eq!(
            coordinator.try_decrypt_fcc0_event(&malformed_clipboard, &[([7; 32], "phone".into())]),
            None,
        );
    }

    #[test]
    fn mixed_other_and_clipboard_topics_preserve_clipboard() {
        let payload = TopicMessage::new_text(4, "测试").to_message_data().unwrap();
        let encrypted = encrypt_topics(&[
            unrelated_topic(),
            StaticTopicRecord {
                topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
                sequence: 1,
                base_data: payload.base_data,
                extend_data: payload.extend_data,
            },
        ]);
        assert_eq!(
            BleClipboardCoordinator::new().try_decrypt_fcc0_event(&encrypted, &[([7; 32], "phone".into())]),
            Some(InboundBleClipboard::InlineText {
                text: "测试".into(),
                source_name: "phone".into(),
                sequence_id: 4,
            }),
        );
    }
}

#[cfg(test)]
mod clipboard_service_data_tests {
    use super::{BleClipboardCoordinator, InboundBleClipboard};
    use crate::continuity::wire::adv_crypto::AdvertisingEncryptor;
    use interconnect_core::sdk::topic::{encode_static_topic_message, StaticTopicRecord};
    use crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID;
    use crate::services::clipboard::topic_payload::{BaseMessage, ExtendMessage, MimeCode, TopicMessage};
    use interconnect_core::driver_api::BleAddress;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};

    fn clipboard_advertisement(topic: TopicMessage) -> XiaomiBleAdvertisement {
        let payload = topic.to_message_data().unwrap();
        let encoded = encode_static_topic_message(&[StaticTopicRecord {
            topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 1,
            base_data: payload.base_data,
            extend_data: payload.extend_data,
        }])
        .unwrap();
        let encrypted = AdvertisingEncryptor::new(&[7; 32], 1)
            .encrypt_fcc0_payload(&encoded[1..]);
        let bytes = build_fcc0_service_data([1, 2, 3, 4], [5, 6], "phone", &encrypted);
        XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes)
            .expect("应保留原始服务数据")
    }

    #[test]
    fn fcc0_service_data_delivers_inline_clipboard() {
        let parsed = clipboard_advertisement(TopicMessage::new_text(4, "短文本"));
        let event = BleClipboardCoordinator::new().try_decrypt_fcc0_event(
            parsed.fcc0_a2_payload.as_deref().expect("应保留 FCC0 载荷"),
            &[([7; 32], "phone".into())],
        );
        assert_eq!(
            event,
            Some(InboundBleClipboard::InlineText {
                text: "短文本".into(),
                source_name: "phone".into(),
                sequence_id: 4,
            })
        );
    }

    #[test]
    fn fcc0_service_data_delivers_advanced_clipboard_metadata() {
        let parsed = clipboard_advertisement(TopicMessage {
            base: BaseMessage {
                sequence_id: 5,
                is_need_advance_channel: true,
                mime_codes: vec![MimeCode::Text],
            },
            extend: ExtendMessage::Empty,
        });
        let event = BleClipboardCoordinator::new().try_decrypt_fcc0_event(
            parsed.fcc0_a2_payload.as_deref().expect("应保留 FCC0 载荷"),
            &[([7; 32], "phone".into())],
        );
        assert_eq!(
            event,
            Some(InboundBleClipboard::RequiresGattPull {
                source_name: "phone".into(),
                sequence_id: 5,
                item_id: 0,
                mime_code: MimeCode::Text as u8,
            })
        );
    }
}
