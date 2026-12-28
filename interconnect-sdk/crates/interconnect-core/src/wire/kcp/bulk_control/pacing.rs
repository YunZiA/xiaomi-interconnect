//! 按确认的段数和实际耗时估算可持续交付速率，供发送节拍和窗口共同使用。

use super::{BulkStreamController, MAX_CHUNK_PACING_US, MIN_CHUNK_PACING_US};

#[derive(Clone, Default)]
pub(super) struct DeliveryRate {
    /// 上个交付窗口的确认段数与耗时（微秒），首次采样和严重丢包后为空。
    previous: Option<(u64, u64)>,
    /// 段/秒，尚无完整交付样本时为零。
    pub(super) segments_per_sec: u64,
}

impl DeliveryRate {
    pub(super) fn observe(&mut self, delivered: u64, elapsed_us: u64, probing: bool) {
        // 低延迟慢启动时跟随最新交付量。稳态合并相邻窗口，避免把 ACK 滞留后的
        // 集中确认当成持续带宽。旧高点每窗衰减，给恢复后的链路留出探测空间。
        let (prior, duration) = self
            .previous
            .replace((delivered, elapsed_us))
            .unwrap_or_default();
        let rate = if probing {
            delivered * 1_000_000 / elapsed_us
        } else {
            (delivered + prior) * 1_000_000 / (elapsed_us + duration)
        };
        self.segments_per_sec = rate.max(self.segments_per_sec * 15 / 16);
    }

    /// 严重丢包后不再沿用旧带宽高点，也不让一次压缩到达的 ACK 抬高恢复起点。
    pub(super) fn back_off(&mut self) {
        if let Some((delivered, elapsed)) = self.previous.take() {
            self.segments_per_sec = self.segments_per_sec.min(delivered * 1_000_000 / elapsed);
        }
    }
}

impl BulkStreamController {
    /// 退让形成的在途变化需要至少一个往返才能观测到，此间只允许继续收缩。
    pub(super) fn recovering_from_loss(&self, now_us: u64) -> bool {
        self.last_loss_backoff_us
            .is_some_and(|last| now_us.saturating_sub(last) < self.srtt_us.max(15_000))
    }

    pub(super) fn chunk_interval_us(&self, now_us: u64, segments: usize) -> u64 {
        let bw = self.delivery_rate.segments_per_sec;
        if bw == 0 || (self.in_slow_start && self.ack_gap_us < 2_000) {
            return MIN_CHUNK_PACING_US;
        }
        // 以交付速率的百分比控制分块间隔。退让期按实测速率发送，排队时减小探测余量。
        let gain = if self.recovering_from_loss(now_us) {
            100
        } else if self.probing_bandwidth(self.min_rtt_us()) {
            285
        } else if self.in_slow_start {
            220
        } else if self.srtt_us > self.min_rtt_us() * 2 {
            120
        } else {
            160
        };
        let interval = segments as u64 * 100_000_000 / (bw * gain);
        interval.clamp(MIN_CHUNK_PACING_US, MAX_CHUNK_PACING_US)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{BulkStreamController, BULK_CHUNK_SEGMENTS, BULK_STREAM_MIN_RTO_MS};

    #[test]
    fn compressed_ack_batch_does_not_release_the_next_chunk_at_peak_rate() {
        let mut ctrl = BulkStreamController::new(0, 0);
        ctrl.in_slow_start = false;
        // 首批确认滞留，随后一批集中到达。两批合计 16 毫秒交付四个分块。
        ctrl.delivery_rate.observe(48, 12_000, false);
        ctrl.delivery_rate.observe(144, 4_000, false);
        ctrl.on_segments_queued(16_000, BULK_CHUNK_SEGMENTS, 48, 48);
        assert!(!ctrl.can_send(17_200, 8, 4096));
        assert!(ctrl.can_send(20_000, 8, 4096));
    }

    #[test]
    fn burst_crossing_observation_boundary_blocks_immediate_regrowth() {
        let mut ctrl = BulkStreamController::new(0, 600);
        ctrl.watermark = 500;
        ctrl.record_ack_rtt_sample(7_000);
        ctrl.on_poll(1_000, 599, 600, 4096);
        ctrl.on_poll(11_000, 599, 612, 4096);
        let reduced = ctrl.watermark;
        assert!(reduced < 500);
        assert_eq!(ctrl.stats(612, 4096).burst_loss_shrinks, 1);
        ctrl.record_ack_rtt_sample(7_000);
        ctrl.on_poll(12_000, 200, 612, 4096);
        assert_eq!(ctrl.watermark, reduced);
        ctrl.record_ack_rtt_sample(7_000);
        ctrl.on_poll(28_000, 20, 612, 4096);
        assert!(ctrl.watermark > reduced);
        assert!(ctrl.watermark <= reduced + BULK_CHUNK_SEGMENTS);
    }

    #[test]
    fn isolated_retransmit_temporarily_restores_short_timeout_even_with_deep_queue() {
        let mut ctrl = BulkStreamController::new(0, 512);
        let deep = 4 * BULK_CHUNK_SEGMENTS;
        assert_eq!(ctrl.min_rto_ms(1_000, deep - 1), BULK_STREAM_MIN_RTO_MS);
        let extended = ctrl.min_rto_ms(1_000, deep);
        assert!(extended > BULK_STREAM_MIN_RTO_MS);
        ctrl.on_poll(2_000, deep, 513, 4096);
        assert_eq!(ctrl.min_rto_ms(61_999, deep), BULK_STREAM_MIN_RTO_MS);
        assert_eq!(ctrl.min_rto_ms(62_000, deep), extended);
    }
}
