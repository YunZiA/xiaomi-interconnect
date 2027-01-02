//! 视频宽高比、窗口布局与圆角几何。

use std::sync::atomic::{AtomicU64, Ordering};

/// 全局递增的投屏窗口序号，用于多设备并发投屏时错开初始窗口坐标，避免多窗口完全重叠。
static MIRROR_WINDOW_CASCADE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn chrome_bar_height_for_window(win_h: f32) -> f32 {
    (win_h * 0.040).round().clamp(42.0, 72.0)
}

/// 三端统一的视频左右外壳描边留白（物理像素），与 `mirror.wgsl` 的 `sx0 = vx0 - 2.0` 严格对齐。
pub(super) fn video_side_inset() -> f32 {
    2.0
}

/// 按上下栏与左右描边留白等比居中，返回客户区物理像素坐标和尺寸。
/// `native_titlebar_height` 为 0 时，上下栏同高。
pub(super) fn video_rect_for_window(
    [win_w, win_h]: [f32; 2],
    video_aspect: f32,
    native_titlebar_height: f32,
) -> [f32; 4] {
    let win_w = win_w.max(1.0);
    let bar_h = chrome_bar_height_for_window(win_h);
    let top_h = if native_titlebar_height > 0.0 {
        native_titlebar_height
    } else {
        bar_h
    };
    let avail_w = (win_w - video_side_inset() * 2.0).max(1.0);
    let avail_h = (win_h - top_h - bar_h).max(1.0);
    let (vw, vh) = if avail_w / avail_h > video_aspect {
        (avail_h * video_aspect, avail_h)
    } else {
        (avail_w, avail_w / video_aspect)
    };
    let vx0 = (win_w - vw) * 0.5;
    let vy0 = top_h + (avail_h - vh) * 0.5;
    [vx0, vy0, vw.max(1.0), vh.max(1.0)]
}

/// 自绘顶栏的绘制与命中共用比例。
/// 常规三键左侧占 92 + 15 像素、右侧窗口键占 92 + 15 像素（含间隔约 220 像素）；
/// 锁屏态额外展示快捷解锁键时左侧扩至 126 + 15 像素（含间隔约 256 像素），避免窄窗口按键重叠。
pub(super) fn toolbar_scale(
    win_w: f32,
    bar_h: f32,
    rect: [f32; 4],
    show_unlock: bool,
) -> f32 {
    let left = (rect[0] - video_side_inset()).max(0.0);
    let right = (rect[0] + rect[2] + video_side_inset()).min(win_w);
    let shell_width = (right - left).max(1.0);
    let min_width = if show_unlock { 256.0 } else { 220.0 };
    (bar_h / 42.0).clamp(1.0, 2.2).min(shell_width / min_width)
}

/// 计算给定逻辑窗口高度对应的顶部与底部装饰栏逻辑高度，严格匹配渲染器物理像素公式。
fn chrome_heights_logical(
    win_h_logical: f32,
    backing_scale: f32,
    native_titlebar_logical: f32,
) -> (f32, f32) {
    let bottom = chrome_bar_height_for_window(win_h_logical * backing_scale) / backing_scale;
    let top = if native_titlebar_logical.is_finite() && native_titlebar_logical > 0.0 {
        native_titlebar_logical
    } else {
        bottom
    };
    (top, bottom)
}

