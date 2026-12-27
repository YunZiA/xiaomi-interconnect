//! 可靠加密 Channel 数据流。不拥有本地文件路径、用户确认或业务记录。

use super::*;
use crate::{
    domain::channel::CloseReason,
    driver_api::StopToken,
    netbus::session_registry::ChannelSender,
    transport::p2p::TransferRateCoordinator,
    wire::kcp::{KcpSendWaitOutcome, XIAOMI_KCP_RECEIVE_WINDOW},
};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

pub use crate::domain::failure::ChannelStreamCancelled;

/// 出站文件流传输或等待终态确认期间，收到对端穿插业务控制帧时的上层裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundStreamControlAction {
    /// 忽略该帧并继续当前文件流（例如 `BackgroundWaitRequest`）。
    Ignore,
    /// 回发一条加密业务控制帧后继续当前文件流。
    Reply(Vec<u8>),
    /// 立即中止当前文件流；若提供 `reply`，返回错误前尽力加密回发并短暂刷新。
    Abort {
        reply: Option<Vec<u8>>,
        reason: String,
    },
}

pub struct EncryptedChannelStream<'a> {
    session: &'a mut XiaomiKcpSession,
    key: [u8; 32],
    admission: Option<StreamAdmission>,
    fallback_key: Option<[u8; 32]>,
    max_fragment_plaintext_len: usize,
    rate_coordinator: Option<Arc<TransferRateCoordinator>>,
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

    fn close_reason(&self) -> Option<CloseReason> {
        if self.stop.is_stopped() {
            return Some(CloseReason::GenerationStopped);
        }
        if let Some(sender) = &self.sender {
            if let Some(reason) = sender.snapshot().close_reason {
                return Some(reason);
            }
            if !sender.is_open() {
                // 注册表失活或路由被替换但未写入显式原因时，绝不能归类为 PeerClosed。
                return Some(CloseReason::GenerationStopped);
            }
        }
        if !self.alive.load(Ordering::Acquire) {
            return Some(CloseReason::LocalClosed);
        }
        None
    }
}

/// 数据通道的只读代次与逻辑路由租约，可由业务专用旁路数据线程共享。
#[derive(Clone)]
pub struct ChannelStreamLiveness(Option<StreamAdmission>);

impl ChannelStreamLiveness {
    pub fn is_open(&self) -> bool {
        self.0.as_ref().is_none_or(StreamAdmission::is_open)
    }

