use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_CAPTION};
use gpui::{div, px, relative, Div, ParentElement, SharedString, Styled};

use crate::gpui_app::theme::ThemePalette;

/// 设置中心与子页面分组卡片上方的栏目标签（左右内边距 `16px`，与 `ui_grouped_card` 内文字同轴对齐）。
pub fn ui_section_label(title: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .px_4()
        .mb_1p5()
        .whitespace_nowrap()
        .text_size(px(FONT_CAPTION))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.text_secondary)
        .child(title.into())
}

/// 主工作区列表分节加粗标题（`可投送设备`、`互传传输与记录` 等）。
pub fn ui_section_title(title: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .whitespace_nowrap()
        .text_size(px(FONT_BODY_COMPACT))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(palette.text_secondary)
        .child(title.into())
}

/// 进度条填充比例：0% 时保留 1% 可见锚点，其余严格按百分比。
fn progress_ratio(pct: u32) -> f32 {
    if pct == 0 {
        0.01
    } else {
        (pct.min(100) as f32 / 100.0).clamp(0.01, 1.0)
    }
}

/// 水平进度条（`4px` 高，圆角胶囊），填充宽度严格按百分比换算（0% 保留 1% 可见锚点）。
pub fn ui_progress_bar(pct: u32, palette: ThemePalette) -> Div {
    ui_fraction_bar(progress_ratio(pct), palette)
}

/// 按 0 到 1 的实际占比填充。容量等静态读数为零时只显示底轨。
pub(crate) fn ui_fraction_bar(ratio: f32, palette: ThemePalette) -> Div {
    div()
        .w_full()
        .h(px(4.0))
        .rounded_full()
        .bg(palette.progress_track_bg)
        .overflow_hidden()
        .child(
            div()
                .w(relative(ratio.clamp(0.0, 1.0)))
                .h_full()
                .rounded_full()
                .bg(palette.accent_solid),
        )
}

#[cfg(test)]
mod progress_tests {
    use super::progress_ratio;

    #[test]
    fn low_percentages_do_not_collapse() {
        assert!(progress_ratio(7) > progress_ratio(2));
        assert!((progress_ratio(7) - 0.07).abs() < f32::EPSILON);
        assert!((progress_ratio(2) - 0.02).abs() < f32::EPSILON);
        assert!((progress_ratio(50) - 0.5).abs() < f32::EPSILON);
        assert!((progress_ratio(100) - 1.0).abs() < f32::EPSILON);
        // 0% 仍有 1% 的可见锚点，超过 100% 也不会溢出。
        assert!((progress_ratio(0) - 0.01).abs() < f32::EPSILON);
        assert!((progress_ratio(150) - 1.0).abs() < f32::EPSILON);
    }
}
