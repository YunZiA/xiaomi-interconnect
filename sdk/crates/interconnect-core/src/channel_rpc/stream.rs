//! 可靠加密 Channel 数据流。不拥有本地文件路径、用户确认或业务记录。

use super::*;
use crate::{driver_api::StopToken, sdk::ChannelSender};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct ChannelStreamCancelled;

impl std::fmt::Display for ChannelStreamCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Channel file stream cancelled")
    }
}

impl std::error::Error for ChannelStreamCancelled {}

pub struct EncryptedChannelStream<'a> {
    session: &'a mut XiaomiKcpSession,
    key: [u8; 32],
    admission: Option<StreamAdmission>,
    fallback_key: Option<[u8; 32]>,
}

#[derive(Clone)]
struct StreamAdmission {
    stop: StopToken,
    sender: Option<ChannelSender>,
    alive: Arc<AtomicBool>,
    idle_timeout: Duration,
}

impl StreamAdmission {
    fn is_open(&self) -> bool {
        !self.stop.is_stopped()
            && self.sender.as_ref().is_none_or(ChannelSender::is_open)
            && self.alive.load(Ordering::Acquire)
    }
}

/// 数据通道的只读代次与逻辑路由租约，可由业务专用旁路数据线程共享。
#[derive(Clone)]
pub struct ChannelStreamLiveness(Option<StreamAdmission>);

impl ChannelStreamLiveness {
    pub fn is_open(&self) -> bool {
        self.0.as_ref().is_none_or(StreamAdmission::is_open)
    }
}

impl<'a> EncryptedChannelStream<'a> {
    /// 底层构造器不提供身份认证。原生引擎对已注册流装配通道/代次准入；
    /// 兼容调用方仍须在上游验证逻辑路由并执行业务许可。
    pub fn new(session: &'a mut XiaomiKcpSession, key: [u8; 32]) -> Self {
        Self {
            session,
            key,
            admission: None,
            fallback_key: None,
        }
    }

    pub(crate) fn with_fallback_key(mut self, fallback_key: Option<&[u8; 32]>) -> Self {
        self.fallback_key = fallback_key.copied();
        self
    }

    pub(crate) fn with_admission(
        mut self,
        stop: StopToken,
        sender: ChannelSender,
        alive: Arc<AtomicBool>,
        idle_timeout: Duration,
    ) -> Self {
        self.admission = Some(StreamAdmission {
            stop,
            sender: Some(sender),
            alive,
            idle_timeout,
        });
        self
    }

    /// 旧业务的非注册兼容 Socket 仍受所属运行代次与连接断开约束。
    /// 已注册 Stream 的发送句柄准入不可由该方法替换。
    pub fn with_transport_liveness(mut self, stop: StopToken, alive: Arc<AtomicBool>) -> Self {
        if self.admission.is_none() {
            self.admission = Some(StreamAdmission {
                stop,
                sender: None,
                alive,
                idle_timeout: BUSINESS_PACKET_TIMEOUT,
            });
        }
        self
    }

    pub fn liveness(&self) -> ChannelStreamLiveness {
        ChannelStreamLiveness(self.admission.clone())
    }

    /// 某些历史业务在同次协商中另建 TCP 数据连接，必须复用本 Channel 传输密钥。
    /// 此值不是身份凭据，也不能作为其他逻辑通道的准入凭据。
    pub fn compatibility_data_key(&self) -> [u8; 32] {
        self.key
    }

    pub fn is_open(&self) -> bool {
        self.admission.as_ref().is_none_or(StreamAdmission::is_open)
    }

    /// 发送完整的已编码 Channel 控制包。业务负责内容及许可语义；不隐式启动数据流。
    pub fn send_packet(&mut self, packet: &[u8]) -> anyhow::Result<()> {
        self.send_control_packet(packet)?;
        self.flush_packets(CHANNEL_FILE_BLOCK_TIMEOUT)
    }

    /// 发送控制包而不额外等待 ACK，保留请求应答、主动握手和取消的历史时序。
    pub fn send_control_packet(&mut self, packet: &[u8]) -> anyhow::Result<()> {
        if !self.is_open() {
            return Err(ChannelStreamCancelled.into());
        }
        send_encrypted_packet(self.session, &self.key, packet)
    }

