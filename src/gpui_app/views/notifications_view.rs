//! `通知流转`视图：按设备范围筛选、跨设备实时通知检索、一键提取验证码与历史清理。

mod scope;

use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_LG, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_XS, RADIUS_CARD, RADIUS_CARD_LG, RADIUS_CARD_SM, RADIUS_SM};

use gpui::{
    Context, Entity, Focusable, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Render, StatefulInteractiveElement, Styled, StyledImage, Window, deferred, div, img,
    prelude::*, px, svg,
};

use crate::application_api::{events::Domain, HistoryQuery, NotificationHistoryView};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt,
    card_bg as comp_card_bg, render_popover_menu_row, MeasuredList, ui_button,
    ui_empty_state_card, ui_icon_button, ui_popover_backdrop, ui_popover_surface,
    ui_search_box, ui_search_clear_button, SearchBoxSize, ui_scope_button,
};
use crate::gpui_app::store::{ConfirmGuard, Confirmable, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
use crate::gpui_app::workspace::ControlTab;
use scope::{
    NotificationDeviceScope, ScopeIndex, build_notification_card_meta, resolve_empty_state_copy,
};

pub(crate) struct NotificationsView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    active: bool,
    selected_device: NotificationDeviceScope,
    scope_index: ScopeIndex,
    list: MeasuredList,
    list_dirty: bool,
    #[cfg(test)]
    cards_built: std::cell::Cell<usize>,
    device_menu_open: bool,
    notification_search_input: Entity<TextInput>,
}
impl_page_services!(NotificationsView);
impl NotificationsView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let notification_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索通知…", false).with_tab_index(10));
        cx.subscribe(
            &notification_search_input,
            |this, _, _: &TextInputEvent, cx| {
                this.update_query(cx);
                this.list.top();
                cx.notify();
            },
        )
        .detach();
        let account_generation = services.runtime.read(cx).account_generation();
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            if !matches!(domain, Domain::Account | Domain::Notification | Domain::Relay | Domain::Settings | Domain::Device) { return; }
            let generation = runtime.read(cx).account_generation();
            if matches!(domain, Domain::Account | Domain::Notification | Domain::Settings) {
                this.list_dirty = true;
            }
            if generation != this.account_generation {
                this.account_generation = generation;
                this.scope_index = ScopeIndex::default();
                this.selected_device = NotificationDeviceScope::All;
                this.device_menu_open = false;
                this.confirm.clear();
                this.notification_search_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
            }
            if matches!(domain, Domain::Device | Domain::Notification | Domain::Account) {
                this.update_query(cx);
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            active: false,
            selected_device: NotificationDeviceScope::All,
            scope_index: ScopeIndex::default(),
            list: MeasuredList::default(),
            list_dirty: true,
            #[cfg(test)]
            cards_built: Default::default(),
            device_menu_open: false,
            notification_search_input,
        }
    }

    fn update_query(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let snapshot = self.snapshot(cx);
        let scope = self.scope_index.update(&snapshot, &self.selected_device);
        if scope != self.selected_device {
            self.confirm.clear();
            self.selected_device = scope.clone();
        }
        self.query_history(Domain::Notification, HistoryQuery::Notifications {
            ids: self.scope_index.ids.clone(),
            search: self.notification_search_input.read(cx).text().trim().to_string(),
        }, cx);
    }
}
impl WorkspacePage for NotificationsView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        self.update_query(cx);
        self.list.top();
        cx.notify();
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.scope_index = ScopeIndex::default();
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        self.query_history(Domain::Notification, HistoryQuery::Hidden, cx);
    }
    fn has_open_popover(&self) -> bool {
        self.device_menu_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.device_menu_open {
            self.device_menu_open = false;
            self.confirm.clear();
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if self.notification_search_input.read(cx).text().is_empty() {
            return false;
        }
        self.notification_search_input
            .update(cx, |input, cx| input.clear(cx));
        cx.notify();
        true
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.focus(
            &self.notification_search_input.read(cx).focus_handle(cx),
            cx,
        );
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(Domain::Notification, cx);
        self.refresh_now(Domain::Relay, cx);
        self.show_toast("正在刷新状态", cx);
    }
}
impl Render for NotificationsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_notifications_view(palette, f32::from(window.bounds().size.width), cx)
    }
}

