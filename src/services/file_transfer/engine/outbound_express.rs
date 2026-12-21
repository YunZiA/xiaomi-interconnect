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
        use super::protocol::{
            read_express_socket_frame, write_express_socket_frame, MiShareFileInfo,
            MiShareFileSendComplete, MiShareFileSendProtocol, MiShareFileSendRequest,
            MiShareFileSendRequestResponse, MiShareFileSendCompleteResponse, TlvBytes, TlvExpressFrame, TlvHandshake, TlvStreamSnd,
            TlvStreamlet, EXPRESS_STREAMLET_CHUNK_SIZE, MISHARE_TAG_FILE_SEND_COMPLETE,
            MISHARE_TAG_FILE_SEND_REQUEST, MISHARE_TAG_FILE_SEND_RESPONSE, MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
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
        if let TlvExpressFrame::Bytes(resp_bytes) = resp_frame {
            let resp_proto = MiShareFileSendProtocol::decode(&resp_bytes.data[..])
                .context("Invalid MiShareFileSendProtocol in FileSendResponse")?;
            if resp_proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                let send_resp = MiShareFileSendRequestResponse::decode(&resp_proto.body[..])
                    .context("Invalid MiShareFileSendRequestResponse")?;
                anyhow::ensure!(send_resp.request_id == 1 && send_resp.task_id == transfer_id, "互传接收确认身份不匹配");
                if send_resp.reject_reason != 0 {
                    self.mark_failed(&transfer_id, format!("手机拒绝互传请求 ({})", send_resp.reject_reason));
                    bail!(
                        "Peer rejected MiShare FileSendRequest with reject_reason={}",
                        send_resp.reject_reason
                    );
                }
            } else { bail!("未收到互传接收确认"); }
        } else {
            bail!("Unexpected ExpressChannel frame awaiting FileSendResponse: {resp_frame:?}");
        }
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
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_express_socket_frame(&mut stream, session_key),
        )
        .await.context("等待互传业务完成确认超时")??;
        let TlvExpressFrame::Bytes(reply) = reply else { bail!("互传完成确认格式错误"); };
        let response = MiShareFileSendProtocol::decode(reply.data.as_slice())?;
        anyhow::ensure!(response.tag == MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE, "未收到互传业务完成确认");
        let confirmation = MiShareFileSendCompleteResponse::decode(response.body.as_slice())?;
        anyhow::ensure!(confirmation.request_id == 1 && confirmation.task_id == transfer_id, "互传完成确认身份不匹配");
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
