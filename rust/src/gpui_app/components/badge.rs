use gpui::{Div, ParentElement, SharedString, Styled, div, px, rgb, rgba};

use super::tokens::{accent_tint_bg, channel_badge_bg};
use crate::gpui_app::theme::ThemePalette;

/// Transport channel pill badge (`Wi-Fi + 蓝牙` / `蓝牙`) in Xiaomi Blue tint.
pub fn ui_channel_badge(label: impl Into<SharedString>, palette: ThemePalette) -> Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_2()
        .py(px(1.5))
        .rounded_full()
        .bg(channel_badge_bg(palette))
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(rgb(0x3478F6))
        .child(label.into())
}

/// Device screen status pill (`● 屏幕已点亮` in soft green when `is_on`, muted gray when off).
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
            rgba(0x34C7591A)
        } else {
            palette.surface_subtle.into()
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
                    rgb(0x28CD41).into()
                } else {
                    palette.text_muted
                }),
        )
        .child(
            div()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if is_on {
                    rgb(0x249E44).into()
                } else {
                    palette.text_muted
                })
                .child(label.into()),
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PillTone {
    Accent,
    Success,
    Muted,
}

pub fn ui_status_pill(
    label: impl Into<SharedString>,
    tone: PillTone,
    palette: ThemePalette,
) -> Div {
    let (bg_col, fg_col): (gpui::Hsla, gpui::Hsla) = match tone {
        PillTone::Accent => (accent_tint_bg(palette), rgb(0x3478F6).into()),
        PillTone::Success => (palette.connected_bg, palette.connected),
        PillTone::Muted => (palette.surface_subtle.into(), palette.text_muted),
    };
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
        .text_color(fg_col)
        .child(label.into())
}
