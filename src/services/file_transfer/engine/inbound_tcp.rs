//! MiShare 入站 TCP 监听、ExpressChannel 入站流与旧版 PC HTTP/WebSocket 协议处理。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use super::protocol::{FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse};
use super::{
    format_bytes_human, unique_destination_path, FileTransferEngine, TransferProgress,
    DEFAULT_EXPRESS_INFLIGHT_BYTES,
};

/// 固定端口 Express 入站有界写盘命令通道容量。
const EXPRESS_WRITE_CHANNEL_CAPACITY: usize = 8;

/// 固定端口 Express 入站流的字节覆盖区间跟踪器。
///
/// 维护有序、互不重叠且已合并的半开区间 `[start, end)`，用于校验分块边界、
/// 精确统计不重复覆盖字节数，并仅在完整覆盖 `[0, total_bytes)` 时判定字节收齐。
#[derive(Debug, Clone)]
struct StreamCoverageTracker {
    total_bytes: u64,
    ranges: Vec<(u64, u64)>,
    covered_bytes: u64,
}

impl StreamCoverageTracker {
    fn new(total_bytes: u64) -> Self {
        Self {
            total_bytes,
            ranges: Vec::new(),
            covered_bytes: 0,
        }
    }

    /// 校验分块偏移与范围并合并覆盖区间。
    ///
    /// 拒绝负偏移；`total_bytes > 0` 时拒绝 `offset + len > total_bytes`。
    fn record_chunk(&mut self, offset: i64, len: usize) -> Result<()> {
        if offset < 0 {
            bail!("Express 分块偏移为负数: {offset}");
        }
        let start = offset as u64;
        let end = start
            .checked_add(len as u64)
            .ok_or_else(|| anyhow::anyhow!("Express 分块范围溢出"))?;
        if self.total_bytes > 0 && end > self.total_bytes {
            bail!(
                "Express 分块超出声明长度: [{start}, {end}) > {}",
                self.total_bytes
            );
        }
        if start == end {
            return Ok(());
        }

        let mut new_start = start;
        let mut new_end = end;
        let mut first_idx = self.ranges.len();
        let mut last_idx = 0usize;
        let mut merged_any = false;
        let mut removed_len = 0u64;

        for (idx, &(rs, re)) in self.ranges.iter().enumerate() {
            if re < start {
                continue;
            }
            if rs > end {
                if !merged_any {
                    first_idx = idx;
                }
                break;
            }
            if !merged_any {
                first_idx = idx;
                merged_any = true;
            }
            last_idx = idx + 1;
            new_start = new_start.min(rs);
            new_end = new_end.max(re);
            removed_len += re - rs;
        }

        if merged_any {
            self.ranges
                .splice(first_idx..last_idx, std::iter::once((new_start, new_end)));
        } else {
            self.ranges.insert(first_idx, (new_start, new_end));
        }
        self.covered_bytes = self.covered_bytes - removed_len + (new_end - new_start);
        Ok(())
    }

    fn covered_bytes(&self) -> u64 {
        self.covered_bytes
    }

    /// 仅当声明长度为 0，或已覆盖区间精确收敛为唯一区间 `[0, total_bytes)` 时返回 `true`。
    fn is_complete(&self) -> bool {
        self.total_bytes == 0
            || (self.ranges.len() == 1 && self.ranges[0] == (0, self.total_bytes))
    }
}

/// 固定端口 Express 写盘线程接收的顺序写盘命令。
enum ExpressWriteCmd {
    WriteChunk {
        offset: i64,
        data: Vec<u8>,
        /// 写盘完成后随命令丢弃，自动归还在途字节许可。
        _byte_permit: tokio::sync::OwnedSemaphorePermit,
    },
    Finish {
        reply: tokio::sync::oneshot::Sender<Result<ExpressFinishOutcome>>,
    },
    Abort,
}

/// Express 写盘线程提交成功后的落盘结果。
struct ExpressFinishOutcome {
    final_path: PathBuf,
}

/// 单条活跃 Express 入站流的异步侧句柄；所有同步磁盘 I/O 均由独立阻塞写盘任务串行执行。
struct ExpressInboundStream {
    transfer_id: String,
    file_name: String,
    total_bytes: i64,
    coverage: StreamCoverageTracker,
    cmd_tx: tokio::sync::mpsc::Sender<ExpressWriteCmd>,
    abort_flag: Arc<AtomicBool>,
    writer_handle: tokio::task::JoinHandle<Result<()>>,
}

/// 通知写盘线程立即中止并等待其退出、释放文件句柄并清理 `.part` 临时文件。
async fn abort_express_writer(st: ExpressInboundStream) {
    st.abort_flag.store(true, Ordering::Release);
    let _ = st.cmd_tx.try_send(ExpressWriteCmd::Abort);
    drop(st.cmd_tx);
    let _ = st.writer_handle.await;
}

/// 在独立后台阻塞任务中提取动态照片附属视频；提取失败仅记日志，不影响主文件结果。
fn run_express_postprocess(path: &Path) {
    #[cfg(test)]
    test_hooks::before_postprocess(path);

    let extracted = super::super::media_converter::postprocess_received_file(path);
    debug!(
        path = %path.display(),
        extracted = ?extracted,
        "Express 后台媒体后处理完成"
    );

    #[cfg(test)]
    test_hooks::after_postprocess(path);
}

/// 写入端阻塞线程主循环：负责建目录、建 `.part`、顺序写盘、流式/回读 SHA-256 校验与原子提交。
#[allow(clippy::too_many_arguments)]
fn run_express_writer_blocking(
    download_dir: PathBuf,
    safe_name: String,
    stream_id: i32,
    total_bytes: u64,
    expected_sha256: Option<String>,
    writer_permit: tokio::sync::OwnedSemaphorePermit,
    abort_flag: Arc<AtomicBool>,
    init_tx: tokio::sync::oneshot::Sender<Result<PathBuf>>,
    mut cmd_rx: tokio::sync::mpsc::Receiver<ExpressWriteCmd>,
) -> Result<()> {
    let _writer_permit = writer_permit;

    let init_res = (|| -> Result<(tempfile::NamedTempFile, PathBuf)> {
        std::fs::create_dir_all(&download_dir).context("创建下载目录失败")?;
        let display_path = unique_destination_path(&download_dir.join(&safe_name));
        let mut temp_file = tempfile::Builder::new()
            .prefix(&format!(".{safe_name}.express_{stream_id}_"))
            .suffix(".part")
            .tempfile_in(&download_dir)
            .context("创建 Express 临时文件失败")?;
        if total_bytes > 0 {
            temp_file
                .as_file_mut()
                .set_len(total_bytes)
                .context("预分配 Express 临时文件长度失败")?;
        }
        Ok((temp_file, display_path))
    })();

    let mut temp_file = match init_res {
        Ok((temp_file, display_path)) => {
            if init_tx.send(Ok(display_path)).is_err() {
                // 丢弃 NamedTempFile 自动清理 `.part` 临时文件。
                return Ok(());
            }
            temp_file
        }
        Err(err) => {
            let msg = format!("{err:#}");
            let _ = init_tx.send(Err(anyhow::anyhow!(msg.clone())));
            bail!("{msg}");
        }
    };

    let mut coverage = StreamCoverageTracker::new(total_bytes);
    let mut sequential_hasher: Option<(u64, Sha256)> =
        expected_sha256.as_ref().map(|_| (0u64, Sha256::new()));
    let mut file_cursor: u64 = 0;
    let mut fatal_err: Option<anyhow::Error> = None;

    while let Some(cmd) = cmd_rx.blocking_recv() {
        if abort_flag.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            ExpressWriteCmd::Abort => {
                break;
            }
            ExpressWriteCmd::WriteChunk {
                offset,
                data,
                _byte_permit,
            } => {
                let write_res: Result<()> = (|| {
                    coverage.record_chunk(offset, data.len())?;
                    #[cfg(test)]
                    test_hooks::on_before_write_chunk(&download_dir)?;

                    let file = temp_file.as_file_mut();
                    let target_offset = offset as u64;
                    if target_offset != file_cursor {
                        file.seek(SeekFrom::Start(target_offset))
                            .context("定位 Express 临时文件写偏移失败")?;
                        file_cursor = target_offset;
                    }
                    file.write_all(&data).context("写入 Express 文件分块失败")?;
                    file_cursor += data.len() as u64;

                    // 仅在严格从 expected_offset 连续无重叠写入时同步累计摘要；
                    // 一旦出现乱序、空洞、重复或重叠立即放弃流式摘要，提交时回退文件回读。
                    if let Some((expected_offset, hasher)) = sequential_hasher.as_mut() {
                        if target_offset == *expected_offset {
                            hasher.update(&data);
                            *expected_offset += data.len() as u64;
                        } else {
                            sequential_hasher = None;
                        }
                    }
                    Ok(())
                })();

                // 显式释放分块缓冲与在途字节许可，及时解除上游反压。
                drop(data);
                drop(_byte_permit);

                if let Err(err) = write_res {
                    fatal_err = Some(err);
                    break;
                }
            }
            ExpressWriteCmd::Finish { reply } => {
                let verify_res: Result<()> = (|| {
                    if !coverage.is_complete() {
                        bail!(
                            "Express 文件字节未完整覆盖: 已覆盖 {} / 期望 {}",
                            coverage.covered_bytes(),
                            total_bytes
                        );
                    }
                    let file = temp_file.as_file_mut();
                    file.flush().context("刷新 Express 临时文件失败")?;

                    if let Some(expected) = expected_sha256.as_deref() {
                        let actual = match sequential_hasher.take() {
                            Some((hashed_len, hasher)) if hashed_len == total_bytes => {
                                #[cfg(test)]
                                test_hooks::record_streaming_hash_hit(&download_dir);
                                hex::encode(hasher.finalize())
                            }
                            _ => {
                                #[cfg(test)]
                                test_hooks::record_fallback_hash_read(&download_dir);
                                file.seek(SeekFrom::Start(0))
                                    .context("回读 Express 临时文件定位失败")?;
                                let mut hasher = Sha256::new();
                                let mut buf = vec![0u8; 64 * 1024];
                                loop {
                                    let n = file
                                        .read(&mut buf)
                                        .context("回读 Express 临时文件计算摘要失败")?;
                                    if n == 0 {
                                        break;
                                    }
                                    hasher.update(&buf[..n]);
                                }
                                hex::encode(hasher.finalize())
                            }
                        };
                        if !actual.eq_ignore_ascii_case(expected) {
                            bail!("SHA-256 校验失败");
                        }
                    }
                    Ok(())
                })();

                if let Err(err) = verify_res {
                    let msg = format!("{err:#}");
                    let _ = reply.send(Err(anyhow::anyhow!(msg.clone())));
                    // 丢弃 temp_file 自动删除 `.part`。
                    return Err(anyhow::anyhow!(msg));
                }

                #[cfg(test)]
                test_hooks::on_before_finish_commit(&download_dir);

                // 提交前再次检查中止标志：若已取消则直接退出并由 temp_file 自动删除 `.part`。
                if abort_flag.load(Ordering::Acquire) {
                    return Ok(());
                }

                // 转为 TempPath 以先关闭 OS 文件句柄（兼容 Windows NTFS 句柄锁定语义），
                // 再使用 `persist_noclobber` 原子占位，杜绝并发同名文件互相覆盖。
                let mut pending = temp_file.into_temp_path();
                let mut committed = None;
                for candidate in super::destination_candidates(&download_dir.join(&safe_name)) {
                    match pending.persist_noclobber(&candidate) {
                        Ok(()) => {
                            committed = Some(candidate);
                            break;
                        }
                        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                            pending = err.path;
                        }
                        Err(err) => {
                            let err = anyhow::Error::new(err.error)
                                .context("重命名 Express 临时文件失败");
                            let msg = format!("{err:#}");
                            let _ = reply.send(Err(anyhow::anyhow!(msg.clone())));
                            return Err(anyhow::anyhow!(msg));
                        }
                    }
                }
                let Some(committed) = committed else {
                    let msg = "无法为 Express 接收文件分配唯一目标路径".to_string();
                    let _ = reply.send(Err(anyhow::anyhow!(msg.clone())));
                    bail!("{msg}");
                };

                // 提交后立即复核中止标志，避免取消竞态残留已落盘文件。
                if abort_flag.load(Ordering::Acquire) {
                    let _ = std::fs::remove_file(&committed);
                    return Ok(());
                }

                if reply
                    .send(Ok(ExpressFinishOutcome {
                        final_path: committed.clone(),
                    }))
                    .is_err()
                {
                    // 接收端已因取消或停机释放通道，立即删除刚提交的目标文件。
                    let _ = std::fs::remove_file(&committed);
                }
                return Ok(());
            }
        }
    }

    // 退出时 NamedTempFile 自动清理尚未提交的 `.part` 临时文件。
    match fatal_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// 不消费任何后续协议字节；非阻塞 peek 只在操作系统已报告 EOF 或连接错误时拒绝确认。
