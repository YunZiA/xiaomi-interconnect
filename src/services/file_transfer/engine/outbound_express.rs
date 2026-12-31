//! MiShare ExpressChannel (`libmiexpress-jni.so`) 出站文件流传输实现。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use tracing::info;

use super::{ExpressConnectUnavailable, FileTransferEngine, TransferProgress, TransferPhase};

fn classify_connect_error(error: std::io::Error) -> anyhow::Error {
    use std::io::ErrorKind::*;
    let unavailable = matches!(error.kind(),
        ConnectionRefused | ConnectionAborted | ConnectionReset | NotConnected |
        TimedOut | AddrNotAvailable | NetworkUnreachable | HostUnreachable | Unsupported);
    let error = anyhow::Error::new(error);
    if unavailable { ExpressConnectUnavailable(error).into() } else { error }
}

impl FileTransferEngine {
    /// 通过小米 `ExpressChannel`（`libmiexpress-jni.so`）协议向对端流式发送本地文件
    /// （`TlvHandshake` -> `FileSendRequest` -> `TlvStreamSnd` -> `TlvStreamRcvBegin` -> 128 KiB `TlvStreamlet` -> `TlvStreamRcvEnd`）。
    pub async fn send_file_via_express_channel(
        &self,
        target_addr: std::net::SocketAddr,
        file_path: &Path,
        transfer_id: &str,
        session_key: Option<&[u8; 16]>,
    ) -> Result<TransferProgress> {
        anyhow::ensure!(self.primary_send_enabled(), "主身份未分配互传发送权限");
        anyhow::ensure!(self.express_enabled(), "当前主身份不支持固定端口互传");
        use super::protocol::{
            evaluate_mishare_send_request_response, is_peer_closed_after_stream_ack,
            read_express_socket_frame, validate_mishare_complete_response,
            write_express_socket_frame, MiShareFileInfo, MiShareFileSendComplete,
            MiShareFileSendCompleteResponse, MiShareFileSendProtocol, MiShareFileSendRequest,
            MiShareFileSendRequestResponse, MiShareSendRequestReply, TlvBytes, TlvExpressFrame,
            TlvHandshake, TlvStreamSnd, TlvStreamlet, EXPRESS_STREAMLET_CHUNK_SIZE,
            MISHARE_TAG_FILE_SEND_CANCEL, MISHARE_TAG_FILE_SEND_COMPLETE,
            MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE, MISHARE_TAG_FILE_SEND_ERROR,
            MISHARE_TAG_FILE_SEND_REQUEST, MISHARE_TAG_FILE_SEND_RESPONSE,
        };
        use prost::Message;

        let transfer_id = transfer_id.to_string();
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
        .map_err(classify_connect_error).context("创建 Express TCP 套接字失败")?;
        let _ = tcp_socket.set_send_buffer_size(4 * 1024 * 1024);
        let _ = tcp_socket.set_recv_buffer_size(4 * 1024 * 1024);
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tcp_socket.connect(target_addr),
        )
        .await
        .map_err(|error| ExpressConnectUnavailable(anyhow::Error::new(error)))?
        .map_err(classify_connect_error).context("连接 Express 对端失败")?;
        let _ = stream.set_nodelay(true);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.begin_outbound_progress(&meta);
        self.set_transfer_context(&transfer_id, "", "Wi-Fi", Some(file_path));
        anyhow::ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");

        // 1. TlvHandshake 握手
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

