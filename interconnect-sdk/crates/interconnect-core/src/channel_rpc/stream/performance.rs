//! 文件流结束或中断时结算一次。线路计数取本文件增量，调度、进度和等待与轮询样本共用同一份统计。

use crate::{
    errors::{SdkError, SdkErrorCode},
    wire::kcp::{StreamDirection, XiaomiKcpSession, XiaomiKcpTransportStats},
};
use std::time::{Duration, Instant};

pub(super) struct FileStreamStats {
    started: Instant,
    initial: XiaomiKcpTransportStats,
    expected_bytes: usize,
}

impl FileStreamStats {
    pub(super) fn start(
        session: &mut XiaomiKcpSession,
        expected_bytes: usize,
        direction: StreamDirection,
    ) -> Self {
        session.start_stream_metrics(direction);
        Self {
            started: Instant::now(),
            initial: session.transport_stats(),
            expected_bytes,
        }
    }

    pub(super) fn sent(self, session: &mut XiaomiKcpSession, result: &anyhow::Result<usize>) {
        let elapsed = self.started.elapsed();
        let stats = session.finish_stream_metrics();
        let bulk = session.bulk_stream_stats().expect("发送文件已启用批量调度");
        let wire = session.transport_stats();
        tracing::info!(
            code = result_code(result),
            kcp_session_id = session.log_id,
            kcp_file_id = stats.file_id,
            bytes = stats.bytes,
            expected_bytes = self.expected_bytes,
            elapsed_ms = elapsed.as_millis() as u64,
            throughput_mb_s = throughput_mib_s(stats.bytes, elapsed),
            quota_pct = stats.quota_pct,
            min_quota_pct = stats.min_quota_pct,
            token_wait_ms = stats.token_wait.as_secs_f64() * 1_000.0,
            slot_wait_ms = stats.slot_wait.as_secs_f64() * 1_000.0,
            pacing_wait_ms = stats.pacing_wait.as_secs_f64() * 1_000.0,
            sent_udp_bytes = wire.sent_udp_bytes.saturating_sub(self.initial.sent_udp_bytes),
            received_udp_bytes = wire.received_udp_bytes.saturating_sub(self.initial.received_udp_bytes),
            sent_datagrams = wire.sent_datagrams.saturating_sub(self.initial.sent_datagrams),
            received_datagrams = wire.received_datagrams.saturating_sub(self.initial.received_datagrams),
            send_errors = wire.send_errors.saturating_sub(self.initial.send_errors),
            pending_send_segments = wire.pending_send_segments,
            sent_push = bulk.sent_push_segments,
            retransmits = bulk.retransmitted_segments,
            min_rtt_ms = bulk.min_rtt_us as f64 / 1_000.0,
            srtt_ms = bulk.srtt_us as f64 / 1_000.0,
            ack_gap_ms = bulk.ack_gap_us as f64 / 1_000.0,
            watermark = bulk.watermark,
            effective_watermark = bulk.effective_watermark,
            window_shrinks = bulk.window_shrinks(),
            burst_loss_shrinks = bulk.burst_loss_shrinks,
            loss_shrinks = bulk.loss_shrinks,
            queue_shrinks = bulk.queue_shrinks,
            peak_watermark = bulk.peak_watermark,
            rmt_wnd = bulk.remote_window,
            "KCP 文件流发送结束"
        );
    }

    pub(super) fn received(self, session: &mut XiaomiKcpSession, result: &anyhow::Result<usize>) {
        let elapsed = self.started.elapsed();
        let stats = session.finish_stream_metrics();
        let wire = session.transport_stats();
        // 同一会话此前可能发过文件，不能把上次发送控制器的 RTT 和重传归给入站流。
        tracing::info!(
            code = result_code(result),
            kcp_session_id = session.log_id,
            kcp_file_id = stats.file_id,
            bytes = stats.bytes,
            expected_bytes = self.expected_bytes,
            elapsed_ms = elapsed.as_millis() as u64,
            throughput_mb_s = throughput_mib_s(stats.bytes, elapsed),
            quota_pct = stats.quota_pct,
            min_quota_pct = stats.min_quota_pct,
            sent_udp_bytes = wire.sent_udp_bytes.saturating_sub(self.initial.sent_udp_bytes),
            received_udp_bytes = wire.received_udp_bytes.saturating_sub(self.initial.received_udp_bytes),
            sent_datagrams = wire.sent_datagrams.saturating_sub(self.initial.sent_datagrams),
            received_datagrams = wire.received_datagrams.saturating_sub(self.initial.received_datagrams),
            send_errors = wire.send_errors.saturating_sub(self.initial.send_errors),
            pending_send_segments = wire.pending_send_segments,
            sent_ack = wire.sent_ack_segments.saturating_sub(self.initial.sent_ack_segments),
            rcv_wnd = session.receive_window(),
            "KCP 文件流接收结束"
        );
    }
}

fn throughput_mib_s(bytes: usize, elapsed: Duration) -> f64 {
    bytes as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64().max(1e-6)
}

fn result_code(result: &anyhow::Result<usize>) -> Option<&'static str> {
    let error = result.as_ref().err()?;
    let code = SdkError::classify(error).unwrap_or_else(|| {
        if super::is_kcp_timeout(error) {
            SdkErrorCode::Timeout
        } else {
            SdkErrorCode::Internal
        }
    });
    Some(code.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throughput_uses_payload_mib_and_preserves_submillisecond_samples() {
        assert_eq!(throughput_mib_s(3 * 1024 * 1024, Duration::from_secs(2)), 1.5);
        assert_eq!(throughput_mib_s(1024, Duration::from_micros(500)), 1.953125);
        assert!(throughput_mib_s(1, Duration::ZERO).is_finite());
        assert_eq!(throughput_mib_s(0, Duration::ZERO), 0.0);
    }
}
