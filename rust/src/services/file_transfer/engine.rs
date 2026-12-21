//! Chunked concurrent streaming file transfer engine for MiShare / CrossFileShare.
//!
//! Features:
//! - Multi-threaded non-blocking asynchronous I/O.
//! - Adaptive chunk size (128 KiB to 1 MiB).
//! - Continuous SHA-256 integrity verification.
//! - Resumable transfers via chunk bitmap tracking.
//! - Implements `InterconnectService` for plug-and-play NetBus integration.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use super::protocol::{
    FileChunkAck, FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse,
};
use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

pub const DEFAULT_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB default
pub const MIN_CHUNK_SIZE: usize = 128 * 1024; // 128 KiB
pub const MAX_CHUNK_SIZE: usize = 1024 * 1024; // 1 MiB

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
    pub start_time_ms: u64,
    #[serde(default)]
    pub is_inbound: Option<bool>,
    #[serde(default)]
    pub peer_device_name: String,
    #[serde(default)]
    pub transport_channel: String,
    #[serde(default)]
    pub local_path: String,
}

/// Internal tracked state for an inbound transfer.
struct InboundTransfer {
    meta: FileTransferMetaRequest,
    target_path: PathBuf,
    temp_path: PathBuf,
    file: File,
    received_mask: Vec<bool>,
    received_count: i32,
    #[allow(dead_code)]
    hasher: Sha256,
}

/// Core high-performance file transfer engine.
pub struct FileTransferEngine {
    download_dir: PathBuf,
    inbound_transfers: Arc<RwLock<HashMap<String, InboundTransfer>>>,
    active_progress: Arc<RwLock<HashMap<String, TransferProgress>>>,
    /// Legacy PC push task served through `/api/1.0/*` and `/download`.
    pc_tasks: std::sync::Mutex<super::pc_http::PcTaskRegistry>,
    /// `/thumbnail?taskId=…` payloads keyed by task id.
    pc_thumbnails: std::sync::Mutex<HashMap<String, Vec<u8>>>,
}

impl FileTransferEngine {
    fn persisted_transfers_path() -> PathBuf {
        crate::daemon::default_data_directory().join("mishare_transfers.json")
    }

    fn save_persisted_transfers(&self) {
        let mut completed: Vec<TransferProgress> = self
            .active_progress
            .read()
            .unwrap()
            .values()
            .filter(|p| p.is_complete)
            .cloned()
            .collect();
        completed.sort_by(|a, b| b.start_time_ms.cmp(&a.start_time_ms));
        completed.truncate(30);
        if let Ok(bytes) = serde_json::to_vec(&completed) {
            let _ = std::fs::write(Self::persisted_transfers_path(), bytes);
        }
    }

    /// Initialize file transfer engine with a destination download directory.
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        let dir = download_dir.into();
        let _ = std::fs::create_dir_all(&dir);
        let mut initial_map = HashMap::new();
        if let Ok(bytes) = std::fs::read(Self::persisted_transfers_path()) {
            if let Ok(list) = serde_json::from_slice::<Vec<TransferProgress>>(&bytes) {
                for item in list {
                    if item.is_complete {
                        initial_map.insert(item.transfer_id.clone(), item);
                    }
                }
            }
        }
        Self {
            download_dir: dir,
            inbound_transfers: Arc::new(RwLock::new(HashMap::new())),
            active_progress: Arc::new(RwLock::new(initial_map)),
            pc_tasks: std::sync::Mutex::new(super::pc_http::PcTaskRegistry::new()),
            pc_thumbnails: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Clear all completed transfers from memory and persisted storage.
    pub fn clear_transfers(&self) {
        self.active_progress
            .write()
            .unwrap()
            .retain(|_, p| !p.is_complete);
        self.save_persisted_transfers();
    }

    /// Register the single legacy PC push task (`pc/send/b.java` allows one).
    /// Returns [`super::pc_http::TASK_BUSY_CODE`] when another task is active.
    pub fn register_pc_task(&self, task: super::pc_http::PcTask) -> Result<(), i32> {
        if !task.thumbnail.is_empty() {
            self.pc_thumbnails
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(task.task_id.clone(), task.thumbnail.clone());
        }
        self.pc_tasks.lock().unwrap_or_else(|e| e.into_inner()).begin(task)
    }

    /// Attach the thumbnail served by `/thumbnail` for `task_id`.
    pub fn set_pc_thumbnail(&self, task_id: impl Into<String>, bytes: Vec<u8>) {
        self.pc_thumbnails
            .lock()
            .unwrap()
            .insert(task_id.into(), bytes);
    }

    pub fn pc_task_state(&self, task_id: &str) -> Option<super::pc_http::TaskState> {
        self.pc_tasks
            .lock()
            .unwrap()
            .task()
            .filter(|task| task.task_id == task_id)
            .map(|task| task.state)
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
            start_time_ms: now,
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
            hasher: Sha256::new(),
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
                if inbound.received_count == inbound.meta.total_chunks {
                    p.is_complete = true;
                }
            }
        }

        // Check if all chunks have been received
        if inbound.received_count == inbound.meta.total_chunks {
            inbound.file.flush()?;
            let temp_path = inbound.temp_path.clone();
            let target_path = inbound.target_path.clone();

            info!(
                transfer_id = %chunk.transfer_id,
                target = ?target_path,
                "All chunks received; finalizing file"
            );
            let _ = std::fs::rename(temp_path, target_path);
        }

