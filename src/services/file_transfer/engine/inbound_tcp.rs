//! MiShare 入站 TCP 监听、ExpressChannel 入站流与旧版 PC HTTP/WebSocket 协议处理。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use super::protocol::{FileChunkPacket, FileTransferMetaRequest, FileTransferMetaResponse};
use super::{format_bytes_human, unique_destination_path, FileTransferEngine, TransferProgress};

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
        if !self.is_inbound_enabled() {
            debug!(%peer_addr, "Rejecting inbound MiShare TCP stream while cross-device flow is disabled");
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
    pub async fn handle_inbound_express_stream(
        &self,
        stream: &mut tokio::net::TcpStream,
        peer_addr: std::net::SocketAddr,
        session_key: Option<&[u8; 16]>,
        stop: &interconnect_core::driver_api::StopToken,
    ) -> Result<()> {
        use super::protocol::{
            read_express_socket_frame, MishareControlSession, write_express_socket_frame,
            TlvBytes, TlvExpressFrame, TlvHandshake, TlvStreamRcvBegin, TlvStreamRcvEnd,
            EXPRESS_STREAMLET_CHUNK_SIZE,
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
        let mut control = MishareControlSession::default();
        let mut last_recv_buf = None;

        loop {
            let next = tokio::select! {
                _ = stop.cancelled() => break,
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
                    write_express_socket_frame(stream, &reply, session_key).await?;
                }
                TlvExpressFrame::Bytes(tlv_bytes) => {
                    let wrapped = TlvExpressFrame::Bytes(tlv_bytes).encode();
                    if let Some(resp_encoded) = control.handle(self, &wrapped, None, || tcp_confirmation_alive(stream)) {
                        if let Ok(resp_frame) = TlvExpressFrame::decode(&resp_encoded) {
                            write_express_socket_frame(stream, &resp_frame, session_key).await?;
                        }
                    }
                }
                TlvExpressFrame::StreamSnd(snd) => {
                    let download_dir = self.download_dir();
                    std::fs::create_dir_all(&download_dir)?;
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
                    let accepted = self.prompt_mishare_inbound_confirmation_with_pump(
                        &safe_name,
                        snd.content_length.max(0),
                        &peer_addr.ip().to_string(),
                        || !stop.is_stopped() && tcp_confirmation_alive(stream),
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
                    stop.check()?;
                    let final_path = unique_destination_path(&download_dir.join(&safe_name));
                    let part_path = download_dir.join(format!(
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
                    self.progress_changed(&transfer_id);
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
                            expected_sha256: snd.file_tag,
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
                    let Some(st) = streams.get(&chunk.stream_id) else {
                        continue;
                    };
                    if self.is_cancelled(&st.transfer_id) {
                        let transfer_id = st.transfer_id.clone();
                        let part_path = st.part_path.clone();
                        streams.remove(&chunk.stream_id);
                        let _ = std::fs::remove_file(&part_path);
                        self.remove_progress(&transfer_id);
                        info!(%transfer_id, "MiShare inbound express transfer cancelled by user");
                        let end = TlvExpressFrame::StreamRcvEnd(TlvStreamRcvEnd {
                            version: 0,
                            stream_id: chunk.stream_id,
                            status: -1,
                        });
                        write_express_socket_frame(stream, &end, session_key).await?;
                        let cancel = TlvExpressFrame::Bytes(TlvBytes {
                            version: 0,
                            data: super::protocol::encode_mishare_cancel_frame(&transfer_id),
                            msg_type: 0,
                        });
                        let _ = write_express_socket_frame(stream, &cancel, session_key).await;
                        continue;
                    }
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
                        p.speed_bps = self.sample_rate(&st.transfer_id, st.received_bytes);
                        if is_done {
                            p.phase = super::TransferPhase::AwaitingConfirmation;
                            p.speed_bps = 0;
                        }
                    }

                    self.progress_changed(&st.transfer_id);
                    if !is_done {
                        self.apply_inbound_tcp_backpressure(stream, &mut last_recv_buf, stop)
                            .await;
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
                            let actual = hex::encode(hasher.finalize());
                            if !actual.eq_ignore_ascii_case(st.expected_sha256.trim()) {
                                let failed_id = st.transfer_id.clone();
                                let _ = std::fs::remove_file(&st.part_path);
                                self.mark_failed(&failed_id, "SHA-256 校验失败");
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
                        let _ = super::super::media_converter::postprocess_received_file(&st.final_path);
                        let completed_name = st.file_name.clone();
                        let completed_path = st.final_path.clone();
                        self.update_outbound_progress(&st.transfer_id, st.total_bytes, true);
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
                            completed_path,
                        );
                    }
                }
                TlvExpressFrame::StreamRcvBegin(_) | TlvExpressFrame::StreamRcvEnd(_) => {}
            }
        }

        for (_, st) in streams.drain() {
            let _ = std::fs::remove_file(&st.part_path);
            self.mark_failed(&st.transfer_id, "连接中断，传输未完成");
        }
        Ok(())
    }

    /// 处理旧版 PC MiShare HTTP 入口：
    /// `pc/send/b.java` 的 `/api/1.0/{fileinfo,file,report,taskcomplete,fileverify}`、
    /// netty 服务的 `/download` 与 `/thumbnail`，以及 `/websocket` 进度通道（`D1/l.java`）。
    pub(crate) async fn handle_inbound_pc_http_request(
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
            let mut tasks = self.pc_tasks.lock().unwrap();
            let thumbnails = self.pc_thumbnails.lock().unwrap();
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
