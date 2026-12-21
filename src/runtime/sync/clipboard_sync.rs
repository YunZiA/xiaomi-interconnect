//! 出站通用剪贴板（Universal Clipboard）同步：经 WLAN KCP 与 BLE 5.0 广播同步文本与文件。


use crate::runtime::Runtime;
use crate::services::clipboard::publication::{self, ClipboardFilePublication};
use crate::services::clipboard::topic_payload::{MessageDataPayload, MimeCode, TopicMessage};
use super::inferred_clipboard_file_mime;
use std::path::Path;
use std::sync::Arc;


impl Runtime {
    fn wlan_clipboard_bindings(self: &Arc<Self>) -> Option<crate::continuity::session::bindings::SessionBindings> {
        // 发现-only 代次不能使用磁盘上遗留的账号广播密钥发送剪贴板内容。
        if !self.sdk_host.identity_enrolled() || self.engine.snapshot().wlan_endpoint.is_none() {
            return None;
        }
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        if !self.inbound_service_is_running(&mut slot) { return None; }
        self.session_bindings.lock().unwrap().clone()
    }

    fn publish_clipboard_text(self: &Arc<Self>, text: &str) -> bool {
        let Some(bindings) = self.wlan_clipboard_bindings() else { return false; };
        let result = bindings.p2p.stop.with_running(|| {
            let topic = publication::prepare_text(bindings.clipboard.as_ref(), text)?;
            let message = TopicMessage::from_message_data(&MessageDataPayload {
                base_data: topic.base_data.clone(), extend_data: topic.extend_data.clone(),
            })?;
            let accepted = self.publish_prepared_topic(topic);
            // WLAN 与 A2 宣告共用业务序号，反向数据流才能查到同一条历史。
            let ble_accepted = self.broadcast_clipboard_over_ble(text, message.base.sequence_id);
            Ok(accepted || ble_accepted)
        });
        match result { Ok(accepted) => accepted, Err(error) => { tracing::warn!(%error, "剪贴板主题发布失败"); false } }
    }

    fn publish_clipboard_files(self: &Arc<Self>, files: Vec<ClipboardFilePublication>, ble_single: Option<(&str, MimeCode)>) -> bool {
        let Some(bindings) = self.wlan_clipboard_bindings() else { return false; };
        let result = publication::read_files(files).and_then(|files| bindings.p2p.stop.with_running(|| {
            let topic = publication::prepare_files(bindings.clipboard.as_ref(), files)?;
            let message = TopicMessage::from_message_data(&MessageDataPayload {
                base_data: topic.base_data.clone(), extend_data: topic.extend_data.clone(),
            })?;
            let accepted = self.publish_prepared_topic(topic);
            let ble_accepted = ble_single.is_some_and(|(name, mime)| self.broadcast_clipboard_file_over_ble(name, mime, message.base.sequence_id));
            Ok(accepted || ble_accepted)
        }));
        match result { Ok(accepted) => accepted, Err(error) => { tracing::warn!(%error, "剪贴板文件主题发布失败"); false } }
    }

    fn publish_prepared_topic(&self, topic: interconnect_core::sdk::TopicEnvelope) -> bool {
        match self.engine.broadcast_topic(topic.key, topic.base_data, topic.extend_data) {
            Ok(count) => count > 0,
            Err(error) => { tracing::debug!(%error, "SDK 剪贴板主题未入队"); false }
        }
    }

