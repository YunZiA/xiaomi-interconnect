//! 发送单个文件流时，发送槽、提交和 ACK 等待共用同一份对端确认状态。

use super::*;
use crate::wire::kcp::KcpSendWaitOutcome;
use std::time::Instant;

#[derive(PartialEq, Eq)]
enum Confirmation {
    SendingData,
    /// 所有数据分片已入队，允许对端在本地提交之前确认收齐。
    Pending,
    /// 只表示收到流确认，本地提交、KCP 排空和上层业务确认仍须分别完成。
    Received,
}

pub(super) struct FileSender<'a, F> {
    session: &'a mut XiaomiKcpSession,
    cipher: Aes256Gcm,
    max_frag_len: usize,
    block_timeout: Duration,
    reject_frame: Vec<u8>,
    confirmation: Confirmation,
    on_control: F,
}

impl<'a, F: FnMut(&[u8]) -> OutboundStreamControlAction> FileSender<'a, F> {
    pub(super) fn new(
        session: &'a mut XiaomiKcpSession,
        key: &[u8; 32],
        max_frag_len: usize,
        block_timeout: Duration,
        on_control: F,
    ) -> Self {
        Self {
            session,
            cipher: new_channel_cipher(key),
            max_frag_len,
            block_timeout,
            reject_frame: wrap_file_stream_state(0, 4, 0xffff),
            confirmation: Confirmation::SendingData,
            on_control,
        }
    }

