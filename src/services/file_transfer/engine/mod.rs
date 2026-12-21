//! MiShare / CrossFileShare 分块并发流式文件传输引擎。
//!
//! 特性：
//! - 多线程非阻塞异步 I/O。
//! - 自适应分块大小（128 KiB 至 1 MiB）。
//! - 持续 SHA-256 完整性校验。
//! - 基于分块位图的断点续传跟踪。
//! - 实现 `InterconnectService` 以支持即插即用 NetBus 集成。

mod inbound_tcp;
mod outbound_express;
mod outbound_kcp;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

pub(super) use super::{pc_http, protocol};
use super::protocol::{
    FileChunkAck, FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse,
};
use crate::services::{service_mask, InterconnectService};

pub const DEFAULT_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB default
// 128 KiB
// 1 MiB

/// State of an active inbound or outbound file transfer.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TransferProgress {
    pub transfer_id: String,
    pub file_name: String,
    pub total_bytes: i64,
    pub transferred_bytes: i64,
    pub total_chunks: i32,
    pub received_chunks: i32,
    pub is_complete: bool,
    /// 传输失败：任务保留在列表里并显示原因，不计入完成记录。
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub error_message: String,
    pub start_time_ms: u64,
    /// 当前传输速度（字节/秒），仅在传输进行中有意义，完成/失败后归零。
    #[serde(default)]
    pub speed_bps: i64,
    #[serde(default)]
    pub is_inbound: Option<bool>,
    #[serde(default)]
    pub peer_device_name: String,
    #[serde(default)]
    pub transport_channel: String,
    #[serde(default)]
    pub local_path: String,
}

/// 入站文件传输的内部跟踪状态。
struct InboundTransfer {
    meta: FileTransferMetaRequest,
    target_path: PathBuf,
    temp_path: PathBuf,
    file: File,
    received_mask: Vec<bool>,
    received_count: i32,
}

/// Core high-performance file transfer engine.
/// 速度采样窗口：低于 250ms 不结算，避免 800ms 的界面轮询把速度算得忽高忽低。
#[derive(Clone, Copy)]
struct RateSample {
    at: std::time::Instant,
    last_bytes: i64,
    bps: f64,
}

pub struct FileTransferEngine {
    pub(super) download_dir: PathBuf,
    inbound_transfers: Arc<RwLock<HashMap<String, InboundTransfer>>>,
    pub(super) active_progress: Arc<RwLock<HashMap<String, TransferProgress>>>,
    /// 每个传输的速度采样窗口（上一次采样时刻与字节数）。
    rate_samples: Arc<RwLock<HashMap<String, RateSample>>>,
    /// Legacy PC push task served through `/api/1.0/*` and `/download`.
    pub(super) pc_tasks: std::sync::Mutex<super::pc_http::PcTaskRegistry>,
    /// `/thumbnail?taskId=…` payloads keyed by task id.
    pub(super) pc_thumbnails: std::sync::Mutex<HashMap<String, Vec<u8>>>,
    /// 是否允许接收外部 MiShare 入站连接（受跨设备流转总开关控制）。
    inbound_enabled: std::sync::atomic::AtomicBool,
}

impl FileTransferEngine {
    fn persisted_transfers_path() -> PathBuf {
        crate::paths::default_data_directory().join("mishare_transfers.json")
    }

    fn save_persisted_transfers(&self) {
        let mut completed: Vec<TransferProgress> = self
            .active_progress
            .read()
            .unwrap()
            .values()
            .filter(|p| p.is_complete || p.failed)
            .cloned()
            .collect();
        completed.sort_by(|a, b| b.start_time_ms.cmp(&a.start_time_ms));
        completed.truncate(30);
        if let Ok(bytes) = serde_json::to_vec(&completed) {
            let _ = std::fs::write(Self::persisted_transfers_path(), bytes);
        }
    }

