//! helper events operations on an explicitly owned runtime.

use super::clipboard::decode_clipboard_image_path;
use super::RecentXiaomiClipboardEvent;
use super::Runtime;
use super::XiaomiInboundClipboardEvent;
use super::XiaomiServiceMessage;
use super::XiaomiServiceRouteEvent;
use super::MAX_RECENT_XIAOMI_EVENTS;
use super::MAX_SERVICE_LINE_BYTES;
use super::XIAOMI_EVENT_DEDUP_WINDOW;
use super::XIAOMI_SERVICE_DIAGNOSTIC_PREFIX;
use super::XIAOMI_SERVICE_EVENT_PREFIX;
use super::XIAOMI_SERVICE_ROUTE_PREFIX;
use super::XIAOMI_SERVICE_STATE_PREFIX;
use crate::host::storage::ClipboardRecord;
use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use sha2::Sha256;
use std::collections::VecDeque;
use std::io::BufRead;
use std::io::BufReader;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

pub(super) fn parse_xiaomi_service_message(
    line: &str,
) -> anyhow::Result<Option<XiaomiServiceMessage>> {
    if line.len() > MAX_SERVICE_LINE_BYTES {
        anyhow::bail!("Xiaomi helper message exceeds the safety limit");
    }
    if let Some(state) = line.strip_prefix(XIAOMI_SERVICE_STATE_PREFIX) {
        if state.is_empty()
            || state.len() > 64
            || !state
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
            anyhow::bail!("Xiaomi helper state is invalid");
        }
        return Ok(Some(XiaomiServiceMessage::State(state.to_owned())));
    }
    if let Some(code) = line.strip_prefix(XIAOMI_SERVICE_DIAGNOSTIC_PREFIX) {
        if !is_valid_xiaomi_service_diagnostic(code) {
            anyhow::bail!("Xiaomi helper diagnostic is invalid");
        }
        return Ok(Some(XiaomiServiceMessage::Diagnostic(code.to_owned())));
    }
    if let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_ROUTE_PREFIX) {
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .context("decode Xiaomi route event")?;
        let mut event = serde_json::from_slice::<XiaomiServiceRouteEvent>(&bytes)
            .context("parse Xiaomi route event")?;
        let device_id = event.device_id.trim();
        if device_id.len() != 8 || !device_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            anyhow::bail!("Xiaomi route event device id is invalid");
        }
        event.device_id = device_id.to_ascii_uppercase();
        return Ok(Some(XiaomiServiceMessage::Route(event)));
    }
    let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_EVENT_PREFIX) else {
        return Ok(None);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .context("decode Xiaomi clipboard service event")?;
    let event = serde_json::from_slice::<XiaomiInboundClipboardEvent>(&bytes)
        .context("parse Xiaomi clipboard service event")?;
    Ok(Some(XiaomiServiceMessage::Clipboard(event)))
}

