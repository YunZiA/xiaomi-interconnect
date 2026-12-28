//! 显式绑定到单个 [`Runtime`] 实例的服务事件消费与本地投递处理。

use super::clipboard::decode_clipboard_image_path;
use super::clipboard_source::{needs_device_name, ClipboardDeviceNames};
use super::clipboard_delivery::{ApplyPlan, ClipboardDeliveryBook};
use super::clipboard_store::ClipboardSinkState;
use super::Runtime;
use super::XiaomiInboundClipboardEvent;
use super::XiaomiServiceMessage;
use anyhow::Context;
use crate::host::storage::ClipboardRecord;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;


/// 将无敏感数据的机器可读诊断码映射为用户可读提示；
/// 此处刻意采用封闭白名单，避免未知状态码演变为 UI 文案或泄露协议原文。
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

/// 无序号的历史查询仅在账本没有近期身份时使用栈顶抑制，不能阻止失败落点恢复。
fn register_xiaomi_clipboard_text_event(
    recent: &mut ClipboardDeliveryBook,
    records: &[ClipboardRecord],
    source_device_id: &str,
    sequence: Option<u8>,
    text: &str,
    now: Instant,
) -> Option<ApplyPlan> {
    let historical_duplicate = sequence.is_none() && records.first().is_some_and(|record| {
        record.is_across_devices
            && record.content == text
            && record
                .source_device_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(source_device_id))
    });
    recent.begin(
        source_device_id,
        sequence,
        Sha256::digest(text.as_bytes()).into(),
        historical_duplicate,
        now,
    )
}

impl Runtime {
    fn record_clipboard_outcome(self: &Arc<Self>, plan: ApplyPlan, system: Option<&anyhow::Result<()>>, history: Option<&anyhow::Result<(ClipboardRecord, bool)>>, path: Option<&Path>) {
        let mut book = self.clipboard.recent_xiaomi_events.lock();
        let outcome = match path {
            Some(path) => book.settle_file(plan, system, history, Instant::now(), Some(path)),
            None => book.settle(plan, system, history, Instant::now()),
        };
        drop(book);
        if let Some(Err(error)) = system {
            self.set_last_error(format!("写入系统剪贴板失败：{error}"));
        } else if let Some(Err(error)) = history {
            self.set_last_error(format!("剪贴板历史保存失败：{error}"));
        } else if outcome.as_ref().is_some_and(|outcome|
            outcome.system == ClipboardSinkState::Applied && outcome.history != ClipboardSinkState::Failed) {
            *self.last_error.lock() = None;
        }
        self.changes.notify(super::Domain::Clipboard);
    }
    pub(super) fn handle_xiaomi_clipboard_event(
        self: &Arc<Self>,
        stop: &interconnect_core::driver_api::StopToken,
        event: XiaomiInboundClipboardEvent,
    ) -> bool {
        // 代次关闭与本地投递串行化；在旧账号真正停止后不能再写系统剪贴板。
        let mut pending = Some(event);
        let delivered = stop.with_running(|| {
            let event = pending.take().expect("剪贴板事件只消费一次");
            if !self.cross_device_flow_enabled() || !self.clipboard_sync_enabled() {
                self.discard_pending_clipboard_file(&event);
                return Ok(false);
            }
            self.deliver_xiaomi_clipboard_event(stop, event);
            Ok(true)
        });
        if let Some(event) = pending {
            self.discard_pending_clipboard_file(&event);
        }
        delivered.unwrap_or(false)
    }

