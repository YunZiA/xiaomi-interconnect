use crate::gpui_app::components::tokens::{RADIUS_CONTROL};
use gpui::{
    Div, InteractiveElement, MouseButton, ParentElement, Stateful, StatefulInteractiveElement,
    Styled, div, img, prelude::*, px,
};

#[cfg(target_os = "windows")]
use gpui::WindowControlArea;

use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::assets::sidebar_icon;

use super::tokens::HEADER_HEIGHT_PX;

/// 标记元素为可拖拽窗口标题栏区域。
///
/// Windows 通过非客户区命中测试驱动拖拽，因此带 `.window_drag_area()` 的容器自身
/// 严禁再挂载 `on_mouse_down`，否则会吞掉 `WM_NCLBUTTONDOWN`。
pub trait WindowDragExt: Sized {
    fn window_drag_area(self) -> Self;
}

impl<T: InteractiveElement> WindowDragExt for T {
    fn window_drag_area(self) -> Self {
        #[cfg(target_os = "windows")]
        let element = self.window_control_area(WindowControlArea::Drag);

        #[cfg(not(target_os = "windows"))]
        let element = self
            .on_mouse_down(MouseButton::Left, |event, window, cx| {
                cx.stop_propagation();
                if event.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .on_mouse_down(MouseButton::Right, |event, window, cx| {
                cx.stop_propagation();
                window.show_window_menu(event.position);
            });

        element
    }
}

/// 幽灵态三枚窗口控制键（最小化 / 最大化 / 隐藏至托盘），平时无底色，悬停显现圆角反馈。
pub fn ui_window_controls(id_prefix: &'static str, palette: ThemePalette) -> Div {
    let win_btn_bg = palette.win_ctrl_bg;
    let win_btn_hover = palette.win_ctrl_hover;
    let min_icon = sidebar_icon(if palette.is_dark {
        "window_minimize_dark.png"
    } else {
        "window_minimize.png"
    });
    let max_icon = sidebar_icon(if palette.is_dark {
        "window_maximize_dark.png"
    } else {
        "window_maximize.png"
    });
    let close_icon = sidebar_icon(if palette.is_dark {
        "window_close_dark.png"
    } else {
        "window_close.png"
    });

    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_end()
        .gap_1p5()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id((id_prefix, 1usize))
                .w(px(26.0))
                .h(px(26.0))
                .rounded(px(RADIUS_CONTROL))
                .bg(win_btn_bg)
                .cursor_pointer()
                .hover(move |s| s.bg(win_btn_hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    window.minimize_window();
                })
                .child(
                    img(min_icon)
                        .w(px(14.0))
                        .h(px(14.0))
                        .object_fit(gpui::ObjectFit::Contain),
                ),
        )
        .child(
            div()
                .id((id_prefix, 2usize))
                .w(px(26.0))
                .h(px(26.0))
                .rounded(px(RADIUS_CONTROL))
                .bg(win_btn_bg)
                .cursor_pointer()
                .hover(move |s| s.bg(win_btn_hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    window.zoom_window();
                })
                .child(
                    img(max_icon)
                        .w(px(14.0))
                        .h(px(14.0))
                        .object_fit(gpui::ObjectFit::Contain),
                ),
        )
        .child(
            div()
                .id((id_prefix, 3usize))
                .w(px(26.0))
                .h(px(26.0))
                .rounded(px(RADIUS_CONTROL))
                .bg(win_btn_bg)
                .cursor_pointer()
                .hover(move |s| s.bg(win_btn_hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    crate::gpui_app::hide_active_workspace_window(window);
                })
                .child(
                    img(close_icon)
                        .w(px(14.0))
                        .h(px(14.0))
                        .object_fit(gpui::ObjectFit::Contain),
                ),
        )
}

/// 悬浮于主工作区右上角的无底色窗口控制键组（供集成在单层顶栏中的主视图复用）。
pub fn ui_floating_window_controls(id_prefix: &'static str, palette: ThemePalette) -> Stateful<Div> {
    div()
        .id((id_prefix, 0usize))
        .absolute()
        .top_0()
        .right(px(10.0))
        .h(px(HEADER_HEIGHT_PX))
        .flex()
        .items_center()
        .child(ui_window_controls(id_prefix, palette))
}
