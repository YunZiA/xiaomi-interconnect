//! 输入框表面：统一底色、字阶和焦点层级；文本编辑和尾部按钮由调用方持有。

use super::tokens::{
    FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM, RADIUS_CARD_SM, RADIUS_CONTROL, RADIUS_MD,
};
use crate::gpui_app::theme::ThemePalette;
use gpui::{div, point, prelude::*, px, BoxShadow, Div, Styled};

pub(crate) enum InputFrameStyle {
    Compact,
    Standard,
    Editor,
    Login { focused: bool },
}

pub(crate) fn ui_input_frame(style: InputFrameStyle, palette: ThemePalette) -> Div {
    match style {
        InputFrameStyle::Compact => div()
            .h(px(28.0))
            .rounded(px(RADIUS_CONTROL))
            .bg(palette.input_bg)
            .flex()
            .items_center()
            .text_size(px(FONT_BODY_SM))
            .text_color(palette.text_primary),
        InputFrameStyle::Standard => div()
            .h(px(30.0))
            .rounded(px(RADIUS_CONTROL))
            .bg(palette.input_bg)
            .flex()
            .items_center()
            .text_size(px(FONT_BODY_COMPACT))
            .text_color(palette.text_primary),
        InputFrameStyle::Editor => div()
            .w_full()
            .px_3()
            .py_2()
            .rounded(px(RADIUS_MD))
            .bg(palette.input_bg)
            .text_size(px(FONT_BODY_LG))
            .text_color(palette.text_primary),
        InputFrameStyle::Login { focused } => div()
            .w_full()
            .h(px(40.0))
            .flex_shrink_0()
            .rounded(px(RADIUS_CARD_SM))
            // 始终保留 1px 边框槽位，未聚焦态在灰底上维持清晰轮廓，聚焦切换不产生抖动。
            .border_1()
            .border_color(if focused {
                palette.accent
            } else {
                palette.border
            })
            .bg(if focused {
                palette.login_input_focus_bg
            } else {
                palette.login_input_bg
            })
            .when(focused, |frame| {
                frame.shadow(vec![BoxShadow {
                    color: palette.login_focus_ring,
                    blur_radius: px(3.0),
                    spread_radius: px(1.5),
                    offset: point(px(0.0), px(0.0)),
                    inset: false,
                }])
            })
            .when(!focused, |frame| {
                frame.hover(move |s| s.bg(palette.login_input_hover_bg))
            })
            .flex()
            .items_center(),
    }
}