    pub fn flush_packets(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let admission = self.admission.as_ref();
        let timeout = admission.map_or(timeout, |guard| guard.idle_timeout.min(timeout));
        if !self.session.wait_send_below_while(0, timeout, || {
            admission.is_none_or(StreamAdmission::is_open)
        })? {
            return Err(ChannelStreamCancelled.into());
        }
        Ok(())
    }

    /// 等待人工确认时推进 KCP，并检查已排队的单分片完整控制包；不消费队列。
    pub fn inspect_pending_control(
        &mut self,
        mut accept: impl FnMut(&[u8]) -> bool,
    ) -> anyhow::Result<bool> {
        if !self.is_open() {
            return Ok(false);
        }
        let cipher = new_channel_cipher(&self.key);
        let accepted =
            self.session.pump_keepalive_while(
                |packet| match decode_encrypted_fragment_with_cipher(packet, &cipher) {
                    Ok(fragment) if fragment.count == 1 => accept(&fragment.plaintext),
                    Ok(_) => true,
                    Err(_) => false,
                },
            )?;
        Ok(accepted && self.is_open())
    }

    pub fn pump_keepalive(&mut self) -> anyhow::Result<()> {
        if !self.is_open() {
            return Err(ChannelStreamCancelled.into());
        }
        self.session.pump_keepalive()
    }

    /// 接收完整加密控制包；已注册流还受服务空闲时间和通道撤销约束。
    pub fn receive_packet(&mut self, timeout: Duration) -> anyhow::Result<Vec<u8>> {
        self.receive_packet_inner(timeout, false, || true)
    }

    /// 业务还可附加自身取消/服务开关；该条件只能进一步收紧原有准入。
    pub fn receive_packet_while(
        &mut self,
        timeout: Duration,
        alive: impl FnMut() -> bool,
    ) -> anyhow::Result<Vec<u8>> {
        self.receive_packet_inner(timeout, false, alive)
    }

    /// 某些已验证旧协议的业务控制包使用同次协商派生的候选密钥；流数据仍默认主密钥。
    pub fn receive_packet_with_negotiated_fallback(
        &mut self,
        timeout: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        self.receive_packet_inner(timeout, true, || true)
    }

