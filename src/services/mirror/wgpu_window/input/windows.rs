//! Win32 无边框透明壳的客户区与八向缩放命中测试。
//!
//! 窗口外缘与圆角曲线提供八向缩放热区（`WM_NCHITTEST`），其余区域交由客户区处理：
//! 画面圆角内转发手机触控，可见按钮触发控制操作，空白外壳区域用于拖窗。

use super::{chrome_bar_height_for_window, MirrorInputHandler};

/// Win32 非客户区缩放命中结果，与 `HT*` 常量一一对应，便于跨平台单元测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum Win32ResizeHit {
    Client,
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

fn inside_round_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> bool {
    if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
        return false;
    }
    let dx = (r - x.min(w - x)).max(0.0);
    let dy = (r - y.min(h - y)).max(0.0);
    dx * dx + dy * dy <= r * r
}

/// 与 `mirror.wgsl` 的 `sd_rounded_box` 一致的有符号距离函数，负数在圆角矩形内部。
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let r = r.min(hx).min(hy).max(0.0);
    let qx = (px - cx).abs() - hx + r;
    let qy = (py - cy).abs() - hy + r;
    qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - r
}

impl MirrorInputHandler {
    /// Win32 `WM_NCHITTEST` 八向缩放边缘与圆角命中测试（客户区物理像素坐标）。
    ///
    /// 最大化时一律返回 `Client`；控制栏展开时紧贴自绘外壳边界，收起时紧贴视频圆角边界，
    /// 且显式避开全部可见控制栏与底部导航栏按钮。
    pub(in super::super) fn windows_nchittest(
        &self,
        x: f32,
        y: f32,
        size: [f32; 2],
        rect: [f32; 4],
        radii: [f32; 4],
        is_maximized: bool,
    ) -> Win32ResizeHit {
        let [win_w, win_h] = size;
        let [left, top, width, height] = rect;
        if is_maximized || win_w <= 1.0 || win_h <= 1.0 || width <= 1.0 || height <= 1.0 {
            return Win32ResizeHit::Client;
        }

        let bar = chrome_bar_height_for_window(win_h);
        let s = (bar / 42.0).clamp(1.0, 2.2);
        let border = (6.0 * s).round();
        let corner = (16.0 * s).round();
        let grab_out = 4.0_f32;

        let chrome_visible = self.chrome_anim > 0.25;
        let sx0 = (left - 2.0).max(0.0);
        let sx1 = (left + width + 2.0).min(win_w);
        let (sy0, sy1, corner_radii) = if chrome_visible {
            let sy0 = (top - bar).max(0.0);
            let sy1 = (top + height + bar).min(win_h);
            let r = ((sx1 - sx0).min(sy1 - sy0) * 0.055).clamp(18.0, 38.0);
            (sy0, sy1, [r; 4])
        } else {
            (top.max(0.0), (top + height).min(win_h), radii)
        };

        let sw = sx1 - sx0;
        let sh = sy1 - sy0;
        if sw <= 2.0 * border || sh <= 2.0 * border {
            return Win32ResizeHit::Client;
        }

        // 仅在可见壳体外扩少量抓取容差范围内响应缩放，避免透明留白区误触发。
        if x < sx0 - grab_out || x > sx1 + grab_out || y < sy0 - grab_out || y > sy1 + grab_out {
            return Win32ResizeHit::Client;
        }

        // 控制栏可见时，缩放热区绝不抢夺顶部工具与窗口按钮的点击；底部导航键主体位于壳体内侧，
        // 不会与最外缘 6px 边/圆角缩放热区重叠。
        if chrome_visible {
            let slide = (1.0 - self.chrome_anim) * bar * 0.58;
            let shell_y = if y < top { y - slide } else { y + slide };
            let chrome_hit = Self::hit_test_chrome_with_rect(
                x,
                shell_y,
                win_w,
                win_h,
                rect,
                0.0,
                self.control.phone_locked(),
            );
            if matches!(chrome_hit, 10..=12 | 20..=23) {
                return Win32ResizeHit::Client;
            }
        }

        let in_left_corner = x <= sx0 + corner;
        let in_right_corner = x >= sx1 - corner;
        let in_top_corner = y <= sy0 + corner;
        let in_bottom_corner = y >= sy1 - corner;

        let cx = sx0 + sw * 0.5;
        let cy = sy0 + sh * 0.5;
        let hx = sw * 0.5;
        let hy = sh * 0.5;

        // 四角优先：命中角部方盒且落在圆角外侧或沿圆角曲线向内 `border` 像素内时返回斜向缩放。
        if in_top_corner && in_left_corner {
            if sd_rounded_box(x, y, cx, cy, hx, hy, corner_radii[0]) >= -border {
                return Win32ResizeHit::TopLeft;
            }
        } else if in_top_corner && in_right_corner {
            if sd_rounded_box(x, y, cx, cy, hx, hy, corner_radii[1]) >= -border {
                return Win32ResizeHit::TopRight;
            }
        } else if in_bottom_corner && in_left_corner {
            if sd_rounded_box(x, y, cx, cy, hx, hy, corner_radii[2]) >= -border {
                return Win32ResizeHit::BottomLeft;
            }
        } else if in_bottom_corner && in_right_corner {
            if sd_rounded_box(x, y, cx, cy, hx, hy, corner_radii[3]) >= -border {
                return Win32ResizeHit::BottomRight;
            }
        }

        // 四边次之：在可见外壳直边范围内按 `border` 厚度判定。
        if x <= sx0 + border {
            Win32ResizeHit::Left
        } else if x >= sx1 - border {
            Win32ResizeHit::Right
        } else if y <= sy0 + border {
            Win32ResizeHit::Top
        } else if y >= sy1 - border {
            Win32ResizeHit::Bottom
        } else {
            Win32ResizeHit::Client
        }
    }

