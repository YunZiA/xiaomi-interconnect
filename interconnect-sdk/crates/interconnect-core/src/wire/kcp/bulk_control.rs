//! 大块文件流的本地 BDP 自适应窗口、ACK 节拍与微突发调度器。
//!
//! 本模块不改变任何小米 `miShareBasic` / `ChannelImplBase` 线协议头与握手，
//! 仅在发送侧通过三层协同控制（BDP 窗口 + ACK 令牌桶 + 时间微突发平滑）同时解决：
//! 1. 手机默认 `sk_rcvbuf` 较小（约 75–90 包）时背靠背微突发导致内核丢包；
//! 2. HyperOS KCP / Wi-Fi AMPDU 每 10–15 ms 批量回发 ACK 时，旧版固定小令牌桶丢弃批量 ACK 导致吞吐锁死；
//! 3. 无线空口偶发 0.5%–1% 随机单包丢失误触发窗口腰斩。

use crate::transport::p2p::TransferRateCoordinator;
use kcp::KCP_OVERHEAD;
use std::collections::VecDeque;
use std::sync::Arc;

/// 流式大块传输的初始安全水位与单次突发门控基线（分段数）。
///
/// 单个 `ChannelImplBase::ContinueSend` 业务分块（`64_592` B 载荷 + TLV/GCM 封装）切分为
/// 48 个 KCP PUSH 分段（约 66 KiB）。初始水位固定为 `24`（首轮在途峰值 `24 + 48 = 72` 段，
/// 低于 Android 默认 `rmem_default = 212_992` B 对应的约 85 包上限），随后按实测 RTT、
/// 对端 ACK 批处理间隔与交付速率平滑扩窗。
pub const XIAOMI_KCP_STREAM_HIGH_WATERMARK: usize = 24;
/// 大块文件流自适应窗口的最大在途分段上限（在 7.4 ms RTT + 15 ms ACK 批处理下可支撑 60+ MB/s，
/// 且始终受对端 `rmt_wnd - BULK_CHUNK_SEGMENTS` 与 4096 协议窗口约束）。
pub(super) const MAX_BULK_STREAM_WATERMARK: usize = 1_280;
/// 单个 `ChannelImplBase` 加密文件分块对应的标准 KCP 分段数（`65_244` B 分片 / `1376` MSS = `48` 段）。
pub(super) const BULK_CHUNK_SEGMENTS: usize = 48;
/// 初始及空闲恢复后的发送令牌基线（`72 < 96`，确保无新 ACK 到达时单次最多只发出 1 个 48 段分块）。
const INITIAL_BULK_SEND_BUDGET: usize = 72;
/// 大块文件流模式下的本地快速重传跨越次数阈值（高于 2 以抑制无线乱序误重传，低于小米默认 10 以加快恢复）。
pub(super) const BULK_STREAM_FAST_RESEND: i32 = 5;
/// 大块文件流模式下的本地最小重传超时（毫秒），平衡 Wi-Fi 抖动容忍度与尾包恢复速度。
pub(super) const BULK_STREAM_MIN_RTO_MS: u32 = 60;
/// 相邻分块之间的最小微突发间隔（微秒）：既防止大批量 ACK 到达时 0 us 背靠背倾泻双块冲爆手机接收缓冲，
/// 仍允许峰值速率超过 180 MB/s。
const MIN_CHUNK_PACING_US: u64 = 250;
/// 相邻分块之间平滑间隔的上限（微秒），避免偶发低速样本长期卡死恢复。
const MAX_CHUNK_PACING_US: u64 = 10_000;
/// `min_rtt` 双桶滑动窗口的单桶时长（5 秒，总观测跨度 10 秒），避免早期极低异常值永久锁死排队判定。
const MIN_RTT_BUCKET_US: u64 = 5_000_000;
/// 滑动最大带宽滤波器保留的近期交付速率样本数。
const BW_SAMPLE_WINDOW_COUNT: usize = 8;

/// 大块文件流传输结束后的脱敏调度统计，不含端点地址、设备标识或业务载荷。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XiaomiKcpBulkStats {
    pub sent_push_segments: u64,
    pub retransmitted_segments: u64,
    pub min_rtt_us: u64,
    pub srtt_us: u64,
    pub ack_gap_us: u64,
    pub watermark: usize,
    pub peak_watermark: usize,
    pub remote_window: u16,
}

#[derive(Clone)]
pub(super) struct BulkStreamController {
    pub(super) watermark: usize,
    send_budget: usize,
    baseline_sent_push: u64,
    total_queued_segments: u64,
    last_acked_segments: u64,
    last_retransmitted_segments: u64,
    /// 双桶滑动 `min_rtt`（微秒），每 5 秒轮转一次以淘汰过期极小值。
    min_rtt_prev_us: u64,
    min_rtt_curr_us: u64,
    min_rtt_bucket_start_us: u64,
    /// 经批次最小值过滤后的平滑 RTT（微秒），反映真实传播 RTT + 排队时延。
    srtt_us: u64,
    /// 观测到的对端 ACK 批处理间隔（微秒），用于计算维持流水线所需的有效 BDP。
    ack_gap_us: u64,
    last_ack_arrival_us: Option<u64>,
    /// 交付速率与丢包率采样窗口起点（锚定在首个 ACK 到达时刻，避免空管传播时延稀释带宽）。
    win_start_us: Option<u64>,
    win_start_acked: u64,
    win_start_rtx: u64,
    /// 近期交付速率样本（段/秒），取滑动最大值吸收 ACK 批处理抖动。
    bw_samples: VecDeque<u64>,
    /// 单 RTT 短窗突发丢包检测锚点，用于快速识别接收缓冲溢出。
    burst_start_us: u64,
    burst_start_rtx: u64,
    burst_start_acked: u64,
    /// 下一个允许发送分块的微突发平滑时刻（微秒）。
    next_send_us: u64,
    in_slow_start: bool,
    last_loss_backoff_us: Option<u64>,
    peak_watermark: usize,
    /// 单次 `poll` 内观测到的最小/最大 ACK RTT（微秒），在 `on_poll` 中统一结算。
    poll_min_rtt_us: Option<u64>,
    poll_max_rtt_us: Option<u64>,
    /// 可选跨业务传输速率协调器：接收 RTT/重传闭环统计并约束最大在途水位上限。
    rate_coordinator: Option<Arc<TransferRateCoordinator>>,
}