    fn receive_packet_inner(
        &mut self,
        timeout: Duration,
        allow_fallback: bool,
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<Vec<u8>> {
        let admission = self.admission.as_ref();
        let fallback = if allow_fallback {
            self.fallback_key.as_ref().map(new_channel_cipher)
        } else {
            None
        };
        receive_encrypted_business_packet_with_cipher_while(
            self.session,
            &new_channel_cipher(&self.key),
            fallback.as_ref(),
            admission.map_or(timeout, |guard| timeout.min(guard.idle_timeout)),
            || admission.is_none_or(StreamAdmission::is_open) && alive(),
        )
    }

    /// 严格验证接收方流许可之后才发送 Reader 的字节。
    /// 保持原生块大小、绝对偏移、KCP 高水位流控和终态确认；Reader 变长或变短都拒绝完成。
    pub fn send_from_reader(
        &mut self,
        reader: &mut impl Read,
        expected_len: usize,
        control: &[u8],
        finish_timeout: Duration,
        mut progress: impl FnMut(usize, usize) -> bool,
    ) -> anyhow::Result<usize> {
        let admission = self.admission.clone();
        let mut progress = |done, total| {
            admission.as_ref().is_none_or(StreamAdmission::is_open) && progress(done, total)
        };
        let block_timeout = admission
            .as_ref()
            .map_or(CHANNEL_FILE_BLOCK_TIMEOUT, |guard| {
                CHANNEL_FILE_BLOCK_TIMEOUT.min(guard.idle_timeout)
            });
        let finish_timeout = admission.as_ref().map_or(finish_timeout, |guard| {
            finish_timeout.min(guard.idle_timeout)
        });
        parse_file_stream_accept(control)?;
        anyhow::ensure!(
            expected_len > 0 && (expected_len as u64) <= MAX_STREAM_FILE_LEN,
            "invalid Channel file length"
        );
        self.session.enable_bulk_stream_mode();
        let cipher = new_channel_cipher(&self.key);
        let mut buf = vec![0u8; CHANNEL_FILE_DATA_CHUNK_LEN];
        let mut offset = 0usize;
        loop {
            if !progress(offset, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
            let count =
                read_full_chunk(reader, &mut buf).context("read Channel outbound stream")?;
            if count == 0 {
                break;
            }
            let next = offset
                .checked_add(count)
                .context("Channel file stream offset overflow")?;
            anyhow::ensure!(
                next <= expected_len,
                "Channel file grew after metadata negotiation"
            );
            let frame = wrap_file_stream_data(0, offset, &buf[..count])?;
            self.send_bulk_frame(&frame, &cipher, block_timeout, || {
                progress(offset, expected_len)
            })?;
            offset = next;
            if !progress(offset, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
        }
        anyhow::ensure!(
            offset == expected_len,
            "Channel file length changed during transfer"
        );
        if !progress(offset, expected_len) {
            return Err(ChannelStreamCancelled.into());
        }
        // 只有显式 type 2 / state 3 终态帧才能使对端提交完整流。
        self.send_bulk_frame(
            &wrap_file_stream_state(0, 3, 0xffff),
            &cipher,
            block_timeout,
            || progress(offset, expected_len),
        )?;
        if !self
            .session
            .wait_send_below_while(0, block_timeout, || progress(offset, expected_len))?
        {
            return Err(ChannelStreamCancelled.into());
        }
        let result = receive_encrypted_business_packet_with_cipher_while(
            self.session,
            &cipher,
            None,
            finish_timeout,
            || progress(offset, expected_len),
        )?;
        parse_file_stream_success(&result)?;
        Ok(offset)
    }

    fn send_bulk_frame(
        &mut self,
        frame: &[u8],
        cipher: &Aes256Gcm,
        timeout: Duration,
        mut alive: impl FnMut() -> bool,
    ) -> anyhow::Result<()> {
        for fragment in
            encode_encrypted_fragments_with_cipher(frame, cipher, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?
        {
            if !self
                .session
                .wait_for_bulk_send_slot_while(timeout, &mut alive)?
            {
                return Err(ChannelStreamCancelled.into());
            }
            self.session.send_message(&fragment)?;
        }
        Ok(())
    }

    pub fn receive_to_writer(
        &mut self,
        packet_id: u32,
        expected_len: usize,
        writer: &mut impl Write,
        mut progress: impl FnMut(usize, usize) -> bool,
    ) -> anyhow::Result<usize> {
        let admission = self.admission.as_ref();
        let idle_timeout = admission.map_or(BUSINESS_PACKET_TIMEOUT, |guard| {
            guard.idle_timeout.min(BUSINESS_PACKET_TIMEOUT)
        });
        receive_file_stream_to_writer_with_timeout(
            self.session,
            &self.key,
            packet_id,
            expected_len,
            writer,
            idle_timeout,
            |done, total| admission.is_none_or(StreamAdmission::is_open) && progress(done, total),
        )
    }
}

/// 跨 Reader 短读继续填满同一个原生块，仅在 EOF 返回不足一块的数据。
pub fn read_full_chunk<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_liveness_cannot_replace_registered_stream_admission() {
        let sessions = crate::netbus::session_registry::SessionHandle::default();
        let route = sessions.routes.register("F1F2F3F4", "fixture.stream");
        let fixture_socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let mut session = XiaomiKcpSession::connect(fixture_socket.local_addr().unwrap()).unwrap();
        let stream = EncryptedChannelStream::new(&mut session, [0x17; 32])
            .with_admission(
                Default::default(),
                route.sender(),
                Arc::new(AtomicBool::new(true)),
                Duration::from_secs(2),
            )
            .with_transport_liveness(Default::default(), Arc::new(AtomicBool::new(true)));
        let worker = stream.liveness();
        assert!(worker.is_open());
        sessions.invalidate();
        assert!(!stream.is_open());
        assert!(!worker.is_open());
    }

    #[test]
    fn inspecting_queued_control_for_confirmation_does_not_consume_it() {
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.stream", 1, 2),
        )
        .unwrap();
        let open = server.open_response().unwrap();
        let job = server.take_socket_job().unwrap();
        let worker = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let mut stream =
                EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let accepted = stream
                    .inspect_pending_control(|packet| packet != b"fixture-stop")
                    .unwrap();
                if !accepted {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "控制队列没有收到测试取消帧"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                stream.receive_packet(Duration::from_secs(1)).unwrap(),
                b"fixture-stop"
            );
        });
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let mut stream =
            EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        stream.send_packet(b"fixture-stop").unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn read_full_chunk_fills_exact_blocks_across_buf_reader_boundaries() {
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut reader = std::io::BufReader::with_capacity(65_536, std::io::Cursor::new(&payload));
        let mut chunk = vec![0u8; CHANNEL_FILE_DATA_CHUNK_LEN];
        let mut lengths = Vec::new();
        let mut received = Vec::new();
        loop {
            let count = read_full_chunk(&mut reader, &mut chunk).unwrap();
            if count == 0 {
                break;
            }
            lengths.push(count);
            received.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(lengths, vec![64_592, 64_592, 64_592, 6224]);
        assert_eq!(received, payload);
    }

    #[test]
    fn negotiated_encrypted_stream_transfers_multiblock_reader_to_writer() {
        let client = ChannelRpcClient::new();
        let private = client.connection_private_data("fixture.stream", 1, 2);
        let mut server = ChannelRpcServer::from_connection_private_data(&private).unwrap();
        let open = server.open_response().unwrap();
        let job = server.take_socket_job().unwrap();
        let worker = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let key = connection.transport_key;
            let metadata_packet = receive_encrypted_business_packet(
                &mut connection.session,
                &key,
                Duration::from_secs(3),
            )
            .unwrap();
            let metadata = parse_packet_file_metadata(&metadata_packet).unwrap();
            send_encrypted_packet(
                &mut connection.session,
                &key,
                &wrap_file_stream_state(metadata.packet_id, 2, 0xffff),
            )
            .unwrap();
            let mut received = Vec::new();
            EncryptedChannelStream::new(&mut connection.session, key)
                .receive_to_writer(
                    metadata.packet_id,
                    metadata.content_len,
                    &mut received,
                    |_, _| true,
                )
                .unwrap();
            received
        });
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let key = connection.transport_key;
        let payload: Vec<u8> = (0..150_000u32).map(|value| (value % 251) as u8).collect();
        let metadata =
            wrap_packet_file_metadata(payload.len(), "application/octet-stream", "fixture.bin")
                .unwrap();
        send_encrypted_packet(&mut connection.session, &key, &metadata).unwrap();
        let control = receive_encrypted_business_packet(
            &mut connection.session,
            &key,
            Duration::from_secs(3),
        )
        .unwrap();
        let written = EncryptedChannelStream::new(&mut connection.session, key)
            .send_from_reader(
                &mut std::io::Cursor::new(&payload),
                payload.len(),
                &control,
                Duration::from_secs(3),
                |_, _| true,
            )
            .unwrap();
        assert_eq!(written, payload.len());
        assert_eq!(worker.join().unwrap(), payload);
    }

    #[test]
    fn stalled_receive_stream_can_cancel_without_waiting_for_ten_minute_timeout() {
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.stream", 1, 2),
        )
        .unwrap();
        let open = server.open_response().unwrap();
        let job = server.take_socket_job().unwrap();
        let worker = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let key = connection.transport_key;
            let mut writer = Vec::new();
            let mut checks = 0;
            let start = std::time::Instant::now();
            let result = EncryptedChannelStream::new(&mut connection.session, key)
                .receive_to_writer(0, 100, &mut writer, |_, _| {
                    checks += 1;
                    checks < 4
                });
            assert!(result
                .unwrap_err()
                .downcast_ref::<ChannelStreamCancelled>()
                .is_some());
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(writer.is_empty());
        });
        let _connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        worker.join().unwrap();
    }
}