    pub(crate) fn send_xiaomi_text(self: &Arc<Self>, text: &str) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        if text.is_empty() {
            self.set_last_error("Cannot send an empty Xiaomi clipboard event");
            return Err(-1);
        }
        if crate::services::clipboard::topic_payload::TopicMessage::new_text(0, text)
            .to_message_data()
            .is_err()
        {
            self.set_last_error("Clipboard text is not a valid Xiaomi universalClipboard payload");
            return Err(-1);
        }
        if self.publish_clipboard_text(text) {
            *self.last_error.lock().unwrap() = None;
            return Ok(());
        }
        self.set_last_error("Xiaomi MessageCenter is not connected");
        Err(-2)
    }

    pub(crate) fn refresh_ble_device_advertisement(&self) {
        if let Some(publisher) = self.engine.ble_advertisement_publisher() {
            if let Err(error) = publisher.refresh() {
                tracing::warn!(?error, "无法立即刷新本机名称 BLE 广播");
            }
        }
    }

    fn emit_ble_clipboard_topic(
        self: &Arc<Self>,
        topic_msg: TopicMessage,
    ) -> bool {
        // 在读取密钥与编码业务字节之前取得当前 SDK 代次句柄，旧账号任务不能覆盖新广播。
        let Some(publisher) = self.engine.ble_advertisement_publisher() else {
            return false;
        };

        let adv_keys_path =
            crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(&self.config.data_dir)
                .adv_keys;
        let local_adv_key =
            crate::continuity::auth::adv_key_store::AdvKeyStore::read_local_key(&adv_keys_path);

        if let Some(key) = local_adv_key {
            let (_, topic_seq, adv_iv) = self.next_ble_broadcast_counters();
                if let Ok(payload) = topic_msg.to_message_data() {
                    let record = crate::continuity::wire::message_center::StaticTopicRecord {
                        topic_id:
                            crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID,
                        sequence: topic_seq,
                        base_data: payload.base_data,
                        extend_data: payload.extend_data,
                    };
                    if let Ok(encoded) =
                        crate::continuity::wire::message_center::encode_static_topic_message(&[
                            record,
                        ])
                    {
                        let topic_slice = if encoded.first() == Some(&0) {
                            &encoded[1..]
                        } else {
                            &encoded
                        };
                        let mut encryptor =
                            crate::continuity::wire::adv_crypto::AdvertisingEncryptor::new(
                                &key, adv_iv,
                            );
                        let a2_payload = encryptor.encrypt_fcc0_payload(topic_slice);
                        match publisher.publish_a2(a2_payload) {
                            Ok(()) => return true,
                            Err(error) => tracing::debug!(%error, "BLE 剪贴板广播业务字节未提交"),
                        }
                    }
                }
        }
        false
    }

    fn broadcast_clipboard_over_ble(self: &Arc<Self>, text: &str, seq_id: u8) -> bool {
        self.emit_ble_clipboard_topic({
            // HyperOS 仅对 < 40 字节文本在 BLE 广播内嵌明文；>= 40 字节则发送空 extendData
            // 并置位 `is_need_advance_channel: true`，通知对端经 KCP/WLAN 或 GATT 拉取全文，避免超出 BLE 广播载荷上限。
            if text.len() < 40 {
                crate::services::clipboard::topic_payload::TopicMessage::new_text(seq_id, text)
            } else {
                crate::services::clipboard::topic_payload::TopicMessage {
                    base: crate::services::clipboard::topic_payload::BaseMessage {
                        sequence_id: seq_id,
                        is_need_advance_channel: true,
                        mime_codes: vec![
                            crate::services::clipboard::topic_payload::MimeCode::Text,
                        ],
                    },
                    extend: crate::services::clipboard::topic_payload::ExtendMessage::Empty,
                }
            }
        })
    }

    fn broadcast_clipboard_file_over_ble(
        self: &Arc<Self>,
        file_name: &str,
        mime_code: MimeCode,
        seq_id: u8,
    ) -> bool {
        let safe_file_name: String = if file_name.len() > 30 {
            if let Some((stem, ext)) = file_name.rsplit_once('.') {
                let suffix = format!(".{ext}");
                if suffix.len() < 30 {
                    let max_stem = 30 - suffix.len();
                    let mut boundary = max_stem.min(stem.len());
                    while boundary > 0 && !stem.is_char_boundary(boundary) {
                        boundary -= 1;
                    }
                    format!("{}{}", &stem[..boundary], suffix)
                } else {
                    let mut boundary = 30;
                    while boundary > 0 && !file_name.is_char_boundary(boundary) {
                        boundary -= 1;
                    }
                    file_name[..boundary].to_string()
                }
            } else {
                let mut boundary = 30;
                while boundary > 0 && !file_name.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                file_name[..boundary].to_string()
            }
        } else {
            file_name.to_string()
        };
        TopicMessage::new_file(
                seq_id,
                &safe_file_name,
                mime_code,
            ).is_ok_and(|topic| self.emit_ble_clipboard_topic(topic))
    }

    pub(crate) fn send_xiaomi_file(
        self: &Arc<Self>,
        path: &str,
        requested_mime: Option<&str>,
    ) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
        let path = Path::new(path);
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(_) => {
                self.set_last_error("Clipboard file does not exist or cannot be opened");
                return Err(-1);
            }
        };
        let metadata = match canonical.metadata() {
            Ok(metadata)
                if metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_FILE_BYTES =>
            {
                metadata
            }
            _ => {
                self.set_last_error("Clipboard file size must be between 1 byte and 64 MiB");
                return Err(-1);
            }
        };
        let _ = metadata;
        let Some(file_name) = canonical
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && !value.as_bytes().contains(&0))
        else {
            self.set_last_error("Clipboard file name is invalid");
            return Err(-1);
        };
        let mime_type = requested_mime
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| inferred_clipboard_file_mime(&canonical));
        let mut mime_code = crate::services::clipboard::topic_payload::MimeCode::from_mime_str(mime_type)
            .unwrap_or(crate::services::clipboard::topic_payload::MimeCode::OctetStream);
        if matches!(
            mime_code,
            crate::services::clipboard::topic_payload::MimeCode::Text
                | crate::services::clipboard::topic_payload::MimeCode::Html
                | crate::services::clipboard::topic_payload::MimeCode::TextAndHtml
        ) {
            mime_code = crate::services::clipboard::topic_payload::MimeCode::OctetStream;
        }
        let mime_type = mime_code.to_mime_str();
        let sent = self.publish_clipboard_files(vec![ClipboardFilePublication {
            path: canonical.clone(), file_name: file_name.to_string(), mime_type: mime_type.to_string(),
        }], Some((file_name, mime_code)));

        if sent {
            *self.last_error.lock().unwrap() = None;
            return Ok(());
        }

        self.set_last_error("Xiaomi realtime service and BLE are unavailable");
        Err(-2)
    }


    pub(crate) fn send_xiaomi_files(
        self: &Arc<Self>,
        paths: &[String],
    ) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
        if paths.is_empty() {
            self.set_last_error("Clipboard file list is empty");
            return Err(-1);
        }
        if paths.len() > 7 {
            self.set_last_error("Xiaomi clipboard supports at most 7 file items");
            return Err(-1);
        }
        let mut items: Vec<ClipboardFilePublication> = Vec::with_capacity(paths.len());
        for raw_path in paths {
            let path = Path::new(raw_path);
            let canonical = match path.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    self.set_last_error("Clipboard file does not exist or cannot be opened");
                    return Err(-1);
                }
            };
            match canonical.metadata() {
                Ok(metadata)
                    if metadata.is_file()
                        && metadata.len() > 0
                        && metadata.len() <= MAX_FILE_BYTES => {}
                _ => {
                    self.set_last_error(
                        "Each clipboard file must be between 1 byte and 64 MiB",
                    );
                    return Err(-1);
                }
            }
            let Some(file_name) = canonical
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty() && !value.as_bytes().contains(&0))
            else {
                self.set_last_error("Clipboard file name is invalid");
                return Err(-1);
            };
            let mime_type =
                inferred_clipboard_file_mime(&canonical);
            let mut mime_code =
                crate::services::clipboard::topic_payload::MimeCode::from_mime_str(
                    mime_type,
                )
                .unwrap_or(
                    crate::services::clipboard::topic_payload::MimeCode::OctetStream,
                );
            if matches!(
                mime_code,
                crate::services::clipboard::topic_payload::MimeCode::Text
                    | crate::services::clipboard::topic_payload::MimeCode::Html
                    | crate::services::clipboard::topic_payload::MimeCode::TextAndHtml
            ) {
                mime_code =
                    crate::services::clipboard::topic_payload::MimeCode::OctetStream;
            }
            items.push(ClipboardFilePublication {
                path: canonical.clone(),
                file_name: file_name.to_string(),
                mime_type: mime_code.to_mime_str().to_string(),
            });
        }

        let sent_wlan = self.publish_clipboard_files(items, None);

        if sent_wlan {
            *self.last_error.lock().unwrap() = None;
            return Ok(());
        }

        self.set_last_error("Xiaomi realtime service is unavailable");
        Err(-2)
    }

}

