//! history operations on an explicitly owned runtime.

use super::PendingClipboardEvent;
use super::Runtime;
use super::MAX_HISTORY_ITEMS;
use super::MAX_HISTORY_TTL_SECONDS;
use super::MAX_PENDING_EVENTS;
use super::MAX_PENDING_EVENT_BYTES;
use super::MIN_HISTORY_TTL_SECONDS;
use crate::host::clipboard::ClipboardImage;
use crate::host::config::DEFAULT_TTL_SECONDS;
use crate::host::storage::ClipboardRecord;
use crate::host::storage::Database;
use crate::host::storage::MAX_RECORD_CONTENT_BYTES;
use anyhow::Context;
use image::codecs::png::PngEncoder;
use image::ExtendedColorType;
use image::ImageEncoder;
use sha2::Digest;
use sha2::Sha256;
use std::collections::VecDeque;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

/// State belongs to one Runtime instance; no process-global lookup.
pub(super) struct HistoryState {
    pub(super) db: Arc<Database>,
    pub(super) runtime_history: Mutex<VecDeque<ClipboardRecord>>,
    pub(super) runtime_record_id: AtomicI64,
    pub(super) pending_events: Mutex<VecDeque<PendingClipboardEvent>>,
    pub(super) next_event_sequence: AtomicU64,
    pub(super) history_write_lock: Mutex<()>,
    pub(super) history_persistence: AtomicBool,
    pub(super) history_ttl_seconds: AtomicI64,
}

pub(super) fn runtime_image_directory(data_dir: &Path) -> PathBuf {
    data_dir.join("clipboard_runtime_images")
}

pub(super) fn clear_ephemeral_clipboard_content(data_dir: &Path) -> anyhow::Result<()> {
    for directory in [
        data_dir.join("clipboard_images"),
        runtime_image_directory(data_dir),
        data_dir.join("xiaomi-inbound"),
    ] {
        match std::fs::remove_dir_all(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("clear ephemeral clipboard content"),
        }
    }
    Ok(())
}

pub(super) fn pending_record_bytes(record: &ClipboardRecord) -> usize {
    record
        .content
        .len()
        .saturating_add(record.mime_type.len())
        .saturating_add(record.source_device_id.as_deref().map_or(0, str::len))
        .saturating_add(record.source_device_name.as_deref().map_or(0, str::len))
        .saturating_add(record.source_device_type.as_deref().map_or(0, str::len))
}

pub(super) fn trim_pending_events(
    events: &mut VecDeque<PendingClipboardEvent>,
    incoming_bytes: usize,
) {
    let mut pending_bytes = events
        .iter()
        .map(|event| pending_record_bytes(&event.record))
        .sum::<usize>();
    while events.len() >= MAX_PENDING_EVENTS
        || pending_bytes.saturating_add(incoming_bytes) > MAX_PENDING_EVENT_BYTES
    {
        let Some(oldest) = events.pop_front() else {
            break;
        };
        pending_bytes = pending_bytes.saturating_sub(pending_record_bytes(&oldest.record));
    }
}

pub(super) fn pending_event_batch(
    events: &VecDeque<PendingClipboardEvent>,
    after: u64,
    limit: usize,
) -> (Vec<PendingClipboardEvent>, u64, bool) {
    let gap = events
        .front()
        .is_some_and(|oldest| after.saturating_add(1) < oldest.sequence);
    let selected = events
        .iter()
        .filter(|event| event.sequence > after)
        .take(limit.clamp(1, 64))
        .cloned()
        .collect::<Vec<_>>();
    let next_cursor = selected.last().map_or(after, |event| event.sequence);
    (selected, next_cursor, gap)
}

impl Runtime {
    pub(crate) fn history_persistence_enabled(self: &Arc<Self>) -> bool {
        self.history.history_persistence.load(Ordering::Acquire)
    }

    pub(crate) fn prune_runtime_history(self: &Arc<Self>, history: &mut VecDeque<ClipboardRecord>) {
        let cutoff = chrono::Utc::now().timestamp_millis()
            - self.history.history_ttl_seconds.load(Ordering::Acquire) * 1000;
        history.retain(|record| record.is_favorite || record.created_at_ms >= cutoff);
        while history.len() > MAX_HISTORY_ITEMS {
            history.pop_front();
        }
    }

