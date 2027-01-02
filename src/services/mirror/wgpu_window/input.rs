//! 控制栏命中测试、动画与手势处理；实际会话控制由适配器完成。

use super::geometry::chrome_bar_height_for_window;
use super::session_control::{MirrorWindowBackend, MirrorWindowControl};
use crate::services::mirror::protocol::command_type;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "windows", test))]
mod windows;
#[cfg(target_os = "windows")]
pub(super) use windows::Win32ResizeHit;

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
    /// 与渲染器同步的原生标题栏高度，单位为物理像素，0 表示自绘窗口键。
    pub(super) native_titlebar_height: f32,
    chrome_vel: f32,
    last_anim_tick: Instant,
    last_motion_sent: Instant,
}

#[derive(Default)]
pub(super) struct Utf16InputAssembler {
    pending_high_surrogate: Option<u16>,
}

impl Utf16InputAssembler {
    pub(super) fn push(&mut self, unit: u16) -> Option<String> {
        const REPLACEMENT: char = '\u{FFFD}';
        if (0xD800..=0xDBFF).contains(&unit) {
            let had_pending = self.pending_high_surrogate.replace(unit).is_some();
            return had_pending.then(|| REPLACEMENT.to_string());
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            return Some(match self.pending_high_surrogate.take() {
                Some(high) => {
                    let scalar =
                        0x1_0000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                    char::from_u32(scalar).unwrap_or(REPLACEMENT).to_string()
                }
                None => REPLACEMENT.to_string(),
            });
        }
        let mut text = String::new();
        if self.pending_high_surrogate.take().is_some() {
            text.push(REPLACEMENT);
        }
        text.push(char::from_u32(u32::from(unit)).unwrap_or(REPLACEMENT));
        Some(text)
    }

    pub(super) fn reset(&mut self) {
        self.pending_high_surrogate = None;
    }
}