/// 按显示器可用区域、视频宽高比、缩放倍率、DPI 缩放因子与原生标题栏逻辑高度计算窗口逻辑尺寸。
///
/// 保证渲染器按物理像素扣除顶部标题栏、底部导航栏与左右边距后，剩余画布与 `video_aspect` 紧密贴合。
pub(super) fn compute_window_size_for_display(
    screen_w: u32,
    screen_h: u32,
    video_aspect: f32,
    zoom_scale: f32,
    backing_scale: f32,
    native_titlebar_logical: f32,
) -> (u32, u32) {
    let aspect = if video_aspect.is_finite() && video_aspect > 0.1 {
        video_aspect
    } else {
        9.0 / 20.0
    };
    let scale = zoom_scale.clamp(0.5, 2.0);
    let backing = if backing_scale.is_finite() && backing_scale > 0.25 {
        backing_scale
    } else {
        1.0
    };
    let eff_screen_w = if screen_w > 0 { screen_w } else { 1920 };
    let eff_screen_h = if screen_h > 0 { screen_h } else { 1080 };
    let pad_x_total = 2.0 * video_side_inset() / backing;

    if aspect > 1.0 {
        // 横屏模式：按屏幕宽度约 51% 计算视频区域宽度，并限制高度不超过屏幕高度 72%
        let max_video_w = ((eff_screen_w as f32) * 0.86).max(320.0);
        let max_video_h = ((eff_screen_h as f32) * 0.72).max(240.0);
        let min_video_w = 560.0_f32.min(max_video_w);
        let mut video_w = (((eff_screen_w as f32) * 0.51) * scale)
            .round()
            .clamp(min_video_w, max_video_w);
        let mut video_h = (video_w / aspect).round().max(240.0);
        if video_h > max_video_h {
            video_h = max_video_h;
            video_w = (video_h * aspect).round();
        }
        // 经过两次不动点迭代使窗口总高对应的顶部/底部装饰栏与 video_h 严格闭合
        let (top0, bottom0) =
            chrome_heights_logical(video_h + 64.0, backing, native_titlebar_logical);
        let est_win_h = (video_h + top0 + bottom0).round();
        let (top_h, bottom_h) =
            chrome_heights_logical(est_win_h, backing, native_titlebar_logical);
        let final_win_h = (video_h + top_h + bottom_h).round().max(320.0) as u32;
        let final_win_w = (video_w + pad_x_total).round().max(480.0) as u32;
        (final_win_w, final_win_h)
    } else {
        // 竖屏模式：按屏幕高度约 82% 计算窗口总高，再由视频区高度推导窗口宽度
        let max_win_h = ((eff_screen_h as f32) * 0.92).round().clamp(480.0, 1880.0) as u32;
        let min_win_h = 540_u32.min(max_win_h);
        let win_h = (((eff_screen_h as f32) * 0.82 * scale).round() as u32)
            .clamp(min_win_h, max_win_h);
        let (top_h, bottom_h) =
            chrome_heights_logical(win_h as f32, backing, native_titlebar_logical);
        let video_h = ((win_h as f32) - top_h - bottom_h).max(360.0);
        let video_w = (video_h * aspect).round().max(240.0);
        let win_w = (video_w + pad_x_total).round() as u32;
        (win_w, win_h)
    }
}

pub(super) fn compute_window_size_for_aspect(
    screen_w: u32,
    screen_h: u32,
    video_aspect: f32,
    zoom_scale: f32,
) -> (u32, u32) {
    compute_window_size_for_display(screen_w, screen_h, video_aspect, zoom_scale, 1.0, 0.0)
}

/// 按显示器参数计算新投屏窗口的初始逻辑尺寸与居中错开坐标。
pub(super) fn compute_initial_window_geometry_for_display(
    screen_w: u32,
    screen_h: u32,
    initial_aspect: f32,
    backing_scale: f32,
    native_titlebar_logical: f32,
) -> (u32, u32, i32, i32) {
    let slot = (MIRROR_WINDOW_CASCADE_SEQ.fetch_add(1, Ordering::Relaxed) % 5) as i32;
    let offset_x = slot * 56;
    let offset_y = slot * 36;
    let (win_w, win_h) = compute_window_size_for_display(
        screen_w,
        screen_h,
        initial_aspect,
        1.0,
        backing_scale,
        native_titlebar_logical,
    );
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

pub(super) fn compute_initial_window_geometry(
    screen_w: u32,
    screen_h: u32,
    initial_aspect: f32,
) -> (u32, u32, i32, i32) {
    compute_initial_window_geometry_for_display(screen_w, screen_h, initial_aspect, 1.0, 0.0)
}

/// 解码出首帧后以实际画面宽高比为准，避免过期协议比例在帧间把窗口切回旧方向。
pub(super) fn resolve_protocol_video_aspect(
    current_aspect: f32,
    has_decoded_video: bool,
    protocol_aspect: Option<f32>,
) -> f32 {
    if has_decoded_video {
        current_aspect
    } else {
        protocol_aspect.unwrap_or(current_aspect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_aspect_seeds_geometry_before_first_frame() {
        let aspect = resolve_protocol_video_aspect(9.0 / 20.0, false, Some(16.0 / 9.0));
        assert!((aspect - 16.0 / 9.0).abs() < f32::EPSILON);
    }

    #[test]
    fn protocol_aspect_does_not_override_decoded_frame_orientation() {
        let aspect = resolve_protocol_video_aspect(16.0 / 9.0, true, Some(9.0 / 20.0));
        assert!((aspect - 16.0 / 9.0).abs() < f32::EPSILON);
    }

    #[test]
    fn side_inset_is_uniform_without_dead_gutter() {
        assert_eq!(video_side_inset(), 2.0);
        for aspect in [1200.0 / 2670.0, 2670.0 / 1200.0] {
            let (win_w, win_h) = compute_window_size_for_aspect(1920, 1080, aspect, 1.0);
            let bar_h = chrome_bar_height_for_window(win_h as f32);
            let avail_w = (win_w as f32) - 2.0 * video_side_inset();
            let avail_h = (win_h as f32) - 2.0 * bar_h;
            let fitted_w = (avail_h * aspect).min(avail_w);
            assert!(
                (avail_w - fitted_w).abs() <= 1.5,
                "aspect {aspect:.4}: 窗口宽 {win_w} 扣除 4px 描边后应紧贴视频宽 {fitted_w:.1}"
            );
        }
    }
}