fn tcp_confirmation_alive(stream: &tokio::net::TcpStream) -> bool {
    let mut byte = [std::mem::MaybeUninit::<u8>::uninit(); 1];
    match socket2::SockRef::from(stream).peek(&mut byte) {
        Ok(n) => n > 0,
        Err(error) => matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted),
    }
}

impl FileTransferEngine {
    /// 根据共享速率协调器建议动态调整 TCP 套接字接收缓冲（`SO_RCVBUF`）与读取节拍，
    /// 在投屏播放或主网拥塞期间对入站 TCP 文件流实施平滑反压。
    async fn apply_inbound_tcp_backpressure(
        &self,
        stream: &tokio::net::TcpStream,
        last_recv_buf: &mut Option<usize>,
        stop: &interconnect_core::driver_api::StopToken,
    ) {
        let Some(coordinator) = self.rate_coordinator() else {
            return;
        };
        let (recv_buf, delay) = coordinator.recommended_tcp_recv_window_and_delay();
        if *last_recv_buf != Some(recv_buf) {
            let _ = socket2::SockRef::from(stream).set_recv_buffer_size(recv_buf);
            *last_recv_buf = Some(recv_buf);
        }
        if !delay.is_zero() {
            tokio::select! {
                _ = stop.cancelled() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }

    /// 在指定地址启动异步 TCP 监听以接收入站 MiShare 文件。
    pub async fn start_tcp_listener(
        self: Arc<Self>,
        bind_addr: std::net::SocketAddr,
        stop: interconnect_core::driver_api::StopToken,
    ) -> Result<tokio::task::JoinHandle<()>> {
        anyhow::ensure!(self.primary_receive_enabled(), "主身份未分配互传接收权限");
        anyhow::ensure!(self.express_enabled(), "当前主身份不接受固定端口互传");
        let listener = tokio::net::TcpListener::bind(bind_addr)
            .await
            .context("Failed to bind MiShare TCP listener")?;
        stop.check()?;
        let local_addr = listener.local_addr()?;
        let local_port = local_addr.port();
        info!(port = local_port, "MiShare high-speed TCP transfer listener active");

        Ok(tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    accepted = listener.accept() => accepted,
                };
                match accepted {
                    Ok((mut stream, peer_addr)) => {
                        if stop.is_stopped() { break; }
                        debug!(%peer_addr, "Accepted inbound MiShare TCP connection");
                        let engine = Arc::clone(&self);
                        let stop = stop.clone();
                        tokio::spawn(async move {
                            if let Err(err) = engine.handle_inbound_stream(&mut stream, peer_addr, &stop).await {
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
        }))
    }

    pub(super) async fn handle_inbound_stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<()> {
        stop.check()?;
        if !self.is_inbound_enabled() || !self.primary_receive_enabled() || !self.express_enabled() {
            debug!(%peer_addr, "主身份未启用固定端口互传接收");
            return Ok(());
        }
        let mut peek_buf = [0u8; 4];
        let n = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            result = stream.peek(&mut peek_buf) => result.unwrap_or(0),
        };
        if n >= 4
            && peek_buf[0] as usize == super::protocol::EXPRESS_SOCKET_HEADER_LEN
            && (u16::from_be_bytes([peek_buf[2], peek_buf[3]]) == super::protocol::EXPRESS_SOCKET_MAGIC
                || u16::from_le_bytes([peek_buf[2], peek_buf[3]]) == super::protocol::EXPRESS_SOCKET_MAGIC)
        {
            stop.check()?;
            return self.handle_inbound_express_stream(stream, peer_addr, None, stop).await;
        }
        if n >= 4 && (&peek_buf == b"GET " || &peek_buf == b"POST") {
            stop.check()?;
            return self.handle_inbound_pc_http_request(stream, peer_addr, stop).await;
        }

        // 1. 读取首条消息：应为 FileTransferMetaRequest
        let (msg_type, payload) = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            result = super::protocol::read_framed_message(stream) => result?,
        };
        if msg_type != super::protocol::MSG_TYPE_META_REQUEST {
            bail!("Expected FileTransferMetaRequest, got msg_type={msg_type}");
        }

        let meta = FileTransferMetaRequest::decode(&payload)?;
        let file_name = meta.file_name.clone();
        let file_size = meta.file_size;
        let transfer_id = meta.transfer_id.clone();
        let size_str = format_bytes_human(file_size);
        let accepted = self.prompt_mishare_inbound_confirmation_with_pump(
            &file_name,
            file_size,
            &peer_addr.ip().to_string(),
            || !stop.is_stopped() && tcp_confirmation_alive(stream),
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
        stop.check()?;
        crate::host::notify::mishare_receiving(&file_name, &size_str, Some(&peer_addr.to_string()));

        let resp = self.accept_inbound(meta)?;
        let resp_bytes = resp.encode_to_vec();
        super::protocol::write_framed_message(stream, super::protocol::MSG_TYPE_META_RESPONSE, &resp_bytes).await?;
        // 2. 循环读取文件分块
        let mut last_recv_buf = None;
        loop {
            self.apply_inbound_tcp_backpressure(stream, &mut last_recv_buf, stop)
                .await;
            let next = tokio::select! {
                _ = stop.cancelled() => break,
                result = super::protocol::read_framed_message(stream) => result,
            };
            let (chunk_type, chunk_data) = match next {
                Ok(res) => res,
                Err(err) => {
                    debug!(%peer_addr, ?err, "Stream finished or closed by peer");
                    break;
                }
            };
            if self.is_cancelled(&transfer_id) {
                self.abort_inbound(&transfer_id);
                info!(%transfer_id, file = %file_name, "MiShare inbound transfer cancelled by user");
                return Ok(());
            }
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
                    crate::host::notify::mishare_received(&file_name, Some(&peer_addr.to_string()), std::path::PathBuf::from(&prog.local_path));
                    break;
                }
            }
        }

        if let Some(prog) = self.get_progress(&transfer_id) {
            if !prog.is_complete && !prog.failed {
                self.abort_inbound(&transfer_id);
                self.mark_failed(&transfer_id, "连接中断，传输未完成");
            }
        }
        Ok(())
    }

    /// 通过 TCP 处理入站 `libmiexpress-jni.so`（`ExpressChannelImpl`）流（`0x7663` 魔数 + `TlvExpressFrame`）。
    ///
    /// 所有同步文件创建、写盘、刷盘、摘要校验与重命名均隔离在每流独立的 `spawn_blocking`
    /// 写盘任务中执行，通过实例级并发许可、有界通道与在途字节信号量向上游施加反压，
    /// 并在确认回复发送后再异步派生动态照片后处理任务。
    async fn handle_inbound_express_stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
        session_key: Option<&[u8; 16]>,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<()> {
        use super::protocol::{
            read_express_socket_frame, write_express_socket_frame, MishareControlSession,
            TlvBytes, TlvExpressFrame, TlvHandshake, TlvStreamRcvBegin, TlvStreamRcvEnd,
            EXPRESS_STREAMLET_CHUNK_SIZE,
        };

        let mut streams: HashMap<i32, ExpressInboundStream> = HashMap::new();
        let mut control = MishareControlSession::default();
        let mut last_recv_buf = None;
        let mut loop_err: Option<anyhow::Error> = None;

        // 统一处理用户取消单条 Express 流：中止写盘线程并回复对端取消状态。
        async fn handle_stream_cancelled(
            stream: &mut tokio::net::TcpStream,
            session_key: Option<&[u8; 16]>,
            stream_id: i32,
            st: ExpressInboundStream,
        ) {
            let transfer_id = st.transfer_id.clone();
            abort_express_writer(st).await;
            info!(%transfer_id, "MiShare inbound express transfer cancelled by user");
            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id,
                status: -1,
            });
            let _ = write_express_socket_frame(stream, &end, session_key).await;
            let cancel = TlvExpressFrame::Bytes(TlvBytes {
                version: 0,
                data: super::protocol::encode_mishare_cancel_frame(&transfer_id),
                msg_type: 0,
            });
            let _ = write_express_socket_frame(stream, &cancel, session_key).await;
        }