    pub fn close_reason(&self) -> Option<CloseReason> {
        self.0.as_ref().and_then(StreamAdmission::close_reason)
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
            max_fragment_plaintext_len: CHANNEL_FRAGMENT_PLAINTEXT_LEN,
            rate_coordinator: None,
        }
    }

    /// 注入跨业务传输速率协调器，用于出站令牌桶微等待与入站 KCP 协议层通告窗口反压。
    pub fn with_rate_coordinator(
        mut self,
        coordinator: Option<Arc<TransferRateCoordinator>>,
    ) -> Self {
        self.rate_coordinator = coordinator;
        self
    }

    /// 返回当前流已绑定的跨业务传输速率协调器句柄。
    pub fn rate_coordinator(&self) -> Option<&Arc<TransferRateCoordinator>> {
        self.rate_coordinator.as_ref()
    }

    /// 在已借用的通道流上动态绑定或替换跨业务传输速率协调器。
    pub fn set_rate_coordinator(
        &mut self,
        coordinator: Option<Arc<TransferRateCoordinator>>,
    ) {
        self.rate_coordinator = coordinator;
    }

    /// 按通道协商结果设置加密分片的最大明文长度（钳位到 `1..=CHANNEL_FRAGMENT_PLAINTEXT_LEN`）。
    pub fn with_max_fragment_plaintext_len(mut self, max_plaintext_len: usize) -> Self {
        self.max_fragment_plaintext_len = max_plaintext_len.clamp(1, CHANNEL_FRAGMENT_PLAINTEXT_LEN);
        self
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

    /// 返回本次数据流实际连接的本机与对端 IP。协商附属数据连接时只允许复用这一对地址，
    /// 不能用发现缓存或业务报文中的地址替代。地址本身不提供身份认证。
    pub fn connected_ips(&self) -> anyhow::Result<(std::net::IpAddr, std::net::IpAddr)> {
        Ok((self.session.local_addr()?.ip(), self.session.peer_addr()?.ip()))
    }

    /// 某些历史业务在同次协商中另建 TCP 数据连接，必须复用本 Channel 传输密钥。
    /// 此值不是身份凭据，也不能作为其他逻辑通道的准入凭据。
    pub fn compatibility_data_key(&self) -> [u8; 32] {
        self.key
    }

    pub fn is_open(&self) -> bool {
        self.admission.as_ref().is_none_or(StreamAdmission::is_open)
    }

    /// 返回流通道已关闭时的结构化关闭原因；通道仍打开或未装配准入守卫时返回 `None`。
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.admission
            .as_ref()
            .and_then(StreamAdmission::close_reason)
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
        send_encrypted_packet_with_mtu(
            self.session,
            &self.key,
            packet,
            self.max_fragment_plaintext_len,
        )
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
        progress: impl FnMut(usize, usize) -> bool,
    ) -> anyhow::Result<usize> {
        self.send_from_reader_with_hooks(
            reader,
            expected_len,
            control,
            finish_timeout,
            progress,
            |_| OutboundStreamControlAction::Ignore,
            |_| Ok(()),
        )
    }

    /// 带中继控制帧裁决与提交前校验钩子的流式发送：
    /// - 发送数据块、排空 ACK 与等待 `state=3` 期间都会即时消费对端发来的入站控制帧，
    ///   由 `on_control` 决定忽略、回复或立即中止；
    /// - 在全部字节发完后、发出 `state=3` 提交帧前执行 `before_commit`（如校验实际发送字节的 SHA-256），
    ///   若失败则立即向对端发送 `state=4` 中止帧并拒绝提交。
    #[allow(clippy::too_many_arguments)]
    pub fn send_from_reader_with_hooks<R: Read>(
        &mut self,
        reader: &mut R,
        expected_len: usize,
        control: &[u8],
        finish_timeout: Duration,
        mut progress: impl FnMut(usize, usize) -> bool,
        mut on_control: impl FnMut(&[u8]) -> OutboundStreamControlAction,
        before_commit: impl FnOnce(&mut R) -> anyhow::Result<()>,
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
        self.session
            .set_rate_coordinator(self.rate_coordinator.clone());
        self.session.enable_bulk_stream_mode();
        let started_at = std::time::Instant::now();
        let cipher = new_channel_cipher(&self.key);
        let reject_frame = wrap_file_stream_state(0, 4, 0xffff);
        let max_frag_len = self.max_fragment_plaintext_len;
        // 单个文件数据帧额外携带 66 字节 TLV 头；当对端协商 MTU 极小时缩小读块，
        // 确保每帧分片数不超过 MAX_CHANNEL_FRAGMENT_COUNT。
        let max_frame_for_mtu = max_frag_len
            .saturating_mul(MAX_CHANNEL_FRAGMENT_COUNT)
            .saturating_sub(66)
            .max(1);
        let chunk_len = CHANNEL_FILE_DATA_CHUNK_LEN.min(max_frame_for_mtu);
        let mut buf = vec![0u8; chunk_len];
        let mut offset = 0usize;
        let mut peer_completed = false;
        loop {
            if !progress(offset, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
            if self.session.has_pending_messages() {
                drain_pending_inbound_control(
                    self.session,
                    &cipher,
                    max_frag_len,
                    Duration::from_millis(500).min(block_timeout),
                    &reject_frame,
                    false,
                    &mut peer_completed,
                    &mut on_control,
                    &mut || progress(offset, expected_len),
                )?;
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
            if let Some(coordinator) = &self.rate_coordinator {
                let delay = coordinator.acquire_outbound_budget(frame.len());
                if !delay.is_zero() {
                    let wait_deadline = std::time::Instant::now() + delay;
                    loop {
                        if !progress(offset, expected_len) {
                            return Err(ChannelStreamCancelled.into());
                        }
                        let remaining =
                            wait_deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let _ = self.session.pump_keepalive();
                        if self.session.has_pending_messages() {
                            drain_pending_inbound_control(
                                self.session,
                                &cipher,
                                max_frag_len,
                                Duration::from_millis(500).min(block_timeout),
                                &reject_frame,
                                false,
                                &mut peer_completed,
                                &mut on_control,
                                &mut || progress(offset, expected_len),
                            )?;
                        }
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                }
            }
            send_bulk_frame_with_control(
                self.session,
                &frame,
                &cipher,
                max_frag_len,
                block_timeout,
                &reject_frame,
                &mut on_control,
                &mut || progress(offset, expected_len),
            )?;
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
        if let Err(err) = before_commit(reader) {
            // 提交前校验失败时向对端补发 state=4 中止流，避免接收端保留半截文件或长时间等待。
            if let Ok(fragments) =
                encode_encrypted_fragments_with_cipher(&reject_frame, &cipher, max_frag_len)
            {
                for fragment in fragments {
                    let _ = self.session.send_message(&fragment);
                }
                let _ = self.session.wait_send_below_while(
                    0,
                    Duration::from_millis(300),
                    || progress(offset, expected_len),
                );
            }
            return Err(err);
        }
        // 只有显式 type 2 / state 3 终态帧才能使对端提交完整流。
        send_bulk_frame_with_control(
            self.session,
            &wrap_file_stream_state(0, 3, 0xffff),
            &cipher,
            max_frag_len,
            block_timeout,
            &reject_frame,
            &mut on_control,
            &mut || progress(offset, expected_len),
        )?;
        loop {
            match self
                .session
                .wait_send_below_or_inbound_while(0, block_timeout, || {
                    progress(offset, expected_len)
                })? {
                KcpSendWaitOutcome::Ready => break,
                KcpSendWaitOutcome::Cancelled => return Err(ChannelStreamCancelled.into()),
                KcpSendWaitOutcome::InboundPending => {
                    drain_pending_inbound_control(
                        self.session,
                        &cipher,
                        max_frag_len,
                        Duration::from_millis(500).min(block_timeout),
                        &reject_frame,
                        true,
                        &mut peer_completed,
                        &mut on_control,
                        &mut || progress(offset, expected_len),
                    )?;
                }
            }
        }
        let finish_deadline = std::time::Instant::now() + finish_timeout;
        while !peer_completed {
            if !progress(offset, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
            let remaining = finish_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                anyhow::bail!(
                    "timed out waiting for Xiaomi Channel file stream completion frame after {finish_timeout:?}"
                );
            }
            let packet = receive_encrypted_business_packet_with_cipher_while(
                self.session,
                &cipher,
                None,
                remaining,
                || progress(offset, expected_len),
            )?;
            peer_completed = parse_file_stream_success(&packet).is_ok();
            if !peer_completed {
                handle_inbound_control_packet(
                    self.session,
                    &cipher,
                    max_frag_len,
                    &packet,
                    &reject_frame,
                    &mut on_control,
                    &mut || progress(offset, expected_len),
                )?;
            }
        }
        let elapsed = started_at.elapsed();
        let elapsed_secs = elapsed.as_secs_f64().max(1e-6);
        let throughput_mb_s = (offset as f64 / (1024.0 * 1024.0)) / elapsed_secs;
        if let Some(stats) = self.session.bulk_stream_stats() {
            tracing::info!(
                bytes = offset,
                elapsed_ms = elapsed.as_millis() as u64,
                throughput_mb_s = format_args!("{throughput_mb_s:.2}"),
                sent_push = stats.sent_push_segments,
                retransmits = stats.retransmitted_segments,
                min_rtt_ms = format_args!("{:.1}", stats.min_rtt_us as f64 / 1_000.0),
                srtt_ms = format_args!("{:.1}", stats.srtt_us as f64 / 1_000.0),
                ack_gap_ms = format_args!("{:.1}", stats.ack_gap_us as f64 / 1_000.0),
                watermark = stats.watermark,
                peak_watermark = stats.peak_watermark,
                rmt_wnd = stats.remote_window,
                "Xiaomi Channel bulk file stream completed"
            );
        }
        Ok(offset)
    }

    pub fn receive_to_writer(
        &mut self,
        packet_id: u32,
        expected_len: usize,
        writer: &mut impl Write,
        progress: impl FnMut(usize, usize) -> bool,
    ) -> anyhow::Result<usize> {
        self.receive_to_writer_with_commit(packet_id, expected_len, writer, progress, |_| Ok(()))
    }

    /// 完整接收、刷新并再次检查取消后，将写入器交给业务提交一次。提交成功后才能发送流成功帧。
    /// 提交失败会尝试通知对端中止。提交后线路仍可能断开，此时调用方须保留已保存的文件。
    pub fn receive_to_writer_with_commit<W: Write>(
        &mut self,
        packet_id: u32,
        expected_len: usize,
        writer: W,
        mut progress: impl FnMut(usize, usize) -> bool,
        commit: impl FnOnce(W) -> anyhow::Result<()>,
    ) -> anyhow::Result<usize> {
        let admission = self.admission.as_ref();
        let idle_timeout = admission.map_or(BUSINESS_PACKET_TIMEOUT, |guard| {
            guard.idle_timeout.min(BUSINESS_PACKET_TIMEOUT)
        });
        let Some(coordinator) = self.rate_coordinator.clone() else {
            return receive_file_stream_to_writer_with_timeout(
                self.session,
                &self.key,
                packet_id,
                expected_len,
                writer,
                idle_timeout,
                |done, total| {
                    admission.is_none_or(StreamAdmission::is_open) && progress(done, total)
                },
                commit,
            );
        };
        // 入站严禁在写盘前 sleep（否则内核 UDP 缓冲溢出触发对端重传风暴），
        // 统一通过 KCP 协议层通告接收窗口（wnd）实施平滑反压。
        let result = receive_file_stream_with_window_backpressure(
            self.session,
            &self.key,
            packet_id,
            expected_len,
            writer,
            idle_timeout,
            &coordinator,
            |done, total| admission.is_none_or(StreamAdmission::is_open) && progress(done, total),
            commit,
        );
        self.session
            .update_receive_window(XIAOMI_KCP_RECEIVE_WINDOW);
        result
    }
}

/// 带 KCP 协议层通告接收窗口动态反压的流式接收实现，不在写盘路径上做任何 sleep。
#[allow(clippy::too_many_arguments)]
fn receive_file_stream_with_window_backpressure<W: Write>(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
    mut writer: W,
    idle_timeout: Duration,
    coordinator: &TransferRateCoordinator,
    mut on_progress: impl FnMut(usize, usize) -> bool,
    commit: impl FnOnce(W) -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let cipher = new_channel_cipher(key);
    let mut written_len = 0_usize;
    let mut empty_blocks = 0_u8;
    let terminal_state = wrap_file_stream_state(packet_id, 3, 0xffff);
    session.update_receive_window(coordinator.recommended_kcp_receive_window());
    loop {
        if !on_progress(written_len, expected_len) {
            return Err(ChannelStreamCancelled.into());
        }
        session.update_receive_window(coordinator.recommended_kcp_receive_window());
        let frame = receive_encrypted_business_packet_with_cipher_while(
            session,
            &cipher,
            None,
            idle_timeout,
            || on_progress(written_len, expected_len),
        )?;
        if frame == terminal_state {
            if written_len != expected_len {
                anyhow::bail!("Xiaomi Channel file stream completed before all bytes arrived");
            }
            break;
        }
        let block = parse_file_stream_data(&frame)?;
        if block.packet_id != packet_id {
            anyhow::bail!("Xiaomi Channel file stream packet id mismatch");
        }
        if block.data.is_empty() {
            if written_len == expected_len && block.offset == expected_len {
                break;
            }
            if written_len != 0 || (block.offset != 0 && block.offset != expected_len) {
                anyhow::bail!("invalid Xiaomi Channel empty file stream preamble");
            }
            empty_blocks = empty_blocks.saturating_add(1);
            if empty_blocks > 4 {
                anyhow::bail!("too many empty Xiaomi Channel file stream frames");
            }
            continue;
        }
        if block.offset != written_len {
            anyhow::bail!("Xiaomi Channel file stream offset mismatch");
        }
        let new_len = written_len
            .checked_add(block.data.len())
            .context("Xiaomi Channel received file length overflow")?;
        if new_len > expected_len || (new_len as u64) > MAX_STREAM_FILE_LEN {
            anyhow::bail!("Xiaomi Channel file stream exceeds advertised size");
        }
        writer
            .write_all(block.data)
            .context("write Xiaomi Channel file stream chunk")?;
        written_len = new_len;
        let _ = on_progress(written_len, expected_len);
    }
    let stored = writer.flush().context("刷新接收文件失败").and_then(|()| {
        if !on_progress(written_len, expected_len) {
            return Err(ChannelStreamCancelled.into());
        }
        commit(writer)
    });
    if let Err(error) = stored {
        let reject = wrap_file_stream_state(packet_id, 4, 0xffff);
        let _ = send_encrypted_packet_with_cipher(session, &cipher, &reject);
        let _ = session.wait_send_below_while(0, Duration::from_millis(500).min(idle_timeout), || true);
        return Err(error);
    }
    send_encrypted_packet_with_cipher(session, &cipher, &terminal_state)?;
    if !session.wait_send_below_while(
        0,
        CHANNEL_FILE_BLOCK_TIMEOUT.min(idle_timeout),
        || on_progress(written_len, expected_len),
    )? {
        return Err(ChannelStreamCancelled.into());
    }
    let _ = on_progress(written_len, expected_len);
    Ok(written_len)
}

#[allow(clippy::too_many_arguments)]
fn send_bulk_frame_with_control(
    session: &mut XiaomiKcpSession,
    frame: &[u8],
    cipher: &Aes256Gcm,
    max_fragment_plaintext_len: usize,
    timeout: Duration,
    reject_frame: &[u8],
    on_control: &mut impl FnMut(&[u8]) -> OutboundStreamControlAction,
    alive: &mut impl FnMut() -> bool,
) -> anyhow::Result<()> {
    let mut ignored_completed = false;
    for fragment in encode_encrypted_fragments_with_cipher(
        frame,
        cipher,
        max_fragment_plaintext_len,
    )? {
        loop {
            match session.wait_for_bulk_send_slot_or_inbound_while(timeout, &mut *alive)? {
                KcpSendWaitOutcome::Ready => break,
                KcpSendWaitOutcome::Cancelled => return Err(ChannelStreamCancelled.into()),
                KcpSendWaitOutcome::InboundPending => {
                    drain_pending_inbound_control(
                        session,
                        cipher,
                        max_fragment_plaintext_len,
                        Duration::from_millis(500).min(timeout),
                        reject_frame,
                        false,
                        &mut ignored_completed,
                        on_control,
                        alive,
                    )?;
                }
            }
        }
        session.send_message(&fragment)?;
    }
    if session.has_pending_messages() {
        drain_pending_inbound_control(
            session,
            cipher,
            max_fragment_plaintext_len,
            Duration::from_millis(500).min(timeout),
            reject_frame,
            false,
            &mut ignored_completed,
            on_control,
            alive,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn drain_pending_inbound_control(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    max_fragment_plaintext_len: usize,
    read_timeout: Duration,
    reject_frame: &[u8],
    accept_success: bool,
    peer_completed: &mut bool,
    on_control: &mut impl FnMut(&[u8]) -> OutboundStreamControlAction,
    alive: &mut impl FnMut() -> bool,
) -> anyhow::Result<()> {
    while session.has_pending_messages() {
        let packet = receive_encrypted_business_packet_with_cipher_while(
            session,
            cipher,
            None,
            read_timeout,
            &mut *alive,
        )?;
        if accept_success && parse_file_stream_success(&packet).is_ok() {
            *peer_completed = true;
            continue;
        }
        handle_inbound_control_packet(
            session,
            cipher,
            max_fragment_plaintext_len,
            &packet,
            reject_frame,
            on_control,
            alive,
        )?;
    }
    Ok(())
}

fn handle_inbound_control_packet(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    max_fragment_plaintext_len: usize,
    packet: &[u8],
    reject_frame: &[u8],
    on_control: &mut impl FnMut(&[u8]) -> OutboundStreamControlAction,
    alive: &mut impl FnMut() -> bool,
) -> anyhow::Result<()> {
    if packet == reject_frame {
        anyhow::bail!("peer aborted Xiaomi Channel file stream (state=4)");
    }
    match on_control(packet) {
        OutboundStreamControlAction::Ignore => {
            tracing::debug!(
                packet_len = packet.len(),
                "ignoring non-terminal inbound control frame during Xiaomi Channel file stream"
            );
            Ok(())
        }
        OutboundStreamControlAction::Reply(reply) => {
            for fragment in encode_encrypted_fragments_with_cipher(
                &reply,
                cipher,
                max_fragment_plaintext_len,
            )? {
                session.send_message(&fragment)?;
            }
            Ok(())
        }
        OutboundStreamControlAction::Abort { reply, reason } => {
            if let Some(reply) = reply {
                if let Ok(fragments) = encode_encrypted_fragments_with_cipher(
                    &reply,
                    cipher,
                    max_fragment_plaintext_len,
                ) {
                    for fragment in fragments {
                        let _ = session.send_message(&fragment);
                    }
                    let _ = session.wait_send_below_while(
                        0,
                        Duration::from_millis(300),
                        &mut *alive,
                    );
                }
            }
            anyhow::bail!("{reason}");
        }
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
    fn failed_receive_commit_returns_abort_instead_of_success() {
        let client = ChannelRpcClient::new();
        let mut server = ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data("fixture.stream", 1, 2),
        ).unwrap();
        let open = server.open_response().unwrap();
        let job = server.take_socket_job().unwrap();
        let worker = std::thread::spawn(move || {
            let mut connection = job.accept().unwrap();
            let mut receiver = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
            let error = receiver.receive_to_writer_with_commit(
                0, 3, Vec::new(), |_, _| true, |bytes| {
                    assert_eq!(bytes, b"abc");
                    anyhow::bail!("模拟保存失败")
                },
            ).unwrap_err();
            assert_eq!(error.to_string(), "模拟保存失败");
        });
        let mut connection = client.connect_socket("127.0.0.1".parse().unwrap(), &open).unwrap();
        let mut sender = EncryptedChannelStream::new(&mut connection.session, connection.transport_key);
        let error = sender.send_from_reader(
            &mut b"abc".as_slice(), 3, &wrap_file_stream_state(0, 2, 0xffff),
            Duration::from_secs(3), |_, _| true,
        ).unwrap_err();
        assert!(error.to_string().contains("state=4"), "{error:#}");
        worker.join().unwrap();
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

    #[test]
    fn send_from_reader_skips_interleaved_control_frame_before_completion() {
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
            // 模拟传输期间对端穿插下发一条普通业务控制包，随后再按正常流程收齐文件并回发 state=3。
            send_encrypted_packet(&mut connection.session, &key, b"fixture-interleaved-control")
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
        let payload = vec![0x3du8; 100_000];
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
    fn send_from_reader_fails_fast_on_stream_abort_state_4() {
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
            // 收到首个数据块后立即返回 state=4 流中止帧。
            let _ = receive_encrypted_business_packet(
                &mut connection.session,
                &key,
                Duration::from_secs(3),
            )
            .unwrap();
            send_encrypted_packet(
                &mut connection.session,
                &key,
                &wrap_file_stream_state(metadata.packet_id, 4, 0xffff),
            )
            .unwrap();
            connection
                .session
                .wait_send_drained(Duration::from_secs(2))
                .unwrap();
        });
        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let key = connection.transport_key;
        let payload = vec![0x7au8; 8_192];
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
        let start = std::time::Instant::now();
        let err = EncryptedChannelStream::new(&mut connection.session, key)
            .send_from_reader(
                &mut std::io::Cursor::new(&payload),
                payload.len(),
                &control,
                Duration::from_secs(10),
                |_, _| true,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("state=4"),
            "unexpected error on stream abort: {err}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "stream abort should fail fast instead of waiting for finish_timeout"
        );
        worker.join().unwrap();
    }

    #[test]
    fn close_reason_distinguishes_peer_closed_from_local_stop_and_revocation() {
        let fixture_socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let addr = fixture_socket.local_addr().unwrap();

        // 1. 对端主动断开写入 PeerClosed
        let routes = crate::netbus::session_registry::PluginRoutes::default();
        let route = routes.register("F1F2F3F4", "fixture.stream");
        let sender = route.sender();
        let mut session = XiaomiKcpSession::connect(addr).unwrap();
        let stop = StopToken::default();
        let stream = EncryptedChannelStream::new(&mut session, [0x21; 32]).with_admission(
            stop.clone(),
            sender.clone(),
            Arc::new(AtomicBool::new(true)),
            Duration::from_secs(2),
        );
        assert_eq!(stream.close_reason(), None);
        sender.close_with_reason(CloseReason::PeerClosed);
        assert_eq!(stream.close_reason(), Some(CloseReason::PeerClosed));

        // 2. 本地 StopToken 触发时始终优先归类为 GenerationStopped（不可误判为 PeerClosed）
        stop.request_stop();
        assert_eq!(stream.close_reason(), Some(CloseReason::GenerationStopped));

        // 3. 本地主动关闭归类为 LocalClosed，被替换归类为 Replaced
        let route2 = routes.register("F1F2F3F4", "fixture.stream");
        let sender2 = route2.sender();
        let mut session2 = XiaomiKcpSession::connect(addr).unwrap();
        let stream2 = EncryptedChannelStream::new(&mut session2, [0x22; 32]).with_admission(
            StopToken::default(),
            sender2.clone(),
            Arc::new(AtomicBool::new(true)),
            Duration::from_secs(2),
        );
        sender2.close();
        assert_eq!(stream2.close_reason(), Some(CloseReason::LocalClosed));

        let route3 = routes.register("F1F2F3F4", "fixture.stream");
        let sender3 = route3.sender();
        let mut session3 = XiaomiKcpSession::connect(addr).unwrap();
        let stream3 = EncryptedChannelStream::new(&mut session3, [0x23; 32]).with_admission(
            StopToken::default(),
            sender3,
            Arc::new(AtomicBool::new(true)),
            Duration::from_secs(2),
        );
        let _replacement = routes.register("F1F2F3F4", "fixture.stream");
        assert_eq!(stream3.close_reason(), Some(CloseReason::Replaced));
    }

    #[test]
    fn send_from_reader_aborts_immediately_on_mid_stream_control_abort() {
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
            // 收到第一个数据块后立即模拟手机发来业务取消控制帧，并等待发送端的取消应答。
            let _ = receive_encrypted_business_packet(
                &mut connection.session,
                &key,
                Duration::from_secs(3),
            )
            .unwrap();
            send_encrypted_packet(&mut connection.session, &key, b"fixture-peer-cancel").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut saw_cancel_ack = false;
            while std::time::Instant::now() < deadline {
                match receive_encrypted_business_packet(
                    &mut connection.session,
                    &key,
                    Duration::from_millis(200),
                ) {
                    Ok(pkt) if pkt == b"fixture-cancel-ack" => {
                        saw_cancel_ack = true;
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            saw_cancel_ack
        });

        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let key = connection.transport_key;
        let payload = vec![0x5au8; 2 * 1024 * 1024];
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
        let start = std::time::Instant::now();
        let err = EncryptedChannelStream::new(&mut connection.session, key)
            .send_from_reader_with_hooks(
                &mut std::io::Cursor::new(&payload),
                payload.len(),
                &control,
                Duration::from_secs(10),
                |_, _| true,
                |pkt| {
                    if pkt == b"fixture-peer-cancel" {
                        OutboundStreamControlAction::Abort {
                            reply: Some(b"fixture-cancel-ack".to_vec()),
                            reason: "peer cancelled mid-stream".into(),
                        }
                    } else {
                        OutboundStreamControlAction::Ignore
                    }
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("peer cancelled mid-stream"));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(worker.join().unwrap(), "peer must receive cancel ack reply");
    }

    #[test]
    fn send_from_reader_sends_state_4_and_aborts_when_before_commit_fails() {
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
            // 收到数据块后，紧接着收到的终态帧必须是 state=4 而非 state=3。
            let _data = receive_encrypted_business_packet(
                &mut connection.session,
                &key,
                Duration::from_secs(3),
            )
            .unwrap();
            receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3))
                .unwrap()
        });

        let mut connection = client
            .connect_socket("127.0.0.1".parse().unwrap(), &open)
            .unwrap();
        let key = connection.transport_key;
        let payload = vec![0x11u8; 4_096];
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
        let err = EncryptedChannelStream::new(&mut connection.session, key)
            .send_from_reader_with_hooks(
                &mut std::io::Cursor::new(&payload),
                payload.len(),
                &control,
                Duration::from_secs(3),
                |_, _| true,
                |_| OutboundStreamControlAction::Ignore,
                |_| anyhow::bail!("sha256 mismatch before commit"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch before commit"));
        assert_eq!(worker.join().unwrap(), wrap_file_stream_state(0, 4, 0xffff));
    }
}