        // 2. 通过 TlvBytes 发送 FileSendRequest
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
        anyhow::ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");
        self.set_transfer_phase(&transfer_id, TransferPhase::AwaitingAcceptance);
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
        let peer_task_id = if let TlvExpressFrame::Bytes(resp_bytes) = resp_frame {
            let resp_proto = MiShareFileSendProtocol::decode(&resp_bytes.data[..])
                .context("Invalid MiShareFileSendProtocol in FileSendResponse")?;
            if resp_proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                let send_resp = MiShareFileSendRequestResponse::decode(&resp_proto.body[..])
                    .context("Invalid MiShareFileSendRequestResponse")?;
                match evaluate_mishare_send_request_response(&transfer_id, &send_resp) {
                    MiShareSendRequestReply::Rejected(reason) => {
                        self.mark_rejected(&transfer_id, &reason);
                        bail!(
                            "Peer rejected MiShare FileSendRequest with reject_reason={reason}"
                        );
                    }
                    MiShareSendRequestReply::Accepted { peer_task_id } => peer_task_id,
                }
            } else if matches!(
                resp_proto.tag,
                MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR
            ) {
                bail!("手机取消或中止了隔空互传 (tag={})", resp_proto.tag);
            } else {
                bail!("未收到互传接收确认");
            }
        } else {
            bail!("Unexpected ExpressChannel frame awaiting FileSendResponse: {resp_frame:?}");
        };
        anyhow::ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");
        self.set_transfer_phase(&transfer_id, TransferPhase::Transferring);
        // 3. 发送 TlvStreamSnd 并等待 TlvStreamRcvBegin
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
                file_tag: meta.sha256_hash.clone(),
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

        // 4. 顺序缓冲读取本地文件并边读边校验 SHA-256，防止文件在排队或发送期间被等长替换。
        let outbound_file = std::fs::File::open(file_path)
            .with_context(|| format!("Failed to open outbound file {}", file_path.display()))?;
        let mut file_reader = super::HashingReader::new(std::io::BufReader::with_capacity(
            1024 * 1024,
            outbound_file,
        ));
        let mut chunk_buf = vec![0u8; EXPRESS_STREAMLET_CHUNK_SIZE];
        let mut offset = 0i64;
        let mut last_progress_at = std::time::Instant::now();
        for chunk_idx in 0..total_chunks {
            if self.is_cancelled(&transfer_id) {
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
            if is_last {
                let actual_size = offset + chunk_len;
                let actual_hash = file_reader.finalize_hex();
                // 未声明摘要（字段为空）时只保留长度一致性检查，跳过 SHA-256 比对。
                let hash_mismatch =
                    !meta.sha256_hash.is_empty() && actual_hash != meta.sha256_hash;
                if actual_size != file_size || hash_mismatch {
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
                    bail!("发送过程中文件内容已发生变化，已中止提交（SHA-256 或长度与声明不一致）");
                }
            }
            if let Some(coordinator) = self.rate_coordinator() {
                let wait = coordinator.acquire_outbound_budget(data.len());
                if !wait.is_zero() {
                    let deadline = tokio::time::Instant::now() + wait;
                    while tokio::time::Instant::now() < deadline {
                        if self.is_cancelled(&transfer_id) {
                            let _ = write_express_socket_frame(
                                &mut stream,
                                &TlvExpressFrame::Bytes(TlvBytes {
                                    version: 0,
                                    data: super::protocol::encode_mishare_cancel_frame(
                                        &transfer_id,
                                    ),
                                    msg_type: 0,
                                }),
                                session_key,
                            )
                            .await;
                            info!(
                                %transfer_id,
                                "MiShare outbound transfer cancelled by user during rate pacing"
                            );
                            bail!("MiShare transfer cancelled by user");
                        }
                        let slice = deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .min(std::time::Duration::from_millis(10));
                        if !slice.is_zero() {
                            tokio::time::sleep(slice).await;
                        }
                    }
                }
            }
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
                self.update_outbound_progress(&transfer_id, offset, false);
            }
        }

        // 5. 等待 TlvStreamRcvEnd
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

        // 6. 发送 FileSendComplete
        anyhow::ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");
        self.set_transfer_phase(&transfer_id, TransferPhase::AwaitingConfirmation);
        let comp_proto = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE,
            body: MiShareFileSendComplete {
                request_id: 1,
                job_id: transfer_id.clone(),
            }
            .encode_to_vec(),
            version: 1,
        };
        write_express_socket_frame(
            &mut stream,
            &TlvExpressFrame::Bytes(TlvBytes {
                version: 0,
                data: comp_proto.encode_to_vec(),
                msg_type: 0,
            }),
            session_key,
        )
        .await?;
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await
        {
            Ok(Ok(TlvExpressFrame::Bytes(reply))) => {
                let response = MiShareFileSendProtocol::decode(reply.data.as_slice())?;
                if response.tag == MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE {
                    let confirmation =
                        MiShareFileSendCompleteResponse::decode(response.body.as_slice())?;
                    validate_mishare_complete_response(
                        &transfer_id,
                        peer_task_id.as_deref(),
                        &confirmation,
                    )?;
                } else if matches!(
                    response.tag,
                    MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR
                ) {
                    bail!("手机取消或中止了隔空互传 (tag={})", response.tag);
                }
            }
            Ok(Ok(other)) => {
                bail!("互传完成确认格式错误: {other:?}");
            }
            Ok(Err(error))
                if !self.is_cancelled(&transfer_id) && is_peer_closed_after_stream_ack(&error) =>
            {
                info!(
                    %transfer_id,
                    %error,
                    "Express 通道已完成流结束确认且对端直接关闭连接，按完成收尾"
                );
            }
            Ok(Err(error)) => return Err(error),
            Err(_elapsed) => {
                bail!("等待 Express 对端返回完成确认 (FileSendCompleteResponse) 超时");
            }
        }
        anyhow::ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");
        self.update_outbound_progress(&transfer_id, file_size, true);
        self.get_progress(&transfer_id)
            .ok_or_else(|| anyhow::anyhow!("ExpressChannel transfer progress missing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind::*;

    #[test]
    fn express_availability_marker_is_only_for_known_connect_failures() {
        for kind in [ConnectionRefused, TimedOut, NetworkUnreachable, Unsupported] {
            assert!(classify_connect_error(std::io::Error::from(kind)).is::<ExpressConnectUnavailable>());
        }
        for kind in [PermissionDenied, InvalidInput, InvalidData, Other] {
            assert!(!classify_connect_error(std::io::Error::from(kind)).is::<ExpressConnectUnavailable>());
        }
        assert!(!anyhow::Error::new(std::io::Error::from(ConnectionReset)).is::<ExpressConnectUnavailable>());
    }
}
