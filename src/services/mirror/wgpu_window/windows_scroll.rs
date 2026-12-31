//! 将 Win32 滚轮增量合并成一根手指的连续滑动。由窗口循环推进，避免阻塞消息分发。

use super::session_control::MirrorWindowControl;
use std::time::{Duration, Instant};

// WM_MOUSEWHEEL 的 WHEEL_DELTA 为 120，高精度设备可分多次报告一格。
const WHEEL_DELTA: i32 = 120;
const STEPS_PER_NOTCH: i32 = 4;
const MAX_NOTCHES: i32 = 4;
// 每格约为屏高的 3%，在子进程中按视频区域等比换算，无需猜测手机分辨率。
const NOTCH_FRACTION: f32 = 1.0 / 32.0;
const STEP_INTERVAL: Duration = Duration::from_millis(12);
const SETTLE: Duration = Duration::from_millis(60);

#[derive(Default)]
pub(super) struct WheelScroll {
    remainder: i32,
    swipe: Option<Swipe>,
}

struct Swipe {
    /// 整个手势固定使用按下时的客户区坐标和视频矩形，单位为物理像素。
    x: f32,
    y: f32,
    rect: [f32; 4],
    steps: i32,
    next: Instant,
    settling: bool,
}

impl WheelScroll {
    pub(super) fn push(
        &mut self,
        delta: i16,
        point: [f32; 2],
        rect: [f32; 4],
        now: Instant,
        control: &MirrorWindowControl,
    ) {
        self.remainder += i32::from(delta);
        let notches = self.remainder / WHEEL_DELTA;
        self.remainder %= WHEEL_DELTA;
        if notches == 0 {
            return;
        }
        if self.swipe.as_ref().is_some_and(|swipe| {
            let target = swipe.y + notches.signum() as f32 * rect[3] * NOTCH_FRACTION;
            swipe.rect != rect || !(rect[1]..rect[1] + rect[3]).contains(&target)
        }) {
            // 持续滚动抵达画面边缘后从鼠标处重新起步，不能一直把移动钳在同一点。
            self.release(3, control);
        }
        let swipe = self.swipe.get_or_insert_with(|| {
            let margin = rect[3] * NOTCH_FRACTION * notches.abs().min(MAX_NOTCHES) as f32;
            let y = if notches > 0 {
                point[1].min(rect[1] + rect[3] - margin)
            } else {
                point[1].max(rect[1] + margin)
            };
            control.send_finger_event(0, point[0], y, rect);
            Swipe {
                x: point[0],
                y,
                rect,
                steps: 0,
                next: now + STEP_INTERVAL,
                settling: false,
            }
        });
        // 快速换向时丢弃旧方向的积压，最多保留四格待发送的位移。
        if swipe.steps.signum() != notches.signum() {
            swipe.steps = 0;
        }
        if swipe.settling {
            swipe.next = swipe.next.min(now + STEP_INTERVAL);
            swipe.settling = false;
        }
        let limit = STEPS_PER_NOTCH * MAX_NOTCHES;
        swipe.steps = (swipe.steps + notches * STEPS_PER_NOTCH).clamp(-limit, limit);
    }

    /// 每轮至多发送一次，渲染延迟后不补发挤在同一时刻的移动事件。
    pub(super) fn tick(&mut self, now: Instant, control: &MirrorWindowControl) {
        let Some(swipe) = &mut self.swipe else {
            return;
        };
        if now < swipe.next {
            return;
        }
        if swipe.steps == 0 && !swipe.settling {
            self.release(1, control);
            return;
        }
        if swipe.settling {
            // 抬起前交付静止采样，降低手机将最后一次移动识别为快速甩动的概率。
            swipe.settling = false;
            swipe.next = now + STEP_INTERVAL;
        } else {
            let direction = swipe.steps.signum();
            swipe.steps -= direction;
            let [_, top, _, height] = swipe.rect;
            let step = height * NOTCH_FRACTION / STEPS_PER_NOTCH as f32;
            let y = swipe.y + direction as f32 * step;
            swipe.y = y.clamp(top, top + height);
            if swipe.y != y {
                swipe.steps = 0;
            }
            swipe.settling = swipe.steps == 0;
            swipe.next = now
                + if swipe.settling {
                    SETTLE
                } else {
                    STEP_INTERVAL
                };
        }
        control.send_finger_event(2, swipe.x, swipe.y, swipe.rect);
    }

