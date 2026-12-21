//! MiShare ExpressChannel (`libmiexpress-jni.so`) 出站文件流传输实现。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use tracing::info;

use super::{FileTransferEngine, TransferProgress};

impl FileTransferEngine {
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

        // 在发起连接前预设 4 MiB TCP 缓冲区，使三次握手阶段即协商大窗口缩放因子（WSOPT）。
        let tcp_socket = if target_addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        }
        .context("Failed to create ExpressChannel TCP socket")?;
        let _ = tcp_socket.set_send_buffer_size(4 * 1024 * 1024);
        let _ = tcp_socket.set_recv_buffer_size(4 * 1024 * 1024);
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tcp_socket.connect(target_addr),
        )
        .await
        .context("ExpressChannel TCP connection timed out")?
        .context("Failed to connect to ExpressChannel peer")?;
        let _ = stream.set_nodelay(true);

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
                failed: false,
                error_message: String::new(),
                start_time_ms: now,
                speed_bps: 0,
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
                device_name: crate::paths::default_device_name().to_string(),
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

        // 4. 顺序缓冲读取本地文件并发送 128 KiB TlvStreamlet 分块（避免逐块重复打开/seek 文件）
        let outbound_file = std::fs::File::open(file_path)
            .with_context(|| format!("Failed to open outbound file {}", file_path.display()))?;
        let mut file_reader = std::io::BufReader::with_capacity(1024 * 1024, outbound_file);
        let mut chunk_buf = vec![0u8; EXPRESS_STREAMLET_CHUNK_SIZE];
        let mut offset = 0i64;
        let mut last_progress_at = std::time::Instant::now();
        for chunk_idx in 0..total_chunks {
            if self.is_cancelled(&transfer_id) {
                self.clear_cancel(&transfer_id);
                let _ = write_express_socket_frame(
                    &mut stream,
                    &TlvExpressFrame::Bytes(TlvBytes {
                        version: 0,
                        data: super::protocol::encode_mishare_cancel_frame(&transfer_id),
                        msg_type: 0,
                    }),
                    session_key,
                )
                .await;
                info!(%transfer_id, "MiShare outbound transfer cancelled by user; cancel sent to phone");
                bail!("MiShare transfer cancelled by user");
            }
            let n = super::read_full_chunk(&mut file_reader, &mut chunk_buf)
                .with_context(|| format!("Failed to read outbound file {}", file_path.display()))?;
            let data = chunk_buf[..n].to_vec();
            let chunk_len = n as i64;
            let is_last = offset + chunk_len >= file_size || chunk_idx + 1 == total_chunks;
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
            if is_last || last_progress_at.elapsed() >= std::time::Duration::from_millis(50) {
                last_progress_at = std::time::Instant::now();
                let sampled_bps = self.sample_rate(&transfer_id, offset);
                if let Some(p) = self.active_progress.write().unwrap().get_mut(&transfer_id) {
                    p.received_chunks = chunk_idx + 1;
                    p.transferred_bytes = offset;
                    p.speed_bps = sampled_bps;
                }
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
}
