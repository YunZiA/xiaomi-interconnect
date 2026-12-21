use gpui::{Div, ParentElement, SharedString, Styled, div, px, relative, rgb};

use crate::gpui_app::theme::ThemePalette;

/// Section header label used above grouped cards in Control Center and subpages.
pub fn ui_section_label(title: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .pl_0p5()
        .mb_1p5()
        .whitespace_nowrap()
        .text_size(px(12.5))
        .text_color(if palette.is_dark {
            rgb(0x8E8E93)
        } else {
            rgb(0x8C8C8C)
        })
        .child(title.into())
}

/// Bold section title (`13.0px`) used in main workspace views (`可投送设备`, `互传传输与记录`).
pub fn ui_section_title(title: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .whitespace_nowrap()
        .text_size(px(13.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(palette.text_secondary)
        .child(title.into())
}

/// Horizontal progress bar (`4px` height, rounded full) with percentage fill.
pub fn ui_progress_bar(pct: u32, palette: ThemePalette) -> Div {
    div()
        .w_full()
        .h(px(4.0))
        .rounded_full()
        .bg(palette.surface_subtle)
        .overflow_hidden()
        .child(
            div()
                .w(relative((pct.max(8) as f32 / 100.0).clamp(0.08, 1.0)))
                .h_full()
                .rounded_full()
                .bg(rgb(0x3478F6)),
        )
}
