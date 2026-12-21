//! Outbound Universal Clipboard synchronization (text & files over WLAN KCP and BLE 5.0 broadcast).


use crate::runtime::service_bus;
use crate::runtime::Runtime;
use super::inferred_clipboard_file_mime;
use std::path::Path;
use std::sync::Arc;


impl Runtime {
    pub(crate) fn send_xiaomi_text(self: &Arc<Self>, text: &str) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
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
        let client_state = self.transport.client.lock().unwrap().state();
        let message_center_ready = matches!(
            client_state,
            crate::runtime::sync_state::SyncState::MessageCenterReady { .. }
        );

        let mut sent_wlan = false;
        if message_center_ready {
            let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
            if self.inbound_service_is_running(&mut slot) {
                sent_wlan = service_bus::send_service_command(
                    service_bus::XiaomiClipboardCommand::Text(text.to_owned()),
                );
            }
        }

        // Broadcast over BLE if adapter or BLE peer is present
        let has_ble_device = self.current_visible_discovered_devices().iter().any(|d| {
            d.has_ble() || d.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
        });
        let has_adapter = self.has_ble_adapter();
        let mut sent_ble = false;

        if has_ble_device || has_adapter {
            self.broadcast_clipboard_over_ble(text);
            sent_ble = true;
            tracing::info!(bytes = text.len(), "Synced clipboard text over BLE");
        }

