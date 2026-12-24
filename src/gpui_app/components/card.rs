use crate::gpui_app::components::tokens::{
    FONT_BODY_SM, FONT_CAPTION, FONT_MD, FONT_TITLE, RADIUS_CARD, RADIUS_CARD_LG,
};
use gpui::{div, img, prelude::*, px, Div, ImageSource, SharedString};

use super::{tokens::card_bg, RECORD_ICON_PX};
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
        .debug_selector(|| "empty-state-card".into())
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

/// 文件图标在相同的正方形区域内等比缩放，保证文件夹和文档的正文起点一致。
pub fn ui_file_icon_box(icon_path: impl Into<ImageSource>) -> Div {
    div()
        .size(px(RECORD_ICON_PX))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            img(icon_path)
                .size(px(30.0))
                .object_fit(gpui::ObjectFit::Contain),
        )
}
