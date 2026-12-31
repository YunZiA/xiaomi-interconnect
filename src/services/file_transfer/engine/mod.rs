//! MiShare / CrossFileShare 分块并发流式文件传输引擎。
//!
//! 特性：
//! - 多线程非阻塞异步 I/O。
//! - 自适应分块大小（128 KiB 至 1 MiB）。
//! - 持续 SHA-256 完整性校验。
//! - 基于分块位图的会话内乱序分块去重跟踪（协议层不支持跨会话断点续传）。
//! - 实现 `InterconnectService` 以支持即插即用 NetBus 集成。

mod inbound_tcp;
mod outbound_express;
mod outbound_kcp;
mod outbound_native;
mod outbound_negotiated;

use crate::host::device_profile::DeviceMode;
use crate::host::lock_policy::{CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::protocol::{
    FileChunkAck, FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse,
};
pub(super) use super::{pc_http, protocol};
use crate::services::{service_mask, InterconnectService};

pub const DEFAULT_CHUNK_SIZE: usize = 512 * 1024; // 默认分块大小 512 KiB
/// 固定端口 Express 入站同时活跃写盘流上限（每实例独立控制）。
pub(super) const DEFAULT_EXPRESS_WRITER_PERMITS: usize = 4;
/// 固定端口 Express 后台媒体后处理并发上限（每实例独立控制）。
pub(super) const DEFAULT_EXPRESS_POSTPROCESS_PERMITS: usize = 2;
/// 固定端口 Express 入站在途缓冲字节上限（4 MiB，每实例独立控制）。
pub(super) const DEFAULT_EXPRESS_INFLIGHT_BYTES: usize = 4 * 1024 * 1024;

/// 透传流式读取的同时计算实际发送字节的 SHA-256，防止文件在排队或发送期间被等长替换。
pub(super) struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R> HashingReader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    pub(super) fn finalize_hex(&self) -> String {
        hex::encode(self.hasher.clone().finalize())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// 已进入互传业务阶段后，即使传输失败也不能改用其他介质再次请求对端确认。
#[derive(Debug)]
pub(crate) struct MishareBusinessPhaseError;

/// 仅 Express TCP 建连阶段可报告介质不可用；文件、协议或认证错误不能借此回退。
#[derive(Debug)]
pub(crate) struct ExpressConnectUnavailable(pub(super) anyhow::Error);

impl std::fmt::Display for ExpressConnectUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Express TCP 连接不可用：{:#}", self.0)
    }
}

impl std::error::Error for ExpressConnectUnavailable {}

impl std::fmt::Display for MishareBusinessPhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("互传业务通道已开始")
    }
}

