use std::path::PathBuf;

use gpui::{Div, ParentElement, SharedString, Styled, div, img, prelude::*, px};

use super::tokens::{card_bg, icon_container_bg};
use crate::gpui_app::theme::ThemePalette;

/// Grouped settings / KV card container (`rounded: 14px`, horizontal padding `20px`).
pub fn ui_grouped_card(palette: ThemePalette) -> Div {
    div()
        .w_full()
        .px_5()
        .rounded(px(14.0))
        .bg(card_bg(palette))
        .flex()
        .flex_col()
}

/// Centered empty-state placeholder card with primary title and secondary hint.
pub fn ui_empty_state_card(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    compact: bool,
    palette: ThemePalette,
) -> Div {
    div()
        .w_full()
        .when(compact, |d| d.py_10())
        .when(!compact, |d| d.py_12())
        .px_6()
        .rounded(px(14.0))
        .bg(card_bg(palette))
        .flex()
        .flex_col()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .text_size(px(if compact { 13.5 } else { 15.0 }))
                .font_weight(if compact {
                    gpui::FontWeight::MEDIUM
                } else {
                    gpui::FontWeight::BOLD
                })
                .text_color(if compact {
                    palette.text_secondary
                } else {
                    palette.text_primary
                })
                .child(title.into()),
        )
        .child(
            div()
                .text_size(px(if compact { 12.0 } else { 12.5 }))
                .text_color(if compact {
                    palette.text_muted
                } else {
                    palette.text_secondary
                })
                .child(subtitle.into()),
        )
}

/// Rounded icon container box (`42×42px` default) for file-type or capability icons.
pub fn ui_file_icon_box(icon_path: PathBuf, palette: ThemePalette) -> Div {
    div()
        .w(px(42.0))
        .h(px(42.0))
        .rounded(px(10.0))
        .bg(icon_container_bg(palette))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            img(icon_path)
                .w(px(28.0))
                .h(px(32.0))
                .object_fit(gpui::ObjectFit::Contain),
        )
}
