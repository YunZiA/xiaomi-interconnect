//! 文件流独占会话期间，复用 KCP 轮询的单调时钟采样。即使没有新数据或 ACK，也能观察到停顿。

use super::XiaomiKcpSession;
use std::time::Duration;

const SAMPLE_INTERVAL_US: u64 = 1_000_000;

/// 随机数只用于本地日志，限制到 JSON 读者能精确表示的整数范围，不使用线路标识。
pub(super) fn log_id() -> u64 {
    rand::random::<u64>() >> 11
}

#[derive(Clone, Copy)]
pub(crate) enum StreamDirection {
    Send,
    Receive,
}

/// 所有计数随单次文件流重置，与共享的速率协调器及连接累计值分离。
pub(crate) struct StreamMetrics {
    pub(crate) file_id: u64,
    direction: StreamDirection,
    started_us: u64,
    last_sample_us: u64,
    last_sample_bytes: usize,
    /// 完整入队或写入的正文进度，不代表对端确认或本地提交。
    pub(crate) bytes: usize,
    /// 最近一次及最低实际配额百分比。未应用过配额时不填，不能视为配额为零。
    pub(crate) quota_pct: Option<u8>,
    pub(crate) min_quota_pct: Option<u8>,
    pub(crate) token_wait: Duration,
    pub(crate) slot_wait: Duration,
    /// 发送槽等待中仅由分块平滑节拍触发的部分，不能另加到总等待中。
    pub(crate) pacing_wait: Duration,
}

impl StreamMetrics {
    fn new(direction: StreamDirection, now_us: u64) -> Self {
        Self {
            file_id: log_id(),
            direction,
            started_us: now_us,
            last_sample_us: now_us,
            last_sample_bytes: 0,
            bytes: 0,
            quota_pct: None,
            min_quota_pct: None,
            token_wait: Duration::ZERO,
            slot_wait: Duration::ZERO,
            pacing_wait: Duration::ZERO,
        }
    }

    /// 延迟轮询时按实际间隔结算一次，不补发虚假的等长样本。
    fn sample(&mut self, now_us: u64) -> Option<(u64, usize)> {
        let interval_us = now_us.saturating_sub(self.last_sample_us);
        if interval_us < SAMPLE_INTERVAL_US {
            return None;
        }
        let delta = self.bytes - self.last_sample_bytes;
        self.last_sample_us = now_us;
        self.last_sample_bytes = self.bytes;
        Some((interval_us, delta))
    }
}

impl XiaomiKcpSession {
    pub(crate) fn start_stream_metrics(&mut self, direction: StreamDirection) {
        self.stream_metrics = Some(StreamMetrics::new(direction, self.now_us()));
    }

    pub(crate) fn finish_stream_metrics(&mut self) -> StreamMetrics {
        self.stream_metrics.take().expect("文件流已开始统计")
    }

    pub(crate) fn stream_file_id(&self) -> Option<u64> {
        self.stream_metrics.as_ref().map(|stats| stats.file_id)
    }

    pub(crate) fn record_stream_progress(&mut self, bytes: usize) {
        if let Some(stats) = &mut self.stream_metrics {
            stats.bytes = bytes;
        }
    }

    pub(crate) fn record_stream_quota(&mut self, quota: u8) {
        if let Some(stats) = &mut self.stream_metrics {
            stats.quota_pct = Some(quota);
            stats.min_quota_pct = Some(stats.min_quota_pct.unwrap_or(quota).min(quota));
        }
    }

    pub(crate) fn record_token_wait(&mut self, elapsed: Duration) {
        if let Some(stats) = &mut self.stream_metrics {
            stats.token_wait += elapsed;
        }
    }

    pub(super) fn sample_stream(&mut self, now_us: u64) {
        let Some(stats) = &mut self.stream_metrics else { return };
        let Some((interval_us, delta)) = stats.sample(now_us) else { return };
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let age_ms = (now_us - stats.started_us) / 1_000;
        let rate = delta as f64 * 1_000_000.0 / interval_us as f64 / (1024.0 * 1024.0);
        match stats.direction {
            StreamDirection::Send => {
                let ctrl = self.bulk_controller.as_ref().expect("发送文件已启用批量调度");
                let sent = self.transport_counters.sent_push_segments.load(std::sync::atomic::Ordering::Relaxed);
                let bulk = ctrl.stats(sent, self.kcp.rmt_wnd());
                tracing::debug!(
                    kcp_session_id = self.log_id,
                    kcp_file_id = stats.file_id,
                    stream_elapsed_ms = age_ms,
                    sample_ms = interval_us / 1_000,
                    sample_bytes = delta,
                    bytes = stats.bytes,
                    throughput_mb_s = rate,
                    quota_pct = stats.quota_pct,
                    token_wait_ms = stats.token_wait.as_secs_f64() * 1_000.0,
                    slot_wait_ms = stats.slot_wait.as_secs_f64() * 1_000.0,
                    pacing_wait_ms = stats.pacing_wait.as_secs_f64() * 1_000.0,
                    pending_send_segments = self.kcp.wait_snd(),
                    sent_push = bulk.sent_push_segments,
                    retransmits = bulk.retransmitted_segments,
                    srtt_ms = bulk.srtt_us as f64 / 1_000.0,
                    min_rtt_ms = bulk.min_rtt_us as f64 / 1_000.0,
                    ack_gap_ms = bulk.ack_gap_us as f64 / 1_000.0,
                    watermark = bulk.watermark,
                    effective_watermark = bulk.effective_watermark,
                    rmt_wnd = bulk.remote_window,
                    window_shrinks = bulk.window_shrinks(),
                    burst_loss_shrinks = bulk.burst_loss_shrinks,
                    loss_shrinks = bulk.loss_shrinks,
                    queue_shrinks = bulk.queue_shrinks,
                    "KCP 文件流发送采样"
                );
            }
            StreamDirection::Receive => {
                tracing::debug!(
                    kcp_session_id = self.log_id,
                    kcp_file_id = stats.file_id,
                    stream_elapsed_ms = age_ms,
                    sample_ms = interval_us / 1_000,
                    sample_bytes = delta,
                    bytes = stats.bytes,
                    throughput_mb_s = rate,
                    quota_pct = stats.quota_pct,
                    rcv_wnd = self.receive_window,
                    pending_send_segments = self.kcp.wait_snd(),
                    "KCP 文件流接收采样"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_track_progress_then_stall_and_skip_missed_intervals() {
        let mut stream = StreamMetrics::new(StreamDirection::Receive, 23);
        stream.bytes = 1_048_576;
        assert_eq!(stream.sample(1_000_022), None);
        assert_eq!(stream.sample(1_000_023), Some((1_000_000, 1_048_576)));
        assert_eq!(stream.sample(2_000_023), Some((1_000_000, 0)));
        stream.bytes += 512;
        assert_eq!(stream.sample(5_500_023), Some((3_500_000, 512)));
        assert_eq!(stream.sample(5_500_024), None);
    }
}