pub(super) fn is_valid_xiaomi_service_diagnostic(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

/// Convert a machine-readable, data-free helper code into a user-facing hint.
/// This is intentionally a closed list: an unrecognized child-process line
/// cannot become UI text or expose a value it was not designed to carry.
pub(super) fn xiaomi_diagnostic_message(code: &str) -> &'static str {
    match code {
        "peer_discovered" => "已发现一台匿名小米设备，正在检查连接条件",
        "kcp_endpoint_missing" => "设备未公布可用的局域网 KCP 端点",
        "kcp_connecting" => "正在连接设备的局域网 KCP 端点",
        "kcp_connected" => "KCP 传输已建立，正在请求小米物理同步",
        "kcp_open_failed" | "kcp_receive_failed" => "KCP/UDP 传输不可用或被设备中断",
        "physical_sync_accepted" => "设备已接受物理同步，正在执行同账号认证",
        "physical_sync_send_failed" => "无法发送小米物理同步请求",
        "physical_sync_protocol_failed" => "设备返回的物理同步协议不兼容或无效",
        "physical_sync_rejected" => "设备拒绝物理同步请求",
        "physical_sync_missing_device_info" => "设备接受物理同步但未返回必要设备信息",
        "physical_sync_timeout" => {
            "设备未在期限内接受物理同步；请确认两端同一 WLAN、附近互联已开启"
        }
        "physical_keepalive_failed" => "已建立的物理连接未能保持",
        "account_pair_failed" => "同账号 DeviceAuth/AccountPair 认证未完成",
        "message_center_opening" => "认证完成，正在打开 MessageCenter 剪贴板通道",
        "message_center_open_failed" | "message_center_timeout" => {
            "MessageCenter 剪贴板通道未建立或被设备拒绝"
        }
        "device_info_sent" => "正在同步受信设备信息",
        "device_info_accepted" => "设备已确认受信设备信息，正在完成剪贴板授权",
        "device_info_rejected" | "device_info_timeout" => "设备信息同步被拒绝或未获回复",
        "adv_key_sent" => "正在同步局域网受信密钥",
        "adv_key_received" => "局域网受信密钥已确认，剪贴板通道可用",
        "adv_key_rejected" | "adv_key_timeout" => "局域网受信密钥同步被拒绝或未获回复",
        "networking_sync_failed" => "认证后的网络同步载荷失败",
        "message_center_ready" => "MessageCenter 通道已就绪",
        "clipboard_bitmap_unsupported" => {
            "收到 Xiaomi Bitmap MIME（0xEE），当前版本未将它当作普通文件下载"
        }
        "clipboard_mime_unsupported" => "收到无法识别的 Xiaomi 剪贴板 MIME，未开始文件下载",
        "clipboard_file_channel_opening" => "已收到文件公告，正在打开设备文件通道",
        "clipboard_file_received" => "设备文件已完整接收并写入本机剪贴板",
        "clipboard_file_channel_failed" => "文件通道连接或协商失败",
        "clipboard_file_info_failed" => "文件信息请求失败或设备拒绝",
        "clipboard_file_metadata_failed" => "文件内容元数据无效或与公告不一致",
        "clipboard_file_stream_failed" => "文件数据分片传输失败或长度不一致",
        "clipboard_file_persist_failed" => "文件已接收但写入本机失败",
        "clipboard_file_receive_failed" => "设备文件通道未建立或文件传输失败",
        "realtime_route_timeout" => "实时剪贴板通道在期限内未完全就绪",
        _ => "实时连接处于未知的安全诊断阶段",
    }
}

pub(super) fn bounded_metadata(value: String) -> String {
    value.chars().take(512).collect()
}

pub(super) fn register_xiaomi_clipboard_event(
    recent: &mut VecDeque<RecentXiaomiClipboardEvent>,
    source_device_id: &str,
    content_sha256: [u8; 32],
    now: Instant,
) -> bool {
    while recent.front().is_some_and(|event| {
        now.saturating_duration_since(event.received_at) > XIAOMI_EVENT_DEDUP_WINDOW
    }) {
        recent.pop_front();
    }

    if recent.iter().any(|event| {
        event.source_device_id == source_device_id && event.content_sha256 == content_sha256
    }) {
        return false;
    }

    recent.push_back(RecentXiaomiClipboardEvent {
        source_device_id: source_device_id.to_owned(),
        content_sha256,
        received_at: now,
    });
    while recent.len() > MAX_RECENT_XIAOMI_EVENTS {
        recent.pop_front();
    }
    true
}

impl Runtime {
    pub(super) fn handle_xiaomi_clipboard_event(
        self: &Arc<Self>,
        event: XiaomiInboundClipboardEvent,
    ) {
        match event.kind.as_str() {
            "text" => self.handle_xiaomi_clipboard_text_event(event),
            "file_start" => self.handle_xiaomi_clipboard_file_start_event(event),
            "file" => self.handle_xiaomi_clipboard_file_event(event),
            _ => self.set_last_error("Unsupported Xiaomi clipboard service event"),
        }
    }

    pub(super) fn handle_xiaomi_clipboard_file_start_event(
        self: &Arc<Self>,
        event: XiaomiInboundClipboardEvent,
    ) {
        if !event.mime_type.starts_with("image/")
            || event.file_name.trim().is_empty()
            || event.file_name.len() > 1024
            || event.file_name.as_bytes().contains(&0)
            || event.file_name.chars().any(char::is_control)
        {
            return;
        }

        let file_name = event.file_name.trim().to_owned();
        let source_device_id = bounded_metadata(event.source_device_id);
        let source_device_name = bounded_metadata(event.source_device_name);
        let mut start_key = Sha256::new();
        start_key.update([event.sequence_id]);
        start_key.update(event.mime_type.as_bytes());
        start_key.update([0]);
        start_key.update(file_name.as_bytes());
        if !register_xiaomi_clipboard_event(
            &mut self.clipboard.recent_xiaomi_events.lock().unwrap(),
            &source_device_id,
            start_key.finalize().into(),
            Instant::now(),
        ) {
            return;
        }
        if self.tray_flash_enabled() {
            self.trigger_tray_flash();
        }
        if self.notifications_enabled() {
            crate::host::notify::media_receiving("图片", &file_name, Some(&source_device_name));
        }
    }

