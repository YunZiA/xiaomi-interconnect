//! 同账号 WLAN 的 Express 模式。加密 KCP 承载业务控制，附属数据连接不能重新选择设备或网络。

use super::{protocol::*, FileTransferEngine, HashingReader, TransferPhase, TransferProgress};
use super::super::channel_inbound::wrap_tlv_tag2_frame;
use super::protocol::wlan_express::DataCipher;
use crate::continuity::channel_rpc::{is_kcp_timeout, unwrap_packet_bytes, wrap_packet_bytes, EncryptedChannelStream};
use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use std::{
    io::{BufReader, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

pub(super) fn receive_offer(
    stream: &mut EncryptedChannelStream<'_>, active: impl FnMut() -> bool,
) -> Result<Option<TlvHandshake>> {
    let packet = match stream.receive_packet_while(Duration::from_millis(900), active) {
        Ok(packet) => packet,
        Err(e) if is_kcp_timeout(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let inner = unwrap_packet_bytes(&packet)?;
    let TlvExpressFrame::Handshake(offer) = TlvExpressFrame::decode_control(inner)? else {
        bail!("对端在互传请求前发送了未知控制帧");
    };
    tracing::info!(?offer, "WLAN Express 收到数据连接邀请");
    Ok(Some(offer))
}

fn send(stream: &mut EncryptedChannelStream<'_>, bytes: &[u8]) -> Result<()> {
    stream.send_control_packet(&wrap_packet_bytes(bytes)?)
}

enum Event {
    Message(MiShareFileSendProtocol),
    Begin(TlvStreamRcvBegin),
    End(TlvStreamRcvEnd),
}

fn event(
    stream: &mut EncryptedChannelStream<'_>, engine: &FileTransferEngine, task: &str,
    timeout: Duration,
) -> Result<Event> {
    let deadline = Instant::now() + timeout;
    let mut session = MishareControlSession::default();
    loop {
        ensure!(Instant::now() < deadline, "等待手机互传控制应答超时");
        ensure!(!engine.is_cancelled(task), "互传发送已取消");
        let packet = match stream.receive_packet_while(Duration::from_millis(300), || !engine.is_cancelled(task)) {
            Ok(packet) => packet,
            Err(e) if is_kcp_timeout(&e) => continue,
            Err(e) => return Err(e),
        };
        let payload = unwrap_packet_bytes(&packet)?;
        match TlvExpressFrame::decode_control(payload)? {
            TlvExpressFrame::Bytes(fragment) => {
                let Some(body) = session.accept_fragment(&fragment) else { continue };
                let message = MiShareFileSendProtocol::decode(body.as_slice())?;
                tracing::info!(tag = message.tag, "WLAN Express 业务应答");
                if matches!(message.tag, MISHARE_TAG_FILE_SEND_RESPONSE | MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE) {
                    return Ok(Event::Message(message));
                }
                if matches!(message.tag, MISHARE_TAG_FILE_SEND_CANCEL | MISHARE_TAG_FILE_SEND_ERROR) {
                    if let Some(reply) = session.handle(engine, &body, None, || stream.is_open()) {
                        let _ = send(stream, &wrap_tlv_tag2_frame(&reply));
                    }
                    bail!("手机取消或中止了隔空互传 (tag={})", message.tag);
                }
            }
            TlvExpressFrame::StreamRcvBegin(start) => {
                tracing::info!(mode = start.status, "WLAN Express 流许可");
                return Ok(Event::Begin(start));
            }
            TlvExpressFrame::StreamRcvEnd(end) => {
                tracing::info!(result = end.status, "WLAN Express 流结果");
                return Ok(Event::End(end));
            }
            _ => bail!("收到意外的互传控制帧"),
        }
    }
}

fn connect(stream: &mut EncryptedChannelStream<'_>, offer: &TlvHandshake, active: impl Fn() -> bool) -> Result<Vec<TcpStream>> {
    let (local, peer) = stream.connected_ips()?;
    let port = u16::try_from(offer.port_or_channel)?;
    ensure!(port >= 1024 && !local.is_unspecified() && !peer.is_unspecified(), "互传地址或端口无效");
    ensure!((1..=8).contains(&offer.connection_count) && offer.version == 0
        && offer.protocol_version == 1 && offer.enc_mode == 0 && matches!(offer.use_primary, 0 | 1),
        "不支持的互传数据连接参数");
    let mut sockets = Vec::new();
    for _ in 0..offer.connection_count {
        ensure!(active(), "互传发送已取消");
        let target = SocketAddr::new(peer, port);
        let socket = socket2::Socket::new(socket2::Domain::for_address(target), socket2::Type::STREAM, None)?;
        socket.bind(&SocketAddr::new(local, 0).into())?;
        socket.connect_timeout(&target.into(), Duration::from_secs(2)).context("无法连接手机协商的互传数据端口")?;
        let socket = TcpStream::from(socket);
        socket.set_write_timeout(Some(Duration::from_millis(150)))?;
        socket.set_nodelay(true)?;
        sockets.push(socket);
        stream.pump_keepalive()?;
    }
    Ok(sockets)
}

/// TCP 阻塞期间仍要处理 KCP 上的终止通知。超时只重试尚未写出的部分，不能重发帧头。
fn write_data(
    control: &mut EncryptedChannelStream<'_>, socket: &mut TcpStream, mut bytes: &[u8],
    active: impl Fn() -> bool,
) -> Result<()> {
    let mut last_write = Instant::now();
    while !bytes.is_empty() {
        ensure!(active(), "互传发送已取消");
        ensure!(last_write.elapsed() < Duration::from_secs(15), "手机未继续接收互传数据");
        ensure!(socket_confirmation_alive(control), "手机已中止互传");
        match socket.write(bytes) {
            Ok(0) => bail!("手机已关闭数据连接"),
            Ok(n) => {
                last_write = Instant::now();
                bytes = &bytes[n..];
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl FileTransferEngine {
    pub(super) fn send_negotiated(
        &self, meta: &FileTransferMetaRequest, path: &Path, local_name: &str,
        stream: &mut EncryptedChannelStream<'_>, offer: TlvHandshake,
    ) -> Result<TransferProgress> {
        let task = meta.transfer_id.as_str();
        let liveness = stream.liveness();
        let active = || !self.is_cancelled(task) && liveness.is_open();
        let cipher = DataCipher::new(&offer.service_or_key)?;
        let mut sockets = connect(stream, &offer, active)?;
        let mut peer_task_id = None;
        let mut accepted = false;
        let result = (|| {
            ensure!(active(), "互传发送已取消");
            self.set_transfer_phase(task, TransferPhase::AwaitingAcceptance);
            send(stream, &wrap_tlv_tag2_frame(&Self::file_send_request(meta, local_name)))?;
            let Event::Message(reply) = event(stream, self, task, Duration::from_secs(35))? else {
                bail!("未收到互传接收确认");
            };
            ensure!(reply.tag == MISHARE_TAG_FILE_SEND_RESPONSE, "互传接收确认不匹配");
            let response = MiShareFileSendRequestResponse::decode(reply.body.as_slice())?;
            match evaluate_mishare_send_request_response(task, &response) {
                MiShareSendRequestReply::Rejected(reason) => {
                    self.mark_rejected(task, reason);
                    bail!("手机拒绝了隔空互传请求 (reject_reason={reason})");
                }
                MiShareSendRequestReply::Accepted { peer_task_id: id } => {
                    accepted = true;
                    peer_task_id = id;
                }
            }
            let stream_id = 1;
            let snd = TlvExpressFrame::StreamSnd(TlvStreamSnd {
                version: 0, stream_id, content_length: -1,
                header: Vec::new(), filename: meta.file_name.clone(),
                file_tag: "1".to_owned(),
            });
            send(stream, &snd.encode())?;
            let Event::Begin(start) = event(stream, self, task, Duration::from_secs(10))? else {
                bail!("未收到互传流许可");
            };
            ensure!(start.stream_id == stream_id && matches!(start.status, 1..=3), "互传流许可不匹配");
            self.set_transfer_phase(task, TransferPhase::Transferring);
            let mut reader = HashingReader::new(BufReader::with_capacity(1024*1024, std::fs::File::open(path)?));
            let mut offset = 0;
            let mut last = Instant::now();
            loop {
                ensure!(active(), "互传发送已取消");
                let n = (meta.file_size - offset).min(EXPRESS_STREAMLET_CHUNK_SIZE as i64) as usize;
                let mut data = vec![0; n];
                reader.read_exact(&mut data)?;
                if n == 0 {
                    ensure!(reader.read(&mut [0])? == 0 && reader.finalize_hex() == meta.sha256_hash,
                        "发送过程中文件内容已发生变化，已中止提交（SHA-256 或长度与声明不一致）");
                }
                let encoded = cipher.encode(stream_id, offset, &data)?;
                if n > 0 {
                    if let Some(coordinator) = self.rate_coordinator() {
                        let delay = coordinator.acquire_outbound_budget(encoded.len());
                        if !delay.is_zero() {
                            let wait_until = Instant::now() + delay;
                            while Instant::now() < wait_until {
                                ensure!(active(), "互传发送已取消");
                                let _ = stream.pump_keepalive();
                                let slice = wait_until
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(5));
                                std::thread::sleep(slice);
                            }
                        }
                    }
                }
                // 保持单流有序，额外连接保留到本次控制会话完成。
                write_data(stream, &mut sockets[0], &encoded, active)?;
                if n == 0 { break; }
                offset += n as i64;
                if offset == meta.file_size || last.elapsed() >= Duration::from_millis(50) {
                    last = Instant::now();
                    self.update_outbound_progress(task, offset, false);
                }
            }
            let Event::End(end) = event(stream, self, task, Duration::from_secs(60))? else {
                bail!("未收到互传流结束确认");
            };
            ensure!(end.stream_id == stream_id && end.status == 1, "手机未确认接收完整文件");
            self.set_transfer_phase(task, TransferPhase::AwaitingConfirmation);
            let complete = MiShareFileSendProtocol {
                tag: MISHARE_TAG_FILE_SEND_COMPLETE, version: 1,
                body: MiShareFileSendComplete { request_id: 1, job_id: task.to_owned() }.encode_to_vec(),
            };
            send(stream, &wrap_tlv_tag2_frame(&complete.encode_to_vec()))?;
            let Event::Message(reply) = event(stream, self, task, super::outbound_native::COMPLETE_RESPONSE_TIMEOUT)? else {
                bail!("未收到互传任务完成确认");
            };
            ensure!(reply.tag == MISHARE_TAG_FILE_SEND_COMPLETE_RESPONSE, "互传完成确认不匹配");
            let confirmation = MiShareFileSendCompleteResponse::decode(reply.body.as_slice())?;
            validate_mishare_complete_response(task, peer_task_id.as_deref(), &confirmation)?;
            ensure!(!self.is_cancelled(task), "互传发送已取消");
            self.update_outbound_progress(task, meta.file_size, true);
            self.get_progress(task).context("互传进度已被移除")
        })();
        if result.is_err() && stream.is_open() && (self.is_cancelled(task) || accepted) {
            let cancel = encode_mishare_cancel_frame(peer_task_id.as_deref().unwrap_or(task));
            let _ = send(stream, &wrap_tlv_tag2_frame(&cancel));
            let _ = stream.flush_packets(Duration::from_millis(500));
        }
        result
    }
}
