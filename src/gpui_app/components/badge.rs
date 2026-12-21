use crate::gpui_app::components::tokens::{FONT_CAPTION_COMPACT};
use gpui::{Div, ParentElement, SharedString, Styled, div, px};

use crate::gpui_app::theme::ThemePalette;

/// 失败状态胶囊（`传输失败`），配色取 `palette.danger`。
pub fn ui_danger_pill(label: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(26.0))
        .px_3()
        .rounded_full()
        .bg(palette.danger_bg)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(FONT_CAPTION_COMPACT))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.danger)
        .child(label.into())
}
