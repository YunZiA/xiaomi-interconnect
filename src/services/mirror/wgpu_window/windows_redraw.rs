//! Win32 投屏窗口重绘与交换链重建/跳过重试调度器。
//!
//! 将“是否存在尚未呈现的画面”收敛为单一状态源：
//! - `RenderOutcome::Reconfigured` 后立即同步补绘一次，避免交换链刚重建时停留在空白/透明态；
//! - `RenderOutcome::Skipped` 或连续重建仍未成功时保留脏标记并按阶梯退避调度重试，
//!   既保证窗口映射完成或恢复可见后自动补绘，又避免遮挡或最小化期间忙等空转。

use super::renderer::RenderOutcome;
use std::time::{Duration, Instant};

/// 首次跳过或连续重建未呈现后的基础重试间隔（约一帧 60Hz 周期）。
pub(super) const RETRY_BASE_INTERVAL: Duration = Duration::from_millis(16);
/// 连续不可呈现（如窗口被遮挡或最小化）时的最大退避间隔。
pub(super) const RETRY_MAX_INTERVAL: Duration = Duration::from_millis(100);
/// 单次呈现内遇到 `Reconfigured` 时的同步补绘上限，防止异常表面下死循环。
const MAX_IMMEDIATE_RECONFIGURE_RETRIES: u8 = 1;

#[derive(Debug)]
pub(super) struct WindowsRedrawState {
    dirty: bool,
    next_retry_at: Option<Instant>,
    consecutive_misses: u32,
    last_outcome: Option<RenderOutcome>,
}

impl WindowsRedrawState {
    /// 初始标记为待绘制，确保冷启动在真正 `Presented` 前不会遗漏首帧。
    pub(super) fn new() -> Self {
        Self {
            dirty: true,
            next_retry_at: None,
            consecutive_misses: 0,
            last_outcome: None,
        }
    }

    /// 新帧、动画和外观轮询只更新待绘内容。表面不可用时，保留已有重试期限和退避次数。
    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// 显窗、显示配置变化等显式事件可打断退避，立即尝试呈现。
    pub(super) fn request_redraw(&mut self) {
        self.dirty = true;
        self.next_retry_at = None;
        self.consecutive_misses = 0;
    }

    /// 窗口最小化或客户区收缩为 0 等暂时不可绘制场景：保留待重绘标记并退避，避免空转。
    pub(super) fn defer_until_available(&mut self, now: Instant) {
        self.dirty = true;
        self.next_retry_at = Some(now + RETRY_MAX_INTERVAL);
    }

    /// 当前时刻是否应执行渲染呈现。
    pub(super) fn should_render(&self, now: Instant) -> bool {
        self.dirty && self.next_retry_at.is_none_or(|deadline| now >= deadline)
    }

    /// 返回最近一次 `present_with` 的呈现结果；尚未执行任何呈现尝试时为 `None`。
    pub(super) fn last_outcome(&self) -> Option<RenderOutcome> {
        self.last_outcome
    }

