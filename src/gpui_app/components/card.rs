use crate::gpui_app::components::tokens::{FONT_BODY_SM, FONT_CAPTION, FONT_MD, FONT_TITLE, RADIUS_CARD, RADIUS_CARD_LG};
use gpui::{Div, ImageSource, ParentElement, SharedString, Styled, div, img, prelude::*, px};

use super::tokens::card_bg;
use crate::gpui_app::theme::ThemePalette;

/// 分组设置项与键值信息卡片容器（圆角 `12px`，左右内边距 `16px`）。
pub fn ui_grouped_card(palette: ThemePalette) -> Div {
    div()
        .w_full()
        .px_4()
        .rounded(px(RADIUS_CARD))
        .bg(card_bg(palette))
        .flex()
        .flex_col()
}

/// 居中空状态占位卡片；当 `subtitle` 为空字符串时不渲染空行，确保主标题视觉垂直居中。
pub fn ui_empty_state_card(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    compact: bool,
    palette: ThemePalette,
) -> Div {
    let subtitle_str: SharedString = subtitle.into();
    let has_subtitle = !subtitle_str.trim().is_empty();
    div()
        .w_full()
        .when(compact, |d| d.py_10())
        .when(!compact, |d| d.py_12())
        .px_6()
        .rounded(px(RADIUS_CARD_LG))
        .bg(card_bg(palette))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .when(has_subtitle, |d| d.gap_1p5())
        .child(
            div()
                .text_size(px(if compact { FONT_MD } else { FONT_TITLE }))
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
        .when(has_subtitle, |d| {
            d.child(
                div()
                    .text_size(px(if compact { FONT_CAPTION } else { FONT_BODY_SM }))
                    .text_color(if compact {
                        palette.text_muted
                    } else {
                        palette.text_secondary
                    })
                    .child(subtitle_str),
            )
        })
}

/// 文件类型或能力图标容器（`36×36px`）。
pub fn ui_file_icon_box(icon_path: impl Into<ImageSource>, _palette: ThemePalette) -> Div {
    div()
        .w(px(36.0))
        .h(px(36.0))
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
