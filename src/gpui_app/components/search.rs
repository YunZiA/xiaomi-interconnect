//! 搜索输入栏原语：页面持有输入 Entity 和筛选逻辑，组件仅提供布局与鼠标事件边界。

use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_SM, RADIUS_CONTROL, RADIUS_MD};
use gpui::{
    App, ClickEvent, Div, ElementId, Entity, InteractiveElement, MouseButton, ParentElement,
    Stateful, StatefulInteractiveElement, Styled, Window, div, px, svg,
};

use crate::gpui_app::theme::ThemePalette;
use super::text_input::TextInput;

#[derive(Clone, Copy)]
pub(crate) enum SearchBoxSize {
    Compact,
    Standard,
}

/// 返回可继续设置宽度或附加清空按钮的搜索容器，输入状态始终归调用方所有。
pub(crate) fn ui_search_box(
    input: Entity<TextInput>,
    size: SearchBoxSize,
    palette: ThemePalette,
) -> Div {
    let (height, radius, icon, font) = match size {
        SearchBoxSize::Compact => (28.0, RADIUS_CONTROL, 13.0, FONT_BODY_SM),
        SearchBoxSize::Standard => (30.0, RADIUS_MD, 13.5, FONT_BODY_COMPACT),
    };
    let shell = div()
        .h(px(height))
        .px_2p5()
        .rounded(px(radius))
        .bg(palette.input_bg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .items_center();
    let shell = match size {
        SearchBoxSize::Compact => shell.gap_1p5(),
        SearchBoxSize::Standard => shell.gap_2(),
    };
    shell
        .child(svg().path("icons/search.svg").size(px(icon)).flex_shrink_0().text_color(palette.text_muted))
        .child(div().flex_1().min_w_0().overflow_hidden().text_size(px(font)).text_color(palette.text_primary).child(input))
}

pub(crate) fn ui_search_clear_button(
    id: impl Into<ElementId>,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(18.0))
        .h(px(18.0))
        .rounded(px(RADIUS_CONTROL))
        .cursor_pointer()
        .hover(move |s| s.bg(palette.surface_subtle))
        .on_click(on_click)
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path("icons/close.svg")
                .size(px(12.0))
                .text_color(palette.text_muted),
        )
}
