use gpui::{
    App, BoxShadow, ClickEvent, Div, ElementId, InteractiveElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Window, div, point, prelude::*, px, rgb, rgba,
};

use super::tokens::row_divider_color;
use crate::gpui_app::theme::ThemePalette;

/// Xiaomi HyperOS Blue Pill Switch (`44×24px`, `#3478F6` ON / `#DCDCE0` OFF, `20×20px` thumb).
pub fn ui_switch(
    id: impl Into<ElementId>,
    checked: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let off_bg = if palette.is_dark {
        rgb(0x48484E)
    } else {
        rgb(0xDCDCE0)
    };
    div()
        .id(id)
        .w(px(44.0))
        .h(px(24.0))
        .flex_shrink_0()
        .p(px(2.0))
        .rounded_full()
        .bg(if checked { rgb(0x3478F6) } else { off_bg })
        .cursor_pointer()
        .flex()
        .items_center()
        .when(checked, |s| s.justify_end())
        .when(!checked, |s| s.justify_start())
        .on_click(on_click)
        .child(
            div()
                .w(px(20.0))
                .h(px(20.0))
                .rounded_full()
                .bg(gpui::white())
                .shadow(vec![BoxShadow {
                    color: rgba(0x00000026).into(),
                    blur_radius: px(3.0),
                    spread_radius: px(0.0),
                    offset: point(px(0.0), px(1.0)),
                    inset: false,
                }]),
        )
}

/// Settings switch row with title, optional subtitle, bottom divider, and `ui_switch`.
pub fn ui_switch_row(
    id: &'static str,
    title: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    last: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let div_col = row_divider_color(palette);
    div()
        .w_full()
        .py_3()
        .min_h(px(50.0))
        .when(!last, |s| s.border_b_1().border_color(div_col))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(14.0))
                        .text_color(if palette.is_dark {
                            rgb(0xF5F5F7)
                        } else {
                            rgb(0x1D1D1F)
                        })
                        .child(title),
                )
                .when_some(subtitle, |el, sub| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(0x8E8E93))
                            .child(sub),
                    )
                }),
        )
        .child(ui_switch(id, checked, palette, on_click))
}
