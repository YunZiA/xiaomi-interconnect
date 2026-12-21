//! 通用浮层蒙版、浮层面板容器与单选菜单行原语。

use std::rc::Rc;

use crate::gpui_app::theme::ThemePalette;
use gpui::{
    App, BoxShadow, Div, ElementId, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Stateful, StatefulInteractiveElement, Styled, Window, div, point, prelude::*, px, svg,
};

/// 通用全屏浮层遮罩层：截断底层左/右键点击及滚轮事件，并在按下时关闭浮层。
pub(crate) fn ui_popover_backdrop(
    id: impl Into<ElementId>,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let close = Rc::new(on_close);
    let close_right = Rc::clone(&close);
    div()
        .id(id.into())
        .occlude()
        .absolute()
        .inset_0()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            close(window, cx);
        })
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            close_right(window, cx);
        })
        .on_scroll(|_, _, cx| cx.stop_propagation())
}

/// 通用浮层表面容器：自带 `.occlude()`、阴影、边框与鼠标/滚轮事件隔离，不向背景穿透。
pub(crate) fn ui_popover_surface(
    id: impl Into<ElementId>,
    palette: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .occlude()
        .bg(palette.elevated_bg)
        .border_1()
        .border_color(palette.border)
        .shadow(vec![BoxShadow {
            color: palette.shadow_md,
            blur_radius: px(28.0),
            spread_radius: px(0.0),
            offset: point(px(0.0), px(8.0)),
            inset: false,
        }])
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
}

/// 顶部分类/设备切换浮层中的通用单选行（带 SVG 勾选标记）。
pub(crate) fn render_popover_menu_row(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    palette: ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .w_full()
        .px_3()
        .py_2()
        .rounded(px(8.0))
        .bg(if active {
            palette.surface_subtle
        } else {
            gpui::transparent_black()
        })
        .cursor_pointer()
        .hover(move |s| s.bg(palette.surface_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.5))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(palette.text_primary)
                .child(label.to_string()),
        )
        .when(active, |row| {
            row.child(
                svg()
                    .path("icons/check.svg")
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(palette.accent),
            )
        })
}
