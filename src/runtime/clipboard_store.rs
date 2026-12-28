//! 显式绑定到单个 [`Runtime`] 实例的剪贴板监听与转发状态操作。

use super::sync::inferred_clipboard_file_mime;
use super::clipboard_delivery::ClipboardDeliveryBook;
use super::Runtime;
use crate::host::clipboard::ClipboardMonitor;
use crate::host::lock_policy::{CacheMutex, CriticalMutex};
use crate::host::storage::ClipboardRecord;
use anyhow::Context;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 对齐 macOS `dist_clipboard`：远端剪贴板覆盖本机内容后 120 秒内若无本机新复制，则自动恢复原剪贴板。
pub const REMOTE_CLIPBOARD_RESTORE_TIMEOUT: Duration = Duration::from_secs(120);

/// 对齐 macOS `dist_clipboard`：本机处于锁屏状态时暂存远端剪贴板事件的有界队列容量。
pub const MAX_SCREEN_LOCK_PENDING_ITEMS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClipboardSinkState {
    Pending,
    Applied,
    Persisted,
    MemoryOnly,
    Failed,
}

/// 本地两个落点独立结算；不保存剪贴板正文或文件路径到诊断快照。
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ClipboardApplyOutcome {
    pub source_device_id: String,
    pub sequence: Option<u8>,
    pub system: ClipboardSinkState,
    pub history: ClipboardSinkState,
}

impl ClipboardApplyOutcome {
    pub(super) fn is_pending(&self) -> bool {
        self.system == ClipboardSinkState::Pending || self.history == ClipboardSinkState::Pending
    }
}

impl Runtime {
    pub(crate) fn clipboard_apply_outcomes(&self) -> Vec<ClipboardApplyOutcome> {
        self.clipboard.recent_xiaomi_events.lock().outcomes()
    }

}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardDataSource {
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClipboardBackup {
    Text(String),
    ImagePath(PathBuf),
    Files(Vec<PathBuf>),
}

pub(super) struct RemoteRestoreState {
    pub(super) data_source: ClipboardDataSource,
    pub(super) local_backup: Option<LocalClipboardBackup>,
    pub(super) restore_deadline: Option<Instant>,
}

impl Default for RemoteRestoreState {
    fn default() -> Self {
        Self {
            data_source: ClipboardDataSource::Local,
            local_backup: None,
            restore_deadline: None,
        }
    }
}

/// 状态归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct ClipboardState {
    pub(super) monitor: CriticalMutex<ClipboardMonitor>,
    pub(super) clipboard_monitor_running: AtomicBool,
    pub(super) clipboard_monitor_thread: CriticalMutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) clipboard_polling_suspended: AtomicBool,
    pub(super) recent_xiaomi_events: CacheMutex<ClipboardDeliveryBook>,
    pub(super) outbound: super::clipboard_publication::ClipboardPublisher,
    pub(super) tray_flash_requested: AtomicBool,
    pub(super) tray_flash_changed: tokio::sync::Notify,
    pub(super) restore_state: CacheMutex<RemoteRestoreState>,
    pub(super) screen_locked: AtomicBool,
    pub(super) pending_screen_lock_events: CacheMutex<VecDeque<PendingScreenLockEvent>>,
}

/// 延迟投递仍受收到公告的认证代次约束，不能跨账号或服务重启回放。
pub(super) struct PendingScreenLockEvent {
    event: super::XiaomiInboundClipboardEvent,
    stop: interconnect_core::driver_api::StopToken,
}

pub(super) fn local_clipboard_record_uses_file_transport(record: &ClipboardRecord) -> bool {
    !record
        .mime_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("text/")
}

fn decode_file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .trim()
        .strip_prefix("file://localhost")
        .or_else(|| uri.trim().strip_prefix("file://"))?;
    let decoded = urlencoding::decode(rest).ok()?.into_owned();
    if !decoded.starts_with('/') {
        return None;
    }
    let path = PathBuf::from(decoded);
    if crate::host::clipboard::is_virtual_remote_desktop_fuse_path(&path) {
        return None;
    }
    path.is_file().then_some(path)
}

