//! 管理本地剪贴板历史、图片持久化与有界事件游标。

use super::configuration::Configuration;
use super::Runtime;
use crate::host::clipboard::ClipboardImage;
use crate::host::config::DEFAULT_TTL_SECONDS;
use crate::host::storage::ClipboardRecord;
use crate::host::storage::Database;
use crate::host::storage::MAX_RECORD_CONTENT_BYTES;
use crate::host::storage::{SearchCandidates, SearchIndex, SearchProbe};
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

const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MIN_HISTORY_TTL_SECONDS: i64 = 60 * 60;
const MAX_HISTORY_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
const RUNTIME_RECORD_ID_START: i64 = 1_000_000_000_000_000;

/// 状态归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct HistoryState {
    db: Arc<Database>,
    data_dir: PathBuf,
    limit: usize,
    settings: Arc<Configuration>,
    runtime_history: Mutex<VecDeque<MemoryRecord>>,
    runtime_record_id: AtomicI64,
    pending_events: Mutex<VecDeque<PendingClipboardEvent>>,
    next_event_sequence: AtomicU64,
    history_write_lock: Mutex<()>,
    /// 清理持久历史的过渡状态；与持久化设置本身不是同一个值。
    persistence_suspended: AtomicBool,
}

/// 落盘后的本机剪贴板图片路径与单遍预计算缩略图。
pub(super) struct PersistedClipboardImage {
    pub(super) path: PathBuf,
    pub(super) thumbnail: Vec<u8>,
}

/// 基于零拷贝 RGBA 视图按保持宽高比计算不超过 `320 × 320` 的 PNG 缩略图。
fn encode_rgba_thumbnail_zero_copy(
    width: u32,
    height: u32,
    rgba: &[u8],
    max_bytes: usize,
) -> Vec<u8> {
    let Some(view) = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(width, height, rgba)
    else {
        return Vec::new();
    };
    let (thumb_w, thumb_h) = if width <= 320 && height <= 320 {
        (width, height)
    } else {
        let ratio = (320.0 / f64::from(width)).min(320.0 / f64::from(height));
        (
            ((f64::from(width) * ratio).round() as u32).clamp(1, 320),
            ((f64::from(height) * ratio).round() as u32).clamp(1, 320),
        )
    };
    let thumb = image::imageops::thumbnail(&view, thumb_w, thumb_h);
    let mut encoded = Vec::new();
    if PngEncoder::new(&mut encoded)
        .write_image(thumb.as_raw(), thumb.width(), thumb.height(), ExtendedColorType::Rgba8)
        .is_ok()
        && encoded.len() <= max_bytes
    {
        encoded
    } else {
        Vec::new()
    }
}

/// 临时历史的索引随记录一起淘汰，关闭持久化时不会写入数据库。
struct MemoryRecord {
    record: ClipboardRecord,
    index: SearchIndex,
}

#[derive(Clone, serde::Serialize)]
pub(super) struct PendingClipboardEvent {
    sequence: u64,
    record: ClipboardRecord,
}

pub(super) fn runtime_image_directory(data_dir: &Path) -> PathBuf {
    data_dir.join("clipboard_runtime_images")
}

