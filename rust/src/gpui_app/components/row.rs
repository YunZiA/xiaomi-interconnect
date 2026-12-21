use gpui::{Div, ParentElement, Styled, div, prelude::*, px, rgb};

use super::tokens::row_divider_color;
use crate::gpui_app::theme::ThemePalette;

/// Key-value metadata row with optional bottom border divider.
pub fn ui_kv_row(label: &str, value: &str, palette: ThemePalette, last: bool) -> Div {
    let div_col = row_divider_color(palette);
    div()
        .w_full()
        .py_3p5()
        .min_h(px(54.0))
        .when(!last, |s| s.border_b_1().border_color(div_col))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(px(14.5))
                .text_color(if palette.is_dark {
                    rgb(0xF5F5F7)
                } else {
                    rgb(0x1D1D1F)
                })
                .child(label.to_owned()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .text_size(px(13.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(rgb(0x8E8E93))
                        .child(value.to_owned()),
                ),
        )
}
