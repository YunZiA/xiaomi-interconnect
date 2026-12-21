//! 二级设置模态弹窗壳层与左侧分类导航。

pub mod about;
pub mod account;
pub mod diagnostics;
pub mod general;
pub mod interconnect;
pub mod notifications;

use gpui::{
    App, BoxShadow, Context, Div, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, img, point, prelude::*, px, rgba, svg,
    transparent_black,
};

use crate::gpui_app::components::{
    WindowDragExt, card_bg as comp_card_bg, row_divider_color as comp_row_divider,
    ui_section_label, ui_switch_row, ui_switch_row_enabled,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{ControlTab, InterconnectWorkspace, scroll_view, sidebar_icon};

impl InterconnectWorkspace {
    /// 渲染居中于半透明遮罩之上的二级设置模态弹窗（最大 `720×480px`，自适应窗口高度）：
    /// - 左侧分类导航（`160px`）：`我的账号`、`通用`、`设备互联`、`通知` | `诊断`、`关于`
    /// - 右侧单轴紧凑顶栏与滚动内容区（切换分页时自动重置滚动偏移与展开菜单）
    pub(crate) fn render_control_center_overlay(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let sidebar_bg = palette.bg_sidebar;
        let right_bg = if palette.is_dark {
            palette.bg_canvas
        } else {
            palette.elevated_bg
        };
        let split_border = palette.border;
        let divider_col = palette.row_divider;

        let tab_content = match self.control_tab {
            ControlTab::Account => self.render_control_tab_account(palette, cx).into_any_element(),
            ControlTab::General => self.render_control_tab_general(palette, cx).into_any_element(),
            ControlTab::Interconnect => self
                .render_control_tab_interconnect(palette, cx)
                .into_any_element(),
            ControlTab::Notifications => self
                .render_control_tab_notifications(palette, cx)
                .into_any_element(),
            ControlTab::Diagnostics => self
                .render_control_tab_diagnostics(palette, cx)
                .into_any_element(),
            ControlTab::About => self.render_control_tab_about(palette, cx).into_any_element(),
        };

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
        let win_close_icon = sidebar_icon(if palette.is_dark {
            "window_close_dark.png"
        } else {
            "window_close.png"
        });

        div()
            .id("control-center-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x00000038))
            .flex()
            .flex_col()
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("control-center-top-header-strip")
                    .w_full()
                    .h(px(46.0))
                    .flex_shrink_0()
                    .pr_3()
                    .flex()
                    .items_center()
                    .justify_end()
                    .on_mouse_down(MouseButton::Right, |e, window, cx| {
                        cx.stop_propagation();
                        window.show_window_menu(e.position);
                    })
                    .child(div().flex_1().h_full().window_drag_area())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_3()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .id("modal-win-minimize-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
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
                                            .w(px(15.0))
                                            .h(px(15.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            )
                            .child(
                                div()
                                    .id("modal-win-zoom-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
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
                                            .w(px(15.0))
                                            .h(px(15.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            )
                            .child(
                                div()
                                    .id("modal-win-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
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
                                        img(win_close_icon)
                                            .w(px(15.0))
                                            .h(px(15.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .id("control-center-backdrop-body")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.close_control_modal(cx);
                        }),
                    )
                    .child(
                        div()
                            .id("control-center-card")
                            .occlude()
                            .w(px(720.0))
                            .max_w_full()
                            .h(px(480.0))
                            .max_h_full()
                            .rounded(px(14.0))
                            .bg(right_bg)
                            .border_1()
                            .border_color(split_border)
                            .shadow(vec![BoxShadow {
                                color: rgba(0x00000030).into(),
                                blur_radius: px(32.0),
                                spread_radius: px(0.0),
                                offset: point(px(0.0), px(10.0)),
                                inset: false,
                            }])
                            .on_scroll(|_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    if this.theme_dropdown_open || this.ttl_dropdown_open {
                                        this.theme_dropdown_open = false;
                                        this.ttl_dropdown_open = false;
                                        cx.notify();
                                    }
                                }),
                            )
                            .flex()
                            .flex_row()
                            .child(
                                div()
                                    .w(px(160.0))
                                    .flex_shrink_0()
                                    .h_full()
                                    .rounded_l(px(14.0))
                                    .bg(sidebar_bg)
                                    .border_r_1()
                                    .border_color(split_border)
                                    .pt_4()
                                    .px_2p5()
                                    .pb_4()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-account",
                                        ControlTab::Account,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-general",
                                        ControlTab::General,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-interconnect",
                                        ControlTab::Interconnect,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-notifications",
                                        ControlTab::Notifications,
                                        palette,
                                        cx,
                                    ))
                                    .child(div().mx_2().my_1p5().h(px(1.0)).bg(divider_col))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-diagnostics",
                                        ControlTab::Diagnostics,
                                        palette,
                                        cx,
                                    ))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-about",
                                        ControlTab::About,
                                        palette,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .rounded_r(px(14.0))
                                    .bg(right_bg)
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("control-center-header")
                                            .w_full()
                                            .h(px(50.0))
                                            .flex_shrink_0()
                                            .px_6()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(16.5))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(palette.text_primary)
                                                    .child(self.control_tab.title()),
                                            )
                                            .child(
                                                div()
                                                    .id("control-center-close-btn")
                                                    .w(px(28.0))
                                                    .h(px(28.0))
                                                    .rounded(px(7.0))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(palette.subtle_btn_hover))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        |_, _, cx| {
                                                            cx.stop_propagation();
                                                        },
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.close_control_modal(cx);
                                                    }))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        svg()
                                                            .path("icons/close.svg")
                                                            .size(px(15.0))
                                                            .text_color(palette.text_secondary),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_h_0()
                                            .w_full()
                                            .child(scroll_view(
                                                "control-center-scroll",
                                                div()
                                                    .px_6()
                                                    .pt_0p5()
                                                    .pb_5()
                                                    .gap_3p5()
                                                    .child(tab_content),
                                            )),
                                    ),
                            ),
                    ),
            )
    }

    pub(crate) fn render_control_section_header(title: &'static str, palette: ThemePalette) -> Div {
        ui_section_label(title, palette)
    }

    fn render_control_nav_item(
        &self,
        id: &'static str,
        tab: ControlTab,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.control_tab == tab;
        let selected_bg = palette.surface_subtle;
        let hover_bg = palette.surface_hover;
        let text_col = if selected {
            palette.text_primary
        } else {
            palette.text_secondary
        };

        div()
            .id(id)
            .w_full()
            .h(px(34.0))
            .px_3()
            .rounded(px(8.0))
            .bg(if selected {
                selected_bg
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.control_tab = tab;
                this.theme_dropdown_open = false;
                this.ttl_dropdown_open = false;
                this.confirm_token = None;
                crate::gpui_app::components::reset_scroll("control-center-scroll");
                window.focus(&this.focus_handle, cx);
                cx.notify();
            }))
            .flex()
            .items_center()
            .text_size(px(13.5))
            .font_weight(if selected {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::NORMAL
            })
            .text_color(text_col)
            .child(tab.title())
    }

    pub(crate) fn control_card_bg(palette: ThemePalette) -> gpui::Hsla {
        comp_card_bg(palette)
    }

    pub(crate) fn control_row_divider(palette: ThemePalette) -> gpui::Hsla {
        comp_row_divider(palette)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_control_switch_row(
        &self,
        id: &'static str,
        title: &'static str,
        subtitle: Option<&'static str>,
        checked: bool,
        last: bool,
        palette: ThemePalette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        ui_switch_row(id, title, subtitle, checked, last, palette, on_click)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_control_switch_row_enabled(
        &self,
        id: &'static str,
        title: &'static str,
        subtitle: Option<&'static str>,
        checked: bool,
        enabled: bool,
        last: bool,
        palette: ThemePalette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        ui_switch_row_enabled(
            id, title, subtitle, checked, enabled, last, palette, on_click,
        )
    }
}
