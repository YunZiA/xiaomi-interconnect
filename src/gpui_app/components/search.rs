//! 各页面共用搜索栏与清空操作，查询和滚动位置由页面订阅输入事件后更新。

use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_MD, PAGE_CONTROL_HEIGHT_PX};
use gpui::{
    div, prelude::*, px, svg, App, Div, Entity, InteractiveElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled,
};

use super::text_input::TextInput;
use crate::gpui_app::theme::ThemePalette;

/// 清空与手动删去全部文字一样派发一次 `TextInputEvent::Changed`，页面无需再次查询。
pub(crate) fn ui_search_box(input: &Entity<TextInput>, palette: ThemePalette, cx: &App) -> Div {
    search_box(input, palette, cx, 16.0, FONT_BODY_COMPACT).bg(palette.list_control)
}

/// 双栏编辑器中的搜索框与相邻圆形操作等高，保留共用的清空事件和命中区域。
pub(crate) fn editor_search_box(input: &Entity<TextInput>, palette: ThemePalette, cx: &App) -> Div {
    search_box(input, palette, cx, 19.0, FONT_MD)
}

fn search_box(
    input: &Entity<TextInput>,
    palette: ThemePalette,
    cx: &App,
    icon_size: f32,
    font_size: f32,
) -> Div {
    div()
        .debug_selector(|| "page-search".into())
        .h(px(PAGE_CONTROL_HEIGHT_PX))
        .px_3()
        .rounded_full()
        .bg(palette.input_bg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .items_center()
        .gap_1p5()
        .child(
            svg()
                .path("icons/search.svg")
                .size(px(icon_size))
                .flex_shrink_0()
                .text_color(palette.text_muted),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_size(px(font_size))
                .text_color(palette.text_primary)
                .child(input.clone()),
        )
        .when(!input.read(cx).text().is_empty(), |row| {
            let input = input.clone();
            row.child(
                div()
                    .id(("search-clear", input.entity_id()))
                    .debug_selector(|| "page-search-clear".into())
                    .size(px(18.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .cursor_pointer()
                    .hover(move |s| s.bg(palette.surface_subtle))
                    .on_click(move |_, _, cx| input.update(cx, |input, cx| input.clear(cx)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path("icons/close.svg")
                            .size(px(12.0))
                            .text_color(palette.text_muted),
                    ),
            )
        })
}
