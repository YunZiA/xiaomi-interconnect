pub mod about;
pub mod account;
pub mod general;
pub mod interconnect;
pub mod notifications;

use gpui::{
    App, BoxShadow, Context, Div, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, img, point, prelude::*, px, rgb, rgba,
    transparent_black,
};

use crate::gpui_app::components::{
    card_bg as comp_card_bg, row_divider_color as comp_row_divider, ui_section_label, ui_switch_row,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{ControlTab, InterconnectWorkspace, scroll_view, sidebar_icon_path};

impl InterconnectWorkspace {
    /// Refined Secondary Settings Modal (`736×496px`, centered over dimmed backdrop):
    /// - Left Sidebar (`184px`, `#F5F5F7` light / `#242428` dark):
    ///   - `我的账号` | `通用` | `设备互联`
    ///   - `1px` subtle divider
    ///   - `通知` | `关于`
    /// - Right Content Area (`flex_1`, `#FFFFFF` light / `#1C1C1F` dark)
    pub(crate) fn render_control_center_overlay(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let sidebar_bg = if palette.is_dark {
            rgb(0x242428)
        } else {
            rgb(0xF5F5F7)
        };
        let right_bg = if palette.is_dark {
            rgb(0x1C1C1F)
        } else {
            rgb(0xFFFFFF)
        };
        let split_border: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF14).into()
        } else {
            rgb(0xEAEAEA).into()
        };
        let divider_col: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF12).into()
        } else {
            rgb(0xE5E5E7).into()
        };

        let tab_content = match self.control_tab {
            ControlTab::Account => self.render_control_tab_account(palette, cx).into_any_element(),
            ControlTab::General => self.render_control_tab_general(palette, cx).into_any_element(),
            ControlTab::Interconnect => self
                .render_control_tab_interconnect(palette, cx)
                .into_any_element(),
            ControlTab::Notifications => self
                .render_control_tab_notifications(palette, cx)
                .into_any_element(),
            ControlTab::About => self.render_control_tab_about(palette, cx).into_any_element(),
        };

        let win_btn_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgba(0x00000010).into()
        };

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
                    .on_mouse_down(MouseButton::Left, |e, window, cx| {
                        cx.stop_propagation();
                        if e.click_count == 2 {
                            window.zoom_window();
                        } else {
                            window.start_window_move();
                        }
                    })
                    .on_mouse_down(MouseButton::Right, |e, window, cx| {
                        cx.stop_propagation();
                        window.show_window_menu(e.position);
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(12.75))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .id("modal-win-minimize-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(win_btn_hover))
                                    .on_click(|_, window, cx| {
                                        cx.stop_propagation();
                                        window.minimize_window();
                                    }),
                            )
                            .child(
                                div()
                                    .id("modal-win-zoom-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(win_btn_hover))
                                    .on_click(|_, window, cx| {
                                        cx.stop_propagation();
                                        window.zoom_window();
                                    }),
                            )
                            .child(
                                div()
                                    .id("modal-win-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(win_btn_hover))
                                    .on_click(|_, window, cx| {
                                        cx.stop_propagation();
                                        window.remove_window();
                                        cx.quit();
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("control-center-backdrop-body")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pb(px(46.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_control_modal(cx);
                        }),
                    )
                    .child(
                        div()
                            .id("control-center-card")
                            .occlude()
                            .w(px(736.0))
                            .h(px(496.0))
                            .rounded(px(16.0))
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
                                    .w(px(184.0))
                                    .flex_shrink_0()
                                    .h_full()
                                    .rounded_l(px(16.0))
                                    .bg(sidebar_bg)
                                    .border_r_1()
                                    .border_color(split_border)
                                    .pt_6()
                                    .px_3p5()
                                    .pb_5()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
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
                                    .child(div().mx_2p5().my_2().h(px(1.0)).bg(divider_col))
                                    .child(self.render_control_nav_item(
                                        "ctrl-nav-notifications",
                                        ControlTab::Notifications,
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
                            .child({
                                let close_icon = sidebar_icon_path(if palette.is_dark {
                                    "modal_close_dark.png"
                                } else {
                                    "modal_close.png"
                                });
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .rounded_r(px(16.0))
                                    .bg(right_bg)
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("control-center-header")
                                            .w_full()
                                            .pt_9()
                                            .pb_3()
                                            .pl_8()
                                            .pr_8()
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(22.0))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(if palette.is_dark {
                                                        rgb(0xF5F5F7)
                                                    } else {
                                                        rgb(0x1A1A1A)
                                                    })
                                                    .child(self.control_tab.title()),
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
                                                    .px_8()
                                                    .pt_1()
                                                    .pb_6()
                                                    .gap_4()
                                                    .child(tab_content),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("control-center-close-btn")
                                            .absolute()
                                            .top(px(16.0))
                                            .right(px(16.0))
                                            .w(px(30.0))
                                            .h(px(30.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(palette.surface_hover))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_control_modal(cx);
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                img(close_icon)
                                                    .w(px(15.0))
                                                    .h(px(15.0))
                                                    .object_fit(gpui::ObjectFit::Contain),
                                            ),
                                    )
                            }),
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
        let selected_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgb(0xE5E5E7).into()
        };
        let hover_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF0C).into()
        } else {
            rgb(0xECECEE).into()
        };
        let text_col = match (selected, palette.is_dark) {
            (true, false) => rgb(0x141416),
            (true, true) => rgb(0xF5F5F7),
            (false, false) => rgb(0x48484A),
            (false, true) => rgb(0xB0B0B4),
        };

        div()
            .id(id)
            .w_full()
            .h(px(38.0))
            .px_3p5()
            .rounded(px(9.0))
            .bg(if selected {
                selected_bg
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.control_tab = tab;
                cx.notify();
            }))
            .flex()
            .items_center()
            .text_size(px(14.0))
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
}