    fn deliver_xiaomi_clipboard_event(
        self: &Arc<Self>,
        stop: &interconnect_core::driver_api::StopToken,
        mut event: XiaomiInboundClipboardEvent,
    ) {
        if needs_device_name(&event.source_device_id, &event.source_device_name) {
            let mut names = ClipboardDeviceNames::new(self);
            if let Some(name) = names.resolve(&event.source_device_id, &event.source_device_name) {
                event.source_device_name = name.to_owned();
            }
        }
        if matches!(event.kind.as_str(), "text" | "file") {
            let Some(ready) = self.queue_screen_locked_clipboard_event(stop, event) else {
                return;
            };
            event = ready;
        }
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
        if !self.clipboard.recent_xiaomi_events.lock().register_announcement(
            &source_device_id,
            Some(event.sequence_id),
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
        if !self.clipboard_sync_enabled() {
            return;
        }
        let records = if event.sequence_known { Vec::new() } else { self.daemon_history_records().unwrap_or_default() };
        let received = Instant::now();
        let Some(plan) = register_xiaomi_clipboard_text_event(
            &mut self.clipboard.recent_xiaomi_events.lock(),
            &records,
            &event.source_device_id,
            event.sequence_known.then_some(event.sequence_id),
            &event.text,
            received,
        ) else {
            return;
        };
        let timestamp = if event.created_at_ms > 0 {
            event.created_at_ms
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        let source_device_id = bounded_metadata(event.source_device_id);
        let source_device_name = bounded_metadata(event.source_device_name);
        let source_device_type = bounded_metadata(event.source_device_type);
        let text = event.text;
        let record = ClipboardRecord {
            id: 0,
            content: text.clone(),
            mime_type: "text/plain".into(),
            is_across_devices: true,
            source_device_id: Some(source_device_id),
            source_device_name: Some(source_device_name.clone()),
            source_device_type: Some(source_device_type),
            created_at_ms: timestamp,
            is_favorite: false,
        };

        let (clipboard_result, history_result) = plan.execute(|| {
            self.arm_remote_clipboard_restore_timer(Instant::now());
            self.clipboard.monitor.lock()?
                .write_and_suppress(&text, std::time::Duration::from_secs(3))
        }, || self.enqueue_record_with_storage(record));
        self.record_clipboard_outcome(plan, clipboard_result.as_ref(), history_result.as_ref(), None);
        if matches!(clipboard_result, Some(Ok(()))) {
            if self.tray_flash_enabled() {
                self.trigger_tray_flash();
            }
            if self.notifications_enabled() {
                crate::host::notify::text_received(&text, Some(&source_device_name));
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
            let inbound_dir = self.config.data_dir.join("xiaomi-inbound");
            let _ = std::fs::create_dir_all(&inbound_dir);
            let inbound_root = inbound_dir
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
        if !self.clipboard_sync_enabled() {
            return;
        }
        let received = Instant::now();
        // 同一公告可包含内容相同但名称或 MIME 不同的多个文件，不能仅以文件哈希合并。
        let mut identity_digest = Sha256::new();
        identity_digest.update(content_sha256);
        identity_digest.update(event.file_name.as_bytes());
        identity_digest.update([0]);
        identity_digest.update(event.mime_type.as_bytes());
        let Some(plan) = self.clipboard.recent_xiaomi_events.lock().begin(
            &event.source_device_id,
            event.sequence_known.then_some(event.sequence_id),
            identity_digest.finalize().into(),
            false,
            received,
        ) else {
            return;
        };

        let is_image = event.mime_type.starts_with("image/");
        // 部分小米设备会发布 `image/heic` / `image/heif`；虽然本地轻量解码器仅覆盖直接写入 RGBA 剪贴板所需格式，
        // 这些文件仍是有效的剪贴板媒体。解码不可用时保留已下载文件并回退为文件剪贴板处理，不能因解码器限制丢弃有效传输。
        let mut image_decode_error = None;
        let decoded_image = if plan.system && is_image {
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
        let (clipboard_result, history_result) = plan.execute(|| {
            self.arm_remote_clipboard_restore_timer(Instant::now());
            if let Some(image) = decoded_image.as_ref() {
                self.write_decoded_clipboard_image(image)
            } else {
                self.write_clipboard_files(&[path.clone()])
            }
        }, || self.enqueue_record_with_storage(record));
        self.record_clipboard_outcome(plan, clipboard_result.as_ref(), history_result.as_ref(), Some(&path));
        // 仅实际成功写入系统剪贴板的那一轮触发提示；补写历史不重复弹窗。
        if matches!(clipboard_result, Some(Ok(()))) {
            if let Some(error) = image_decode_error { self.set_last_error(error); }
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

    pub(super) fn handle_xiaomi_service_message(
        self: &Arc<Self>,
        generation: &Arc<super::sync::ServiceGeneration>,
        message: XiaomiServiceMessage,
    ) {
        match message {
            XiaomiServiceMessage::Clipboard(event) => {
                self.handle_xiaomi_clipboard_event(&generation.stop, event);
                return;
            }
            XiaomiServiceMessage::Route(event) => {
                if !event.ip.is_empty() && event.kcp_port > 0 && event.kcp_port <= u32::from(u16::MAX) {
                    if let Some(disc) = generation.discovery.as_ref() {
                        disc.update_device_wlan_endpoint(
                            &event.device_id,
                            &event.device_name,
                            &event.ip,
                            event.kcp_port as u16,
                        );
                    }
                }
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
                let Some(connected) = event.connected else {
                    return;
                };
                let id_upper = event.device_id.trim().to_ascii_uppercase();
                let active_devices = match generation.peers.write() {
                    Ok(mut peers) => {
                        if connected {
                            peers.connected_xiaomi_devices.insert(id_upper.clone());
                        } else {
                            peers.connected_xiaomi_devices.remove(&id_upper);
                        }
                        peers.connected_xiaomi_devices.len()
                    }
                    Err(error) => {
                        tracing::error!(%error, "服务代次对端路由表锁已中毒，跳过连接态更新");
                        return;
                    }
                };
                if !connected {
                    tracing::debug!(%id_upper, "Xiaomi helper route disconnected; retaining cached WLAN endpoint for reconnect");
                }
                if active_devices == 0 {
                    self.transport
                        .client
                        .mark_transport_disconnected();
                } else {
                    self.transport
                        .client
                        .mark_message_center_ready(active_devices);
                    *self.last_error.lock() = None;
                }
            }
            XiaomiServiceMessage::Diagnostic(code) => {
                self.set_last_error(format!(
                    "小米实时同步诊断：{}",
                    xiaomi_diagnostic_message(&code)
                ));
            }
        }
        self.changes.notify(super::Domain::Device);
    }

}

#[cfg(test)]
mod clipboard_text_dedup_tests {
    use super::*;
    use super::super::clipboard_delivery::DEDUP_WINDOW;
    use std::time::Duration;

    fn record(text: &str, source: Option<&str>) -> ClipboardRecord {
        ClipboardRecord {
            id: 0,
            content: text.to_owned(),
            mime_type: "text/plain".into(),
            is_across_devices: source.is_some(),
            source_device_id: source.map(str::to_owned),
            source_device_name: None,
            source_device_type: None,
            created_at_ms: 0,
            is_favorite: false,
        }
    }

    #[test]
    fn repeated_phone_text_is_accepted_after_a_newer_clipboard_change() {
        let mut recent = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let first = register_xiaomi_clipboard_text_event(
            &mut recent, &[], "phone", None, "A", now
        ).unwrap();
        let phone_a = record("A", Some("phone"));
        recent.settle(first, Some(&Ok(())), Some(&Ok((phone_a.clone(), true))), now);
        assert!(register_xiaomi_clipboard_text_event(
            &mut recent, &[phone_a.clone()], "phone", None, "A", now
        ).is_none());

        for source in [None, Some("another phone")] {
            let records = [record("B", source), phone_a.clone()];
            let after_window = now + DEDUP_WINDOW + Duration::from_millis(1);
            assert!(register_xiaomi_clipboard_text_event(
                &mut recent, &records, "phone", None, "A", after_window
            ).is_some());
            assert!(register_xiaomi_clipboard_text_event(
                &mut recent, &records, "phone", None, "A", after_window
            ).is_none());
            recent.clear();
        }
    }

    #[test]
    fn local_record_with_same_text_does_not_block_remote_device_record() {
        let mut recent = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let local_first = record("tty7pair", None);

        // 栈顶是「本机」同文记录时，远端设备复制同一内容仍应独立入库为远端设备记录。
        assert!(register_xiaomi_clipboard_text_event(
            &mut recent,
            &[local_first.clone()],
            "phone",
            None,
            "tty7pair",
            now,
        ).is_some());
        // 同一远端设备紧接着的重复通道投递仍被去重。
        assert!(register_xiaomi_clipboard_text_event(
            &mut recent,
            &[local_first],
            "phone",
            None,
            "tty7pair",
            now,
        ).is_none());
    }

    #[test]
    fn known_sequence_distinguishes_repeated_content_and_deduplicates_cross_transport_delivery() {
        let mut recent = ClipboardDeliveryBook::default();
        let now = Instant::now();
        let records = [record("A", Some("abcdef01"))];
        assert!(register_xiaomi_clipboard_text_event(&mut recent, &records, "abcdef01", Some(0), "A", now).is_some());
        assert!(register_xiaomi_clipboard_text_event(&mut recent, &records, "ABCDEF01", Some(0), "A", now).is_none());
        assert!(register_xiaomi_clipboard_text_event(&mut recent, &records, "abcdef01", Some(1), "A", now).is_some());
    }
}
