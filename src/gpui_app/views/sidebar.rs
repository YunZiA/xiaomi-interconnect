use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, svg, transparent_black,
};

use crate::gpui_app::assets::{app_icon, avatar_image_sized, sidebar_icon};
use crate::gpui_app::components::{
    HEADER_HEIGHT_PX, SIDEBAR_WIDTH_PX, WindowDragExt, ui_icon_button, ui_window_controls,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{ControlTab, InterconnectWorkspace, SidebarNavItem};

impl InterconnectWorkspace {
    /// 左侧主导航栏（`196px` 宽，无边框轻底色层次）：
    /// - 顶部 `44px` 拖拽标题栏（应用图标 + `小米互联`）
    /// - 中部圆角导航项列表（本地互联与云服务分组）
    /// - 底部账号状态栏
    pub(crate) fn render_sidebar_pane(
        &self,
        palette: ThemePalette,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title_col = palette.sidebar_title;

        div()
            .id("left-sidebar-pane")
            .relative()
            .w(px(SIDEBAR_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .bg(palette.bg_sidebar)
            .pb_2()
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
                            .h(px(HEADER_HEIGHT_PX))
                            .px_4()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .window_drag_area()
                            .child(
                                img(app_icon())
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .flex_shrink_0()
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(title_col)
                                    .child("小米互联"),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .pt_1()
                            .px_2p5()
                            .flex()
                            .flex_col()
                            .gap_0p5()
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
                                    .pt_3()
                                    .pb_0p5()
                                    .px_2p5()
                                    .text_size(px(11.5))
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
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px_2p5()
                    .child(self.render_sidebar_account_footer(palette, scale_factor, cx)),
            )
            .when(self.has_open_scope_popover(cx), |el| {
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
        let selected = (self.sidebar_nav() == item
            || (item == SidebarNavItem::CloudNotes
                && self.sidebar_nav() == SidebarNavItem::CloudTodos))
            && !self.has_subpage();
        let active_bg = palette.sidebar_item_active_bg;
        let hover_bg = palette.sidebar_item_hover_bg;
        let text_col = if selected {
            palette.sidebar_item_active_fg
        } else {
            palette.sidebar_item_fg
        };
        // 与同组 PNG 导航图标（*_muted / *_dark）保持完全一致的四态语义色。
        let icon_col = if selected {
            palette.sidebar_item_active_fg
        } else {
            palette.sidebar_item_icon_fg
        };
        let icon_size = px(17.0);
        let icon_path = sidebar_icon(item.icon_filename(selected, palette.is_dark));
        let online_count = self.snapshot(cx).connected_device_count;

        div()
            .id(id)
            .w_full()
            .h(px(34.0))
            .px_2p5()
            .rounded(px(8.0))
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
                    .gap_2p5()
                    .child(
                        div()
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if let Some(svg_path) = item.svg_icon_path() {
                                svg()
                                    .path(svg_path)
                                    .size(icon_size)
                                    .text_color(icon_col)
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
                            .text_size(px(13.5))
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
                            .pr_0p5()
                            .text_size(px(11.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_muted)
                            .child(format!("{online_count}")),
                    )
                },
            )
            .when(
                item == SidebarNavItem::Notifications
                    && !self.snapshot(cx).notifications.is_empty(),
                |el| {
                    let n_count = self.snapshot(cx).notifications.len();
                    el.child(
                        div()
                            .pr_0p5()
                            .text_size(px(11.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_muted)
                            .child(format!("{n_count}")),
                    )
                },
            )
    }

    fn render_sidebar_account_footer(
        &self,
        palette: ThemePalette,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let logged_in = self.snapshot(cx).logged_in;
        let display_name = if !logged_in {
            "未登录账号".to_owned()
        } else if !self.snapshot(cx).account_nickname.is_empty() {
            self.snapshot(cx).account_nickname.clone()
        } else if !self.snapshot(cx).account_user_id.is_empty() {
            self.snapshot(cx).account_user_id.clone()
        } else {
            "小米账号".to_owned()
        };

        let hover_bg: gpui::Hsla = palette.surface_hover;

        div()
            .id("sidebar-account-footer")
            .w_full()
            .flex_shrink_0()
            .px_2p5()
            .py_1p5()
            .rounded(px(8.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                if !this.snapshot(cx).logged_in {
                    this.open_login_view(cx);
                } else if this.is_control_open() {
                    window.focus(&this.focus_handle, cx);
                    this.close_control_modal(cx);
                } else {
                    this.open_control_modal(ControlTab::Account, cx);
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
            }))
            .flex()
            .items_center()
            .gap_2p5()
            .child(
                if let Some(ref avatar_path) = self.snapshot(cx).account_avatar_path {
                    avatar_image_sized(avatar_path, 28.0, scale_factor).into_any_element()
                } else {
                    div()
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(palette.avatar_placeholder_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(gpui::white())
                        .child(display_name.chars().next().unwrap_or('米').to_string())
                        .into_any_element()
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(palette.sidebar_title)
                    .child(display_name),
            )
            .child(
                svg()
                    .path("icons/chevron_right.svg")
                    .size(px(13.5))
                    .flex_shrink_0()
                    .text_color(palette.text_muted),
            )
    }

    /// 内联二级子页面顶部栏（`44px` 高）：左侧返回按钮与左对齐标题，中部可拖拽空白区，右侧统一三枚窗口控制键。
    pub(crate) fn render_subpage_header_bar(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.current_view_title(cx);

        div()
            .id("right-pane-header-bar")
            .w_full()
            .h(px(HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .pl_3()
            .pr(px(10.0))
            .bg(palette.bg_canvas)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .on_mouse_down(MouseButton::Right, |e, window, _cx| {
                window.show_window_menu(e.position);
            })
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        ui_icon_button(
                            "right-header-back-btn",
                            "icons/arrow_left.svg",
                            palette.text_primary,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_inline_detail(cx);
                        })),
                    )
                    .child(
                        div()
                            .max_w(px(360.0))
                            .truncate()
                            .text_size(px(14.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.text_primary)
                            .child(title),
                    ),
            )
            .child(div().flex_1().h_full().window_drag_area())
            .child(ui_window_controls("subpage-win", palette))
    }
}
