//! MiShare 已协商的 Socket-Proxy 入站控制和数据传输。通道通用握手由 SDK 负责。
use super::channel_inbound::*;
use super::channel_wire::parse_mishare_packet_file_metadata;
use super::FileTransferEngine;
use crate::continuity::channel_rpc::*;
use anyhow::Context;
use prost::Message;
use std::{collections::HashMap, io::Write, sync::Arc, time::Duration};
use interconnect_core::driver_api::StopToken;
use super::receive_gate::{ExpressReceiveGate, ExpressReceiveScope};

fn socket_confirmation_alive(
    stream: &mut EncryptedChannelStream<'_>,
) -> bool {
    stream.inspect_pending_control(|packet| {
        // 取消控制通常为单分片；保留原队列供控制循环处理。
        let Ok(payload) = unwrap_packet_bytes(packet) else { return true; };
        use super::protocol::{MiShareFileSendProtocol, TlvExpressFrame, MISHARE_TAG_FILE_SEND_CANCEL, MISHARE_TAG_FILE_SEND_ERROR};
        let inner = match TlvExpressFrame::decode(payload) {
            Ok(TlvExpressFrame::Bytes(bytes)) if bytes.msg_type == 0 => bytes.data,
            _ => payload.to_vec(),
        };
        !MiShareFileSendProtocol::decode(inner.as_slice()).is_ok_and(|proto| {
            matches!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR)
        })
    }).unwrap_or(false)
}

/// 对端中途取消发送时 TCP 同样会 EOF，因此「传输结束」必须用字节数判定：
/// 只有收到声明长度才算收完，否则半个文件会被当成成功接收。
fn inbound_stream_complete(expected: usize, received: usize) -> bool {
    expected == 0 || received >= expected
}

pub(crate) fn serve_mishare_socket(
    socket: P2pSocket,
    transfer: Arc<FileTransferEngine>,
    stop: StopToken,
) -> anyhow::Result<()> {
    let interconnect_core::sdk::protocol::channel_rpc::ChannelSocketConnection {
        mut session,
        server_channel_id,
        transport_key,
        max_fragment_plaintext_len,
    } = socket.connection;
    let stream = EncryptedChannelStream::new(&mut session, transport_key)
        .with_max_fragment_plaintext_len(max_fragment_plaintext_len)
        .with_transport_liveness(stop, socket.route_alive);
    // 没有完整证书证明的历史独立互传入口只能人工确认。
    serve_mishare_stream(stream, server_channel_id, transfer, None)
}