impl NotificationsView {
    pub(crate) fn render_notifications_view(
        &mut self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snap = self.snapshot(cx);
        let device_options = &self.scope_index.options;
        let effective_scope = self.selected_device.clone();
        let scope_label = match &effective_scope {
            NotificationDeviceScope::All => "全部设备".to_string(),
            _ => device_options
                .iter()
                .find(|opt| opt.scope.matches_option(&effective_scope))
                .map(|opt| opt.label.clone())
                .unwrap_or_else(|| "全部设备".to_string()),
        };
        let scoped_count = self.scope_index.ids.as_ref()
            .map_or(snap.notification_sources.len(), |ids| ids.len());
        let show_device_name = effective_scope == NotificationDeviceScope::All;

        let raw_query = self.notification_search_input.read(cx).text();
        let query = raw_query.trim().to_lowercase();
        let notifications = snap.notifications.clone();
        let more = snap.notifications_more;
        let card_bg = comp_card_bg(palette);
        let compact = window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };
        let clear_confirming = self.confirm.as_deref() == Some("clear_notifications");
        let banner_info: Option<(&'static str, &'static str)> = if !snap.cross_device_flow_enabled {
            Some((
                "跨设备流转已关闭",
                "在「设置 → 设备互联」中开启后即可同步手机通知",
            ))
        } else if !snap.notification_relay_enabled {
            Some((
                "跨设备通知流转已关闭",
                "在「设置 → 设备互联」中开启后即可同步手机通知",
            ))
        } else {
            None
        };
        let show_top_banner =
            banner_info.is_some() && !(notifications.is_empty() && query.is_empty());
        let notice_rows = usize::from(show_top_banner || notifications.is_empty());
        self.list.update(
            notice_rows + notifications.len() + usize::from(more),
            88.0,
            std::mem::take(&mut self.list_dirty),
        );
        let query_empty = query.is_empty();
        let (empty_title, empty_subtitle) = resolve_empty_state_copy(
            &effective_scope,
            &scope_label,
            query.is_empty(),
            device_options,
            &snap.notification_relay,
        );

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 单层 44px 可拖拽顶栏：左侧设备切换 + 计数，右侧紧凑搜索框 + 清空历史
            .child(
                div()
                    .w_full()
                    .h(px(HEADER_HEIGHT_PX))
                    .flex_shrink_0()
                    .pl(outer_px)
                    .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .window_drag_area()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                ui_scope_button("notif-device-scope-btn", scope_label, 160.0, false, palette,
                                    cx.listener(|this, _, _, cx| {
                                        this.device_menu_open = !this.device_menu_open;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .when(scoped_count > 0, |row| {
                                row.child(
                                    div()
                                        .whitespace_nowrap()
                                        .text_size(px(FONT_CAPTION_COMPACT))
                                        .text_color(palette.text_muted)
                                        .child(format!("{scoped_count} 条")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                ui_search_box(self.notification_search_input.clone(), SearchBoxSize::Compact, palette)
                                    .w(px(if compact { 160.0 } else { 200.0 }))
                                    .when(!query.is_empty(), |el| {
                                        el.child(ui_search_clear_button(
                                            "notif-search-clear-btn", palette,
                                            cx.listener(|this, _, _, cx| {
                                                    this.notification_search_input
                                                        .update(cx, |i, cx| i.clear(cx));
                                                    this.list.top();
                                                    cx.notify();
                                            }),
                                        ))
                                    }),
                            )
                            .when(scoped_count > 0, |row| {
                                let ids_to_clear = self.scope_index.ids.clone();
                                row.child(if clear_confirming {
                                    ui_button(
                                        "notif-view-clear-btn",
                                        "确认清空",
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.request_confirm("clear_notifications", cx) {
                                            return;
                                        }
                                        let client = this.client.clone();
                                        let ids = ids_to_clear.clone();
                                        let toast_msg = if ids.is_none() {
                                            "已清空通知历史"
                                        } else {
                                            "已清空该设备通知"
                                        };
                                        this.update_snapshot(Domain::Notification, cx, |snapshot| {
                                            if let Some(id_set) = &ids {
                                                snapshot
                                                    .notifications
                                                    .retain(|n| !id_set.contains(&n.id));
                                                snapshot.notification_sources.retain(|n| !id_set.contains(&n.id));
                                            } else {
                                                snapshot.notifications.clear();
                                                snapshot.notification_sources.clear();
                                            }
                                            snapshot.notifications_more = false;
                                        });
                                        cx.notify();
                                        let command = this.begin_snapshot_command(Domain::Notification, cx);
                                        cx.spawn(async move |this, cx| {
                                            let result = if let Some(ids) = ids {
                                                client.notification().delete(ids.iter().copied().collect()).await
                                            } else {
                                                client.notification().clear().await
                                            };
                                            drop(command);
                                            let _ = this.update(cx, |this, cx| {
                                                match result {
                                                    Ok(()) => this.show_toast(toast_msg, cx),
                                                    Err(err) => this.show_toast(format!("清理通知失败：{err}"), cx),
                                                }
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    }))
                                    .into_any_element()
                                } else {
                                    ui_icon_button(
                                        "notif-view-clear-btn",
                                        "icons/trash.svg",
                                        palette.text_secondary,
                                        palette,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let _ = this.request_confirm("clear_notifications", cx);
                                    }))
                                    .into_any_element()
                                })
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.list.render(
                        "notifications-view-scroll",
                        cx.processor(move |this, row: usize, _, cx| {
                            let container = div().w_full().px(outer_px).pt_1().pb_1p5();
                            if row >= notice_rows {
                                let idx = row - notice_rows;
                                if let Some(item) = notifications.get(idx) {
                                    return container.child(this.render_notification_card(
                                        idx, item, show_device_name, card_bg, compact, palette, cx,
                                    )).into_any_element();
                                }
                                return container.pb_6().child(
                                    ui_button("notif-load-more", "加载更多通知", ButtonVariant::Subtle, ButtonSize::Sm, palette)
                                        .debug_selector(|| "notif-load-more".into())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.load_more(Domain::Notification, cx);
                                        })),
                                ).into_any_element();
                            }
                            container
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .when(show_top_banner, |el| {
                                let (title, _) = banner_info.unwrap_or_default();
                                el.child(
                                    div()
                                        .w_full()
                                        .px_3p5()
                                        .py_2()
                                        .rounded(px(RADIUS_CARD_SM))
                                        .bg(palette.warning_bg)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(px(FONT_CAPTION))
                                                .text_color(palette.warning)
                                                .child(format!("{title}，不再接收新的手机通知")),
                                        )
                                        .child(
                                            ui_button(
                                                "notif-open-settings-btn",
                                                "设置",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(|_, _, window, cx| {
                                                    cx.emit(PageEvent::OpenControl(
                                                        ControlTab::Interconnect,
                                                        window.window_handle(),
                                                    ));
                                                }),
                                            ),
                                        ),
                                )
                            })
                            .when(notifications.is_empty(), |el| {
                                if let Some((title, subtitle)) =
                                    banner_info.filter(|_| query_empty)
                                {
                                    el.child(
                                        ui_empty_state_card(title, subtitle, false, palette).child(
                                            div().pt_3().child(
                                                ui_button(
                                                    "notif-open-settings-btn",
                                                    "前往开启",
                                                    ButtonVariant::AccentTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(|_, _, window, cx| {
                                                    cx.emit(PageEvent::OpenControl(
                                                        ControlTab::Interconnect,
                                                        window.window_handle(),
                                                    ));
                                                })),
                                            ),
                                        ),
                                    )
                                } else {
                                    el.child(ui_empty_state_card(
                                        empty_title.clone(),
                                        empty_subtitle.clone(),
                                        !query_empty,
                                        palette,
                                    ))
                                }
                            })
                            .into_any_element()
                        }),
                    )),
            )
            // 设备范围切换浮层菜单（遮罩与冒泡拦截契约对齐 RemoteFilesView）
            .when(self.device_menu_open, |root| {
                let is_all_selected = effective_scope == NotificationDeviceScope::All;
                let has_devices = !device_options.is_empty();
                let weak = cx.weak_entity();
                root.child(deferred(
                    ui_popover_backdrop("notif-device-scope-backdrop", move |_, cx| {
                        let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
                    })
                    .child(
                        ui_popover_surface("notif-device-scope-popover", palette)
                            .absolute()
                            .top(px(46.0))
                            .left(outer_px)
                            .w(px(230.0))
                            .p_2p5()
                            .rounded(px(RADIUS_CARD_LG))
                                .gap_1()
                                .child(render_popover_menu_row(
                                    "notif-dev-pop-all",
                                    "全部设备",
                                    is_all_selected,
                                    palette,
                                    cx.listener(|this, _, _, cx| {
                                        this.device_menu_open = false;
                                        this.selected_device = NotificationDeviceScope::All;
                                        this.update_query(cx);
                                        this.confirm.clear();
                                        this.list.top();
                                        cx.notify();
                                    }),
                                ))
                                .when(has_devices, |menu| {
                                    menu.child(div().w_full().h(px(6.0)))
                                    .children(device_options.iter().enumerate().map(
                                        |(idx, opt)| {
                                            let is_sel = opt.scope.matches_option(&effective_scope);
                                            let next_scope = opt.scope.clone();
                                            render_popover_menu_row(
                                                ("notif-dev-pop-item", idx),
                                                &opt.label,
                                                is_sel,
                                                palette,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.device_menu_open = false;
                                                    this.selected_device = next_scope.clone();
                                                    this.update_query(cx);
                                                    this.confirm.clear();
                                                    this.list.top();
                                                    cx.notify();
                                                }),
                                            )
                                        },
                                    ))
                                })
                                .when(!has_devices, |menu| {
                                    menu.child(
                                        div()
                                            .px_3()
                                            .py_1p5()
                                            .text_size(px(FONT_CAPTION))
                                            .text_color(palette.text_muted)
                                            .child("暂无已发现设备"),
                                    )
                                }),
                        ),
                ))
            })
    }