        if sent_wlan || sent_ble {
            *self.last_error.lock().unwrap() = None;
            return Ok(());
        }
        self.set_last_error("Xiaomi MessageCenter is not connected");
        Err(-2)
    }

    pub(crate) fn refresh_ble_device_advertisement(&self) {
        let short_id = self.local_ble_short_id();
        let uid_hash = *self.account.same_account_hash.lock().unwrap();
        let device_name = self.device_name();
        let mut builder =
            crate::bluetooth::ble_advertiser::XiaomiAdvPayloadBuilder::new(4, short_id)
                .with_device_name(&device_name);
        if let Some(uid_hash) = uid_hash {
            builder = builder.with_uid_hash(uid_hash);
            let last_payload = self.transport.ble_last_topic_payload.lock().unwrap();
            let fcc0_service_data = crate::bluetooth::ble_advertiser::build_fcc0_service_data(
                short_id,
                uid_hash,
                &device_name,
                last_payload.as_deref().unwrap_or(&[]),
            );
            drop(last_payload);
            builder = builder.with_fcc0_service_data(fcc0_service_data);
        } else {
            tracing::debug!(
                "Skipping 0xFCC0 service data while refreshing BLE advertisement: same_account_hash not yet known"
            );
        }
        if let Some(sender) = self.transport.ble_adv_update_tx.lock().unwrap().as_ref() {
            if let Err(error) = sender.try_send(builder) {
                tracing::warn!(?error, "无法立即刷新本机名称 BLE 广播");
            }
        }
    }

    fn emit_ble_clipboard_topic(
        self: &Arc<Self>,
        build_topic: impl FnOnce(u8) -> Option<crate::services::clipboard::topic_payload::TopicMessage>,
    ) {
        let Some(_adapter) = self.ble_adapter() else {
            return;
        };

        let adv_keys_path = self.config.data_dir.join("xiaomi").join("adv-keys.json");
        let local_adv_key = std::fs::read(&adv_keys_path)
            .ok()
            .and_then(|content| serde_json::from_slice::<serde_json::Value>(&content).ok())
            .and_then(|store| {
                let b64 = store.get("local_key_base64")?.as_str()?;
                let bytes =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).ok()?;
                (bytes.len() == 32).then(|| {
                    let mut k = [0u8; 32];
                    k.copy_from_slice(&bytes);
                    k
                })
            });

        let short_id = self.local_ble_short_id();
        let uid_hash = *self.account.same_account_hash.lock().unwrap();

        let device_name = self.device_name();
        let mut builder =
            crate::bluetooth::ble_advertiser::XiaomiAdvPayloadBuilder::new(4, short_id)
                .with_device_name(&device_name);
        if let Some(uid_hash) = uid_hash {
            builder = builder.with_uid_hash(uid_hash);
        }

        if let Some(key) = local_adv_key {
            let (seq_id, topic_seq, adv_iv) = self.next_ble_broadcast_counters();
            if let Some(topic_msg) = build_topic(seq_id) {
                if let Ok(payload) = topic_msg.to_message_data() {
                    let record = crate::services::clipboard::message_center::StaticTopicRecord {
                        topic_id:
                            crate::services::clipboard::message_center::UNIVERSAL_CLIPBOARD_TOPIC_ID,
                        sequence: topic_seq,
                        base_data: payload.base_data,
                        extend_data: payload.extend_data,
                    };
                    if let Ok(encoded) =
                        crate::services::clipboard::message_center::encode_static_topic_message(&[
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
                        if let Some(uid_hash) = uid_hash {
                            let fcc0_service_data = {
                                let mut last_payload =
                                    self.transport.ble_last_topic_payload.lock().unwrap();
                                *last_payload = Some(a2_payload);
                                crate::bluetooth::ble_advertiser::build_fcc0_service_data(
                                    short_id,
                                    uid_hash,
                                    &device_name,
                                    last_payload.as_deref().unwrap_or(&[]),
                                )
                            };
                            builder = builder.with_fcc0_service_data(fcc0_service_data);
                        } else {
                            let mut last_payload =
                                self.transport.ble_last_topic_payload.lock().unwrap();
                            *last_payload = Some(a2_payload);
                            tracing::debug!(
                                "Skipping 0xFCC0 clipboard broadcast: same_account_hash is not initialized"
                            );
                        }
                    }
                }
            }
        }

        if let Some(tx) = self.transport.ble_adv_update_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(builder);
        }
    }

    pub(crate) fn broadcast_clipboard_over_ble(self: &Arc<Self>, text: &str) {
        self.emit_ble_clipboard_topic(|seq_id| {
            // HyperOS uses inline text only for <40 bytes; text >= 40 bytes uses empty
            // extendData with is_need_advance_channel: true to signal pulling full text
            // over KCP/WLAN or GATT without exceeding BLE advertisement payload limits.
            Some(if text.len() < 40 {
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
            })
        });
    }

    pub(crate) fn broadcast_clipboard_file_over_ble(
        self: &Arc<Self>,
        file_name: &str,
        mime_code: crate::services::clipboard::topic_payload::MimeCode,
    ) {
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
        self.emit_ble_clipboard_topic(|seq_id| {
            crate::services::clipboard::topic_payload::TopicMessage::new_file(
                seq_id,
                &safe_file_name,
                mime_code,
            )
            .ok()
        });
    }

    pub(crate) fn send_xiaomi_file(
        self: &Arc<Self>,
        path: &str,
        requested_mime: Option<&str>,
    ) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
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
        let mut sent_wlan = false;
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        if self.inbound_service_is_running(&mut slot) {
            sent_wlan = service_bus::send_service_command(
                service_bus::XiaomiClipboardCommand::File {
                    path: canonical.to_string_lossy().into_owned(),
                    file_name: file_name.to_owned(),
                    mime_type: mime_type.to_owned(),
                },
            );
        }

        let has_ble_device = self.current_visible_discovered_devices().iter().any(|d| {
            d.has_ble() || d.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
        });
        let has_adapter = self.has_ble_adapter();
        let mut sent_ble = false;

        if has_ble_device || has_adapter {
            self.broadcast_clipboard_file_over_ble(file_name, mime_code);
            sent_ble = true;
            tracing::info!(%file_name, "Synced clipboard file announcement over BLE");
        }

        if sent_wlan || sent_ble {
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
            || !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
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
        let mut items: Vec<service_bus::XiaomiClipboardFileItem> = Vec::with_capacity(paths.len());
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
            items.push(service_bus::XiaomiClipboardFileItem {
                path: canonical.to_string_lossy().into_owned(),
                file_name: file_name.to_owned(),
                mime_type: mime_code.to_mime_str().to_owned(),
            });
        }

        let mut sent_wlan = false;
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        if self.inbound_service_is_running(&mut slot) {
            sent_wlan = service_bus::send_service_command(
                service_bus::XiaomiClipboardCommand::Files(items),
            );
        }

        if sent_wlan {
            *self.last_error.lock().unwrap() = None;
            return Ok(());
        }

        self.set_last_error("Xiaomi realtime service is unavailable");
        Err(-2)
    }

}

