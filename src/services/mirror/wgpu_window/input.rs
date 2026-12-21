//! 控制栏命中测试、动画与手势处理；实际会话控制由适配器完成。

use super::geometry::chrome_bar_height_for_window;
use super::session_control::{MirrorWindowControl, MirrorSessionContext};
use std::sync::Arc;
use crate::services::mirror::protocol::command_type;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChromeAction {
    None,
    Redraw,
    StartWindowDrag,
    CloseWindow,
    MinimizeWindow,
    ToggleZoom,
    TogglePin,
}

pub(super) struct MirrorInputHandler {
    pub(super) control: MirrorWindowControl,
    left_down_in_video: bool,
    pub(super) pressed_id: i32,
    pub(super) hover_id: i32,
    hovering_chrome: bool,
    chrome_visible_until: Instant,
    pub(super) chrome_anim: f32,
    chrome_vel: f32,
    last_anim_tick: Instant,
    last_motion_sent: Instant,
}

impl MirrorInputHandler {
    pub(super) fn new(source_ip: impl Into<String>, context: Arc<MirrorSessionContext>) -> Self {
        let now = Instant::now();
        Self {
            control: MirrorWindowControl::new(source_ip, context),
            left_down_in_video: false,
            pressed_id: -1,
            hover_id: -1,
            hovering_chrome: false,
            // 启动后前 2.2s 展示顶部与底部控制栏，随后自动平滑收起
            chrome_visible_until: now + Duration::from_millis(2200),
            chrome_anim: 1.0,
            chrome_vel: 0.0,
            last_anim_tick: now,
            last_motion_sent: now,
        }
    }

