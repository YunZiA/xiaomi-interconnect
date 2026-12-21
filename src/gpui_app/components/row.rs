use gpui::{Div, ParentElement, Styled, div, prelude::*, px};

use super::tokens::{FONT_MD, row_divider_color};
use crate::gpui_app::theme::ThemePalette;

/// 键值信息展示行，非末行自动绘制底部分隔线。
pub fn ui_kv_row(label: &str, value: &str, palette: ThemePalette, last: bool) -> Div {
    let div_col = row_divider_color(palette);
    div()
        .w_full()
        .py_2p5()
        .min_h(px(42.0))
        .when(!last, |s| s.border_b_1().border_color(div_col))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(px(FONT_MD))
                .text_color(palette.text_primary)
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
                        .text_size(px(13.0))
                        .text_color(palette.text_secondary)
                        .child(value.to_owned()),
                ),
        )
}
