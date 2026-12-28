//! 批量 ACK 可能同时抬高 RTT 和瞬时交付速率。按交付窗口调整水位，避免每次唤醒都对同一批数据退让。

use super::{
    BulkStreamController, BULK_CHUNK_SEGMENTS, MAX_BULK_STREAM_WATERMARK,
    XIAOMI_KCP_STREAM_HIGH_WATERMARK,
};

impl BulkStreamController {
    /// 仅用于无丢包时的排队判断。按半个 ACK 周期估计批处理等待，最多抵扣半个基线 RTT 和 3 毫秒。
    /// ACK 间隔也可能来自链路积压，不能全部扣除。重传判定和对外诊断始终使用原始 RTT。
    pub(super) fn queue_rtt_us(&self, min_rtt_us: u64) -> u64 {
        let allowance = (self.ack_gap_us / 2).min(min_rtt_us / 2).min(3_000);
        self.srtt_us.saturating_sub(allowance).max(min_rtt_us)
    }

    /// 以段为单位估算带宽时延积。过长的 ACK 间隔可能源自停顿，不宜按同等比例扩窗。
    pub(super) fn pipe_segments(&self, min_rtt: u64) -> usize {
        let pipe_us = min_rtt + self.ack_gap_us.min(min_rtt * 2);
        (self.delivery_rate.segments_per_sec * pipe_us / 1_000_000) as usize
    }

    pub(super) fn probing_bandwidth(&self, min_rtt: u64) -> bool {
        self.in_slow_start && self.srtt_us <= min_rtt * 5 / 4
    }

    pub(super) fn growth_target(&self, min_rtt: u64, bdp: usize) -> usize {
        if self.probing_bandwidth(min_rtt) {
            bdp * 2
        } else {
            bdp * 3 / 2
        }
    }

    pub(super) fn update_watermark(
        &mut self,
        now_us: u64,
        min_rtt: u64,
        current_pending: usize,
        raw_queue: bool,
        queue_inflated: bool,
    ) {
        let bdp = self.pipe_segments(min_rtt);
        // `can_send` 允许在水位之上再入队一块，不额外叠加 48 段，保护小接收缓冲。
        // 只有原始 RTT 也健康时才扩大在途余量，避免把 ACK 批处理补偿当作额外带宽。
        let target = if raw_queue {
            self.in_slow_start = false;
            bdp
        } else {
            self.growth_target(min_rtt, bdp)
        }
        .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK);

        if raw_queue {
            // 上次收缩的结果要等一个往返才能观察到。若排队已超过两个基线 RTT，沿用逐窗退让。
            let severe = self.srtt_us > min_rtt * 3;
            if !severe
                && self.last_queue_shrink_us.is_some_and(|last| {
                    now_us.saturating_sub(last) < self.srtt_us.max(15_000)
                })
            {
                return;
            }
            if queue_inflated && target < self.watermark {
                self.watermark = (self.watermark * 3 + target) / 4;
                self.last_queue_shrink_us = Some(now_us);
                self.queue_shrinks += 1;
                return;
            }
        }
        if self.recovering_from_loss(now_us) {
            return;
        }
        if target > self.watermark {
            let step = if self.in_slow_start {
                192
            } else {
                BULK_CHUNK_SEGMENTS
            };
            self.watermark = (self.watermark + step).min(target);
        } else if target == self.watermark
            && !raw_queue
            && bdp >= BULK_CHUNK_SEGMENTS
            && current_pending >= (self.watermark * 3) / 4
        {
            let probe = if self.in_slow_start { 64 } else { 32 };
            self.watermark = (self.watermark + probe).min(MAX_BULK_STREAM_WATERMARK);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::p2p::TransferRateCoordinator;
    use std::sync::Arc;

    #[test]
    fn batched_acks_recover_quota_once_per_delivery_window_and_keep_raw_rtt() {
        let coord = Arc::new(TransferRateCoordinator::default());
        coord.notify_primary_quality_degraded(15);
        let mut ctrl = BulkStreamController::new(0, 640);
        ctrl.watermark = 320;
        ctrl.set_rate_coordinator(Some(coord.clone()));
        ctrl.record_ack_rtt_sample(5_000);
        ctrl.on_poll(1_000, 624, 640, 4096);

        // 一批确认分两次到达，不应因轮询次数翻倍而加速恢复。
        ctrl.record_ack_rtt_sample(12_000);
        ctrl.on_poll(2_000, 600, 640, 4096);
        assert_eq!(coord.current_quota_pct(), 15);
        ctrl.record_ack_rtt_sample(12_000);
        ctrl.on_poll(7_000, 576, 640, 4096);
        assert_eq!(coord.current_quota_pct(), 20);

        for i in 1..=9 {
            ctrl.record_ack_rtt_sample(12_000);
            ctrl.on_poll(7_000 + i * 6_000, 576 - i as usize * 48, 640, 4096);
        }
        let stats = ctrl.stats(640, 4096);
        assert!(stats.srtt_us > 11_000);
        assert_eq!(stats.queue_shrinks, 0);
        assert_eq!(coord.current_quota_pct(), 65);
        assert!(stats.effective_watermark >= 320);
        assert_eq!(stats.effective_watermark, stats.watermark);
        assert_eq!(ctrl.stats(640, 112).effective_watermark, 64);
    }

    #[test]
    fn sustained_queue_reacts_again_after_rtt_but_burst_loss_never_waits() {
        let mut ctrl = BulkStreamController::new(0, 800);
        ctrl.watermark = 480;
        ctrl.record_ack_rtt_sample(5_000);
        ctrl.on_poll(1_000, 784, 800, 4096);
        ctrl.record_ack_rtt_sample(37_000);
        ctrl.on_poll(7_000, 736, 800, 4096);
        let first = ctrl.stats(800, 4096);
        assert_eq!(first.queue_shrinks, 1);
        assert!(first.watermark < 480);
        ctrl.record_ack_rtt_sample(13_000);
        ctrl.on_poll(13_000, 688, 800, 4096);
        assert_eq!(ctrl.watermark, first.watermark);
        ctrl.record_ack_rtt_sample(13_000);
        ctrl.on_poll(25_000, 640, 800, 4096);
        let second = ctrl.stats(800, 4096);
        assert_eq!(second.queue_shrinks, 2);
        assert!(second.watermark < first.watermark);
        ctrl.on_poll(26_000, 640, 812, 4096);
        assert_eq!(ctrl.stats(812, 4096).burst_loss_shrinks, 1);
        assert!(ctrl.watermark < second.watermark);
    }
}