/// 将 `file://`、`recent://` 或 `trash://` 剪贴板 URI 解析为真实的本地 `PathBuf`。
pub(crate) fn resolve_local_clipboard_uri(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "copy" || trimmed == "cut" {
        return None;
    }
    if trimmed.starts_with("file://") {
        return decode_file_uri_to_path(trimmed);
    }
    if trimmed.starts_with("recent://") || trimmed.starts_with("trash://") {
        let output = std::process::Command::new("gio")
            .args(["info", "-a", "standard::target-uri", trimmed])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some((_, target)) = line.split_once("standard::target-uri:") {
                if let Some(path) = decode_file_uri_to_path(target.trim()) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn extract_resolved_uri_list_paths(text: &str) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "copy" || trimmed == "cut" {
            continue;
        }
        if !(trimmed.starts_with("file://")
            || trimmed.starts_with("recent://")
            || trimmed.starts_with("trash://"))
        {
            return None;
        }
        let resolved = resolve_local_clipboard_uri(trimmed)?;
        paths.push(resolved);
    }
    (!paths.is_empty()).then_some(paths)
}

pub(super) fn local_clipboard_file_record(path: &Path) -> anyhow::Result<ClipboardRecord> {
    const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
    if !path.is_absolute() {
        anyhow::bail!("clipboard file path must be absolute");
    }
    if crate::host::clipboard::is_virtual_remote_desktop_fuse_path(path) {
        anyhow::bail!("skipping virtual remote-desktop FUSE clipboard path");
    }
    let canonical = path
        .canonicalize()
        .context("clipboard file does not exist")?;
    let metadata = canonical
        .metadata()
        .context("read clipboard file metadata")?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        anyhow::bail!("clipboard file must be a regular file no larger than 64 MiB");
    }
    Ok(ClipboardRecord {
        id: 0,
        content: canonical.to_string_lossy().into_owned(),
        mime_type: inferred_clipboard_file_mime(&canonical).to_owned(),
        is_across_devices: false,
        source_device_id: None,
        source_device_name: None,
        source_device_type: None,
        created_at_ms: chrono::Utc::now().timestamp_millis(),
        is_favorite: false,
    })
}

pub(super) fn decode_clipboard_image_path(path: &Path) -> anyhow::Result<image::RgbaImage> {
    const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
    let _heavy = crate::host::memory::begin_heavy_work("clipboard_inbound_image_decode");
    let canonical = path
        .canonicalize()
        .context("clipboard image does not exist")?;
    let metadata = canonical
        .metadata()
        .context("read clipboard image metadata")?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_IMAGE_BYTES {
        anyhow::bail!("clipboard image file size is invalid");
    }

    let reader = image::ImageReader::open(&canonical)
        .context("open clipboard image")?
        .with_guessed_format()
        .context("detect clipboard image format")?;
    let (width, height) = reader
        .into_dimensions()
        .context("read clipboard image dimensions")?;
    let raw_len = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .context("clipboard image dimensions overflow")?;
    if raw_len == 0 || raw_len > MAX_IMAGE_BYTES as usize {
        anyhow::bail!("clipboard image dimensions exceed the 64 MiB RGBA limit");
    }

    let rgba = image::open(&canonical)
        .context("decode clipboard image")?
        .into_rgba8();
    if rgba.as_raw().len() != raw_len {
        anyhow::bail!("decoded clipboard image dimensions do not match its byte length");
    }
    Ok(rgba)
}

impl Runtime {
    /// 文件列表由常驻剪贴板后端持有，确保窗口关闭后系统仍可粘贴。
    pub(crate) fn write_clipboard_files(&self, paths: &[PathBuf]) -> anyhow::Result<()> {
        self.clipboard.monitor.lock()?.write_files_and_suppress(paths)
    }

    pub(crate) fn trigger_tray_flash(&self) {
        self.clipboard
            .tray_flash_requested
            .store(true, Ordering::Release);
        self.clipboard.tray_flash_changed.notify_one();
    }

    /// 仅有一个托盘消费者。提示请求和开关变化都需要唤醒它。
    pub(crate) async fn wait_for_tray_flash_change(&self) {
        self.clipboard.tray_flash_changed.notified().await;
    }

    /// 原子取走并清除同一轮内合并的闪烁请求。
    pub(crate) fn take_tray_flash_requested(&self) -> bool {
        self.clipboard
            .tray_flash_requested
            .swap(false, Ordering::AcqRel)
    }


    pub(crate) fn record_local_clipboard_backup(&self, backup: LocalClipboardBackup) {
        let mut state = self.clipboard.restore_state.lock();
        if state.data_source == ClipboardDataSource::Remote {
            tracing::debug!("User copied locally while REMOTE, cancelling 120s resume timer");
        }
        state.data_source = ClipboardDataSource::Local;
        state.restore_deadline = None;
        state.local_backup = Some(backup);
    }