impl BulkStreamController {
    pub(super) fn new(baseline_sent_push: u64, initial_pending: usize) -> Self {
        Self {
            watermark: XIAOMI_KCP_STREAM_HIGH_WATERMARK,
            send_budget: INITIAL_BULK_SEND_BUDGET.saturating_sub(initial_pending),
            baseline_sent_push,
            total_queued_segments: initial_pending as u64,
            last_acked_segments: 0,
            last_retransmitted_segments: 0,
            min_rtt_prev_us: u64::MAX,
            min_rtt_curr_us: u64::MAX,
            min_rtt_bucket_start_us: 0,
            srtt_us: 0,
            ack_gap_us: 0,
            last_ack_arrival_us: None,
            win_start_us: None,
            win_start_acked: 0,
            win_start_rtx: 0,
            bw_samples: VecDeque::with_capacity(BW_SAMPLE_WINDOW_COUNT),
            burst_start_us: 0,
            burst_start_rtx: 0,
            burst_start_acked: 0,
            next_send_us: 0,
            in_slow_start: true,
            last_loss_backoff_us: None,
            peak_watermark: XIAOMI_KCP_STREAM_HIGH_WATERMARK,
            poll_min_rtt_us: None,
            poll_max_rtt_us: None,
            rate_coordinator: None,
        }
    }

    pub(super) fn set_rate_coordinator(
        &mut self,
        coordinator: Option<Arc<TransferRateCoordinator>>,
    ) {
        self.rate_coordinator = coordinator;
    }

    pub(super) fn stats(&self, current_sent_push: u64, remote_window: u16) -> XiaomiKcpBulkStats {
        XiaomiKcpBulkStats {
            sent_push_segments: current_sent_push.saturating_sub(self.baseline_sent_push),
            retransmitted_segments: self.retransmitted_segments(current_sent_push),
            min_rtt_us: self.min_rtt_us(),
            srtt_us: self.srtt_us,
            ack_gap_us: self.ack_gap_us,
            watermark: self.watermark,
            peak_watermark: self.peak_watermark,
            remote_window,
        }
    }

    /// 解析入站 KCP UDP 数据报中的所有 `CMD_ACK`（82）分段时间戳，采集单轮最小/最大 RTT 样本。
    ///
    /// 单轮 ACK 批次中的最小 `now_ms - ts` 对应最新发出并刚被确认的分段，天然剔除接收端
    /// 10–15 ms 批量回发 ACK 的等待时间，同时在真实接收队列积压时仍会同步抬升。
    pub(super) fn observe_kcp_datagram(&mut self, now_ms: u32, mut datagram: &[u8]) {
        while datagram.len() >= KCP_OVERHEAD {
            let cmd = datagram[4];
            let ts = u32::from_le_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
            let payload_len =
                u32::from_le_bytes([datagram[20], datagram[21], datagram[22], datagram[23]])
                    as usize;
            let Some(segment_len) = KCP_OVERHEAD.checked_add(payload_len) else {
                break;
            };
            if segment_len > datagram.len() {
                break;
            }
            if cmd == 82 {
                let rtt_ms = now_ms.wrapping_sub(ts) as i32;
                if (0..=5_000).contains(&rtt_ms) {
                    let rtt_us = if rtt_ms == 0 {
                        500
                    } else {
                        u64::from(rtt_ms as u32) * 1_000
                    };
                    self.record_ack_rtt_sample(rtt_us);
                }
            }
            datagram = &datagram[segment_len..];
        }
    }

    fn record_ack_rtt_sample(&mut self, rtt_us: u64) {
        let clamped = rtt_us.clamp(200, 2_000_000);
        self.poll_min_rtt_us = Some(
            self.poll_min_rtt_us
                .map_or(clamped, |prev| prev.min(clamped)),
        );
        self.poll_max_rtt_us = Some(
            self.poll_max_rtt_us
                .map_or(clamped, |prev| prev.max(clamped)),
        );
    }

    fn min_rtt_us(&self) -> u64 {
        let m = self.min_rtt_prev_us.min(self.min_rtt_curr_us);
        if m == u64::MAX {
            0
        } else {
            m
        }
    }

    fn max_bw_segs_per_sec(&self) -> u64 {
        self.bw_samples.iter().copied().max().unwrap_or(0)
    }

    fn retransmitted_segments(&self, current_sent_push: u64) -> u64 {
        current_sent_push
            .saturating_sub(self.baseline_sent_push)
            .saturating_sub(self.total_queued_segments)
    }