    pub(super) fn handle_xiaomi_clipboard_text_event(
        self: &Arc<Self>,
        event: XiaomiInboundClipboardEvent,
    ) {
        if event.text.is_empty() {
            return;
        }
        if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled() {
            return;
        }
        if let Ok(records) = self.daemon_history_records() {
            let same_as_latest_from_device = records
                .iter()
                .find(|r| {
                    r.source_device_id
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&event.source_device_id))
                })
                .is_some_and(|r| r.content == event.text);
            let same_as_top = records.first().is_some_and(|r| r.content == event.text);
            if same_as_latest_from_device || same_as_top {
                return;
            }
        }
        if !register_xiaomi_clipboard_event(
            &mut self.clipboard.recent_xiaomi_events.lock().unwrap(),
            &event.source_device_id,
            Sha256::digest(event.text.as_bytes()).into(),
            Instant::now(),
        ) {
            return;
        }
        let clipboard_result = self
            .clipboard
            .monitor
            .lock()
            .unwrap()
            .write_and_suppress(&event.text, std::time::Duration::from_secs(3));
        let timestamp = if event.created_at_ms > 0 {
            event.created_at_ms
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        let source_device_name = bounded_metadata(event.source_device_name);
        let text = event.text;
        let record = ClipboardRecord {
            id: 0,
            content: text.clone(),
            mime_type: "text/plain".into(),
            is_across_devices: true,
            source_device_id: Some(bounded_metadata(event.source_device_id)),
            source_device_name: Some(source_device_name.clone()),
            source_device_type: Some(bounded_metadata(event.source_device_type)),
            created_at_ms: timestamp,
            is_favorite: false,
        };

        if let Err(error) = self.enqueue_record(record) {
            self.set_last_error(format!("Store Xiaomi clipboard event failed: {error}"));
            return;
        }
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_message_center_ready(1);
        match clipboard_result {
            Ok(()) => {
                *self.last_error.lock().unwrap() = None;
                self.queue_tray_text(text.clone());
                if self.tray_flash_enabled() {
                    self.trigger_tray_flash();
                }
                if self.notifications_enabled() {
                    crate::host::notify::text_received(&text, Some(&source_device_name));
                }
            }
            Err(error) => {
                self.set_last_error(format!("Write Xiaomi clipboard to Linux failed: {error}"))
            }
        }
    }

    pub(super) fn handle_xiaomi_clipboard_file_event(
        self: &Arc<Self>,
        event: XiaomiInboundClipboardEvent,
    ) {
        const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
        let result = (|| -> anyhow::Result<(PathBuf, [u8; 32])> {
            if event.file_name.trim().is_empty()
                || event.file_name.len() > 1024
                || event.file_name.as_bytes().contains(&0)
                || event.file_name.chars().any(char::is_control)
            {
                anyhow::bail!("received Xiaomi clipboard file name is invalid");
            }
            let path = Path::new(&event.path)
                .canonicalize()
                .context("received Xiaomi clipboard file does not exist")?;
            let inbound_root = self
                .config
                .data_dir
                .join("xiaomi-inbound")
                .canonicalize()
                .context("Xiaomi inbound directory is unavailable")?;
            if !path.starts_with(&inbound_root) {
                anyhow::bail!("received Xiaomi clipboard file is outside private storage");
            }
            let metadata = path
                .metadata()
                .context("read received Xiaomi clipboard file metadata")?;
            if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_FILE_BYTES {
                anyhow::bail!("received Xiaomi clipboard file size is invalid");
            }
            let mime_code = crate::services::clipboard::topic_payload::MimeCode::from_mime_str(&event.mime_type)
                .context("received Xiaomi clipboard MIME type is unsupported")?;
            if matches!(
                mime_code,
                crate::services::clipboard::topic_payload::MimeCode::Text
                    | crate::services::clipboard::topic_payload::MimeCode::Html
                    | crate::services::clipboard::topic_payload::MimeCode::TextAndHtml
            ) {
                anyhow::bail!("received Xiaomi file used a reserved textual MIME type");
            }
            let mut file =
                std::fs::File::open(&path).context("open received Xiaomi clipboard file")?;
            let mut digest = Sha256::new();
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = std::io::Read::read(&mut file, &mut buffer)
                    .context("hash received Xiaomi clipboard file")?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
            }
            Ok((path, digest.finalize().into()))
        })();
        let (path, content_sha256) = match result {
            Ok(result) => result,
            Err(error) => {
                self.set_last_error(format!("Accept Xiaomi clipboard file failed: {error}"));
                return;
            }
        };
        if !crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled() {
            return;
        }
        if !register_xiaomi_clipboard_event(
            &mut self.clipboard.recent_xiaomi_events.lock().unwrap(),
            &event.source_device_id,
            content_sha256,
            Instant::now(),
        ) {
            return;
        }

        let is_image = event.mime_type.starts_with("image/");
        // Xiaomi 17 can publish image/heic and image/heif. Those files are valid
        // clipboard media, but the small native decoder intentionally supports
        // only the formats needed for direct RGBA clipboard writes. Keep the
        // downloaded file and fall back to file-clipboard handling when decoding
        // is unavailable; a decoder limitation must not discard a valid transfer.
        let mut image_decode_error = None;
        let decoded_image = if is_image {
            match decode_clipboard_image_path(&path) {
                Ok(image) => Some(image),
                Err(error) => {
                    image_decode_error =
                        Some(format!("Decode received Xiaomi image failed: {error}"));
                    None
                }
            }
        } else {
            None
        };
        let is_video = event.mime_type.starts_with("video/");
        let source_device_name = bounded_metadata(event.source_device_name);
        let file_name = event.file_name.trim().to_owned();
        let record = ClipboardRecord {
            id: 0,
            content: path.to_string_lossy().into_owned(),
            mime_type: event.mime_type,
            is_across_devices: true,
            source_device_id: Some(bounded_metadata(event.source_device_id)),
            source_device_name: Some(source_device_name.clone()),
            source_device_type: Some(bounded_metadata(event.source_device_type)),
            created_at_ms: if event.created_at_ms > 0 {
                event.created_at_ms
            } else {
                chrono::Utc::now().timestamp_millis()
            },
            is_favorite: false,
        };
        if let Err(error) = self.enqueue_record(record) {
            self.set_last_error(format!("Store Xiaomi clipboard file failed: {error}"));
            return;
        }
        if !is_image || decoded_image.is_none() {
            // The Flutter window may be closed while the daemon keeps syncing.
            // In that case the minimal GTK tray host owns text/uri-list. This is
            // also the safe fallback for valid image formats that the native RGBA
            // decoder cannot decode.
            self.queue_tray_file(path.clone());
        }
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_message_center_ready(1);
        let clipboard_result = if let Some(image) = decoded_image.as_ref() {
            self.write_decoded_clipboard_image(image)
        } else {
            // Generic files are placed on the desktop clipboard by the Linux GTK
            // frontend as text/uri-list after this persisted event is pumped.
            Ok(())
        };
        let accepted = match clipboard_result {
            Ok(()) if image_decode_error.is_none() => {
                *self.last_error.lock().unwrap() = None;
                true
            }
            Ok(()) => {
                self.set_last_error(image_decode_error.unwrap_or_else(|| {
                    "Received Xiaomi image was kept as a file because it cannot be decoded"
                        .to_owned()
                }));
                // The file is still a valid accepted clipboard item even when the
                // optional native image decoder cannot handle its format.
                true
            }
            Err(error) => {
                self.set_last_error(format!("Write Xiaomi image to Linux failed: {error}"));
                false
            }
        };

        // The event was deduplicated before processing, so this fires once for
        // the first accepted copy even when Xiaomi delivers the same publication
        // over both the inbound and outbound routes. Trigger it after the Linux
        // clipboard write so a failed paste never produces a false notification.
        if accepted {
            if self.tray_flash_enabled() {
                self.trigger_tray_flash();
            }
            if self.notifications_enabled() {
                let media_kind = if is_image {
                    "图片"
                } else if is_video {
                    "视频"
                } else {
                    "文件"
                };
                crate::host::notify::media_received(media_kind, &file_name, Some(&source_device_name));
            }
        }
    }

    pub(super) fn handle_xiaomi_service_message(self: &Arc<Self>, message: XiaomiServiceMessage) {
        match message {
            XiaomiServiceMessage::Clipboard(event) => self.handle_xiaomi_clipboard_event(event),
            XiaomiServiceMessage::Route(event) => {
                if !event.device_name.is_empty()
                    || !event.model_name.is_empty()
                    || !event.market_name.is_empty()
                    || event.screen_state.is_some()
                    || !event.capabilities.is_empty()
                {
                    self.record_peer_device_metadata(
                        &event.device_id,
                        &event.device_name,
                        &event.model_name,
                        &event.market_name,
                        event.screen_state,
                        &event.lyra_version,
                        &event.ssid,
                        &event.capabilities,
                    );
                }
                let id_upper = event.device_id.trim().to_ascii_uppercase();
                let active_devices = {
                    let mut devices = self.transport.connected_xiaomi_devices.lock().unwrap();
                    if event.connected {
                        devices.insert(id_upper.clone());
                    } else {
                        devices.remove(&id_upper);
                    }
                    devices.len()
                };
                if !event.connected {
                    if let Ok(guard) = self.transport.discovery.lock() {
                        if let Some(disc) = guard.as_ref() {
                            disc.clear_device_wlan_endpoint(&id_upper);
                        }
                    }
                    let endpoints_path =
                        self.config.data_dir.join("xiaomi").join("ble-wlan-endpoints.json");
                    if let Ok(bytes) = std::fs::read(&endpoints_path) {
                        if let Ok(mut map) =
                            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(
                                &bytes,
                            )
                        {
                            if let Some(entry) =
                                map.get_mut(&id_upper).and_then(|v| v.as_object_mut())
                            {
                                entry.insert("ip".to_string(), serde_json::Value::String(String::new()));
                                entry.insert("kcp_port".to_string(), serde_json::Value::from(0));
                                if let Ok(out) = serde_json::to_vec(&map) {
                                    let _ = std::fs::write(&endpoints_path, out);
                                }
                            }
                        }
                    }
                }
                if active_devices == 0 {
                    self.transport
                        .client
                        .lock()
                        .unwrap()
                        .mark_transport_disconnected();
                } else {
                    self.transport
                        .client
                        .lock()
                        .unwrap()
                        .mark_message_center_ready(active_devices);
                    *self.last_error.lock().unwrap() = None;
                }
            }
            XiaomiServiceMessage::Diagnostic(code) => {
                self.set_last_error(format!(
                    "小米实时同步诊断：{}",
                    xiaomi_diagnostic_message(&code)
                ));
            }
            XiaomiServiceMessage::State(state) => match state.as_str() {
                "connected" => {
                    let active_devices = self
                        .transport
                        .connected_xiaomi_devices
                        .lock()
                        .unwrap()
                        .len();
                    self.transport
                        .client
                        .lock()
                        .unwrap()
                        .mark_message_center_ready(active_devices.max(1));
                    *self.last_error.lock().unwrap() = None;
                }
                "disconnected" => self
                    .transport
                    .client
                    .lock()
                    .unwrap()
                    .mark_transport_disconnected(),
                "sent" => *self.last_error.lock().unwrap() = None,
                "send_failed" => {
                    self.set_last_error("Xiaomi MessageCenter rejected the clipboard send")
                }
                "listening" => {}
                _ => {}
            },
        }
    }

    pub(super) fn read_xiaomi_service_output(
        self: &Arc<Self>,
        stdout: std::process::ChildStdout,
        generation: u64,
    ) {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if self
                .transport
                .xiaomi_inbound_generation
                .load(Ordering::Acquire)
                != generation
            {
                return;
            }
            if let Ok(Some(message)) = parse_xiaomi_service_message(&line) {
                self.handle_xiaomi_service_message(message);
            } else {
                tracing::info!(line = %line, "Xiaomi helper stdout");
            }
        }
        if self
            .transport
            .xiaomi_inbound_generation
            .load(Ordering::Acquire)
            == generation
        {
            self.transport
                .helper_running
                .store(false, Ordering::Release);
            self.transport
                .connected_xiaomi_devices
                .lock()
                .unwrap()
                .clear();
            self.transport
                .client
                .lock()
                .unwrap()
                .mark_transport_disconnected();
        }
    }
}
