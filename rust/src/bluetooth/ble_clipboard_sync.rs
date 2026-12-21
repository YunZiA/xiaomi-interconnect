//! Bluetooth-only clipboard coordination, inline zero-channel sync, and BLE channel fallback.
//!
//! Implements the HyperOS 阶梯降级策略:
//! 1. Text <= 20 KiB: zero-channel inline sync (`BaseMessage` + `ExtendMessage`).
//! 2. Text > 20 KiB: BLE GATT channel fallback (`ConnectMediumType.BLE = 2`) with fragmentation.
//! 3. File / Image stream: gate and reject over BLE, prompting user to enable Wi-Fi.

use anyhow::{bail, Result};
use std::sync::atomic::{AtomicU8, Ordering};
use tracing::{debug, info};

use super::constants::medium_type;
use crate::services::clipboard::topic_payload::{
    BaseMessage, ExtendMessage, MimeCode, ADVANCED_TEXT_THRESHOLD_BYTES,
};
use crate::continuity::wire::logical_channel::PhysicalTransport;

/// Result of evaluating an outbound clipboard item for Bluetooth transmission.
#[derive(Debug, PartialEq, Eq)]
pub enum BleSyncStrategy {
    /// Text is <= 20 KiB: can be transmitted directly via inline topic message without a channel.
    InlineZeroChannel {
        base_data: Vec<u8>,
        extend_data: Vec<u8>,
    },
    /// Text is > 20 KiB: requires dedicated BLE GATT channel with fragmentation.
    BleChannelFallback {
        sequence_id: u8,
        full_text: String,
        mime_type: String,
    },
    /// Item is a file or image stream: blocked over Bluetooth, requires Wi-Fi.
    RequiresWlan { reason: &'static str },
}

/// Decrypted or extracted inbound BLE clipboard event outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundBleClipboard {
    /// Direct inline text extracted from the BLE advertisement.
    InlineText {
        text: String,
        source_name: String,
        sequence_id: u8,
    },
    /// Advertisement signals clipboard text, but full content requires GATT channel pull.
    RequiresGattPull {
        source_name: String,
        sequence_id: u8,
    },
}

/// Evaluator and dispatcher for Bluetooth clipboard synchronization.
#[derive(Default)]
pub struct BleClipboardCoordinator {
    current_seq_id: AtomicU8,
}

impl BleClipboardCoordinator {
    pub fn new() -> Self {
        Self {
            current_seq_id: AtomicU8::new(1),
        }
    }

