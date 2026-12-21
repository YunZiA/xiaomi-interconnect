use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, rgb, rgba, svg,
    transparent_black,
};

use crate::gpui_app::components::WindowDragExt;
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    ControlTab, InterconnectWorkspace, MainViewMode, SidebarNavItem, avatar_image_sized,
    sidebar_icon,
};

impl InterconnectWorkspace {
    /// 左侧主导航栏（`232px` 宽，GNOME Libadwaita 风格）：
    /// - 顶部 `46px` 拖拽标题栏（应用图标 + `小米互联`）
    /// - 中部圆角导航项列表（本地互联与云服务分组）
    /// - 底部账号状态栏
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
            .relative()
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
                            .window_drag_area()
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
                                SidebarNavItem::FindDevice,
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
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-remote-files",
                                SidebarNavItem::RemoteFiles,
                                palette,
                                cx,
                            ))
                            .child(
                                div()
                                    .w_full()
                                    .pt_3p5()
                                    .pb_1()
                                    .px_3()
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(palette.text_muted)
                                    .child("云服务"),
                            )
                            .child(self.render_sidebar_item_row(
                                "sb-cloud-gallery",
                                SidebarNavItem::CloudGallery,
                                palette,
                                cx,
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-cloud-notes",
                                SidebarNavItem::CloudNotes,
                                palette,
                                cx,
                            ))
                            .child(self.render_sidebar_item_row(
                                "sb-cloud-find",
                                SidebarNavItem::CloudFind,
                                palette,
                                cx,
                            ))
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px_3()
                    .child(self.render_sidebar_account_footer(palette, cx)),
            )
            .when(self.has_open_scope_popover(), |el| {
                el.child(
                    div()
                        .id("sidebar-scope-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_scope_popovers(cx);
                            }),
                        )
                        .on_scroll(|_, _, cx| {
                            cx.stop_propagation();
                        }),
                )
            })
    }

    fn render_sidebar_item_row(
        &self,
        id: &'static str,
        item: SidebarNavItem,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = (self.sidebar_nav == item
            || (item == SidebarNavItem::CloudNotes
                && self.sidebar_nav == SidebarNavItem::CloudTodos))
            && self.subpage.is_none();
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
        let icon_path = sidebar_icon(item.icon_filename(selected, palette.is_dark));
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
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_sidebar_item(item, cx);
                window.focus(&this.focus_handle, cx);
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
                            .child(if let Some(svg_path) = item.svg_icon_path() {
                                svg()
                                    .path(svg_path)
                                    .size(icon_size)
                                    .text_color(text_col)
                                    .into_any_element()
                            } else {
                                img(icon_path)
                                    .w(icon_size)
                                    .h(icon_size)
                                    .object_fit(gpui::ObjectFit::Contain)
                                    .into_any_element()
                            }),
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
                item == SidebarNavItem::FindDevice && online_count > 0,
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
            .on_click(cx.listener(|this, _, window, cx| {
                if !this.snapshot.logged_in {
                    this.open_login_view(cx);
                } else if matches!(this.view_mode, MainViewMode::Settings) {
                    window.focus(&this.focus_handle, cx);
                    this.close_control_modal(cx);
                } else {
                    this.control_tab = ControlTab::Account;
                    this.view_mode = MainViewMode::Settings;
                    window.focus(&this.focus_handle, cx);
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
                svg()
                    .path("icons/chevron_right.svg")
                    .size(px(15.0))
                    .flex_shrink_0()
                    .text_color(palette.text_muted),
            )
    }

    /// 右栏顶部标题栏（`46px` 高，两侧 `12px` 边距）：
    /// - 左侧：处于子页面时显示矢量返回按钮；处于「设备互联」主视图时显示轻量级刷新图标按钮
    /// - 居中：页面标题（`14.5px` Bold）
    /// - 右侧：3 枚 Adwaita 风格圆形窗口控制键（`24×24px`）
    pub(crate) fn render_right_header_bar(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.current_view_title();
        let has_back = self.subpage.is_some();
        let show_refresh =
            !has_back && self.effective_view_mode() == MainViewMode::FindDevice;
        let refreshing = self.device_refresh_in_flight;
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
                                .child(
                                    svg()
                                        .path("icons/arrow_left.svg")
                                        .size(px(15.0))
                                        .text_color(palette.text_primary),
                                ),
                        )
                    })
                    .when(show_refresh, |el| {
                        el.child(
                            div()
                                .id("find-dev-refresh-btn")
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(7.0))
                                .cursor_pointer()
                                .hover(move |s| s.bg(win_btn_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_device_refresh(cx);
                                }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .path("icons/refresh.svg")
                                        .size(px(15.0))
                                        .text_color(if refreshing {
                                            palette.accent
                                        } else {
                                            palette.text_secondary
                                        }),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_drag_area(),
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
                            .on_click(|_, window, _cx| {
                                crate::gpui_app::hide_active_workspace_window(window);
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

    pub(crate) fn render_floating_window_controls(
        &self,
        palette: ThemePalette,
    ) -> impl IntoElement {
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
            .id("floating-window-controls")
            .absolute()
            .top_0()
            .right(px(12.0))
            .h(px(46.0))
            .flex()
            .items_center()
            .gap_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .mr_0p5()
                    .w(px(1.0))
                    .h(px(16.0))
                    .bg(palette.border),
            )
            .child(
                div()
                    .id("float-win-minimize-btn")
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
                    .id("float-win-zoom-btn")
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
                    .id("float-win-close-btn")
                    .w(px(24.0))
                    .h(px(24.0))
                    .rounded_full()
                    .bg(win_btn_bg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(win_btn_hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(|_, window, _cx| {
                        crate::gpui_app::hide_active_workspace_window(window);
                    })
                    .child(
                        img(close_icon)
                            .w(px(15.0))
                            .h(px(15.0))
                            .object_fit(gpui::ObjectFit::Contain),
                    ),
            )
    }
}