        Ok(FileChunkAck::ok(chunk.transfer_id, chunk.chunk_index))
    }
    /// Append raw streaming bytes to an active inbound file transfer.
    pub fn write_inbound_stream(&self, transfer_id: &str, data: &[u8]) -> Result<bool> {
        let mut transfers = self.inbound_transfers.write().unwrap();
        let inbound = match transfers.get_mut(transfer_id) {
            Some(t) => t,
            None => bail!("Unknown transfer_id {transfer_id}"),
        };
        inbound.file.write_all(data)?;
        inbound.hasher.update(data);

        let mut progress_map = self.active_progress.write().unwrap();
        if let Some(p) = progress_map.get_mut(transfer_id) {
            p.transferred_bytes += data.len() as i64;
            if p.total_bytes > 0 && p.transferred_bytes >= p.total_bytes {
                p.is_complete = true;
            }
        }
        Ok(true)
    }

    /// Finalize an inbound file transfer, moving temporary file to destination.
    pub fn complete_inbound(&self, transfer_id: &str) -> Result<PathBuf> {
        let mut transfers = self.inbound_transfers.write().unwrap();
        let mut inbound = match transfers.remove(transfer_id) {
            Some(t) => t,
            None => bail!("Unknown transfer_id {transfer_id}"),
        };
        let _ = inbound.file.flush();
        drop(inbound.file);

        let final_target = unique_destination_path(&inbound.target_path);
        if inbound.temp_path.exists() {
            if let Err(err) = std::fs::rename(&inbound.temp_path, &final_target) {
                warn!(?err, "rename failed, falling back to copy");
                std::fs::copy(&inbound.temp_path, &final_target)?;
                let _ = std::fs::remove_file(&inbound.temp_path);
            }
        }
        let mut progress_map = self.active_progress.write().unwrap();
        if let Some(p) = progress_map.get_mut(transfer_id) {
            p.is_complete = true;
        }
        drop(progress_map);
        self.save_persisted_transfers();
        info!(transfer_id, path = ?final_target, "MiShare file successfully finalized to disk");
        Ok(final_target)
    }


    /// Read chunk from a local file for outbound transmission.
    pub fn read_outbound_chunk(
        file_path: &Path,
        chunk_index: i32,
        chunk_size: usize,
    ) -> Result<(Vec<u8>, bool)> {
        let mut file = File::open(file_path).context("Failed to open outbound file")?;
        let offset = (chunk_index as u64) * (chunk_size as u64);
        file.seek(SeekFrom::Start(offset))?;

        let mut buffer = vec![0u8; chunk_size];
        let bytes_read = file.read(&mut buffer)?;
        buffer.truncate(bytes_read);

        let file_len = file.metadata()?.len();
        let is_last = offset + (bytes_read as u64) >= file_len;

        Ok((buffer, is_last))
    }

    /// Prepare metadata request for sending a local file.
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

        // Compute full file SHA-256
        let mut file = File::open(file_path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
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
    /// List all tracked active and completed transfers.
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
            a.is_complete
                .cmp(&b.is_complete)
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
                start_time_ms: now,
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
        if is_complete {
            if entry.total_bytes > 0 {
                entry.transferred_bytes = entry.total_bytes;
            }
            entry.received_chunks = 100;
            entry.is_complete = true;
        }
        drop(map);
        if is_complete {
            self.save_persisted_transfers();
        }
    }

    /// Record outbound file transfer progress when announced/dispatched.
    pub fn record_outbound_progress(&self, meta: &FileTransferMetaRequest) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let progress = TransferProgress {
            transfer_id: meta.transfer_id.clone(),
            file_name: meta.file_name.clone(),
            total_bytes: meta.file_size,
            transferred_bytes: meta.file_size,
            total_chunks: meta.total_chunks,
            received_chunks: meta.total_chunks,
            is_complete: true,
            start_time_ms: now,
            is_inbound: Some(false),
            peer_device_name: String::new(),
            transport_channel: String::new(),
            local_path: String::new(),
        };
        self.active_progress
            .write()
            .unwrap()
            .insert(meta.transfer_id.clone(), progress);
        self.save_persisted_transfers();
    }

    /// Initialize an in-progress outbound transfer entry (`transferred_bytes = 0, is_complete = false`).
    pub fn begin_outbound_progress(&self, meta: &FileTransferMetaRequest) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let progress = TransferProgress {
            transfer_id: meta.transfer_id.clone(),
            file_name: meta.file_name.clone(),
            total_bytes: meta.file_size,
            transferred_bytes: 0,
            total_chunks: meta.total_chunks.max(1),
            received_chunks: 0,
            is_complete: false,
            start_time_ms: now,
            is_inbound: Some(false),
            peer_device_name: String::new(),
            transport_channel: String::new(),
            local_path: String::new(),
        };
        self.active_progress
            .write()
            .unwrap()
            .insert(meta.transfer_id.clone(), progress);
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
            if is_complete {
                p.transferred_bytes = p.total_bytes;
                p.received_chunks = p.total_chunks;
                p.is_complete = true;
            }
        }
        if is_complete {
            self.save_persisted_transfers();
        }
    }

    /// Remove an aborted/failed transfer entry.
    pub fn remove_progress(&self, transfer_id: &str) {
        self.active_progress.write().unwrap().remove(transfer_id);
    }

    /// Start an asynchronous TCP listener on the given socket address to receive inbound MiShare files.
    pub async fn start_tcp_listener(
        self: Arc<Self>,
        bind_addr: std::net::SocketAddr,
    ) -> Result<u16> {
        let listener = tokio::net::TcpListener::bind(bind_addr)
            .await
            .context("Failed to bind MiShare TCP listener")?;
        let local_addr = listener.local_addr()?;
        let local_port = local_addr.port();
        info!(port = local_port, "MiShare high-speed TCP transfer listener active");

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((mut stream, peer_addr)) => {
                        debug!(%peer_addr, "Accepted inbound MiShare TCP connection");
                        let engine = Arc::clone(&self);
                        tokio::spawn(async move {
                            if let Err(err) = engine.handle_inbound_stream(&mut stream, peer_addr).await {
                                warn!(%peer_addr, ?err, "Inbound MiShare transfer stream terminated with error");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(?err, "MiShare TCP listener accept error");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        });

        Ok(local_port)
    }

    async fn handle_inbound_stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
    ) -> Result<()> {
        let mut peek_buf = [0u8; 4];
        let n = stream.peek(&mut peek_buf).await.unwrap_or(0);
        if n >= 4
            && peek_buf[0] as usize == super::protocol::EXPRESS_SOCKET_HEADER_LEN
            && (u16::from_be_bytes([peek_buf[2], peek_buf[3]]) == super::protocol::EXPRESS_SOCKET_MAGIC
                || u16::from_le_bytes([peek_buf[2], peek_buf[3]]) == super::protocol::EXPRESS_SOCKET_MAGIC)
        {
            return self.handle_inbound_express_stream(stream, peer_addr, None).await;
        }
        if n >= 4 && (&peek_buf == b"GET " || &peek_buf == b"POST") {
            return self.handle_inbound_pc_http_request(stream, peer_addr).await;
        }

        // 1. Read first message: expected FileTransferMetaRequest
        let (msg_type, payload) = super::protocol::read_framed_message(stream).await?;
        if msg_type != super::protocol::MSG_TYPE_META_REQUEST {
            bail!("Expected FileTransferMetaRequest, got msg_type={msg_type}");
        }

        let meta = FileTransferMetaRequest::decode(&payload)?;
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let transfer_id = meta.transfer_id.clone();
        let size_str = format_bytes_human(file_size);
        let accepted = super::protocol::prompt_mishare_inbound_confirmation(
            &file_name,
            file_size,
            &peer_addr.ip().to_string(),
        );
        if !accepted {
            let resp = FileTransferMetaResponse {
                transfer_id,
                accepted: false,
                reject_reason: "Rejected by user".into(),
                listen_port: 0,
            };
            let resp_bytes = resp.encode_to_vec();
            super::protocol::write_framed_message(
                stream,
                super::protocol::MSG_TYPE_META_RESPONSE,
                &resp_bytes,
            )
            .await?;
            return Ok(());
        }
        crate::host::notify::mishare_receiving(&file_name, &size_str, Some(&peer_addr.to_string()));

        let resp = self.accept_inbound(meta)?;
        let resp_bytes = resp.encode_to_vec();
        super::protocol::write_framed_message(stream, super::protocol::MSG_TYPE_META_RESPONSE, &resp_bytes).await?;
        // 2. Loop reading chunks
        loop {
            let (chunk_type, chunk_data) = match super::protocol::read_framed_message(stream).await {
                Ok(res) => res,
                Err(err) => {
                    debug!(%peer_addr, ?err, "Stream finished or closed by peer");
                    break;
                }
            };
            if chunk_type != super::protocol::MSG_TYPE_CHUNK_PACKET {
                bail!("Expected FileChunkPacket, got msg_type={chunk_type}");
            }
            let chunk = FileChunkPacket::decode(&chunk_data)?;
            let ack = self.process_chunk(chunk)?;
            let ack_bytes = ack.encode_to_vec();
            super::protocol::write_framed_message(stream, super::protocol::MSG_TYPE_CHUNK_ACK, &ack_bytes).await?;

            if let Some(prog) = self.get_progress(&transfer_id) {
                if prog.is_complete {
                    info!(%transfer_id, file = %file_name, "MiShare inbound transfer fully completed");
                    crate::host::notify::mishare_received(&file_name, Some(&peer_addr.to_string()));
                    break;
                }
            }
        }

        Ok(())
    }

    /// Handles an inbound `libmiexpress-jni.so` (`ExpressChannelImpl`) stream over TCP (`0x7663` magic + `TlvExpressFrame`).
    pub async fn handle_inbound_express_stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
        session_key: Option<&[u8; 16]>,
    ) -> Result<()> {
        use super::protocol::{
            read_express_socket_frame, try_handle_mishare_control_frame, write_express_socket_frame,
            TlvExpressFrame, TlvHandshake, TlvStreamRcvBegin, TlvStreamRcvEnd, EXPRESS_STREAMLET_CHUNK_SIZE,
        };

        struct ExpressInboundState {
            transfer_id: String,
            file_name: String,
            total_bytes: i64,
            received_bytes: i64,
            expected_sha256: String,
            part_path: PathBuf,
            final_path: PathBuf,
            file: File,
        }

        let mut streams: HashMap<i32, ExpressInboundState> = HashMap::new();

        loop {
            let frame = match read_express_socket_frame(stream, session_key).await {
                Ok(f) => f,
                Err(err) => {
                    debug!(%peer_addr, ?err, "ExpressChannel inbound stream closed");
                    break;
                }
            };

            match frame {
                TlvExpressFrame::Handshake(hs) => {
                    let reply = TlvExpressFrame::Handshake(TlvHandshake {
                        version: hs.version,
                        protocol_version: hs.protocol_version.max(1),
                        enc_mode: hs.enc_mode,
                        channel_id: hs.channel_id,
                        service_name: hs.service_name,
                        flag5: 1,
                        flag6: 0,
                    });
                    write_express_socket_frame(stream, &reply, session_key).await?;
                }
                TlvExpressFrame::Bytes(tlv_bytes) => {
                    let wrapped = TlvExpressFrame::Bytes(tlv_bytes).encode();
                    if let Some(resp_encoded) = try_handle_mishare_control_frame(&wrapped) {
                        if let Ok(resp_frame) = TlvExpressFrame::decode(&resp_encoded) {
                            write_express_socket_frame(stream, &resp_frame, session_key).await?;
                        }
                    }
                }
                TlvExpressFrame::StreamSnd(snd) => {
                    std::fs::create_dir_all(&self.download_dir)?;
                    let raw_name = if !snd.filename.trim().is_empty() {
                        snd.filename.clone()
                    } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&snd.header) {
                        v.get("fileName")
                            .and_then(|s| s.as_str())
                            .unwrap_or("mishare_file.bin")
                            .to_string()
                    } else {
                        format!("mishare_stream_{}.bin", snd.stream_id)
                    };
                    let safe_name = Path::new(&raw_name)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("mishare_file.bin")
                        .to_string();
                    let accepted = super::protocol::prompt_mishare_inbound_confirmation(
                        &safe_name,
                        snd.content_length.max(0),
                        &peer_addr.ip().to_string(),
                    );
                    if !accepted {
                        let rcv_end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                            version: 0,
                            stream_id: snd.stream_id,
                            status: -1,
                        });
                        write_express_socket_frame(stream, &rcv_end, session_key).await?;
                        continue;
                    }
                    let final_path = unique_destination_path(&self.download_dir.join(&safe_name));
                    let part_path = self.download_dir.join(format!(
                        ".{}.express_{}.part",
                        safe_name, snd.stream_id
                    ));
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .read(true)
                        .truncate(true)
                        .open(&part_path)?;
                    if snd.content_length > 0 {
                        file.set_len(snd.content_length as u64)?;
                    }
                    let transfer_id = format!("express-{}-{}", peer_addr.ip(), snd.stream_id);
                    let total_chunks = ((snd.content_length.max(1) as usize + EXPRESS_STREAMLET_CHUNK_SIZE - 1)
                        / EXPRESS_STREAMLET_CHUNK_SIZE) as i32;
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    self.active_progress.write().unwrap().insert(
                        transfer_id.clone(),
                        TransferProgress {
                            transfer_id: transfer_id.clone(),
                            file_name: safe_name.clone(),
                            total_bytes: snd.content_length.max(0),
                            transferred_bytes: 0,
                            total_chunks,
                            received_chunks: 0,
                            is_complete: false,
                            start_time_ms: now,
                            is_inbound: Some(true),
                            peer_device_name: String::new(),
                            transport_channel: "Wi-Fi".to_string(),
                            local_path: final_path.to_string_lossy().into_owned(),
                        },
                    );
                    crate::host::notify::mishare_receiving(
                        &safe_name,
                        &format_bytes_human(snd.content_length.max(0)),
                        Some(&peer_addr.to_string()),
                    );
                    streams.insert(
                        snd.stream_id,
                        ExpressInboundState {
                            transfer_id,
                            file_name: safe_name,
                            total_bytes: snd.content_length.max(0),
                            received_bytes: 0,
                            expected_sha256: snd.sha256,
                            part_path,
                            final_path,
                            file,
                        },
                    );
                    let begin = TlvExpressFrame::StreamRcvBegin(TlvStreamRcvBegin {
                        version: snd.version,
                        stream_id: snd.stream_id,
                        status: 1,
                    });
                    write_express_socket_frame(stream, &begin, session_key).await?;
                }
                TlvExpressFrame::Streamlet(chunk) => {
                    let Some(st) = streams.get_mut(&chunk.stream_id) else {
                        continue;
                    };
                    if chunk.offset >= 0 {
                        st.file.seek(SeekFrom::Start(chunk.offset as u64))?;
                    }
                    st.file.write_all(&chunk.data)?;
                    st.received_bytes = st
                        .received_bytes
                        .saturating_add(chunk.data.len() as i64)
                        .min(st.total_bytes.max(chunk.offset + chunk.data.len() as i64));

                    let is_done = st.total_bytes == 0 || st.received_bytes >= st.total_bytes;
                    if let Some(p) = self.active_progress.write().unwrap().get_mut(&st.transfer_id) {
                        p.transferred_bytes = st.received_bytes;
                        p.received_chunks = p.received_chunks.saturating_add(1);
                        if is_done {
                            p.is_complete = true;
                        }
                    }

                    if is_done {
                        st.file.flush()?;
                        if !st.expected_sha256.trim().is_empty() {
                            st.file.seek(SeekFrom::Start(0))?;
                            let mut hasher = Sha256::new();
                            let mut buf = vec![0u8; 64 * 1024];
                            loop {
                                let n = st.file.read(&mut buf)?;
                                if n == 0 {
                                    break;
                                }
                                hasher.update(&buf[..n]);
                            }
                            let actual = format!("{:x}", hasher.finalize());
                            if !actual.eq_ignore_ascii_case(st.expected_sha256.trim()) {
                                let _ = std::fs::remove_file(&st.part_path);
                                let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                    version: 0,
                                    stream_id: chunk.stream_id,
                                    status: -1,
                                });
                                write_express_socket_frame(stream, &end, session_key).await?;
                                bail!("ExpressChannel SHA-256 mismatch for stream {}", chunk.stream_id);
                            }
                        }
                        std::fs::rename(&st.part_path, &st.final_path)?;
                        let completed_name = st.file_name.clone();
                        streams.remove(&chunk.stream_id);
                        let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                            version: 0,
                            stream_id: chunk.stream_id,
                            status: 0,
                        });
                        write_express_socket_frame(stream, &end, session_key).await?;
                        crate::host::notify::mishare_received(
                            &completed_name,
                            Some(&peer_addr.to_string()),
                        );
                    }
                }
                TlvExpressFrame::StreamRcvBegin(_) | TlvExpressFrame::StreamRcvEnd(_) => {}
            }
        }
        Ok(())
    }

    /// Handles the legacy PC MiShare HTTP surface:
    /// `/api/1.0/{fileinfo,file,report,taskcomplete,fileverify}` from
    /// `pc/send/b.java`, `/download` / `/thumbnail` from the netty server, and
    /// the `/websocket` progress channel (`D1/l.java`).
    pub(crate) async fn handle_inbound_pc_http_request(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
    ) -> Result<()> {
        use super::pc_http::{route, ws_handshake_response, PcHttpRequest};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut buffer = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        // Read until the header (and, when advertised, the body) is complete.
        let request = loop {
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stream.read(&mut chunk),
            )
            .await
            .map_err(|_| anyhow::anyhow!("PC HTTP request timed out"))??;
            if read == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.len() > 256 * 1024 {
                bail!("PC HTTP request exceeds the 256 KiB limit");
            }
            match PcHttpRequest::parse(&buffer) {
                Ok((request, _)) => break request,
                Err(error) if error.to_string().starts_with("truncated") => continue,
                Err(error) => return Err(error),
            }
        };

        // `/websocket`: RFC 6455 handshake plus progress frames.
        if request
            .header("upgrade")
            .map(|value| value.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false)
        {
            if request.path != "/websocket" {
                stream
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .await?;
                return Ok(());
            }
            let Some(key) = request.header("sec-websocket-key") else {
                stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                    .await?;
                return Ok(());
            };
            stream
                .write_all(ws_handshake_response(key).as_bytes())
                .await?;
            stream.flush().await?;
            self.serve_pc_websocket(stream, peer_addr).await?;
            return Ok(());
        }

        let response = {
            let mut tasks = self.pc_tasks.lock().unwrap();
            let thumbnails = self.pc_thumbnails.lock().unwrap();
            route(&request, &mut tasks, &thumbnails)
        };
        super::pc_http::write_response(stream, response).await?;
        Ok(())
    }

    /// `/websocket` control session (`D1/f.java`): `action:<seq>:<name>?<json>`
    /// frames for version negotiation and `sendRequest`, plus ACKs for client
    /// `status` actions. The PC pulls bytes through `/download` and reports
    /// completion with `action:<n>:status?{"type":1}`.
    async fn serve_pc_websocket(
        &self,
        stream: &mut tokio::net::TcpStream,
        _peer_addr: std::net::SocketAddr,
    ) -> Result<()> {
        use super::pc_http::{
            ws_ack, ws_decode_frame, ws_encode_text, ws_parse, ws_send_request, ws_status_type,
            ws_version_negotiation,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let send_request_frame = {
            let tasks = self.pc_tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = tasks.task() {
                if !task.thumbnail.is_empty() {
                    self.pc_thumbnails
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(task.task_id.clone(), task.thumbnail.clone());
                }
                Some(ws_send_request(task, &task.sender_id, &task.sender_name))
            } else {
                None
            }
        };
        let mut sent_send_request = false;
        stream
            .write_all(&ws_encode_text(&ws_version_negotiation()))
            .await?;
        stream.flush().await?;

        let mut read_buf = [0u8; 4096];
        let mut frame_buf = Vec::new();
        loop {
            let read = match stream.read(&mut read_buf).await {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) => {
                    tracing::debug!(?error, "PC websocket read failed");
                    return Ok(());
                }
            };
            frame_buf.extend_from_slice(&read_buf[..read]);
            while let Some((opcode, payload, consumed)) = ws_decode_frame(&frame_buf)? {
                frame_buf.drain(..consumed);
                match opcode {
                    0x8 => {
                        stream.write_all(&[0x88, 0x00]).await?;
                        return Ok(());
                    }
                    0x9 => {
                        let mut pong = vec![0x8A, payload.len() as u8];
                        pong.extend_from_slice(&payload);
                        stream.write_all(&pong).await?;
                    }
                    0x1 => {
                        let text = String::from_utf8_lossy(&payload);
                        let Some(message) = ws_parse(text.as_ref()) else {
                            tracing::debug!("PC websocket frame is not action/ack");
                            continue;
                        };
                        if message.ack {
                            if message.name == "versionNegotiation" {
                                if let Some(limit) = message
                                    .json
                                    .as_ref()
                                    .and_then(|json| json.get("threadLimit"))
                                    .and_then(serde_json::Value::as_i64)
                                {
                                    tracing::debug!(thread_limit = limit, "PC negotiated websocket thread limit");
                                }
                                if !sent_send_request {
                                    if let Some(frame) = send_request_frame.as_ref() {
                                        stream.write_all(&ws_encode_text(frame)).await?;
                                    }
                                    sent_send_request = true;
                                }
                            }
                            continue;
                        }
                        if !sent_send_request {
                            if let Some(frame) = send_request_frame.as_ref() {
                                stream.write_all(&ws_encode_text(frame)).await?;
                            }
                            sent_send_request = true;
                        }
                        if message.name == "status" {
                            let task_id = message
                                .json
                                .as_ref()
                                .and_then(|json| json.get("taskId"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            let status_type = message
                                .json
                                .as_ref()
                                .and_then(|json| json.get("type"))
                                .and_then(serde_json::Value::as_i64)
                                .unwrap_or(0) as i32;
                            {
                                let mut tasks = self.pc_tasks.lock().unwrap();
                                if let Some(task) = tasks.task_mut() {
                                    if task.task_id == task_id {
                                        task.state = match status_type {
                                            ws_status_type::COMPLETED => {
                                                super::pc_http::TaskState::Completed
                                            }
                                            ws_status_type::ERROR | ws_status_type::CANCELED => {
                                                super::pc_http::TaskState::Canceled
                                            }
                                            _ => task.state,
                                        };
                                    }
                                }
                            }
                            // Every client action is acknowledged
                            // (`a(i5, str)` with no payload).
                            let ack = ws_ack(message.seq, &message.name);
                            stream.write_all(&ws_encode_text(&ack)).await?;
                        }
                    }
                    _ => {}
                }
            }
            stream.flush().await?;
        }
    }

    /// Stream a local file to a peer over Xiaomi's `ExpressChannel` (`libmiexpress-jni.so`) protocol
    /// (`TlvHandshake` -> `FileSendRequest` -> `TlvStreamSnd` -> `TlvStreamRcvBegin` -> 128KiB `TlvStreamlet` -> `TlvStreamRcvEnd`).
    pub async fn send_file_via_express_channel(
        &self,
        target_addr: std::net::SocketAddr,
        file_path: &Path,
        session_key: Option<&[u8; 16]>,
    ) -> Result<TransferProgress> {
        use super::protocol::{
            read_express_socket_frame, write_express_socket_frame, MiShareFileInfo,
            MiShareFileSendComplete, MiShareFileSendProtocol, MiShareFileSendRequest,
            MiShareFileSendRequestResponse, TlvBytes, TlvExpressFrame, TlvHandshake, TlvStreamSnd,
            TlvStreamlet, EXPRESS_STREAMLET_CHUNK_SIZE, MISHARE_TAG_FILE_SEND_COMPLETE,
            MISHARE_TAG_FILE_SEND_REQUEST, MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use prost::Message;

        let transfer_id = uuid::Uuid::new_v4().to_string();
        let meta = Self::prepare_outbound_meta(file_path, &transfer_id)?;
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let total_chunks = ((file_size.max(1) as usize + EXPRESS_STREAMLET_CHUNK_SIZE - 1)
            / EXPRESS_STREAMLET_CHUNK_SIZE) as i32;

        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::TcpStream::connect(target_addr),
        )
        .await
        .context("ExpressChannel TCP connection timed out")?
        .context("Failed to connect to ExpressChannel peer")?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.active_progress.write().unwrap().insert(
            transfer_id.clone(),
            TransferProgress {
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                total_bytes: file_size,
                transferred_bytes: 0,
                total_chunks,
                received_chunks: 0,
                is_complete: false,
                start_time_ms: now,
                is_inbound: Some(false),
                peer_device_name: String::new(),
                transport_channel: "Wi-Fi".to_string(),
                local_path: file_path.to_string_lossy().into_owned(),
            },
        );

        // 1. TlvHandshake exchange
        write_express_socket_frame(
            &mut stream,
            &TlvExpressFrame::Handshake(TlvHandshake {
                enc_mode: if session_key.is_some() { 1 } else { 0 },
                ..TlvHandshake::default()
            }),
            session_key,
        )
        .await?;
        let hs_reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await
        .context("Timeout waiting for ExpressChannel TlvHandshake reply")??;
        if !matches!(hs_reply, TlvExpressFrame::Handshake(_)) {
            bail!("Unexpected ExpressChannel handshake response");
        }

        // 2. Send FileSendRequest inside TlvBytes
        let req_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: "Linux PC".to_string(),
                job_id: transfer_id.clone(),
                thumbnail: Vec::new(),
                file_info: vec![MiShareFileInfo {
                    name: file_name.clone(),
                    size: file_size,
                    id: "1".to_string(),
                    hash: meta.sha256_hash.clone(),
                    mime_type: meta.mime_type.clone(),
                    create_time: (now / 1000) as i64,
                    modify_time: (now / 1000) as i64,
                    thumb: Vec::new(),
                    is_support: true,
                    thumb_info: Vec::new(),
                }],
                action: String::new(),
                android_action: String::new(),
                extend_param: String::new(),
                text: String::new(),
                pkg_name: "com.miui.mishare.connectivity".to_string(),
                title: String::new(),
                sub_title: String::new(),
                param: String::new(),
                version: 1,
                action_v2: String::new(),
                link: String::new(),
            }
            .encode_to_vec(),
            version: 1,
        };
        write_express_socket_frame(
            &mut stream,
            &TlvExpressFrame::Bytes(TlvBytes {
                version: 0,
                data: req_proto.encode_to_vec(),
                msg_type: 0,
            }),
            session_key,
        )
        .await?;
        let resp_frame = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await
        .context("Timeout waiting for FileSendResponse")??;
        if let TlvExpressFrame::Bytes(resp_bytes) = resp_frame {
            let resp_proto = MiShareFileSendProtocol::decode(&resp_bytes.data[..])
                .context("Invalid MiShareFileSendProtocol in FileSendResponse")?;
            if resp_proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                let send_resp = MiShareFileSendRequestResponse::decode(&resp_proto.body[..])
                    .context("Invalid MiShareFileSendRequestResponse")?;
                if send_resp.reject_reason != 0 {
                    bail!(
                        "Peer rejected MiShare FileSendRequest with reject_reason={}",
                        send_resp.reject_reason
                    );
                }
            }
        } else {
            bail!("Unexpected ExpressChannel frame awaiting FileSendResponse: {resp_frame:?}");
        }
        // 3. Send TlvStreamSnd & await TlvStreamRcvBegin
        let stream_id = 1i32;
        let header_json = serde_json::json!({
            "fileName": file_name,
            "size": file_size,
            "md": now as i64,
            "type": 2,
            "gallery": false,
            "taskId": transfer_id,
        })
        .to_string();
        write_express_socket_frame(
            &mut stream,
            &TlvExpressFrame::StreamSnd(TlvStreamSnd {
                version: 0,
                stream_id,
                content_length: file_size,
                header: header_json.into_bytes(),
                filename: file_name.clone(),
                sha256: meta.sha256_hash.clone(),
            }),
            session_key,
        )
        .await?;
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await
        .context("Timeout waiting for TlvStreamRcvBegin")??
        {
            TlvExpressFrame::StreamRcvBegin(begin) if begin.status > 0 => {}
            other => bail!("Peer rejected ExpressChannel stream start: {other:?}"),
        }

        // 4. Send 128KiB TlvStreamlet chunks
        let mut offset = 0i64;
        for chunk_idx in 0..total_chunks {
            let (data, is_last) =
                Self::read_outbound_chunk(file_path, chunk_idx, EXPRESS_STREAMLET_CHUNK_SIZE)?;
            let chunk_len = data.len() as i64;
            write_express_socket_frame(
                &mut stream,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data,
                    stream_id,
                    offset,
                    state: if is_last { 1 } else { 0 },
                }),
                session_key,
            )
            .await?;
            offset += chunk_len;
            if let Some(p) = self.active_progress.write().unwrap().get_mut(&transfer_id) {
                p.received_chunks = chunk_idx + 1;
                p.transferred_bytes = offset;
            }
        }

        // 5. Wait for TlvStreamRcvEnd
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await
        .context("Timeout waiting for TlvStreamRcvEnd")??
        {
            TlvExpressFrame::StreamRcvEnd(end) if end.status == 0 => {}
            other => bail!("ExpressChannel stream end error: {other:?}"),
        }

        // 6. Send FileSendComplete
        let comp_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE,
            body: MiShareFileSendComplete {
                request_id: 1,
                job_id: transfer_id.clone(),
            }
            .encode_to_vec(),
            version: 1,
        };
        let _ = write_express_socket_frame(
            &mut stream,
            &TlvExpressFrame::Bytes(TlvBytes {
                version: 0,
                data: comp_proto.encode_to_vec(),
                msg_type: 0,
            }),
            session_key,
        )
        .await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(2500),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Some(p) = self.active_progress.write().unwrap().get_mut(&transfer_id) {
            p.is_complete = true;
        }
        crate::host::notify::mishare_sent(&file_name, Some(&target_addr.to_string()), Some(file_path));
        self.get_progress(&transfer_id)
            .ok_or_else(|| anyhow::anyhow!("ExpressChannel transfer progress missing"))
    }

    /// Send a local file to a Xiaomi phone over its WLAN KCP Continuity Channel
    /// (`com.miui.mishare.connectivity:miShareBasic` -> `ResponseOfPeerPort` -> KCP data socket).
    pub fn send_file_via_continuity_kcp(
        &self,
        target_kcp_addr: std::net::SocketAddr,
        file_path: &Path,
        transfer_id: &str,
        local_device_name: &str,
        d2d_keys: Option<crate::continuity::auth::d2d_cipher::DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<crate::continuity::identity::cert_enrol::DeviceIdentity>,
        local_device_info: Option<crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame>,
    ) -> Result<TransferProgress> {
        use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
        use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
        use crate::continuity::channel_rpc::{
            build_negotiation_request, decode_channel_protocol, encode_encrypted_fragments,
            parse_file_stream_accept, parse_file_stream_success, parse_negotiation_response,
            receive_encrypted_business_packet, unwrap_packet_bytes, wrap_file_stream_data,
            wrap_packet_bytes, wrap_packet_file_metadata_with_tag,
            ResponseOfPeerPort, UniversalClipboardChannelClient, CHANNEL_FILE_DATA_CHUNK_LEN,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
        };
        use crate::continuity::wire::kcp::XiaomiKcpSession;
        use crate::continuity::wire::logical_channel::{
            decode_connected_raw_payload_v2, decode_protocol_logical_frame,
            decode_typed_module_payload, encode_connected_module_payload_v2,
            encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule,
        };
        use crate::continuity::wire::netbus_frame::{
            auth_handshake_inner_frame, build_miconnect_logical_frame,
            build_miconnect_physical_sync_request, decode_miconnect_frame,
            decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame, logi_conn_inner_frame,
            request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
            AuthHandshakeFrame, DeviceInfo, LogiConnRequestFrame, LogiConnResponseAckFrame,
            LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions,
            PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        };
        use crate::continuity::wire::sync_frame::{
            build_device_info_reply, build_device_info_sync,
            parse_device_info_exchange, DeviceInfoExchange,
        };
        use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
        use super::protocol::{
            try_handle_mishare_control_frame, MiShareFileInfo, MiShareFileSendComplete,
            MiShareFileSendProtocol, MiShareFileSendRequest, MiShareFileSendRequestResponse,
            MISHARE_TAG_FILE_SEND_COMPLETE, MISHARE_TAG_FILE_SEND_REQUEST,
            MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use prost::Message;

        let file_bytes = std::fs::read(file_path)
            .with_context(|| format!("Failed to read {}", file_path.display()))?;
        if file_bytes.is_empty() {
            bail!("Cannot send an empty file via MiShare");
        }
        let meta = Self::prepare_outbound_meta(file_path, transfer_id)?;
        self.begin_outbound_progress(&meta);
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let mime_type = meta.mime_type.clone();
        let sha256_hash = meta.sha256_hash.clone();

        let local_short_id = identity.as_ref().and_then(|id| {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
            let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
            (bytes.len() >= 4).then(|| {
                format!(
                    "{:02X}{:02X}{:02X}{:02X}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                )
            })
        });
        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.as_ref().map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(u)))
            .unwrap_or_default();
        let channel = UniversalClipboardChannelClient::new();
        let transport_key = channel.transport_key();
        let service_name = "com.miui.mishare.connectivity:miShareBasic".to_string();
        let mc_service_name = "00150323".to_string();
        let request_frame = LogiConnRequestFrame {
            further_confirm: false,
            service_name: service_name.clone(),
            private_data: channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
            trust_level: 0x30,
            timeout: 15_000,
            request_conn_type: 128, // WIFI_LAN = 128
            field7_enabled: true,
            options: Vec::new(),
        };
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: mc_service_name.clone(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 128,
            field7_enabled: true,
            options: Vec::new(),
        });
        let mc_request_inner_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;
        let open_mc_first = local_device_info.is_some();
        let logi_conn_id_mc = 300_u32;
        let logi_conn_id = 301_u32;
        let first_conn_id = if open_mc_first { logi_conn_id_mc } else { logi_conn_id };
        let conn_private_data = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys.as_ref(), peer_key_index, local_cred.as_ref())
        {
            let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
                (mc_service_name.clone(), 0x10, &mc_request_inner_bytes)
            } else {
                (service_name.clone(), 0x30, &request_inner_bytes)
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            let sync_inner = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: if open_mc_first { 10_000 } else { 15_000 },
                trust_level: first_trust,
                device_key: key_idx,
                service_name: first_svc,
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            }))?;
            build_miconnect_logical_frame(1, 0, first_conn_id, false, &sync_inner)?
        } else {
            Vec::new()
        };

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: local_short_id.unwrap_or_else(|| "442F39E7".to_string()),
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name: if local_device_name.is_empty() {
                    "Linux PC".to_string()
                } else {
                    local_device_name.to_string()
                },
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites { value: 0x0000_1000 }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 256,
            conn_private_data: conn_private_data.clone(),
            request_medium_group: 128,
            network_infos: vec![NetworkInfo {
                medium_type: 256,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            }],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };
        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;

        let mut ctrl_session = XiaomiKcpSession::connect(target_kcp_addr)
            .context("Failed to connect KCP control session to Xiaomi phone")?;
        ctrl_session.send_message(&phys_packet)?;

        let identity_for_hs = identity.clone();
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.clone();
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut mishare_route_requested = !open_mc_first;
        let mut mishare_used_auth_handshake = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut peer_port_endpoint: Option<(u16, u32)> = None;
        let ctrl_start = std::time::Instant::now();
        let ctrl_deadline = ctrl_start + std::time::Duration::from_secs(12);
        let mut got_any_ctrl_packet = false;

        while std::time::Instant::now() < ctrl_deadline && peer_port_endpoint.is_none() {
            if !got_any_ctrl_packet
                && ctrl_start.elapsed() >= std::time::Duration::from_millis(2500)
            {
                bail!("Timed out waiting for initial KCP control response from {target_kcp_addr}");
            }
            let Ok(msg) = ctrl_session.receive_message(std::time::Duration::from_millis(250)) else {
                continue;
            };
            got_any_ctrl_packet = true;
            let payload = if let Ok(tp) = decode_trans_packet(&msg) {
                tp.payload
            } else {
                &msg
            };
            let unsealed_buf;
            let channel_bytes = if let Ok((_dest, false, user_data)) =
                decode_phys_reuse_payload_v2(payload)
            {
                user_data
            } else if let Some(keys) = active_d2d_keys.as_ref() {
                if let Ok((_dest, plaintext)) = decode_connected_raw_payload_v2(payload, keys) {
                    unsealed_buf = plaintext;
                    unsealed_buf.as_slice()
                } else {
                    payload
                }
            } else {
                payload
            };
            if let Ok((PayloadModule::Networking, net_body)) =
                decode_typed_module_payload(channel_bytes)
            {
                if let Ok(exchange) = parse_device_info_exchange(net_body) {
                    if let DeviceInfoExchange::Request { .. } = exchange {
                        if let (Some(dev_info), Some(keys)) =
                            (local_device_info.as_ref(), active_d2d_keys.as_ref())
                        {
                            if let Ok(reply_body) =
                                build_device_info_reply(0, Some(dev_info.clone()))
                            {
                                if let Ok(mod_payload) =
                                    encode_typed_module_payload(PayloadModule::Networking, &reply_body)
                                {
                                    if let Ok(connected) = encode_connected_module_payload_v2(
                                        mc_peer_logical_id,
                                        &mod_payload,
                                        keys,
                                    ) {
                                        if let Ok(tp) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &connected,
                                        ) {
                                            let _ = ctrl_session.send_message(&tp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !mishare_route_requested {
                        mishare_route_requested = true;
                        if let (Some(keys), Some((account_uid, cred))) =
                            (active_d2d_keys.as_ref(), local_cred.as_ref())
                        {
                            if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                keys.seal_outbound(&request_inner_bytes),
                                keys.seal_outbound(cred),
                            ) {
                                let uid_feature =
                                    UidFeatureInfo::for_account_uid(account_uid).ok();
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 15_000,
                                    trust_level: 0x30,
                                    device_key: learned_peer_key_index,
                                    service_name: service_name.clone(),
                                    uid_feature,
                                    encrypted_cred,
                                    field7_unknown: 0,
                                    field8_unknown: encrypted_request,
                                });
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    2,
                                    0,
                                    logi_conn_id,
                                    &sync_info,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                    if let Ok(resp) = ResponseOfPeerPort::decode(proto.payload) {
                        if resp.status == 0 && resp.port > 0 && resp.port <= u32::from(u16::MAX) {
                            peer_port_endpoint = Some((resp.port as u16, resp.server_channel_id));
                            break;
                        }
                    }
                }
            }
            if let Ok(mc) = decode_miconnect_frame(payload) {
                if let Some(v0) = &mc.frame_v0 {
                    let mut all_logi_frames = v0.logi_conn_frames.clone();
                    if let Some(phys) = &v0.phys_conn_frame {
                        if let Some(
                            crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(
                                resp,
                            ),
                        ) = &phys.frame
                        {
                            if !resp.conn_private_data.is_empty() {
                                if let Ok(inner_mc) = decode_miconnect_frame(&resp.conn_private_data) {
                                    if let Some(inner_v0) = inner_mc.frame_v0 {
                                        all_logi_frames.extend(inner_v0.logi_conn_frames);
                                    }
                                }
                            }
                        }
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32
                            && all_logi_frames.is_empty()
                        {
                            if !conn_private_data.is_empty() {
                                if let Ok(pkt) = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                    &conn_private_data,
                                ) {
                                    let _ = ctrl_session.send_message(&pkt);
                                }
                            } else {
                                let first_req_in = if open_mc_first {
                                    &mc_request_inner
                                } else {
                                    &request_inner
                                };
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    1,
                                    0,
                                    first_conn_id,
                                    first_req_in,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            }
                        }
                    }
                    let mishare_local_id: u32 = if open_mc_first { 2 } else { 1 };
                    for logi in &all_logi_frames {
                        let is_mc_frame = open_mc_first
                            && (logi.remote_id == 1 || logi.logi_conn_id == logi_conn_id_mc);
                        let is_mishare_frame = logi.remote_id == mishare_local_id
                            || logi.logi_conn_id == logi_conn_id;
                        if !is_mc_frame && !is_mishare_frame {
                            continue;
                        }
                        if logi.local_id != 0 {
                            if is_mc_frame {
                                mc_peer_logical_id = logi.local_id as u8;
                            } else if is_mishare_frame {
                                peer_logical_id = logi.local_id as u8;
                            }
                        }
                        if let Ok(inner) =
                            decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
                        {
                            match &inner.frame {
                                Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                    if logi.remote_id == 1 && open_mc_first {
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            1,
                                            mc_peer_logical_id,
                                            logi_conn_id_mc,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if resp.status == 0 {
                                            if let (Some(dev_info), Some(keys)) =
                                                (local_device_info.as_ref(), active_d2d_keys.as_ref())
                                            {
                                                if let Ok(req_body) =
                                                    build_device_info_sync(dev_info.clone())
                                                {
                                                    if let Ok(mod_payload) =
                                                        encode_typed_module_payload(
                                                            PayloadModule::Networking,
                                                            &req_body,
                                                        )
                                                    {
                                                        if let Ok(connected) =
                                                            encode_connected_module_payload_v2(
                                                                mc_peer_logical_id,
                                                                &mod_payload,
                                                                keys,
                                                            )
                                                        {
                                                            if let Ok(tp) = encode_trans_packet(
                                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                                &connected,
                                                            ) {
                                                                let _ = ctrl_session.send_message(&tp);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        if resp.status != 0 {
                                            bail!(
                                                "Phone rejected MiShare KCP logical channel (status={})",
                                                resp.status
                                            );
                                        }
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        let local_route_id = if open_mc_first { 2 } else { 1 };
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            local_route_id,
                                            peer_logical_id,
                                            logi_conn_id,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if mishare_used_auth_handshake {
                                            if let (Ok(req_port_pkt), Some(keys)) = (
                                                channel.peer_port_request_protocol(),
                                                active_d2d_keys.as_ref(),
                                            ) {
                                                if let Ok(connected) =
                                                    crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                        peer_logical_id,
                                                        &req_port_pkt,
                                                        keys,
                                                    )
                                                {
                                                    if let Ok(tp) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                        &connected,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&tp);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                    if auth.key_index != 0 {
                                        learned_peer_key_index = auth.key_index;
                                    }
                                    if let Some(hs) = &mut handshake {
                                        if let Ok(Some(reply_data)) =
                                            hs.handle_server_payload(&auth.data)
                                        {
                                            let auth_reply =
                                                auth_handshake_inner_frame(AuthHandshakeFrame {
                                                    key_index: 1,
                                                    data: reply_data,
                                                });
                                            let route_local_id = (logi.remote_id as u8).max(1);
                                            let route_peer_id = (logi.local_id as u8).max(1);
                                            let route_conn_id = logi.logi_conn_id;
                                            if let Ok(frame_bytes) =
                                                encode_protocol_miconnect_frame(
                                                    route_local_id,
                                                    route_peer_id,
                                                    route_conn_id,
                                                    &auth_reply,
                                                    None,
                                                )
                                            {
                                                if let Ok(pkt) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                    &frame_bytes,
                                                ) {
                                                    let _ = ctrl_session.send_message(&pkt);
                                                }
                                            }
                                        }
                                        if hs.phase() == SameAccountClientPhase::Complete {
                                            if let Some(sk) = hs.session_key() {
                                                let keys =
                                                    DirectionalD2dKeys::from_shared_session_key(
                                                        *sk,
                                                    );
                                                let route_local_id = (logi.remote_id as u8).max(1);
                                                let route_peer_id = (logi.local_id as u8).max(1);
                                                let route_conn_id = logi.logi_conn_id;
                                                let req_in = if open_mc_first && route_local_id == 1 {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: mc_service_name.clone(),
                                                        private_data: Vec::new(),
                                                        trust_level: 0x10,
                                                        timeout: 10_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                } else {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: service_name.clone(),
                                                        private_data: channel.connection_private_data_for_app("com.miui.mishare.connectivity"),
                                                        trust_level: 0x30,
                                                        timeout: 15_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                };
                                                if let Ok(frame_bytes) =
                                                    encode_protocol_miconnect_frame(
                                                        route_local_id,
                                                        route_peer_id,
                                                        route_conn_id,
                                                        &req_in,
                                                        Some(&keys),
                                                    )
                                                {
                                                    if let Ok(pkt) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &frame_bytes,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&pkt);
                                                    }
                                                }
                                                active_d2d_keys = Some(keys);
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                    if sync_info.device_key == 0 {
                                        if logi.logi_conn_id == logi_conn_id {
                                            mishare_used_auth_handshake = true;
                                        }
                                        if handshake
                                            .as_ref()
                                            .is_none_or(|hs| hs.phase() != SameAccountClientPhase::NotStarted)
                                        {
                                            handshake = identity_for_hs.as_ref().and_then(|id| {
                                                SameAccountClientHandshake::new(
                                                    id.clone(),
                                                    Vec::new(),
                                                    None,
                                                )
                                                .ok()
                                            });
                                        }
                                        if let Some(hs) = &mut handshake {
                                            if hs.phase() == SameAccountClientPhase::NotStarted {
                                                if let Ok(first_auth) = hs.start() {
                                                    let auth_frame = auth_handshake_inner_frame(
                                                        AuthHandshakeFrame {
                                                            key_index: 1,
                                                            data: first_auth,
                                                        },
                                                    );
                                                    let route_local_id = (logi.remote_id as u8).max(1);
                                                    let route_peer_id = (logi.local_id as u8).max(1);
                                                    let route_conn_id = logi.logi_conn_id;
                                                    if let Ok(frame_bytes) =
                                                        encode_protocol_miconnect_frame(
                                                            route_local_id,
                                                            route_peer_id,
                                                            route_conn_id,
                                                            &auth_frame,
                                                            None,
                                                        )
                                                    {
                                                        if let Ok(pkt) = encode_trans_packet(
                                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                            &frame_bytes,
                                                        ) {
                                                            let _ = ctrl_session.send_message(&pkt);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                    bail!(
                                        "目标设备关闭了隔空互传 KCP 通道 (code={})",
                                        disc.reason
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let (data_port, server_channel_id) = peer_port_endpoint
            .context("Timed out waiting for ResponseOfPeerPort on MiShare KCP control channel")?;
        let data_addr = std::net::SocketAddr::new(target_kcp_addr.ip(), data_port);
        info!(%data_addr, server_channel_id, "Connecting MiShare KCP data session to phone");
        let mut data_session = XiaomiKcpSession::connect(data_addr)
            .context("Failed to connect MiShare KCP data session")?;
        data_session.send_message(&build_negotiation_request(server_channel_id))?;
        let neg_reply = data_session.receive_message(std::time::Duration::from_secs(10))?;
        parse_negotiation_response(&neg_reply, server_channel_id)?;

        let now_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let file_id = "1".to_string();
        let req_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: if local_device_name.is_empty() {
                    "Linux PC".to_string()
                } else {
                    local_device_name.to_string()
                },
                job_id: transfer_id.to_string(),
                thumbnail: Vec::new(),
                file_info: vec![MiShareFileInfo {
                    name: file_name.clone(),
                    size: file_size,
                    id: file_id.clone(),
                    hash: sha256_hash,
                    mime_type: mime_type.clone(),
                    create_time: now_sec,
                    modify_time: now_sec,
                    thumb: Vec::new(),
                    is_support: true,
                    thumb_info: Vec::new(),
                }],
                action: String::new(),
                android_action: String::new(),
                extend_param: String::new(),
                text: String::new(),
                pkg_name: "com.miui.mishare.connectivity".to_string(),
                title: String::new(),
                sub_title: String::new(),
                param: String::new(),
                version: 1,
                action_v2: String::new(),
                link: String::new(),
            }
            .encode_to_vec(),
            version: 1,
        }
        .encode_to_vec();
        for frag in encode_encrypted_fragments(
            &wrap_packet_bytes(&req_proto)?,
            &transport_key,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.send_message(&frag)?;
        }

        // Wait up to 30s for user acceptance on phone (FileSendRequestResponse tag = 2)
        let accept_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if std::time::Instant::now() >= accept_deadline {
                bail!("等待手机确认接收超时");
            }
            let pkt = receive_encrypted_business_packet(
                &mut data_session,
                &transport_key,
                std::time::Duration::from_secs(5),
            )?;
            let inner = unwrap_packet_bytes(&pkt)?;
            let proto = MiShareFileSendProtocol::decode(inner)?;
            if proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                let resp = MiShareFileSendRequestResponse::decode(&proto.body[..])?;
                if resp.reject_reason != 0 {
                    bail!("手机拒绝了隔空互传请求 (reject_reason={})", resp.reject_reason);
                }
                break;
            } else if let Some(reply_bytes) = try_handle_mishare_control_frame(inner) {
                for frag in encode_encrypted_fragments(
                    &wrap_packet_bytes(&reply_bytes)?,
                    &transport_key,
                    CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                )? {
                    data_session.send_message(&frag)?;
                }
            }
        }

        // Send Packet::FromFile metadata and stream chunks
        let file_meta = wrap_packet_file_metadata_with_tag(
            file_bytes.len(),
            &mime_type,
            &file_name,
            &file_id,
        )?;
        for frag in
            encode_encrypted_fragments(&file_meta, &transport_key, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?
        {
            data_session.send_message(&frag)?;
        }
        let control = receive_encrypted_business_packet(
            &mut data_session,
            &transport_key,
            std::time::Duration::from_secs(10),
        )?;
        parse_file_stream_accept(&control)?;

        let mut offset = 0usize;
        for chunk in file_bytes.chunks(CHANNEL_FILE_DATA_CHUNK_LEN) {
            let block = wrap_file_stream_data(0, offset, chunk)?;
            for frag in
                encode_encrypted_fragments(&block, &transport_key, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?
            {
                data_session.send_message(&frag)?;
            }
            data_session.wait_send_drained(std::time::Duration::from_secs(30))?;
            offset += chunk.len();
            self.update_outbound_progress(transfer_id, offset as i64, false);
        }
        let completed = crate::continuity::channel_rpc::wrap_file_stream_state(0, 3, 0xffff);
        for frag in
            encode_encrypted_fragments(&completed, &transport_key, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?
        {
            data_session.send_message(&frag)?;
        }
        data_session.wait_send_drained(std::time::Duration::from_secs(30))?;
        let finish_control = receive_encrypted_business_packet(
            &mut data_session,
            &transport_key,
            std::time::Duration::from_secs(15),
        )?;
        parse_file_stream_success(&finish_control)?;
        let comp_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE,
            body: MiShareFileSendComplete {
                request_id: 1,
                job_id: transfer_id.to_string(),
            }
            .encode_to_vec(),
            version: 1,
        }
        .encode_to_vec();
        for frag in encode_encrypted_fragments(
            &wrap_packet_bytes(&comp_proto)?,
            &transport_key,
            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        )? {
            data_session.send_message(&frag)?;
        }
        let _ = data_session.wait_send_drained(std::time::Duration::from_secs(5));
        let _ = receive_encrypted_business_packet(
            &mut data_session,
            &transport_key,
            std::time::Duration::from_millis(2500),
        );
        let _ = data_session.wait_send_drained(std::time::Duration::from_millis(300));
        std::thread::sleep(std::time::Duration::from_millis(200));
        self.update_outbound_progress(transfer_id, file_size, true);
        self.get_progress(transfer_id)
            .ok_or_else(|| anyhow::anyhow!("MiShare transfer progress missing"))
    }
    /// Connect to target peer and stream a local file over MiShare protocol.
    pub async fn send_file_to_peer(
        &self,
        target_addr: std::net::SocketAddr,
        file_path: &Path,
        transfer_id: Option<&str>,
    ) -> Result<TransferProgress> {
        let transfer_id = transfer_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let meta = Self::prepare_outbound_meta(file_path, &transfer_id)?;
        let file_name = meta.file_name.clone();
        let total_chunks = meta.total_chunks;
        let chunk_size = meta.chunk_size as usize;

        info!(%target_addr, %transfer_id, file = %file_name, "Connecting to MiShare peer for outbound transfer");
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::TcpStream::connect(target_addr),
        )
        .await
        .context("Connection to target peer timed out")?
        .context("Failed to connect to target peer")?;

        // Track initial progress
        let initial_progress = TransferProgress {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            total_bytes: meta.file_size,
            transferred_bytes: 0,
            total_chunks,
            received_chunks: 0,
            is_complete: false,
            start_time_ms: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            is_inbound: Some(false),
            peer_device_name: String::new(),
            transport_channel: "Wi-Fi".to_string(),
            local_path: file_path.to_string_lossy().into_owned(),
        };
        self.active_progress.write().unwrap().insert(transfer_id.clone(), initial_progress);

        // 1. Send FileTransferMetaRequest
        let meta_bytes = meta.encode_to_vec();
        super::protocol::write_framed_message(&mut stream, super::protocol::MSG_TYPE_META_REQUEST, &meta_bytes).await?;

        // 2. Read FileTransferMetaResponse
        let (resp_type, resp_bytes) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::protocol::read_framed_message(&mut stream),
        )
        .await
        .context("Timeout awaiting FileTransferMetaResponse")??;

        if resp_type != super::protocol::MSG_TYPE_META_RESPONSE {
            bail!("Expected FileTransferMetaResponse, got msg_type={resp_type}");
        }
        let resp = FileTransferMetaResponse::decode(&resp_bytes)?;
        if !resp.accepted {
            bail!("Peer rejected file transfer: {}", resp.reject_reason);
        }

        // 3. Stream all chunks
        for chunk_idx in 0..total_chunks {
            let (data, is_last) = Self::read_outbound_chunk(file_path, chunk_idx, chunk_size)?;
            let chunk_len = data.len() as i64;
            let chunk_hash = FileChunkPacket::compute_hash(&data);
            let packet = FileChunkPacket {
                transfer_id: transfer_id.clone(),
                chunk_index: chunk_idx,
                chunk_data: data,
                chunk_hash,
                is_last_chunk: is_last,
            };

            let packet_bytes = packet.encode_to_vec();
            super::protocol::write_framed_message(&mut stream, super::protocol::MSG_TYPE_CHUNK_PACKET, &packet_bytes).await?;

            // Read Ack
            let (ack_type, ack_bytes) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                super::protocol::read_framed_message(&mut stream),
            )
            .await
            .context("Timeout awaiting chunk ack")??;

            if ack_type != super::protocol::MSG_TYPE_CHUNK_ACK {
                bail!("Expected FileChunkAck, got msg_type={ack_type}");
            }
            let ack = FileChunkAck::decode(&ack_bytes)?;
            if !ack.success {
                bail!("Peer reported chunk {} failed", chunk_idx);
            }

            // Update progress
            let mut pmap = self.active_progress.write().unwrap();
            if let Some(p) = pmap.get_mut(&transfer_id) {
                p.received_chunks = chunk_idx + 1;
                p.transferred_bytes += chunk_len;
                if is_last || chunk_idx + 1 == total_chunks {
                    p.is_complete = true;
                }
            }
        }

        info!(%transfer_id, file = %file_name, "MiShare outbound transfer completed successfully");
        crate::host::notify::mishare_sent(&file_name, Some(&target_addr.to_string()), Some(file_path));

        let final_prog = self.get_progress(&transfer_id).ok_or_else(|| anyhow::anyhow!("Transfer state missing"))?;
        Ok(final_prog)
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

fn infer_mime_type(path: &Path) -> &'static str {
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

impl InterconnectService for FileTransferEngine {
    fn service_name(&self) -> &'static str {
        "CrossFileShare"
    }

    fn service_mask(&self) -> u32 {
        service_mask::FILE_TRANSFER
    }

    async fn on_start(&self) -> Result<()> {
        info!("CrossFileShare (MiShare) service started");
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        _transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(peer_id, "Transport ready for CrossFileShare");
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        debug!(
            peer_id,
            bytes = payload.len(),
            "CrossFileShare payload received"
        );
        // Try decoding as MetaRequest or ChunkPacket
        if let Ok(meta) = FileTransferMetaRequest::decode(payload) {
            let _ = self.accept_inbound(meta);
        } else if let Ok(chunk) = FileChunkPacket::decode(payload) {
            let _ = self.process_chunk(chunk);
        }
        Ok(())
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        debug!(peer_id, "CrossFileShare peer connection closed");
    }

    async fn on_stop(&self) -> Result<()> {
        info!("CrossFileShare (MiShare) service stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_prepare_and_process_chunks() {
        let temp_dir = std::env::temp_dir().join(format!("mishare_test_{}", uuid::Uuid::new_v4()));
        let source_file = temp_dir.join("test_file.bin");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let test_data = vec![0x42u8; 1_500_000]; // 1.5 MB
        std::fs::write(&source_file, &test_data).unwrap();

        let download_dir = temp_dir.join("downloads");
        let engine = FileTransferEngine::new(&download_dir);

        let meta = FileTransferEngine::prepare_outbound_meta(&source_file, "transfer-123").unwrap();
        assert_eq!(meta.file_size, 1_500_000);
        assert_eq!(meta.total_chunks, 3); // 512KB chunks: 512KB + 512KB + 476KB

        let resp = engine.accept_inbound(meta.clone()).unwrap();
        assert!(resp.accepted);

        for idx in 0..meta.total_chunks {
            let (chunk_bytes, is_last) = FileTransferEngine::read_outbound_chunk(&source_file, idx, meta.chunk_size as usize).unwrap();
            let chunk_hash = FileChunkPacket::compute_hash(&chunk_bytes);
            let packet = FileChunkPacket {
                transfer_id: "transfer-123".to_string(),
                chunk_index: idx,
                chunk_data: chunk_bytes,
                chunk_hash,
                is_last_chunk: is_last,
            };
            let ack = engine.process_chunk(packet).unwrap();
            assert!(ack.success);
        }

        let received_file = download_dir.join("test_file.bin");
        assert!(received_file.exists());
        let received_data = std::fs::read(received_file).unwrap();
        assert_eq!(received_data, test_data);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn test_tcp_stream_transfer_end_to_end() {
        let temp_dir = std::env::temp_dir().join(format!("mishare_e2e_{}", uuid::Uuid::new_v4()));
        let source_file = temp_dir.join("source_document.txt");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let sample_content = "Open Mi-Interconnect for Linux High-Speed File Transfer Engine 🚀\n".repeat(2000);
        std::fs::write(&source_file, sample_content.as_bytes()).unwrap();

        let download_dir = temp_dir.join("downloads");
        let server_engine = Arc::new(FileTransferEngine::new(&download_dir));

        let port = server_engine.clone().start_tcp_listener(std::net::SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let target_addr = std::net::SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), port);

        let client_engine = FileTransferEngine::new(temp_dir.join("client_down"));
        let progress = client_engine.send_file_to_peer(target_addr, &source_file, None).await.unwrap();

        assert!(progress.is_complete);
        assert_eq!(progress.transferred_bytes, sample_content.len() as i64);

        let received_path = download_dir.join("source_document.txt");
        assert!(received_path.exists());
        let received_content = std::fs::read_to_string(received_path).unwrap();
        assert_eq!(received_content, sample_content);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn test_express_channel_stream_transfer_end_to_end() {
        let temp_dir = std::env::temp_dir().join(format!("mishare_express_e2e_{}", uuid::Uuid::new_v4()));
        let source_file = temp_dir.join("express_payload.bin");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let sample_content = vec![0x5Au8; 300_000]; // spans 3 x 128KiB Streamlets
        std::fs::write(&source_file, &sample_content).unwrap();

        let download_dir = temp_dir.join("downloads");
        let server_engine = Arc::new(FileTransferEngine::new(&download_dir));
        let port = server_engine
            .clone()
            .start_tcp_listener(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let target_addr = std::net::SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), port);

        let client_engine = FileTransferEngine::new(temp_dir.join("client_down"));
        let progress = client_engine
            .send_file_via_express_channel(target_addr, &source_file, None)
            .await
            .unwrap();

        assert!(progress.is_complete);
        assert_eq!(progress.transferred_bytes, sample_content.len() as i64);

        let received_path = download_dir.join("express_payload.bin");
        assert!(received_path.exists());
        let received_bytes = std::fs::read(received_path).unwrap();
        assert_eq!(received_bytes, sample_content);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[tokio::test]
    async fn pc_http_serves_registered_task_over_real_socket() {
        use super::super::pc_http::{PcFileEntry, PcTask, TaskState};

        let temp_dir = std::env::temp_dir().join(format!(
            "clipboard-sync-pc-engine-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let payload_path = temp_dir.join("note.txt");
        std::fs::write(&payload_path, b"engine-payload").unwrap();

        let engine = std::sync::Arc::new(FileTransferEngine::new(temp_dir.join("downloads")));
        engine
            .register_pc_task(PcTask::new(
                "task-9",
                "user-9",
                vec![PcFileEntry {
                    name: "note.txt".into(),
                    size: 14,
                    id: "f-1".into(),
                    md5: String::new(),
                    file_type: 1,
                    path: "/sdcard/note.txt".into(),
                    local_path: Some(payload_path),
                    mime_type: "text/plain".into(),
                }],
            ))
            .unwrap();
        assert_eq!(
            engine.register_pc_task(PcTask::new("other", "user-9", Vec::new())),
            Err(super::super::pc_http::TASK_BUSY_CODE)
        );
        engine.set_pc_thumbnail("task-9", vec![1, 2]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let engine_for_server = engine.clone();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, peer) = listener.accept().await.unwrap();
                engine_for_server
                    .handle_inbound_pc_http_request(&mut stream, peer)
                    .await
                    .unwrap();
            }
        });

        let exchange = |request: String| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            response
        };

        let fileinfo = exchange(
            "GET /api/1.0/fileinfo?user=user-9&task=task-9 HTTP/1.1\r\nHost: x\r\n\r\n".into(),
        )
        .await;
        let body = String::from_utf8_lossy(&fileinfo);
        assert!(body.starts_with("HTTP/1.1 200 OK"));
        assert!(body.contains("\"id\":\"f-1\""));

        let file = exchange(
            "GET /api/1.0/file?user=user-9&task=task-9&id=f-1 HTTP/1.1\r\nHost: x\r\n\r\n".into(),
        )
        .await;
        let text = String::from_utf8_lossy(&file);
        assert!(text.contains("Content-Type: text/plain"));
        assert!(text.ends_with("engine-payload"));

        let thumbnail = exchange(
            "GET /thumbnail?taskId=task-9 HTTP/1.1\r\nHost: x\r\n\r\n".into(),
        )
        .await;
        assert!(String::from_utf8_lossy(&thumbnail).contains("application/octet-stream"));

        let complete = exchange(
            "POST /api/1.0/taskcomplete?user=user-9&task=task-9 HTTP/1.1\r\nHost: x\r\nContent-Length: 8\r\n\r\n{\"code\":0}".into(),
        )
        .await;
        assert!(String::from_utf8_lossy(&complete).starts_with("HTTP/1.1 200 OK"));
        assert_eq!(engine.pc_task_state("task-9"), Some(TaskState::Completed));

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn transfer_policy_can_reject_and_report_sessions() {
        use super::super::protocol::{
            set_transfer_policy, MiShareFileSendProtocol, MiShareFileSendRequest,
            MiShareFileInfo, TransferPolicy, MISHARE_TAG_FILE_SEND_REQUEST,
            REJECT_REASON_TASK_BUSY,
        };
        use prost::Message;
        use std::sync::Arc;

        struct BusyPolicy;
        impl TransferPolicy for BusyPolicy {
            fn decide_send_request(
                &self,
                _request: &MiShareFileSendRequest,
            ) -> super::super::protocol::SendRequestDecision {
                super::super::protocol::SendRequestDecision::Reject(REJECT_REASON_TASK_BUSY)
            }
            fn session_count(&self) -> i32 {
                3
            }
        }

        set_transfer_policy(Arc::new(BusyPolicy));
        let request = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: "Xiaomi 17".into(),
                job_id: "job-1".into(),
                thumbnail: Vec::new(),
                file_info: vec![MiShareFileInfo {
                    name: "a.bin".into(),
                    size: 4,
                    id: "1".into(),
                    hash: String::new(),
                    mime_type: "application/octet-stream".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
            version: 1,
        };
        let response = super::super::protocol::try_handle_mishare_control_frame(
            &request.encode_to_vec(),
        )
        .unwrap();
        let response = MiShareFileSendProtocol::decode(&response[..]).unwrap();
        let decoded =
            super::super::protocol::MiShareFileSendRequestResponse::decode(&response.body[..])
                .unwrap();
        assert_eq!(decoded.reject_reason, REJECT_REASON_TASK_BUSY);

        set_transfer_policy(Arc::new(super::super::protocol::DefaultTransferPolicy));
    }

    #[tokio::test]
    async fn pc_websocket_negotiates_and_acks_status() {
        use super::super::pc_http::{
            ws_accept_key, ws_decode_frame, ws_parse, TaskState,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp_dir = std::env::temp_dir().join(format!(
            "clipboard-sync-pc-ws-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("frame.bin");
        std::fs::write(&path, b"ws-payload").unwrap();

        let engine = std::sync::Arc::new(FileTransferEngine::new(temp_dir.join("downloads")));
        let mut task = super::super::pc_http::PcTask::new(
            "task-ws",
            "user-ws",
            vec![super::super::pc_http::PcFileEntry {
                name: "frame.bin".into(),
                size: 10,
                id: "f1".into(),
                md5: String::new(),
                file_type: 1,
                path: "/sdcard/frame.bin".into(),
                local_path: Some(path),
                mime_type: "application/octet-stream".into(),
            }],
        );
        task.sender_id = "linux-1".into();
        task.sender_name = "Linux PC".into();
        engine.register_pc_task(task).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let engine_for_server = engine.clone();
        let server = tokio::spawn(async move {
            let (mut stream, peer) = listener.accept().await.unwrap();
            engine_for_server
                .handle_inbound_pc_http_request(&mut stream, peer)
                .await
                .unwrap();
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /websocket HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();

        // Read the HTTP handshake and `versionNegotiation`, ACK it, then read `sendRequest`.
        let mut buffer = vec![0u8; 4096];
        let mut collected = Vec::new();
        let mut frames = Vec::new();
        while frames.is_empty() {
            let read = client.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            collected.extend_from_slice(&buffer[..read]);
            if let Some(index) = collected.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&collected[..index]).to_string();
                let key = "dGhlIHNhbXBsZSBub25jZQ==";
                assert!(header.contains(&format!("Sec-WebSocket-Accept: {}", ws_accept_key(key))));
                collected.drain(..index + 4);
            }
            while let Some((opcode, payload, consumed)) = ws_decode_frame(&collected).unwrap() {
                collected.drain(..consumed);
                assert_eq!(opcode, 1);
                frames.push(String::from_utf8(payload).unwrap());
            }
        }
        assert!(frames[0].starts_with("action:0:versionNegotiation?"));

        let write_client_frame = |_client: &mut tokio::net::TcpStream, text: &str| {
            let payload = text.as_bytes();
            let mut frame = vec![0x81];
            assert!(payload.len() < 126);
            frame.push(0x80 | payload.len() as u8);
            frame.extend_from_slice(&[0, 0, 0, 0]);
            frame.extend_from_slice(payload);
            frame
        };
        let ack_v = write_client_frame(
            &mut client,
            "ack:0:versionNegotiation?{\"version\":1,\"threadLimit\":5}",
        );
        client.write_all(&ack_v).await.unwrap();

        while frames.len() < 2 {
            let read = client.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            collected.extend_from_slice(&buffer[..read]);
            while let Some((opcode, payload, consumed)) = ws_decode_frame(&collected).unwrap() {
                collected.drain(..consumed);
                assert_eq!(opcode, 1);
                frames.push(String::from_utf8(payload).unwrap());
            }
        }
        assert!(frames[1].starts_with("action:1:sendRequest?"));
        assert!(frames[1].contains("\"taskId\":\"task-ws\""));

        // Client ACKs sendRequest, then reports completion.
        for text in [
            "ack:1:sendRequest",
            "action:9:status?{\"taskId\":\"task-ws\",\"type\":1}",
        ] {
            let frame = write_client_frame(&mut client, text);
            client.write_all(&frame).await.unwrap();
        }
        // The server ACKs the status action.
        let mut ack = Vec::new();
        loop {
            let read = client.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            ack.extend_from_slice(&buffer[..read]);
            if let Some((_, payload, _)) = ws_decode_frame(&ack).unwrap() {
                let message = ws_parse(&String::from_utf8(payload).unwrap()).unwrap();
                assert!(message.ack);
                assert_eq!(message.seq, 9);
                assert_eq!(message.name, "status");
                break;
            }
        }
        assert_eq!(engine.pc_task_state("task-ws"), Some(TaskState::Completed));

        drop(client);
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn pc_push_client_receives_send_request_and_downloads() {
        let temp_dir = std::env::temp_dir().join(format!(
            "clipboard-sync-pc-push-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let source = temp_dir.join("push.bin");
        std::fs::write(&source, b"push-payload").unwrap();

        let engine = std::sync::Arc::new(FileTransferEngine::new(temp_dir.join("downloads")));
        let mut task = super::super::pc_http::PcTask::new(
            "push-task",
            "user-push",
            vec![super::super::pc_http::PcFileEntry {
                name: "push.bin".into(),
                size: 12,
                id: "p1".into(),
                md5: String::new(),
                file_type: 1,
                path: "/sdcard/push.bin".into(),
                local_path: Some(source),
                mime_type: "application/octet-stream".into(),
            }],
        );
        task.sender_id = "phone-1".into();
        task.sender_name = "Xiaomi 17".into();
        engine.register_pc_task(task).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let engine = engine.clone();
            tokio::spawn(async move {
                for _ in 0..2 {
                    let (mut stream, peer) = listener.accept().await.unwrap();
                    let engine = engine.clone();
                    tokio::spawn(async move {
                        let _ = engine.handle_inbound_pc_http_request(&mut stream, peer).await;
                    });
                }
            })
        };

        let dest = temp_dir.join("received");
        let received =
            super::super::pc_http::PcPushClient::receive_one(addr, &dest).await.unwrap();
        assert_eq!(received.file_name, "push.bin");
        assert_eq!(std::fs::read(&received.path).unwrap(), b"push-payload");
        assert_eq!(received.size, 12);

        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