    /// Determine the appropriate Bluetooth synchronization strategy for a clipboard entry.
    pub fn evaluate_outbound(
        &self,
        text: &str,
        mime_type: &str,
        is_file_or_image: bool,
    ) -> BleSyncStrategy {
        if is_file_or_image {
            return BleSyncStrategy::RequiresWlan {
                reason:
                    "Large file or image streams are not supported over Bluetooth and require WLAN.",
            };
        }

        let seq_id = self
            .current_seq_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.wrapping_add(1) % 127)
            })
            .unwrap_or(1)
            % 127;
        let text_bytes = text.as_bytes();

        if text_bytes.len() <= ADVANCED_TEXT_THRESHOLD_BYTES {
            // Under 20 KiB: prepare inline zero-channel sync
            let mime_code = match mime_type {
                "text/plain" | "text/universal" => MimeCode::Text,
                "text/html" | "text/universal-html" => MimeCode::Html,
                "text/universal-both-text-html" => MimeCode::TextAndHtml,
                other => MimeCode::from_mime_str(other).unwrap_or(MimeCode::Text),
            };
            let is_text_and_html = mime_code == MimeCode::TextAndHtml;
            let base_msg = BaseMessage {
                sequence_id: seq_id,
                is_need_advance_channel: is_text_and_html,
                mime_codes: vec![mime_code],
            };

            let base_data = base_msg.to_bytes().unwrap_or_default();
            let extend_data = if is_text_and_html {
                Vec::new()
            } else {
                text_bytes.to_vec()
            };

            BleSyncStrategy::InlineZeroChannel {
                base_data,
                extend_data,
            }
        } else {
            // Over 20 KiB: fall back to dedicated BLE GATT transport channel
            BleSyncStrategy::BleChannelFallback {
                sequence_id: seq_id,
                full_text: text.to_string(),
                mime_type: mime_type.to_string(),
            }
        }
    }

    /// Process an inbound BLE message (either inline zero-channel or channel payload).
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
            // Advanced channel needed, caller should fetch from BLE channel
            Ok(None)
        }
    }

    /// Transmit large text (> 20 KiB) through a dedicated BLE physical transport.
    pub async fn send_over_ble_channel(
        &self,
        transport: &impl PhysicalTransport,
        text: &str,
    ) -> Result<()> {
        if transport.medium_type() != medium_type::BLE {
            bail!(
                "Transport is not a BLE medium (type = {})",
                transport.medium_type()
            );
        }
        info!(
            bytes = text.len(),
            "Streaming large text over BLE fallback channel"
        );
        transport.send_payload(text.as_bytes()).await
    }

    /// Receive large text (> 20 KiB) from a dedicated BLE physical transport.
    pub async fn receive_from_ble_channel(
        &self,
        transport: &mut impl PhysicalTransport,
    ) -> Result<String> {
        if transport.medium_type() != medium_type::BLE {
            bail!(
                "Transport is not a BLE medium (type = {})",
                transport.medium_type()
            );
        }
        let bytes = transport.receive_payload().await?;
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).to_string());
        info!(
            bytes = text.len(),
            "Received large text from BLE fallback channel"
        );
        Ok(text)
    }

    /// Attempt to decrypt and extract universalClipboard text from raw BLE advertisement bytes
    /// using known device advertising keys.
    /// Attempt to decrypt universalClipboard text from an 0xFCC0 Tag 0xA2 payload
    /// using known device advertising keys.
    /// Attempt to decrypt universalClipboard text from an 0xFCC0 Tag 0xA2 payload,
    /// returning an `InboundBleClipboard` event indicating whether inline text or a GATT pull is required.
    pub fn try_decrypt_fcc0_event(
        &self,
        a2_payload: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<InboundBleClipboard> {
        for (key, device_name) in adv_keys {
            let decryptor = crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(key, 1);
            if let Some(pt) = decryptor.decrypt_fcc0_payload(a2_payload) {
                let wrapped = if pt.first() == Some(&0) {
                    pt
                } else {
                    let mut w = Vec::with_capacity(pt.len() + 1);
                    w.push(0x00);
                    w.extend_from_slice(&pt);
                    w
                };
                if let Ok(records) =
                    crate::services::clipboard::message_center::decode_static_topic_message(
                        &wrapped,
                    )
                {
                    for record in records {
                        if record.topic_id
                            == crate::services::clipboard::message_center::UNIVERSAL_CLIPBOARD_TOPIC_ID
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
                                    return Some(InboundBleClipboard::RequiresGattPull {
                                        source_name: device_name.clone(),
                                        sequence_id: seq,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Attempt to decrypt and extract universalClipboard text from an 0xFCC0 Tag 0xA2 payload
    /// using known device advertising keys.
    pub fn try_decrypt_fcc0(
        &self,
        a2_payload: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<(String, String)> {
        match self.try_decrypt_fcc0_event(a2_payload, adv_keys)? {
            InboundBleClipboard::InlineText {
                text, source_name, ..
            } => Some((text, source_name)),
            InboundBleClipboard::RequiresGattPull { .. } => None,
        }
    }

    /// Attempt to decrypt and extract universalClipboard event from raw BLE advertisement bytes
    /// (supporting both 0xFCC0 extended advertisements and 0xFDAA legacy packets).
    pub fn try_decrypt_advertisement_event(
        &self,
        raw_bytes: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<InboundBleClipboard> {
        // 1. Check if raw_bytes contains 0xFCC0 Tag 0xA2 payload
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

        // 2. Check parsed legacy 0x038F Tag 7 (apps_data), or offsets starting with msg_type 0x00
        let overhead = crate::continuity::wire::adv_crypto::ENCRYPT_OVERHEAD;
        if raw_bytes.len() < overhead + 3 {
            return None;
        }
        let parsed_apps_data = super::ble_scanner::XiaomiBleAdvertisement::parse(
            super::bluez_adapter::Address::default(),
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

    fn extract_clipboard_from_decrypted(
        plaintext: &[u8],
        device_name: &str,
    ) -> Option<InboundBleClipboard> {
        if plaintext.len() <= 7 {
            return None;
        }
        let topic_bytes = &plaintext[7..];
        let records =
            crate::services::clipboard::message_center::decode_static_topic_message(topic_bytes)
                .ok()?;
        for record in records {
            if record.topic_id
                == crate::services::clipboard::message_center::UNIVERSAL_CLIPBOARD_TOPIC_ID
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
                        return Some(InboundBleClipboard::RequiresGattPull {
                            source_name: device_name.to_owned(),
                            sequence_id: seq,
                        });
                    }
                }
            }
        }
        None
    }

    /// Attempt to decrypt and extract universalClipboard text from raw BLE advertisement bytes
    /// (supporting both 0xFCC0 extended advertisements and 0xFDAA legacy packets)
    /// using known device advertising keys.
    pub fn try_decrypt_advertisement(
        &self,
        raw_bytes: &[u8],
        adv_keys: &[([u8; 32], String)],
    ) -> Option<(String, String)> {
        match self.try_decrypt_advertisement_event(raw_bytes, adv_keys)? {
            InboundBleClipboard::InlineText {
                text, source_name, ..
            } => Some((text, source_name)),
            InboundBleClipboard::RequiresGattPull { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::wire::ble_transport::BleTransport;

    #[test]
    fn small_text_selects_inline_zero_channel_strategy() {
        let coordinator = BleClipboardCoordinator::new();
        let strategy =
            coordinator.evaluate_outbound("Hello HyperOS from Linux!", "text/plain", false);

        match strategy {
            BleSyncStrategy::InlineZeroChannel {
                base_data,
                extend_data,
            } => {
                assert!(!base_data.is_empty());
                assert_eq!(
                    std::str::from_utf8(&extend_data).unwrap(),
                    "Hello HyperOS from Linux!"
                );
                let base = BaseMessage::parse(&base_data).expect("parse base");
                assert!(!base.is_need_advance_channel);
                assert_eq!(base.mime_codes, vec![MimeCode::Text]);
            }
            other => panic!("Expected InlineZeroChannel, got {:?}", other),
        }
    }

    #[test]
    fn text_and_html_requires_advance_channel_with_empty_extend_data() {
        let coordinator = BleClipboardCoordinator::new();
        let strategy = coordinator.evaluate_outbound(
            "<b>Hello</b>",
            "text/universal-both-text-html",
            false,
        );

        match strategy {
            BleSyncStrategy::InlineZeroChannel {
                base_data,
                extend_data,
            } => {
                assert!(extend_data.is_empty());
                let base = BaseMessage::parse(&base_data).expect("parse base");
                assert!(base.is_need_advance_channel);
                assert_eq!(base.mime_codes, vec![MimeCode::TextAndHtml]);
            }
            other => panic!("Expected InlineZeroChannel, got {:?}", other),
        }
    }

    #[test]
    fn large_text_selects_ble_channel_fallback_strategy() {
        let coordinator = BleClipboardCoordinator::new();
        let large_text = "A".repeat(ADVANCED_TEXT_THRESHOLD_BYTES + 100);
        let strategy = coordinator.evaluate_outbound(&large_text, "text/plain", false);

        match strategy {
            BleSyncStrategy::BleChannelFallback {
                full_text,
                mime_type,
                ..
            } => {
                assert_eq!(full_text.len(), ADVANCED_TEXT_THRESHOLD_BYTES + 100);
                assert_eq!(mime_type, "text/plain");
            }
            other => panic!("Expected BleChannelFallback, got {:?}", other),
        }
    }

    #[test]
    fn files_and_images_are_blocked_over_ble_and_require_wlan() {
        let coordinator = BleClipboardCoordinator::new();
        let strategy = coordinator.evaluate_outbound("", "image/png", true);

        match strategy {
            BleSyncStrategy::RequiresWlan { reason } => {
                assert!(reason.contains("WLAN"));
            }
            other => panic!("Expected RequiresWlan, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn transmits_large_text_via_ble_transport_channel() {
        let coordinator = BleClipboardCoordinator::new();
        let (client_transport, mut server_transport) = BleTransport::create_pair(256);

        let large_text = "B".repeat(25000);
        let text_to_send = large_text.clone();

        let send_task = tokio::spawn(async move {
            let coord = BleClipboardCoordinator::new();
            coord
                .send_over_ble_channel(&client_transport, &text_to_send)
                .await
                .expect("send ok");
        });

        let received = coordinator
            .receive_from_ble_channel(&mut server_transport)
            .await
            .expect("receive ok");
        send_task.await.unwrap();

        assert_eq!(received, large_text);
    }

    #[test]
    fn decrypts_clipboard_text_from_raw_advertisement_bytes() {
        let coordinator = BleClipboardCoordinator::new();
        let key = [0x55u8; 32];
        let mut encryptor = crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(&key, 1);

        let topic_payload =
            crate::services::clipboard::topic_payload::TopicMessage::new_text(1, "Test Decrypt Adv")
                .to_message_data()
                .unwrap();
        let topic_record = crate::services::clipboard::message_center::StaticTopicRecord {
            topic_id: crate::services::clipboard::message_center::UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 1,
            base_data: topic_payload.base_data,
            extend_data: topic_payload.extend_data,
        };
        let encoded_topic =
            crate::services::clipboard::message_center::encode_static_topic_message(&[
                topic_record,
            ])
            .unwrap();

        let mut plaintext = vec![0x00; 7];
        plaintext.extend_from_slice(&encoded_topic);
        let ciphertext = encryptor.encrypt(&plaintext).unwrap();

        let mut raw_bytes = vec![0x28, 0x11, 0x34, 0x36, 0x5a, 0x61];
        raw_bytes.extend_from_slice(&ciphertext);
        raw_bytes.extend_from_slice(&[0x83, 0x0C, 0xF3]);

        let keys = vec![(key, "Xiaomi 17".to_string())];
        let result = coordinator.try_decrypt_advertisement(&raw_bytes, &keys);
        assert_eq!(
            result,
            Some(("Test Decrypt Adv".to_string(), "Xiaomi 17".to_string()))
        );
    }

    #[test]
    fn decrypts_clipboard_text_from_fcc0_real_advertisement() {
        use base64::Engine;
        let coordinator = BleClipboardCoordinator::new();
        let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        let key_bytes = base64::engine::general_purpose::STANDARD
            .decode(key_b64)
            .unwrap();
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_bytes);

        let raw_hex = "03490101020304050600000000341107010110a3030001022f44656d6f44657631205869616f6d69a22c00002702e5f5387a4d2a5883edbc657e69bc5e7e383d4e718d80c36d4b6470633840e7a34495a19ed1ad35aca6060004c000020ab1020101bc050103203137";
        let raw_bytes = hex::decode(raw_hex).unwrap();

        let keys = vec![(key, "Xiaomi 17".to_string())];
        let result = coordinator.try_decrypt_advertisement(&raw_bytes, &keys);
        assert_eq!(
            result,
            Some(("BLE_ONLY_TEST_123".to_string(), "Xiaomi 17".to_string()))
        );
    }
}
