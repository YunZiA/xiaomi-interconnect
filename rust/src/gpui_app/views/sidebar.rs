use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, rgb, rgba, transparent_black,
};

use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    ControlTab, InterconnectWorkspace, MainViewMode, SidebarNavItem, avatar_image_sized,
    sidebar_icon_path,
};

impl InterconnectWorkspace {
    /// LEFT SIDEBAR PANE (`232px` wide, GNOME Libadwaita style):
    /// - Top Header Bar (`46px` high, aligned with navigation items below): App Icon + `小米互联`
    /// - Navigation List (`6px` horizontal outer margin, `42px` pill rows)
    /// - Bottom Account Bar (`6px` horizontal outer margin)
    pub(crate) fn render_sidebar_pane(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title_col = if palette.is_dark {
            rgb(0xF5F5F7)
        } else {
            rgb(0x1B1D1F)
        };

        div()
            .id("left-sidebar-pane")
            .w(px(232.0))
            .flex_shrink_0()
            .h_full()
            .bg(palette.bg_sidebar)
            .border_r_1()
            .border_color(palette.border)
            .pb_2p5()
            .flex()
            .flex_col()
            .justify_between()
            .on_mouse_down(MouseButton::Left, |e, window, _cx| {
                if e.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .on_mouse_down(MouseButton::Right, |e, window, _cx| {
                window.show_window_menu(e.position);
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("left-sidebar-header-bar")
                            .w_full()
                            .h(px(46.0))
                            .px_6()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .mt(px(1.5))
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(self.icon_path.clone())
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(14.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(title_col)
                                    .child("小米互联"),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .pt_1p5()
                            .px_3()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(self.render_sidebar_item_row(
                                "sb-interconnect",
                                SidebarNavItem::Interconnect,
                                palette,
                                cx,
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-clipboard",
                                SidebarNavItem::Clipboard,
                                palette,
                                cx,
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-mishare",
                                SidebarNavItem::MiShare,
                                palette,
                                cx,
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-notifications",
                                SidebarNavItem::Notifications,
                                palette,
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px_3()
                    .child(self.render_sidebar_account_footer(palette, cx)),
            )
    }

    fn render_sidebar_item_row(
        &self,
        id: &'static str,
        item: SidebarNavItem,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.sidebar_nav == item && self.subpage.is_none();
        let active_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgb(0xE3E3E6).into()
        };
        let hover_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF0C).into()
        } else {
            rgb(0xEAEAEF).into()
        };
        let text_col = match (selected, palette.is_dark) {
            (true, false) => rgb(0x141416),
            (true, true) => rgb(0xF5F5F7),
            (false, false) => rgb(0x48484A),
            (false, true) => rgb(0xB0B0B4),
        };
        let icon_size = px(18.0);
        let icon_path = sidebar_icon_path(item.icon_filename(selected, palette.is_dark));
        let online_count = self.snapshot.connected_device_count;

        div()
            .id(id)
            .w_full()
            .h(px(38.0))
            .px_3()
            .rounded(px(9.0))
            .bg(if selected {
                active_bg
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_sidebar_item(item, cx);
            }))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .mt(px(2.0))
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(icon_path)
                                    .w(icon_size)
                                    .h(icon_size)
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(if selected {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(text_col)
                            .child(item.label()),
                    ),
            )
            .when(
                item == SidebarNavItem::Interconnect && online_count > 0,
                |el| {
                    el.child(
                        div()
                            .min_w(px(20.0))
                            .h(px(20.0))
                            .px_1p5()
                            .rounded_full()
                            .bg(palette.surface_subtle)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_secondary)
                            .child(format!("{online_count}")),
                    )
                },
            )
            .when(
                item == SidebarNavItem::Notifications && !self.snapshot.notifications.is_empty(),
                |el| {
                    let n_count = self.snapshot.notifications.len();
                    el.child(
                        div()
                            .min_w(px(20.0))
                            .h(px(20.0))
                            .px_1p5()
                            .rounded_full()
                            .bg(palette.surface_subtle)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_secondary)
                            .child(format!("{n_count}")),
                    )
                },
            )
    }

