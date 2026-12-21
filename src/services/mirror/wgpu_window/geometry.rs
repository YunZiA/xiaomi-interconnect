//! 视频宽高比、窗口布局与圆角几何。

use std::sync::atomic::{AtomicU64, Ordering};

/// 全局递增的投屏窗口序号，用于多设备并发投屏时错开初始窗口坐标，避免多窗口完全重叠。
static MIRROR_WINDOW_CASCADE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn chrome_bar_height_for_window(win_h: f32) -> f32 {
    (win_h * 0.040).round().clamp(42.0, 72.0)
}

pub(super) fn compute_window_size_for_aspect(
    screen_w: u32,
    screen_h: u32,
    video_aspect: f32,
    zoom_scale: f32,
) -> (u32, u32) {
    let aspect = if video_aspect.is_finite() && video_aspect > 0.1 {
        video_aspect
    } else {
        9.0 / 20.0
    };
    let scale = zoom_scale.clamp(0.5, 2.0);
    let eff_screen_w = if screen_w > 0 { screen_w } else { 1920 };
    let eff_screen_h = if screen_h > 0 { screen_h } else { 1080 };

    if aspect > 1.0 {
        // 横屏模式：按屏幕宽度约 58% 计算视频区域宽度，并限制高度不超过屏幕高度 76%
        let max_video_w = ((eff_screen_w as f32) * 0.88).max(720.0);
        let max_video_h = ((eff_screen_h as f32) * 0.76).max(420.0);
        let mut video_w = (((eff_screen_w as f32) * 0.58) * scale)
            .round()
            .clamp(720.0, max_video_w);
        let mut video_h = (video_w / aspect).round().max(320.0);
        if video_h > max_video_h {
            video_h = max_video_h;
            video_w = (video_h * aspect).round();
        }
        // 经过一次不动点迭代使窗口总高对应的 bar_h 与 video_h 严格闭合
        let mut bar_h = chrome_bar_height_for_window(video_h + 96.0);
        let win_h = (video_h + bar_h * 2.0).round() as u32;
        bar_h = chrome_bar_height_for_window(win_h as f32);
        let final_win_h = (video_h + bar_h * 2.0).round().max(404.0) as u32;
        let final_win_w = (video_w.round() as u32).saturating_add(4).max(640);
        (final_win_w, final_win_h)
    } else {
        // 竖屏模式：按屏幕高度约 82% 计算窗口总高，再由视频区高度推导窗口宽度
        let max_win_h = ((eff_screen_h as f32) * 0.92).max(860.0) as u32;
        let win_h =
            (((eff_screen_h as f32) * 0.82 * scale).round() as u32).clamp(780, max_win_h.min(1880));
        let bar_h = chrome_bar_height_for_window(win_h as f32) as u32;
        let video_h = win_h.saturating_sub(bar_h * 2).max(600);
        let video_w = ((video_h as f32 * aspect).round() as u32).max(340);
        let win_w = video_w + 4;
        (win_w, win_h)
    }
}

pub(super) fn compute_initial_window_geometry(
    screen_w: u32,
    screen_h: u32,
    initial_aspect: f32,
) -> (u32, u32, i32, i32) {
    let slot = (MIRROR_WINDOW_CASCADE_SEQ.fetch_add(1, Ordering::Relaxed) % 5) as i32;
    let offset_x = slot * 56;
    let offset_y = slot * 36;
    let (win_w, win_h) = compute_window_size_for_aspect(screen_w, screen_h, initial_aspect, 1.0);
    if screen_w == 0 || screen_h == 0 {
        return (win_w, win_h, 160 + offset_x, 80 + offset_y);
    }
    let base_x = ((screen_w.saturating_sub(win_w)) / 2) as i32;
    let base_y = ((screen_h.saturating_sub(win_h)) / 2) as i32;
    let max_x = screen_w.saturating_sub(win_w) as i32;
    let max_y = screen_h.saturating_sub(win_h) as i32;
    let x = (base_x + offset_x).clamp(0, max_x.max(0));
    let y = (base_y + offset_y).clamp(0, max_y.max(0));
    (win_w, win_h, x, y)
}
