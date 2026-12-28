//! 闭环拥塞限速令牌桶、投屏优先调度与双向流控（KCP 水位/接收窗口 + Express TCP 反压）协调器。
//!
//! 不窥探系统进程，仅基于真实网络排队延迟（`srtt` 相对 `min_rtt`）、重传率、
//! 投屏活跃态与跨信道（MCC）状态执行低优先级退让（类 LEDBAT Scavenger 策略）。

use crate::driver_api::wifi_p2p::NetworkAdvancedSettings;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

const MIN_QUOTA_PCT: u8 = 15;
const IDLE_ADAPTIVE_QUOTA_PCT: u8 = 85;
const MAX_QUOTA_PCT: u8 = 100;
const MIRROR_STREAMING_CAP_PCT: u8 = 30;
const MIRROR_CONGESTED_CAP_PCT: u8 = 20;
const MCC_TIME_SLICED_CAP_PCT: u8 = 55;

/// 满额（100%）参考速率基线（60 MiB/s），用于令牌桶按配额百分比折算字节预算。
const BASELINE_REFERENCE_BYTES_PER_SEC: u64 = 60 * 1024 * 1024;
const MIN_PACED_BYTES_PER_SEC: u64 = 2 * 1024 * 1024;
const MAX_SINGLE_WAIT: Duration = Duration::from_millis(50);

const MAX_KCP_WATERMARK: usize = 1_280;
const MIN_KCP_WATERMARK: usize = 24;
const MAX_KCP_RECV_WINDOW: u16 = 2_048;
const MIN_KCP_RECV_WINDOW: u16 = 64;

#[derive(Debug)]
struct CoordinatorState {
    settings: NetworkAdvancedSettings,
    dynamic_quota_pct: u8,
    mcc_time_sliced: bool,
    compatibility_airtime_cap: Option<u8>,
    mirror_congested_until: Option<Instant>,
    bucket_tokens: f64,
    last_refill: Instant,
}

impl CoordinatorState {
    fn new(settings: NetworkAdvancedSettings) -> Self {
        let initial_quota = if settings.adaptive_rate_limit {
            IDLE_ADAPTIVE_QUOTA_PCT
        } else {
            MAX_QUOTA_PCT
        };
        Self {
            settings,
            dynamic_quota_pct: initial_quota,
            mcc_time_sliced: false,
            compatibility_airtime_cap: None,
            mirror_congested_until: None,
            bucket_tokens: 256.0 * 1024.0,
            last_refill: Instant::now(),
        }
    }

    fn effective_quota_pct(&self, mirror_streaming: bool, now: Instant) -> u8 {
        let mut quota = if self.settings.adaptive_rate_limit {
            self.dynamic_quota_pct
        } else {
            MAX_QUOTA_PCT
        };
        if mirror_streaming && self.settings.prioritize_mirror {
            let cap = if self
                .mirror_congested_until
                .is_some_and(|until| now < until)
            {
                MIRROR_CONGESTED_CAP_PCT
            } else {
                MIRROR_STREAMING_CAP_PCT
            };
            quota = quota.min(cap);
        }
        if self.mcc_time_sliced {
            quota = quota.min(MCC_TIME_SLICED_CAP_PCT);
        }
        if let Some(compat_cap) = self.compatibility_airtime_cap {
            quota = quota.min(compat_cap.clamp(MIN_QUOTA_PCT, MAX_QUOTA_PCT));
        }
        quota.clamp(MIN_QUOTA_PCT, MAX_QUOTA_PCT)
    }
}

/// 跨业务（文件互传 KCP / Express TCP 与妙享投屏）共享的闭环速率与反压协调器。
pub struct TransferRateCoordinator {
    mirror_streaming: AtomicBool,
    state: Mutex<CoordinatorState>,
}

impl Default for TransferRateCoordinator {
    fn default() -> Self {
        Self::new(NetworkAdvancedSettings::default())
    }
}

impl TransferRateCoordinator {
    /// 以给定的高级网络体验设置初始化速率协调器。
    pub fn new(settings: NetworkAdvancedSettings) -> Self {
        Self {
            mirror_streaming: AtomicBool::new(false),
            state: Mutex::new(CoordinatorState::new(settings)),
        }
    }

