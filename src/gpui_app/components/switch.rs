use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_CAPTION};
use gpui::{
    div, point, prelude::*, px, App, BoxShadow, ClickEvent, Div, InteractiveElement, ParentElement,
    Stateful, StatefulInteractiveElement, Styled, Window,
};

use crate::gpui_app::theme::ThemePalette;

fn switch_track(checked: bool, palette: ThemePalette) -> Div {
    div()
        .w(px(38.0))
        .h(px(22.0))
        .flex_shrink_0()
        .p(px(2.5))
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
                .size(px(17.0))
                .rounded_full()
                .bg(gpui::white())
                .shadow(vec![BoxShadow {
                    color: palette.shadow_sm,
                    blur_radius: px(2.0),
                    spread_radius: px(0.0),
                    offset: point(px(0.0), px(1.0)),
                    inset: false,
                }]),
        )
}

/// 设置项整行可点击开关行（标题、可选副标题与右侧开关）。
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
    div()
        .id(id)
        .debug_selector(|| id.into())
        .role(gpui::Role::Switch)
        .aria_label(title)
        .when_some(subtitle, |s, sub| s.aria_description(sub))
        .aria_toggled(if checked {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .w_full()
        .py_2()
        .min_h(px(46.0))
        .when(!last, |row| {
            row.border_b_1().border_color(palette.surface_hover)
        })
        .when(!enabled, |s| s.opacity(0.45))
        .when(enabled, |s| {
            s.group("settings-switch")
                .cursor_pointer()
                .on_click(on_click)
        })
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
                        .text_size(px(FONT_BODY_LG))
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .when_some(subtitle, |el, sub| {
                    el.child(
                        div()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(sub),
                    )
                }),
        )
        .child(switch_track(checked, palette).when(enabled, |track| {
            track.group_hover("settings-switch", move |s| {
                s.bg(if checked {
                    palette.accent_hover
                } else {
                    palette.switch_off_bg.blend(palette.selection_overlay)
                })
            })
        }))
}

/// 高危开关行：左侧标题与风险副标题不可点击，仅右侧开关滑轨本身响应点击并承载 Switch 语义，
/// 降低误触整行文字导致破坏性状态切换的概率。
#[allow(clippy::too_many_arguments)]
pub fn ui_switch_control_row(
    id: &'static str,
    title: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    enabled: bool,
    last: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let track = switch_track(checked, palette)
        .id(id)
        .debug_selector(|| id.into())
        .role(gpui::Role::Switch)
        .aria_label(title)
        .when_some(subtitle, |s, sub| s.aria_description(sub))
        .aria_toggled(if checked {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .when(enabled, |track| {
            track
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if checked {
                        palette.accent_hover
                    } else {
                        palette.switch_off_bg.blend(palette.selection_overlay)
                    })
                })
                .on_click(on_click)
        });

    div()
        .w_full()
        .py_2()
        .min_h(px(46.0))
        .when(!last, |row| {
            row.border_b_1().border_color(palette.surface_hover)
        })
        .when(!enabled, |s| s.opacity(0.45))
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
                        .text_size(px(FONT_BODY_LG))
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .when_some(subtitle, |el, sub| {
                    el.child(
                        div()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(sub),
                    )
                }),
        )
        .child(track)
}
