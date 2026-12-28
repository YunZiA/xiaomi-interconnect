use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_BODY_SM, FONT_CAPTION_COMPACT, RADIUS_CARD_SM,
};
use gpui::{
    div, img, prelude::*, px, svg, transparent_black, Context, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Role, StatefulInteractiveElement, Styled,
};

use crate::gpui_app::assets::{avatar_image_sized, embedded_image_source};
use crate::gpui_app::components::{
    ui_icon_button, IconButtonExt, WindowDragExt, PAGE_HEADER_HEIGHT_PX, SIDEBAR_ITEM_HEIGHT_PX,
    SIDEBAR_PADDING_X_PX, SIDEBAR_WIDTH_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::{ControlTab, InterconnectWorkspace, SidebarNavItem};

impl InterconnectWorkspace {
    /// 顶部留白可拖动窗口，底部账号入口不随导航项移动。
    pub(crate) fn render_sidebar_pane(
        &self,
        palette: ThemePalette,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // macOS 与主区顶栏同高使红绿灯上下对称且首项与正文起点齐平；其他平台让首项与标题居中对齐。
        let drag_height = if cfg!(target_os = "macos") {
            PAGE_HEADER_HEIGHT_PX
        } else {
            (PAGE_HEADER_HEIGHT_PX - SIDEBAR_ITEM_HEIGHT_PX) / 2.0
        };

        div()
            .id("left-sidebar-pane")
            .debug_selector(|| "workspace-sidebar".into())
            .relative()
            .w(px(SIDEBAR_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .bg(if palette.is_dark {
                palette.bg_sidebar
            } else {
                palette.elevated_bg
            })
            .pb(px(12.0))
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
                            .id("left-sidebar-drag-area")
                            .w_full()
                            .h(px(drag_height))
                            .flex_shrink_0()
                            .window_drag_area(),
                    )
                    .child(
                        div()
                            .w_full()
                            .px(px(SIDEBAR_PADDING_X_PX))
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
                                    .pt_4()
                                    .pb_1()
                                    .px(px(SIDEBAR_PADDING_X_PX))
                                    .text_size(px(FONT_CAPTION_COMPACT))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(palette.text_muted)
                                    .child(crate::i18n::tr("云服务", "Cloud")),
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
                                "sb-cloud-todos",
                                SidebarNavItem::CloudTodos,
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
                    .px(px(SIDEBAR_PADDING_X_PX))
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
        let selected = self.sidebar_nav() == item && !self.has_subpage();
        let active_bg = palette.selection_overlay;
        let hover_bg = palette.sidebar_item_hover_bg;
        let text_col = if selected {
            palette.text_primary
        } else {
            palette.sidebar_item_fg
        };
        let path = item.icon_path(selected);
        let icon = if path.ends_with(".svg") {
            svg()
                .path(path)
                .size(px(18.0))
                .text_color(if selected {
                    text_col
                } else {
                    palette.sidebar_item_icon_fg
                })
                .into_any_element()
        } else {
            img(embedded_image_source(path, cx))
                .size(px(18.0))
                .object_fit(gpui::ObjectFit::Contain)
                .into_any_element()
        };

        div()
            .id(id)
            .debug_selector(move || id.into())
            .role(Role::Button)
            .aria_label(item.label())
            .w_full()
            .h(px(SIDEBAR_ITEM_HEIGHT_PX))
            .px(px(SIDEBAR_PADDING_X_PX))
            .rounded(px(RADIUS_CARD_SM))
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
                            .size(px(20.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(FONT_BODY_COMPACT))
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
                item == SidebarNavItem::Notifications
                    && !self.snapshot(cx).notification_sources.is_empty(),
                |el| {
                    let n_count = self.snapshot(cx).notification_sources.len();
                    el.child(
                        div()
                            .pr_0p5()
                            .text_size(px(FONT_CAPTION_COMPACT))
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
        let snapshot = self.snapshot(cx);
        let display_name = if !snapshot.logged_in {
            crate::i18n::tr("未登录账号", "Sign In").to_owned()
        } else if !snapshot.account_nickname.is_empty() {
            snapshot.account_nickname.clone()
        } else if !snapshot.account_user_id.is_empty() {
            snapshot.account_user_id.clone()
        } else {
            crate::i18n::tr("小米账号", "Xiaomi Account").to_owned()
        };

        let hover_bg: gpui::Hsla = palette.surface_hover;

        div()
            .id("sidebar-account-footer")
            .debug_selector(|| "sidebar-account-footer".into())
            .role(Role::Button)
            .aria_label(display_name.clone())
            .w_full()
            .flex_shrink_0()
            .px(px(SIDEBAR_PADDING_X_PX))
            .py_1p5()
            .rounded(px(RADIUS_CARD_SM))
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
            .gap_2()
            .child(
                if let Some(ref avatar_path) = snapshot.account_avatar_path {
                    avatar_image_sized(avatar_path, 25.0, scale_factor).into_any_element()
                } else {
                    div()
                        .size(px(25.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(palette.avatar_placeholder_bg)
                        .child(
                            svg()
                                .path("icons/account.svg")
                                .size_full()
                                .text_color(gpui::white()),
                        )
                        .into_any_element()
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(FONT_BODY_SM))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(palette.sidebar_title)
                    .child(display_name),
            )
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(
                        svg()
                            .path("icons/settings.svg")
                            .size(px(17.0))
                            .text_color(palette.text_secondary),
                    )
                    .when(snapshot.updater.has_unread_badge(), |icon| {
                        icon.child(
                            div()
                                .debug_selector(|| "sidebar-update-badge".into())
                                .absolute()
                                .top(px(-2.0))
                                .right(px(-2.0))
                                .size(px(6.0))
                                .rounded_full()
                                .bg(palette.accent_solid),
                        )
                    }),
            )
    }

    /// 内联详情与一级页面共用工作台的悬浮窗口控件。
    pub(crate) fn render_subpage_header_bar(
        &self,
        layout: PageLayout,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = self.current_view_title();

        layout
            .bar()
            .id("right-pane-header-bar")
            .debug_selector(|| "detail-header".into())
            .child(PageLayout::leading_icon(
                ui_icon_button(
                    "right-header-back-btn",
                    "icons/arrow_left.svg",
                    palette.text_primary,
                    palette,
                )
                .with_hint(crate::i18n::tr("返回", "Back"), palette)
                .debug_selector(|| "detail-back".into())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.close_inline_detail(cx))),
            ))
            .child(layout.title(title, palette).min_w_0())
    }
}
