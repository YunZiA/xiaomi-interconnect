//! 通用浮层蒙版、浮层面板容器与单选菜单行原语。

use crate::gpui_app::components::tokens::{FONT_BODY_SM, RADIUS_MD, RADIUS_SM};
use std::rc::Rc;

use super::tokens::{FONT_MD, PAGE_CONTROL_HEIGHT_PX};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    div, point, prelude::*, px, svg, App, BoxShadow, Div, ElementId, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, Window,
};

/// 顶栏的设备、文件夹或相册范围选择入口；点击不会穿透到窗口拖拽区。
pub(crate) fn ui_scope_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    max_label_width: f32,
    palette: ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .debug_selector(|| "page-scope".into())
        .h(px(PAGE_CONTROL_HEIGHT_PX))
        .min_w_0()
        .rounded_full()
        .cursor_pointer()
        .hover(move |s| s.bg(palette.surface_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .min_w_0()
                .max_w(px(max_label_width))
                .truncate()
                .text_size(px(FONT_MD))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .child(label.into()),
        )
        .child(
            svg()
                .path("icons/chevron_down.svg")
                .size(px(13.5))
                .flex_shrink_0()
                .text_color(palette.text_secondary),
        )
}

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

/// 通用浮层表面容器：自带 `.occlude()`、柔和阴影与鼠标/滚轮事件隔离，不向背景穿透。
pub(crate) fn ui_popover_surface(
    id: impl Into<ElementId>,
    palette: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .occlude()
        .bg(palette.elevated_bg)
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

/// 顶部分类/设备切换浮层中的单选行。可在勾选标记后追加计数，整行共享点击区域。
pub(crate) fn render_popover_menu_row(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    palette: ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    popover_menu_row(id, label, active, false, palette, on_click)
}

/// 设置页等窄菜单可使用紧凑行，同时保留通用菜单的事件隔离契约。
pub(crate) fn render_compact_popover_menu_row(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    palette: ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    popover_menu_row(id, label, active, true, palette, on_click)
}

fn popover_menu_row(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    compact: bool,
    palette: ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .w_full()
        .flex_shrink_0()
        .when(compact, |el| el.h(px(30.0)).px_2p5().rounded(px(RADIUS_SM)))
        .when(!compact, |el| el.px_3().py_2().rounded(px(RADIUS_MD)))
        .bg(if active {
            if compact { palette.surface_hover } else { palette.surface_subtle }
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
                .text_size(px(if compact { FONT_BODY_SM } else { FONT_MD }))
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
