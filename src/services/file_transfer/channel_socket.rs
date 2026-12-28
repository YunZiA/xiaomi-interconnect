//! MiShare 已协商的 Socket-Proxy 入站控制和数据传输。通道通用握手由 SDK 负责。
use super::channel_inbound::*;
use super::channel_wire::parse_mishare_packet_file_metadata;
use super::FileTransferEngine;
use crate::continuity::channel_rpc::*;
use anyhow::Context;
use prost::Message;
use std::{sync::Arc, time::Duration};
use interconnect_core::driver_api::StopToken;
use super::receive_gate::{ExpressReceiveGate, ExpressReceiveScope};
mod manifest;
mod negotiated;
mod verified_file;
#[cfg(test)]
mod tests;
use manifest::Manifest;

use super::protocol::socket_confirmation_alive;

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
        .with_transport_liveness(stop, socket.route_alive)
        .with_rate_coordinator(transfer.rate_coordinator());
    // 没有完整证书证明的历史独立互传入口只能人工确认。
    serve_mishare_stream(stream, server_channel_id, transfer, None, false)
}

pub(crate) fn serve_mishare_stream(
    mut stream: EncryptedChannelStream<'_>,
    server_channel_id: u32,
    transfer: Arc<FileTransferEngine>,
    authenticated_account: Option<&str>,
    allow_negotiated: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(stream.is_open() && transfer.is_inbound_enabled(), "互传接收已关闭");
    if stream.rate_coordinator().is_none() {
        stream.set_rate_coordinator(transfer.rate_coordinator());
    }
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

    let express = transfer.express_enabled.load(std::sync::atomic::Ordering::Acquire);
    let temp_file_path =
        prepare_inbound_part_path(&transfer, &format!("express_{}", uuid::Uuid::new_v4()));
    let inbound_finalizer = Some(MishareInboundFinalizer {
        context: transfer.clone(),
        shared_meta: std::sync::Arc::clone(&shared_meta),
        received_bytes: std::sync::Arc::clone(&received_bytes),
        temp_file_path: express.then(|| temp_file_path.clone()),
        active: std::sync::atomic::AtomicBool::new(false),
    });
    // 先回收数据线程再清理临时文件（Windows 文件句柄不能在写入中 rename/delete）。
    let mut receive_scope = ExpressReceiveScope::new(receive_gate.clone());
    let data_port = if express {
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
    } else {
        0
    };

    let mut rcv_end_sent = false;
    let mut handshake_sent = false;
    let mut data = None;
    // 手机在本通道上用的是 TLV 包装（ExpressChannel）还是裸协议，取消帧要按同一形态回。
    let mut express_tlv_mode = false;
    let channel_connected_at = std::time::Instant::now();
    let mut saved_filename = String::from("mishare_received_file.bin");
    let mut pending_default_size: usize = 0;
    let mut manifest: Option<Manifest> = None;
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
                if allow_negotiated && !express && !handshake_sent && manifest.is_none()
                    && channel_connected_at.elapsed() >= Duration::from_millis(320)
                {
                    data = Some(negotiated::DataReceiver::offer(&mut stream)?);
                    handshake_sent = true;
                }
                if express && !handshake_sent && channel_connected_at.elapsed() >= Duration::from_millis(120) {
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
                    if express {
                        let stream_id = stream_id_store.load(std::sync::atomic::Ordering::SeqCst);
                        let rcv_end = build_stream_rcv_end(stream_id, -1);
                        if let Ok(wrapped_end) = wrap_packet_bytes(&rcv_end) {
                            let _ = stream.send_control_packet(&wrapped_end);
                        }
                    }
                    let wire_id = manifest.as_ref().filter(|_| !express)
                        .map_or(tid.as_str(), |files| files.job_id.as_str());
                    let cancel_bytes =
                        crate::services::file_transfer::protocol::encode_mishare_cancel_frame(wire_id);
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
                        tracing::debug!(server_channel_id, packet_len = packet.len(), "收到互传业务包");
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
        let parse_file = || parse_mishare_packet_file_metadata(&request, |tag| {
            manifest.as_ref()?.declared_size(tag, express)
        });
        if request.len() < 128
            && parse_file().is_err()
            && matches!(super::protocol::TlvExpressFrame::decode(&request), Ok(super::protocol::TlvExpressFrame::Handshake(_)))
        {
            if !express { continue; }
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
                tracing::debug!(server_channel_id, payload_len = payload.len(), "已解包互传控制帧");
                payload
            }
            Err(err) => {
                match parse_file() {
                    Ok(meta) => {
                        let (file_name, expected_len, expected_hash) = if let Some(files) = &mut manifest {
                            let file = files.take(&meta, express)?;
                            (file.name, meta.content_len, file.hash)
                        } else {
                            // 无请求清单的兼容通道必须逐文件确认，不能借用上一文件的接收决定。
                            session_user_decision = None;
                            let name = if meta.file_name.is_empty() { saved_filename.clone() } else { meta.file_name.clone() };
                            (name, meta.content_len, String::new())
                        };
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
                        // 原生流不产生 Express EOF。切换到 KCP 后由本次流自行收尾，防止通道关闭时
                        // Express 临时文件析构器将已完成的同一任务重新报告为失败。
                        if let Some(finalizer) = inbound_finalizer.as_ref() { finalizer.finish(); }
                        let transfer_id = if let Some(files) = &manifest {
                            files.progress_id()
                        } else {
                            format!("inbound-{}", uuid::Uuid::new_v4())
                        };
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
                        let dest_path = crate::host::logging::with_transfer_link(&transfer_id, || {
                            verified_file::receive(
                                &mut stream, &transfer, &meta, &transfer_id, &file_name, &expected_hash,
                            )
                        })?;
                        let final_sz = expected_len as i64;
                        let _ =
                            crate::services::file_transfer::postprocess_received_file(&dest_path);
                        transfer.report_progress(
                            &transfer_id,
                            &file_name,
                            final_sz,
                            expected_len as i64,
                            true,
                        );
                        #[cfg(not(test))]
                        crate::host::notify::mishare_received(&file_name, None, dest_path.clone());
                        tracing::info!(
                            target = %dest_path.display(),
                            bytes = final_sz,
                            "Saved received MiShare file from Continuity Channel to Downloads"
                        );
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
            if !express { continue; }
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
            if let Some(data) = &mut data {
                anyhow::ensure!(session_user_decision == Some(true) && !receive_gate.closed(),
                    "互传清单尚未获准");
                let files = manifest.as_mut().context("互传流缺少清单")?;
                data.receive(&mut stream, &transfer, files, request_payload)?;
                if let Some(finalizer) = inbound_finalizer.as_ref() { finalizer.finish(); }
                continue;
            }
            anyhow::ensure!(express, "当前身份仅允许原生文件流");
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
        let decoded = if is_express_tlv && data.is_some() {
            Ok(super::protocol::TlvExpressFrame::decode_control(request_payload)?)
        } else {
            super::protocol::TlvExpressFrame::decode(request_payload)
        };
        let raw_proto_slice =
            if let Ok(super::protocol::TlvExpressFrame::Bytes(tlv_b)) = &decoded {
                let _ = stream.pump_keepalive();
                let Some(assembled) = control_session.accept_fragment(tlv_b) else {
                    continue;
                };
                assembled
            } else if is_express_tlv {
                anyhow::ensure!(data.is_none(), "不支持的互传控制帧");
                request_payload
                    .windows(3)
                    .position(|w| w == [0x08, 0x01, 0x12] || w == [0x08, 0x07, 0x12])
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
                    if let Some(data) = &mut data {
                        if !data.new_request(&req)? { continue; }
                    }
                    let files = Manifest::new(&req, express)?;
                    let tid = files.progress_root.clone();
                    let sender_label = if req.device_name.trim().is_empty() {
                        "小米设备"
                    } else {
                        req.device_name.trim()
                    };
                    manifest = Some(files);
                    pending_default_size = 0;
                    for f in &req.file_info {
                        let sz = usize::try_from(f.size.max(0)).unwrap_or(0);
                        if !f.name.is_empty() {
                            saved_filename = f.name.clone();
                        }
                        if sz > 0 {
                            pending_default_size = sz;
                        }
                    }
                    if let Ok(mut guard) = shared_meta.lock() {
                        *guard = (tid, saved_filename.clone(), pending_default_size);
                    }
                    let (summary, total) = if req.file_info.len() > 1 {
                        let total = req.file_info.iter().fold(0i64, |sum, f| sum.saturating_add(f.size.max(0)));
                        (format!("{} 等 {} 个文件", req.file_info[0].name, req.file_info.len()), total)
                    } else {
                        (saved_filename.clone(), pending_default_size as i64)
                    };
                    let accepted = !receive_gate.closed() && transfer.authorize_mishare_receive(
                        &summary, total, sender_label, authenticated_account,
                        || socket_confirmation_alive(&mut stream),
                    );
                    if !accepted { receive_gate.close(); }
                    session_user_decision = Some(accepted);
                }
            } else if proto.tag == super::protocol::MISHARE_TAG_FILE_SEND_COMPLETE {
                if data.is_some() {
                    anyhow::ensure!(session_user_decision == Some(true) && manifest.is_some(),
                        "尚未同意互传任务");
                }
                if let Some(files) = &manifest {
                    files.check_complete(&super::protocol::MiShareFileSendComplete::decode(proto.body.as_slice())?, express)?;
                }
            }
            if proto.tag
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
                session_user_decision.zip(manifest.as_ref().map(|files| files.progress_root.as_str())),
                || socket_confirmation_alive(&mut stream),
            )
        {
            use super::protocol::{
                MiShareFileSendProtocol, MiShareFileSendRequestResponse,
                MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE, MISHARE_TAG_FILE_SEND_ERROR_RESPONSE,
                MISHARE_TAG_FILE_SEND_RESPONSE,
            };
            let mut end_native = false;
            if let Ok(reply) = MiShareFileSendProtocol::decode(raw_resp.as_slice()) {
                end_native = (!express && matches!(reply.tag,
                    MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE | MISHARE_TAG_FILE_SEND_ERROR_RESPONSE))
                    || (data.is_some() && reply.tag == super::protocol::MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE);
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
            if end_native {
                // 终态应答发出后，本次接收许可随通道一同撤销。
                let _ = stream.flush_packets(Duration::from_millis(500));
                return Ok(());
            }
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