    pub(crate) fn arm_remote_clipboard_restore_timer(self: &Arc<Self>, now: Instant) {
        let fallback_local = {
            let state = self.clipboard.restore_state.lock();
            if state.local_backup.is_none() {
                self.daemon_history_records().ok().and_then(|records| {
                    records
                        .into_iter()
                        .find(|r| !r.is_across_devices && !r.content.is_empty())
                        .map(|r| {
                            if r.mime_type.starts_with("image/") {
                                LocalClipboardBackup::ImagePath(PathBuf::from(r.content))
                            } else if local_clipboard_record_uses_file_transport(&r) {
                                LocalClipboardBackup::Files(vec![PathBuf::from(r.content)])
                            } else {
                                LocalClipboardBackup::Text(r.content)
                            }
                        })
                })
            } else {
                None
            }
        };
        let mut state = self.clipboard.restore_state.lock();
        if state.local_backup.is_none() {
            state.local_backup = fallback_local;
        }
        state.data_source = ClipboardDataSource::Remote;
        state.restore_deadline = Some(now + REMOTE_CLIPBOARD_RESTORE_TIMEOUT);
    }

    pub(crate) fn check_and_restore_local_clipboard_if_expired(
        self: &Arc<Self>,
        now: Instant,
    ) -> bool {
        let backup_to_restore = {
            let mut state = self.clipboard.restore_state.lock();
            if state.data_source != ClipboardDataSource::Remote {
                return false;
            }
            let Some(deadline) = state.restore_deadline else {
                return false;
            };
            if now < deadline {
                return false;
            }
            state.data_source = ClipboardDataSource::Local;
            state.restore_deadline = None;
            state.local_backup.clone()
        };
        match backup_to_restore {
            Some(LocalClipboardBackup::Text(text)) => {
                if let Ok(monitor) = self.clipboard.monitor.lock() {
                    let _ = monitor.write_and_suppress(&text, Duration::from_secs(3));
                }
            }
            Some(LocalClipboardBackup::ImagePath(path)) => {
                if self.write_clipboard_image_path(&path).is_err() {
                    let _ = self.write_clipboard_files(&[path]);
                }
            }
            Some(LocalClipboardBackup::Files(paths)) => {
                let _ = self.write_clipboard_files(&paths);
            }
            None => {
                if let Ok(monitor) = self.clipboard.monitor.lock() {
                    let _ = monitor.write_and_suppress("", Duration::from_secs(3));
                }
            }
        }
        true
    }

    pub(crate) fn is_screen_locked(&self) -> bool {
        self.clipboard.screen_locked.load(Ordering::Acquire)
    }

    pub(crate) fn set_screen_locked(self: &Arc<Self>, locked: bool) -> usize {
        let was_locked = self.clipboard.screen_locked.swap(locked, Ordering::AcqRel);
        if locked || !was_locked {
            return 0;
        }
        let pending: Vec<PendingScreenLockEvent> = self
            .clipboard
            .pending_screen_lock_events
            .lock()
            .drain(..)
            .collect();
        let mut count = 0;
        for pending in pending {
            if self.handle_xiaomi_clipboard_event(&pending.stop, pending.event) {
                count += 1;
            }
        }
        count
    }

    pub(super) fn queue_screen_locked_clipboard_event(
        &self,
        stop: &interconnect_core::driver_api::StopToken,
        event: super::XiaomiInboundClipboardEvent,
    ) -> Option<super::XiaomiInboundClipboardEvent> {
        let mut queue = self.clipboard.pending_screen_lock_events.lock();
        if !self.is_screen_locked() {
            return Some(event);
        }
        if queue.len() >= MAX_SCREEN_LOCK_PENDING_ITEMS {
            if let Some(old) = queue.pop_front() {
                self.discard_pending_clipboard_file(&old.event);
            }
        }
        queue.push_back(PendingScreenLockEvent { event, stop: stop.clone() });
        None
    }

    pub(super) fn clear_pending_screen_lock_events(&self) {
        for pending in self.clipboard.pending_screen_lock_events.lock().drain(..) {
            self.discard_pending_clipboard_file(&pending.event);
        }
    }

