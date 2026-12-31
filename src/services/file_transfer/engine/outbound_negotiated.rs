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
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

/// 协商数据连接的发送分块。对齐官方实现使用的 256 KiB，提高单条 TCP lane 的有效吞吐；
/// 偏移仍写在每个加密分片的描述里，接收端按绝对偏移落盘。
const NEGOTIATED_SEND_CHUNK_SIZE: usize = 256 * 1024;
/// 每条 TCP lane 的收发缓冲目标大小（与官方发送端一致的多通道调优）。
const LANE_SOCKET_BUFFER: usize = 4 * 1024 * 1024;
/// 每条 lane 的待写队列深度；写满时主线程继续推进 KCP 控制并检查取消。
const LANE_QUEUE_DEPTH: usize = 4;
/// 单次 `write` 的阻塞上限；超时后复查中止标记，不丢失已写出的字节。
const LANE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// 手机连续多久没有接收任何数据即判定链路停顿。
const LANE_STALL_TIMEOUT: Duration = Duration::from_secs(15);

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

fn connect_lane(local: SocketAddr, target: SocketAddr) -> Result<TcpStream> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(target), socket2::Type::STREAM, None)?;
    socket.bind(&local.into())?;
    socket.connect_timeout(&target.into(), Duration::from_secs(2)).context("无法连接手机协商的互传数据端口")?;
    let stream = TcpStream::from(socket);
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(LANE_WRITE_TIMEOUT))?;
    let sock_ref = socket2::SockRef::from(&stream);
    let _ = sock_ref.set_send_buffer_size(LANE_SOCKET_BUFFER);
    let _ = sock_ref.set_recv_buffer_size(LANE_SOCKET_BUFFER);
    Ok(stream)
}

/// 与官方发送端一致地并发建立手机交付的全部数据连接；任一条失败即整批失败。
fn connect(stream: &mut EncryptedChannelStream<'_>, offer: &TlvHandshake) -> Result<Vec<TcpStream>> {
    let (local, peer) = stream.connected_ips()?;
    let port = u16::try_from(offer.port_or_channel)?;
    ensure!(port >= 1024 && !local.is_unspecified() && !peer.is_unspecified(), "互传地址或端口无效");
    ensure!((1..=16).contains(&offer.connection_count) && offer.version == 0
        && offer.protocol_version == 1 && offer.enc_mode == 0 && matches!(offer.use_primary, 0 | 1),
        "不支持的互传数据连接参数");
    let target = SocketAddr::new(peer, port);
    let local_bind = SocketAddr::new(local, 0);
    let count = offer.connection_count as usize;
    std::thread::scope(|scope| {
        let handles = (0..count)
            .map(|_| scope.spawn(move || connect_lane(local_bind, target)))
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|_| bail!("互传数据连接建立线程异常")))
            .collect()
    })
}

enum LaneMsg {
    Packet(Vec<u8>),
    Flush(SyncSender<Result<()>>),
}

/// 多通道 MiExpress TCP 写入池：每条 lane 一个写线程与有界队列，
/// 并行模式按块轮询分发，全部 lane 用 Flush 屏障确认写完后才允许发送流结束标记。
struct LanePool {
    senders: Vec<SyncSender<LaneMsg>>,
    handles: Vec<JoinHandle<()>>,
    abort: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    first_error: Arc<Mutex<Option<String>>>,
    next: usize,
}

impl LanePool {
    fn new(sockets: Vec<TcpStream>) -> Result<Self> {
        let abort = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let first_error = Arc::new(Mutex::new(None::<String>));
        let mut senders = Vec::with_capacity(sockets.len());
        let mut handles = Vec::with_capacity(sockets.len());
        for socket in sockets {
            let (tx, rx) = mpsc::sync_channel::<LaneMsg>(LANE_QUEUE_DEPTH);
            let worker = LaneWorker {
                abort: Arc::clone(&abort),
                failed: Arc::clone(&failed),
                first_error: Arc::clone(&first_error),
            };
            let handle = std::thread::Builder::new()
                .name("mishare-express-lane".into())
                .spawn(move || worker.run(socket, rx))
                .context("无法启动互传数据连接写线程")?;
            senders.push(tx);
            handles.push(handle);
        }
        Ok(Self { senders, handles, abort, failed, first_error, next: 0 })
    }

