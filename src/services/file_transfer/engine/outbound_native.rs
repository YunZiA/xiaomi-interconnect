//! 原生 SDK WLAN 出站互传。通过认证租约关联发送意图，审批、文件元数据和进度仍由业务负责。

use super::{protocol::*, FileTransferEngine, TransferProgress, TransferPhase};
use crate::continuity::channel_rpc::{
    is_kcp_timeout, parse_file_stream_accept, unwrap_packet_bytes, wrap_packet_bytes,
    wrap_packet_file_metadata_with_tag,
};
use anyhow::{bail, ensure, Context, Result};
use interconnect_core::sdk::{
    protocol::peer::{PeerIdentity, ShortDeviceId}, ChannelSnapshot, EncryptedChannelStream,
    EngineRoutes, OutboundStreamControlAction, StreamContext, StreamOpenHandle,
};
use prost::Message;
use std::{path::{Path, PathBuf}, sync::mpsc::{self, SyncSender}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

use super::super::channel_adapter::MISHARE_SERVICE_NAME;
/// 发送 `FileSendComplete` 后等待对端返回 `FileSendCompleteResponse`（`tag = 8`）的默认超时。
pub(super) const COMPLETE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct NativeSend {
    peer: PeerIdentity,
    meta: FileTransferMetaRequest,
    path: PathBuf,
    local_name: String,
    lease: StreamOpenHandle,
    deadline: Instant,
    result: SyncSender<Result<TransferProgress>>,
}

/// 将提前关闭或协商失败的通道快照转换为可读错误，保留底层协商失败详情与协议状态码。
fn format_closed_negotiation_error(snapshot: &ChannelSnapshot) -> String {
    let detail = snapshot
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match (snapshot.wire_status, detail) {
        (Some(status), Some(detail)) => format!("互传通道协商失败 (status={status})：{detail}"),
        (None, Some(detail)) => format!("互传通道协商失败：{detail}"),
        (Some(status), None) => format!("互传通道协商被对端拒绝 (status={status})"),
        (None, None) => "互传通道在协商完成前已关闭".to_owned(),
    }
}

impl FileTransferEngine {
    /// 等待 SDK 已认证逻辑路由交付数据流，不启动额外的 WLAN 物理会话。
    pub(crate) fn send_file_via_native_wlan(
        &self, routes: &EngineRoutes, peer: ShortDeviceId, path: &Path,
        meta: FileTransferMetaRequest, local_name: &str, target_service: &str,
    ) -> Result<TransferProgress> {
        let identity = routes.resolve_peer(&peer.to_string()).context("互传对端未认证")?;
        let transfer_id = meta.transfer_id.clone();
        ensure!(meta.file_size > 0 && meta.file_size as u64 <= interconnect_core::sdk::protocol::channel_rpc::MAX_STREAM_FILE_LEN, "互传文件大小不符合加密流限制");
        ensure!(!self.is_cancelled(&transfer_id), "互传发送已取消");
        let (tx, rx) = mpsc::sync_channel(1);
        let lease = {
            let mut pending = self.native_sends.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, send| {
                let valid = send.lease.is_open() && send.deadline > Instant::now() && !self.is_cancelled(&send.meta.transfer_id);
                if !valid { send.lease.close(); }
                valid
            });
            ensure!(!pending.contains_key(&peer), "该设备已有正在协商的互传任务");
            let lease = routes.open_stream_channel_with_trust(peer, target_service, Some(0x30))?;
            self.begin_outbound_progress(&meta);
            pending.insert(peer, NativeSend {
                peer: identity, meta, path: path.to_owned(), local_name: local_name.to_owned(),
                lease: lease.clone(), deadline: Instant::now() + Duration::from_secs(55), result: tx,
            });
            lease
        };
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("互传数据通道未能建立"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let mut pending = self.native_sends.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(send) = pending.get(&peer).filter(|send| send.meta.transfer_id == transfer_id) {
                let cancelled = self.is_cancelled(&transfer_id);
                let lease_closed = !lease.is_open();
                let timed_out = Instant::now() >= send.deadline;
                if cancelled || lease_closed || timed_out {
                    if let Ok(result) = rx.try_recv() {
                        pending.remove(&peer);
                        return result;
                    }
                    let snapshot = lease.snapshot();
                    lease.close();
                    pending.remove(&peer);
                    if cancelled {
                        bail!("互传发送已取消");
                    }
                    if lease_closed {
                        bail!("{}", format_closed_negotiation_error(&snapshot));
                    }
                    bail!("等待互传通道协商超时");
                }
            }
            // 已被工作线程消费的请求由流关闭与业务取消控制，不再套用协商超时。
        }
    }

    pub(crate) fn serve_native_mishare(&self, ctx: StreamContext, mut stream: EncryptedChannelStream<'_>) -> Result<()> {
        ensure!(ctx.service_name == MISHARE_SERVICE_NAME, "主动互传数据通道服务不匹配");
        let send = {
            let mut pending = self.native_sends.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(pending.get(&ctx.peer.short_id).is_some_and(|send| {
                send.peer.cert_did == ctx.peer.cert_did && send.lease.matches_context(&ctx)
                    && send.deadline > Instant::now() && !self.is_cancelled(&send.meta.transfer_id)
            }), "主动互传通道没有匹配的发送任务");
            pending.remove(&ctx.peer.short_id).expect("发送任务已匹配")
        };
        let mut negotiated = false;
        let result = (|| {
            if !self.express_enabled.load(std::sync::atomic::Ordering::Acquire)
                && ctx.medium == interconnect_core::sdk::MediumKind::Wlan
            {
                // 手机作为 Express 服务端先交付本次数据端口。原生 KCP 对端直接等待文件请求。
                if let Some(offer) = super::outbound_negotiated::receive_offer(&mut stream, || {
                    !self.is_cancelled(&send.meta.transfer_id)
                })? {
                    negotiated = true;
                    return self.send_negotiated(&send.meta, &send.path, &send.local_name, &mut stream, offer);
                }
            }
            self.send_file_on_stream(&send.meta, &send.path, &send.local_name, &mut stream, |_, _| {})
        })();
        if !negotiated && result.is_err() && self.is_cancelled(&send.meta.transfer_id) && stream.is_open() {
            if let Ok(cancel) = wrap_packet_bytes(&encode_mishare_cancel_frame(&send.meta.transfer_id)) {
                let _ = stream.send_control_packet(&cancel);
                let _ = stream.flush_packets(Duration::from_millis(500));
            }
        }
        // 结果接收方可以立即重试，先释放本次数据流对服务的占用。
        send.lease.close();
        let _ = send.result.send(result);
        Ok(())
    }

    /// 传输业务阶段与物理路由无关：必须先收到对端的明确许可，再发送文件流。
    pub(super) fn send_file_on_stream(
        &self, meta: &FileTransferMetaRequest, path: &Path, local_name: &str,
        stream: &mut EncryptedChannelStream<'_>, on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        self.send_file_on_stream_with_complete_timeout(
            meta,
            path,
            local_name,
            stream,
            COMPLETE_RESPONSE_TIMEOUT,
            on_progress,
        )
    }

    /// BLE 基础通道与 WLAN 数据通道共用请求正文，包名不随线路应用标识变化。
    pub(crate) fn file_send_request(meta: &FileTransferMetaRequest, local_name: &str) -> Vec<u8> {
        let transfer_id = &meta.transfer_id;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 1,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: if local_name.is_empty() { crate::paths::default_device_name().to_owned() } else { local_name.to_owned() },
                job_id: transfer_id.clone(),
                file_info: vec![MiShareFileInfo {
                    name: meta.file_name.clone(), size: meta.file_size, id: "1".into(),
                    hash: meta.sha256_hash.clone(), mime_type: meta.mime_type.clone(),
                    create_time: now, modify_time: now, is_support: true, ..Default::default()
                }],
                pkg_name: "com.miui.mishare.connectivity".into(),
                version: 1, ..Default::default()
            }.encode_to_vec(),
        }.encode_to_vec()
    }

    fn send_file_on_stream_with_complete_timeout(
        &self, meta: &FileTransferMetaRequest, path: &Path, local_name: &str,
        stream: &mut EncryptedChannelStream<'_>, complete_response_timeout: Duration,
        on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        let transfer_id = &meta.transfer_id;
        ensure!(meta.file_size > 0 && meta.file_size as u64 <= interconnect_core::sdk::protocol::channel_rpc::MAX_STREAM_FILE_LEN,
            "互传文件大小不符合加密流限制");
        let request = Self::file_send_request(meta, local_name);
        let liveness = stream.liveness();
        let active = || !self.is_cancelled(transfer_id) && liveness.is_open();
        ensure!(active(), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::AwaitingAcceptance);
        stream.send_control_packet(&wrap_packet_bytes(&request)?)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut control = MishareControlSession::default();
        let peer_task_id = loop {
            ensure!(active(), "互传发送已取消");
            ensure!(Instant::now() < deadline, "等待手机确认接收超时");
            let packet = match stream.receive_packet_while(Duration::from_millis(500), active) {
                Ok(packet) => packet,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            };
            let inner = unwrap_packet_bytes(&packet)?;
            if matches!(TlvExpressFrame::decode(inner), Ok(TlvExpressFrame::Handshake(_))) {
                continue;
            }
            let proto = MiShareFileSendProtocol::decode(inner)?;
            if proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                ensure!(Instant::now() < deadline && active(), "互传确认已超时或取消");
                let response = MiShareFileSendRequestResponse::decode(proto.body.as_slice())?;
                match evaluate_mishare_send_request_response(transfer_id, &response) {
                    MiShareSendRequestReply::Rejected(reason) => {
                        self.mark_rejected(transfer_id, &reason);
                        bail!("手机拒绝了隔空互传请求 (reject_reason={reason})");
                    }
                    MiShareSendRequestReply::Accepted { peer_task_id } => break peer_task_id,
                }
            }
            if matches!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR) {
                if let Some(reply) = control.handle(self, inner, None, || active() && stream.pump_keepalive().is_ok()) {
                    if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                        let _ = stream.send_control_packet(&wrapped);
                    }
                }
                bail!("手机取消或中止了隔空互传 (tag={})", proto.tag);
            }
            if let Some(reply) = control.handle(self, inner, None, || active() && stream.pump_keepalive().is_ok()) {
                stream.send_control_packet(&wrap_packet_bytes(&reply)?)?;
            }
        };
        self.send_accepted_file(meta, path, peer_task_id.as_deref(), stream, complete_response_timeout, on_progress)
    }

    /// 对端已在本次 WLAN 或 BLE 控制通道同意此文件。只发送元数据一次，仍须等待独立数据流许可。
    pub(super) fn send_accepted_file(
        &self, meta: &FileTransferMetaRequest, path: &Path, peer_task_id: Option<&str>,
        stream: &mut EncryptedChannelStream<'_>, complete_response_timeout: Duration,
        mut on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        let expected = usize::try_from(meta.file_size).context("互传文件长度超过平台范围")?;
        ensure!(expected > 0 && expected as u64 <= interconnect_core::sdk::protocol::channel_rpc::MAX_STREAM_FILE_LEN,
            "互传文件大小不符合加密流限制");
        let transfer_id = &meta.transfer_id;
        let liveness = stream.liveness();
        let active = || !self.is_cancelled(transfer_id) && liveness.is_open();
        let mut control = MishareControlSession::default();
        ensure!(active(), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::Transferring);
        stream.send_control_packet(&wrap_packet_file_metadata_with_tag(expected, &meta.mime_type, &meta.file_name, "1")?)?;
        let permit_deadline = Instant::now() + Duration::from_secs(10);
        let permit = loop {
            ensure!(active(), "互传发送已取消");
            let remaining = permit_deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "等待手机文件流许可超时");
            let packet = match stream.receive_packet_while(remaining.min(Duration::from_millis(500)), active) {
                Ok(packet) => packet,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            };
            if parse_file_stream_accept(&packet).is_ok() {
                break packet;
            }
            if let Ok(inner) = unwrap_packet_bytes(&packet) {
                // 部分兼容端会在文件请求已通过后补发 Express 探测。它不代表文件流许可，
                // 继续使用原截止时间等待严格的 type-2 帧，不能因此改走旁路或提前写入文件。
                if matches!(TlvExpressFrame::decode(inner), Ok(TlvExpressFrame::Handshake(_))) {
                    continue;
                }
                if let Ok(proto) = MiShareFileSendProtocol::decode(inner) {
                    if matches!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR) {
                        if let Some(reply) = control.handle(self, inner, None, || active()) {
                            if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                                let _ = stream.send_control_packet(&wrapped);
                            }
                        }
                        bail!("手机取消或中止了隔空互传 (tag={})", proto.tag);
                    }
                    if let Some(reply) = control.handle(self, inner, None, || active()) {
                        stream.send_control_packet(&wrap_packet_bytes(&reply)?)?;
                        continue;
                    }
                }
            }
            break packet;
        };
        let mut reader = super::HashingReader::new(std::io::BufReader::with_capacity(
            1024 * 1024,
            std::fs::File::open(path)?,
        ));
        let mut last_progress_at = Instant::now();
        let mut last_offset = 0;
        let expected_hash = meta.sha256_hash.as_str();
        // 大文件收尾阶段手机需要落盘、迁移媒体库并校验哈希，预留 60 秒终态确认窗口；
        // 传输期间实时消费对端发来的 FileSendCancel / FileSendError，并在发送 state=3 前校验实际传输字节的 SHA-256。
        if stream.rate_coordinator().is_none() {
            stream.set_rate_coordinator(self.rate_coordinator());
        }
        let send = || stream.send_from_reader_with_hooks(
            &mut reader,
            expected,
            &permit,
            Duration::from_secs(60),
            |offset, total| {
                if !active() { return false; }
                if offset > last_offset && (offset >= total || last_progress_at.elapsed() >= Duration::from_millis(50)) {
                    last_offset = offset;
                    last_progress_at = Instant::now();
                    self.update_outbound_progress(transfer_id, offset as i64, false);
                    on_progress(offset as i64, false);
                }
                true
            },
            |packet| {
                let Ok(inner) = unwrap_packet_bytes(packet) else {
                    return OutboundStreamControlAction::Ignore;
                };
                let Ok(proto) = MiShareFileSendProtocol::decode(inner) else {
                    return OutboundStreamControlAction::Ignore;
                };
                if matches!(proto.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR) {
                    let reply = control
                        .handle(self, inner, None, || active())
                        .and_then(|resp| wrap_packet_bytes(&resp).ok());
                    return OutboundStreamControlAction::Abort {
                        reply,
                        reason: format!("手机取消或中止了隔空互传 (tag={})", proto.tag),
                    };
                }
                if let Some(reply) = control.handle(self, inner, None, || active()) {
                    if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                        return OutboundStreamControlAction::Reply(wrapped);
                    }
                }
                OutboundStreamControlAction::Ignore
            },
            |hashing_reader| {
                let actual_hash = hashing_reader.finalize_hex();
                ensure!(
                    actual_hash == expected_hash,
                    "发送过程中文件内容已发生变化，已中止提交（SHA-256 与声明不一致）"
                );
                Ok(())
            },
        );
        let stream_result = crate::host::logging::with_transfer_link(transfer_id, send);
        if let Err(error) = stream_result {
            if !self.is_cancelled(transfer_id)
                && stream.is_open()
                && error.to_string().contains("SHA-256")
            {
                if let Ok(cancel) = wrap_packet_bytes(&encode_mishare_cancel_frame(transfer_id)) {
                    let _ = stream.send_control_packet(&cancel);
                    let _ = stream.flush_packets(Duration::from_millis(300));
                }
            }
            return Err(error);
        }
        ensure!(!self.is_cancelled(transfer_id), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::AwaitingConfirmation);
        let complete = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 1,
            body: MiShareFileSendComplete { request_id: 1, job_id: transfer_id.clone() }.encode_to_vec(),
        };
        let mut await_complete_response = true;
        if let Err(error) = stream.send_control_packet(&wrap_packet_bytes(&complete.encode_to_vec())?) {
            if is_peer_closed_stream_after_ack(
                &error,
                stream.close_reason(),
                self.is_cancelled(transfer_id),
            ) {
                tracing::info!(%transfer_id, %error, "手机在完成流确认后已提前关闭互传通道，按完成收尾");
                await_complete_response = false;
            } else {
                return Err(error);
            }
        }
        if await_complete_response {
            // 必须确认 `FileSendComplete` 已发出或对端明确关闭；不得静默吞掉刷新错误。
            if let Err(error) = stream.flush_packets(Duration::from_secs(5)) {
                if is_peer_closed_stream_after_ack(
                    &error,
                    stream.close_reason(),
                    self.is_cancelled(transfer_id),
                ) {
                    tracing::info!(%transfer_id, %error, "手机在完成流确认后已关闭互传通道，按完成收尾");
                    await_complete_response = false;
                } else {
                    return Err(error);
                }
            }
        }
        if await_complete_response {
            // 对端已通过 `parse_file_stream_success` 确认完整收齐文件流；
            // 仅在收到匹配的 `FileSendCompleteResponse` 或明确观测到对端主动关闭时才标记完成，
            // 通道保持打开但超时无响应时返回错误（上层归类为远端结果未确认）。
            let complete_deadline = Instant::now() + complete_response_timeout;
            loop {
                ensure!(!self.is_cancelled(transfer_id), "互传发送已取消");
                if Instant::now() >= complete_deadline {
                    bail!("等待手机返回完成确认 (FileSendCompleteResponse) 超时");
                }
                let packet = match stream.receive_packet_while(Duration::from_millis(250), || {
                    !self.is_cancelled(transfer_id)
                }) {
                    Ok(packet) => packet,
                    Err(error) if is_kcp_timeout(&error) => continue,
                    Err(error)
                        if is_peer_closed_stream_after_ack(
                            &error,
                            stream.close_reason(),
                            self.is_cancelled(transfer_id),
                        ) =>
                    {
                        tracing::info!(
                            %transfer_id,
                            %error,
                            "手机在确认文件流后直接关闭了互传通道，按完成收尾"
                        );
                        break;
                    }
                    Err(error) => return Err(error),
                };
                let inner = unwrap_packet_bytes(&packet)?;
                let response = MiShareFileSendProtocol::decode(inner)?;
                if response.tag == MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE {
                    let confirmation = MiShareFileSendCompleteResponse::decode(response.body.as_slice())?;
                    validate_mishare_complete_response(transfer_id, peer_task_id, &confirmation)?;
                    break;
                }
                if matches!(response.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR) {
                    if let Some(reply) = control.handle(self, inner, None, || !self.is_cancelled(transfer_id)) {
                        if let Ok(wrapped) = wrap_packet_bytes(&reply) {
                            let _ = stream.send_control_packet(&wrapped);
                        }
                    }
                    bail!("手机取消或中止了隔空互传 (tag={})", response.tag);
                }
                if let Some(reply) = control.handle(self, inner, None, || !self.is_cancelled(transfer_id)) {
                    let _ = stream.send_control_packet(&wrap_packet_bytes(&reply)?);
                }
            }
        }
        ensure!(!self.is_cancelled(transfer_id), "互传发送已取消");
        self.update_outbound_progress(transfer_id, meta.file_size, true);
        on_progress(meta.file_size, true);
        self.get_progress(transfer_id).context("互传进度已被移除")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::protocol::channel_rpc::{ChannelRpcClient, ChannelRpcServer};

    enum PeerCompleteBehavior {
        Echo,
        Empty,
        PeerAssigned(&'static str),
        Contradictory(&'static str),
        CloseWithoutResponse,
        SilentStayOpen,
        SendError,
    }

    #[test]
    fn outbound_stream_rejects_and_skips_file_metadata_even_with_empty_task_id() {
        let (result, progress) = outbound_roundtrip(0, "", 1, PeerCompleteBehavior::Echo);
        assert!(result.is_err());
        assert!(progress.rejected);
        assert_eq!(progress.phase, TransferPhase::Failed);
        assert_eq!(progress.transferred_bytes, 0);
        assert!(!progress.is_complete);
    }

    #[test]
    fn outbound_stream_transfers_multiblock_file_only_after_matching_permission() {
        let (result, progress) =
            outbound_roundtrip(1, "fixture-request", 0, PeerCompleteBehavior::Echo);
        assert!(result.unwrap().is_complete);
        assert_eq!(progress.phase, TransferPhase::Completed);
        assert_eq!(progress.transferred_bytes, progress.total_bytes);
    }

    #[test]
    fn outbound_stream_accepts_empty_and_peer_assigned_task_id_responses() {
        let (empty_res, empty_prog) = outbound_roundtrip(0, "", 0, PeerCompleteBehavior::Empty);
        assert!(empty_res.unwrap().is_complete);
        assert_eq!(empty_prog.phase, TransferPhase::Completed);

        let (peer_res, peer_prog) = outbound_roundtrip(
            7,
            "phone-task-42",
            0,
            PeerCompleteBehavior::PeerAssigned("phone-task-42"),
        );
        assert!(peer_res.unwrap().is_complete);
        assert_eq!(peer_prog.phase, TransferPhase::Completed);
    }

    #[test]
    fn outbound_stream_completes_when_peer_closes_after_stream_ack_and_complete() {
        let (result, progress) =
            outbound_roundtrip(1, "", 0, PeerCompleteBehavior::CloseWithoutResponse);
        assert!(result.unwrap().is_complete);
        assert_eq!(progress.phase, TransferPhase::Completed);
        assert_eq!(progress.transferred_bytes, progress.total_bytes);
    }

    #[test]
    fn outbound_stream_does_not_complete_on_confirmation_for_other_task() {
        let (result, progress) = outbound_roundtrip(
            1,
            "fixture-request",
            0,
            PeerCompleteBehavior::Contradictory("fixture-other-job"),
        );
        assert!(result.is_err());
        assert_eq!(progress.phase, TransferPhase::AwaitingConfirmation);
        assert_eq!(progress.transferred_bytes, progress.total_bytes);
        assert!(!progress.is_complete);
    }

    #[test]
    fn closed_negotiation_error_preserves_detail_and_wire_status() {
        let with_both = ChannelSnapshot {
            wire_status: Some(36018),
            detail: Some("invalid Xiaomi Channel socket negotiation response".into()),
            ..Default::default()
        };
        assert_eq!(
            format_closed_negotiation_error(&with_both),
            "互传通道协商失败 (status=36018)：invalid Xiaomi Channel socket negotiation response"
        );

        let detail_only = ChannelSnapshot {
            detail: Some("  协商响应不合法  ".into()),
            ..Default::default()
        };
        assert_eq!(
            format_closed_negotiation_error(&detail_only),
            "互传通道协商失败：协商响应不合法"
        );

        let status_only = ChannelSnapshot {
            wire_status: Some(3),
            ..Default::default()
        };
        assert_eq!(
            format_closed_negotiation_error(&status_only),
            "互传通道协商被对端拒绝 (status=3)"
        );

        assert_eq!(
            format_closed_negotiation_error(&ChannelSnapshot::default()),
            "互传通道在协商完成前已关闭"
        );
    }

    #[test]
    fn outbound_stream_fails_on_peer_error_after_complete() {
        let (result, progress) = outbound_roundtrip(1, "", 0, PeerCompleteBehavior::SendError);
        assert!(result.is_err());
        assert_eq!(progress.phase, TransferPhase::AwaitingConfirmation);
        assert!(!progress.is_complete);
    }

    #[test]
    fn outbound_stream_does_not_complete_on_silent_confirmation_timeout() {
        let (result, progress) = outbound_roundtrip(1, "", 0, PeerCompleteBehavior::SilentStayOpen);
        assert!(result.is_err());
        assert_eq!(progress.phase, TransferPhase::AwaitingConfirmation);
        assert!(!progress.is_complete);
    }

    #[test]
    fn outbound_stream_does_not_treat_local_stop_as_peer_close_after_stream_ack() {
        let root = std::env::temp_dir().join(format!("native-mishare-stop-{}", uuid::Uuid::new_v4()));
        let file = root.join("fixture.bin");
        std::fs::create_dir_all(&root).unwrap();
        let fixture = vec![0x33u8; 64_000];
        std::fs::write(&file, &fixture).unwrap();
        let engine = FileTransferEngine::new(&root, &root);
        let meta = FileTransferEngine::prepare_outbound_meta(&file, "fixture-stop-job").unwrap();
        engine.begin_outbound_progress(&meta);

        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.transfer", 2, 2),
        )
        .unwrap();
        let response = server.open_response().unwrap();
        let server_job = server.take_socket_job().unwrap();
        let stop = interconnect_core::driver_api::StopToken::default();
        let stop_for_peer = stop.clone();

        let peer = std::thread::spawn(move || {
            let mut connection = server_job.accept().unwrap();
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let _req = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let reply = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                version: 1,
                body: MiShareFileSendRequestResponse {
                    request_id: 1,
                    task_id: String::new(),
                    reject_reason: 0,
                }
                .encode_to_vec(),
            };
            stream.send_packet(&wrap_packet_bytes(&reply.encode_to_vec()).unwrap()).unwrap();
            let meta_pkt = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let metadata = crate::services::file_transfer::channel_wire::parse_mishare_packet_file_metadata(&meta_pkt, |_| None).unwrap();
            stream
                .send_packet(&crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 2, 0xffff))
                .unwrap();
            let mut data = Vec::new();
            stream.receive_to_writer(metadata.packet_id, metadata.content_len, &mut data, |_, _| true).unwrap();
            let _complete = stream.receive_packet(Duration::from_secs(2)).unwrap();
            // 模拟本地运行时停止/账号切换触发 StopToken，对端并未关闭也未返回 tag=8。
            stop_for_peer.request_stop();
            std::thread::sleep(Duration::from_millis(300));
        });

        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &response).unwrap();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key)
            .with_transport_liveness(stop, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let result = engine.send_file_on_stream_with_complete_timeout(
            &meta,
            &file,
            "fixture-sender",
            &mut stream,
            Duration::from_secs(2),
            |_, complete| assert!(!complete),
        );
        assert!(result.is_err(), "local stop after stream ack must not be treated as Completed");
        let progress = engine.get_progress("fixture-stop-job").unwrap();
        assert_eq!(progress.phase, TransferPhase::AwaitingConfirmation);
        assert!(!progress.is_complete);
        peer.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outbound_stream_aborts_immediately_on_mid_transfer_peer_cancel() {
        let root = std::env::temp_dir().join(format!("native-mishare-cancel-{}", uuid::Uuid::new_v4()));
        let file = root.join("fixture.bin");
        std::fs::create_dir_all(&root).unwrap();
        let fixture = vec![0x66u8; 1024 * 1024];
        std::fs::write(&file, &fixture).unwrap();
        let engine = FileTransferEngine::new(&root, &root);
        let meta = FileTransferEngine::prepare_outbound_meta(&file, "fixture-cancel-job").unwrap();
        engine.begin_outbound_progress(&meta);

        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.transfer", 2, 2),
        )
        .unwrap();
        let response = server.open_response().unwrap();
        let server_job = server.take_socket_job().unwrap();

        let peer = std::thread::spawn(move || {
            let mut connection = server_job.accept().unwrap();
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let _req = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let reply = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                version: 1,
                body: MiShareFileSendRequestResponse {
                    request_id: 1,
                    task_id: String::new(),
                    reject_reason: 0,
                }
                .encode_to_vec(),
            };
            stream.send_packet(&wrap_packet_bytes(&reply.encode_to_vec()).unwrap()).unwrap();
            let meta_pkt = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let metadata = crate::services::file_transfer::channel_wire::parse_mishare_packet_file_metadata(&meta_pkt, |_| None).unwrap();
            stream
                .send_packet(&crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 2, 0xffff))
                .unwrap();
            // 收到首块数据后立即模拟手机点击取消。
            let _first_block = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let cancel = encode_mishare_cancel_frame("fixture-cancel-job");
            stream.send_packet(&wrap_packet_bytes(&cancel).unwrap()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut saw_cancel_resp = false;
            while Instant::now() < deadline {
                match stream.receive_packet(Duration::from_millis(200)) {
                    Ok(pkt) => {
                        if let Ok(inner) = unwrap_packet_bytes(&pkt) {
                            if let Ok(proto) = MiShareFileSendProtocol::decode(inner) {
                                if proto.tag == MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE {
                                    saw_cancel_resp = true;
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            saw_cancel_resp
        });

        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &response).unwrap();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        let start = Instant::now();
        let err = engine
            .send_file_on_stream(&meta, &file, "fixture-sender", &mut stream, |_, complete| {
                assert!(!complete);
            })
            .unwrap_err();
        assert!(err.to_string().contains("tag=3"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(peer.join().unwrap(), "peer must receive FileSendCancelResponse");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outbound_stream_aborts_before_commit_when_file_content_mutates_with_same_size() {
        let root = std::env::temp_dir().join(format!("native-mishare-hash-{}", uuid::Uuid::new_v4()));
        let file = root.join("fixture.bin");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&file, vec![0x11u8; 32_768]).unwrap();
        let engine = FileTransferEngine::new(&root, &root);
        let meta = FileTransferEngine::prepare_outbound_meta(&file, "fixture-hash-job").unwrap();
        engine.begin_outbound_progress(&meta);
        // 排队后把文件替换为相同字节长度但内容不同的数据，模拟 TOCTOU 替换。
        std::fs::write(&file, vec![0x22u8; 32_768]).unwrap();

        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.transfer", 2, 2),
        )
        .unwrap();
        let response = server.open_response().unwrap();
        let server_job = server.take_socket_job().unwrap();

        let peer = std::thread::spawn(move || {
            let mut connection = server_job.accept().unwrap();
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let _req = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let reply = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                version: 1,
                body: MiShareFileSendRequestResponse {
                    request_id: 1,
                    task_id: String::new(),
                    reject_reason: 0,
                }
                .encode_to_vec(),
            };
            stream.send_packet(&wrap_packet_bytes(&reply.encode_to_vec()).unwrap()).unwrap();
            let meta_pkt = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let metadata = crate::services::file_transfer::channel_wire::parse_mishare_packet_file_metadata(&meta_pkt, |_| None).unwrap();
            stream
                .send_packet(&crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 2, 0xffff))
                .unwrap();
            let _data = stream.receive_packet(Duration::from_secs(2)).unwrap();
            // 发送端在提交前发现 SHA-256 不一致，必须发出 state=4 而非 state=3。
            let state_frame = stream.receive_packet(Duration::from_secs(2)).unwrap();
            assert_eq!(
                state_frame,
                crate::continuity::channel_rpc::wrap_file_stream_state(0, 4, 0xffff)
            );
        });

        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &response).unwrap();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        let err = engine
            .send_file_on_stream(&meta, &file, "fixture-sender", &mut stream, |_, complete| {
                assert!(!complete);
            })
            .unwrap_err();
        assert!(err.to_string().contains("SHA-256"), "unexpected error: {err}");
        peer.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    fn outbound_roundtrip(
        reply_request_id: i32,
        reply_task_id: &'static str,
        reject_reason: i32,
        complete_behavior: PeerCompleteBehavior,
    ) -> (Result<TransferProgress>, TransferProgress) {
        let accepted = reject_reason == 0;
        let expect_complete = accepted
            && !matches!(
                complete_behavior,
                PeerCompleteBehavior::Contradictory(_)
                    | PeerCompleteBehavior::SendError
                    | PeerCompleteBehavior::SilentStayOpen
            );
        let root = std::env::temp_dir().join(format!("native-mishare-fixture-{}", uuid::Uuid::new_v4()));
        let file = root.join("fixture.bin");
        std::fs::create_dir_all(&root).unwrap();
        let fixture: Vec<u8> = (0..150_000u32).map(|value| (value % 251) as u8).collect();
        std::fs::write(&file, &fixture).unwrap();
        let engine = FileTransferEngine::new(&root, &root);
        let meta = FileTransferEngine::prepare_outbound_meta(&file, "fixture-request").unwrap();
        engine.begin_outbound_progress(&meta);
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(&client.connection_private_data("fixture.transfer", 2, 2)).unwrap();
        let response = server.open_response().unwrap();
        let server_job = server.take_socket_job().unwrap();
        let peer = std::thread::spawn(move || {
            let mut connection = server_job.accept().unwrap();
            let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let packet = stream.receive_packet(Duration::from_secs(2)).unwrap();
            let request = MiShareFileSendProtocol::decode(unwrap_packet_bytes(&packet).unwrap()).unwrap();
            let request = MiShareFileSendRequest::decode(request.body.as_slice()).unwrap();
            assert_eq!(request.job_id, "fixture-request");
            assert!(stream.receive_packet(Duration::from_millis(100)).is_err());
            let reply = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                version: 1,
                body: MiShareFileSendRequestResponse {
                    request_id: reply_request_id,
                    task_id: reply_task_id.into(),
                    reject_reason,
                }.encode_to_vec(),
            };
            stream.send_packet(&wrap_packet_bytes(&reply.encode_to_vec()).unwrap()).unwrap();
            if accepted {
                let packet = stream.receive_packet(Duration::from_secs(2)).unwrap();
                let metadata = crate::services::file_transfer::channel_wire::parse_mishare_packet_file_metadata(&packet, |_| None).unwrap();
                assert_eq!(metadata.content_len, fixture.len());
                assert_eq!(metadata.file_name, "fixture.bin");
                assert_eq!(metadata.tag, "1");
                let permit = crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 2, 0xffff);
                stream.send_packet(&permit).unwrap();
                let mut data = Vec::new();
                if matches!(complete_behavior, PeerCompleteBehavior::CloseWithoutResponse) {
                    // 逐块接收直到对端 state=3，回发 state=3 后立即关闭套接字（不在 wait_send_below 中
                    // 误确认后续 FileSendComplete），使发送端发送/刷新 FileSendComplete 时稳定触发对端关闭。
                    let terminal = crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 3, 0xffff);
                    loop {
                        let frame = stream.receive_packet(Duration::from_secs(2)).unwrap();
                        if frame == terminal {
                            break;
                        }
                        let block = interconnect_core::sdk::protocol::channel_rpc::parse_file_stream_data(&frame).unwrap();
                        data.extend_from_slice(block.data);
                    }
                    assert_eq!(data, fixture);
                    stream.send_control_packet(&terminal).unwrap();
                    drop(stream);
                    drop(connection);
                    return;
                }
                stream.receive_to_writer(metadata.packet_id, metadata.content_len, &mut data, |_, _| true).unwrap();
                assert_eq!(data, fixture);
                let packet = stream.receive_packet(Duration::from_secs(2)).unwrap();
                let complete = MiShareFileSendProtocol::decode(unwrap_packet_bytes(&packet).unwrap()).unwrap();
                assert_eq!(complete.tag, MISHARE_TAG_FILE_SEND_COMPLETE);
                assert_eq!(MiShareFileSendComplete::decode(complete.body.as_slice()).unwrap().job_id, request.job_id);
                match complete_behavior {
                    PeerCompleteBehavior::Echo => {
                        let confirmation = MiShareFileSendProtocol {
                            tag: MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
                            version: 1,
                            body: MiShareFileSendCompleteResponse {
                                request_id: 1,
                                task_id: request.job_id,
                                action: String::new(),
                            }.encode_to_vec(),
                        };
                        stream.send_packet(&wrap_packet_bytes(&confirmation.encode_to_vec()).unwrap()).unwrap();
                    }
                    PeerCompleteBehavior::Empty => {
                        let confirmation = MiShareFileSendProtocol {
                            tag: MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
                            version: 1,
                            body: MiShareFileSendCompleteResponse {
                                request_id: 0,
                                task_id: String::new(),
                                action: String::new(),
                            }.encode_to_vec(),
                        };
                        stream.send_packet(&wrap_packet_bytes(&confirmation.encode_to_vec()).unwrap()).unwrap();
                    }
                    PeerCompleteBehavior::PeerAssigned(task_id)
                    | PeerCompleteBehavior::Contradictory(task_id) => {
                        let confirmation = MiShareFileSendProtocol {
                            tag: MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
                            version: 1,
                            body: MiShareFileSendCompleteResponse {
                                request_id: 8,
                                task_id: task_id.into(),
                                action: String::new(),
                            }.encode_to_vec(),
                        };
                        stream.send_packet(&wrap_packet_bytes(&confirmation.encode_to_vec()).unwrap()).unwrap();
                    }
                    PeerCompleteBehavior::CloseWithoutResponse => unreachable!(),
                    PeerCompleteBehavior::SilentStayOpen => {
                        // 保持通道打开但不发送 FileSendCompleteResponse，验证发送端绝不能超时误判成功。
                        std::thread::sleep(Duration::from_millis(600));
                    }
                    PeerCompleteBehavior::SendError => {
                        let error_frame = MiShareFileSendProtocol {
                            tag: MISHARE_TAG_FILE_SEND_ERROR,
                            version: 1,
                            body: MiShareFileSendError {
                                request_id: 1,
                                task_id: String::new(),
                                name: "fixture.bin".into(),
                                id: "1".into(),
                                error_reason: 2,
                            }.encode_to_vec(),
                        };
                        stream.send_packet(&wrap_packet_bytes(&error_frame.encode_to_vec()).unwrap()).unwrap();
                    }
                }
            } else {
                assert!(stream.receive_packet(Duration::from_millis(200)).is_err());
            }
        });
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &response).unwrap();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        let result = engine.send_file_on_stream_with_complete_timeout(
            &meta,
            &file,
            "fixture-sender",
            &mut stream,
            Duration::from_millis(350),
            |_, complete| {
                assert!(accepted);
                if complete { assert!(expect_complete); }
            },
        );
        let progress = engine.get_progress("fixture-request").unwrap();
        peer.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
        (result, progress)
    }
}