    /// 只清理由本次接收产生、尚未移交历史的私有文件。
    pub(super) fn discard_pending_clipboard_file(&self, event: &super::XiaomiInboundClipboardEvent) {
        if event.kind != "file" { return; }
        let Ok(root) = self.config.data_dir.join("xiaomi-inbound").canonicalize() else { return; };
        let Ok(path) = std::path::Path::new(&event.path).canonicalize() else { return; };
        if path.parent() == Some(root.as_path()) && path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn record_local_clipboard_paths(
        self: &Arc<Self>,
        paths: &[PathBuf],
    ) -> anyhow::Result<Option<String>> {
        if paths.is_empty() {
            return Ok(None);
        }
        self.record_local_clipboard_backup(LocalClipboardBackup::Files(paths.to_vec()));
        if paths.len() == 1 {
            let record = local_clipboard_file_record(&paths[0])?;
            let content = record.content.clone();
            let record = self.enqueue_record(record)?;
            self.forward_local_clipboard_record(&record);
            return Ok(Some(content));
        }
        let mut canonical_paths = Vec::with_capacity(paths.len());
        let mut last_content = String::new();
        for p in paths {
            let record = local_clipboard_file_record(p)?;
            canonical_paths.push(record.content.clone());
            last_content = record.content.clone();
            let _ = self.enqueue_record(record);
        }
        let _ = self.send_xiaomi_files(&canonical_paths);
        Ok(Some(last_content))
    }

    pub(crate) fn capture_local_clipboard_event(
        self: &Arc<Self>,
    ) -> anyhow::Result<Option<String>> {
        if self.is_screen_locked() {
            return Ok(None);
        }
        let Some(event) = self.clipboard.monitor.lock()?.poll() else {
            return Ok(None);
        };
        if !event.files.is_empty() {
            return self.record_local_clipboard_paths(&event.files);
        }
        if let (Some(text), None) = (&event.text, &event.image) {
            if let Some(paths) = extract_resolved_uri_list_paths(text) {
                return self.record_local_clipboard_paths(&paths);
            }
        }
        let (content, precomputed_thumbnail) = match (event.text, event.png_bytes, event.image) {
            (Some(text), None, None) if !text.is_empty() => {
                self.record_local_clipboard_backup(LocalClipboardBackup::Text(text.clone()));
                (text, None)
            }
            (None, Some(png_bytes), None) => {
                let persisted = self
                    .history
                    .persist_local_clipboard_png(&png_bytes)
                    .context("store local clipboard PNG")?;
                drop(png_bytes);
                self.record_local_clipboard_backup(LocalClipboardBackup::ImagePath(
                    persisted.path.clone(),
                ));
                (
                    persisted.path.to_string_lossy().into_owned(),
                    Some(persisted.thumbnail),
                )
            }
            (None, None, Some(image)) => {
                let persisted = self
                    .history
                    .persist_local_clipboard_image(&image)
                    .context("store local clipboard image")?;
                drop(image);
                self.record_local_clipboard_backup(LocalClipboardBackup::ImagePath(
                    persisted.path.clone(),
                ));
                (
                    persisted.path.to_string_lossy().into_owned(),
                    Some(persisted.thumbnail),
                )
            }
            _ => return Ok(None),
        };
        let record = self.enqueue_record(ClipboardRecord {
            id: 0,
            content: content.clone(),
            mime_type: event.mime_type,
            is_across_devices: false,
            source_device_id: None,
            source_device_name: None,
            source_device_type: None,
            created_at_ms: event.timestamp_ms,
            is_favorite: false,
        })?;
        self.forward_local_clipboard_record_with_thumbnail(&record, precomputed_thumbnail);
        Ok(Some(content))
    }

    /// 由运行时而非前端 UI 负责自动转发本机剪贴板变更，保证主窗口关闭常驻托盘时出站同步仍持续生效。
    pub(crate) fn forward_local_clipboard_record(self: &Arc<Self>, record: &ClipboardRecord) {
        self.forward_local_clipboard_record_with_thumbnail(record, None);
    }

    fn forward_local_clipboard_record_with_thumbnail(
        self: &Arc<Self>,
        record: &ClipboardRecord,
        precomputed_thumbnail: Option<Vec<u8>>,
    ) {
        let message_center_ready = matches!(
            self.transport.client.state(),
            crate::runtime::sync_state::SyncState::MessageCenterReady { .. }
        );
        let has_ble = self.has_ble_central()
            || self.current_visible_discovered_devices().iter().any(|d| {
                d.has_ble()
                    || d.protocol == crate::continuity::discovery::mdns::DiscoveryProtocol::XiaomiBle
            });

        if !self.transport.service_requested.load(Ordering::Acquire)
            || (!message_center_ready && !has_ble)
        {
            return;
        }
        // 发送失败时仅记录有界诊断信息；即使对端断开，本机剪贴板事件仍须正常落库记录。
        let _ = if local_clipboard_record_uses_file_transport(record) {
            self.send_xiaomi_file_with_thumbnail(
                &record.content,
                Some(&record.mime_type),
                precomputed_thumbnail,
            )
        } else {
            self.send_xiaomi_text(&record.content)
        };
    }

    pub(crate) fn start_clipboard_monitor_worker(self: &Arc<Self>) -> anyhow::Result<()> {
        let runtime = self;
        let mut worker = runtime.clipboard.clipboard_monitor_thread.lock()?;
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if runtime
            .clipboard
            .clipboard_monitor_running
            .swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let interval = Duration::from_millis(runtime.config.poll_interval_ms.clamp(100, 5_000));
        let weak_owner = Arc::downgrade(self);
        let spawn = std::thread::Builder::new()
            .name("clipboard-monitor".into())
            .spawn(move || {
                let wait_handle = {
                    let Some(owner) = weak_owner.upgrade() else { return; };
                    let Ok(monitor) = owner.clipboard.monitor.lock() else {
                        owner
                            .clipboard
                            .clipboard_monitor_running
                            .store(false, Ordering::Release);
                        return;
                    };
                    monitor.prime();
                    monitor.wait_handle()
                };
                while let Some(owner) = weak_owner.upgrade() {
                    if !owner.clipboard.clipboard_monitor_running.load(Ordering::Acquire) {
                        break;
                    }
                    if !owner
                        .clipboard
                        .clipboard_polling_suspended
                        .load(Ordering::Acquire)
                        && !owner.is_screen_locked()
                    {
                        let _ = owner.check_and_restore_local_clipboard_if_expired(Instant::now());
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            owner.capture_local_clipboard_event()
                        })) {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                owner.set_last_error(format!(
                                    "Capture local clipboard failed: {error}"
                                ));
                            }
                            Err(_) => {
                                owner.set_last_error(
                                    "Native clipboard monitor stopped after an internal error",
                                );
                                owner
                                    .clipboard
                                    .clipboard_monitor_running
                                    .store(false, Ordering::Release);
                                break;
                            }
                        }
                    }
                    drop(owner);
                    wait_handle.wait_for_change(interval);
                }
            });
        let handle = match spawn {
            Ok(handle) => handle,
            Err(error) => {
                runtime
                    .clipboard
                    .clipboard_monitor_running
                    .store(false, Ordering::Release);
                anyhow::bail!("start clipboard monitor thread: {error}")
            }
        };
        *worker = Some(handle);
        Ok(())
    }

    pub(crate) fn stop_clipboard_monitor(self: &Arc<Self>) {
        let runtime = self;
        let mut handle = None;
        runtime.clipboard.clipboard_monitor_thread.teardown(|worker| {
            runtime
                .clipboard
                .clipboard_monitor_running
                .store(false, Ordering::Release);
            runtime.clipboard.monitor.teardown(|monitor| monitor.wake());
            handle = worker.take();
        });
        if let Some(handle) = handle {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }

    pub(crate) fn write_clipboard_image_path(self: &Arc<Self>, path: &Path) -> anyhow::Result<()> {
        let rgba = decode_clipboard_image_path(path)?;
        self.write_decoded_clipboard_image(&rgba)
    }

    pub(crate) fn write_decoded_clipboard_image(
        self: &Arc<Self>,
        image: &image::RgbaImage,
    ) -> anyhow::Result<()> {
        self.clipboard
            .monitor
            .lock()?
            .write_image_and_suppress(
                image.width() as usize,
                image.height() as usize,
                image.as_raw(),
            )
    }
}