/// 活跃入站或出站文件传输的状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    #[default]
    Connecting,
    /// 已在后台登记任务，正在读取本地文件计算发送前摘要，尚未建立任何传输连接。
    Preparing,
    AwaitingAcceptance,
    Transferring,
    AwaitingConfirmation,
    Completed,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl TransferPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled | Self::OutcomeUnknown)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TransferProgress {
    pub transfer_id: String,
    pub file_name: String,
    pub total_bytes: i64,
    pub transferred_bytes: i64,
    pub total_chunks: i32,
    pub received_chunks: i32,
    pub is_complete: bool,
    #[serde(default)]
    pub phase: TransferPhase,
    /// 传输失败：任务保留在列表里并显示原因，不计入完成记录。
    #[serde(default)]
    pub failed: bool,
    /// 仅在协议明确返回拒绝接收时设置。旧记录缺失时按普通失败处理。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejected: bool,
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

/// 速度采样窗口：低于 250ms 不结算，避免 800ms 的界面轮询把速度算得忽高忽低。
#[derive(Clone, Copy)]
struct RateSample {
    at: std::time::Instant,
    last_bytes: i64,
    bps: f64,
}

type ProgressObserver = Box<dyn Fn(Option<&str>) + Send + Sync>;

/// 高性能文件传输核心引擎。
pub struct FileTransferEngine {
    progress_observer: std::sync::OnceLock<ProgressObserver>,
    pub(super) confirmation: super::confirmation::ConfirmationPort,
    cancelled_transfers: LatchMutex<HashSet<String>>,
    native_sends: CriticalMutex<HashMap<interconnect_core::sdk::protocol::peer::ShortDeviceId, outbound_native::NativeSend>>,
    pub(super) transfer_policy: CriticalRwLock<Arc<dyn protocol::TransferPolicy>>,
    pub(crate) data_dir: PathBuf,
    download_dir: LatchMutex<PathBuf>,
    transfers_path: PathBuf,
    persistence_lock: CriticalMutex<()>,
    inbound_transfers: Arc<CriticalRwLock<HashMap<String, InboundTransfer>>>,
    pub(super) active_progress: Arc<CriticalRwLock<HashMap<String, TransferProgress>>>,
    /// 每个传输的速度采样窗口（上一次采样时刻与字节数）。
    rate_samples: Arc<CacheMutex<HashMap<String, RateSample>>>,
    /// 通过 `/api/1.0/*` 与 `/download` 提供的旧版 PC 推送任务。
    pub(super) pc_tasks: CriticalMutex<super::pc_http::PcTaskRegistry>,
    /// 按 task id 索引的 `/thumbnail?taskId=…` 缩略图载荷。
    pub(super) pc_thumbnails: CacheMutex<HashMap<String, Vec<u8>>>,
    /// 是否允许接收外部 MiShare 入站连接（受跨设备流转总开关控制）。
    inbound_enabled: std::sync::atomic::AtomicBool,
    /// 仅记录主身份的设备类型。副身份共享任务引擎，但使用独立的收发处理器。
    device_type: std::sync::atomic::AtomicU32,
    /// 主身份的收发权限必须一起切换。副身份的权限随其 SDK 注册表一起撤销。
    primary_routing: std::sync::atomic::AtomicU8,
    /// 与投屏与主网保护共用的闭环速率与入站反压协调器。
    rate_coordinator: LatchMutex<Option<Arc<interconnect_core::sdk::TransferRateCoordinator>>>,
    /// 固定端口 Express 入站写盘并发许可（实例级，默认 4）。
    pub(super) express_writer_permits: Arc<tokio::sync::Semaphore>,
    /// 固定端口 Express 后台媒体后处理并发许可（实例级，默认 2）。
    pub(super) express_postprocess_permits: Arc<tokio::sync::Semaphore>,
    /// 固定端口 Express 入站在途字节许可（实例级，默认 4 MiB）。
    pub(super) express_inflight_bytes: Arc<tokio::sync::Semaphore>,
    /// 用户取消传输时的即时唤醒通知，供慢盘背压或提交等待路径无轮询退出。
    cancel_notify: Arc<tokio::sync::Notify>,
}

impl FileTransferEngine {
    fn save_persisted_transfers(&self) {
        let Ok(_guard) = self.persistence_lock.lock() else {
            return;
        };
        let Ok(progress) = self.active_progress.read() else {
            return;
        };
        let mut completed: Vec<TransferProgress> = progress
            .values()
            .filter(|p| p.is_complete || p.failed)
            .cloned()
            .collect();
        drop(progress);
        completed.sort_by(|a, b| b.start_time_ms.cmp(&a.start_time_ms));
        completed.truncate(30);
        if let Ok(bytes) = serde_json::to_vec(&completed) {
            if let Err(err) = crate::host::atomic_file::write(&self.transfers_path, &bytes) {
                tracing::warn!(%err, "保存互传历史失败");
            }
        }
    }

    /// 记录一次字节进展并返回平滑后的速度（字节/秒）。
    ///
    /// 调用方必须已经持有 `active_progress` 的锁时不要调用本方法之外的锁——
    /// 这里的锁顺序是 `active_progress` → `rate_samples`，与所有调用点一致。
    pub(super) fn sample_rate(&self, transfer_id: &str, transferred_bytes: i64) -> i64 {
        let now = std::time::Instant::now();
        let mut samples = self.rate_samples.lock();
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

    /// 接收目录与历史数据目录独立，修改接收目录不会迁移历史。
    pub fn new(download_dir: impl Into<PathBuf>, data_dir: &std::path::Path) -> Self {
        let dir = download_dir.into();
        let transfers_path = data_dir.join("mishare_transfers.json");
        let _ = std::fs::create_dir_all(&dir);
        let mut initial_map = HashMap::new();
        if let Ok(bytes) = std::fs::read(&transfers_path) {
            if let Ok(list) = serde_json::from_slice::<Vec<TransferProgress>>(&bytes) {
                for mut item in list {
                    // 完成与失败的记录都恢复；进行中的任务不跨进程保留。
                    if item.is_complete || item.failed {
                        if item.is_complete { item.phase = TransferPhase::Completed; }
                        else if !item.phase.is_terminal() { item.phase = TransferPhase::Failed; }
                        initial_map.insert(item.transfer_id.clone(), item);
                    }
                }
            }
        }
        Self {
            progress_observer: Default::default(),
            confirmation: Default::default(),
            cancelled_transfers: LatchMutex::default(),
            native_sends: CriticalMutex::new(HashMap::new(), "互传原生发送队列"),
            transfer_policy: CriticalRwLock::new(
                Arc::new(protocol::DefaultTransferPolicy),
                "互传控制策略",
            ),
            data_dir: data_dir.to_path_buf(),
            download_dir: LatchMutex::new(dir),
            transfers_path,
            persistence_lock: CriticalMutex::new((), "互传历史落盘锁"),
            inbound_transfers: Arc::new(CriticalRwLock::new(HashMap::new(), "互传入站任务表")),
            active_progress: Arc::new(CriticalRwLock::new(initial_map, "互传进度表")),
            rate_samples: Arc::new(CacheMutex::new_default("互传速率采样缓存")),
            pc_tasks: CriticalMutex::new(super::pc_http::PcTaskRegistry::new(), "PC 互传任务表"),
            pc_thumbnails: CacheMutex::new_default("PC 互传缩略图缓存"),
            inbound_enabled: std::sync::atomic::AtomicBool::new(true),
            device_type: std::sync::atomic::AtomicU32::new(DeviceMode::XiaomiPc.device_type()),
            primary_routing: std::sync::atomic::AtomicU8::new(Self::SEND | Self::RECEIVE),
            rate_coordinator: LatchMutex::new(None),
            express_writer_permits: Arc::new(tokio::sync::Semaphore::new(
                DEFAULT_EXPRESS_WRITER_PERMITS,
            )),
            express_postprocess_permits: Arc::new(tokio::sync::Semaphore::new(
                DEFAULT_EXPRESS_POSTPROCESS_PERMITS,
            )),
            express_inflight_bytes: Arc::new(tokio::sync::Semaphore::new(
                DEFAULT_EXPRESS_INFLIGHT_BYTES,
            )),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// 注入共享的闭环速率协调器，供 Express TCP 出站平滑限速与入站窗口反压使用。
    pub fn set_rate_coordinator(
        &self,
        coordinator: Arc<interconnect_core::sdk::TransferRateCoordinator>,
    ) {
        self.rate_coordinator.with(|slot| *slot = Some(coordinator));
    }

    /// 读取已注入的速率协调器。
    pub(in crate::services::file_transfer) fn rate_coordinator(
        &self,
    ) -> Option<Arc<interconnect_core::sdk::TransferRateCoordinator>> {
        self.rate_coordinator.with(|slot| slot.clone())
    }

    /// 身份切换由宿主在旧代次停机后提交，一次更新全部兼容入口的准入策略。
    pub(crate) fn set_device_mode(&self, mode: DeviceMode) {
        self.device_type.store(mode.device_type(), std::sync::atomic::Ordering::Release);
    }

    const SEND: u8 = 1;
    const RECEIVE: u8 = 2;

    /// 仅限制主身份的 SDK 和旧协议入口。共享接收总开关仍同时作用于两个身份。
    pub(crate) fn set_primary_routing(&self, send: bool, receive: bool) {
        let routing = (if send { Self::SEND } else { 0 })
            | (if receive { Self::RECEIVE } else { 0 });
        self.primary_routing.store(routing, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn primary_send_enabled(&self) -> bool {
        self.primary_routing.load(std::sync::atomic::Ordering::Acquire) & Self::SEND != 0
    }

    pub(super) fn primary_receive_enabled(&self) -> bool {
        self.primary_routing.load(std::sync::atomic::Ordering::Acquire) & Self::RECEIVE != 0
    }

    pub(super) fn same_account_wlan_only(&self) -> bool {
        self.device_type.load(std::sync::atomic::Ordering::Acquire) == DeviceMode::OtherPc.device_type()
    }

    pub(super) fn express_enabled(&self) -> bool {
        let kind = self.device_type.load(std::sync::atomic::Ordering::Acquire);
        kind == DeviceMode::XiaomiPc.device_type() || kind == DeviceMode::XiaomiPad.device_type()
    }

    /// 测试对端可模拟旧版 Express 握手或已认证 WLAN 内的一次性端口协商。
    #[cfg(test)]
    pub(crate) fn set_express_enabled(&self, enabled: bool) {
        self.set_device_mode(if enabled { DeviceMode::XiaomiPc } else { DeviceMode::MacBook });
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

    /// 目录设置仅作用于新接收任务，正在写入的临时文件继续使用原路径。
    pub fn set_download_dir(&self, path: PathBuf) {
        self.download_dir.with(|dir| *dir = path);
    }

    pub(crate) fn download_dir(&self) -> PathBuf {
        self.download_dir.with(|dir| dir.clone())
    }

    /// 清除内存与持久化存储中的所有已完成或已失败传输记录。
    pub fn clear_transfers(&self) {
        if let Ok(mut progress) = self.active_progress.write() {
            progress.retain(|_, p| !p.is_complete && !p.failed);
        }
        self.rate_samples.lock().clear();
        if let Some(observer) = self.progress_observer.get() { observer(None); }
        self.save_persisted_transfers();
    }

    /// 装配时注册一次，只发布任务标识。None 表示列表被清理，回调不能阻塞传输线程。
    pub(crate) fn observe_progress(&self, observer: impl Fn(Option<&str>) + Send + Sync + 'static) {
        assert!(self.progress_observer.set(Box::new(observer)).is_ok());
    }

    fn progress_changed(&self, id: &str) {
        if let Some(observer) = self.progress_observer.get() { observer(Some(id)); }
    }

    /// 根据元数据请求准备接收新的入站文件传输。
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
        let download_dir = self.download_dir();
        std::fs::create_dir_all(&download_dir)?;
        let target_path = unique_destination_path(&download_dir.join(safe_name));
        let temp_path = download_dir.join(format!("{}.part", meta.transfer_id));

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
            phase: TransferPhase::Transferring,
            failed: false,
            rejected: false,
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
            .write()?
            .insert(transfer_id.clone(), inbound);
        self.active_progress
            .write()?
            .insert(transfer_id.clone(), progress);
        self.progress_changed(&transfer_id);

        // 同意接收并给出监听端口（0 表示复用带内通道或由动态端口承接）。
        Ok(FileTransferMetaResponse::accept(transfer_id, 0))
    }

    /// 处理收到的单个分块数据包。
    pub fn process_chunk(&self, chunk: FileChunkPacket) -> Result<FileChunkAck> {
        let mut transfers = self.inbound_transfers.write()?;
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

            let mut progress_map = self.active_progress.write()?;
            if let Some(p) = progress_map.get_mut(&chunk.transfer_id) {
                p.received_chunks = inbound.received_count;
                p.transferred_bytes += chunk.chunk_data.len() as i64;
                p.speed_bps = self.sample_rate(&chunk.transfer_id, p.transferred_bytes);
                if inbound.received_count == inbound.meta.total_chunks {
                    p.phase = TransferPhase::AwaitingConfirmation;
                    p.speed_bps = 0;
                }
            }
        }

        self.progress_changed(&chunk.transfer_id);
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
                let finalized = std::fs::rename(&temp_path, &target_path).or_else(|_| {
                    std::fs::copy(&temp_path, &target_path)?;
                    std::fs::remove_file(&temp_path)
                });
                if let Err(error) = finalized {
                    self.mark_failed(&chunk.transfer_id, format!("接收文件落盘失败：{error}"));
                    return Err(error.into());
                }
                let _ = super::media_converter::postprocess_received_file(&target_path);
                self.update_outbound_progress(&chunk.transfer_id, completed_inbound.meta.file_size, true);
            }
        }

        Ok(FileChunkAck::ok(chunk.transfer_id, chunk.chunk_index))
    }

    /// 轻量生成待发文件的元数据骨架：只读取文件属性与扩展名，不读取文件正文。
    ///
    /// 整文件 SHA-256 由后台发送线程在任务登记之后通过 [`Self::compute_outbound_digest`] 补齐，
    /// 避免发起发送的请求被大文件（尤其是机械盘上的文件）的整盘顺序读阻塞。
    pub fn prepare_outbound_meta_shell(
        file_path: &Path,
        transfer_id: impl Into<String>,
    ) -> Result<FileTransferMetaRequest> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid file path"))?
            .to_string();

        let metadata = std::fs::metadata(file_path)?;
        anyhow::ensure!(metadata.is_file(), "不是普通文件");
        let file_size = metadata.len() as i64;

        let chunk_size = DEFAULT_CHUNK_SIZE as i32;
        let total_chunks = ((file_size + (chunk_size as i64) - 1) / (chunk_size as i64)) as i32;
        let mime_type = infer_mime_type(file_path).to_string();

        Ok(FileTransferMetaRequest {
            transfer_id: transfer_id.into(),
            file_name,
            file_size,
            mime_type,
            sha256_hash: String::new(),
            total_chunks,
            chunk_size,
        })
    }

    /// 在后台为已登记的待发文件计算整文件 SHA-256（1 MiB 顺序缓冲，单遍读取）。
    ///
    /// `alive` 在每读一块前后调用，返回 `false` 时立即中止并返回 `Ok(None)`（用户取消或身份变更）；
    /// `on_progress` 报告已处理字节数。读取长度与登记大小不一致时返回错误，防止发送与声明不符的内容。
    pub fn compute_outbound_digest(
        file_path: &Path,
        expected_size: i64,
        mut alive: impl FnMut() -> bool,
        mut on_progress: impl FnMut(i64),
    ) -> Result<Option<String>> {
        if !alive() {
            return Ok(None);
        }
        let mut file = File::open(file_path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut processed = 0i64;
        loop {
            if !alive() {
                return Ok(None);
            }
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            processed += n as i64;
            on_progress(processed);
        }
        if !alive() {
            return Ok(None);
        }
        anyhow::ensure!(
            processed == expected_size,
            "发送前文件大小已发生变化（登记 {} 字节，实际 {} 字节）",
            expected_size,
            processed
        );
        Ok(Some(hex::encode(hasher.finalize())))
    }

    /// 构造本地待发文件的传输元数据（包含单遍 1 MiB 缓冲流式 SHA-256 计算）。
    ///
    /// 发送链路请改用 [`Self::prepare_outbound_meta_shell`] + 后台 [`Self::compute_outbound_digest`]，
    /// 该同步入口保留给需要一次性拿到完整元数据的调用方与测试。
    pub fn prepare_outbound_meta(
        file_path: &Path,
        transfer_id: impl Into<String>,
    ) -> Result<FileTransferMetaRequest> {
        let mut meta = Self::prepare_outbound_meta_shell(file_path, transfer_id)?;
        meta.sha256_hash = Self::compute_outbound_digest(file_path, meta.file_size, || true, |_| {})?
            .context("计算文件摘要时被中止")?;
        Ok(meta)
    }

    /// 查询指定传输的当前进度。
    pub fn get_progress(&self, transfer_id: &str) -> Option<TransferProgress> {
        self.active_progress
            .read()
            .ok()?
            .get(transfer_id)
            .cloned()
    }

    /// 列出所有跟踪中的活跃与已结束传输记录，进行中优先，同级按时间倒序。
    pub fn list_transfers(&self) -> Vec<TransferProgress> {
        let Ok(progress) = self.active_progress.read() else {
            return Vec::new();
        };
        let mut list: Vec<TransferProgress> = progress.values().cloned().collect();
        drop(progress);
        list.sort_by(|a, b| {
            // 进行中优先，其次已结束（完成或失败）按时间倒序。
            let rank = |p: &TransferProgress| u8::from(p.is_complete || p.failed);
            rank(a)
                .cmp(&rank(b))
                .then_with(|| b.start_time_ms.cmp(&a.start_time_ms))
                .then_with(|| a.transfer_id.cmp(&b.transfer_id))
        });
        list
    }

    /// 记录或更新由辅助进程或 Continuity 通道上报的入站/出站传输进度。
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
        let Ok(mut map) = self.active_progress.write() else {
            return;
        };
        // 与取消删除记录序列化：先取得进度锁再复核取消集合，避免迟到进度重新插入。
        if self.is_cancelled(transfer_id) {
            return;
        }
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
                phase: TransferPhase::Transferring,
                failed: false,
                rejected: false,
                error_message: String::new(),
                start_time_ms: now,
                speed_bps: 0,
                is_inbound: Some(true),
                peer_device_name: String::new(),
                transport_channel: String::new(),
                local_path: String::new(),
            });
        if entry.phase.is_terminal() || entry.is_complete || entry.failed { return; }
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
            entry.phase = TransferPhase::Completed;
            entry.speed_bps = 0;
        }
        drop(map);
        self.progress_changed(transfer_id);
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
        self.rate_samples.lock().remove(&meta.transfer_id);
        let Ok(mut active) = self.active_progress.write() else {
            return;
        };
        if active.contains_key(&meta.transfer_id) || self.is_cancelled(&meta.transfer_id) { return; }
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
            phase: TransferPhase::Connecting,
            failed: false,
            rejected: false,
            error_message: String::new(),
            start_time_ms: now,
            speed_bps: 0,
            is_inbound: Some(false),
            peer_device_name,
            transport_channel,
            local_path,
        };
        active.insert(meta.transfer_id.clone(), progress);
        drop(active);
        self.progress_changed(&meta.transfer_id);
    }

    /// 为已跟踪传输补充对端设备名、传输通道标签与本地文件路径。
    pub fn set_transfer_context(
        &self,
        transfer_id: &str,
        peer_device_name: &str,
        transport_channel: &str,
        local_path: Option<&Path>,
    ) {
        let mut should_save = false;
        if let Ok(mut progress) = self.active_progress.write() {
            if let Some(p) = progress.get_mut(transfer_id) {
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
        }
        self.progress_changed(transfer_id);
        if should_save {
            self.save_persisted_transfers();
        }
    }

    /// 更新进行中的出站传输进度。
    pub fn update_outbound_progress(
        &self,
        transfer_id: &str,
        transferred_bytes: i64,
        is_complete: bool,
    ) {
        if let Ok(mut progress) = self.active_progress.write() {
            if let Some(p) = progress.get_mut(transfer_id) {
                if p.phase.is_terminal() || p.failed || p.is_complete || self.is_cancelled(transfer_id) { return; }
                p.transferred_bytes = p.transferred_bytes.max(transferred_bytes.min(p.total_bytes));
                if p.phase != TransferPhase::AwaitingConfirmation { p.phase = TransferPhase::Transferring; }
                if p.total_bytes > 0 {
                    p.received_chunks =
                        ((p.transferred_bytes * p.total_chunks as i64) / p.total_bytes.max(1)) as i32;
                }
                p.speed_bps = self.sample_rate(transfer_id, p.transferred_bytes);
                if is_complete {
                    p.transferred_bytes = p.total_bytes;
                    p.received_chunks = p.total_chunks;
                    p.is_complete = true;
                    p.phase = TransferPhase::Completed;
                    p.speed_bps = 0;
                }
            }
        }
        self.progress_changed(transfer_id);
        if is_complete {
            self.save_persisted_transfers();
        }
    }

    pub(crate) fn set_transfer_phase(&self, id: &str, phase: TransferPhase) {
        if let Ok(mut map) = self.active_progress.write() {
            if let Some(progress) = map.get_mut(id) {
                if !progress.phase.is_terminal() && !progress.is_complete && !progress.failed {
                    progress.phase = phase;
                }
            }
        }
        self.progress_changed(id);
    }

    pub(crate) fn mark_outcome_unknown(&self, id: &str, error: impl Into<String>) {
        if let Ok(mut map) = self.active_progress.write() {
            if let Some(progress) = map.get_mut(id) {
                if progress.phase.is_terminal() || progress.is_complete || progress.failed { return; }
                progress.phase = TransferPhase::OutcomeUnknown;
                progress.failed = true;
                progress.error_message = error.into();
                progress.speed_bps = 0;
            }
        }
        self.progress_changed(id);
        self.save_persisted_transfers();
    }

    /// 移除已中止或失败的传输进度条目。
    pub fn remove_progress(&self, transfer_id: &str) {
        if let Ok(mut map) = self.active_progress.write() {
            map.remove(transfer_id);
        }
        self.rate_samples.lock().remove(transfer_id);
        self.progress_changed(transfer_id);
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
        self.finish_failed(transfer_id, error.into(), false);
    }

    pub(crate) fn mark_rejected(&self, transfer_id: &str, reason: impl std::fmt::Display) {
        self.finish_failed(transfer_id, format!("手机拒绝互传请求 ({reason})"), true);
    }

    fn finish_failed(&self, transfer_id: &str, error: String, rejected: bool) {
        if let Ok(mut map) = self.active_progress.write() {
            if let Some(p) = map.get_mut(transfer_id) {
                if p.phase.is_terminal() || p.is_complete || p.failed { return; }
                p.failed = true;
                p.rejected = rejected;
                p.phase = TransferPhase::Failed;
                p.error_message = error;
                p.speed_bps = 0;
            }
        }
        self.progress_changed(transfer_id);
        self.save_persisted_transfers();
    }

    /// 标记传输被用户取消，保留任务终态；迟到的数据和确认不能恢复它。
    ///
    /// 所有入站、出站与数据线程共享本传输引擎的取消状态，其他实例同名任务不受影响。
    pub fn request_cancel(&self, transfer_id: &str) {
        self.cancelled_transfers.with(|set| {
            set.insert(transfer_id.into());
        });
        if let Ok(mut map) = self.active_progress.write() {
            if let Some(progress) = map.get_mut(transfer_id) {
                if !progress.phase.is_terminal() && !progress.is_complete && !progress.failed {
                    progress.phase = TransferPhase::Cancelled;
                    progress.failed = true;
                    progress.error_message = "传输已取消".into();
                    progress.speed_bps = 0;
                }
            }
        }
        self.abort_inbound(transfer_id);
        self.cancel_notify.notify_waiters();
        self.progress_changed(transfer_id);
        self.save_persisted_transfers();
    }

    /// 等待指定传输被用户取消；在慢盘背压或提交等待期间可立即唤醒，无需轮询。
    pub(super) async fn wait_cancelled(&self, transfer_id: &str) {
        loop {
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            // 先注册等待者再检查取消集合，避免与 `request_cancel` 并发时丢唤醒。
            notified.as_mut().enable();
            if self.is_cancelled(transfer_id) {
                return;
            }
            notified.await;
        }
    }

    /// 等待给定传输集合中任意一条被用户取消，并返回首个命中的 `transfer_id`。
    pub(super) async fn wait_any_cancelled(&self, transfer_ids: &[String]) -> String {
        if transfer_ids.is_empty() {
            return std::future::pending::<String>().await;
        }
        loop {
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            // 先注册等待者再扫描取消集合，避免与 `request_cancel` 并发时丢唤醒。
            notified.as_mut().enable();
            if let Some(id) = transfer_ids.iter().find(|id| self.is_cancelled(id)) {
                return id.clone();
            }
            notified.await;
        }
    }

    pub(crate) fn cancel_active_transfers(&self) {
        let ids: Vec<_> = self
            .active_progress
            .read()
            .map(|map| {
                map.values()
                    .filter(|progress| !progress.is_complete && !progress.failed && !progress.phase.is_terminal())
                    .map(|progress| progress.transfer_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for id in ids { self.request_cancel(&id); }
    }

    /// 该传输是否已被用户取消。
    pub fn is_cancelled(&self, transfer_id: &str) -> bool {
        self.cancelled_transfers.with(|set| set.contains(transfer_id))
    }

    /// 传输结束后清掉取消标记，避免同一 id 复用时误判。
    pub fn clear_cancel(&self, transfer_id: &str) {
        self.cancelled_transfers.with(|set| {
            set.remove(transfer_id);
        });
    }

    /// 删除单条记录（含已落盘的已完成记录）。
    pub fn remove_transfer(&self, transfer_id: &str) {
        // 删除记录不等于释放仍在工作的任务身份；保留取消标记以拒绝迟到进度。
        self.request_cancel(transfer_id);
        self.remove_progress(transfer_id);
        self.save_persisted_transfers();
    }

    /// 丢弃进行中的入站传输：关闭文件句柄并删除 `.part` 临时文件。
    pub(super) fn abort_inbound(&self, transfer_id: &str) {
        let mut entry = None;
        self.inbound_transfers.teardown(|map| {
            entry = map.remove(transfer_id);
        });
        if let Some(entry) = entry {
            drop(entry.file);
            let _ = std::fs::remove_file(&entry.temp_path);
        }
    }
}

/// 若目标路径已存在，则在文件名后追加递增序号生成唯一路径。
pub fn unique_destination_path(target: &Path) -> PathBuf {
    destination_candidates(target)
        .find(|path| !path.exists())
        .unwrap_or_else(|| target.to_path_buf())
}

/// 这里只负责命名。并发收件须在实际保存时检查是否重名，不能依赖预先查询的存在状态。
pub(super) fn destination_candidates(target: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
    std::iter::once(target.to_path_buf()).chain((1..10000).map(move |idx| {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        parent.join(candidate_name)
    }))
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

pub(crate) use interconnect_core::sdk::protocol::channel_rpc::read_full_chunk;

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
    fn byte_completion_is_not_business_confirmation_and_cancelled_record_cannot_return() {
        let root = std::env::temp_dir().join(format!("fixture-transfer-{}", uuid::Uuid::new_v4()));
        let engine = FileTransferEngine::new(&root, &root);
        let id = "fixture-job";
        engine.report_external_progress(id, "fixture.bin", 100, 100, false);
        engine.set_transfer_phase(id, TransferPhase::AwaitingConfirmation);
        let progress = engine.get_progress(id).unwrap();
        assert_eq!(progress.transferred_bytes, progress.total_bytes);
        assert!(!progress.is_complete);
        engine.request_cancel(id);
        engine.update_outbound_progress(id, 100, true);
        assert_eq!(engine.get_progress(id).unwrap().phase, TransferPhase::Cancelled);
        engine.remove_transfer(id);
        engine.report_external_progress(id, "fixture.bin", 100, 100, true);
        assert!(engine.get_progress(id).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancelled_transfer_ignores_late_progress() {
        let engine = FileTransferEngine::new(
            std::env::temp_dir(),
            &std::env::temp_dir().join(format!("mishare-fixture-{}", uuid::Uuid::new_v4())),
        );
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
        let engine = FileTransferEngine::new(
            std::env::temp_dir(),
            &std::env::temp_dir().join(format!("mishare-fixture-{}", uuid::Uuid::new_v4())),
        );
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
        let temp_root =
            std::env::temp_dir().join(format!("mishare-fixture-{}", uuid::Uuid::new_v4()));
        let engine = FileTransferEngine::new(&temp_root, &temp_root);
        engine.report_external_failure(
            "inbound-interrupted",
            "movie.mp4",
            1024,
            4096,
            "对方取消发送，传输未完成",
        );

        let progress = engine
            .get_progress("inbound-interrupted")
            .expect("record kept");
        assert!(progress.failed);
        assert!(!progress.is_complete);
        assert_eq!(progress.error_message, "对方取消发送，传输未完成");
        assert_eq!(progress.transferred_bytes, 1024);

        let persisted = std::fs::read_to_string(temp_root.join("mishare_transfers.json"))
            .expect("failure persisted");
        assert!(persisted.contains("inbound-interrupted"));
        let other = FileTransferEngine::new(&temp_root, &temp_root.join("other-data"));
        assert!(other.get_progress("inbound-interrupted").is_none());
        let reopened = FileTransferEngine::new(&temp_root, &temp_root);
        assert!(reopened.get_progress("inbound-interrupted").is_some());

        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn outbound_meta_shell_is_lightweight_and_digest_matches_full_prepare() {
        let root = std::env::temp_dir().join(format!("fixture-digest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("payload.bin");
        let content = vec![0x5au8; 2 * 1024 * 1024 + 7];
        std::fs::write(&file, &content).unwrap();

        let shell = FileTransferEngine::prepare_outbound_meta_shell(&file, "shell-job").unwrap();
        assert_eq!(shell.transfer_id, "shell-job");
        assert_eq!(shell.file_name, "payload.bin");
        assert_eq!(shell.file_size, content.len() as i64);
        assert_eq!(shell.mime_type, "application/octet-stream");
        assert!(shell.sha256_hash.is_empty(), "登记骨架不读取正文也不带摘要");
        assert_eq!(shell.chunk_size, DEFAULT_CHUNK_SIZE as i32);
        assert_eq!(shell.total_chunks, 5);

        let mut progress = Vec::new();
        let digest = FileTransferEngine::compute_outbound_digest(
            &file,
            shell.file_size,
            || true,
            |processed| progress.push(processed),
        )
        .unwrap()
        .expect("摘要应完成");
        let full = FileTransferEngine::prepare_outbound_meta(&file, "shell-job").unwrap();
        assert_eq!(full.sha256_hash, digest);
        assert_eq!(full, FileTransferMetaRequest { sha256_hash: digest, ..shell });
        assert_eq!(progress.last().copied(), Some(content.len() as i64));

        // 读块之间观察到取消/身份变化时立即返回 None，不产生摘要。
        let cancelled = FileTransferEngine::compute_outbound_digest(
            &file,
            content.len() as i64,
            || false,
            |_| {},
        )
        .unwrap();
        assert!(cancelled.is_none());

        // 登记后文件被改写导致长度不一致时必须拒绝。
        std::fs::write(&file, b"short").unwrap();
        let mismatch = FileTransferEngine::compute_outbound_digest(
            &file,
            content.len() as i64,
            || true,
            |_| {},
        );
        assert!(mismatch.is_err());

        let _ = std::fs::remove_dir_all(root);
    }
}