    pub(crate) fn runtime_history_snapshot(self: &Arc<Self>) -> Vec<ClipboardRecord> {
        let mut history = self.history.runtime_history.lock().unwrap();
        self.prune_runtime_history(&mut history);
        history.iter().cloned().collect()
    }

    pub(crate) fn enqueue_record(
        self: &Arc<Self>,
        mut record: ClipboardRecord,
    ) -> anyhow::Result<ClipboardRecord> {
        if record.content.len() > MAX_RECORD_CONTENT_BYTES {
            anyhow::bail!("clipboard record exceeds the 4 MiB content limit");
        }
        let _history_write_guard = self.history.history_write_lock.lock().unwrap();
        if self.history_persistence_enabled() {
            record.id = self.history.db.add_record(&record)?;
        } else {
            record.id = self
                .history
                .runtime_record_id
                .fetch_add(1, Ordering::Relaxed);
            let mut history = self.history.runtime_history.lock().unwrap();
            self.prune_runtime_history(&mut history);
            history.push_back(record.clone());
            self.prune_runtime_history(&mut history);
        }
        let record_bytes = pending_record_bytes(&record);
        let sequence = self
            .history
            .next_event_sequence
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let mut events = self.history.pending_events.lock().unwrap();
        trim_pending_events(&mut events, record_bytes);
        events.push_back(PendingClipboardEvent {
            sequence,
            record: record.clone(),
        });
        Ok(record)
    }