    /// 记录一次字节进展并返回平滑后的速度（字节/秒）。
    ///
    /// 调用方必须已经持有 `active_progress` 的锁时不要调用本方法之外的锁——
    /// 这里的锁顺序是 `active_progress` → `rate_samples`，与所有调用点一致。
    pub(super) fn sample_rate(&self, transfer_id: &str, transferred_bytes: i64) -> i64 {
        let now = std::time::Instant::now();
        let mut samples = self.rate_samples.write().unwrap();
        let sample = samples
            .entry(transfer_id.to_string())
            .or_insert(RateSample {
                at: now,
                last_bytes: transferred_bytes,
                bps: 0.0,
            });
        let elapsed = now.duration_since(sample.at).as_secs_f64();
        if elapsed >= 0.25 {
            let delta = (transferred_bytes - sample.last_bytes).max(0) as f64;
            let instant = delta / elapsed;
            sample.bps = if sample.bps <= 0.0 {
                instant
            } else {
                sample.bps * 0.6 + instant * 0.4
            };
            sample.at = now;
            sample.last_bytes = transferred_bytes;
        }
        sample.bps.max(0.0).round() as i64
    }

    /// Initialize file transfer engine with a destination download directory.
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        let dir = download_dir.into();
        let _ = std::fs::create_dir_all(&dir);
        let mut initial_map = HashMap::new();
        if let Ok(bytes) = std::fs::read(Self::persisted_transfers_path()) {
            if let Ok(list) = serde_json::from_slice::<Vec<TransferProgress>>(&bytes) {
                for item in list {
                    // 完成与失败的记录都恢复；进行中的任务不跨进程保留。
                    if item.is_complete || item.failed {
                        initial_map.insert(item.transfer_id.clone(), item);
                    }
                }
            }
        }
        Self {
            download_dir: dir,
            inbound_transfers: Arc::new(RwLock::new(HashMap::new())),
            active_progress: Arc::new(RwLock::new(initial_map)),
            rate_samples: Arc::new(RwLock::new(HashMap::new())),
            pc_tasks: std::sync::Mutex::new(super::pc_http::PcTaskRegistry::new()),
            pc_thumbnails: std::sync::Mutex::new(HashMap::new()),
            inbound_enabled: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// 设置是否允许接收 MiShare 入站文件传输。
    pub fn set_inbound_enabled(&self, enabled: bool) {
        self.inbound_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    /// 当前是否允许接收 MiShare 入站文件传输。
    pub fn is_inbound_enabled(&self) -> bool {
        self.inbound_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Clear all completed transfers from memory and persisted storage.
    pub fn clear_transfers(&self) {
        self.active_progress
            .write()
            .unwrap()
            .retain(|_, p| !p.is_complete && !p.failed);
        self.rate_samples.write().unwrap().clear();
        self.save_persisted_transfers();
    }

    /// Prepare to receive a new inbound file transfer based on metadata request.
    pub fn accept_inbound(
        &self,
        meta: FileTransferMetaRequest,
    ) -> Result<FileTransferMetaResponse> {
        meta.validate()?;
        info!(
            transfer_id = %meta.transfer_id,
            file_name = %meta.file_name,
            size = meta.file_size,
            chunks = meta.total_chunks,
            "Accepting incoming MiShare file transfer"
        );

        let safe_name = Path::new(&meta.file_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("received_file");
        let target_path = self.download_dir.join(safe_name);
        let temp_path = self.download_dir.join(format!("{}.part", meta.transfer_id));

        let file = File::create(&temp_path).context("Failed to create temporary download file")?;
        file.set_len(meta.file_size as u64)
            .context("Failed to preallocate file size")?;

        let total_chunks = meta.total_chunks;
        let transfer_id = meta.transfer_id.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let progress = TransferProgress {
            transfer_id: transfer_id.clone(),
            file_name: safe_name.to_string(),
            total_bytes: meta.file_size,
            transferred_bytes: 0,
            total_chunks,
            received_chunks: 0,
            is_complete: false,
            failed: false,
            error_message: String::new(),
            start_time_ms: now,
            speed_bps: 0,
            is_inbound: Some(true),
            peer_device_name: String::new(),
            transport_channel: "Wi-Fi".to_string(),
            local_path: target_path.to_string_lossy().into_owned(),
        };

        let inbound = InboundTransfer {
            meta,
            target_path,
            temp_path,
            file,
            received_mask: vec![false; total_chunks as usize],
            received_count: 0,
        };

        self.inbound_transfers
            .write()
            .unwrap()
            .insert(transfer_id.clone(), inbound);
        self.active_progress
            .write()
            .unwrap()
            .insert(transfer_id.clone(), progress);

        // Accept and propose listen port (0 for in-band socket reuse, or dynamic port)
        Ok(FileTransferMetaResponse::accept(transfer_id, 0))
    }

    /// Process an individual received chunk packet.
    pub fn process_chunk(&self, chunk: FileChunkPacket) -> Result<FileChunkAck> {
        let mut transfers = self.inbound_transfers.write().unwrap();
        let inbound = match transfers.get_mut(&chunk.transfer_id) {
            Some(t) => t,
            None => bail!("Unknown transfer_id {}", chunk.transfer_id),
        };

        if !chunk.verify_hash() {
            warn!(
                chunk_index = chunk.chunk_index,
                "Chunk SHA-256 verification failed"
            );
            return Ok(FileChunkAck {
                transfer_id: chunk.transfer_id,
                chunk_index: chunk.chunk_index,
                success: false,
            });
        }

        let chunk_idx = chunk.chunk_index as usize;
        if chunk_idx >= inbound.received_mask.len() {
            bail!("Chunk index {} out of bounds", chunk.chunk_index);
        }

        if !inbound.received_mask[chunk_idx] {
            let offset = (chunk_idx as u64) * (inbound.meta.chunk_size as u64);
            inbound.file.seek(SeekFrom::Start(offset))?;
            inbound.file.write_all(&chunk.chunk_data)?;
            inbound.received_mask[chunk_idx] = true;
            inbound.received_count += 1;

            let mut progress_map = self.active_progress.write().unwrap();
            if let Some(p) = progress_map.get_mut(&chunk.transfer_id) {
                p.received_chunks = inbound.received_count;
                p.transferred_bytes += chunk.chunk_data.len() as i64;
                p.speed_bps = self.sample_rate(&chunk.transfer_id, p.transferred_bytes);
                if inbound.received_count == inbound.meta.total_chunks {
                    p.is_complete = true;
                    p.speed_bps = 0;
                }
            }
        }

        // 所有分片收齐后先从活动映射移除并关闭文件句柄，避免句柄泄漏及 Windows NTFS rename 共享冲突。
        if inbound.received_count == inbound.meta.total_chunks {
            if let Some(mut completed_inbound) = transfers.remove(&chunk.transfer_id) {
                completed_inbound.file.flush()?;
                drop(completed_inbound.file);
                let temp_path = completed_inbound.temp_path;
                let target_path = unique_destination_path(&completed_inbound.target_path);

                info!(
                    transfer_id = %chunk.transfer_id,
                    target = ?target_path,
                    "All chunks received; finalizing file"
                );
                if std::fs::rename(&temp_path, &target_path).is_err() {
                    let _ = std::fs::copy(&temp_path, &target_path);
                    let _ = std::fs::remove_file(&temp_path);
                }
                let _ = super::media_converter::postprocess_received_file(&target_path);
            }
        }

        Ok(FileChunkAck::ok(chunk.transfer_id, chunk.chunk_index))
    }

    /// 构造本地待发文件的传输元数据（包含单遍 1 MiB 缓冲流式 SHA-256 计算）。
    pub fn prepare_outbound_meta(
        file_path: &Path,
        transfer_id: impl Into<String>,
    ) -> Result<FileTransferMetaRequest> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid file path"))?
            .to_string();

        let metadata = std::fs::metadata(file_path)?;
        let file_size = metadata.len() as i64;

        let chunk_size = DEFAULT_CHUNK_SIZE as i32;
        let total_chunks = ((file_size + (chunk_size as i64) - 1) / (chunk_size as i64)) as i32;

        // 使用 1 MiB 顺序缓冲读取计算完整 SHA-256，减少大文件预检时的系统调用次数。
        let mut file = File::open(file_path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let sha256_hash = hex::encode(hasher.finalize());

        let mime_type = infer_mime_type(file_path).to_string();

        Ok(FileTransferMetaRequest {
            transfer_id: transfer_id.into(),
            file_name,
            file_size,
            mime_type,
            sha256_hash,
            total_chunks,
            chunk_size,
        })
    }

    /// Get current progress of all active transfers.
    pub fn get_progress(&self, transfer_id: &str) -> Option<TransferProgress> {
        self.active_progress
            .read()
            .unwrap()
            .get(transfer_id)
            .cloned()
    }

    /// List all tracked active and completed transfers, newest first (active prioritized).
    pub fn list_transfers(&self) -> Vec<TransferProgress> {
        let mut list: Vec<TransferProgress> = self
            .active_progress
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            // 进行中优先，其次已结束（完成或失败）按时间倒序。
            let rank = |p: &TransferProgress| u8::from(p.is_complete || p.failed);
            rank(a)
                .cmp(&rank(b))
                .then_with(|| b.start_time_ms.cmp(&a.start_time_ms))
        });
        list
    }

    /// Record or update an inbound/outbound transfer reported by helper or Continuity Channel.
    pub fn report_external_progress(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        is_complete: bool,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        if self.is_cancelled(transfer_id) {
            return;
        }
        let mut map = self.active_progress.write().unwrap();
        let entry = map
            .entry(transfer_id.to_string())
            .or_insert_with(|| TransferProgress {
                transfer_id: transfer_id.to_string(),
                file_name: file_name.to_string(),
                total_bytes: total_bytes.max(1),
                transferred_bytes: 0,
                total_chunks: 100,
                received_chunks: 0,
                is_complete: false,
                failed: false,
                error_message: String::new(),
                start_time_ms: now,
                speed_bps: 0,
                is_inbound: Some(true),
                peer_device_name: String::new(),
                transport_channel: String::new(),
                local_path: String::new(),
            });
        if !file_name.is_empty() {
            entry.file_name = file_name.to_string();
        }
        if total_bytes > 0 {
            entry.total_bytes = total_bytes;
        }
        entry.transferred_bytes = transferred_bytes
            .max(0)
            .min(entry.total_bytes.max(transferred_bytes));
        if entry.total_bytes > 0 {
            entry.received_chunks =
                ((entry.transferred_bytes * 100) / entry.total_bytes.max(1)).clamp(0, 100) as i32;
        }
        entry.speed_bps = self.sample_rate(transfer_id, entry.transferred_bytes);
        if is_complete {
            if entry.total_bytes > 0 {
                entry.transferred_bytes = entry.total_bytes;
            }
            entry.received_chunks = 100;
            entry.is_complete = true;
            entry.speed_bps = 0;
        }
        drop(map);
        if is_complete {
            self.save_persisted_transfers();
        }
    }

    /// 初始化进行中的出站传输进度条目（`transferred_bytes = 0, is_complete = false`）。
    ///
    /// 若同一 `transfer_id` 已预先填入设备名称、通道标签或本地路径，则予以保留，并清空旧速率采样窗口。
    pub fn begin_outbound_progress(&self, meta: &FileTransferMetaRequest) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.rate_samples.write().unwrap().remove(&meta.transfer_id);
        let mut active = self.active_progress.write().unwrap();
        let (peer_device_name, transport_channel, local_path) = active
            .get(&meta.transfer_id)
            .map(|prev| {
                (
                    prev.peer_device_name.clone(),
                    prev.transport_channel.clone(),
                    prev.local_path.clone(),
                )
            })
            .unwrap_or_default();
        let progress = TransferProgress {
            transfer_id: meta.transfer_id.clone(),
            file_name: meta.file_name.clone(),
            total_bytes: meta.file_size,
            transferred_bytes: 0,
            total_chunks: meta.total_chunks.max(1),
            received_chunks: 0,
            is_complete: false,
            failed: false,
            error_message: String::new(),
            start_time_ms: now,
            speed_bps: 0,
            is_inbound: Some(false),
            peer_device_name,
            transport_channel,
            local_path,
        };
        active.insert(meta.transfer_id.clone(), progress);
    }

    /// Attach peer device name, transport channel label, and local file path to a tracked transfer.
    pub fn set_transfer_context(
        &self,
        transfer_id: &str,
        peer_device_name: &str,
        transport_channel: &str,
        local_path: Option<&Path>,
    ) {
        let mut should_save = false;
        if let Some(p) = self.active_progress.write().unwrap().get_mut(transfer_id) {
            if !peer_device_name.is_empty() {
                p.peer_device_name = peer_device_name.to_string();
            }
            if !transport_channel.is_empty() {
                p.transport_channel = transport_channel.to_string();
            }
            if let Some(path) = local_path {
                p.local_path = path.to_string_lossy().into_owned();
            }
            should_save = p.is_complete;
        }
        if should_save {
            self.save_persisted_transfers();
        }
    }

    /// Update progress for an active outbound transfer.
    pub fn update_outbound_progress(
        &self,
        transfer_id: &str,
        transferred_bytes: i64,
        is_complete: bool,
    ) {
        if let Some(p) = self.active_progress.write().unwrap().get_mut(transfer_id) {
            p.transferred_bytes = transferred_bytes.min(p.total_bytes);
            if p.total_bytes > 0 {
                p.received_chunks =
                    ((p.transferred_bytes * p.total_chunks as i64) / p.total_bytes.max(1)) as i32;
            }
            p.speed_bps = self.sample_rate(transfer_id, p.transferred_bytes);
            if is_complete {
                p.transferred_bytes = p.total_bytes;
                p.received_chunks = p.total_chunks;
                p.is_complete = true;
                p.speed_bps = 0;
            }
        }
        if is_complete {
            self.save_persisted_transfers();
        }
    }

    /// Remove an aborted/failed transfer entry.
    pub fn remove_progress(&self, transfer_id: &str) {
        self.active_progress.write().unwrap().remove(transfer_id);
        self.rate_samples.write().unwrap().remove(transfer_id);
    }

    /// 记录一次由外部入站实现上报的失败（对端取消、连接中断）。
    ///
    /// 先保证记录存在，再标记失败，这样「对方取消」也能在历史里留痕。
    pub fn report_external_failure(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        error: impl Into<String>,
    ) {
        if self.is_cancelled(transfer_id) {
            return;
        }
        let name = if file_name.trim().is_empty() {
            "小米互传文件"
        } else {
            file_name
        };
        self.report_external_progress(
            transfer_id,
            name,
            transferred_bytes,
            total_bytes.max(1),
            false,
        );
        self.mark_failed(transfer_id, error);
    }

    /// 标记传输失败：记录留在列表里并带上原因，供用户判断要不要重发。
    pub fn mark_failed(&self, transfer_id: &str, error: impl Into<String>) {
        let error = error.into();
        if let Some(p) = self.active_progress.write().unwrap().get_mut(transfer_id) {
            p.failed = true;
            p.error_message = error;
            p.speed_bps = 0;
        }
        self.save_persisted_transfers();
    }

    /// 标记传输被用户取消：记录立刻从列表消失，收发循环在下一个分块边界退出。
    ///
    /// 取消标记放在 [`super::protocol`] 的进程级集合里，`channel_rpc` 的入站路径
    /// 才能读到同一个状态（见 `mishare_transfer_cancelled`）。
    pub fn request_cancel(&self, transfer_id: &str) {
        super::protocol::request_mishare_cancel(transfer_id);
        self.remove_progress(transfer_id);
        self.abort_inbound(transfer_id);
    }

    /// 该传输是否已被用户取消。
    pub fn is_cancelled(&self, transfer_id: &str) -> bool {
        super::protocol::mishare_transfer_cancelled(transfer_id)
    }

    /// 传输结束后清掉取消标记，避免同一 id 复用时误判。
    pub fn clear_cancel(&self, transfer_id: &str) {
        super::protocol::clear_mishare_cancel(transfer_id);
    }

    /// 删除单条记录（含已落盘的已完成记录）。
    pub fn remove_transfer(&self, transfer_id: &str) {
        self.remove_progress(transfer_id);
        self.clear_cancel(transfer_id);
        self.save_persisted_transfers();
    }

    /// 丢弃进行中的入站传输：关闭文件句柄并删除 `.part` 临时文件。
    pub(super) fn abort_inbound(&self, transfer_id: &str) {
        let entry = self.inbound_transfers.write().unwrap().remove(transfer_id);
        if let Some(entry) = entry {
            drop(entry.file);
            let _ = std::fs::remove_file(&entry.temp_path);
        }
    }
}

/// Generate unique destination path by appending index if file exists.
pub fn unique_destination_path(target: &Path) -> PathBuf {
    if !target.exists() {
        return target.to_path_buf();
    }
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
    for idx in 1..10000 {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    target.to_path_buf()
}

pub(super) fn infer_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

pub(crate) fn format_bytes_human(bytes: i64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// 从流中尽量填满 `buf`（自动循环拼接 `BufReader` 跨缓冲边界产生的短读），
/// 仅在到达 EOF 时返回短于 `buf.len()` 的字节数（已无数据时返回 `0`）。
pub(crate) fn read_full_chunk<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

impl InterconnectService for FileTransferEngine {
    fn service_name(&self) -> &'static str {
        "CrossFileShare"
    }

    fn service_mask(&self) -> u32 {
        service_mask::FILE_TRANSFER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_full_chunk_fills_exact_blocks_across_buf_reader_boundaries() {
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        // 使用无法被 64_592 整除的内部缓冲容量（65_536 B），验证不会在流中产生短分块。
        let mut reader = std::io::BufReader::with_capacity(65_536, std::io::Cursor::new(&payload));
        let mut chunk_buf = vec![0u8; 64_592];
        let mut reassembled = Vec::with_capacity(payload.len());
        let mut chunk_lengths = Vec::new();
        loop {
            let n = read_full_chunk(&mut reader, &mut chunk_buf).unwrap();
            if n == 0 {
                break;
            }
            chunk_lengths.push(n);
            reassembled.extend_from_slice(&chunk_buf[..n]);
        }
        assert_eq!(chunk_lengths, vec![64_592, 64_592, 64_592, 6_224]);
        assert_eq!(reassembled, payload);
    }

    #[test]
    fn cancelled_transfer_ignores_late_progress() {
        let engine = FileTransferEngine::new(std::env::temp_dir());
        let transfer_id = "test-cancelled-transfer";
        engine.request_cancel(transfer_id);
        // 取消后仍被 channel 路径继续上报的进度：不能再把记录插回列表，
        // 更不能用 is_complete 把它标成「传输完成」。
        engine.report_external_progress(transfer_id, "a.jpg", 5, 100, false);
        assert!(engine.get_progress(transfer_id).is_none());
        engine.clear_cancel(transfer_id);
        engine.report_external_progress(transfer_id, "a.jpg", 5, 100, false);
        assert!(engine.get_progress(transfer_id).is_some());
        engine.remove_progress(transfer_id);
    }

    #[test]
    fn external_progress_exposes_speed() {
        let engine = FileTransferEngine::new(std::env::temp_dir());
        let transfer_id = "test-speed-transfer";
        engine.report_external_progress(transfer_id, "movie.mp4", 0, 4_000_000, false);
        assert_eq!(engine.get_progress(transfer_id).unwrap().speed_bps, 0);

        std::thread::sleep(std::time::Duration::from_millis(300));
        engine.report_external_progress(transfer_id, "movie.mp4", 2_000_000, 4_000_000, false);
        let progress = engine.get_progress(transfer_id).expect("record");
        assert_eq!(progress.transferred_bytes, 2_000_000);
        assert!(progress.speed_bps > 0, "speed should be sampled");
        engine.remove_progress(transfer_id);
    }

    #[test]
    fn interrupted_inbound_transfer_is_recorded_as_failure() {
        // 把数据目录重定向到临时目录，避免写脏用户真实的 mishare_transfers.json。
        let temp_root = std::env::temp_dir().join(format!(
            "mishare-engine-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(temp_root.join("XiaomiInterconnect"));
        let _ = std::fs::create_dir_all(temp_root.join("clipboard-sync"));
        let previous_local_app_data = std::env::var_os("LOCALAPPDATA");
        let previous_xdg_data_home = std::env::var_os("XDG_DATA_HOME");
        std::env::set_var("LOCALAPPDATA", &temp_root);
        std::env::set_var("XDG_DATA_HOME", &temp_root);
        let engine = FileTransferEngine::new(&temp_root);
        engine.report_external_failure(
            "inbound-interrupted",
            "movie.mp4",
            1024,
            4096,
            "对方取消发送，传输未完成",
        );

        let progress = engine.get_progress("inbound-interrupted").expect("record kept");
        assert!(progress.failed);
        assert!(!progress.is_complete);
        assert_eq!(progress.error_message, "对方取消发送，传输未完成");
        assert_eq!(progress.transferred_bytes, 1024);

        let persisted = std::fs::read_to_string(
            crate::paths::default_data_directory().join("mishare_transfers.json"),
        )
        .expect("failure persisted");
        assert!(persisted.contains("inbound-interrupted"));

        match previous_local_app_data {
            Some(value) => std::env::set_var("LOCALAPPDATA", value),
            None => std::env::remove_var("LOCALAPPDATA"),
        }
        match previous_xdg_data_home {
            Some(value) => std::env::set_var("XDG_DATA_HOME", value),
            None => std::env::remove_var("XDG_DATA_HOME"),
        }
        let _ = std::fs::remove_dir_all(&temp_root);
    }
}