    /// 围绕 video_rect 的控制栏命中区域：
    /// - 10：右上关闭
    /// - 11：右上最小化
    /// - 12：右上缩放
    /// - 20：左上刷新 IDR
    /// - 21：左上置顶
    /// - 30：顶部可拖动区域
    /// - 0..=2：底部导航栏（最近任务、主页、返回）
    /// - -1：视频区域
    fn hit_test_chrome_with_rect(
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> i32 {
        let bar_h = chrome_bar_height_for_window(win_h);
        let s = (bar_h / 42.0).clamp(1.0, 2.2);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let sx0 = (vx0 - 2.0).max(0.0);
        let sx1 = (vx0 + vw + 2.0).min(win_w);
        let sw = (sx1 - sx0).max(1.0);
        let sy0 = (vy0 - bar_h).max(0.0);
        let sy1 = (vy0 + vh + bar_h).min(win_h);

        if y >= sy0 && y < vy0 && x >= sx0 && x <= sx1 {
            let local_y = y - sy0;
            let cy = (vy0 - sy0) * 0.52;
            let hit_r = 12.5 * s;
            // 左侧工具按钮：置顶（21）位于 sx0 + 24*s，刷新（20）位于 sx0 + 58*s，声音（22）位于 sx0 + 92*s
            if (x - (sx0 + 24.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 21;
            }
            if (x - (sx0 + 58.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 20;
            }
            if (x - (sx0 + 92.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 22;
            }
            // 右侧窗口控制：最小化（11）、缩放（12）、关闭（10）。
            if ((x - (sx1 - 92.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 11;
            }
            if ((x - (sx1 - 58.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 12;
            }
            if ((x - (sx1 - 24.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 10;
            }
            return 30;
        }
        let bottom_y0 = vy0 + vh;
        if y >= bottom_y0 && y <= sy1 && x >= sx0 && x <= sx1 {
            let third = (sw / 3.0).max(1.0);
            return (((x - sx0) / third).floor() as i32).clamp(0, 2);
        }
        -1
    }

    fn hit_test_chrome(x: f32, y: f32, win_w: f32, win_h: f32) -> i32 {
        let bar_h = chrome_bar_height_for_window(win_h);
        let rect = [
            2.0,
            bar_h,
            (win_w - 4.0).max(1.0),
            (win_h - bar_h * 2.0).max(1.0),
        ];
        Self::hit_test_chrome_with_rect(x, y, win_w, win_h, rect)
    }

    pub(super) fn hit_test_nav_bar(x: f32, y: f32, win_w: f32, win_h: f32) -> i32 {
        let id = Self::hit_test_chrome(x, y, win_w, win_h);
        if (0..=2).contains(&id) {
            id
        } else {
            -1
        }
    }

    pub(super) fn on_pointer_move(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> bool {
        let bar_h = chrome_bar_height_for_window(win_h);
        let prev_hover = self.hover_id;
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let sx0 = (vx0 - 2.0).max(0.0);
        let sx1 = (vx0 + vw + 2.0).min(win_w);
        let sy0 = (vy0 - bar_h).max(0.0);
        let sy1 = (vy0 + vh + bar_h).min(win_h);

        let in_x = x >= sx0 && x <= sx1;
        let in_top = in_x && y >= sy0 && y <= vy0 + 18.0;
        let in_bottom = in_x && y >= (vy0 + vh - 18.0).max(vy0) && y <= sy1;
        let was_hovering = self.hovering_chrome;
        self.hovering_chrome = in_top || in_bottom;
        if self.hovering_chrome || was_hovering {
            // 离开上下控制栏后保留 850ms 缓冲时间。
            self.chrome_visible_until = Instant::now() + Duration::from_millis(850);
        }

        let raw_hit = if self.chrome_anim > 0.25 {
            Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect)
        } else {
            -1
        };
        self.hover_id = if raw_hit == 30 { -1 } else { raw_hit };
        if self.left_down_in_video && self.last_motion_sent.elapsed() >= Duration::from_millis(4) {
            self.last_motion_sent = Instant::now();
            self.control.send_finger_event(2, x, y, video_rect);
        }
        prev_hover != self.hover_id || was_hovering != self.hovering_chrome
    }
    pub(super) fn on_pointer_leave(&mut self) -> bool {
        let prev_hover = self.hover_id;
        self.hover_id = -1;
        if self.hovering_chrome {
            self.hovering_chrome = false;
            // 指针离开窗口后保留 650ms 缓冲时间。
            self.chrome_visible_until = Instant::now() + Duration::from_millis(650);
        }
        prev_hover != -1
    }

    pub(super) fn tick_animation(&mut self) -> bool {
        let now = Instant::now();
        let should_show =
            self.hovering_chrome || self.pressed_id >= 0 || now < self.chrome_visible_until;
        let target = if should_show { 1.0f32 } else { 0.0f32 };
        if (self.chrome_anim - target).abs() < 0.0015 && self.chrome_vel.abs() < 0.015 {
            self.chrome_vel = 0.0;
            self.last_anim_tick = now;
            if self.chrome_anim != target {
                self.chrome_anim = target;
                return true;
            }
            return false;
        }
        let raw_dt = now.duration_since(self.last_anim_tick);
        if raw_dt < Duration::from_millis(8) {
            return false;
        }
        let dt = raw_dt.as_secs_f32().clamp(0.0, 0.033);
        self.last_anim_tick = now;

        // 临界阻尼弹簧：F = omega^2 * (target - x) - 2 * omega * v
        let omega = if should_show { 20.0f32 } else { 15.0f32 };
        let accel = omega * omega * (target - self.chrome_anim) - 2.0 * omega * self.chrome_vel;
        self.chrome_vel += accel * dt;
        self.chrome_anim = (self.chrome_anim + self.chrome_vel * dt).clamp(0.0, 1.0);
        if (self.chrome_anim <= 0.0 && !should_show) || (self.chrome_anim >= 1.0 && should_show) {
            self.chrome_vel = 0.0;
        }
        true
    }
    pub(super) fn on_left_down(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
        let hit = Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect);
        if hit == 30 {
            return ChromeAction::StartWindowDrag;
        }
        if hit >= 0 {
            self.pressed_id = hit;
            return ChromeAction::Redraw;
        }
        self.left_down_in_video = true;
        self.last_motion_sent = Instant::now();
        self.control.send_finger_event(0, x, y, video_rect);
        ChromeAction::None
    }

    pub(super) fn on_left_up(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
        if self.pressed_id >= 0 {
            let released = Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect);
            let clicked = self.pressed_id;
            self.pressed_id = -1;
            if released == clicked {
                match clicked {
                    // 底部导航栏从左至右：最近任务、主页、返回。
                    0 => self.control.send_android_command(command_type::MENU),
                    1 => self.control.send_android_command(command_type::HOME),
                    2 => self.control.send_android_command(command_type::BACK),
                    10 => return ChromeAction::CloseWindow,
                    11 => return ChromeAction::MinimizeWindow,
                    12 => return ChromeAction::ToggleZoom,
                    20 => self.control.request_idr_keyframe(),
                    21 => return ChromeAction::TogglePin,
                    22 => self.control.toggle_audio_routing(),
                    _ => {}
                }
            }
            return ChromeAction::Redraw;
        }
        if self.left_down_in_video {
            self.left_down_in_video = false;
            self.control.send_finger_event(1, x, y, video_rect);
        }
        ChromeAction::None
    }
}
