use gpui::{Div, ParentElement, SharedString, Styled, div, px};

use super::tokens::FONT_XS;
use crate::gpui_app::theme::ThemePalette;

/// 设备屏幕状态胶囊（亮屏使用连接态柔和绿色，息屏使用弱化灰底）。
pub fn ui_screen_state_badge(
    label: impl Into<SharedString>,
    is_on: bool,
    palette: ThemePalette,
) -> Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_2()
        .py(px(1.5))
        .rounded_full()
        .bg(if is_on {
            palette.connected_bg
        } else {
            palette.surface_subtle
        })
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .w(px(5.5))
                .h(px(5.5))
                .rounded_full()
                .bg(if is_on {
                    palette.connected
                } else {
                    palette.text_muted
                }),
        )
        .child(
            div()
                .whitespace_nowrap()
                .text_size(px(FONT_XS))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if is_on {
                    palette.connected
                } else {
                    palette.text_muted
                })
                .child(label.into()),
        )
}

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
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.danger)
        .child(label.into())
}