    /// 热更新高级网络体验设置（自适应限速、投屏优先等）。
    pub fn set_settings(&self, settings: NetworkAdvancedSettings) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.settings = settings;
        if !settings.adaptive_rate_limit {
            guard.dynamic_quota_pct = MAX_QUOTA_PCT;
        }
    }

    /// 标记当前是否存在活跃的妙享投屏播放流。
    pub fn set_mirror_streaming(&self, active: bool) {
        self.mirror_streaming.store(active, Ordering::Release);
        if !active {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.mirror_congested_until = None;
        }
    }

    /// 查询当前是否处于妙享投屏播放状态。
    pub fn is_mirror_streaming(&self) -> bool {
        self.mirror_streaming.load(Ordering::Acquire)
    }

    /// 标记当前并发直连是否落入跨频段时分多信道（MCC）模式。
    pub fn set_mcc_time_sliced(&self, time_sliced: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.mcc_time_sliced = time_sliced;
    }

    /// 查询当前是否处于 MCC 时分多信道限速态。
    pub fn is_mcc_time_sliced(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mcc_time_sliced
    }

    /// 最后一个活跃 P2P 关联释放时复位会话级 MCC 限速标记，避免泄漏影响后续局域网互传。
    pub fn reset_p2p_session_state(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.mcc_time_sliced = false;
    }

    /// 应用来自兼容性修正规则的空口占空比上限（百分比）。
    pub fn set_compatibility_airtime_cap(&self, cap_pct: Option<u8>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.compatibility_airtime_cap = cap_pct;
    }

    /// 限速与发送窗口使用相同的排队阈值，所有时间均为微秒。
    pub(crate) fn kcp_queue_inflated(min_rtt_us: u64, srtt_us: u64) -> bool {
        min_rtt_us > 0 && srtt_us > min_rtt_us.saturating_mul(7) / 4 + 1_500
    }

    /// 重传立即上报。无重传时每个交付窗口上报一次扣除有限批处理等待的 RTT，按窗口恢复配额。
    pub fn observe_kcp_stats(
        &self,
        min_rtt_us: u64,
        srtt_us: u64,
        rtx_delta: u64,
        acked_delta: u64,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.settings.adaptive_rate_limit {
            guard.dynamic_quota_pct = MAX_QUOTA_PCT;
            return;
        }

        let total = acked_delta.saturating_add(rtx_delta);
        // 1. 严重突发丢包（>= 5%）：乘性快速降速（0.6x）。
        if total >= 8 && rtx_delta.saturating_mul(100) >= total.saturating_mul(5) {
            let reduced = (u16::from(guard.dynamic_quota_pct) * 60 / 100) as u8;
            guard.dynamic_quota_pct = reduced.clamp(MIN_QUOTA_PCT, IDLE_ADAPTIVE_QUOTA_PCT);
            return;
        }

        // 持续排队时只退不升，避免覆盖更严格的丢包或主网退让。
        if Self::kcp_queue_inflated(min_rtt_us, srtt_us) {
            guard.dynamic_quota_pct = guard.dynamic_quota_pct.min(35);
            return;
        }

        // 轻度排队仍保留上网余量，但不能让一次突发重传永久锁住最低配额。
        let target = if min_rtt_us > 0 && srtt_us > min_rtt_us.saturating_mul(5) / 4 {
            65
        } else {
            IDLE_ADAPTIVE_QUOTA_PCT
        };
        let step = if acked_delta > 0 && rtx_delta == 0 { 5 } else { 0 };
        guard.dynamic_quota_pct = guard.dynamic_quota_pct.saturating_add(step).min(target);
    }

    /// 接收投屏媒体层的 RTP 丢包率（万分比 bps）与重排队列深度反馈，联动压低同机互传配额。
    pub fn observe_mirror_congestion(&self, rtp_loss_bps: u32, reorder_depth: usize) {
        if rtp_loss_bps >= 100 || reorder_depth >= 16 {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.settings.prioritize_mirror {
                guard.mirror_congested_until = Some(Instant::now() + Duration::from_secs(5));
                guard.dynamic_quota_pct = guard.dynamic_quota_pct.min(MIRROR_CONGESTED_CAP_PCT);
            }
        }
    }

    /// 接收主网络保护守卫上报的质量恶化退让系数（百分比）。
    pub fn notify_primary_quality_degraded(&self, factor_pct: u8) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = factor_pct.clamp(MIN_QUOTA_PCT, MAX_QUOTA_PCT);
        guard.dynamic_quota_pct = guard.dynamic_quota_pct.min(clamped);
    }

    /// 返回当前综合生效的互传带宽配额百分比（15..=100）。
    pub fn current_quota_pct(&self) -> u8 {
        let mirror = self.is_mirror_streaming();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.effective_quota_pct(mirror, Instant::now())
    }

    /// 返回供 KCP `BulkStreamController` 约束在途分段上限的推荐水位。
    pub fn recommended_kcp_watermark_cap(&self) -> usize {
        let pct = usize::from(self.current_quota_pct());
        let scaled = MAX_KCP_WATERMARK * pct / 100;
        scaled.clamp(MIN_KCP_WATERMARK, MAX_KCP_WATERMARK)
    }

    /// 返回供 KCP 入站协议层反压使用的推荐接收通告窗口（`wnd`），严禁靠写盘前 sleep 限速。
    pub fn recommended_kcp_receive_window(&self) -> u16 {
        self.kcp_receive_window_with_quota().0
    }

    /// 窗口与配额取自同一次决策，避免并发业务在两次读取间调整配额。
    pub(crate) fn kcp_receive_window_with_quota(&self) -> (u16, u8) {
        let pct = self.current_quota_pct();
        let scaled = (u32::from(MAX_KCP_RECV_WINDOW) * u32::from(pct) / 100) as u16;
        (scaled.clamp(MIN_KCP_RECV_WINDOW, MAX_KCP_RECV_WINDOW), pct)
    }

    /// 为出站发送（KCP 或 Express TCP）申请字节令牌预算，返回需要平滑等待的时长。
    pub fn acquire_outbound_budget(&self, bytes: usize) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        self.acquire_outbound_budget_with_quota(bytes).0
    }

    /// 非空块只扣一次令牌，同时返回该次扣款采用的综合配额百分比。
    pub(crate) fn acquire_outbound_budget_with_quota(&self, bytes: usize) -> (Duration, u8) {
        let mirror = self.is_mirror_streaming();
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let quota = guard.effective_quota_pct(mirror, now);

        // 满载或空闲未受限时零等待，避免引入额外调度开销。
        if quota >= IDLE_ADAPTIVE_QUOTA_PCT
            && !mirror
            && !guard.mcc_time_sliced
            && guard.compatibility_airtime_cap.is_none()
        {
            guard.last_refill = now;
            return (Duration::ZERO, quota);
        }

        let rate_bytes_per_sec = ((BASELINE_REFERENCE_BYTES_PER_SEC * u64::from(quota)) / 100)
            .max(MIN_PACED_BYTES_PER_SEC) as f64;
        let elapsed_secs = now
            .saturating_duration_since(guard.last_refill)
            .as_secs_f64();
        guard.last_refill = now;

        let max_burst = (rate_bytes_per_sec * 0.05).max(64.0 * 1024.0);
        guard.bucket_tokens = (guard.bucket_tokens + elapsed_secs * rate_bytes_per_sec).min(max_burst);
        guard.bucket_tokens -= bytes as f64;

        let wait = if guard.bucket_tokens >= 0.0 {
            Duration::ZERO
        } else {
            let wait_secs = (-guard.bucket_tokens) / rate_bytes_per_sec;
            Duration::from_secs_f64(wait_secs).min(MAX_SINGLE_WAIT)
        };
        (wait, quota)
    }

    /// 返回供 Express TCP 入站流控使用的 `(推荐套接字接收缓冲字节数, 读取节拍微延迟)`。
    pub fn recommended_tcp_recv_window_and_delay(&self) -> (usize, Duration) {
        let pct = self.current_quota_pct();
        if pct >= 80 {
            return (256 * 1024, Duration::ZERO);
        }
        let recv_buf = (256 * 1024 * usize::from(pct) / 100).clamp(32 * 1024, 256 * 1024);
        let delay_ms = if pct <= 25 {
            12
        } else if pct <= 45 {
            6
        } else if pct <= 65 {
            2
        } else {
            0
        };
        (recv_buf, Duration::from_millis(delay_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kcp_rtt_and_loss_signals_drive_closed_loop_quota() {
        let coord = TransferRateCoordinator::new(NetworkAdvancedSettings::default());
        assert_eq!(coord.current_quota_pct(), 85);

        // 轻度排队（1.4x min_rtt）-> 退让至 65%。
        coord.observe_kcp_stats(2_000, 2_800, 0, 50);
        assert_eq!(coord.current_quota_pct(), 65);

        // 高敏竞争（> 1.75x + 1.5ms）-> 退让至 35%。
        coord.observe_kcp_stats(2_000, 6_000, 0, 50);
        assert_eq!(coord.current_quota_pct(), 35);

        // 突发重传 >= 5% -> 乘性降速（0.6x）。
        coord.observe_kcp_stats(2_000, 2_200, 5, 45);
        assert_eq!(coord.current_quota_pct(), 21);

        // 网络恢复后加性爬升。
        coord.observe_kcp_stats(2_000, 2_100, 0, 50);
        assert_eq!(coord.current_quota_pct(), 26);
    }

    #[test]
    fn clean_delivery_recovers_after_loss_without_bypassing_competing_traffic() {
        let coord = TransferRateCoordinator::default();
        for _ in 0..4 {
            coord.observe_kcp_stats(4_000, 8_000, 12, 36);
        }
        assert_eq!(coord.current_quota_pct(), 15);
        coord.observe_kcp_stats(4_000, 18_000, 0, 96);
        coord.observe_kcp_stats(4_000, 6_000, 0, 0);
        coord.observe_kcp_stats(4_000, 6_000, 1, 95);
        assert_eq!(coord.current_quota_pct(), 15);

        coord.observe_kcp_stats(4_000, 6_000, 0, 96);
        assert_eq!(coord.current_quota_pct(), 20);
        for _ in 0..16 {
            coord.observe_kcp_stats(4_000, 6_000, 0, 96);
        }
        assert_eq!(coord.current_quota_pct(), 65);
        coord.set_mcc_time_sliced(true);
        assert_eq!(coord.current_quota_pct(), 55);
        coord.set_mirror_streaming(true);
        coord.observe_mirror_congestion(150, 0);
        for _ in 0..16 {
            coord.observe_kcp_stats(4_000, 4_100, 0, 96);
        }
        assert_eq!(coord.current_quota_pct(), 20);
        coord.set_compatibility_airtime_cap(Some(18));
        assert_eq!(coord.current_quota_pct(), 18);
    }

    #[test]
    fn mirror_streaming_and_mcc_cap_watermark_and_recv_window() {
        let coord = TransferRateCoordinator::new(NetworkAdvancedSettings::default());
        let idle_wm = coord.recommended_kcp_watermark_cap();
        let idle_wnd = coord.recommended_kcp_receive_window();

        coord.set_mirror_streaming(true);
        assert!(coord.is_mirror_streaming());
        assert!(coord.current_quota_pct() <= 30);
        assert!(coord.recommended_kcp_watermark_cap() < idle_wm);
        assert!(coord.recommended_kcp_receive_window() < idle_wnd);
        assert!(coord.recommended_kcp_receive_window() >= 64);

        coord.observe_mirror_congestion(150, 4);
        assert!(coord.current_quota_pct() <= 20);

        let (tcp_buf, tcp_delay) = coord.recommended_tcp_recv_window_and_delay();
        assert!(tcp_buf <= 64 * 1024);
        assert!(tcp_delay > Duration::ZERO);

        // 投屏结束后配额解除投屏上限压制。
        coord.set_mirror_streaming(false);
        coord.set_mcc_time_sliced(true);
        assert!(coord.current_quota_pct() <= 55);
    }

    #[test]
    fn quota_matches_the_budget_and_window_even_when_other_caps_apply() {
        let coord = TransferRateCoordinator::default();
        assert_eq!(coord.acquire_outbound_budget_with_quota(1), (Duration::ZERO, 85));
        coord.set_mcc_time_sliced(true);
        assert_eq!(coord.acquire_outbound_budget_with_quota(1).1, 55);
        coord.set_mirror_streaming(true);
        assert_eq!(coord.kcp_receive_window_with_quota(), (614, 30));
        coord.set_compatibility_airtime_cap(Some(12));
        let (wait, quota) = coord.acquire_outbound_budget_with_quota(1_048_576);
        assert_eq!(quota, 15);
        assert!(wait > Duration::ZERO);
        assert_eq!(coord.kcp_receive_window_with_quota(), (307, quota));
    }

    #[test]
    fn outbound_budget_throttles_when_capped() {
        let coord = TransferRateCoordinator::new(NetworkAdvancedSettings::default());
        assert_eq!(coord.acquire_outbound_budget(65_536), Duration::ZERO);

        coord.set_mirror_streaming(true);
        // 连续消耗超过突发桶容量后应返回非零平滑等待时长且不超过上限。
        let mut waited = Duration::ZERO;
        for _ in 0..32 {
            waited = waited.max(coord.acquire_outbound_budget(65_536));
        }
        assert!(waited > Duration::ZERO);
        assert!(waited <= MAX_SINGLE_WAIT);
    }
}