impl MirrorInputHandler {
    pub(super) fn new(source_ip: impl Into<String>, context: MirrorWindowBackend) -> Self {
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
            native_titlebar_height: 0.0,
            chrome_vel: 0.0,
            last_anim_tick: now,
            last_motion_sent: now,
        }
    }

    pub(super) fn on_text_input(&self, text: &str) {
        if !text.is_empty() {
            self.control.send_text_input(text.to_owned());
        }
    }

    pub(super) fn on_android_key(&self, code: u32, meta_info: u32) {
        self.control.send_android_key(code, meta_info);
    }

    /// 围绕 video_rect 的控制栏命中区域：
    /// - 10：右上关闭
    /// - 11：右上最小化
    /// - 12：右上缩放
    /// - 20、21、22：刷新 IDR、置顶、声音，原生标题栏靠右，其余靠左
    /// - 23：锁屏态快捷解锁按钮（仅 `show_unlock == true` 时可见且可命中）
    /// - 30：可拖动区域
    /// - 0..=2：底部导航栏（最近任务、主页、返回）
    /// - -1：视频区域
    fn hit_test_chrome_with_rect(
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
        native_titlebar_height: f32,
        show_unlock: bool,
    ) -> i32 {
        let bar_h = chrome_bar_height_for_window(win_h);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let sx0 = (vx0 - 2.0).max(0.0);
        let sx1 = (vx0 + vw + 2.0).min(win_w);
        let sw = (sx1 - sx0).max(1.0);
        let sy0 = (vy0 - bar_h).max(0.0);
        let sy1 = (vy0 + vh + bar_h).min(win_h);

        let native = native_titlebar_height > 0.0;
        let in_top = if native {
            y >= 0.0 && y < vy0 && x >= 0.0 && x <= win_w
        } else {
            y >= sy0 && y < vy0 && x >= sx0 && x <= sx1
        };
        if in_top {
            // AppKit 标题栏跨越整个窗口，视频留黑或横竖屏切换时工具仍锚定窗口右上角。
            let (first, cy, scale) = if native {
                let scale = native_titlebar_height / 42.0;
                (win_w - 92.0 * scale, native_titlebar_height * 0.5, scale)
            } else {
                let scale = super::geometry::toolbar_scale(win_w, bar_h, video_rect, show_unlock);
                (sx0 + 24.0 * scale, sy0 + (vy0 - sy0) * 0.52, scale)
            };
            if show_unlock {
                let unlock_offset = if native { -34.0 } else { 102.0 };
                if (x - (first + unlock_offset * scale)).abs() <= 15.0 * scale
                    && (y - cy).abs() <= 13.0 * scale
                {
                    return 23;
                }
            }
            for (offset, id) in [(0.0, 21), (34.0, 20), (68.0, 22)] {
                if (x - (first + offset * scale)).abs() <= 15.0 * scale
                    && (y - cy).abs() <= 13.0 * scale
                {
                    return id;
                }
            }
            if native {
                return 30;
            }
            let hit_r = 12.5 * scale;
            // 右侧窗口控制：最小化（11）、缩放（12）、关闭（10）。
            for (offset, id) in [(92.0, 11), (58.0, 12), (24.0, 10)] {
                if (x - (sx1 - offset * scale)).hypot(y - cy) <= hit_r {
                    return id;
                }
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
        Self::hit_test_chrome_with_rect(x, y, win_w, win_h, rect, 0.0, false)
    }

    fn pointer_target(&self, x: f32, y: f32, win_w: f32, win_h: f32, video_rect: [f32; 4]) -> i32 {
        // 悬停与松键只比较按钮，按下时另用渲染器最后一帧的圆角判定是否发给手机。
        #[cfg(target_os = "windows")]
        return self.windows_target(x, y, [win_w, win_h], video_rect, [0.0; 4]);
        #[cfg(not(target_os = "windows"))]
        Self::hit_test_chrome_with_rect(
            x,
            y,
            win_w,
            win_h,
            video_rect,
            self.native_titlebar_height,
            self.control.phone_locked(),
        )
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
        let in_top = if self.native_titlebar_height > 0.0 {
            y >= 0.0 && y <= vy0 + 18.0
        } else {
            in_x && y >= sy0 && y <= vy0 + 18.0
        };
        let in_bottom = in_x && y >= (vy0 + vh - 18.0).max(vy0) && y <= sy1;
        let was_hovering = self.hovering_chrome;
        self.hovering_chrome = in_top || in_bottom;
        if self.hovering_chrome || was_hovering {
            // 离开上下控制栏后保留 850ms 缓冲时间。
            self.chrome_visible_until = Instant::now() + Duration::from_millis(850);
        }

        let raw_hit = if self.chrome_anim > 0.25 {
            self.pointer_target(x, y, win_w, win_h, video_rect)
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
        // 手机处于锁屏态时保持顶栏可见，方便用户直接点击快捷解锁按钮；解锁后自动恢复收起。
        let should_show = self.hovering_chrome
            || self.pressed_id >= 0
            || now < self.chrome_visible_until
            || self.control.phone_locked();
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
    #[cfg(not(target_os = "windows"))]
    pub(super) fn on_left_down(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
        let hit = self.pointer_target(x, y, win_w, win_h, video_rect);
        self.on_target_down(hit, x, y, video_rect)
    }

    pub(super) fn on_target_down(
        &mut self,
        hit: i32,
        x: f32,
        y: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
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

    /// Win32 被其他窗口夺走鼠标捕获后收不到松键消息，取消手指且不触发按钮。
    #[cfg(any(target_os = "windows", test))]
    pub(super) fn cancel_press(&mut self, video_rect: [f32; 4]) {
        self.pressed_id = -1;
        if std::mem::take(&mut self.left_down_in_video) {
            // Android ACTION_CANCEL 只终止手势，坐标不参与点击判定。
            self.control
                .send_finger_event(3, video_rect[0], video_rect[1], video_rect);
        }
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
            let released = self.pointer_target(x, y, win_w, win_h, video_rect);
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
                    23 => self.control.request_phone_unlock(),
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

#[cfg(test)]
mod tests {
    use super::MirrorInputHandler;
    use crate::services::mirror::wgpu_window::session_control::{
        MirrorWindowBackend, RemoteDisplayState, RemoteMirrorBridge,
    };
    use crate::services::mirror::window_ipc::WindowEvent;

    #[test]
    fn native_titlebar_anchors_tools_to_window_and_leaves_window_controls_to_appkit() {
        for scale in [1.0, 2.0] {
            let hit = |x: f32, y: f32| {
                MirrorInputHandler::hit_test_chrome_with_rect(
                    x * scale,
                    y * scale,
                    480.0 * scale,
                    600.0 * scale,
                    [100.0, 64.0, 280.0, 460.0].map(|v| v * scale),
                    30.0 * scale,
                    false,
                )
            };
            assert_eq!(hit(414.0, 15.0), 21);
            assert_eq!(hit(439.0, 15.0), 20);
            assert_eq!(hit(463.0, 15.0), 22);
            assert_eq!(hit(24.0, 15.0), 30);
            assert_eq!(hit(240.0, 15.0), 30);
            assert_eq!(hit(240.0, 64.0), -1);
            assert_eq!(hit(240.0, 540.0), 1);
            for x in 0..480 {
                assert!(!matches!(hit(x as f32, 15.0), 10..=12));
            }
        }
    }

    #[test]
    fn committed_text_and_edit_keys_are_forwarded_without_losing_unicode() {
        let (tx, rx) = std::sync::mpsc::channel();
        let input = MirrorInputHandler::new(
            "fixture",
            MirrorWindowBackend::Remote(RemoteMirrorBridge::new(
                RemoteDisplayState {
                    aspect: None,
                    audio_enabled: true,
                    corner_radii_cfg: None,
                    phone_locked: false,
                    unlock_in_progress: false,
                    focus_generation: 0,
                },
                tx,
            )),
        );

        input.on_text_input("");
        assert!(rx.try_recv().is_err());
        input.on_text_input("中文🙂");
        assert_eq!(
            rx.try_recv().ok(),
            Some(WindowEvent::TextInput {
                text: "中文🙂".into(),
            })
        );
        input.on_android_key(67, 0);
        assert_eq!(
            rx.try_recv().ok(),
            Some(WindowEvent::AndroidKey {
                code: 67,
                meta_info: 0,
            })
        );
        input.on_android_key(66, 0);
        assert_eq!(
            rx.try_recv().ok(),
            Some(WindowEvent::AndroidKey {
                code: 66,
                meta_info: 0,
            })
        );
    }

    #[test]
    fn utf16_input_assembler_keeps_surrogate_pairs_and_recovers_from_invalid_sequences() {
        let mut assembler = super::Utf16InputAssembler::default();
        assert_eq!(assembler.push(0xD83D), None);
        assert_eq!(assembler.push(0xDE42).as_deref(), Some("🙂"));
        assert_eq!(assembler.push(0xD800), None);
        assert_eq!(assembler.push(b'A' as u16).as_deref(), Some("\u{FFFD}A"));
        assert_eq!(assembler.push(0xDC00).as_deref(), Some("\u{FFFD}"));
        assembler.push(0xD800);
        assembler.reset();
        assert_eq!(assembler.push(b'B' as u16).as_deref(), Some("B"));
    }

    #[test]
    fn custom_titlebar_keeps_window_controls_and_tools_aligned_to_video() {
        let hit = |x| {
            MirrorInputHandler::hit_test_chrome_with_rect(
                x,
                40.0,
                600.0,
                800.0,
                [52.0, 60.0, 496.0, 680.0],
                0.0,
                false,
            )
        };
        assert_eq!([74.0, 108.0, 142.0].map(hit), [21, 20, 22]);
        assert_eq!([458.0, 492.0, 526.0].map(hit), [11, 12, 10]);
        assert_eq!(hit(300.0), 30);
    }

    #[test]
    fn quick_unlock_button_hits_only_when_locked_and_never_overlaps_on_narrow_shell() {
        // 原生标题栏（macOS）：锁定态按钮 23 位于置顶键 21 左侧 34 * scale，不影响 21/20/22 位置。
        let native_unlocked = |x: f32| {
            MirrorInputHandler::hit_test_chrome_with_rect(
                x,
                15.0,
                480.0,
                600.0,
                [100.0, 64.0, 280.0, 460.0],
                30.0,
                false,
            )
        };
        let native_locked = |x: f32| {
            MirrorInputHandler::hit_test_chrome_with_rect(
                x,
                15.0,
                480.0,
                600.0,
                [100.0, 64.0, 280.0, 460.0],
                30.0,
                true,
            )
        };
        // 30 / 42 * 126 = 90 => 480 - 90 = 390
        assert_eq!(native_unlocked(390.0), 30);
        assert_eq!(native_locked(390.0), 23);
        assert_eq!(native_locked(414.0), 21);

        // 自绘标题栏（Windows/Linux）窄窗口（shell_width = 220px）：按钮 23 与 11 不重叠。
        let narrow_rect = [2.0, 42.0, 216.0, 400.0];
        let narrow_scale = super::super::geometry::toolbar_scale(220.0, 42.0, narrow_rect, true);
        let unlock_x = 126.0 * narrow_scale;
        let min_x = 220.0 - 92.0 * narrow_scale;
        assert!(
            min_x - unlock_x > 25.0 * narrow_scale,
            "窄窗口下解锁键({unlock_x:.1})与最小化键({min_x:.1})不应重叠"
        );
        assert_eq!(
            MirrorInputHandler::hit_test_chrome_with_rect(
                unlock_x,
                22.0,
                220.0,
                484.0,
                narrow_rect,
                0.0,
                true,
            ),
            23
        );
        assert_eq!(
            MirrorInputHandler::hit_test_chrome_with_rect(
                min_x,
                22.0,
                220.0,
                484.0,
                narrow_rect,
                0.0,
                true,
            ),
            11
        );
    }

    #[test]
    fn chrome_stays_visible_while_phone_locked_and_unlock_click_emits_event() {
        use super::super::session_control::{
            MirrorWindowBackend, RemoteDisplayState, RemoteMirrorBridge,
        };
        use crate::services::mirror::window_ipc::WindowEvent;

        let (tx, rx) = std::sync::mpsc::channel();
        let bridge = RemoteMirrorBridge::new(
            RemoteDisplayState {
                aspect: Some(9.0 / 20.0),
                audio_enabled: true,
                corner_radii_cfg: None,
                phone_locked: true,
                unlock_in_progress: false,
                focus_generation: 0,
            },
            tx,
        );
        let mut input = MirrorInputHandler::new("fixture", MirrorWindowBackend::Remote(bridge));
        input.native_titlebar_height = 30.0;
        input.chrome_anim = 0.0;
        input.chrome_visible_until = std::time::Instant::now() - std::time::Duration::from_secs(5);
        input.last_anim_tick = std::time::Instant::now() - std::time::Duration::from_millis(20);
        // 即使不在悬停且超时，锁屏态仍驱动顶栏向 1.0 展开。
        assert!(input.tick_animation());
        assert!(input.chrome_anim > 0.0);

        let rect = [100.0, 64.0, 280.0, 460.0];
        let _ = input.on_target_down(23, 390.0, 15.0, rect);
        let _ = input.on_left_up(390.0, 15.0, 480.0, 600.0, rect);
        assert_eq!(rx.try_recv().ok(), Some(WindowEvent::UnlockPhone));
    }
}