    fn check_failed(&self) -> Result<()> {
        if self.failed.load(Ordering::Acquire) {
            let reason = self
                .first_error
                .lock()
                .map(|slot| slot.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
                .unwrap_or_else(|| "互传数据连接写入失败".into());
            bail!(reason);
        }
        Ok(())
    }

    /// 按流模式选 lane：有序模式固定 lane 0，并行模式轮询。队列写满时由 `control` 推进控制面并检查取消。
    fn send_packet(
        &mut self,
        ordered: bool,
        packet: Vec<u8>,
        control: &mut impl FnMut() -> Result<bool>,
    ) -> Result<()> {
        self.check_failed()?;
        let index = if ordered {
            0
        } else {
            let index = self.next;
            self.next = (index + 1) % self.senders.len();
            index
        };
        let tx = &self.senders[index];
        let mut pending = Some(packet);
        loop {
            self.check_failed()?;
            ensure!(control()?, "互传发送已取消");
            let packet = pending.take().context("互传分块在入队前丢失")?;
            match tx.try_send(LaneMsg::Packet(packet)) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(LaneMsg::Packet(data))) => {
                    pending = Some(data);
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(_)) => bail!("互传数据连接写线程状态异常"),
                Err(TrySendError::Disconnected(_)) => {
                    self.check_failed()?;
                    bail!("互传数据连接写线程已退出");
                }
            }
        }
    }

    /// 等待每条 lane 把已入队的包全部写出，期间继续推进控制面并检查取消。
    fn flush(&self, control: &mut impl FnMut() -> Result<bool>) -> Result<()> {
        for tx in &self.senders {
            let (done_tx, done_rx) = mpsc::sync_channel::<Result<()>>(1);
            let mut pending = LaneMsg::Flush(done_tx);
            loop {
                self.check_failed()?;
                ensure!(control()?, "互传发送已取消");
                match tx.try_send(pending) {
                    Ok(()) => break,
                    Err(TrySendError::Full(msg)) => {
                        pending = msg;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        self.check_failed()?;
                        bail!("互传数据连接写线程已退出");
                    }
                }
            }
            loop {
                self.check_failed()?;
                ensure!(control()?, "互传发送已取消");
                match done_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(())) => break,
                    Ok(Err(error)) => return Err(error),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        self.check_failed()?;
                        bail!("互传数据连接写线程已退出");
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for LanePool {
    fn drop(&mut self) {
        self.abort.store(true, Ordering::Release);
        // 先关闭队列再等待线程退出，避免写线程永远阻塞在空队列上。
        self.senders.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

struct LaneWorker {
    abort: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    first_error: Arc<Mutex<Option<String>>>,
}

impl LaneWorker {
    fn fail(&self, reason: String) {
        let mut slot = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
        drop(slot);
        self.failed.store(true, Ordering::Release);
    }

    fn run(self, mut socket: TcpStream, rx: Receiver<LaneMsg>) {
        let mut last_progress = Instant::now();
        loop {
            let msg = match rx.recv() {
                Ok(msg) => msg,
                Err(_) => break,
            };
            if self.abort.load(Ordering::Acquire) {
                break;
            }
            match msg {
                LaneMsg::Flush(done) => {
                    let _ = done.send(Ok(()));
                }
                LaneMsg::Packet(bytes) => {
                    let mut slice: &[u8] = &bytes;
                    while !slice.is_empty() {
                        if self.abort.load(Ordering::Acquire) {
                            return;
                        }
                        match socket.write(slice) {
                            Ok(0) => {
                                self.fail("手机已关闭互传数据连接".into());
                                return;
                            }
                            Ok(n) => {
                                last_progress = Instant::now();
                                slice = &slice[n..];
                            }
                            // 写超时只表示本次阻塞已到上限，仍可在同一 socket 上继续写完剩余字节。
                            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                                if last_progress.elapsed() >= LANE_STALL_TIMEOUT {
                                    self.fail("手机未继续接收互传数据".into());
                                    return;
                                }
                            }
                            Err(e) => {
                                self.fail(format!("互传数据连接写入失败：{e}"));
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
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
        ensure!(active(), "互传发送已取消");
        let sockets = connect(stream, &offer)?;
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
            // 1 = 单 lane 有序，2 = 多 lane 并行：并行模式按块轮询分发，分片自带绝对偏移由手机重排落盘。
            ensure!(
                start.stream_id == stream_id && matches!(start.status, 1 | 2),
                "互传流许可不匹配"
            );
            let ordered = start.status == 1;
            self.set_transfer_phase(task, TransferPhase::Transferring);
            {
                let mut lanes = LanePool::new(sockets)?;
                let mut reader = HashingReader::new(BufReader::with_capacity(
                    1024 * 1024,
                    std::fs::File::open(path)?,
                ));
                let mut buffer = vec![0u8; NEGOTIATED_SEND_CHUNK_SIZE];
                let mut offset = 0i64;
                let mut last = Instant::now();
                let mut control = || -> Result<bool> {
                    if !active() {
                        return Ok(false);
                    }
                    ensure!(socket_confirmation_alive(stream), "手机已中止互传");
                    Ok(true)
                };
                while offset < meta.file_size {
                    ensure!(active(), "互传发送已取消");
                    lanes.check_failed()?;
                    ensure!(control()?, "互传发送已取消");
                    let n = (meta.file_size - offset).min(NEGOTIATED_SEND_CHUNK_SIZE as i64) as usize;
                    reader.read_exact(&mut buffer[..n])?;
                    let encoded = cipher.encode(stream_id, offset, &buffer[..n])?;
                    lanes.send_packet(ordered, encoded, &mut control)?;
                    offset += n as i64;
                    if offset == meta.file_size || last.elapsed() >= Duration::from_millis(50) {
                        last = Instant::now();
                        self.update_outbound_progress(task, offset, false);
                    }
                }
                // 发送前再确认 Reader 已到末尾且文件内容未在发送期间被等长改写；未声明摘要时跳过哈希比对。
                let reached_eof = reader.read(&mut [0])? == 0;
                let hash_matches = meta.sha256_hash.is_empty()
                    || reader.finalize_hex() == meta.sha256_hash;
                ensure!(
                    reached_eof && hash_matches,
                    "发送过程中文件内容已发生变化，已中止提交（SHA-256 或长度与声明不一致）"
                );
                // 先排空所有 lane，再在有序 lane 0 上发送空分片结束标记，避免结束帧先于其他 lane 的数据到达。
                lanes.flush(&mut control)?;
                let eof = cipher.encode(stream_id, offset, &[])?;
                lanes.send_packet(true, eof, &mut control)?;
                lanes.flush(&mut control)?;
                lanes.check_failed()?;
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