        loop {
            let active_ids: Vec<String> = streams
                .values()
                .map(|st| st.transfer_id.clone())
                .collect();

            let next = tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                cancelled_id = self.wait_any_cancelled(&active_ids) => {
                    if let Some(sid) = streams
                        .iter()
                        .find(|(_, st)| st.transfer_id == cancelled_id)
                        .map(|(&sid, _)| sid)
                    {
                        if let Some(st) = streams.remove(&sid) {
                            handle_stream_cancelled(stream, session_key, sid, st).await;
                        }
                    }
                    // 已中断底层读操作，不能继续复用可能已消费半帧的 TCP 流；
                    // 其余活跃流由循环退出后的 `streams.drain()` 统一中止并清理。
                    break;
                }
                result = read_express_socket_frame(stream, session_key) => result,
            };
            let frame = match next {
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
                        port_or_channel: hs.port_or_channel,
                        service_or_key: hs.service_or_key,
                        connection_count: 1,
                        use_primary: 0,
                    });
                    if let Err(err) = write_express_socket_frame(stream, &reply, session_key).await {
                        loop_err = Some(err);
                        break;
                    }
                }
                TlvExpressFrame::Bytes(tlv_bytes) => {
                    let wrapped = TlvExpressFrame::Bytes(tlv_bytes).encode();
                    if let Some(resp_encoded) =
                        control.handle(self, &wrapped, None, || tcp_confirmation_alive(stream))
                    {
                        if let Ok(resp_frame) = TlvExpressFrame::decode(&resp_encoded) {
                            if let Err(err) =
                                write_express_socket_frame(stream, &resp_frame, session_key).await
                            {
                                loop_err = Some(err);
                                break;
                            }
                        }
                    }
                }
                TlvExpressFrame::StreamSnd(snd) => {
                    let download_dir = self.download_dir();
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
                    let total_bytes = snd.content_length.max(0);
                    let accepted = self.prompt_mishare_inbound_confirmation_with_pump(
                        &safe_name,
                        total_bytes,
                        &peer_addr.ip().to_string(),
                        || !stop.is_stopped() && tcp_confirmation_alive(stream),
                    );
                    if !accepted {
                        let rcv_end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                            version: 0,
                            stream_id: snd.stream_id,
                            status: -1,
                        });
                        if let Err(err) =
                            write_express_socket_frame(stream, &rcv_end, session_key).await
                        {
                            loop_err = Some(err);
                            break;
                        }
                        continue;
                    }
                    if stop.is_stopped() {
                        break;
                    }

                    // 若同一 stream_id 重复开启，先清理旧写盘任务。
                    if let Some(prev) = streams.remove(&snd.stream_id) {
                        let prev_id = prev.transfer_id.clone();
                        abort_express_writer(prev).await;
                        if !self.is_cancelled(&prev_id) {
                            self.mark_failed(&prev_id, "同流编号被新传输替换");
                        }
                    }

                    let writer_permit = tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        permit = Arc::clone(&self.express_writer_permits).acquire_owned() => {
                            match permit {
                                Ok(p) => p,
                                Err(_) => {
                                    loop_err = Some(anyhow::anyhow!("Express 写盘并发信号量已关闭"));
                                    break;
                                }
                            }
                        }
                    };

                    let expected_sha256 = {
                        let trimmed = snd.file_tag.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    };
                    let (cmd_tx, cmd_rx) =
                        tokio::sync::mpsc::channel::<ExpressWriteCmd>(EXPRESS_WRITE_CHANNEL_CAPACITY);
                    let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<PathBuf>>();
                    let abort_flag = Arc::new(AtomicBool::new(false));
                    let writer_abort_flag = Arc::clone(&abort_flag);
                    let writer_safe_name = safe_name.clone();
                    let stream_id = snd.stream_id;

                    let writer_handle = tokio::task::spawn_blocking(move || {
                        run_express_writer_blocking(
                            download_dir,
                            writer_safe_name,
                            stream_id,
                            total_bytes as u64,
                            expected_sha256,
                            writer_permit,
                            writer_abort_flag,
                            init_tx,
                            cmd_rx,
                        )
                    });

                    let final_path = tokio::select! {
                        biased;
                        _ = stop.cancelled() => {
                            abort_flag.store(true, Ordering::Release);
                            drop(cmd_tx);
                            let _ = writer_handle.await;
                            break;
                        }
                        res = init_rx => match res {
                            Ok(Ok(path)) => path,
                            Ok(Err(err)) => {
                                let _ = writer_handle.await;
                                let rcv_end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                    version: 0,
                                    stream_id: snd.stream_id,
                                    status: -1,
                                });
                                let _ = write_express_socket_frame(stream, &rcv_end, session_key).await;
                                loop_err = Some(err);
                                break;
                            }
                            Err(_) => {
                                let _ = writer_handle.await;
                                loop_err = Some(anyhow::anyhow!("Express 写盘初始化任务异常退出"));
                                break;
                            }
                        }
                    };

                    let transfer_id = format!("express-{}-{}", peer_addr.ip(), snd.stream_id);
                    // 清除同 stream_id 历史取消标记，避免旧取消状态误杀后续复用传输。
                    self.clear_cancel(&transfer_id);
                    let total_chunks = ((total_bytes.max(1) as usize
                        + EXPRESS_STREAMLET_CHUNK_SIZE
                        - 1)
                        / EXPRESS_STREAMLET_CHUNK_SIZE) as i32;
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    if let Ok(mut progress_map) = self.active_progress.write() {
                        progress_map.insert(
                            transfer_id.clone(),
                            TransferProgress {
                                transfer_id: transfer_id.clone(),
                                file_name: safe_name.clone(),
                                total_bytes,
                                transferred_bytes: 0,
                                total_chunks,
                                received_chunks: 0,
                                is_complete: false,
                                phase: super::TransferPhase::Transferring,
                                failed: false,
                                error_message: String::new(),
                                rejected: false,
                                start_time_ms: now,
                                speed_bps: 0,
                                is_inbound: Some(true),
                                peer_device_name: String::new(),
                                transport_channel: "Wi-Fi".to_string(),
                                local_path: final_path.to_string_lossy().into_owned(),
                            },
                        );
                    }
                    self.progress_changed(&transfer_id);
                    crate::host::notify::mishare_receiving(
                        &safe_name,
                        &format_bytes_human(total_bytes),
                        Some(&peer_addr.to_string()),
                    );
                    streams.insert(
                        snd.stream_id,
                        ExpressInboundStream {
                            transfer_id,
                            file_name: safe_name,
                            total_bytes,
                            coverage: StreamCoverageTracker::new(total_bytes as u64),
                            cmd_tx,
                            abort_flag,
                            writer_handle,
                        },
                    );
                    let begin = TlvExpressFrame::StreamRcvBegin(TlvStreamRcvBegin {
                        version: snd.version,
                        stream_id: snd.stream_id,
                        status: 1,
                    });
                    if let Err(err) = write_express_socket_frame(stream, &begin, session_key).await {
                        loop_err = Some(err);
                        break;
                    }
                }
                TlvExpressFrame::Streamlet(chunk) => {
                    let Some(transfer_id) =
                        streams.get(&chunk.stream_id).map(|st| st.transfer_id.clone())
                    else {
                        continue;
                    };

                    if self.is_cancelled(&transfer_id) {
                        if let Some(st) = streams.remove(&chunk.stream_id) {
                            handle_stream_cancelled(stream, session_key, chunk.stream_id, st).await;
                        }
                        continue;
                    }

                    // 先校验分块偏移与边界，不合法直接中止该流并清理临时文件。
                    let record_result = streams
                        .get_mut(&chunk.stream_id)
                        .map(|st| st.coverage.record_chunk(chunk.offset, chunk.data.len()));
                    if let Some(Err(err)) = record_result {
                        if let Some(st) = streams.remove(&chunk.stream_id) {
                            abort_express_writer(st).await;
                        }
                        self.mark_failed(&transfer_id, format!("分块偏移非法：{err}"));
                        let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                            version: 0,
                            stream_id: chunk.stream_id,
                            status: -1,
                        });
                        let _ = write_express_socket_frame(stream, &end, session_key).await;
                        loop_err = Some(err);
                        break;
                    }

                    // 申请在途字节许可：慢盘堆积时自然向 TCP 读端施加反压，同时立即响应停止与取消。
                    let permit_bytes = chunk.data.len().min(DEFAULT_EXPRESS_INFLIGHT_BYTES) as u32;
                    let byte_permit = tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        _ = self.wait_cancelled(&transfer_id) => {
                            if let Some(st) = streams.remove(&chunk.stream_id) {
                                handle_stream_cancelled(stream, session_key, chunk.stream_id, st).await;
                            }
                            continue;
                        }
                        permit = Arc::clone(&self.express_inflight_bytes).acquire_many_owned(permit_bytes) => {
                            match permit {
                                Ok(p) => p,
                                Err(_) => {
                                    loop_err = Some(anyhow::anyhow!("Express 在途字节信号量已关闭"));
                                    break;
                                }
                            }
                        }
                    };

                    let cmd_tx = match streams.get(&chunk.stream_id) {
                        Some(st) => st.cmd_tx.clone(),
                        None => continue,
                    };

                    enum SendResult {
                        Sent,
                        Stopped,
                        Cancelled,
                        WriterClosed,
                    }

                    let send_result = tokio::select! {
                        biased;
                        _ = stop.cancelled() => SendResult::Stopped,
                        _ = self.wait_cancelled(&transfer_id) => SendResult::Cancelled,
                        res = cmd_tx.send(ExpressWriteCmd::WriteChunk {
                            offset: chunk.offset,
                            data: chunk.data,
                            _byte_permit: byte_permit,
                        }) => match res {
                            Ok(()) => SendResult::Sent,
                            Err(_) => SendResult::WriterClosed,
                        }
                    };

                    match send_result {
                        SendResult::Stopped => break,
                        SendResult::Cancelled => {
                            if let Some(st) = streams.remove(&chunk.stream_id) {
                                handle_stream_cancelled(stream, session_key, chunk.stream_id, st)
                                    .await;
                            }
                            continue;
                        }
                        SendResult::WriterClosed => {
                            let err_msg = if let Some(st) = streams.remove(&chunk.stream_id) {
                                match st.writer_handle.await {
                                    Ok(Err(err)) => format!("写入文件失败：{err:#}"),
                                    Ok(Ok(())) => "写盘任务提前退出".to_string(),
                                    Err(join_err) => format!("写盘任务异常退出：{join_err}"),
                                }
                            } else {
                                "写盘任务提前退出".to_string()
                            };
                            if !self.is_cancelled(&transfer_id) {
                                self.mark_failed(&transfer_id, err_msg.clone());
                            }
                            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                version: 0,
                                stream_id: chunk.stream_id,
                                status: -1,
                            });
                            let _ = write_express_socket_frame(stream, &end, session_key).await;
                            loop_err = Some(anyhow::anyhow!(err_msg));
                            break;
                        }
                        SendResult::Sent => {}
                    }

                    let (covered_bytes, is_done) = match streams.get(&chunk.stream_id) {
                        Some(st) => (st.coverage.covered_bytes() as i64, st.coverage.is_complete()),
                        None => continue,
                    };

                    if let Ok(mut progress_map) = self.active_progress.write() {
                        if let Some(p) = progress_map.get_mut(&transfer_id) {
                            if !p.phase.is_terminal() && !p.is_complete && !p.failed {
                                p.transferred_bytes = covered_bytes;
                                p.received_chunks = p.received_chunks.saturating_add(1);
                                p.speed_bps = self.sample_rate(&transfer_id, covered_bytes);
                                if is_done {
                                    p.phase = super::TransferPhase::AwaitingConfirmation;
                                    p.speed_bps = 0;
                                }
                            }
                        }
                    }
                    self.progress_changed(&transfer_id);

                    if !is_done {
                        self.apply_inbound_tcp_backpressure(stream, &mut last_recv_buf, stop)
                            .await;
                        continue;
                    }

                    // 完整字节区间已收齐：发出 Finish 并等待写盘线程完成校验与原子提交。
                    let Some(st) = streams.remove(&chunk.stream_id) else {
                        continue;
                    };
                    let (reply_tx, reply_rx) =
                        tokio::sync::oneshot::channel::<Result<ExpressFinishOutcome>>();

                    enum FinishStage {
                        Sent,
                        Stopped,
                        Cancelled,
                        WriterClosed,
                    }

                    let finish_send = tokio::select! {
                        biased;
                        _ = stop.cancelled() => FinishStage::Stopped,
                        _ = self.wait_cancelled(&st.transfer_id) => FinishStage::Cancelled,
                        res = st.cmd_tx.send(ExpressWriteCmd::Finish { reply: reply_tx }) => match res {
                            Ok(()) => FinishStage::Sent,
                            Err(_) => FinishStage::WriterClosed,
                        }
                    };

                    match finish_send {
                        FinishStage::Stopped => {
                            let tid = st.transfer_id.clone();
                            abort_express_writer(st).await;
                            if !self.is_cancelled(&tid) {
                                self.mark_failed(&tid, "连接中断，传输未完成");
                            }
                            break;
                        }
                        FinishStage::Cancelled => {
                            handle_stream_cancelled(stream, session_key, chunk.stream_id, st).await;
                            continue;
                        }
                        FinishStage::WriterClosed => {
                            let tid = st.transfer_id.clone();
                            let err_msg = match st.writer_handle.await {
                                Ok(Err(err)) => format!("写入文件失败：{err:#}"),
                                Ok(Ok(())) => "写盘任务提前退出".to_string(),
                                Err(join_err) => format!("写盘任务异常退出：{join_err}"),
                            };
                            if !self.is_cancelled(&tid) {
                                self.mark_failed(&tid, err_msg.clone());
                            }
                            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                version: 0,
                                stream_id: chunk.stream_id,
                                status: -1,
                            });
                            let _ = write_express_socket_frame(stream, &end, session_key).await;
                            loop_err = Some(anyhow::anyhow!(err_msg));
                            break;
                        }
                        FinishStage::Sent => {}
                    }

                    enum FinishReply {
                        Outcome(Result<ExpressFinishOutcome>),
                        ChannelClosed,
                        Stopped,
                        Cancelled,
                    }

                    let finish_reply = tokio::select! {
                        biased;
                        _ = stop.cancelled() => FinishReply::Stopped,
                        _ = self.wait_cancelled(&st.transfer_id) => FinishReply::Cancelled,
                        res = reply_rx => match res {
                            Ok(outcome) => FinishReply::Outcome(outcome),
                            Err(_) => FinishReply::ChannelClosed,
                        }
                    };

                    match finish_reply {
                        FinishReply::Stopped => {
                            let tid = st.transfer_id.clone();
                            abort_express_writer(st).await;
                            if !self.is_cancelled(&tid) {
                                self.mark_failed(&tid, "连接中断，传输未完成");
                            }
                            break;
                        }
                        FinishReply::Cancelled => {
                            handle_stream_cancelled(stream, session_key, chunk.stream_id, st).await;
                            continue;
                        }
                        FinishReply::ChannelClosed => {
                            let tid = st.transfer_id.clone();
                            let err_msg = match st.writer_handle.await {
                                Ok(Err(err)) => format!("{err:#}"),
                                Ok(Ok(())) => "写盘提交意外中断".to_string(),
                                Err(join_err) => format!("写盘任务异常退出：{join_err}"),
                            };
                            if !self.is_cancelled(&tid) {
                                self.mark_failed(&tid, err_msg.clone());
                            }
                            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                version: 0,
                                stream_id: chunk.stream_id,
                                status: -1,
                            });
                            let _ = write_express_socket_frame(stream, &end, session_key).await;
                            loop_err = Some(anyhow::anyhow!(err_msg));
                            break;
                        }
                        FinishReply::Outcome(Err(err)) => {
                            let _ = st.writer_handle.await;
                            let err_msg = format!("{err:#}");
                            if !self.is_cancelled(&st.transfer_id) {
                                self.mark_failed(&st.transfer_id, err_msg.clone());
                            }
                            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                version: 0,
                                stream_id: chunk.stream_id,
                                status: -1,
                            });
                            let _ = write_express_socket_frame(stream, &end, session_key).await;
                            loop_err = Some(anyhow::anyhow!(
                                "ExpressChannel stream {} finalize failed: {err_msg}",
                                chunk.stream_id
                            ));
                            break;
                        }
                        FinishReply::Outcome(Ok(outcome)) => {
                            let _ = st.writer_handle.await;
                            if self.is_cancelled(&st.transfer_id) {
                                let _ = std::fs::remove_file(&outcome.final_path);
                                let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                    version: 0,
                                    stream_id: chunk.stream_id,
                                    status: -1,
                                });
                                let _ = write_express_socket_frame(stream, &end, session_key).await;
                                continue;
                            }
                            let completed_path = outcome.final_path;
                            let completed_name = st.file_name;
                            if let Ok(mut progress_map) = self.active_progress.write() {
                                if let Some(p) = progress_map.get_mut(&st.transfer_id) {
                                    p.local_path = completed_path.to_string_lossy().into_owned();
                                }
                            }
                            self.update_outbound_progress(&st.transfer_id, st.total_bytes, true);
                            let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                                version: 0,
                                stream_id: chunk.stream_id,
                                status: 0,
                            });
                            if let Err(err) =
                                write_express_socket_frame(stream, &end, session_key).await
                            {
                                loop_err = Some(err);
                                break;
                            }
                            crate::host::notify::mishare_received(
                                &completed_name,
                                Some(&peer_addr.to_string()),
                                completed_path.clone(),
                            );
                            // 确认回复发出后再异步派生受限并发的后台任务提取动态照片附属视频，
                            // 提取耗时或失败绝不阻塞确认、不改变主文件结果。
                            let postprocess_sem = Arc::clone(&self.express_postprocess_permits);
                            tokio::spawn(async move {
                                let Ok(permit) = postprocess_sem.acquire_owned().await else {
                                    return;
                                };
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _permit = permit;
                                    run_express_postprocess(&completed_path);
                                })
                                .await;
                            });
                        }
                    }
                }
                TlvExpressFrame::StreamRcvBegin(_) | TlvExpressFrame::StreamRcvEnd(_) => {}
            }
        }

        for (_, st) in streams.drain() {
            let transfer_id = st.transfer_id.clone();
            abort_express_writer(st).await;
            if !self.is_cancelled(&transfer_id) {
                self.mark_failed(&transfer_id, "连接中断，传输未完成");
            }
        }

        match loop_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 处理旧版 PC MiShare HTTP 入口：
    /// `pc/send/b.java` 的 `/api/1.0/{fileinfo,file,report,taskcomplete,fileverify}`、
    /// netty 服务的 `/download` 与 `/thumbnail`，以及 `/websocket` 进度通道（`D1/l.java`）。
    async fn handle_inbound_pc_http_request(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<()> {
        use super::pc_http::{route, ws_handshake_response, PcHttpRequest};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut buffer = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        // 持续读取直到 HTTP 头部及声明长度的请求体完整。
        let request = loop {
            let read = tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                result = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut chunk)) => {
                    result.map_err(|_| anyhow::anyhow!("PC HTTP request timed out"))??
                }
            };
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

        stop.check()?;
        // `/websocket`：RFC 6455 握手与进度帧通道。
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
            self.serve_pc_websocket(stream, peer_addr, stop).await?;
            return Ok(());
        }

        let response = {
            let mut tasks = self.pc_tasks.lock()?;
            let thumbnails = self.pc_thumbnails.lock();
            route(&request, &mut tasks, &thumbnails)
        };
        tokio::select! {
            _ = stop.cancelled() => {},
            result = super::pc_http::write_response(stream, response) => result?,
        }
        Ok(())
    }

    /// `/websocket` 控制会话（`D1/f.java`）：发送 `action:<seq>:<name>?<json>` 进行版本协商与
    /// `sendRequest`，并应答客户端 `status` 动作；PC 通过 `/download` 拉取字节后以
    /// `action:<n>:status?{"type":1}` 上报完成。
    async fn serve_pc_websocket(
        &self,
        stream: &mut tokio::net::TcpStream,
        _peer_addr: std::net::SocketAddr,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<()> {
        use super::pc_http::{
            ws_ack, ws_decode_frame, ws_encode_text, ws_parse, ws_send_request, ws_status_type,
            ws_version_negotiation,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let send_request_frame = {
            let tasks = self.pc_tasks.lock()?;
            if let Some(task) = tasks.task() {
                if !task.thumbnail.is_empty() {
                    self.pc_thumbnails
                        .lock()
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
            let next = tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                result = stream.read(&mut read_buf) => result,
            };
            let read = match next {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) => {
                    tracing::debug!(?error, "PC websocket read failed");
                    return Ok(());
                }
            };
            frame_buf.extend_from_slice(&read_buf[..read]);
            while let Some((opcode, payload, consumed)) = ws_decode_frame(&frame_buf)? {
                stop.check()?;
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
                                let mut tasks = self.pc_tasks.lock()?;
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
                            // 应答每条客户端动作（无载荷的 `a(i5, str)`）。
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
}

#[cfg(test)]
mod test_hooks {
    use crate::host::lock_policy::CacheMutex;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    pub(super) struct ExpressTestHooks {
        pub(super) streaming_hash_hits: AtomicUsize,
        pub(super) fallback_hash_reads: AtomicUsize,
        pub(super) chunks_written: AtomicUsize,
        pub(super) fail_write_after_chunks: AtomicUsize,
        pub(super) write_delay_ms: AtomicU64,
        pub(super) finish_delay_ms: AtomicU64,
        pub(super) finish_entered: AtomicUsize,
        pub(super) postprocess_delay_ms: AtomicU64,
        pub(super) postprocess_finished: std::sync::atomic::AtomicBool,
        write_started: Arc<tokio::sync::Notify>,
        finish_started: Arc<tokio::sync::Notify>,
        postprocess_done: Arc<tokio::sync::Notify>,
    }

    impl Default for ExpressTestHooks {
        fn default() -> Self {
            Self {
                streaming_hash_hits: AtomicUsize::new(0),
                fallback_hash_reads: AtomicUsize::new(0),
                chunks_written: AtomicUsize::new(0),
                fail_write_after_chunks: AtomicUsize::new(usize::MAX),
                write_delay_ms: AtomicU64::new(0),
                finish_delay_ms: AtomicU64::new(0),
                finish_entered: AtomicUsize::new(0),
                postprocess_delay_ms: AtomicU64::new(0),
                postprocess_finished: std::sync::atomic::AtomicBool::new(false),
                write_started: Arc::new(tokio::sync::Notify::new()),
                finish_started: Arc::new(tokio::sync::Notify::new()),
                postprocess_done: Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    impl ExpressTestHooks {
        pub(super) async fn wait_write_started(&self) {
            loop {
                let notified = self.write_started.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.chunks_written.load(Ordering::Acquire) > 0 {
                    return;
                }
                notified.await;
            }
        }

        pub(super) async fn wait_finish_started(&self) {
            loop {
                let notified = self.finish_started.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.finish_entered.load(Ordering::Acquire) > 0 {
                    return;
                }
                notified.await;
            }
        }

        pub(super) async fn wait_postprocess_done(&self) {
            loop {
                let notified = self.postprocess_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.postprocess_finished.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        }
    }

    fn registry() -> &'static CacheMutex<HashMap<PathBuf, Arc<ExpressTestHooks>>> {
        static REGISTRY: OnceLock<CacheMutex<HashMap<PathBuf, Arc<ExpressTestHooks>>>> =
            OnceLock::new();
        REGISTRY.get_or_init(|| CacheMutex::new_default("Express 入站测试钩子表"))
    }

    pub(super) struct HookGuard {
        dir: PathBuf,
        pub(super) hooks: Arc<ExpressTestHooks>,
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            registry().lock().remove(&self.dir);
        }
    }

    pub(super) fn install(download_dir: &Path) -> HookGuard {
        let hooks = Arc::new(ExpressTestHooks::default());
        registry()
            .lock()
            .insert(download_dir.to_path_buf(), Arc::clone(&hooks));
        HookGuard {
            dir: download_dir.to_path_buf(),
            hooks,
        }
    }

    fn lookup(dir: &Path) -> Option<Arc<ExpressTestHooks>> {
        registry().lock().get(dir).cloned()
    }

    pub(super) fn on_before_write_chunk(download_dir: &Path) -> anyhow::Result<()> {
        let Some(hooks) = lookup(download_dir) else {
            return Ok(());
        };
        let idx = hooks.chunks_written.fetch_add(1, Ordering::AcqRel);
        hooks.write_started.notify_waiters();
        let delay_ms = hooks.write_delay_ms.load(Ordering::Acquire);
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        let fail_after = hooks.fail_write_after_chunks.load(Ordering::Acquire);
        if idx >= fail_after {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "injected disk full write error",
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn record_streaming_hash_hit(download_dir: &Path) {
        if let Some(hooks) = lookup(download_dir) {
            hooks.streaming_hash_hits.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) fn record_fallback_hash_read(download_dir: &Path) {
        if let Some(hooks) = lookup(download_dir) {
            hooks.fallback_hash_reads.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) fn on_before_finish_commit(download_dir: &Path) {
        let Some(hooks) = lookup(download_dir) else {
            return;
        };
        hooks.finish_entered.fetch_add(1, Ordering::AcqRel);
        hooks.finish_started.notify_waiters();
        let delay_ms = hooks.finish_delay_ms.load(Ordering::Acquire);
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
    }

    pub(super) fn before_postprocess(path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        if let Some(hooks) = lookup(parent) {
            let delay_ms = hooks.postprocess_delay_ms.load(Ordering::Acquire);
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
    }

    pub(super) fn after_postprocess(path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        if let Some(hooks) = lookup(parent) {
            hooks.postprocess_finished.store(true, Ordering::Release);
            hooks.postprocess_done.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::file_transfer::engine::TransferPhase;
    use crate::services::file_transfer::protocol::{
        read_express_socket_frame, write_express_socket_frame, TlvExpressFrame, TlvStreamRcvBegin,
        TlvStreamRcvEnd, TlvStreamSnd, TlvStreamlet,
    };
    use interconnect_core::driver_api::StopToken;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tokio::net::{TcpListener, TcpStream};

    struct TestFixture {
        root: PathBuf,
        download_dir: PathBuf,
        engine: Arc<FileTransferEngine>,
        stop: StopToken,
        server_addr: std::net::SocketAddr,
        server_task: tokio::task::JoinHandle<()>,
        hook_guard: test_hooks::HookGuard,
    }

    impl TestFixture {
        async fn start() -> Self {
            let root = std::env::temp_dir().join(format!(
                "express-inbound-fixture-{}",
                uuid::Uuid::new_v4()
            ));
            let download_dir = root.join("downloads");
            let data_dir = root.join("data");
            std::fs::create_dir_all(&download_dir).expect("create download_dir");
            std::fs::create_dir_all(&data_dir).expect("create data_dir");

            let engine = Arc::new(FileTransferEngine::new(&download_dir, &data_dir));
            engine.set_express_enabled(true);
            engine.install_confirmation_handler(Arc::new(|prompt| {
                if let Some(reply) = prompt.reply {
                    reply.decide(true);
                }
            }));

            let hook_guard = test_hooks::install(&download_dir);
            let stop = StopToken::default();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let server_addr = listener.local_addr().expect("local_addr");
            let srv_engine = Arc::clone(&engine);
            let srv_stop = stop.clone();
            let server_task = tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        biased;
                        _ = srv_stop.cancelled() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((mut stream, peer_addr)) = accepted else {
                        break;
                    };
                    let eng = Arc::clone(&srv_engine);
                    let stp = srv_stop.clone();
                    tokio::spawn(async move {
                        let _ = eng.handle_inbound_stream(&mut stream, peer_addr, &stp).await;
                    });
                }
            });

            Self {
                root,
                download_dir,
                engine,
                stop,
                server_addr,
                server_task,
                hook_guard,
            }
        }

        async fn connect_and_begin(
            &self,
            stream_id: i32,
            filename: &str,
            content_length: i64,
            expected_sha256: &str,
        ) -> TcpStream {
            let mut client = TcpStream::connect(self.server_addr)
                .await
                .expect("connect loopback");
            let snd = TlvExpressFrame::StreamSnd(TlvStreamSnd {
                version: 1,
                stream_id,
                content_length,
                header: Vec::new(),
                filename: filename.to_string(),
                file_tag: expected_sha256.to_string(),
            });
            write_express_socket_frame(&mut client, &snd, None)
                .await
                .expect("send StreamSnd");
            let reply = read_express_socket_frame(&mut client, None)
                .await
                .expect("read StreamRcvBegin");
            assert_eq!(
                reply,
                TlvExpressFrame::StreamRcvBegin(TlvStreamRcvBegin {
                    version: 1,
                    stream_id,
                    status: 1,
                })
            );
            client
        }

        fn part_files(&self) -> Vec<PathBuf> {
            std::fs::read_dir(&self.download_dir)
                .map(|entries| {
                    entries
                        .filter_map(|e| e.ok().map(|entry| entry.path()))
                        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("part"))
                        .collect()
                })
                .unwrap_or_default()
        }

        async fn wait_for_progress(
            &self,
            transfer_id: &str,
            pred: impl Fn(&TransferProgress) -> bool,
        ) -> TransferProgress {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(p) = self.engine.get_progress(transfer_id) {
                    if pred(&p) {
                        return p;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for progress state on {transfer_id}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        async fn shutdown(self) {
            self.stop.request_stop();
            let _ = self.server_task.await;
            drop(self.hook_guard);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn sha256_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn make_pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)))
            .collect()
    }

    fn build_sample_motion_photo(valid_mp4: bool) -> (Vec<u8>, Vec<u8>) {
        let mut mp4 = Vec::new();
        if valid_mp4 {
            mp4.extend_from_slice(&24u32.to_be_bytes());
            mp4.extend_from_slice(b"ftypmp42");
            mp4.extend_from_slice(&[0xAB; 64]);
        } else {
            mp4.extend_from_slice(b"NOT_AN_MP4_STREAM_PAYLOAD_INVALID_HEADER_1234567890");
        }
        let xmp = format!(
            "<x:xmpmeta><Container:Item Item:Mime=\"video/mp4\" Item:Length=\"{}\" Item:Padding=\"0\"/></x:xmpmeta>",
            mp4.len()
        );
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        jpeg.extend_from_slice(xmp.as_bytes());
        jpeg.extend_from_slice(&[0x11; 128]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg.extend_from_slice(&mp4);
        (jpeg, mp4)
    }

    #[test]
    fn coverage_tracker_merges_and_validates_bounds() {
        let mut tracker = StreamCoverageTracker::new(100);
        assert!(tracker.record_chunk(-1, 10).is_err());
        assert!(tracker.record_chunk(95, 10).is_err());
        assert!(!tracker.is_complete());

        tracker.record_chunk(50, 20).expect("middle");
        assert_eq!(tracker.covered_bytes(), 20);
        tracker.record_chunk(0, 30).expect("head");
        assert_eq!(tracker.covered_bytes(), 50);
        // 重复块不增加覆盖字节数。
        tracker.record_chunk(0, 30).expect("dup");
        assert_eq!(tracker.covered_bytes(), 50);
        assert!(!tracker.is_complete());
        // 重叠桥接。
        tracker.record_chunk(20, 40).expect("bridge");
        assert_eq!(tracker.covered_bytes(), 70);
        assert!(!tracker.is_complete());
        tracker.record_chunk(70, 30).expect("tail");
        assert_eq!(tracker.covered_bytes(), 100);
        assert!(tracker.is_complete());
    }

    /// 1. 顺序分块 + 预期 SHA-256：成功落盘、`status=0`、命中流式摘要（零文件回读）。
    #[tokio::test]
    async fn express_sequential_chunks_hit_streaming_hash_without_reread() {
        let fx = TestFixture::start().await;
        let payload = make_pattern_bytes(96 * 1024, 7);
        let expected_sha = sha256_hex(&payload);
        let mut client = fx
            .connect_and_begin(1, "seq_fixture.bin", payload.len() as i64, &expected_sha)
            .await;

        let chunk_size = 32 * 1024;
        for (idx, slice) in payload.chunks(chunk_size).enumerate() {
            let frame = TlvExpressFrame::Streamlet(TlvStreamlet {
                data: slice.to_vec(),
                stream_id: 1,
                offset: (idx * chunk_size) as i64,
                state: 0,
            });
            write_express_socket_frame(&mut client, &frame, None)
                .await
                .expect("send chunk");
        }

        let end = read_express_socket_frame(&mut client, None)
            .await
            .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 1,
                status: 0,
            })
        );

        let final_path = fx.download_dir.join("seq_fixture.bin");
        assert_eq!(std::fs::read(&final_path).expect("read final"), payload);
        assert!(fx.part_files().is_empty());
        assert_eq!(
            fx.hook_guard.hooks.streaming_hash_hits.load(Ordering::Acquire),
            1
        );
        assert_eq!(
            fx.hook_guard.hooks.fallback_hash_reads.load(Ordering::Acquire),
            0
        );

        let prog = fx
            .wait_for_progress("express-127.0.0.1-1", |p| p.is_complete)
            .await;
        assert_eq!(prog.phase, TransferPhase::Completed);
        assert!(!prog.failed);

        fx.shutdown().await;
    }

    /// 2. 重复分块：重复发送同一块不会提前完成，补齐后回退文件校验并通过。
    #[tokio::test]
    async fn express_duplicate_chunks_do_not_complete_early_and_fallback_hash() {
        let fx = TestFixture::start().await;
        let payload = make_pattern_bytes(60 * 1024, 19);
        let expected_sha = sha256_hex(&payload);
        let mut client = fx
            .connect_and_begin(2, "dup_fixture.bin", payload.len() as i64, &expected_sha)
            .await;

        // 连续三次发送前半段 [0, 30 KiB)，累计发送 90 KiB > 60 KiB，但绝不能提前完成。
        for _ in 0..3 {
            let frame = TlvExpressFrame::Streamlet(TlvStreamlet {
                data: payload[..30 * 1024].to_vec(),
                stream_id: 2,
                offset: 0,
                state: 0,
            });
            write_express_socket_frame(&mut client, &frame, None)
                .await
                .expect("send dup chunk");
        }

        // 短暂等待确认未提前返回 StreamRcvEnd 且进度停在 30 KiB。
        let early = tokio::time::timeout(
            Duration::from_millis(80),
            read_express_socket_frame(&mut client, None),
        )
        .await;
        assert!(early.is_err(), "重复分块不应触发提前完成");
        let prog = fx
            .engine
            .get_progress("express-127.0.0.1-2")
            .expect("progress exists");
        assert_eq!(prog.transferred_bytes, (30 * 1024) as i64);
        assert!(!prog.is_complete);

        // 补齐后半段 [30 KiB, 60 KiB)。
        let tail = TlvExpressFrame::Streamlet(TlvStreamlet {
            data: payload[30 * 1024..].to_vec(),
            stream_id: 2,
            offset: (30 * 1024) as i64,
            state: 0,
        });
        write_express_socket_frame(&mut client, &tail, None)
            .await
            .expect("send tail chunk");

        let end = read_express_socket_frame(&mut client, None)
            .await
            .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 2,
                status: 0,
            })
        );
        assert_eq!(
            std::fs::read(fx.download_dir.join("dup_fixture.bin")).expect("read final"),
            payload
        );
        assert_eq!(
            fx.hook_guard.hooks.streaming_hash_hits.load(Ordering::Acquire),
            0
        );
        assert_eq!(
            fx.hook_guard.hooks.fallback_hash_reads.load(Ordering::Acquire),
            1
        );

        fx.shutdown().await;
    }

    /// 3. 乱序分块 & 重写覆盖块：回退最终文件复核并通过。
    #[tokio::test]
    async fn express_out_of_order_and_overwrite_chunks_fallback_hash_succeeds() {
        let fx = TestFixture::start().await;
        let payload = make_pattern_bytes(48 * 1024, 41);
        let expected_sha = sha256_hex(&payload);
        let mut client = fx
            .connect_and_begin(3, "ooo_fixture.bin", payload.len() as i64, &expected_sha)
            .await;

        // 先发后半段 [32 KiB, 48 KiB)，再发损坏的中间段，再发首段，最后用正确中间段覆盖修正。
        let chunks = vec![
            (32 * 1024, payload[32 * 1024..].to_vec()),
            (16 * 1024, vec![0xFF; 16 * 1024]),
            (0, payload[..16 * 1024].to_vec()),
        ];
        // 先只发送后半段和损坏中间段，确保在覆盖修正前不触发完成。
        for (offset, data) in &chunks[..2] {
            write_express_socket_frame(
                &mut client,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data: data.clone(),
                    stream_id: 3,
                    offset: *offset as i64,
                    state: 0,
                }),
                None,
            )
            .await
            .expect("send chunk");
        }
        // 用正确的中间段覆盖 [16 KiB, 32 KiB)。
        write_express_socket_frame(
            &mut client,
            &TlvExpressFrame::Streamlet(TlvStreamlet {
                data: payload[16 * 1024..32 * 1024].to_vec(),
                stream_id: 3,
                offset: (16 * 1024) as i64,
                state: 0,
            }),
            None,
        )
        .await
        .expect("send overwrite chunk");
        // 最后发送首段 [0, 16 KiB) 完成完整覆盖。
        write_express_socket_frame(
            &mut client,
            &TlvExpressFrame::Streamlet(TlvStreamlet {
                data: chunks[2].1.clone(),
                stream_id: 3,
                offset: 0,
                state: 0,
            }),
            None,
        )
        .await
        .expect("send head chunk");

        let end = read_express_socket_frame(&mut client, None)
            .await
            .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 3,
                status: 0,
            })
        );
        assert_eq!(
            std::fs::read(fx.download_dir.join("ooo_fixture.bin")).expect("read final"),
            payload
        );
        assert_eq!(
            fx.hook_guard.hooks.streaming_hash_hits.load(Ordering::Acquire),
            0
        );
        assert_eq!(
            fx.hook_guard.hooks.fallback_hash_reads.load(Ordering::Acquire),
            1
        );

        fx.shutdown().await;
    }

    /// 4. SHA-256 校验失败：删除 `.part`、无最终文件、`status=-1`、状态为失败。
    #[tokio::test]
    async fn express_sha256_mismatch_removes_part_and_marks_failed() {
        let fx = TestFixture::start().await;
        let payload = make_pattern_bytes(32 * 1024, 53);
        let wrong_sha = "0".repeat(64);
        let mut client = fx
            .connect_and_begin(4, "bad_sha.bin", payload.len() as i64, &wrong_sha)
            .await;

        write_express_socket_frame(
            &mut client,
            &TlvExpressFrame::Streamlet(TlvStreamlet {
                data: payload,
                stream_id: 4,
                offset: 0,
                state: 0,
            }),
            None,
        )
        .await
        .expect("send chunk");

        let end = read_express_socket_frame(&mut client, None)
            .await
            .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 4,
                status: -1,
            })
        );

        let prog = fx
            .wait_for_progress("express-127.0.0.1-4", |p| p.failed)
            .await;
        assert_eq!(prog.phase, TransferPhase::Failed);
        assert!(!prog.is_complete);
        assert!(!fx.download_dir.join("bad_sha.bin").exists());
        assert!(fx.part_files().is_empty());

        fx.shutdown().await;
    }

    /// 5. 断线中断：删除 `.part`、无最终文件、状态为失败，绝不报成功。
    #[tokio::test]
    async fn express_disconnect_mid_stream_cleans_part_and_marks_failed() {
        let fx = TestFixture::start().await;
        let payload = make_pattern_bytes(64 * 1024, 67);
        let mut client = fx
            .connect_and_begin(5, "dropped.bin", payload.len() as i64, "")
            .await;

        write_express_socket_frame(
            &mut client,
            &TlvExpressFrame::Streamlet(TlvStreamlet {
                data: payload[..16 * 1024].to_vec(),
                stream_id: 5,
                offset: 0,
                state: 0,
            }),
            None,
        )
        .await
        .expect("send partial chunk");
        // 主动断开连接。
        drop(client);

        let prog = fx
            .wait_for_progress("express-127.0.0.1-5", |p| p.failed)
            .await;
        assert_eq!(prog.phase, TransferPhase::Failed);
        assert!(!prog.is_complete);
        assert!(!fx.download_dir.join("dropped.bin").exists());
        assert!(fx.part_files().is_empty());

        fx.shutdown().await;
    }

    /// 6. 磁盘满 / 写入错误（注入写入失败）：删除 `.part`、`status=-1`、状态为失败。
    #[tokio::test]
    async fn express_disk_full_write_error_cleans_part_and_returns_error_status() {
        let fx = TestFixture::start().await;
        fx.hook_guard
            .hooks
            .fail_write_after_chunks
            .store(1, Ordering::Release);

        let payload = make_pattern_bytes(64 * 1024, 83);
        let mut client = fx
            .connect_and_begin(6, "disk_full.bin", payload.len() as i64, "")
            .await;

        for (idx, slice) in payload.chunks(16 * 1024).enumerate() {
            let _ = write_express_socket_frame(
                &mut client,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data: slice.to_vec(),
                    stream_id: 6,
                    offset: (idx * 16 * 1024) as i64,
                    state: 0,
                }),
                None,
            )
            .await;
        }

        let end = read_express_socket_frame(&mut client, None)
            .await
            .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 6,
                status: -1,
            })
        );

        let prog = fx
            .wait_for_progress("express-127.0.0.1-6", |p| p.failed)
            .await;
        assert_eq!(prog.phase, TransferPhase::Failed);
        assert!(!prog.is_complete);
        assert!(!fx.download_dir.join("disk_full.bin").exists());
        assert!(fx.part_files().is_empty());

        fx.shutdown().await;
    }

    /// 7. 慢盘期间用户取消 & `StopToken` 停止：迅速中断退出、清理 `.part`、绝不报成功。
    #[tokio::test]
    async fn express_slow_disk_user_cancel_and_stop_token_abort_quickly() {
        // 7a. 用户取消
        {
            let fx = TestFixture::start().await;
            fx.hook_guard.hooks.write_delay_ms.store(60, Ordering::Release);
            let total = 20 * 16 * 1024;
            let mut client = fx
                .connect_and_begin(7, "cancel_slow.bin", total as i64, "")
                .await;

            let sender = tokio::spawn(async move {
                let chunk = vec![0x5Au8; 16 * 1024];
                for i in 0..20 {
                    if write_express_socket_frame(
                        &mut client,
                        &TlvExpressFrame::Streamlet(TlvStreamlet {
                            data: chunk.clone(),
                            stream_id: 7,
                            offset: (i * 16 * 1024) as i64,
                            state: 0,
                        }),
                        None,
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                client
            });

            // 等写盘线程开始写第一块后再发起用户取消。
            tokio::time::timeout(
                Duration::from_secs(2),
                fx.hook_guard.hooks.wait_write_started(),
            )
            .await
            .expect("writer started");

            let cancel_at = Instant::now();
            fx.engine.request_cancel("express-127.0.0.1-7");

            let mut client = sender.await.expect("sender task");
            let end = tokio::time::timeout(
                Duration::from_millis(500),
                read_express_socket_frame(&mut client, None),
            )
            .await
            .expect("cancel reply timely")
            .expect("read StreamRcvEnd");
            assert_eq!(
                end,
                TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                    version: 0,
                    stream_id: 7,
                    status: -1,
                })
            );
            // 总共 20 块 * 60ms = 1200ms；取消应在远低于全量写盘耗时内完成。
            assert!(
                cancel_at.elapsed() < Duration::from_millis(500),
                "用户取消未及时中断慢盘写盘: {:?}",
                cancel_at.elapsed()
            );

            let prog = fx
                .engine
                .get_progress("express-127.0.0.1-7")
                .expect("progress kept as Cancelled");
            assert_eq!(prog.phase, TransferPhase::Cancelled);
            assert!(!prog.is_complete);
            assert!(!fx.download_dir.join("cancel_slow.bin").exists());
            assert!(fx.part_files().is_empty());

            fx.shutdown().await;
        }

        // 7b. StopToken 停止
        {
            let fx = TestFixture::start().await;
            fx.hook_guard.hooks.write_delay_ms.store(60, Ordering::Release);
            let total = 20 * 16 * 1024;
            let mut client = fx
                .connect_and_begin(8, "stop_slow.bin", total as i64, "")
                .await;

            let _sender = tokio::spawn(async move {
                let chunk = vec![0x3Cu8; 16 * 1024];
                for i in 0..20 {
                    if write_express_socket_frame(
                        &mut client,
                        &TlvExpressFrame::Streamlet(TlvStreamlet {
                            data: chunk.clone(),
                            stream_id: 8,
                            offset: (i * 16 * 1024) as i64,
                            state: 0,
                        }),
                        None,
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                fx.hook_guard.hooks.wait_write_started(),
            )
            .await
            .expect("writer started");

            let stop_at = Instant::now();
            fx.stop.request_stop();

            let prog = fx
                .wait_for_progress("express-127.0.0.1-8", |p| p.failed)
                .await;
            assert!(
                stop_at.elapsed() < Duration::from_millis(500),
                "StopToken 未及时中断慢盘写盘: {:?}",
                stop_at.elapsed()
            );
            assert_eq!(prog.phase, TransferPhase::Failed);
            assert!(!prog.is_complete);
            assert!(!fx.download_dir.join("stop_slow.bin").exists());
            assert!(fx.part_files().is_empty());

            fx.shutdown().await;
        }
    }

    /// 8. 慢盘期间同 Tokio 运行时并发任务低延迟响应（不被同步写盘饿死）与在途字节受限。
    #[test]
    fn express_slow_disk_does_not_starve_tokio_worker_and_bounds_inflight_bytes() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build 1-worker runtime");

        rt.block_on(async {
            let fx = TestFixture::start().await;
            // 每块写盘延迟 80ms，单 worker 运行时下若同步写盘会直接阻塞同运行时定时任务。
            fx.hook_guard.hooks.write_delay_ms.store(80, Ordering::Release);

            // 8 块 * 512 KiB = 4 MiB，再加 4 块使总发送达到 6 MiB > DEFAULT_EXPRESS_INFLIGHT_BYTES (4 MiB)。
            let chunk_len = 512 * 1024;
            let chunk_count = 12usize;
            let total = chunk_len * chunk_count;
            let mut client = fx
                .connect_and_begin(9, "slow_bounded.bin", total as i64, "")
                .await;

            let sender = tokio::spawn(async move {
                let data = vec![0x77u8; chunk_len];
                for i in 0..chunk_count {
                    if write_express_socket_frame(
                        &mut client,
                        &TlvExpressFrame::Streamlet(TlvStreamlet {
                            data: data.clone(),
                            stream_id: 9,
                            offset: (i * chunk_len) as i64,
                            state: 0,
                        }),
                        None,
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                client
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                fx.hook_guard.hooks.wait_write_started(),
            )
            .await
            .expect("writer started");

            // 在慢盘进行期间，同一单工作线程 Tokio 运行时上的并发异步任务必须保持低延迟。
            let mut max_jitter = Duration::ZERO;
            let mut observed_min_available = DEFAULT_EXPRESS_INFLIGHT_BYTES;
            for _ in 0..10 {
                let tick = Instant::now();
                tokio::time::sleep(Duration::from_millis(5)).await;
                let elapsed = tick.elapsed();
                let jitter = elapsed.saturating_sub(Duration::from_millis(5));
                if jitter > max_jitter {
                    max_jitter = jitter;
                }
                let avail = fx.engine.express_inflight_bytes.available_permits();
                observed_min_available = observed_min_available.min(avail);
                assert!(
                    avail <= DEFAULT_EXPRESS_INFLIGHT_BYTES,
                    "在途许可不应超过上限"
                );
            }
            assert!(
                max_jitter < Duration::from_millis(50),
                "慢盘写盘阻塞了共享 Tokio worker，最大抖动 {max_jitter:?}"
            );
            // 至少已有部分在途字节许可被占用并受限于 4 MiB。
            assert!(
                observed_min_available < DEFAULT_EXPRESS_INFLIGHT_BYTES,
                "应观测到在途字节信号量实际生效"
            );

            let mut client = sender.await.expect("sender finished");
            let end = read_express_socket_frame(&mut client, None)
                .await
                .expect("read StreamRcvEnd");
            assert_eq!(
                end,
                TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                    version: 0,
                    stream_id: 9,
                    status: 0,
                })
            );
            // 完成后全部许可应完整归还。
            assert_eq!(
                fx.engine.express_inflight_bytes.available_permits(),
                DEFAULT_EXPRESS_INFLIGHT_BYTES
            );

            fx.shutdown().await;
        });
    }

    /// 9. 动态照片：`StreamRcvEnd { status: 0 }` 先于提取完成返回；
    /// 合法动态照片后台生成 `_motion.mp4`；提取失败不影响主文件成功。
    #[tokio::test]
    async fn express_motion_photo_postprocess_runs_after_ack_and_failure_is_nonfatal() {
        // 9a. 合法动态照片：确认先于提取完成，随后后台生成 `_motion.mp4`
        {
            let fx = TestFixture::start().await;
            fx.hook_guard
                .hooks
                .postprocess_delay_ms
                .store(150, Ordering::Release);

            let (jpeg, expected_mp4) = build_sample_motion_photo(true);
            let expected_sha = sha256_hex(&jpeg);
            let mut client = fx
                .connect_and_begin(10, "live_fixture.jpg", jpeg.len() as i64, &expected_sha)
                .await;

            let sent_at = Instant::now();
            write_express_socket_frame(
                &mut client,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data: jpeg.clone(),
                    stream_id: 10,
                    offset: 0,
                    state: 0,
                }),
                None,
            )
            .await
            .expect("send motion photo");

            let end = read_express_socket_frame(&mut client, None)
                .await
                .expect("read StreamRcvEnd");
            let ack_elapsed = sent_at.elapsed();
            assert_eq!(
                end,
                TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                    version: 0,
                    stream_id: 10,
                    status: 0,
                })
            );
            assert!(
                ack_elapsed < Duration::from_millis(120),
                "StreamRcvEnd 应先于 150ms 后台提取完成返回，实际耗时 {ack_elapsed:?}"
            );

            let mp4_path = fx.download_dir.join("live_fixture_motion.mp4");
            // 等待后台提取完成。
            tokio::time::timeout(
                Duration::from_secs(2),
                fx.hook_guard.hooks.wait_postprocess_done(),
            )
            .await
            .expect("background postprocess completed");

            assert_eq!(
                std::fs::read(fx.download_dir.join("live_fixture.jpg")).expect("read main jpg"),
                jpeg
            );
            assert_eq!(
                std::fs::read(&mp4_path).expect("read extracted motion mp4"),
                expected_mp4
            );

            fx.shutdown().await;
        }

        // 9b. 提取失败的伪动态照片：主文件与传输结果仍为成功，不生成 `_motion.mp4`
        {
            let fx = TestFixture::start().await;
            let (bad_jpeg, _) = build_sample_motion_photo(false);
            let expected_sha = sha256_hex(&bad_jpeg);
            let mut client = fx
                .connect_and_begin(
                    11,
                    "broken_motion.jpg",
                    bad_jpeg.len() as i64,
                    &expected_sha,
                )
                .await;

            write_express_socket_frame(
                &mut client,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data: bad_jpeg.clone(),
                    stream_id: 11,
                    offset: 0,
                    state: 0,
                }),
                None,
            )
            .await
            .expect("send broken motion photo");

            let end = read_express_socket_frame(&mut client, None)
                .await
                .expect("read StreamRcvEnd");
            assert_eq!(
                end,
                TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                    version: 0,
                    stream_id: 11,
                    status: 0,
                })
            );

            tokio::time::timeout(
                Duration::from_secs(2),
                fx.hook_guard.hooks.wait_postprocess_done(),
            )
            .await
            .expect("background postprocess finished");

            let prog = fx
                .wait_for_progress("express-127.0.0.1-11", |p| p.is_complete)
                .await;
            assert_eq!(prog.phase, TransferPhase::Completed);
            assert!(!prog.failed);
            assert_eq!(
                std::fs::read(fx.download_dir.join("broken_motion.jpg")).expect("read main jpg"),
                bad_jpeg
            );
            assert!(!fx.download_dir.join("broken_motion_motion.mp4").exists());

            fx.shutdown().await;
        }
    }

    /// 10. 取消后的同一 `stream_id` 可在后续重连中复用并完整成功，不被旧取消标记误杀。
    #[tokio::test]
    async fn express_cancelled_stream_id_can_be_reused_for_next_transfer() {
        let fx = TestFixture::start().await;
        fx.hook_guard.hooks.write_delay_ms.store(60, Ordering::Release);

        let first_total = 10 * 16 * 1024;
        let mut first_client = fx
            .connect_and_begin(1, "reused_first.bin", first_total as i64, "")
            .await;

        let sender = tokio::spawn(async move {
            let chunk = vec![0xA5u8; 16 * 1024];
            for i in 0..10 {
                if write_express_socket_frame(
                    &mut first_client,
                    &TlvExpressFrame::Streamlet(TlvStreamlet {
                        data: chunk.clone(),
                        stream_id: 1,
                        offset: (i * 16 * 1024) as i64,
                        state: 0,
                    }),
                    None,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            first_client
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            fx.hook_guard.hooks.wait_write_started(),
        )
        .await
        .expect("first writer started");

        fx.engine.request_cancel("express-127.0.0.1-1");
        let mut first_client = sender.await.expect("first sender finished");
        let first_end = tokio::time::timeout(
            Duration::from_secs(2),
            read_express_socket_frame(&mut first_client, None),
        )
        .await
        .expect("first cancel reply timely")
        .expect("read first StreamRcvEnd");
        assert_eq!(
            first_end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 1,
                status: -1,
            })
        );
        drop(first_client);
        assert!(fx.part_files().is_empty());
        assert!(!fx.download_dir.join("reused_first.bin").exists());

        // 同 IP、同 stream_id = 1 发起第二次传输，必须清除历史取消标记并成功完成。
        fx.hook_guard.hooks.write_delay_ms.store(0, Ordering::Release);
        let second_payload = make_pattern_bytes(48 * 1024, 91);
        let expected_sha = sha256_hex(&second_payload);
        let mut second_client = fx
            .connect_and_begin(
                1,
                "reused_second.bin",
                second_payload.len() as i64,
                &expected_sha,
            )
            .await;

        let chunk_size = 16 * 1024;
        for (idx, slice) in second_payload.chunks(chunk_size).enumerate() {
            write_express_socket_frame(
                &mut second_client,
                &TlvExpressFrame::Streamlet(TlvStreamlet {
                    data: slice.to_vec(),
                    stream_id: 1,
                    offset: (idx * chunk_size) as i64,
                    state: 0,
                }),
                None,
            )
            .await
            .expect("send second chunk");
        }

        let second_end = tokio::time::timeout(
            Duration::from_secs(2),
            read_express_socket_frame(&mut second_client, None),
        )
        .await
        .expect("second completion timely")
        .expect("read second StreamRcvEnd");
        assert_eq!(
            second_end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 1,
                status: 0,
            })
        );

        let prog = fx
            .wait_for_progress("express-127.0.0.1-1", |p| p.is_complete)
            .await;
        assert_eq!(prog.phase, TransferPhase::Completed);
        assert!(!prog.failed);
        assert_eq!(
            std::fs::read(&prog.local_path).expect("read second final file"),
            second_payload
        );
        assert!(fx.part_files().is_empty());

        fx.shutdown().await;
    }

    /// 11. 两条并发 Express 连接传输完全相同的文件名：原子 `persist_noclobber` 避免互相覆盖，
    /// 各自落盘路径互异、内容完整，且 `active_progress.local_path` 与实际提交路径一致。
    #[tokio::test]
    async fn express_concurrent_same_filename_commits_without_overwrite() {
        let fx = TestFixture::start().await;
        let payload_a = make_pattern_bytes(64 * 1024, 13);
        let payload_b = make_pattern_bytes(64 * 1024, 79);
        let sha_a = sha256_hex(&payload_a);
        let sha_b = sha256_hex(&payload_b);

        // 先同时完成两次 StreamSnd 握手，确保二者初始化阶段观察到同一候选文件名。
        let client_a = fx
            .connect_and_begin(21, "same_name.bin", payload_a.len() as i64, &sha_a)
            .await;
        let client_b = fx
            .connect_and_begin(22, "same_name.bin", payload_b.len() as i64, &sha_b)
            .await;

        let send_all = |mut client: TcpStream, stream_id: i32, payload: Vec<u8>| async move {
            let chunk_size = 16 * 1024;
            for (idx, slice) in payload.chunks(chunk_size).enumerate() {
                write_express_socket_frame(
                    &mut client,
                    &TlvExpressFrame::Streamlet(TlvStreamlet {
                        data: slice.to_vec(),
                        stream_id,
                        offset: (idx * chunk_size) as i64,
                        state: 0,
                    }),
                    None,
                )
                .await
                .expect("send concurrent chunk");
            }
            let end = tokio::time::timeout(
                Duration::from_secs(5),
                read_express_socket_frame(&mut client, None),
            )
            .await
            .expect("concurrent StreamRcvEnd timely")
            .expect("read concurrent StreamRcvEnd");
            assert_eq!(
                end,
                TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                    version: 0,
                    stream_id,
                    status: 0,
                })
            );
        };

        tokio::join!(
            send_all(client_a, 21, payload_a.clone()),
            send_all(client_b, 22, payload_b.clone()),
        );

        let prog_a = fx
            .wait_for_progress("express-127.0.0.1-21", |p| p.is_complete)
            .await;
        let prog_b = fx
            .wait_for_progress("express-127.0.0.1-22", |p| p.is_complete)
            .await;
        assert_eq!(prog_a.phase, TransferPhase::Completed);
        assert_eq!(prog_b.phase, TransferPhase::Completed);
        assert_ne!(
            prog_a.local_path, prog_b.local_path,
            "并发同名文件必须提交到互不相同的目标路径"
        );
        assert_eq!(
            std::fs::read(&prog_a.local_path).expect("read committed file A"),
            payload_a
        );
        assert_eq!(
            std::fs::read(&prog_b.local_path).expect("read committed file B"),
            payload_b
        );
        assert!(fx.part_files().is_empty());

        fx.shutdown().await;
    }

    /// 12. 在 `Finish` 提交阶段触发用户取消：下载目录内既无 `.part` 临时文件，也无最终提交文件。
    #[tokio::test]
    async fn express_cancel_during_finish_leaves_neither_part_nor_final_file() {
        let fx = TestFixture::start().await;
        fx.hook_guard
            .hooks
            .finish_delay_ms
            .store(150, Ordering::Release);

        let payload = make_pattern_bytes(32 * 1024, 37);
        let expected_sha = sha256_hex(&payload);
        let mut client = fx
            .connect_and_begin(31, "cancel_finish.bin", payload.len() as i64, &expected_sha)
            .await;

        write_express_socket_frame(
            &mut client,
            &TlvExpressFrame::Streamlet(TlvStreamlet {
                data: payload,
                stream_id: 31,
                offset: 0,
                state: 0,
            }),
            None,
        )
        .await
        .expect("send full payload");

        // 等待写盘线程进入 Finish 提交窗口后再发起用户取消。
        tokio::time::timeout(
            Duration::from_secs(2),
            fx.hook_guard.hooks.wait_finish_started(),
        )
        .await
        .expect("finish stage started");

        fx.engine.request_cancel("express-127.0.0.1-31");

        let end = tokio::time::timeout(
            Duration::from_secs(2),
            read_express_socket_frame(&mut client, None),
        )
        .await
        .expect("cancel during finish reply timely")
        .expect("read StreamRcvEnd");
        assert_eq!(
            end,
            TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                version: 0,
                stream_id: 31,
                status: -1,
            })
        );

        let prog = fx
            .engine
            .get_progress("express-127.0.0.1-31")
            .expect("cancelled progress exists");
        assert_eq!(prog.phase, TransferPhase::Cancelled);
        assert!(!prog.is_complete);
        assert!(fx.part_files().is_empty());
        let remaining_files: Vec<PathBuf> = std::fs::read_dir(&fx.download_dir)
            .expect("read download_dir")
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        assert!(
            remaining_files.is_empty(),
            "Finish 阶段取消后下载目录不应残留任何临时或最终文件: {remaining_files:?}"
        );

        fx.shutdown().await;
    }
}