    /// 当前是否仍存在尚未成功呈现的待重绘请求（供测试断言）。
    #[cfg(test)]
    pub(super) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// 执行一次受控呈现：若返回 `Reconfigured` 则立即同步补绘一次；
    /// 仍未 `Presented` 时保留脏标记并按 `16ms -> 32ms -> 64ms -> 100ms` 阶梯退避。
    pub(super) fn present_with<F>(&mut self, now: Instant, mut render: F) -> RenderOutcome
    where
        F: FnMut() -> RenderOutcome,
    {
        let mut outcome = render();
        let mut retries = 0u8;
        while outcome == RenderOutcome::Reconfigured && retries < MAX_IMMEDIATE_RECONFIGURE_RETRIES
        {
            retries += 1;
            outcome = render();
        }

        self.last_outcome = Some(outcome);
        match outcome {
            RenderOutcome::Presented => {
                self.dirty = false;
                self.next_retry_at = None;
                self.consecutive_misses = 0;
            }
            RenderOutcome::Skipped | RenderOutcome::Reconfigured => {
                self.dirty = true;
                let shift = self.consecutive_misses.min(3);
                let delay = RETRY_BASE_INTERVAL
                    .saturating_mul(1u32 << shift)
                    .min(RETRY_MAX_INTERVAL);
                self.consecutive_misses = self.consecutive_misses.saturating_add(1);
                self.next_retry_at = Some(now + delay);
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn initial_state_requires_render_and_clears_after_present() {
        let t0 = Instant::now();
        let mut state = WindowsRedrawState::new();
        assert!(state.is_dirty());
        assert_eq!(state.last_outcome(), None);
        assert!(state.should_render(t0));

        let mut calls = 0;
        let outcome = state.present_with(t0, || {
            calls += 1;
            RenderOutcome::Presented
        });
        assert_eq!(outcome, RenderOutcome::Presented);
        assert_eq!(state.last_outcome(), Some(RenderOutcome::Presented));
        assert_eq!(calls, 1);
        assert!(!state.is_dirty());
        assert!(!state.should_render(t0));
    }

    #[test]
    fn reconfigured_triggers_single_immediate_retry_and_presents() {
        let t0 = Instant::now();
        let mut state = WindowsRedrawState::new();
        let mut seq = VecDeque::from([RenderOutcome::Reconfigured, RenderOutcome::Presented]);

        let mut calls = 0;
        let outcome = state.present_with(t0, || {
            calls += 1;
            seq.pop_front().unwrap()
        });
        assert_eq!(outcome, RenderOutcome::Presented);
        assert_eq!(calls, 2);
        assert!(!state.is_dirty());
        assert!(!state.should_render(t0));
    }

    #[test]
    fn repeated_reconfigured_stops_after_bounded_retry_and_schedules_backoff() {
        let t0 = Instant::now();
        let mut state = WindowsRedrawState::new();
        let mut calls = 0;
        let outcome = state.present_with(t0, || {
            calls += 1;
            RenderOutcome::Reconfigured
        });
        assert_eq!(outcome, RenderOutcome::Reconfigured);
        assert_eq!(calls, 2);
        assert!(state.is_dirty());
        assert!(!state.should_render(t0));
        assert!(!state.should_render(t0 + Duration::from_millis(15)));
        assert!(state.should_render(t0 + RETRY_BASE_INTERVAL));
    }

    #[test]
    fn skipped_keeps_dirty_backs_off_without_busy_spin_and_recovers() {
        let mut now = Instant::now();
        let mut state = WindowsRedrawState::new();

        for expected_ms in [16u64, 32, 64, 100, 100] {
            let outcome = state.present_with(now, || RenderOutcome::Skipped);
            assert_eq!(outcome, RenderOutcome::Skipped);
            assert!(state.is_dirty());
            assert!(!state.should_render(now));
            assert!(!state.should_render(now + Duration::from_millis(expected_ms - 1)));
            assert!(state.should_render(now + Duration::from_millis(expected_ms)));
            now += Duration::from_millis(expected_ms);
        }

        let outcome = state.present_with(now, || RenderOutcome::Presented);
        assert_eq!(outcome, RenderOutcome::Presented);
        assert!(!state.is_dirty());
        assert!(!state.should_render(now));

        // 恢复成功后再次遇到 Skipped，退避应从基础间隔重新开始。
        state.request_redraw();
        let outcome = state.present_with(now, || RenderOutcome::Skipped);
        assert_eq!(outcome, RenderOutcome::Skipped);
        assert!(!state.should_render(now + Duration::from_millis(15)));
        assert!(state.should_render(now + RETRY_BASE_INTERVAL));
    }

    #[test]
    fn continuous_content_updates_preserve_skipped_frame_backoff() {
        let start = Instant::now();
        let mut state = WindowsRedrawState::new();
        state.present_with(start, || RenderOutcome::Presented);
        let mut attempts = Vec::new();
        for ms in 0..100 {
            let now = start + Duration::from_millis(ms);
            state.mark_dirty();
            if state.should_render(now) {
                attempts.push(ms);
                state.present_with(now, || RenderOutcome::Skipped);
            }
        }
        assert_eq!(attempts, [0, 16, 48]);
        assert!(state.is_dirty());
        assert!(state.should_render(start + Duration::from_millis(112)));
    }

    #[test]
    fn content_updates_wait_for_restore_when_minimized() {
        let start = Instant::now();
        let mut state = WindowsRedrawState::new();
        state.defer_until_available(start);
        for ms in 1..100 {
            state.mark_dirty();
            assert!(!state.should_render(start + Duration::from_millis(ms)));
        }
        let restored = start + Duration::from_millis(99);
        state.request_redraw();
        assert!(state.should_render(restored));
        state.present_with(restored, || RenderOutcome::Presented);
        assert!(!state.should_render(start + RETRY_MAX_INTERVAL));
    }

    #[test]
    fn explicit_request_redraw_cancels_backoff_for_immediate_repaint() {
        let t0 = Instant::now();
        let mut state = WindowsRedrawState::new();

        assert_eq!(
            state.present_with(t0, || RenderOutcome::Skipped),
            RenderOutcome::Skipped
        );
        let t1 = t0 + Duration::from_millis(1);
        assert!(!state.should_render(t1));

        state.request_redraw();
        assert!(state.should_render(t1));

        // 显式重绘同时重置退避计数，若紧接着再次 Skipped 仍从 16ms 起步。
        assert_eq!(
            state.present_with(t1, || RenderOutcome::Skipped),
            RenderOutcome::Skipped
        );
        assert!(!state.should_render(t1 + Duration::from_millis(15)));
        assert!(state.should_render(t1 + RETRY_BASE_INTERVAL));
    }

    #[test]
    fn defer_until_available_preserves_dirty_for_restore_without_spinning() {
        let t0 = Instant::now();
        let mut state = WindowsRedrawState::new();
        assert_eq!(
            state.present_with(t0, || RenderOutcome::Presented),
            RenderOutcome::Presented
        );

        state.defer_until_available(t0);
        assert!(state.is_dirty());
        assert!(!state.should_render(t0 + Duration::from_millis(50)));
        assert!(state.should_render(t0 + RETRY_MAX_INTERVAL));

        state.request_redraw();
        assert!(state.should_render(t0 + Duration::from_millis(1)));
    }
}