    pub(super) fn send<R: Read>(
        mut self,
        reader: &mut R,
        expected_len: usize,
        finish_timeout: Duration,
        coordinator: Option<&TransferRateCoordinator>,
        mut progress: impl FnMut(usize, usize) -> bool,
        before_commit: impl FnOnce(&mut R) -> anyhow::Result<()>,
    ) -> anyhow::Result<usize> {
        // 单个文件数据帧额外携带 66 字节 TLV 头；当对端协商 MTU 极小时缩小读块，
        // 确保每帧分片数不超过 MAX_CHANNEL_FRAGMENT_COUNT。
        let max_frame_for_mtu = self
            .max_frag_len
            .saturating_mul(MAX_CHANNEL_FRAGMENT_COUNT)
            .saturating_sub(66)
            .max(1);
        let chunk_len = CHANNEL_FILE_DATA_CHUNK_LEN.min(max_frame_for_mtu);
        let mut buf = vec![0u8; chunk_len];
        let mut offset = 0usize;
        loop {
            if !progress(offset, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
            self.drain_pending(&mut || progress(offset, expected_len))?;
            let count = read_full_chunk(reader, &mut buf).context("read Channel outbound stream")?;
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
            if let Some(coordinator) = coordinator {
                let (delay, quota) = coordinator.acquire_outbound_budget_with_quota(frame.len());
                self.session.record_stream_quota(quota);
                if !delay.is_zero() {
                    let wait_deadline = Instant::now() + delay;
                    loop {
                        if !progress(offset, expected_len) {
                            return Err(ChannelStreamCancelled.into());
                        }
                        let remaining = wait_deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        self.pump_keepalive();
                        self.drain_pending(&mut || progress(offset, expected_len))?;
                        // 保活和控制帧处理不属于令牌桶阻塞，取消时也只结算已完成的等待。
                        let blocked = Instant::now();
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                        self.session.record_token_wait(blocked.elapsed());
                    }
                }
            }
            self.send_data(&frame, next, next == expected_len, &mut || {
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
        if let Err(err) = before_commit(reader) {
            self.abort(&mut || progress(offset, expected_len));
            return Err(err);
        }
        self.finish(finish_timeout, &mut || progress(offset, expected_len))?;
        Ok(offset)
    }

    fn send_data(
        &mut self,
        frame: &[u8],
        next: usize,
        last: bool,
        alive: &mut impl FnMut() -> bool,
    ) -> anyhow::Result<()> {
        self.send_frame(frame, alive)?;
        self.session.record_stream_progress(next);
        // send_message 在入队前读取已到达的报文。最后一片入队时暂存的消息仍早于该片，
        // 不能让其中的 state=3 确认尚未发完的数据。
        self.drain_pending(alive)?;
        if last {
            self.confirmation = Confirmation::Pending;
        }
        Ok(())
    }

    /// 提交前校验失败时尽力通知对端中止，保留原始校验错误。
    fn abort(self, alive: &mut impl FnMut() -> bool) {
        send_abort_reply(
            self.session,
            &self.cipher,
            self.max_frag_len,
            &self.reject_frame,
            alive,
        );
    }

    fn finish(
        mut self,
        finish_timeout: Duration,
        alive: &mut impl FnMut() -> bool,
    ) -> anyhow::Result<()> {
        // 即使对端已经回过 state=3，本地也必须发出提交帧，并处理排空期间的取消或拒收。
        self.send_frame(&wrap_file_stream_state(0, 3, 0xffff), alive)?;
        self.drain_pending(alive)?;
        if self.confirmation == Confirmation::Received {
            tracing::debug!(kcp_file_id = self.session.stream_file_id(), "文件流提交期间已收到对端确认，无需重复等待 state=3");
        }
        loop {
            match self.session.wait_send_below_or_inbound_while(
                0,
                self.block_timeout,
                &mut *alive,
            )? {
                KcpSendWaitOutcome::Ready => break,
                KcpSendWaitOutcome::Cancelled => return Err(ChannelStreamCancelled.into()),
                KcpSendWaitOutcome::InboundPending => self.drain_pending(alive)?,
            }
        }
        let deadline = Instant::now() + finish_timeout;
        while self.confirmation != Confirmation::Received {
            if !alive() {
                return Err(ChannelStreamCancelled.into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                anyhow::bail!(
                    "timed out waiting for Xiaomi Channel file stream completion frame after {finish_timeout:?}"
                );
            }
            self.receive_control(remaining, alive).inspect_err(|err| {
                if is_kcp_timeout(err) {
                    tracing::debug!(kcp_file_id = self.session.stream_file_id(), "文件流提交已获 KCP 确认，等待对端流确认 state=3 超时");
                }
            })?;
        }
        Ok(())
    }

    fn send_frame(&mut self, frame: &[u8], alive: &mut impl FnMut() -> bool) -> anyhow::Result<()> {
        for fragment in
            encode_encrypted_fragments_with_cipher(frame, &self.cipher, self.max_frag_len)?
        {
            loop {
                match self
                    .session
                    .wait_for_bulk_send_slot_or_inbound_while(self.block_timeout, &mut *alive)?
                {
                    KcpSendWaitOutcome::Ready => break,
                    KcpSendWaitOutcome::Cancelled => return Err(ChannelStreamCancelled.into()),
                    KcpSendWaitOutcome::InboundPending => self.drain_pending(alive)?,
                }
            }
            self.session.send_message(&fragment)?;
        }
        Ok(())
    }

    fn pump_keepalive(&mut self) {
        let _ = self.session.pump_keepalive();
    }

    fn drain_pending(&mut self, alive: &mut impl FnMut() -> bool) -> anyhow::Result<()> {
        let timeout = Duration::from_millis(500).min(self.block_timeout);
        while self.session.has_pending_messages() {
            self.receive_control(timeout, alive)?;
        }
        Ok(())
    }

    fn receive_control(
        &mut self,
        timeout: Duration,
        alive: &mut impl FnMut() -> bool,
    ) -> anyhow::Result<()> {
        let packet = receive_encrypted_business_packet_with_cipher_while(
            self.session,
            &self.cipher,
            None,
            timeout,
            &mut *alive,
        )?;
        if packet == self.reject_frame {
            tracing::debug!(kcp_file_id = self.session.stream_file_id(), "对端中止文件流 state=4");
            anyhow::bail!("peer aborted Xiaomi Channel file stream (state=4)");
        }
        if parse_file_stream_success(&packet).is_ok() {
            if self.confirmation == Confirmation::SendingData {
                tracing::debug!(kcp_file_id = self.session.stream_file_id(), "文件数据尚未全部入队，忽略过早的流确认 state=3");
            } else {
                self.confirmation = Confirmation::Received;
            }
            return Ok(());
        }
        match (self.on_control)(&packet) {
            OutboundStreamControlAction::Ignore => {
                tracing::debug!(
                    kcp_file_id = self.session.stream_file_id(),
                    packet_len = packet.len(),
                    "ignoring non-terminal inbound control frame during Xiaomi Channel file stream"
                );
                Ok(())
            }
            OutboundStreamControlAction::Reply(reply) => send_encrypted_packet_with_cipher_and_mtu(
                self.session,
                &self.cipher,
                &reply,
                self.max_frag_len,
            ),
            OutboundStreamControlAction::Abort { reply, reason } => {
                if let Some(reply) = reply {
                    send_abort_reply(self.session, &self.cipher, self.max_frag_len, &reply, alive);
                }
                anyhow::bail!("{reason}");
            }
        }
    }
}

fn send_abort_reply(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    max_frag_len: usize,
    reply: &[u8],
    alive: &mut impl FnMut() -> bool,
) {
    if let Ok(fragments) = encode_encrypted_fragments_with_cipher(reply, cipher, max_frag_len) {
        for fragment in fragments {
            let _ = session.send_message(&fragment);
        }
        let _ = session.wait_send_below_while(0, Duration::from_millis(300), alive);
    }
}