    fn effective_watermark(&self, rmt_wnd: u16) -> usize {
        let peer_cap = usize::from(rmt_wnd)
            .saturating_sub(BULK_CHUNK_SEGMENTS)
            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK);
        let mut effective = self.watermark.min(peer_cap);
        if let Some(coordinator) = &self.rate_coordinator {
            let coord_cap = coordinator
                .recommended_kcp_watermark_cap()
                .clamp(1, MAX_BULK_STREAM_WATERMARK);
            effective = effective.min(coord_cap);
        }
        effective
    }

    pub(super) fn can_send(&self, now_us: u64, current_pending: usize, rmt_wnd: u16) -> bool {
        if current_pending > self.effective_watermark(rmt_wnd) {
            return false;
        }
        if current_pending <= XIAOMI_KCP_STREAM_HIGH_WATERMARK {
            return current_pending == 0 || now_us >= self.next_send_us;
        }
        self.send_budget >= BULK_CHUNK_SEGMENTS && now_us >= self.next_send_us
    }

    /// 计算微突发平滑剩余等待微秒数：`None` 表示窗口或 ACK 令牌不足，需在套接字 `poll` 上等待对端 ACK。
    pub(super) fn pacing_wait_us(
        &self,
        now_us: u64,
        current_pending: usize,
        rmt_wnd: u16,
    ) -> Option<u64> {
        if current_pending > self.effective_watermark(rmt_wnd) {
            return None;
        }
        if current_pending <= XIAOMI_KCP_STREAM_HIGH_WATERMARK {
            if current_pending == 0 || now_us >= self.next_send_us {
                return Some(0);
            }
            return Some(self.next_send_us.saturating_sub(now_us));
        }
        if self.send_budget < BULK_CHUNK_SEGMENTS {
            return None;
        }
        if now_us >= self.next_send_us {
            Some(0)
        } else {
            Some(self.next_send_us.saturating_sub(now_us))
        }
    }

    pub(super) fn on_segments_queued(
        &mut self,
        now_us: u64,
        added_segments: usize,
        _new_pending: usize,
        _current_sent_push: u64,
    ) {
        if added_segments == 0 {
            return;
        }
        self.total_queued_segments = self
            .total_queued_segments
            .saturating_add(added_segments as u64);
        self.send_budget = self.send_budget.saturating_sub(added_segments);

        let bw = self.max_bw_segs_per_sec();
        let interval_us =
            if bw > 0 && (!self.in_slow_start || (self.bw_samples.len() >= 2 && self.ack_gap_us >= 2_000)) {
                // 慢启动批处理场景采用类 BBR 2.85x 探测增益，稳态采用 1.25x 平滑分散大批量 ACK 额度。
                let gain_pct: u128 = if self.in_slow_start { 285 } else { 125 };
                let target_rate = (u128::from(bw) * gain_pct) / 100;
                let raw = (added_segments as u128 * 1_000_000) / target_rate.max(1);
                (raw as u64).clamp(MIN_CHUNK_PACING_US, MAX_CHUNK_PACING_US)
            } else {
                MIN_CHUNK_PACING_US
            };
        self.next_send_us = now_us.saturating_add(interval_us);
    }

    fn commit_poll_rtt(&mut self, now_us: u64, acked_delta: u64) {
        let batch_min = self.poll_min_rtt_us.take();
        let batch_max = self.poll_max_rtt_us.take();

        if let Some(min_sample) = batch_min {
            if self.min_rtt_bucket_start_us == 0 {
                self.min_rtt_bucket_start_us = now_us;
            } else if now_us.saturating_sub(self.min_rtt_bucket_start_us) >= MIN_RTT_BUCKET_US {
                self.min_rtt_prev_us = self.min_rtt_curr_us;
                self.min_rtt_curr_us = min_sample;
                self.min_rtt_bucket_start_us = now_us;
            }
            self.min_rtt_curr_us = self.min_rtt_curr_us.min(min_sample);
            self.srtt_us = if self.srtt_us == 0 {
                min_sample
            } else {
                (self.srtt_us * 3 + min_sample) / 4
            };

            if let Some(max_sample) = batch_max {
                if acked_delta >= 16 {
                    let spread = max_sample.saturating_sub(min_sample).min(25_000);
                    self.ack_gap_us = if spread > self.ack_gap_us {
                        (self.ack_gap_us + spread) / 2
                    } else {
                        (self.ack_gap_us * 7 + spread) / 8
                    };
                }
            }
        }

        if acked_delta > 0 {
            if let Some(last_arrival) = self.last_ack_arrival_us {
                let gap = now_us.saturating_sub(last_arrival);
                if gap <= 30_000 && acked_delta >= 16 {
                    self.ack_gap_us = if gap > self.ack_gap_us {
                        (self.ack_gap_us + gap) / 2
                    } else {
                        (self.ack_gap_us * 7 + gap) / 8
                    };
                } else if gap < 2_000 {
                    self.ack_gap_us = (self.ack_gap_us * 7) / 8;
                }
            }
            self.last_ack_arrival_us = Some(now_us);
        }
    }

    fn apply_congestion_backoff(&mut self, now_us: u64, severe: bool) {
        let cooldown = self.srtt_us.max(15_000);
        if self
            .last_loss_backoff_us
            .is_some_and(|last| now_us.saturating_sub(last) < cooldown)
        {
            return;
        }
        self.last_loss_backoff_us = Some(now_us);
        self.in_slow_start = false;
        let num = if severe { 6 } else { 7 };
        self.watermark = (self.watermark * num / 10)
            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK);
        self.send_budget = self.send_budget.min(BULK_CHUNK_SEGMENTS);
        if severe && self.bw_samples.len() > 1 {
            if let Some(latest) = self.bw_samples.back().copied() {
                self.bw_samples.clear();
                self.bw_samples.push_back(latest);
            }
        }
    }

    pub(super) fn on_poll(
        &mut self,
        now_us: u64,
        current_pending: usize,
        current_sent_push: u64,
        rmt_wnd: u16,
    ) {
        let total_acked = self
            .total_queued_segments
            .saturating_sub(current_pending as u64);
        let acked_delta = total_acked.saturating_sub(self.last_acked_segments);
        self.last_acked_segments = total_acked;

        let total_rtx = self.retransmitted_segments(current_sent_push);
        let rtx_delta = total_rtx.saturating_sub(self.last_retransmitted_segments);
        self.last_retransmitted_segments = total_rtx;

        self.commit_poll_rtt(now_us, acked_delta);

        let min_rtt = self.min_rtt_us();
        if let Some(coordinator) = &self.rate_coordinator {
            if acked_delta > 0 || rtx_delta > 0 {
                coordinator.observe_kcp_stats(min_rtt, self.srtt_us, rtx_delta, acked_delta);
            }
        }
        let srtt = if self.srtt_us > 0 {
            self.srtt_us
        } else if min_rtt > 0 {
            min_rtt
        } else {
            10_000
        };
        let queue_inflated = min_rtt > 0 && self.srtt_us > (min_rtt * 7 / 4) + 1_500;

        if self.win_start_us.is_none() && acked_delta > 0 {
            self.win_start_us = Some(now_us);
            self.win_start_acked = total_acked;
            self.win_start_rtx = total_rtx;
            self.burst_start_us = now_us;
            self.burst_start_rtx = total_rtx;
            self.burst_start_acked = total_acked;
        }

        // 1. 按对端 ACK 数量补充发送令牌，上限跟随有效窗口而非旧版硬编码 84，避免丢弃批量 ACK。
        if acked_delta > 0 {
            let eff_wm = self.effective_watermark(rmt_wnd);
            let budget_cap = eff_wm
                .saturating_add(BULK_CHUNK_SEGMENTS)
                .max(INITIAL_BULK_SEND_BUDGET);
            let credit = if self.in_slow_start && !queue_inflated {
                (acked_delta as usize).saturating_mul(2)
            } else if queue_inflated {
                acked_delta as usize
            } else {
                (acked_delta as usize).saturating_mul(5).saturating_add(3) / 4
            };
            self.send_budget = self.send_budget.saturating_add(credit).min(budget_cap);
        }
        if current_pending == 0 && acked_delta == 0 {
            self.send_budget = self.send_budget.min(INITIAL_BULK_SEND_BUDGET);
        }

        // 2. 单 RTT 短窗突发丢包检测：快速捕捉接收缓冲溢出，而不对孤立单包无线丢失过度反应。
        let burst_horizon = srtt.max(10_000);
        if now_us.saturating_sub(self.burst_start_us) >= burst_horizon {
            self.burst_start_us = now_us;
            self.burst_start_rtx = total_rtx;
            self.burst_start_acked = total_acked;
        }
        if rtx_delta > 0 {
            let b_rtx = total_rtx.saturating_sub(self.burst_start_rtx);
            let b_ack = total_acked.saturating_sub(self.burst_start_acked).max(1);
            if b_rtx >= 10 || (b_rtx >= 5 && b_rtx.saturating_mul(100) >= (b_ack + b_rtx) * 5) {
                self.apply_congestion_backoff(now_us, b_rtx >= 10);
                self.burst_start_us = now_us;
                self.burst_start_rtx = total_rtx;
                self.burst_start_acked = total_acked;
            }
        }

        // 3. 交付速率与丢包率周期采样窗口。
        if let Some(win_start) = self.win_start_us {
            let win_target = min_rtt.max(self.ack_gap_us).max(4_000);
            let elapsed = now_us.saturating_sub(win_start);
            let delivered = total_acked.saturating_sub(self.win_start_acked);
            let win_rtx = total_rtx.saturating_sub(self.win_start_rtx);
            let ready = elapsed >= win_target
                && (delivered >= BULK_CHUNK_SEGMENTS as u64
                    || (elapsed >= win_target.saturating_mul(3) && (delivered > 0 || win_rtx > 0)));
            if ready {
                if delivered > 0 && elapsed > 0 {
                    let bw = ((u128::from(delivered) * 1_000_000) / u128::from(elapsed)) as u64;
                    if self.bw_samples.len() == BW_SAMPLE_WINDOW_COUNT {
                        self.bw_samples.pop_front();
                    }
                    self.bw_samples.push_back(bw);
                }

                let total_events = delivered.saturating_add(win_rtx).max(1);
                let congestion_loss = (win_rtx >= 4 && win_rtx.saturating_mul(100) >= total_events * 4)
                    || (win_rtx >= 2 && queue_inflated);

                self.win_start_us = Some(now_us);
                self.win_start_acked = total_acked;
                self.win_start_rtx = total_rtx;

                if congestion_loss {
                    let severe = win_rtx.saturating_mul(100) >= total_events * 8;
                    self.apply_congestion_backoff(now_us, severe);
                } else if min_rtt > 0 {
                    let max_bw = self.max_bw_segs_per_sec();
                    let pipe_time_us = min_rtt.saturating_add(self.ack_gap_us);
                    let bdp = ((u128::from(max_bw) * u128::from(pipe_time_us)) / 1_000_000) as usize;
                    // `can_send` 已允许在 `watermark` 之上再入队 48 段，因此目标值不额外叠加 `BULK_CHUNK_SEGMENTS`，
                    // 防止慢速受限链路（如 `bdp = 12`）冲破 85 包接收上限。
                    let target = if queue_inflated {
                        self.in_slow_start = false;
                        (bdp * 5 / 4)
                            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    } else if self.in_slow_start {
                        (bdp * 2)
                            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    } else {
                        (bdp * 7 / 4)
                            .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK)
                    };

                    if target > self.watermark {
                        let step = if self.in_slow_start { 192 } else { 96 };
                        self.watermark = (self.watermark + step).min(target);
                    } else if queue_inflated && target < self.watermark {
                        self.watermark = ((self.watermark * 3 + target) / 4)
                            .max(XIAOMI_KCP_STREAM_HIGH_WATERMARK);
                    } else if !queue_inflated
                        && bdp >= BULK_CHUNK_SEGMENTS
                        && current_pending >= (self.watermark * 3) / 4
                    {
                        let probe = if self.in_slow_start { 64 } else { 32 };
                        self.watermark = (self.watermark + probe).min(MAX_BULK_STREAM_WATERMARK);
                    }
                }
            }
        }

        // 4. 慢启动阶段收到大批量无排队 ACK 时即时拉升水位，避免高速链路受首轮采样窗口拖慢。
        if self.in_slow_start
            && acked_delta >= 24
            && !queue_inflated
            && min_rtt > 0
            && self.srtt_us <= (min_rtt * 3 / 2) + 1_000
        {
            let grow = (acked_delta as usize).saturating_mul(2).min(160);
            let bw = self.max_bw_segs_per_sec();
            if bw > 0 {
                let pipe_time_us = min_rtt.saturating_add(self.ack_gap_us);
                let bdp = ((u128::from(bw) * u128::from(pipe_time_us)) / 1_000_000) as usize;
                let cap = (bdp * 2)
                    .clamp(XIAOMI_KCP_STREAM_HIGH_WATERMARK, MAX_BULK_STREAM_WATERMARK);
                if self.watermark < cap {
                    self.watermark = (self.watermark + grow).min(cap);
                }
            } else {
                self.watermark = (self.watermark + grow).min(MAX_BULK_STREAM_WATERMARK);
            }
        }

        self.peak_watermark = self.peak_watermark.max(self.watermark);

        if current_pending == 0 && acked_delta == 0 {
            self.win_start_us = None;
            self.last_ack_arrival_us = None;
            self.next_send_us = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::kcp::{
        configure_kcp, XiaomiKcpConfig, XIAOMI_KCP_CONV, XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
    };
    use kcp::Kcp;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CaptureOutput(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Write for CaptureOutput {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(data.to_vec());
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn bulk_stream_avoids_bounded_receiver_overflow_and_recovers_single_loss() {
        // 模拟慢速受限瓶颈（手机每毫秒仅消费 6 个包 ≈ 8.5 MB/s，未读队列硬上限 85 个包）
        // 以及一次空口单包丢失，验证 `BulkStreamController` 在慢速链路上自动收敛水位、零缓冲区溢出且快速恢复。
        const MAX_RECEIVER_QUEUE_DATAGRAMS: usize = 85;
        const DRAIN_PER_MS: usize = 6;
        const CHUNK_COUNT: usize = 16;
        const CHUNK_LEN: usize = 64_592;

        let s2r_wire = CaptureOutput::default();
        let s2r_buf = Arc::clone(&s2r_wire.0);
        let r2s_wire = CaptureOutput::default();
        let r2s_buf = Arc::clone(&r2s_wire.0);

        let mut sender = Kcp::new(XIAOMI_KCP_CONV, s2r_wire);
        configure_kcp(&mut sender, XiaomiKcpConfig::default()).unwrap();
        sender.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        sender.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let mut ctrl = BulkStreamController::new(0, 0);

        let mut receiver = Kcp::new(XIAOMI_KCP_CONV, r2s_wire);
        configure_kcp(&mut receiver, XiaomiKcpConfig::default()).unwrap();

        let mut in_flight_s2r: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut in_flight_r2s: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut rx_socket_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut overflow_drops = 0usize;
        let mut injected_loss = false;
        let mut s2r_emitted_push = 0u64;
        let mut peak_rx_queue = 0usize;

        let mut next_chunk_idx = 0usize;
        let mut received_chunks = Vec::with_capacity(CHUNK_COUNT);
        let mut now_ms = 0u32;

        while received_chunks.len() < CHUNK_COUNT && now_ms < 2_000 {
            let now_us = u64::from(now_ms) * 1_000;
            while in_flight_r2s
                .front()
                .is_some_and(|(deliver_at, _)| *deliver_at <= now_ms)
            {
                let (_, pkt) = in_flight_r2s.pop_front().unwrap();
                ctrl.observe_kcp_datagram(now_ms, &pkt);
                sender.input(&pkt).unwrap();
            }
            sender.update(now_ms).unwrap();
            sender.flush().unwrap();
            for pkt in s2r_buf.lock().unwrap().drain(..) {
                if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                    s2r_emitted_push += 1;
                }
                in_flight_s2r.push_back((now_ms + 1, pkt));
            }
            ctrl.on_poll(now_us, sender.wait_snd(), s2r_emitted_push, sender.rmt_wnd());

            while next_chunk_idx < CHUNK_COUNT
                && ctrl.can_send(now_us, sender.wait_snd(), sender.rmt_wnd())
            {
                let mut chunk = vec![(next_chunk_idx as u8).wrapping_mul(29); CHUNK_LEN];
                chunk[..4].copy_from_slice(&(next_chunk_idx as u32).to_be_bytes());
                let before = sender.wait_snd();
                assert_eq!(sender.send(&chunk).unwrap(), CHUNK_LEN);
                let added = sender.wait_snd() - before;
                sender.update(now_ms).unwrap();
                sender.flush().unwrap();
                for pkt in s2r_buf.lock().unwrap().drain(..) {
                    if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                        s2r_emitted_push += 1;
                        if s2r_emitted_push == 120 && !injected_loss {
                            injected_loss = true;
                            continue;
                        }
                    }
                    in_flight_s2r.push_back((now_ms + 1, pkt));
                }
                ctrl.on_segments_queued(now_us, added, sender.wait_snd(), s2r_emitted_push);
                next_chunk_idx += 1;
            }

            while in_flight_s2r
                .front()
                .is_some_and(|(deliver_at, _)| *deliver_at <= now_ms)
            {
                let (_, pkt) = in_flight_s2r.pop_front().unwrap();
                if rx_socket_queue.len() >= MAX_RECEIVER_QUEUE_DATAGRAMS {
                    overflow_drops += 1;
                } else {
                    rx_socket_queue.push_back(pkt);
                    peak_rx_queue = peak_rx_queue.max(rx_socket_queue.len());
                }
            }

            let mut rx_any = false;
            for _ in 0..DRAIN_PER_MS {
                let Some(pkt) = rx_socket_queue.pop_front() else {
                    break;
                };
                receiver.input(&pkt).unwrap();
                rx_any = true;
            }
            receiver.update(now_ms).unwrap();
            if rx_any {
                receiver.flush().unwrap();
            }
            for pkt in r2s_buf.lock().unwrap().drain(..) {
                in_flight_r2s.push_back((now_ms + 1, pkt));
            }

            while let Ok(sz) = receiver.peeksize() {
                let mut msg = vec![0u8; sz];
                let n = receiver.recv(&mut msg).unwrap();
                msg.truncate(n);
                received_chunks.push(msg);
            }

            now_ms += 1;
        }

        assert!(injected_loss, "test must exercise single-packet loss");
        assert_eq!(
            overflow_drops, 0,
            "bounded slow receiver buffer overflowed (peak_rx_queue={peak_rx_queue}, watermark={})",
            ctrl.watermark
        );
        assert_eq!(received_chunks.len(), CHUNK_COUNT);
        assert!(
            now_ms < 220,
            "1 MiB over ~8.5 MB/s simulated link took too long: {now_ms} ms"
        );
    }

    #[test]
    fn bulk_stream_scales_window_to_saturate_high_bdp_link() {
        // 模拟高带宽时延积 Wi-Fi 6 链路（RTT = 6 ms，物理带宽 76 包/ms ≈ 102 MB/s，BDP = 456 段），
        // 同时手机内核未读套接字缓冲仍严格限制为 85 包：验证自适应窗口能够突破静态 24 段上限跑满链路且零溢出。
        const MAX_RECEIVER_QUEUE_DATAGRAMS: usize = 85;
        const LINK_PKTS_PER_TICK_250US: usize = 19; // 76 包/ms ≈ 102 MB/s
        const ONE_WAY_TICKS: u32 = 12; // 12 * 250 us = 3 ms 单向 -> 6 ms RTT
        const CHUNK_COUNT: usize = 64; // 约 4 MiB
        const CHUNK_LEN: usize = 64_592;

        let s2r_wire = CaptureOutput::default();
        let s2r_buf = Arc::clone(&s2r_wire.0);
        let r2s_wire = CaptureOutput::default();
        let r2s_buf = Arc::clone(&r2s_wire.0);

        let mut sender = Kcp::new(XIAOMI_KCP_CONV, s2r_wire);
        configure_kcp(&mut sender, XiaomiKcpConfig::default()).unwrap();
        sender.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        sender.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let mut ctrl = BulkStreamController::new(0, 0);

        let mut receiver = Kcp::new(XIAOMI_KCP_CONV, r2s_wire);
        configure_kcp(&mut receiver, XiaomiKcpConfig::default()).unwrap();

        let mut tx_air_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut in_flight_s2r: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut in_flight_r2s: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut rx_socket_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut overflow_drops = 0usize;
        let mut s2r_emitted_push = 0u64;
        let mut peak_watermark = 0usize;

        let mut next_chunk_idx = 0usize;
        let mut received_chunks = 0usize;
        let mut tick = 0u32; // 每 tick = 250 us

        while received_chunks < CHUNK_COUNT && tick < 2_000 {
            let now_us = u64::from(tick) * 250;
            let now_ms = (now_us / 1_000) as u32;

            while in_flight_r2s
                .front()
                .is_some_and(|(deliver_tick, _)| *deliver_tick <= tick)
            {
                let (_, pkt) = in_flight_r2s.pop_front().unwrap();
                ctrl.observe_kcp_datagram(now_ms, &pkt);
                sender.input(&pkt).unwrap();
            }
            sender.update(now_ms).unwrap();
            sender.flush().unwrap();
            for pkt in s2r_buf.lock().unwrap().drain(..) {
                if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                    s2r_emitted_push += 1;
                }
                tx_air_queue.push_back(pkt);
            }
            ctrl.on_poll(now_us, sender.wait_snd(), s2r_emitted_push, sender.rmt_wnd());
            peak_watermark = peak_watermark.max(ctrl.watermark);

            while next_chunk_idx < CHUNK_COUNT
                && ctrl.can_send(now_us, sender.wait_snd(), sender.rmt_wnd())
            {
                let chunk = vec![0xa5u8; CHUNK_LEN];
                let before = sender.wait_snd();
                assert_eq!(sender.send(&chunk).unwrap(), CHUNK_LEN);
                let added = sender.wait_snd() - before;
                sender.update(now_ms).unwrap();
                sender.flush().unwrap();
                for pkt in s2r_buf.lock().unwrap().drain(..) {
                    if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                        s2r_emitted_push += 1;
                    }
                    tx_air_queue.push_back(pkt);
                }
                ctrl.on_segments_queued(now_us, added, sender.wait_snd(), s2r_emitted_push);
                peak_watermark = peak_watermark.max(ctrl.watermark);
                next_chunk_idx += 1;
            }

            // 物理空口串行化发送（每 250us 最多承载 19 个数据包 ≈ 102 MB/s）
            for _ in 0..LINK_PKTS_PER_TICK_250US {
                let Some(pkt) = tx_air_queue.pop_front() else {
                    break;
                };
                in_flight_s2r.push_back((tick + ONE_WAY_TICKS, pkt));
            }

            while in_flight_s2r
                .front()
                .is_some_and(|(deliver_tick, _)| *deliver_tick <= tick)
            {
                let (_, pkt) = in_flight_s2r.pop_front().unwrap();
                if rx_socket_queue.len() >= MAX_RECEIVER_QUEUE_DATAGRAMS {
                    overflow_drops += 1;
                } else {
                    rx_socket_queue.push_back(pkt);
                }
            }

            // 手机接收线程消费（每 0.5 ms 唤醒一次读取套接字缓冲并回发 ACK）
            if tick % 2 == 0 {
                let mut rx_any = false;
                while let Some(pkt) = rx_socket_queue.pop_front() {
                    receiver.input(&pkt).unwrap();
                    rx_any = true;
                }
                receiver.update(now_ms).unwrap();
                if rx_any {
                    receiver.flush().unwrap();
                }
                for pkt in r2s_buf.lock().unwrap().drain(..) {
                    in_flight_r2s.push_back((tick + ONE_WAY_TICKS, pkt));
                }
                while let Ok(sz) = receiver.peeksize() {
                    let mut msg = vec![0u8; sz];
                    let _ = receiver.recv(&mut msg).unwrap();
                    received_chunks += 1;
                }
            }

            tick += 1;
        }

        let elapsed_ms = (tick as f64) * 0.25;
        let throughput_mb_s = ((CHUNK_COUNT * CHUNK_LEN) as f64 / (1024.0 * 1024.0))
            / (elapsed_ms / 1_000.0);
        assert_eq!(overflow_drops, 0, "high-BDP stream overflowed 85-pkt rx socket");
        assert_eq!(received_chunks, CHUNK_COUNT);
        assert!(
            peak_watermark >= 200,
            "adaptive watermark failed to scale up on high-BDP link: peak_watermark={peak_watermark}"
        );
        // 静态 24 段水位在 6 ms RTT 下理论上限仅 ~11 MB/s；自适应扩窗后应远超该上限（实测仿真 > 55 MB/s，含慢启动阶段）。
        assert!(
            throughput_mb_s > 55.0,
            "expected high-BDP link saturation (> 55 MB/s including slow-start), got {throughput_mb_s:.1} MB/s in {elapsed_ms:.1} ms"
        );
    }

    struct SimulatedLinkResult {
        throughput_mb_s: f64,
        overflow_drops: usize,
        peak_watermark: usize,
        end_watermark: usize,
        ack_gap_us: u64,
        received_chunks: usize,
    }

    fn run_batched_wifi_simulation(
        chunk_count: usize,
        initial_pkts_per_250us: usize,
        drop_at_tick: Option<(u32, usize)>,
        ack_flush_ticks: u32,
        drop_every_nth_push: Option<u64>,
    ) -> SimulatedLinkResult {
        const MAX_RECEIVER_QUEUE_DATAGRAMS: usize = 85;
        const ONE_WAY_TICKS: u32 = 15; // 15 * 250 us = 3.75 ms 单向 -> 7.5 ms RTT
        const CHUNK_LEN: usize = 64_592;

        let s2r_wire = CaptureOutput::default();
        let s2r_buf = Arc::clone(&s2r_wire.0);
        let r2s_wire = CaptureOutput::default();
        let r2s_buf = Arc::clone(&r2s_wire.0);

        let mut sender = Kcp::new(XIAOMI_KCP_CONV, s2r_wire);
        configure_kcp(&mut sender, XiaomiKcpConfig::default()).unwrap();
        sender.set_nodelay(
            true,
            XIAOMI_STOCK_KCP_UPDATE_INTERVAL_MS,
            BULK_STREAM_FAST_RESEND,
            true,
        );
        sender.set_rx_minrto(BULK_STREAM_MIN_RTO_MS);
        let mut ctrl = BulkStreamController::new(0, 0);

        let mut receiver = Kcp::new(XIAOMI_KCP_CONV, r2s_wire);
        configure_kcp(&mut receiver, XiaomiKcpConfig::default()).unwrap();

        let mut tx_air_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut in_flight_s2r: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut in_flight_r2s: VecDeque<(u32, Vec<u8>)> = VecDeque::new();
        let mut rx_socket_queue: VecDeque<Vec<u8>> = VecDeque::new();
        let mut overflow_drops = 0usize;
        let mut s2r_emitted_push = 0u64;
        let mut peak_watermark = 0usize;
        let mut next_chunk_idx = 0usize;
        let mut received_chunks = 0usize;
        let mut tick = 0u32;

        while received_chunks < chunk_count && tick < 20_000 {
            let now_us = u64::from(tick) * 250;
            let now_ms = (now_us / 1_000) as u32;
            let link_pkts = match drop_at_tick {
                Some((t, reduced)) if tick >= t => reduced,
                _ => initial_pkts_per_250us,
            };

            while in_flight_r2s
                .front()
                .is_some_and(|(deliver_tick, _)| *deliver_tick <= tick)
            {
                let (_, pkt) = in_flight_r2s.pop_front().unwrap();
                ctrl.observe_kcp_datagram(now_ms, &pkt);
                sender.input(&pkt).unwrap();
            }
            sender.update(now_ms).unwrap();
            sender.flush().unwrap();
            for pkt in s2r_buf.lock().unwrap().drain(..) {
                if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                    s2r_emitted_push += 1;
                    if drop_every_nth_push.is_some_and(|n| s2r_emitted_push % n == 0) {
                        continue;
                    }
                }
                tx_air_queue.push_back(pkt);
            }
            ctrl.on_poll(now_us, sender.wait_snd(), s2r_emitted_push, sender.rmt_wnd());
            peak_watermark = peak_watermark.max(ctrl.watermark);

            while next_chunk_idx < chunk_count
                && ctrl.can_send(now_us, sender.wait_snd(), sender.rmt_wnd())
            {
                let chunk = vec![0x5cu8; CHUNK_LEN];
                let before = sender.wait_snd();
                assert_eq!(sender.send(&chunk).unwrap(), CHUNK_LEN);
                let added = sender.wait_snd() - before;
                sender.update(now_ms).unwrap();
                sender.flush().unwrap();
                for pkt in s2r_buf.lock().unwrap().drain(..) {
                    if pkt.len() >= KCP_OVERHEAD && pkt[4] == 81 {
                        s2r_emitted_push += 1;
                        if drop_every_nth_push.is_some_and(|n| s2r_emitted_push % n == 0) {
                            continue;
                        }
                    }
                    tx_air_queue.push_back(pkt);
                }
                ctrl.on_segments_queued(now_us, added, sender.wait_snd(), s2r_emitted_push);
                peak_watermark = peak_watermark.max(ctrl.watermark);
                next_chunk_idx += 1;
            }

            for _ in 0..link_pkts {
                let Some(pkt) = tx_air_queue.pop_front() else {
                    break;
                };
                in_flight_s2r.push_back((tick + ONE_WAY_TICKS, pkt));
            }

            while in_flight_s2r
                .front()
                .is_some_and(|(deliver_tick, _)| *deliver_tick <= tick)
            {
                let (_, pkt) = in_flight_s2r.pop_front().unwrap();
                if rx_socket_queue.len() >= MAX_RECEIVER_QUEUE_DATAGRAMS {
                    overflow_drops += 1;
                } else {
                    rx_socket_queue.push_back(pkt);
                }
            }

            // 接收线程持续每 0.5 ms 读取套接字（不阻塞 sk_rcvbuf），但按 `ack_flush_ticks` 批量回发 ACK。
            if tick % 2 == 0 {
                while let Some(pkt) = rx_socket_queue.pop_front() {
                    receiver.input(&pkt).unwrap();
                }
                while let Ok(sz) = receiver.peeksize() {
                    let mut msg = vec![0u8; sz];
                    let _ = receiver.recv(&mut msg).unwrap();
                    received_chunks += 1;
                }
            }
            if tick % ack_flush_ticks == 0 {
                receiver.update(now_ms).unwrap();
                receiver.flush().unwrap();
                for pkt in r2s_buf.lock().unwrap().drain(..) {
                    in_flight_r2s.push_back((tick + ONE_WAY_TICKS, pkt));
                }
            }

            tick += 1;
        }

        let elapsed_s = (tick as f64) * 0.000_25;
        let throughput_mb_s =
            ((received_chunks * CHUNK_LEN) as f64 / (1024.0 * 1024.0)) / elapsed_s.max(1e-6);
        SimulatedLinkResult {
            throughput_mb_s,
            overflow_drops,
            peak_watermark,
            end_watermark: ctrl.watermark,
            ack_gap_us: ctrl.ack_gap_us,
            received_chunks,
        }
    }

    #[test]
    fn bulk_stream_sustains_high_throughput_under_batched_acks() {
        // 模拟 60 MB/s（11 包/250us ≈ 59 MB/s）、7.5 ms RTT、接收端每 10 ms（40 ticks）批量回发 ACK：
        // 旧版 `MAX_BULK_SEND_BUDGET = 84` 会在此场景把速度锁死在 ~6 MB/s；新版应突破 35 MB/s 且零溢出。
        let res = run_batched_wifi_simulation(256, 11, None, 40, None);
        assert_eq!(res.received_chunks, 256);
        assert_eq!(res.overflow_drops, 0);
        assert!(
            res.ack_gap_us >= 5_000,
            "expected ack_gap_us to track 10ms ACK batching, got {} us",
            res.ack_gap_us
        );
        assert!(
            res.throughput_mb_s > 35.0,
            "expected > 35 MB/s under 10ms batched ACKs, got {:.1} MB/s (peak_wm={})",
            res.throughput_mb_s,
            res.peak_watermark
        );
    }

    #[test]
    fn bulk_stream_resists_isolated_random_wireless_loss() {
        // 60 MB/s、7.5 ms RTT、10 ms 批量 ACK 叠加约 1% 随机丢包（每 100 个 PUSH 丢 1 个）：
        // 验证偶发空口丢包不会触发窗口持续腰斩至 24 段。
        let res = run_batched_wifi_simulation(256, 11, None, 40, Some(100));
        assert_eq!(res.received_chunks, 256);
        assert_eq!(res.overflow_drops, 0);
        assert!(
            res.throughput_mb_s > 30.0,
            "expected > 30 MB/s under 1% isolated wireless loss, got {:.1} MB/s (end_wm={})",
            res.throughput_mb_s,
            res.end_watermark
        );
    }

    #[test]
    fn bulk_stream_backs_off_on_sudden_bottleneck_drop() {
        // 先以 60 MB/s（11 包/250us）拉升窗口，在 150 ms（tick 600）骤降至 ~10 MB/s（2 包/250us）：
        // 验证控制器在真实瓶颈下降引发排队/拥塞时主动回退水位并完整交付全部数据块。
        let res = run_batched_wifi_simulation(200, 11, Some((600, 2)), 8, None);
        assert_eq!(res.received_chunks, 200);
        assert!(
            res.peak_watermark >= 200,
            "expected watermark to ramp up before bottleneck drop: peak_wm={}",
            res.peak_watermark
        );
        assert!(
            res.end_watermark < (res.peak_watermark * 7) / 10,
            "expected watermark to back off after bottleneck drop: peak_wm={}, end_wm={}",
            res.peak_watermark,
            res.end_watermark
        );
    }
}