    /// 真实按键、失焦、尺寸变化或退出时归还触点，清除当前窗口的零散增量。
    pub(super) fn finish(&mut self, control: &MirrorWindowControl) {
        self.remainder = 0;
        // 中断可能正好落在 DOWN 与第一次 MOVE 之间，此时 UP 会被当成点击。
        self.release(3, control);
    }

    fn release(&mut self, action: i32, control: &MirrorWindowControl) {
        if let Some(swipe) = self.swipe.take() {
            control.send_finger_event(action, swipe.x, swipe.y, swipe.rect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::wgpu_window::{
        MirrorWindowBackend, RemoteDisplayState, RemoteMirrorBridge, WindowEvent,
    };
    use std::sync::mpsc::{channel, Receiver};

    const RECT: [f32; 4] = [16.0, 48.0, 320.0, 640.0];
    const POINT: [f32; 2] = [40.0, 208.0];

    fn fixture() -> (MirrorWindowControl, Receiver<WindowEvent>) {
        let (tx, rx) = channel();
        let bridge = RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: None,
                audio_enabled: false,
                corner_radii_cfg: None,
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
            },
            tx,
        );
        let control = MirrorWindowControl::new("fixture", MirrorWindowBackend::Remote(bridge));
        (control, rx)
    }

    fn finger(action: i32, y: f32) -> WindowEvent {
        WindowEvent::Finger {
            action,
            x: POINT[0],
            y,
            video_rect: RECT,
        }
    }

    #[test]
    fn fractional_wheel_reports_produce_one_paced_swipe_with_a_stationary_tail() {
        let (control, rx) = fixture();
        let mut wheel = WheelScroll::default();
        let mut now = Instant::now();
        for delta in [30, 30, -30, 60] {
            wheel.push(delta, POINT, RECT, now, &control);
        }
        assert!(rx.try_recv().is_err());
        wheel.push(30, POINT, RECT, now, &control);
        assert_eq!(rx.try_recv().unwrap(), finger(0, 208.0));
        for y in [213.0, 218.0, 223.0, 228.0] {
            now += STEP_INTERVAL;
            wheel.tick(now, &control);
            assert_eq!(rx.try_recv().unwrap(), finger(2, y));
            wheel.tick(now, &control);
            assert!(rx.try_recv().is_err());
        }
        wheel.tick(now + SETTLE, &control);
        assert_eq!(rx.try_recv().unwrap(), finger(2, 228.0));
        wheel.tick(now + SETTLE + STEP_INTERVAL, &control);
        assert_eq!(rx.try_recv().unwrap(), finger(1, 228.0));
        wheel.finish(&control);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn multi_notch_reverse_and_interrupt_do_not_queue_stale_moves() {
        let (control, rx) = fixture();
        let mut wheel = WheelScroll::default();
        let mut now = Instant::now();
        wheel.push(-240, POINT, RECT, now, &control);
        assert_eq!(rx.try_recv().unwrap(), finger(0, 208.0));
        for step in 1..=8 {
            now += STEP_INTERVAL;
            wheel.tick(now, &control);
            assert_eq!(rx.try_recv().unwrap(), finger(2, 208.0 - step as f32 * 5.0));
        }
        wheel.push(i16::MIN, POINT, RECT, now, &control);
        assert_eq!(wheel.swipe.as_ref().unwrap().steps, -16);
        wheel.push(180, POINT, RECT, now, &control);
        wheel.tick(now + Duration::from_secs(1), &control);
        assert_eq!(rx.try_recv().unwrap(), finger(2, 173.0));
        wheel.finish(&control);
        assert_eq!(rx.try_recv().unwrap(), finger(3, 173.0));
        wheel.tick(now + Duration::from_secs(2), &control);
        assert!(rx.try_recv().is_err());
        assert_eq!(wheel.remainder, 0);
    }

    #[test]
    fn focus_loss_before_first_move_cancels_instead_of_tapping() {
        let (control, rx) = fixture();
        let mut wheel = WheelScroll::default();
        let now = Instant::now();
        wheel.push(120, POINT, RECT, now, &control);
        wheel.finish(&control);
        wheel.tick(now + STEP_INTERVAL, &control);
        assert_eq!(rx.try_recv().unwrap(), finger(0, 208.0));
        assert_eq!(rx.try_recv().unwrap(), finger(3, 208.0));
        assert!(rx.try_recv().is_err());
    }
}