#[cfg(test)]
mod restore_and_lock_tests {
    use super::*;

    #[test]
    fn remote_restore_state_tracks_120s_deadline_and_cancels_on_local_copy() {
        let mut state = RemoteRestoreState::default();
        assert_eq!(state.data_source, ClipboardDataSource::Local);

        state.local_backup = Some(LocalClipboardBackup::Text("original-local".into()));
        let t0 = Instant::now();
        state.data_source = ClipboardDataSource::Remote;
        state.restore_deadline = Some(t0 + REMOTE_CLIPBOARD_RESTORE_TIMEOUT);

        // 120 秒内：尚未过期
        assert!(t0 + Duration::from_secs(119) < state.restore_deadline.unwrap());
        // 达到 120 秒：已过期
        assert!(t0 + Duration::from_secs(120) >= state.restore_deadline.unwrap());

        // 处于 REMOTE 来源状态时发生本地复制：取消恢复定时器并更新本地备份
        state.data_source = ClipboardDataSource::Local;
        state.restore_deadline = None;
        state.local_backup = Some(LocalClipboardBackup::Text("new-local".into()));
        assert!(state.restore_deadline.is_none());
        assert_eq!(
            state.local_backup,
            Some(LocalClipboardBackup::Text("new-local".into()))
        );
    }
}