    pub(crate) fn persist_local_clipboard_image(
        self: &Arc<Self>,
        image: &ClipboardImage,
    ) -> anyhow::Result<PathBuf> {
        const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
        let expected_len = image
            .width
            .checked_mul(image.height)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("clipboard image dimensions overflow")?;
        if image.width == 0 || image.height == 0 || image.rgba.len() != expected_len {
            anyhow::bail!("clipboard image has invalid RGBA dimensions");
        }

        let _history_write_guard = self.history.history_write_lock.lock().unwrap();
        let image_dir = if self.history_persistence_enabled() {
            self.config.data_dir.join("clipboard_images")
        } else {
            runtime_image_directory(&self.config.data_dir)
        };
        std::fs::create_dir_all(&image_dir).context("create clipboard image directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&image_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        let digest = Sha256::digest(&image.rgba);
        let destination = image_dir.join(format!("{}.png", hex::encode(digest)));
        if destination
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            return Ok(destination);
        }

        let temporary = image_dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let encode_result = (|| -> anyhow::Result<()> {
            let file =
                std::fs::File::create(&temporary).context("create temporary clipboard image")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
            }

            // Stream the PNG directly to disk. Keeping a second Vec for the
            // encoded image doubled the peak allocation for large clipboard
            // images (raw RGBA + compressed PNG) on the UI-triggered FFI path.
            let width = u32::try_from(image.width).context("clipboard image width is too large")?;
            let height =
                u32::try_from(image.height).context("clipboard image height is too large")?;
            let mut output = BufWriter::new(file);
            PngEncoder::new(&mut output)
                .write_image(&image.rgba, width, height, ExtendedColorType::Rgba8)
                .context("encode clipboard image as PNG")?;
            output.flush().context("flush temporary clipboard image")?;
            drop(output);

            let encoded_len = std::fs::metadata(&temporary)
                .context("inspect temporary clipboard image")?
                .len();
            if encoded_len == 0 || encoded_len > MAX_IMAGE_BYTES as u64 {
                anyhow::bail!("encoded clipboard image exceeds the 64 MiB limit");
            }
            Ok(())
        })();
        if let Err(error) = encode_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&temporary, &destination) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error).context("commit clipboard image");
        }
        Ok(destination)
    }

    pub(crate) fn delete_record(self: &Arc<Self>, id: i64) -> i32 {
        if self.history_persistence_enabled() {
            return self.history.db.delete_record(id).map(|_| 0).unwrap_or(-1);
        }
        self.history
            .runtime_history
            .lock()
            .unwrap()
            .retain(|record| record.id != id);
        0
    }

    pub(crate) fn toggle_favorite(self: &Arc<Self>, id: i64) -> i32 {
        if self.history_persistence_enabled() {
            return self
                .history
                .db
                .toggle_favorite(id)
                .map(i32::from)
                .unwrap_or(-1);
        }
        let mut history = self.history.runtime_history.lock().unwrap();
        let Some(record) = history.iter_mut().find(|record| record.id == id) else {
            return -1;
        };
        record.is_favorite = !record.is_favorite;
        i32::from(record.is_favorite)
    }

    pub(crate) fn clear_history(self: &Arc<Self>) -> i32 {
        if self.history_persistence_enabled() {
            return self
                .history
                .db
                .clear_history()
                .map(|count| count as i32)
                .unwrap_or(-1);
        }
        let mut history = self.history.runtime_history.lock().unwrap();
        let before = history.len();
        history.retain(|record| record.is_favorite);
        (before - history.len()) as i32
    }

    pub(crate) fn get_history_persistence(self: &Arc<Self>) -> i32 {
        i32::from(self.history_persistence_enabled())
    }

    pub(crate) fn set_history_persistence(self: &Arc<Self>, enabled: i32) -> i32 {
        let enabled = enabled != 0;
        let app = self;
        let _history_write_guard = app.history.history_write_lock.lock().unwrap();
        if app.history.history_persistence.load(Ordering::Acquire) == enabled {
            return 0;
        }

        if !enabled {
            // Stop new records from reaching the persistent store before clearing it.
            // This closes the small race where a clipboard event arrives during the
            // switch from persistent history to process-lifetime history.
            app.history
                .history_persistence
                .store(false, Ordering::Release);
            if let Err(error) = app.history.db.clear_all_history() {
                app.history
                    .history_persistence
                    .store(true, Ordering::Release);
                self.set_last_error(format!("clear local clipboard history failed: {error}"));
                return -1;
            }
            if let Err(error) = clear_ephemeral_clipboard_content(&app.config.data_dir) {
                app.history
                    .history_persistence
                    .store(true, Ordering::Release);
                self.set_last_error(format!("clear local clipboard content failed: {error}"));
                return -1;
            }
        }

        let mut config = app.config.clone();
        config.persist_clipboard_history = enabled;
        config.ttl_seconds = app.history.history_ttl_seconds.load(Ordering::Acquire);
        if let Err(error) = config.save() {
            if !enabled {
                app.history
                    .history_persistence
                    .store(true, Ordering::Release);
            }
            self.set_last_error(format!("save clipboard history setting failed: {error}"));
            return -1;
        }

        app.history.runtime_history.lock().unwrap().clear();
        if enabled {
            app.history
                .history_persistence
                .store(true, Ordering::Release);
        }
        *app.last_error.lock().unwrap() = None;
        0
    }

    pub(crate) fn get_history_ttl_seconds(self: &Arc<Self>) -> i32 {
        self.history
            .history_ttl_seconds
            .load(Ordering::Acquire)
            .try_into()
            .unwrap_or(DEFAULT_TTL_SECONDS as i32)
    }

    pub(crate) fn set_history_ttl_seconds(self: &Arc<Self>, seconds: i32) -> i32 {
        let seconds = i64::from(seconds);
        if !(MIN_HISTORY_TTL_SECONDS..=MAX_HISTORY_TTL_SECONDS).contains(&seconds) {
            self.set_last_error("clipboard history retention period is invalid");
            return -1;
        }
        let app = self;
        let mut config = app.config.clone();
        config.persist_clipboard_history = app.history.history_persistence.load(Ordering::Acquire);
        config.ttl_seconds = seconds;
        if let Err(error) = config.save() {
            self.set_last_error(format!("save clipboard history retention failed: {error}"));
            return -1;
        }
        app.history
            .history_ttl_seconds
            .store(seconds, Ordering::Release);
        if self.history_persistence_enabled() {
            let _ = app.history.db.clean_expired(seconds);
        } else {
            self.prune_runtime_history(&mut app.history.runtime_history.lock().unwrap());
        }
        *app.last_error.lock().unwrap() = None;
        0
    }

    pub(crate) fn cleanup_ephemeral_history(self: &Arc<Self>) -> i32 {
        if self.history_persistence_enabled() {
            return 0;
        }
        let app = self;
        app.history.runtime_history.lock().unwrap().clear();
        match clear_ephemeral_clipboard_content(&app.config.data_dir) {
            Ok(()) => 0,
            Err(error) => {
                self.set_last_error(format!("clear local clipboard content failed: {error}"));
                -1
            }
        }
    }
}
