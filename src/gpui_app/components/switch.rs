use gpui::{
    App, BoxShadow, ClickEvent, Div, ElementId, InteractiveElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Window, div, point, prelude::*, px, rgba,
};

use super::tokens::{FONT_MD, row_divider_color};
use crate::gpui_app::theme::ThemePalette;

fn switch_track(checked: bool, palette: ThemePalette) -> Div {
    div()
        .w(px(40.0))
        .h(px(22.0))
        .flex_shrink_0()
        .p(px(2.0))
        .rounded_full()
        .bg(if checked {
            palette.accent_solid
        } else {
            palette.switch_off_bg
        })
        .flex()
        .items_center()
        .when(checked, |s| s.justify_end())
        .when(!checked, |s| s.justify_start())
        .child(
            div()
                .w(px(18.0))
                .h(px(18.0))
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

/// 澎湃蓝胶囊开关（`40×22px`，开启取 `palette.accent_solid`，关闭取 `palette.switch_off_bg`）。
pub fn ui_switch(
    id: impl Into<ElementId>,
    checked: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    switch_track(checked, palette)
        .id(id)
        .cursor_pointer()
        .on_click(on_click)
}

/// 设置项整行可点击开关行（标题、可选单行副标题、底部分隔线与右侧胶囊开关）。
pub fn ui_switch_row(
    id: &'static str,
    title: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    last: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    ui_switch_row_enabled(id, title, subtitle, checked, true, last, palette, on_click)
}

/// 支持禁用态的设置项整行开关：`enabled == false` 时置灰并屏蔽点击交互，保留既有开关态展示。
#[allow(clippy::too_many_arguments)]
pub fn ui_switch_row_enabled(
    id: &'static str,
    title: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    enabled: bool,
    last: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let div_col = row_divider_color(palette);
    div()
        .id(id)
        .w_full()
        .py_2p5()
        .min_h(px(44.0))
        .when(!last, |s| s.border_b_1().border_color(div_col))
        .when(!enabled, |s| s.opacity(0.45))
        .when(enabled, |s| s.cursor_pointer().on_click(on_click))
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
                        .text_size(px(FONT_MD))
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .when_some(subtitle, |el, sub| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(palette.text_muted)
                            .child(sub),
                    )
                }),
        )
        .child(switch_track(checked, palette))
}