pub(crate) fn serve_mishare_stream(
    mut stream: EncryptedChannelStream<'_>,
    server_channel_id: u32,
    transfer: Arc<FileTransferEngine>,
    authenticated_account: Option<&str>,
) -> anyhow::Result<()> {
    anyhow::ensure!(stream.is_open() && transfer.is_inbound_enabled(), "互传接收已关闭");
    let liveness = stream.liveness();
    let alive = || liveness.is_open();
    let transport_key = stream.compatibility_data_key();
    let stream_id_store = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let eof_reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let received_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shared_meta = std::sync::Arc::new(std::sync::Mutex::new((
        format!("inbound-ch-{server_channel_id}"),
        String::from("mishare_received_file.bin"),
        0usize,
    )));
    let receive_gate = Arc::new(ExpressReceiveGate::default());

    let temp_file_path =
        prepare_inbound_part_path(&transfer, &format!("express_{server_channel_id}"));
    let inbound_finalizer = Some(MishareInboundFinalizer {
        context: transfer.clone(),
        shared_meta: std::sync::Arc::clone(&shared_meta),
        received_bytes: std::sync::Arc::clone(&received_bytes),
        temp_file_path: temp_file_path.clone(),
        active: std::sync::atomic::AtomicBool::new(false),
    });
    // 先回收数据线程再清理临时文件（Windows 文件句柄不能在写入中 rename/delete）。
    let mut receive_scope = ExpressReceiveScope::new(receive_gate.clone());
    let data_port = {
        let tcp_listener = bind_express_tcp_listener()?;
        let data_port = tcp_listener.local_addr()?.port();
        tracing::info!(
            server_channel_id,
            data_port,
            "Bound ExpressDataSocket TCP listener!"
        );
        let worker = spawn_express_data_socket_receiver(
            transfer.clone(),
            tcp_listener,
            data_port,
            transport_key,
            temp_file_path.clone(),
            std::sync::Arc::clone(&shared_meta),
            std::sync::Arc::clone(&stream_id_store),
            std::sync::Arc::clone(&eof_reached),
            std::sync::Arc::clone(&received_bytes),
            receive_gate.clone(),
            {
                let liveness = liveness.clone();
                move || liveness.is_open()
            },
        )?;
        receive_scope.install_worker(worker);
        data_port
    };

    let mut rcv_end_sent = false;
    let mut handshake_sent = false;
    // 手机在本通道上用的是 TLV 包装（ExpressChannel）还是裸协议，取消帧要按同一形态回。
    let mut express_tlv_mode = false;
    let channel_connected_at = std::time::Instant::now();
    let mut saved_filename = String::from("mishare_received_file.bin");
    let mut pending_default_size: usize = 0;
    let mut pending_mishare_files: HashMap<String, (String, usize)> = HashMap::new();
    let mut control_session =
        crate::services::file_transfer::protocol::MishareControlSession::default();
    let mut session_user_decision: Option<bool> = None;
    loop {
        anyhow::ensure!(alive(), "互传逻辑通道已关闭");
        anyhow::ensure!(transfer.is_inbound_enabled(), "互传接收已禁用");
        tracing::debug!(
            server_channel_id,
            "serve_socket_channel waiting for business packet..."
        );
        let request = {
            let mut req = None;
            let loop_deadline = std::time::Instant::now() + BUSINESS_PACKET_TIMEOUT;
            while std::time::Instant::now() < loop_deadline {
                anyhow::ensure!(alive(), "互传逻辑通道已关闭");
                anyhow::ensure!(transfer.is_inbound_enabled(), "互传接收已禁用");
                if !handshake_sent && channel_connected_at.elapsed() >= Duration::from_millis(120) {
                    handshake_sent = true;
                    let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                    if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                        tracing::info!(
                            server_channel_id,
                            data_port,
                            "Proactively sending ExpressChannel TlvHandshake to phone..."
                        );
                        let _ = stream.send_control_packet(&wrapped_handshake);
                    }
                }
                if !rcv_end_sent && session_user_decision == Some(true) && receive_gate.accepted()
                    && eof_reached.load(std::sync::atomic::Ordering::SeqCst) {
                    let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                    rcv_end_sent = true;
                    let (tid, fname, expected) = shared_meta
                        .lock()
                        .map(|guard| (guard.0.clone(), guard.1.clone(), guard.2))
                        .unwrap_or_else(|_| {
                            (
                                format!("inbound-ch-{server_channel_id}"),
                                saved_filename.clone(),
                                pending_default_size,
                            )
                        });
                    let received = received_bytes.load(std::sync::atomic::Ordering::SeqCst);
                    let cancelled =
                        transfer.is_cancelled(&tid);
                    // 对端中途取消发送时 TCP 同样会 EOF：只有收到的字节数达到声明长度才算成功，
                    // 否则半个文件会被当成「传输完成」提交进下载目录。
                    let complete = inbound_stream_complete(expected, received);
                    if cancelled || !complete {
                        let _ = std::fs::remove_file(&temp_file_path);
                        if !cancelled {
                            transfer.report_failure(
                                &tid,
                                &fname,
                                received as i64,
                                expected.max(1) as i64,
                                "对方取消发送，传输未完成",
                            );
                        }
                        tracing::info!(
                            server_channel_id,
                            stream_id,
                            received,
                            expected,
                            cancelled,
                            "MiShare inbound transfer interrupted; partial file discarded"
                        );
                        if let Some(finalizer) = inbound_finalizer.as_ref() {
                            finalizer.finish();
                        }
                        let rcv_end = build_stream_rcv_end(stream_id, -1);
                        if let Ok(wrapped_end) = wrap_packet_bytes(&rcv_end) {
                            let _ = stream.send_control_packet(&wrapped_end);
                        }
                    } else {
                        tracing::info!(
                            server_channel_id,
                            stream_id,
                            "Detected EOF in TCP stream! Sending STREAM_RCV_END to phone..."
                        );
                        let rcv_end = build_stream_rcv_end(stream_id, 1);
                        let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                        stream.send_control_packet(&wrapped_end)?;
                        tracing::info!(server_channel_id, stream_id, "Sent STREAM_RCV_END with result_code=1 (SUCCESS) to phone! Waiting for FileSendComplete...");
                        if temp_file_path.exists() {
                            match finalize_inbound_part_file(
                                &transfer,
                                &temp_file_path,
                                &saved_filename,
                            ) {
                                Ok((target, final_sz)) => {
                                    let _ =
                                        crate::services::file_transfer::postprocess_received_file(
                                            &target,
                                        );
                                    transfer.report_progress(
                                        &tid,
                                        &saved_filename,
                                        final_sz,
                                        final_sz.max(1),
                                        true,
                                    );
                                    tracing::info!(
                                        target = %target.display(),
                                        bytes = final_sz,
                                        "Finalized received file to Downloads folder on STREAM_RCV_END!"
                                    );
                                    crate::host::notify::mishare_received(
                                        &saved_filename,
                                        None,
                                        target.clone(),
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        server_channel_id,
                                        "Failed to finalize received MiShare part file on STREAM_RCV_END: {err:#}"
                                    );
                                }
                            }
                            if let Some(finalizer) = inbound_finalizer.as_ref() {
                                finalizer.finish();
                            }
                        }
                    }
                }
                // 用户在本机取消：查询本实例取消状态，即使数据尚未到达也立即通知手机。
                let cancel_tid = shared_meta
                    .lock()
                    .map(|guard| guard.0.clone())
                    .unwrap_or_else(|_| format!("inbound-ch-{server_channel_id}"));
                if !rcv_end_sent
                    && transfer.is_cancelled(
                        &cancel_tid,
                    )
                {
                    receive_gate.close();
                    rcv_end_sent = true;
                    let tid = cancel_tid;
                    let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                    let rcv_end = build_stream_rcv_end(stream_id, -1);
                    if let Ok(wrapped_end) = wrap_packet_bytes(&rcv_end) {
                        let _ = stream.send_control_packet(&wrapped_end);
                    }
                    let cancel_bytes =
                        crate::services::file_transfer::protocol::encode_mishare_cancel_frame(&tid);
                    let payload = if express_tlv_mode {
                        wrap_tlv_tag2_frame(&cancel_bytes)
                    } else {
                        cancel_bytes
                    };
                    if let Ok(wrapped_cancel) = wrap_packet_bytes(&payload) {
                        let _ = stream.send_control_packet(&wrapped_cancel);
                        let _ = stream.flush_packets(Duration::from_millis(500));
                    }
                    tracing::info!(
                        server_channel_id,
                        %tid,
                        "Sent MiShare cancel to phone after user cancelled the inbound transfer"
                    );
                    if let Some(finalizer) = inbound_finalizer.as_ref() {
                        finalizer.finish();
                    }
                }
                let recv_poll_timeout = Duration::from_millis(50);
                match stream.receive_packet(recv_poll_timeout) {
                    Ok(packet) => {
                        if tracing::enabled!(tracing::Level::TRACE) {
                            tracing::trace!(
                                server_channel_id,
                                packet_len = packet.len(),
                                packet_hex = %hex::encode(&packet),
                                "serve_socket_channel decrypted business packet"
                            );
                        } else {
                            tracing::debug!(
                                server_channel_id,
                                packet_len = packet.len(),
                                "serve_socket_channel decrypted business packet"
                            );
                        }
                        req = Some(packet);
                        break;
                    }
                    Err(e) if is_kcp_timeout(&e) => {
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(
                            server_channel_id,
                            "serve_socket_channel receive_encrypted_business_packet: {err:#}"
                        );
                        return Err(err);
                    }
                }
            }
            req.context("timed out waiting for business packet")?
        };
        if request.starts_with(&[0x01, 0x01, 0xff, 0xff])
            && request.len() < 128
            && (request.len() < 22 || request[18..22] != [0, 5, 0, 0])
        {
            if !handshake_sent {
                tracing::info!(server_channel_id, "serve_socket_channel received TlvHandshake from phone! Replying with TlvHandshake...");
                handshake_sent = true;
                let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                    let _ = stream.send_control_packet(&wrapped_handshake);
                }
            } else {
                tracing::info!(server_channel_id, "serve_socket_channel received TlvHandshake response from phone! Handshake complete!");
            }
            continue;
        }
        let request_payload = match unwrap_packet_bytes(&request) {
            Ok(payload) => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(
                        server_channel_id,
                        payload_len = payload.len(),
                        payload_hex = %hex::encode(payload),
                        "serve_socket_channel unwrapped payload"
                    );
                } else {
                    tracing::debug!(
                        server_channel_id,
                        payload_len = payload.len(),
                        "serve_socket_channel unwrapped payload"
                    );
                }
                payload
            }
            Err(err) => {
                match parse_mishare_packet_file_metadata(
                    &request,
                    (pending_default_size > 0).then_some(pending_default_size),
                ) {
                    Ok(meta) => {
                        let (file_name, expected_len) = pending_mishare_files
                            .get(&meta.tag)
                            .cloned()
                            .unwrap_or_else(|| {
                                let name = if !meta.file_name.is_empty() {
                                    meta.file_name.clone()
                                } else {
                                    saved_filename.clone()
                                };
                                (name, meta.content_len)
                            });
                        let accepted = match session_user_decision {
                            Some(d) => d,
                            None => {
                                let d = !receive_gate.closed() && transfer.authorize_mishare_receive(
                                    &file_name, expected_len as i64, "小米设备", authenticated_account,
                                    || socket_confirmation_alive(&mut stream),
                                );
                                session_user_decision = Some(d);
                                d
                            }
                        };
                        if !accepted || receive_gate.closed() || !socket_confirmation_alive(&mut stream) {
                            receive_gate.close();
                            let _ = stream.send_control_packet(&wrap_file_stream_state(meta.packet_id, 4, 0xffff));
                            continue;
                        }
                        let transfer_id =
                            format!("inbound-ch-{server_channel_id}-{}", meta.packet_id);
                        transfer.report_progress(
                            &transfer_id,
                            &file_name,
                            0,
                            expected_len as i64,
                            false,
                        );
                        tracing::info!(
                            server_channel_id,
                            packet_id = meta.packet_id,
                            %file_name,
                            expected_len,
                            tag = %meta.tag,
                            "Receiving MiShare Packet::FromFile stream over Continuity Channel"
                        );
                        stream.send_control_packet(&wrap_file_stream_state(0, 2, 0xffff))?;
                        let part_path = prepare_inbound_part_path(
                            &transfer,
                            &format!("kcp_{server_channel_id}_{}", meta.packet_id),
                        );
                        let part_file = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(true)
                            .open(&part_path)
                            .context("open MiShare KCP inbound temporary file")?;
                        let mut part_writer =
                            std::io::BufWriter::with_capacity(1024 * 1024, part_file);
                        let tid_prog = transfer_id.clone();
                        let fname_prog = file_name.clone();
                        let mut last_prog_at = std::time::Instant::now();
                        let stream_res = stream.receive_to_writer(
                            meta.packet_id,
                            expected_len,
                            &mut part_writer,
                            |done, total| {
                                if done == 0
                                    || done >= total
                                    || last_prog_at.elapsed() >= Duration::from_millis(50)
                                {
                                    last_prog_at = std::time::Instant::now();
                                    transfer.report_progress(
                                        &tid_prog,
                                        &fname_prog,
                                        done as i64,
                                        total as i64,
                                        false,
                                    );
                                }
                                // 返回 false 让接收循环立刻中止，不再等到传完。
                                alive() && transfer.is_inbound_enabled()
                                    && !transfer.is_cancelled(&tid_prog)
                            },
                        );
                        let flush_res = part_writer.flush();
                        // 先释放临时文件句柄，确保在 Windows NTFS 上执行 rename 或清理时不发生共享冲突。
                        drop(part_writer);
                        if let Err(stream_err) =
                            stream_res.and_then(|_| flush_res.map_err(Into::into))
                        {
                            let _ = std::fs::remove_file(&part_path);
                            return Err(stream_err);
                        }
                        let (dest_path, final_sz) =
                            finalize_inbound_part_file(&transfer, &part_path, &file_name)?;
                        let _ =
                            crate::services::file_transfer::postprocess_received_file(&dest_path);
                        transfer.report_progress(
                            &transfer_id,
                            &file_name,
                            final_sz,
                            expected_len as i64,
                            true,
                        );
                        tracing::info!(
                            target = %dest_path.display(),
                            bytes = final_sz,
                            "Saved received MiShare file from Continuity Channel to Downloads"
                        );
                        crate::host::notify::mishare_received(&file_name, None, dest_path.clone());
                        continue;
                    }
                    Err(file_err) => {
                        tracing::warn!(
                            server_channel_id,
                            "serve_socket_channel unwrap_packet_bytes failed ({err:#}) and parse_mishare_packet_file_metadata failed ({file_err:#})"
                        );
                        continue;
                    }
                }
            }
        };
        if request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff])
            && request_payload.len() >= 10
            && request_payload[8..10] == [0, 1]
        {
            if !handshake_sent {
                tracing::info!(
                    server_channel_id,
                    data_port,
                    "serve_socket_channel received unwrapped TlvHandshake from phone! Replying with TlvHandshake..."
                );
                handshake_sent = true;
                let handshake_frame = build_tlv_handshake_frame(data_port, &transport_key);
                if let Ok(wrapped_handshake) = wrap_packet_bytes(&handshake_frame) {
                    let _ = stream.send_control_packet(&wrapped_handshake);
                }
            } else {
                tracing::info!(
                    server_channel_id,
                    "serve_socket_channel received unwrapped TlvHandshake response from phone! Handshake complete!"
                );
            }
            continue;
        }
        if request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff])
            && request_payload.len() >= 10
            && request_payload[8..10] == [0, 3]
        {
            let (stream_id, filename, task_id) = parse_tlv_stream_snd(request_payload);
            stream_id_store.store(stream_id, std::sync::atomic::Ordering::SeqCst);
            if !filename.is_empty() {
                saved_filename = filename.clone();
            }
            let accepted = match session_user_decision {
                Some(d) => d,
                None => {
                    let d = !receive_gate.closed() && transfer.authorize_mishare_receive(
                        &saved_filename, pending_default_size as i64, "小米设备", authenticated_account,
                        || socket_confirmation_alive(&mut stream),
                    );
                    session_user_decision = Some(d);
                    d
                }
            };
            if !accepted || receive_gate.closed() || !socket_confirmation_alive(&mut stream) {
                receive_gate.close();
                let rcv_end = build_stream_rcv_end(stream_id, -1);
                let wrapped_end = wrap_packet_bytes(&rcv_end)?;
                let _ =
                    stream.send_control_packet(&wrapped_end);
                continue;
            }
            let tid = if let Ok(mut guard) = shared_meta.lock() {
                guard.1 = saved_filename.clone();
                if pending_default_size > 0 {
                    guard.2 = pending_default_size;
                }
                guard.0.clone()
            } else {
                format!("inbound-ch-{server_channel_id}")
            };
            transfer.report_progress(
                &tid,
                &saved_filename,
                0,
                pending_default_size.max(1) as i64,
                false,
            );
            tracing::info!(server_channel_id, stream_id, %filename, %task_id, "serve_socket_channel received MiShare Tag 3 (STREAM_SND)! Sending STREAM_RCV_BEGIN...");
            tracing::info!(file = %saved_filename, "MiShare file receiving");
            rcv_end_sent = false;
            eof_reached.store(false, std::sync::atomic::Ordering::SeqCst);
            if let Some(finalizer) = inbound_finalizer.as_ref() {
                finalizer.begin();
            }
            let rcv_begin = build_stream_rcv_begin(stream_id, 3);
            let wrapped_begin = wrap_packet_bytes(&rcv_begin)?;
            stream.send_control_packet(&wrapped_begin)?;
            anyhow::ensure!(receive_gate.accept(), "互传数据流准入已失效");
            tracing::info!(
                server_channel_id,
                stream_id,
                "Sent STREAM_RCV_BEGIN to phone! Waiting for TCP stream..."
            );
            continue;
        }

        // 提取 FileSendRequest 中的文件元数据（支持裸协议或 TlvExpressFrame::Bytes 包装）。
        let is_express_tlv = request_payload.starts_with(&[0x01, 0x01, 0xff, 0xff]);
        express_tlv_mode = is_express_tlv;
        let raw_proto_slice =
            if let Ok(crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(tlv_b)) =
                &crate::services::file_transfer::protocol::TlvExpressFrame::decode(request_payload)
            {
                let _ = stream.pump_keepalive();
                let Some(assembled) = control_session.accept_fragment(tlv_b) else {
                    continue;
                };
                assembled
            } else if is_express_tlv {
                request_payload
                    .windows(3)
                    .position(|w| w == &[0x08, 0x01, 0x12] || w == &[0x08, 0x07, 0x12])
                    .map(|pos| request_payload[pos..].to_vec())
                    .unwrap_or_else(|| request_payload.to_vec())
            } else {
                request_payload.to_vec()
            };
        if let Ok(proto) = crate::services::file_transfer::protocol::MiShareFileSendProtocol::decode(
            &raw_proto_slice[..],
        ) {
            if proto.tag == crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_REQUEST
            {
                if let Ok(req) =
                    crate::services::file_transfer::protocol::MiShareFileSendRequest::decode(
                        &proto.body[..],
                    )
                {
                    let tid = if req.job_id.is_empty() {
                        format!("inbound-{}", req.request_id)
                    } else if req.job_id.starts_with("inbound-") {
                        req.job_id.clone()
                    } else {
                        format!("inbound-{}", req.job_id)
                    };
                    let sender_label = if req.device_name.trim().is_empty() {
                        "小米设备"
                    } else {
                        req.device_name.trim()
                    };
                    for f in &req.file_info {
                        let sz = usize::try_from(f.size.max(0)).unwrap_or(0);
                        if !f.name.is_empty() {
                            saved_filename = f.name.clone();
                        }
                        if sz > 0 {
                            pending_default_size = sz;
                        }
                        pending_mishare_files.insert(f.id.clone(), (f.name.clone(), sz));
                    }
                    if let Ok(mut guard) = shared_meta.lock() {
                        *guard = (tid, saved_filename.clone(), pending_default_size);
                    }
                    let accepted = !receive_gate.closed() && transfer.authorize_mishare_receive(
                        &saved_filename, pending_default_size as i64, sender_label, authenticated_account,
                        || socket_confirmation_alive(&mut stream),
                    );
                    if !accepted { receive_gate.close(); }
                    session_user_decision = Some(accepted);
                }
            } else if proto.tag
                == crate::services::file_transfer::protocol::MISHARE_TAG_FILE_SEND_COMPLETE
                && session_user_decision == Some(true)
                && receive_gate.accepted()
                && temp_file_path.exists()
                && !shared_meta
                    .lock()
                    .map(|guard| {
                        transfer.is_cancelled(
                            &guard.0,
                        )
                    })
                    .unwrap_or(false)
            {
                let final_sz = std::fs::metadata(&temp_file_path)
                    .map(|m| m.len() as i64)
                    .unwrap_or(pending_default_size as i64);
                let (tid, fname) = shared_meta
                    .lock()
                    .map(|g| (g.0.clone(), g.1.clone()))
                    .unwrap_or_else(|_| {
                        (
                            format!("inbound-ch-{server_channel_id}"),
                            saved_filename.clone(),
                        )
                    });
                let expected = pending_default_size as i64;
                if expected > 0 && final_sz < expected {
                    let _ = std::fs::remove_file(&temp_file_path);
                    transfer.report_failure(
                        &tid,
                        &fname,
                        final_sz,
                        expected,
                        "对方取消发送，传输未完成",
                    );
                    tracing::info!(
                        server_channel_id,
                        final_sz,
                        expected,
                        "MiShare inbound transfer incomplete at FileSendComplete; partial file discarded"
                    );
                    if let Some(finalizer) = inbound_finalizer.as_ref() {
                        finalizer.finish();
                    }
                } else {
                    match finalize_inbound_part_file(&transfer, &temp_file_path, &saved_filename) {
                        Ok((target, finalized_sz)) => {
                            let _ =
                                crate::services::file_transfer::postprocess_received_file(&target);
                            transfer.report_progress(
                                &tid,
                                &saved_filename,
                                finalized_sz,
                                finalized_sz.max(1),
                                true,
                            );
                            tracing::info!(
                                target = %target.display(),
                                bytes = finalized_sz,
                                "Finalized received ExpressDataSocket file to Downloads folder!"
                            );
                            crate::host::notify::mishare_received(
                                &saved_filename,
                                None,
                                target.clone(),
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                server_channel_id,
                                "Failed to finalize ExpressDataSocket part file on FileSendComplete: {err:#}"
                            );
                        }
                    }
                    if let Some(finalizer) = inbound_finalizer.as_ref() {
                        finalizer.finish();
                    }
                }
            }
        }

        if let Some(raw_resp) =
            crate::services::file_transfer::protocol::handle_mishare_control_frame_with_decision(
                &transfer,
                &raw_proto_slice,
                authenticated_account,
                session_user_decision,
                || socket_confirmation_alive(&mut stream),
            )
        {
            use super::protocol::{
                MiShareFileSendProtocol, MiShareFileSendRequestResponse,
                MISHARE_TAG_FILE_SEND_RESPONSE,
            };
            if let Ok(reply) = MiShareFileSendProtocol::decode(raw_resp.as_slice()) {
                if reply.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                    // 业务策略（如接收开关、磁盘上限）仍能拒绝已人工接受的请求。
                    let accepted = MiShareFileSendRequestResponse::decode(reply.body.as_slice())
                        .is_ok_and(|reply| reply.reject_reason == 0);
                    session_user_decision = Some(accepted);
                    if accepted {
                        if let Some(finalizer) = inbound_finalizer.as_ref() {
                            finalizer.begin();
                        }
                    } else {
                        receive_gate.close();
                    }
                }
            }
            let resp_payload = if is_express_tlv {
                wrap_tlv_tag2_frame(&raw_resp)
            } else {
                raw_resp
            };
            let wrapped_resp = wrap_packet_bytes(&resp_payload)?;
            stream.send_control_packet(&wrapped_resp)?;
            tracing::info!(
                server_channel_id,
                is_express_tlv,
                resp_len = resp_payload.len(),
                "Handled MiShare control frame and sent response on Continuity Channel"
            );
            continue;
        }

        tracing::info!(
            server_channel_id,
            payload_len = request_payload.len(),
            "serve_socket_channel ignored unhandled MiShare packet"
        );
        continue;
    }
}

#[cfg(test)]
mod tests {
    use super::inbound_stream_complete;

    #[test]
    fn interrupted_stream_is_not_complete() {
        assert!(inbound_stream_complete(4096, 4096));
        assert!(inbound_stream_complete(4096, 5000));
        assert!(inbound_stream_complete(0, 0));
        assert!(!inbound_stream_complete(4096, 1024));
        assert!(!inbound_stream_complete(701_939_162, 25_165_824));
    }
}