pub(super) fn clear_ephemeral_clipboard_content(data_dir: &Path) -> anyhow::Result<()> {
    for directory in [
        data_dir.join("clipboard_images"),
        runtime_image_directory(data_dir),
        data_dir.join(crate::services::clipboard::history::OUTBOUND_STAGING_DIR_NAME),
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

fn pending_record_bytes(record: &ClipboardRecord) -> usize {
    record
        .content
        .len()
        .saturating_add(record.mime_type.len())
        .saturating_add(record.source_device_id.as_deref().map_or(0, str::len))
        .saturating_add(record.source_device_name.as_deref().map_or(0, str::len))
        .saturating_add(record.source_device_type.as_deref().map_or(0, str::len))
}

fn trim_pending_events(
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

fn pending_event_batch(
    events: &VecDeque<PendingClipboardEvent>,
    after: u64,
    limit: usize,
    latest: u64,
) -> (Vec<PendingClipboardEvent>, u64, bool) {
    let gap = events.front().map_or(after < latest, |oldest| after.saturating_add(1) < oldest.sequence);
    let selected = events
        .iter()
        .filter(|event| event.sequence > after)
        .take(limit.clamp(1, 64))
        .cloned()
        .collect::<Vec<_>>();
    let next_cursor = selected.last().map_or(after.max(latest), |event| event.sequence);
    (selected, next_cursor, gap)
}

impl HistoryState {
    pub(super) fn new(db: Arc<Database>, data_dir: PathBuf, limit: usize, settings: Arc<Configuration>) -> Self {
        Self {
            db, data_dir, limit: limit.clamp(1, 500), settings,
            runtime_history: Default::default(), runtime_record_id: AtomicI64::new(RUNTIME_RECORD_ID_START),
            pending_events: Default::default(), next_event_sequence: Default::default(),
            history_write_lock: Default::default(), persistence_suspended: Default::default(),
        }
    }

    pub(super) fn history_persistence_enabled(&self) -> bool {
        !self.persistence_suspended.load(Ordering::Acquire)
            && self.settings.read().is_ok_and(|config| config.persist_clipboard_history)
    }

    fn prune_runtime_history(&self, history: &mut VecDeque<MemoryRecord>) {
        let Ok(settings) = self.settings.read() else { return; };
        let cutoff = chrono::Utc::now().timestamp_millis() - settings.ttl_seconds * 1000;
        drop(settings);
        history.retain(|item| item.record.is_favorite || item.record.created_at_ms >= cutoff);
        while history.len() > self.limit {
            history.pop_front();
        }
    }

    pub(super) fn records(&self) -> anyhow::Result<Vec<ClipboardRecord>> {
        self.page(0, self.limit)
    }

    pub(super) fn page(&self, offset: usize, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        let limit = limit.min(self.limit.saturating_sub(offset));
        if limit == 0 { return Ok(Vec::new()); }
        if self.history_persistence_enabled() {
            let cutoff_ms = chrono::Utc::now().timestamp_millis() - i64::from(self.ttl_seconds()) * 1000;
            return self.db.history_page(offset, limit, cutoff_ms);
        }
        let mut history = self.runtime_history.lock().unwrap();
        self.prune_runtime_history(&mut history);
        Ok(history.iter().skip(offset).take(limit).map(|item| item.record.clone()).collect())
    }

    /// 工作台只在配置允许的最近记录范围内筛选。临时历史按写入顺序保存，展示时从最新项开始。
    pub(super) fn headers(&self, offset: usize, limit: usize) -> anyhow::Result<Vec<ClipboardRecord>> {
        let limit = limit.min(self.limit.saturating_sub(offset));
        if self.history_persistence_enabled() {
            let cutoff = chrono::Utc::now().timestamp_millis() - i64::from(self.ttl_seconds()) * 1000;
            return self.db.history_headers(offset, limit, cutoff);
        }
        let mut history = self.runtime_history.lock().unwrap();
        self.prune_runtime_history(&mut history);
        Ok(history.iter().rev().skip(offset).take(limit).map(|item| &item.record).map(|r| ClipboardRecord {
            id: r.id, content: String::new(), mime_type: r.mime_type.clone(),
            is_across_devices: r.is_across_devices,
            source_device_id: r.source_device_id.clone(),
            source_device_name: r.source_device_name.clone(),
            source_device_type: r.source_device_type.clone(),
            created_at_ms: r.created_at_ms, is_favorite: r.is_favorite,
        }).collect())
    }

    pub(super) fn fill_content(&self, records: &mut [ClipboardRecord]) -> anyhow::Result<()> {
        if self.history_persistence_enabled() {
            return self.db.fill_history_content(records);
        }
        let history = self.runtime_history.lock().unwrap();
        for record in records {
            // 临时主键在写锁内递增，过期淘汰和删除均保持队列顺序。
            let pos = history.binary_search_by_key(&record.id, |item| item.record.id)
                .ok().context("剪贴板历史已变化")?;
            record.content.clone_from(&history[pos].record.content);
        }
        Ok(())
    }

    pub(super) fn cursor(&self) -> u64 {
        let _events = self.pending_events.lock().unwrap();
        self.next_event_sequence.load(Ordering::Acquire)
    }

    pub(super) fn event_count(&self) -> usize {
        self.pending_events.lock().unwrap_or_else(|error| error.into_inner()).len()
    }

    pub(super) fn events_after(&self, after: u64, limit: usize) -> (Vec<PendingClipboardEvent>, u64, bool) {
        let events = self.pending_events.lock().unwrap();
        pending_event_batch(&events, after, limit, self.next_event_sequence.load(Ordering::Acquire))
    }

    pub(super) fn drain_events(&self) -> Vec<ClipboardRecord> {
        self.pending_events.lock().unwrap().drain(..).map(|event| event.record).collect()
    }

    /// 守护进程进入无界面空闲态时收紧 SQLite 页缓存、临时历史与待推送事件队列容量。
    ///
    /// 保留最近 8 条事件以维持 2 秒内的防重窗口；更早游标仍会通过 `oldest.sequence` 准确报告 `gap`。
    pub(super) fn trim_idle_memory(&self) {
        const IDLE_PENDING_EVENT_RETENTION: usize = 8;

        self.db.shrink_memory();
        if let Ok(mut history) = self.runtime_history.lock() {
            if !self.history_persistence_enabled() {
                self.prune_runtime_history(&mut history);
            }
            history.shrink_to_fit();
        }
        if let Ok(mut events) = self.pending_events.lock() {
            while events.len() > IDLE_PENDING_EVENT_RETENTION {
                events.pop_front();
            }
            events.shrink_to_fit();
        }
    }

    pub(super) fn matching_recent_event(&self, record: &ClipboardRecord) -> Option<ClipboardRecord> {
        let events = self.pending_events.lock().ok()?;
        let last = &events.back()?.record;
        (last.content == record.content && last.mime_type == record.mime_type
            && record.created_at_ms.saturating_sub(last.created_at_ms) < 2_000).then(|| last.clone())
    }

    /// 返回记录及实际采用的存储方式；内存历史写入成功不代表数据库已经持久化。
    fn enqueue_record_with_storage(&self, mut record: ClipboardRecord) -> anyhow::Result<(ClipboardRecord, bool)> {
        if record.content.len() > MAX_RECORD_CONTENT_BYTES {
            anyhow::bail!("clipboard record exceeds the 4 MiB content limit");
        }
        let _history_write_guard = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        let persistent = self.history_persistence_enabled();
        if persistent {
            record.id = self.db.add_record(&record)?;
        } else {
            record.id = self
                .runtime_record_id
                .fetch_add(1, Ordering::Relaxed);
            let index = SearchIndex::new(&record.content);
            let mut history = self.runtime_history.lock().unwrap();
            self.prune_runtime_history(&mut history);
            history.push_back(MemoryRecord { record: record.clone(), index });
            self.prune_runtime_history(&mut history);
        }
        let record_bytes = pending_record_bytes(&record);
        let mut events = self.pending_events.lock().unwrap();
        let sequence = self
            .next_event_sequence
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        trim_pending_events(&mut events, record_bytes);
        events.push_back(PendingClipboardEvent {
            sequence,
            record: record.clone(),
        });
        Ok((record, persistent))
    }

    /// 落盘本机剪贴板直通 PNG 字节（macOS `public.png` 快路径），同时按需生成单遍缩略图。
    pub(super) fn persist_local_clipboard_png(
        &self,
        png_bytes: &[u8],
    ) -> anyhow::Result<PersistedClipboardImage> {
        const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
        const MAX_THUMBNAIL_BYTES: usize = 256 * 1024;
        const MAX_DECODE_DIM: u32 = 8192;
        const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

        let _heavy = crate::host::memory::begin_heavy_work("clipboard_local_png_persist");
        if png_bytes.is_empty() || png_bytes.len() > MAX_IMAGE_BYTES {
            anyhow::bail!("clipboard PNG size must be between 1 byte and 64 MiB");
        }
        let (width, height) = image::ImageReader::with_format(
            std::io::Cursor::new(png_bytes),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .context("read clipboard PNG dimensions")?;
        let rgba_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|pixels| pixels.checked_mul(4));
        if width == 0
            || height == 0
            || rgba_len.is_none_or(|len| len == 0 || len > MAX_IMAGE_BYTES)
        {
            anyhow::bail!("clipboard PNG decoded RGBA size exceeds limit or dimensions are invalid");
        }

        let _history_write_guard =
            crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        let image_dir = if self.history_persistence_enabled() {
            self.data_dir.join("clipboard_images")
        } else {
            runtime_image_directory(&self.data_dir)
        };
        std::fs::create_dir_all(&image_dir).context("create clipboard image directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&image_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        let digest = Sha256::digest(png_bytes);
        let destination = image_dir.join(format!("{}.png", hex::encode(digest)));
        if !destination
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            let temporary = image_dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
            let write_result = (|| -> anyhow::Result<()> {
                let mut file = std::fs::File::create(&temporary)
                    .context("create temporary clipboard PNG")?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
                }
                file.write_all(png_bytes)
                    .context("write temporary clipboard PNG")?;
                file.flush().context("flush temporary clipboard PNG")?;
                Ok(())
            })();
            if let Err(error) = write_result {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
            if let Err(error) = std::fs::rename(&temporary, &destination) {
                let _ = std::fs::remove_file(&temporary);
                return Err(error).context("commit clipboard PNG");
            }
        }

        let thumbnail = if png_bytes.len() <= MAX_THUMBNAIL_BYTES && width <= 320 && height <= 320 {
            // 仅当文件体积与像素尺寸同时满足缩略图上限时直接复用原始 PNG 字节，全程零像素编解码。
            png_bytes.to_vec()
        } else {
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(png_bytes),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(MAX_DECODE_DIM);
            limits.max_image_height = Some(MAX_DECODE_DIM);
            limits.max_alloc = Some(MAX_DECODE_ALLOC);
            reader.limits(limits);
            reader
                .decode()
                .ok()
                .map(|decoded| {
                    let thumb = decoded.thumbnail(320, 320);
                    drop(decoded);
                    let mut encoded = std::io::Cursor::new(Vec::new());
                    if thumb.write_to(&mut encoded, image::ImageFormat::Png).is_ok()
                        && encoded.get_ref().len() <= MAX_THUMBNAIL_BYTES
                    {
                        encoded.into_inner()
                    } else {
                        Vec::new()
                    }
                })
                .unwrap_or_default()
        };

        Ok(PersistedClipboardImage {
            path: destination,
            thumbnail,
        })
    }

    pub(super) fn persist_local_clipboard_image(
        &self,
        image: &ClipboardImage,
    ) -> anyhow::Result<PersistedClipboardImage> {
        const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
        const MAX_THUMBNAIL_BYTES: usize = 256 * 1024;
        let _heavy = crate::host::memory::begin_heavy_work("clipboard_local_rgba_persist");
        let expected_len = image
            .width
            .checked_mul(image.height)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("clipboard image dimensions overflow")?;
        if image.width == 0 || image.height == 0 || image.rgba.len() != expected_len {
            anyhow::bail!("clipboard image has invalid RGBA dimensions");
        }
        let width = u32::try_from(image.width).context("clipboard image width is too large")?;
        let height = u32::try_from(image.height).context("clipboard image height is too large")?;

        let _history_write_guard = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        let image_dir = if self.history_persistence_enabled() {
            self.data_dir.join("clipboard_images")
        } else {
            runtime_image_directory(&self.data_dir)
        };
        std::fs::create_dir_all(&image_dir).context("create clipboard image directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&image_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        let digest = Sha256::digest(&image.rgba);
        let destination = image_dir.join(format!("{}.png", hex::encode(digest)));
        if !destination
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            let temporary = image_dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
            let encode_result = (|| -> anyhow::Result<()> {
                let file =
                    std::fs::File::create(&temporary).context("create temporary clipboard image")?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
                }

                // 直接将 PNG 流式编码写入磁盘：若先在内存中分配完整 PNG `Vec`，大图场景下会使原始 RGBA 与压缩 PNG 的峰值内存翻倍。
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
        }

        // 直接基于借用的 RGBA 零拷贝视图等比下采样生成缩略图，消除落盘后再读盘二次解码。
        let thumbnail = encode_rgba_thumbnail_zero_copy(width, height, &image.rgba, MAX_THUMBNAIL_BYTES);
        Ok(PersistedClipboardImage {
            path: destination,
            thumbnail,
        })
    }

    fn delete(&self, id: i64) -> anyhow::Result<()> {
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        if self.history_persistence_enabled() {
            self.db.delete_record(id)?;
        } else {
            self.runtime_history.lock().unwrap().retain(|item| item.record.id != id);
        }
        Ok(())
    }

    fn toggle_favorite(&self, id: i64) -> anyhow::Result<bool> {
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        if self.history_persistence_enabled() {
            return self.db.toggle_favorite(id);
        }
        let mut history = self.runtime_history.lock().unwrap();
        let record = history.iter_mut().map(|item| &mut item.record)
            .find(|record| record.id == id).context("剪贴板记录不存在")?;
        record.is_favorite = !record.is_favorite;
        Ok(record.is_favorite)
    }

    fn clear(&self) -> anyhow::Result<usize> {
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        if self.history_persistence_enabled() {
            return self.db.clear_history();
        }
        let mut history = self.runtime_history.lock().unwrap();
        let before = history.len();
        history.retain(|item| item.record.is_favorite);
        Ok(before - history.len())
    }

    fn set_persistence(&self, enabled: bool, save: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        if self.history_persistence_enabled() == enabled { return Ok(()); }
        self.persistence_suspended.store(!enabled, Ordering::Release);
        let result = (|| {
            if !enabled {
                self.db.clear_all_history().context("清除持久化剪贴板历史")?;
                clear_ephemeral_clipboard_content(&self.data_dir)?;
            }
            save().context("保存剪贴板历史设置")?;
            self.runtime_history.lock().unwrap().clear();
            Ok(())
        })();
        self.persistence_suspended.store(false, Ordering::Release);
        result
    }

    fn ttl_seconds(&self) -> i32 {
        self.settings.read().ok().and_then(|config| config.ttl_seconds.try_into().ok()).unwrap_or(DEFAULT_TTL_SECONDS as i32)
    }

    fn set_ttl(&self, seconds: i64, save: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        anyhow::ensure!((MIN_HISTORY_TTL_SECONDS..=MAX_HISTORY_TTL_SECONDS).contains(&seconds),
            "clipboard history retention period is invalid");
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        save().context("保存剪贴板历史保留时间")?;
        if self.history_persistence_enabled() {
            let _ = self.db.clean_expired(seconds);
        } else {
            self.prune_runtime_history(&mut self.runtime_history.lock().unwrap());
        }
        Ok(())
    }

    fn cleanup_ephemeral(&self) -> anyhow::Result<()> {
        let _write = crate::host::lock_policy::lock_required(&self.history_write_lock, "剪贴板历史提交")?;
        if !self.history_persistence_enabled() {
            self.runtime_history.lock().unwrap().clear();
            clear_ephemeral_clipboard_content(&self.data_dir)?;
        }
        Ok(())
    }
}

impl Runtime {
    /// 仅用于排除一定不含查询词的正文。动态来源名和最终的精确匹配仍由调用方处理。
    pub(crate) fn clipboard_search_candidates(
        &self, ids: &[i64], query: &str,
    ) -> anyhow::Result<SearchCandidates> {
        let probe = SearchProbe::new(query);
        if self.history.history_persistence_enabled() {
            return self.history.db.search_candidates(ids, &probe);
        }
        let requested: std::collections::HashSet<_> = ids.iter().copied().collect();
        let history = self.history.runtime_history.lock().unwrap();
        let hits = history.iter()
            .filter(|item| requested.contains(&item.record.id) && item.index.may_match(&probe))
            .map(|item| item.record.id).collect();
        Ok(SearchCandidates::from_indexed(hits))
    }

    pub(crate) fn fill_clipboard_search_results(
        &self, candidates: &SearchCandidates, records: &mut [ClipboardRecord],
    ) -> anyhow::Result<()> {
        self.history.fill_content(records)?;
        candidates.index_loaded(&self.history.db, records)
    }

    pub(crate) fn enqueue_record(self: &Arc<Self>, record: ClipboardRecord) -> anyhow::Result<ClipboardRecord> {
        self.enqueue_record_with_storage(record).map(|(record, _)| record)
    }

    pub(crate) fn enqueue_record_with_storage(self: &Arc<Self>, record: ClipboardRecord) -> anyhow::Result<(ClipboardRecord, bool)> {
        let result = self.history.enqueue_record_with_storage(record)?;
        self.changes.notify(super::Domain::Clipboard);
        Ok(result)
    }

    fn history_operation_result(self: &Arc<Self>, result: anyhow::Result<i32>, operation: &str) -> i32 {
        match result {
            Ok(value) => { self.changes.notify(super::Domain::Clipboard); value }
            Err(error) => { self.set_last_error(format!("{operation}：{error:#}")); -1 }
        }
    }

    pub(crate) fn delete_record(self: &Arc<Self>, id: i64) -> i32 {
        self.history_operation_result(self.history.delete(id).map(|()| 0), "删除剪贴板记录失败")
    }

    pub(crate) fn toggle_favorite(self: &Arc<Self>, id: i64) -> i32 {
        self.history_operation_result(self.history.toggle_favorite(id).map(i32::from), "更新剪贴板收藏失败")
    }

    pub(crate) fn clear_history(self: &Arc<Self>) -> i32 {
        self.history_operation_result(self.history.clear().map(|count| count as i32), "清空剪贴板历史失败")
    }

    pub(crate) fn set_history_persistence(self: &Arc<Self>, enabled: i32) -> i32 {
        let result = self.history.set_persistence(enabled != 0, || {
            self.update_config(|config| config.persist_clipboard_history = enabled != 0)?;
            Ok(())
        });
        if result.is_ok() { *crate::host::lock_policy::reset_cache(&self.last_error, "运行时诊断") = None; }
        self.history_operation_result(result.map(|()| 0), "切换剪贴板历史持久化失败")
    }

    pub(crate) fn get_history_ttl_seconds(self: &Arc<Self>) -> i32 {
        self.history.ttl_seconds()
    }

    pub(crate) fn set_history_ttl_seconds(self: &Arc<Self>, seconds: i32) -> i32 {
        let seconds = i64::from(seconds);
        let result = self.history.set_ttl(seconds, || {
            self.update_config(|config| config.ttl_seconds = seconds)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                *crate::host::lock_policy::reset_cache(&self.last_error, "运行时诊断") = None;
                self.changes.notify(super::Domain::Clipboard);
                0
            }
            Err(error) => { self.set_last_error(format!("{error:#}")); -1 }
        }
    }

    pub(crate) fn cleanup_ephemeral_history(self: &Arc<Self>) -> i32 {
        match self.history.cleanup_ephemeral() {
            Ok(()) => 0,
            Err(error) => { self.set_last_error(format!("清理临时剪贴板内容失败：{error}")); -1 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_owns_retention_persistence_and_event_cursor_without_runtime() {
        let root = std::env::temp_dir().join(format!("history-fixture-{}", uuid::Uuid::new_v4()));
        let mut config = crate::host::config::AppConfig::load_readonly(&root);
        config.persist_clipboard_history = false;
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let settings = Arc::new(Configuration::new(config));
        let history = HistoryState::new(db.clone(), root.clone(), 2, settings.clone());
        let record = ClipboardRecord {
            id: 0, content: "fixture history".into(), mime_type: "text/plain".into(),
            is_across_devices: false, source_device_id: None, source_device_name: None,
            source_device_type: None, created_at_ms: chrono::Utc::now().timestamp_millis(), is_favorite: false,
        };
        for _ in 0..=MAX_PENDING_EVENTS {
            assert!(!history.enqueue_record_with_storage(record.clone()).unwrap().1);
        }
        assert_eq!(history.records().unwrap().len(), 2);
        assert!(db.get_history(10).unwrap().is_empty());
        let (events, cursor, gap) = history.events_after(0, 1);
        assert!(gap);
        assert_eq!((events.len(), cursor, events[0].sequence), (1, 2, 2));
        assert_eq!(history.drain_events().len(), MAX_PENDING_EVENTS);
        assert!(history.events_after(cursor, 1).2);

        history.set_persistence(true, || {
            settings.update(|config| config.persist_clipboard_history = true, |_| Ok(()))?;
            Ok(())
        }).unwrap();
        assert!(history.records().unwrap().is_empty());
        assert!(history.enqueue_record_with_storage(record).unwrap().1);
        assert_eq!(db.get_history(10).unwrap().len(), 1);
        drop(history);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trim_idle_memory_retains_recent_dedup_and_reports_gap() {
        let root = std::env::temp_dir().join(format!("history-trim-{}", uuid::Uuid::new_v4()));
        let mut config = crate::host::config::AppConfig::load_readonly(&root);
        config.persist_clipboard_history = true;
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let settings = Arc::new(Configuration::new(config));
        let history = HistoryState::new(db.clone(), root.clone(), 64, settings);
        let now = chrono::Utc::now().timestamp_millis();
        for i in 0..32i64 {
            let record = ClipboardRecord {
                id: 0,
                content: format!("item-{i}"),
                mime_type: "text/plain".into(),
                is_across_devices: false,
                source_device_id: None,
                source_device_name: None,
                source_device_type: None,
                created_at_ms: now + i,
                is_favorite: false,
            };
            history.enqueue_record_with_storage(record).unwrap();
        }

        history.trim_idle_memory();

        assert_eq!(history.event_count(), 8);
        assert!(history.pending_events.lock().unwrap().capacity() <= 16);
        let latest_probe = ClipboardRecord {
            id: 0,
            content: "item-31".into(),
            mime_type: "text/plain".into(),
            is_across_devices: false,
            source_device_id: None,
            source_device_name: None,
            source_device_type: None,
            created_at_ms: now + 32,
            is_favorite: false,
        };
        assert!(history.matching_recent_event(&latest_probe).is_some());
        let (events, _cursor, gap) = history.events_after(0, 10);
        assert!(gap);
        assert_eq!(events.len(), 8);

        drop(history);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn persist_local_clipboard_png_rejects_bomb_and_downsamples_large_dimensions_small_files() {
        fn synthetic_png_header(width: u32, height: u32) -> Vec<u8> {
            fn crc32(bytes: &[u8]) -> u32 {
                let mut crc: u32 = 0xffff_ffff;
                for &byte in bytes {
                    crc ^= u32::from(byte);
                    for _ in 0..8 {
                        let mask = (crc & 1).wrapping_neg();
                        crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                    }
                }
                !crc
            }
            fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                let start = out.len();
                out.extend_from_slice(chunk_type);
                out.extend_from_slice(data);
                let crc = crc32(&out[start..]);
                out.extend_from_slice(&crc.to_be_bytes());
            }
            let mut out = Vec::with_capacity(69);
            out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
            let mut ihdr = Vec::with_capacity(13);
            ihdr.extend_from_slice(&width.to_be_bytes());
            ihdr.extend_from_slice(&height.to_be_bytes());
            ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
            push_chunk(&mut out, b"IHDR", &ihdr);
            push_chunk(&mut out, b"IDAT", &[]);
            push_chunk(&mut out, b"IEND", &[]);
            out
        }

        fn encode_solid_png(width: u32, height: u32) -> Vec<u8> {
            let rgba = vec![0x42u8; (width as usize) * (height as usize) * 4];
            let mut encoded = Vec::new();
            PngEncoder::new(&mut encoded)
                .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
                .unwrap();
            encoded
        }

        let root = std::env::temp_dir().join(format!("history-png-guard-{}", uuid::Uuid::new_v4()));
        let mut config = crate::host::config::AppConfig::load_readonly(&root);
        config.persist_clipboard_history = true;
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let settings = Arc::new(Configuration::new(config));
        let history = HistoryState::new(db.clone(), root.clone(), 64, settings);

        // 1. 20000 × 20000 解压炸弹必须被拒绝且不得落盘。
        let bomb = synthetic_png_header(20_000, 20_000);
        assert_eq!(
            image::ImageReader::with_format(std::io::Cursor::new(&bomb), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (20_000, 20_000)
        );
        let err = history.persist_local_clipboard_png(&bomb).err().unwrap();
        assert!(
            err.to_string().contains("RGBA size exceeds limit"),
            "应命中 RGBA 像素上限校验，实际错误：{err}"
        );
        assert!(!root.join("clipboard_images").exists());

        // 2. 1920 × 1080 纯色 PNG 压缩后远小于 256 KiB，但尺寸超 320 × 320，缩略图必须下采样。
        let hd_png = encode_solid_png(1920, 1080);
        assert!(hd_png.len() < 256 * 1024);
        let hd_persisted = history.persist_local_clipboard_png(&hd_png).unwrap();
        assert!(!hd_persisted.thumbnail.is_empty());
        let (tw, th) = image::ImageReader::with_format(
            std::io::Cursor::new(&hd_persisted.thumbnail),
            image::ImageFormat::Png,
        )
        .into_dimensions()
        .unwrap();
        assert!(tw <= 320 && th <= 320, "缩略图尺寸应不超过 320x320，实际 {tw}x{th}");
        assert_eq!((tw, th), (320, 180));

        // 3. <= 320 × 320 且 <= 256 KiB 的小图原样直通。
        let small_png = encode_solid_png(200, 120);
        let small_persisted = history.persist_local_clipboard_png(&small_png).unwrap();
        assert_eq!(small_persisted.thumbnail, small_png);

        drop(history);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }
}
