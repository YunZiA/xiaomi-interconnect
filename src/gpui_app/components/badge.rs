use gpui::{Div, ParentElement, SharedString, Styled, div, px};

use super::tokens::{FONT_XS, accent_tint_bg, channel_badge_bg};
use crate::gpui_app::theme::ThemePalette;

/// 传输通道胶囊徽章（`Wi-Fi + 蓝牙` / `蓝牙`），统一取澎湃蓝语义色。
pub fn ui_channel_badge(label: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_2()
        .py(px(1.5))
        .rounded_full()
        .bg(channel_badge_bg(palette))
        .text_size(px(FONT_XS))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.accent)
        .child(label.into())
}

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

pub fn ui_status_pill(label: impl Into<SharedString>, palette: ThemePalette) -> Div {
    let bg_col = accent_tint_bg(palette);
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(26.0))
        .px_3()
        .rounded_full()
        .bg(bg_col)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(palette.accent)
        .child(label.into())
}