    /// 复用控制栏按钮编号，30 表示拖窗，只有 -1 能发给手机。尺寸、坐标和半径均为物理像素。
    pub(in super::super) fn windows_target(
        &self,
        x: f32,
        y: f32,
        size: [f32; 2],
        rect: [f32; 4],
        radii: [f32; 4],
    ) -> i32 {
        let [left, top, width, height] = rect;
        let dx = x - left;
        let dy = y - top;
        if (0.0..height).contains(&dy) {
            // 与 mirror.wgsl 的 sd_rounded_box4 一致，顺序为左上、右上、左下、右下。
            let corner = usize::from(dx > width * 0.5) + 2 * usize::from(dy > height * 0.5);
            return if inside_round_rect(dx, dy, width, height, radii[corner]) {
                -1
            } else {
                30
            };
        }
        if self.chrome_anim <= 0.25 {
            return 30;
        }
        // 逆变换着色器上下栏的滑动偏移，透明圆角不能误触底部导航键。
        let [win_w, win_h] = size;
        let bar = chrome_bar_height_for_window(win_h);
        let slide = (1.0 - self.chrome_anim) * bar * 0.58;
        let shell_y = if y < top { y - slide } else { y + slide };
        let x0 = (left - 2.0).max(0.0);
        let y0 = (top - bar).max(0.0);
        let w = (left + width + 2.0).min(win_w) - x0;
        let h = (top + height + bar).min(win_h) - y0;
        let radius = (w.min(h) * 0.055).clamp(18.0, 38.0);
        if !inside_round_rect(x - x0, shell_y - y0, w, h, radius) {
            return 30;
        }
        Self::hit_test_chrome_with_rect(
            x,
            shell_y,
            win_w,
            win_h,
            rect,
            0.0,
            self.control.phone_locked(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_letterbox_and_clipped_corners_drag_without_stealing_visible_controls() {
        let mut input = MirrorInputHandler::new("fixture", Default::default());
        let target = |input: &MirrorInputHandler, x, y| {
            input.windows_target(
                x,
                y,
                [600.0, 800.0],
                [52.0, 60.0, 496.0, 680.0],
                [32.0, 0.0, 0.0, 32.0],
            )
        };
        for (x, y) in [
            (51.0, 400.0),
            (548.0, 400.0),
            (300.0, 5.0),
            (300.0, 790.0),
            (54.0, 62.0),
            (546.0, 738.0),
            (51.0, 781.0),
        ] {
            assert_eq!(target(&input, x, y), 30);
        }
        assert_eq!(target(&input, 52.0, 400.0), -1);
        assert_eq!(target(&input, 547.0, 60.0), -1);
        assert_eq!(target(&input, 526.0, 40.0), 10);
        assert_eq!(target(&input, 300.0, 760.0), 1);
        input.chrome_anim = 0.5;
        assert_eq!(target(&input, 300.0, 775.0), 30);
        assert_eq!(target(&input, 300.0, 749.0), 1);
        input.chrome_anim = 0.0;
        assert_eq!(target(&input, 526.0, 40.0), 30);
        assert_eq!(target(&input, 300.0, 760.0), 30);
    }

    #[test]
    fn visible_toolbar_buttons_keep_distinct_targets_on_narrow_shells() {
        use super::super::super::geometry::{toolbar_scale, video_rect_for_window};

        let input = MirrorInputHandler::new("fixture", Default::default());
        for size in [
            [220.0, 220.0],
            [220.0, 260.0],
            [220.0, 1800.0],
            [384.0, 890.0],
            [1200.0, 1800.0],
        ] {
            let [w, h] = size;
            let rect = video_rect_for_window(size, 9.0 / 20.0, 0.0);
            let bar = chrome_bar_height_for_window(h);
            let scale = toolbar_scale(w, bar, rect, false);
            let left = rect[0] - 2.0;
            let right = w - left;
            let y = (rect[1] - bar + bar * 0.52).round();
            let radii = [24.0; 4];
            let buttons = [
                (left + 24.0 * scale, 21),
                (left + 58.0 * scale, 20),
                (left + 92.0 * scale, 22),
                (right - 92.0 * scale, 11),
                (right - 58.0 * scale, 12),
                (right - 24.0 * scale, 10),
            ];
            for (center, id) in buttons {
                for dx in [-10.0, 0.0, 10.0] {
                    let x = (center + dx * scale).round();
                    assert_eq!(
                        input.windows_nchittest(x, y, size, rect, radii, false),
                        Win32ResizeHit::Client,
                        "{size:?} x={x} id={id}"
                    );
                    assert_eq!(
                        input.windows_target(x, y, size, rect, radii),
                        id,
                        "{size:?} x={x}"
                    );
                }
            }
            assert_eq!(input.windows_target(w * 0.5, y, size, rect, radii), 30);
        }
    }

    #[test]
    fn windows_nchittest_covers_eight_directions_and_preserves_buttons_and_maximize() {
        let mut input = MirrorInputHandler::new("fixture", Default::default());
        let size = [384.0, 890.0];
        let rect = [2.0, 42.0, 380.0, 806.0];
        let radii = [28.0; 4];
        let hit = |input: &MirrorInputHandler, x: f32, y: f32, maxed: bool| {
            input.windows_nchittest(x, y, size, rect, radii, maxed)
        };

        // 四条直边缩放热区
        assert_eq!(hit(&input, 3.0, 445.0, false), Win32ResizeHit::Left);
        assert_eq!(hit(&input, 381.0, 445.0, false), Win32ResizeHit::Right);
        assert_eq!(hit(&input, 192.0, 3.0, false), Win32ResizeHit::Top);
        assert_eq!(hit(&input, 192.0, 887.0, false), Win32ResizeHit::Bottom);

        // 四个圆角斜边热区（含圆角外缘与曲线内侧 6px）
        assert_eq!(hit(&input, 8.0, 8.0, false), Win32ResizeHit::TopLeft);
        assert_eq!(hit(&input, 376.0, 8.0, false), Win32ResizeHit::TopRight);
        assert_eq!(hit(&input, 8.0, 882.0, false), Win32ResizeHit::BottomLeft);
        assert_eq!(
            hit(&input, 376.0, 882.0, false),
            Win32ResizeHit::BottomRight
        );

        // 顶部 6 个按钮与底部 3 个导航键均归客户区，不被缩放热区抢占
        for bx in [24.0, 58.0, 92.0, 292.0, 326.0, 360.0] {
            assert_eq!(hit(&input, bx, 22.0, false), Win32ResizeHit::Client);
        }
        for bx in [64.0, 192.0, 320.0] {
            assert_eq!(hit(&input, bx, 868.0, false), Win32ResizeHit::Client);
        }
        // 视频主体和顶栏空白拖窗区归客户区
        assert_eq!(hit(&input, 192.0, 445.0, false), Win32ResizeHit::Client);
        assert_eq!(hit(&input, 192.0, 22.0, false), Win32ResizeHit::Client);

        // 最大化状态下全区域返回 Client
        assert_eq!(hit(&input, 2.0, 2.0, true), Win32ResizeHit::Client);
        assert_eq!(hit(&input, 192.0, 2.0, true), Win32ResizeHit::Client);

        // 控制栏收起后，缩放顶/底边收缩至视频区域边缘
        input.chrome_anim = 0.0;
        assert_eq!(hit(&input, 192.0, 3.0, false), Win32ResizeHit::Client);
        assert_eq!(hit(&input, 192.0, 44.0, false), Win32ResizeHit::Top);
        assert_eq!(hit(&input, 192.0, 846.0, false), Win32ResizeHit::Bottom);
        assert_eq!(hit(&input, 10.0, 50.0, false), Win32ResizeHit::TopLeft);
    }

    #[test]
    fn windows_nchittest_tracks_visible_shell_edges_when_letterboxed() {
        let input = MirrorInputHandler::new("fixture", Default::default());
        let size = [600.0, 800.0];
        let rect = [102.0, 42.0, 396.0, 716.0];
        let radii = [24.0; 4];

        // 远离可见壳体的透明留白不触发缩放
        assert_eq!(
            input.windows_nchittest(20.0, 400.0, size, rect, radii, false),
            Win32ResizeHit::Client
        );
        // 贴近可见壳体左右边（sx0=100, sx1=500）触发左右缩放
        assert_eq!(
            input.windows_nchittest(102.0, 400.0, size, rect, radii, false),
            Win32ResizeHit::Left
        );
        assert_eq!(
            input.windows_nchittest(498.0, 400.0, size, rect, radii, false),
            Win32ResizeHit::Right
        );
    }
}