    /// 渲染单条通知卡片：图标与右侧三段式内容（标题栏、正文、可选验证码操作）。
    #[allow(clippy::too_many_arguments)]
    fn render_notification_card(
        &self,
        idx: usize,
        item: &NotificationHistoryView,
        show_device_name: bool,
        card_bg: gpui::Hsla,
        compact: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        #[cfg(test)]
        self.cards_built.set(self.cards_built.get() + 1);
        let item_id = item.id;
        let code_to_copy = item.verify_code.clone();
        let has_code = !code_to_copy.is_empty();
        let is_single_line = item.content.is_empty() && !has_code;
        let meta = build_notification_card_meta(item);
        let row_copy_text = meta.copy_text;
        let avatar_bg: gpui::Hsla = if has_code {
            palette.accent_bg
        } else {
            palette.surface_subtle
        };

        div()
            .id(("notif-history-row", idx))
            .debug_selector(|| format!("notif-card-{idx}"))
            .group("notif-card")
            .w_full()
            .px(if compact { px(14.0) } else { px(16.0) })
            .py_3()
            .rounded(px(RADIUS_CARD))
            .bg(card_bg)
            .cursor_pointer()
            .hover(move |s| s.bg(palette.surface_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.services
                    .copy_text_with_toast(row_copy_text.clone(), "已复制通知内容", cx);
                let client = this.client.clone();
                let text_daemon = row_copy_text.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _ = client.clipboard().write_text(text_daemon).await;
                    })
                    .detach();
            }))
            .flex()
            .gap_3p5()
            .when(is_single_line, |el| el.items_center())
            .when(!is_single_line, |el| el.items_start())
            // 左侧应用图标：仅在缺失真实图标时绘制占位底色，避免圆角图标四角露底
            .child(
                div()
                    .when(!is_single_line, |el| el.mt(px(3.0)))
                    .w(px(40.0))
                    .h(px(40.0))
                    .rounded(px(RADIUS_CARD_SM))
                    .overflow_hidden()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when_some(item.app_icon_path.clone(), |avatar, path| {
                        avatar.child(
                            img(path)
                                .w_full()
                                .h_full()
                                .object_fit(gpui::ObjectFit::Contain),
                        )
                    })
                    .when(item.app_icon_path.is_none(), |avatar| {
                        avatar
                            .bg(avatar_bg)
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if has_code {
                                palette.accent
                            } else {
                                palette.text_primary
                            })
                            .child(meta.badge_char)
                    }),
            )
            // 右侧内容区：头部单轴对齐 + 正文全宽 + 验证码操作行
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .w_full()
                            .h(px(24.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    // 标题不设 flex_1，使短标题时应用标签紧贴右侧，长标题时自动截断
                                    .child(
                                        div()
                                            .min_w_0()
                                            .max_w_full()
                                            .truncate()
                                            .text_size(px(FONT_BODY_LG))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child(item.title.clone()),
                                    )
                                    .when_some(meta.app_tag, |row, app_tag| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .max_w(px(96.0))
                                                .truncate()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(5.0))
                                                .bg(palette.surface_subtle)
                                                .text_size(px(FONT_XS))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(palette.text_secondary)
                                                .child(app_tag),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(FONT_CAPTION))
                                            .text_color(palette.text_muted)
                                            .when_some(
                                                meta.device_label.filter(|_| show_device_name),
                                                |row, dev| {
                                                    row.child(
                                                        div()
                                                            .max_w(px(if compact {
                                                                88.0
                                                            } else {
                                                                128.0
                                                            }))
                                                            .truncate()
                                                            .child(dev),
                                                    )
                                                    .child(div().flex_shrink_0().child("·"))
                                                },
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .child(meta.time_label),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("notif-del-row", idx))
                                            .group("notif-del")
                                            .w(px(24.0))
                                            .h(px(24.0))
                                            .flex_shrink_0()
                                            .rounded(px(RADIUS_SM))
                                            .cursor_pointer()
                                            .opacity(0.55)
                                            .group_hover("notif-card", |s| s.opacity(1.0))
                                            .hover(move |s| s.bg(palette.danger_bg).opacity(1.0))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                let client = this.client.clone();
                                                this.update_snapshot(Domain::Notification, cx, |snapshot| {
                                                    snapshot
                                                        .notifications
                                                        .retain(|n| n.id != item_id);
                                                    snapshot.notification_sources.retain(|n| n.id != item_id);
                                                });
                                                cx.notify();
                                                let command = this.begin_snapshot_command(Domain::Notification, cx);
                                                cx.spawn(async move |this, cx| {
                                                    let result = client.notification().delete(vec![item_id]).await;
                                                    drop(command);
                                                    let _ = this.update(cx, |this, cx| {
                                                        if let Err(err) = result {
                                                            this.show_toast(format!("删除通知失败：{err}"), cx);
                                                        }
                                                        cx.notify();
                                                    });
                                                })
                                                .detach();
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                svg()
                                                    .path("icons/trash.svg")
                                                    .size(px(14.0))
                                                    .text_color(palette.text_muted)
                                                    .group_hover("notif-del", move |s| {
                                                        s.text_color(palette.danger)
                                                    }),
                                            ),
                                    ),
                            ),
                    )
                    .when(!item.content.is_empty(), |col| {
                        col.child(
                            div()
                                .w_full()
                                .pr_1()
                                .text_ellipsis()
                                .line_clamp(2)
                                .text_size(px(FONT_BODY_COMPACT))
                                .line_height(px(19.5))
                                .text_color(palette.text_secondary)
                                .child(item.content.clone()),
                        )
                    })
                    .when(has_code, |col| {
                        let code_val = code_to_copy.clone();
                        let code_lbl = format!("复制验证码 {code_val}");
                        col.child(
                            div().pt_1p5().flex().items_center().child(
                                ui_button(
                                    ("notif-copy-code", idx),
                                    code_lbl,
                                    ButtonVariant::AccentTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.services.copy_text_with_toast(
                                        code_val.clone(),
                                        format!("已复制验证码 {code_val}"),
                                        cx,
                                    );
                                    let client = this.client.clone();
                                    let code_daemon = code_val.clone();
                                    cx.background_executor()
                                        .spawn(async move {
                                            let _ = client.clipboard().write_text(code_daemon).await;
                                        })
                                        .detach();
                                })),
                            ),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod entity_tests {
    use super::*;
    use crate::application_api::AppSnapshot;
    use crate::gpui_app::store::test_support::TestBackend;
    use gpui::TestAppContext;

    #[gpui::test]
    fn notification_card_builds_follow_viewport_and_footer_is_reachable(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut snapshot = AppSnapshot {
                cross_device_flow_enabled: true,
                notification_relay_enabled: true,
                notifications_more: true,
                ..Default::default()
            };
            for id in 0..100 {
                snapshot.notifications.push(NotificationHistoryView::from_json(&serde_json::json!({
                    "id": id, "title": "示例通知",
                    "content": if id % 3 == 0 { "" } else { "两行示例\n第二行" },
                    "verify_code": if id % 3 == 1 { "示例验证码" } else { "" },
                })));
            }
            NotificationsView::new(ViewServices::with_snapshot(backend.client.clone(), snapshot, cx), cx)
        });
        cx.simulate_resize(gpui::size(px(850.0), px(510.0)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-card-0").is_some());
        assert!(cx.debug_bounds("notif-card-99").is_none());
        view.update(cx, |view, cx| {
            view.cards_built.set(0);
            let max_y = view.list.state.max_offset_for_scrollbar().y;
            assert!(max_y > px(6000.0));
            view.list.state.set_offset_from_scrollbar(gpui::point(px(0.), -max_y));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-load-more").is_some());
        assert!(cx.debug_bounds("notif-card-99").is_some());
        view.read_with(cx, |view, _| assert!((1..30).contains(&view.cards_built.get())));
    }

    #[gpui::test]
    fn escape_closes_device_popover_before_clearing_search(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            NotificationsView::new(services, cx)
        });
        let window = cx.add_window(|_, _| gpui::Empty);
        let window_handle = gpui::AnyWindowHandle::from(window);

        view.update(cx, |view, cx| {
            view.notification_search_input
                .update(cx, |input, cx| input.set_text_silent("验证码", cx));
            view.device_menu_open = true;
            assert!(view.has_open_popover());
        });

        let _ = cx.update_window(window_handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                // 首次 Esc 应仅收起设备菜单，保留搜索词
                assert!(view.handle_escape(window, cx));
                assert!(!view.has_open_popover());
                assert_eq!(view.notification_search_input.read(cx).text(), "验证码");

                // 再次 Esc 清空非空搜索框
                assert!(view.handle_escape(window, cx));
                assert!(view.notification_search_input.read(cx).text().is_empty());

                // 已为空时不再消耗 Esc
                assert!(!view.handle_escape(window, cx));
            });
        });
    }
}
