//! 原生 SDK WLAN 出站互传。通过认证租约关联发送意图，审批、文件元数据和进度仍由业务负责。

use super::{protocol::*, FileTransferEngine, TransferProgress, TransferPhase};
use crate::continuity::channel_rpc::{
    is_kcp_timeout, unwrap_packet_bytes, wrap_packet_bytes, wrap_packet_file_metadata_with_tag,
};
use anyhow::{bail, ensure, Context, Result};
use interconnect_core::sdk::{
    protocol::peer::{PeerIdentity, ShortDeviceId}, EncryptedChannelStream, EngineRoutes,
    StreamContext, StreamOpenHandle,
};
use prost::Message;
use std::{path::{Path, PathBuf}, sync::mpsc::{self, SyncSender}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

pub(crate) const MISHARE_WLAN_SERVICE: &str = "com.miui.mishare.connectivity:miShareBasic";

pub(super) struct NativeSend {
    peer: PeerIdentity,
    meta: FileTransferMetaRequest,
    path: PathBuf,
    local_name: String,
    lease: StreamOpenHandle,
    deadline: Instant,
    result: SyncSender<Result<TransferProgress>>,
}

impl FileTransferEngine {
    /// 等待 SDK 已认证逻辑路由交付数据流，不启动额外的 WLAN 物理会话。
    pub(crate) fn send_file_via_native_wlan(
        &self, routes: &EngineRoutes, peer: ShortDeviceId, path: &Path,
        transfer_id: &str, local_name: &str,
    ) -> Result<TransferProgress> {
        let identity = routes.resolve_peer(&peer.to_string()).context("互传对端未认证")?;
        let meta = Self::prepare_outbound_meta(path, transfer_id)?;
        ensure!(meta.file_size > 0 && meta.file_size as u64 <= interconnect_core::sdk::protocol::channel_rpc::MAX_STREAM_FILE_LEN, "互传文件大小不符合加密流限制");
        ensure!(!self.is_cancelled(transfer_id), "互传发送已取消");
        let (tx, rx) = mpsc::sync_channel(1);
        let lease = {
            let mut pending = self.native_sends.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, send| {
                let valid = send.lease.is_open() && send.deadline > Instant::now() && !self.is_cancelled(&send.meta.transfer_id);
                if !valid { send.lease.close(); }
                valid
            });
            ensure!(!pending.contains_key(&peer), "该设备已有正在协商的互传任务");
            let lease = routes.open_stream_channel_with_trust(peer, MISHARE_WLAN_SERVICE, Some(0x30))?;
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
                if self.is_cancelled(transfer_id) || !lease.is_open() || Instant::now() >= send.deadline {
                    lease.close();
                    pending.remove(&peer);
                    bail!("互传协商超时、关闭或取消");
                }
            }
            // 已被工作线程消费的请求由流关闭与业务取消控制，不再套用协商超时。
        }
    }

    pub(crate) fn serve_native_mishare(&self, ctx: StreamContext, mut stream: EncryptedChannelStream<'_>) -> Result<()> {
        ensure!(ctx.service_name == MISHARE_WLAN_SERVICE, "主动互传数据通道服务不匹配");
        let send = {
            let mut pending = self.native_sends.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(pending.get(&ctx.peer.short_id).is_some_and(|send| {
                send.peer.cert_did == ctx.peer.cert_did && send.lease.matches_context(&ctx)
                    && send.deadline > Instant::now() && !self.is_cancelled(&send.meta.transfer_id)
            }), "主动互传通道没有匹配的发送任务");
            pending.remove(&ctx.peer.short_id).expect("发送任务已匹配")
        };
        let result = self.send_file_on_stream(&send.meta, &send.path, &send.local_name, &mut stream, |_, _| {});
        if result.is_err() && self.is_cancelled(&send.meta.transfer_id) && stream.is_open() {
            if let Ok(cancel) = wrap_packet_bytes(&encode_mishare_cancel_frame(&send.meta.transfer_id)) {
                let _ = stream.send_control_packet(&cancel);
                let _ = stream.flush_packets(Duration::from_millis(500));
            }
        }
        let _ = send.result.send(result);
        Ok(())
    }

    /// 传输业务阶段与物理路由无关：必须先收到对端的明确许可，再发送文件流。
    pub(super) fn send_file_on_stream(
        &self, meta: &FileTransferMetaRequest, path: &Path, local_name: &str,
        stream: &mut EncryptedChannelStream<'_>, mut on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        let transfer_id = &meta.transfer_id;
        let expected = usize::try_from(meta.file_size).context("互传文件长度超过平台范围")?;
        ensure!(expected > 0 && expected as u64 <= interconnect_core::sdk::protocol::channel_rpc::MAX_STREAM_FILE_LEN,
            "互传文件大小不符合加密流限制");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        let file_id = "1".to_string();
        let request = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_REQUEST, version: 1,
            body: MiShareFileSendRequest {
                request_id: 1,
                device_name: if local_name.is_empty() { crate::paths::default_device_name().to_owned() } else { local_name.to_owned() },
                job_id: transfer_id.clone(),
                file_info: vec![MiShareFileInfo {
                    name: meta.file_name.clone(), size: meta.file_size, id: file_id.clone(),
                    hash: meta.sha256_hash.clone(), mime_type: meta.mime_type.clone(),
                    create_time: now, modify_time: now, is_support: true, ..Default::default()
                }],
                pkg_name: "com.miui.mishare.connectivity".into(),
                version: 1, ..Default::default()
            }.encode_to_vec(),
        }.encode_to_vec();
        let liveness = stream.liveness();
        let active = || !self.is_cancelled(transfer_id) && liveness.is_open();
        ensure!(active(), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::AwaitingAcceptance);
        stream.send_control_packet(&wrap_packet_bytes(&request)?)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut control = MishareControlSession::default();
        loop {
            ensure!(active(), "互传发送已取消");
            ensure!(Instant::now() < deadline, "等待手机确认接收超时");
            let packet = match stream.receive_packet_while(Duration::from_millis(500), active) {
                Ok(packet) => packet,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            };
            let inner = unwrap_packet_bytes(&packet)?;
            let proto = MiShareFileSendProtocol::decode(inner)?;
            if proto.tag == MISHARE_TAG_FILE_SEND_RESPONSE {
                ensure!(Instant::now() < deadline && active(), "互传确认已超时或取消");
                let response = MiShareFileSendRequestResponse::decode(proto.body.as_slice())?;
                ensure!(response.request_id == 1 && response.task_id == *transfer_id, "手机确认应答与本次互传任务不匹配");
                if response.reject_reason != 0 {
                    self.mark_failed(transfer_id, format!("手机拒绝互传请求 ({})", response.reject_reason));
                    bail!("手机拒绝了隔空互传请求 (reject_reason={})", response.reject_reason);
                }
                break;
            }
            if let Some(reply) = control.handle(self, inner, None, || active() && stream.pump_keepalive().is_ok()) {
                stream.send_control_packet(&wrap_packet_bytes(&reply)?)?;
            }
        }
        ensure!(active(), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::Transferring);
        stream.send_control_packet(&wrap_packet_file_metadata_with_tag(expected, &meta.mime_type, &meta.file_name, &file_id)?)?;
        let permit = stream.receive_packet_while(Duration::from_secs(10), active)?;
        let mut reader = std::io::BufReader::with_capacity(1024 * 1024, std::fs::File::open(path)?);
        let mut last_progress_at = Instant::now();
        let mut last_offset = 0;
        stream.send_from_reader(&mut reader, expected, &permit, Duration::from_secs(15), |offset, total| {
            if !active() { return false; }
            if offset > last_offset && (offset >= total || last_progress_at.elapsed() >= Duration::from_millis(50)) {
                last_offset = offset;
                last_progress_at = Instant::now();
                self.update_outbound_progress(transfer_id, offset as i64, false);
                on_progress(offset as i64, false);
            }
            true
        })?;
        ensure!(active(), "互传发送已取消");
        self.set_transfer_phase(transfer_id, TransferPhase::AwaitingConfirmation);
        let complete = MiShareFileSendProtocol {
            tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 1,
            body: MiShareFileSendComplete { request_id: 1, job_id: transfer_id.clone() }.encode_to_vec(),
        };
        stream.send_control_packet(&wrap_packet_bytes(&complete.encode_to_vec())?)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            ensure!(active() && Instant::now() < deadline, "等待互传业务完成确认超时或取消");
            let packet = match stream.receive_packet_while(Duration::from_millis(500), active) {
                Ok(packet) => packet,
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            };
            let inner = unwrap_packet_bytes(&packet)?;
            let response = MiShareFileSendProtocol::decode(inner)?;
            if response.tag == MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE {
                let confirmation = MiShareFileSendCompleteResponse::decode(response.body.as_slice())?;
                if confirmation.request_id == 1 && confirmation.task_id == *transfer_id { break; }
            }
            if let Some(reply) = control.handle(self, inner, None, || active()) {
                stream.send_control_packet(&wrap_packet_bytes(&reply)?)?;
            }
        }
        ensure!(active(), "互传发送已取消");
        self.update_outbound_progress(transfer_id, meta.file_size, true);
        on_progress(meta.file_size, true);
        self.get_progress(transfer_id).context("互传进度已被移除")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::sdk::protocol::channel_rpc::{ChannelRpcClient, ChannelRpcServer};

    #[test]
    fn outbound_stream_waits_for_matching_confirmation_before_file_metadata() {
        outbound_roundtrip(false, false);
    }

    #[test]
    fn outbound_stream_transfers_multiblock_file_only_after_matching_permission() {
        outbound_roundtrip(true, true);
    }

    #[test]
    fn outbound_stream_does_not_complete_on_confirmation_for_other_task() {
        outbound_roundtrip(true, false);
    }

    fn outbound_roundtrip(accepted: bool, confirmed: bool) {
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
            // 即使同意字段是 0，也不能将其他任务的确认当作本次许可。
            let reply = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_RESPONSE,
                version: 1,
                body: MiShareFileSendRequestResponse {
                    request_id: request.request_id,
                    task_id: if accepted { request.job_id.clone() } else { "fixture-other-job".into() },
                    reject_reason: 0,
                }.encode_to_vec(),
            };
            stream.send_packet(&wrap_packet_bytes(&reply.encode_to_vec()).unwrap()).unwrap();
            if accepted {
                let packet = stream.receive_packet(Duration::from_secs(2)).unwrap();
                let metadata = crate::services::file_transfer::channel_wire::parse_mishare_packet_file_metadata(&packet, None).unwrap();
                assert_eq!(metadata.content_len, fixture.len());
                assert_eq!(metadata.file_name, "fixture.bin");
                assert_eq!(metadata.tag, "1");
                let permit = crate::continuity::channel_rpc::wrap_file_stream_state(metadata.packet_id, 2, 0xffff);
                stream.send_packet(&permit).unwrap();
                let mut data = Vec::new();
                stream.receive_to_writer(metadata.packet_id, metadata.content_len, &mut data, |_, _| true).unwrap();
                assert_eq!(data, fixture);
                let packet = stream.receive_packet(Duration::from_secs(2)).unwrap();
                let complete = MiShareFileSendProtocol::decode(unwrap_packet_bytes(&packet).unwrap()).unwrap();
                assert_eq!(complete.tag, MISHARE_TAG_FILE_SEND_COMPLETE);
                assert_eq!(MiShareFileSendComplete::decode(complete.body.as_slice()).unwrap().job_id, request.job_id);
                let confirmation = MiShareFileSendProtocol {
                    tag: MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE,
                    version: 1,
                    body: MiShareFileSendCompleteResponse {
                        request_id: 1,
                        task_id: if confirmed { request.job_id.clone() } else { "fixture-other-job".into() },
                        action: String::new(),
                    }.encode_to_vec(),
                };
                stream.send_packet(&wrap_packet_bytes(&confirmation.encode_to_vec()).unwrap()).unwrap();
            } else {
                assert!(stream.receive_packet(Duration::from_millis(200)).is_err());
            }
        });
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &response).unwrap();
        let mut stream = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        let result = engine.send_file_on_stream(&meta, &file, "fixture-sender", &mut stream, |_, complete| {
            assert!(accepted);
            if complete { assert!(confirmed); }
        });
        if accepted && confirmed {
            assert!(result.unwrap().is_complete);
            assert_eq!(engine.get_progress("fixture-request").unwrap().transferred_bytes, meta.file_size);
        } else if accepted {
            assert!(result.is_err());
            let progress = engine.get_progress("fixture-request").unwrap();
            assert_eq!(progress.phase, TransferPhase::AwaitingConfirmation);
            assert_eq!(progress.transferred_bytes, meta.file_size);
            assert!(!progress.is_complete);
        } else {
            assert!(result.unwrap_err().to_string().contains("任务不匹配"));
            assert_eq!(engine.get_progress("fixture-request").unwrap().transferred_bytes, 0);
            assert!(!engine.get_progress("fixture-request").unwrap().is_complete);
        }
        peer.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
