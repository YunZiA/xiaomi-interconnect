//! 面板和横排共用按显示帧采样的缓动。每次开始手势都能直接接管上一帧的位置。

use gpui::{App, Window};
use std::time::{Duration, Instant};

pub(super) struct Snap {
    start: Instant,
    from: f32,
    pub(super) target: f32,
}

impl Snap {
    pub(super) fn new(from: f32, target: f32, delay: Duration, cx: &App) -> Self {
        Self {
            start: cx.background_executor().now() + delay,
            from,
            target,
        }
    }

    /// 返回剩余距离的比例。到达终点后由调用方切换布局，不再请求重绘。
    pub(super) fn remaining(&self, window: &Window, cx: &App) -> f32 {
        let now = cx.background_executor().now();
        let remaining = if now < self.start {
            1.
        } else if cx.reduce_motion() {
            0.
        } else {
            (1. - (now - self.start).as_secs_f32() / 0.18)
                .max(0.)
                .powi(3)
        };
        if remaining > 0. {
            window.request_animation_frame();
        }
        remaining
    }

    pub(super) fn position(&self, remaining: f32) -> f32 {
        self.target + (self.from - self.target) * remaining
    }
}