    fn render_sidebar_account_footer(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let logged_in = self.snapshot.logged_in;
        let display_name = if !logged_in {
            "未登录账号".to_owned()
        } else if !self.snapshot.account_nickname.is_empty() {
            self.snapshot.account_nickname.clone()
        } else if !self.snapshot.account_user_id.is_empty() {
            self.snapshot.account_user_id.clone()
        } else {
            "小米账号".to_owned()
        };

        let hover_bg: gpui::Hsla = palette.surface_hover;

        div()
            .id("sidebar-account-footer")
            .w_full()
            .flex_shrink_0()
            .px_3()
            .py_2()
            .rounded(px(11.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.snapshot.logged_in {
                    this.open_login_view(cx);
                } else {
                    this.subpage = None;
                    this.control_tab = ControlTab::General;
                    this.view_mode = MainViewMode::Settings;
                    cx.notify();
                }
            }))
            .flex()
            .items_center()
            .gap_3()
            .child(
                if let Some(ref avatar_path) = self.snapshot.account_avatar_path {
                    avatar_image_sized(avatar_path, 34.0, self.window_scale_factor)
                        .into_any_element()
                } else {
                    div()
                        .w(px(34.0))
                        .h(px(34.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(rgb(0x1E62EC))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.5))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(gpui::white())
                        .child(
                            display_name
                                .chars()
                                .next()
                                .unwrap_or('米')
                                .to_string(),
                        )
                        .into_any_element()
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(14.5))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(if palette.is_dark {
                        rgb(0xF5F5F7)
                    } else {
                        rgb(0x1B1D1F)
                    })
                    .child(display_name),
            )
            .child(
                img(sidebar_icon_path(if palette.is_dark {
                    "chevron_right_dark.png"
                } else {
                    "chevron_right.png"
                }))
                .w(px(15.0))
                .h(px(15.0))
                .flex_shrink_0()
                .object_fit(gpui::ObjectFit::Contain),
            )
    }

    /// RIGHT PANE HEADER BAR (`46px` high, `12px` edge padding):
    /// - Left: Back button `←` when in a subpage
    /// - Center: Horizontally centered Page Title (`14.5px` Bold)
    /// - Right: 3 circular Adwaita window control buttons (`24×24px`)
    pub(crate) fn render_right_header_bar(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.current_view_title();
        let has_back = self.subpage.is_some();
        let win_btn_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF14).into()
        } else {
            rgb(0xE7E7E7).into()
        };
        let win_btn_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF24).into()
        } else {
            rgb(0xDADADA).into()
        };
        let min_icon = sidebar_icon_path(if palette.is_dark {
            "window_minimize_dark.png"
        } else {
            "window_minimize.png"
        });
        let max_icon = sidebar_icon_path(if palette.is_dark {
            "window_maximize_dark.png"
        } else {
            "window_maximize.png"
        });
        let close_icon = sidebar_icon_path(if palette.is_dark {
            "window_close_dark.png"
        } else {
            "window_close.png"
        });

        div()
            .id("right-pane-header-bar")
            .relative()
            .w_full()
            .h(px(46.0))
            .flex_shrink_0()
            .pl_3()
            .pr_3()
            .bg(palette.bg_canvas)
            .flex()
            .items_center()
            .justify_between()
            .on_mouse_down(MouseButton::Left, |e, window, _cx| {
                if e.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .on_mouse_down(MouseButton::Right, |e, window, _cx| {
                window.show_window_menu(e.position);
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_primary)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .when(has_back, |el| {
                        el.child(
                            div()
                                .id("right-header-back-btn")
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(7.0))
                                .bg(win_btn_bg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(win_btn_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.subpage = None;
                                    cx.notify();
                                }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(14.0))
                                .text_color(palette.text_primary)
                                .child("←"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .id("win-minimize-btn")
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded_full()
                            .bg(win_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(win_btn_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(|_, window, _| window.minimize_window())
                            .child(
                                img(min_icon)
                                    .w(px(15.0))
                                    .h(px(15.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    )
                    .child(
                        div()
                            .id("win-zoom-btn")
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded_full()
                            .bg(win_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(win_btn_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(|_, window, _| window.zoom_window())
                            .child(
                                img(max_icon)
                                    .w(px(15.0))
                                    .h(px(15.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    )
                    .child(
                        div()
                            .id("win-close-btn")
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
                                window.remove_window();
                                cx.quit();
                            })
                            .child(
                                img(close_icon)
                                    .w(px(15.0))
                                    .h(px(15.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    ),
            )
    }
}
