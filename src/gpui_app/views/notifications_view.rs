//! `通知流转`视图：按设备范围筛选、跨设备实时通知检索、一键提取验证码与历史清理。

mod header;
mod presentation;
mod row;
#[cfg(test)]
mod row_tests;
mod scope;

use gpui::{
    div, prelude::*, px, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, StatefulInteractiveElement, Styled, Window,
};

use crate::application_api::{events::Domain, Business, HistoryQuery};
use crate::gpui_app::components::{
    ui_button, ui_clear_history_button_with_scope, ButtonSize, ButtonVariant, MeasuredList,
    FONT_CAPTION, RADIUS_CARD_SM,
};
use crate::gpui_app::store::{ConfirmGuard, Confirmable, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{available_owner, impl_page_services, PageEvent, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::{ControlTab, SidebarNavItem};
use crate::i18n::{current_locale, tr, Locale};
use scope::{resolve_empty_state_copy, NotificationDeviceScope, ScopeIndex};

pub(crate) struct NotificationsView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    active: bool,
    selected_device: NotificationDeviceScope,
    scope_index: ScopeIndex,
    list: MeasuredList,
    list_dirty: bool,
    /// 已点击展开完整正文的通知记录 ID 集合。
    expanded_ids: std::collections::HashSet<i64>,
    #[cfg(test)]
    cards_built: std::cell::Cell<usize>,
    device_menu_open: bool,
    notification_search_input: Entity<TextInput>,
}
impl_page_services!(NotificationsView);
impl NotificationsView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let notification_search_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("搜索通知…", "Search notifications…"), false)
                .with_tab_index(10)
        });
        cx.subscribe(
            &notification_search_input,
            |this, _, _: &TextInputEvent, cx| {
                this.confirm.clear();
                this.update_query(cx);
                this.list.top();
                cx.notify();
            },
        )
        .detach();
        let account_generation = services.runtime.read(cx).account_generation();
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            if !matches!(
                domain,
                Domain::Account
                    | Domain::Notification
                    | Domain::Relay
                    | Domain::Settings
                    | Domain::Device
            ) {
                return;
            }
            let generation = runtime.read(cx).account_generation();
            if matches!(
                domain,
                Domain::Account | Domain::Notification | Domain::Settings
            ) {
                this.list_dirty = true;
            }
            if generation != this.account_generation {
                this.account_generation = generation;
                this.scope_index = ScopeIndex::default();
                this.selected_device = NotificationDeviceScope::All;
                this.device_menu_open = false;
                this.confirm.clear();
                this.expanded_ids.clear();
                this.notification_search_input
                    .update(cx, |i, cx| i.set_text_silent("", cx));
            }
            if matches!(
                domain,
                Domain::Device | Domain::Notification | Domain::Account
            ) {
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
            expanded_ids: std::collections::HashSet::new(),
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
        self.query_history(
            Domain::Notification,
            HistoryQuery::Notifications {
                ids: self.scope_index.ids.clone(),
                search: self
                    .notification_search_input
                    .read(cx)
                    .text()
                    .trim()
                    .to_string(),
            },
            cx,
        );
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
        self.confirm.clear();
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
        self.show_toast(tr("正在刷新状态", "Refreshing…"), cx);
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
        let scope_label = self.scope_title().to_string();
        let show_device_name = self.scope_index.show_device_names();

        let query_empty = self
            .notification_search_input
            .read(cx)
            .text()
            .trim()
            .is_empty();
        let total_count = snap.notification_sources.len().max(snap.notifications.len());
        let can_clear = query_empty
            && matches!(self.selected_device, NotificationDeviceScope::All)
            && total_count > 0;
        let notifications = snap.notifications.clone();
        let more = snap.notifications_more;
        let today = chrono::Local::now().date_naive();
        let layout = PageLayout::for_records(window_width);
        let clear_confirming = self.confirm.as_deref() == Some("clear_notifications");
        let banner_info: Option<(&'static str, &'static str)> = if !snap.cross_device_flow_enabled {
            Some((
                tr("跨设备流转已关闭", "Cross-Device Continuity Is Off"),
                tr(
                    "在「设置 → 设备互联」中开启后即可同步手机通知",
                    "Enable in Settings → Interconnect to sync phone notifications",
                ),
            ))
        } else if available_owner(snap.device_profile, Business::Notification).is_none() {
            Some((
                tr("通知流转暂不可用", "Notification Relay Unavailable"),
                tr(
                    "在「设置 → 设备互联」中选择支持通知流转的身份，并检查其证书",
                    "Choose a compatible identity in Settings → Interconnect and check its certificate.",
                ),
            ))
        } else if !snap.notification_relay_enabled {
            Some((
                tr("跨设备通知流转已关闭", "Notification Sync Is Off"),
                tr(
                    "在「设置 → 设备互联」中开启后即可同步手机通知",
                    "Enable in Settings → Interconnect to sync phone notifications",
                ),
            ))
        } else {
            None
        };
        let show_top_banner = banner_info.is_some() && !(notifications.is_empty() && query_empty);
        let notice_rows = usize::from(show_top_banner || notifications.is_empty());
        self.list.update(
            notice_rows + notifications.len() + usize::from(more),
            88.0,
            std::mem::take(&mut self.list_dirty),
        );
        let (empty_title, empty_subtitle) = resolve_empty_state_copy(
            &self.selected_device,
            &scope_label,
            query_empty,
            device_options,
            &snap.notification_relay,
        );

        let title = self.device_selector(layout, scope_label, palette, cx);
        let menu = self
            .device_menu_open
            .then(|| self.device_menu(snap.notification_sources.len(), palette, cx));
        let tools = div()
            .child(PageLayout::search(
                &self.notification_search_input,
                palette,
                cx,
            ))
            .when(total_count > 0, |tools| {
                let action = if can_clear {
                    let confirm_label = notifications_clear_confirm_label(total_count);
                    ui_clear_history_button_with_scope(
                        "notif-view-clear-btn",
                        tr("清空全部通知历史", "Clear all notification history"),
                        confirm_label,
                        clear_confirming,
                        palette,
                    )
                    .when(!clear_confirming, |button| {
                        PageLayout::trailing_icon(button).debug_selector(|| "notif-clear".into())
                    })
                    .when(clear_confirming, |button| {
                        button.debug_selector(|| "notif-clear-confirm".into())
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.request_confirm("clear_notifications", cx) {
                            return;
                        }
                        let client = this.client.clone();
                        let toast_msg = tr("已清空通知历史", "Notification history cleared");
                        this.expanded_ids.clear();
                        this.list_dirty = true;
                        this.update_snapshot(Domain::Notification, cx, |snapshot| {
                            snapshot.notifications.clear();
                            snapshot.notification_sources.clear();
                            snapshot.notifications_more = false;
                        });
                        cx.notify();
                        let command = this.begin_snapshot_command(Domain::Notification, cx);
                        cx.spawn(async move |this, cx| {
                            let result = client.notification().clear().await;
                            drop(command);
                            let _ = this.update(cx, |this, cx| {
                                match result {
                                    Ok(()) => this.show_toast(toast_msg, cx),
                                    Err(err) => this.show_toast(
                                        match current_locale() {
                                            Locale::ZhCn => format!("清理通知失败：{err}"),
                                            Locale::EnUs => {
                                                format!("Failed to clear notifications: {err}")
                                            }
                                        },
                                        cx,
                                    ),
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }))
                    .into_any_element()
                } else {
                    // 筛选单设备或搜索隐藏全局清空入口时保留等宽占位，避免搜索框横向跳动。
                    PageLayout::trailing_icon(div().size(px(28.0)).flex_shrink_0())
                        .into_any_element()
                };
                tools.child(PageLayout::actions().child(action))
            });
        let list = self.list.render_parts(
            "notifications-view-scroll",
            cx.processor(move |this, row: usize, _, cx| {
                let container = div().w_full().px(layout.inset);
                if row >= notice_rows {
                    let idx = row - notice_rows;
                    if idx < notifications.len() {
                        let row = presentation::NotificationRow::new(
                            &notifications,
                            idx,
                            today,
                            show_device_name,
                        );
                        return container
                            .child(this.render_notification_row(idx, row, palette, cx))
                            .into_any_element();
                    }
                    let load_more = ui_button(
                        "notif-load-more",
                        tr("加载更多通知", "Load More"),
                        ButtonVariant::Subtle,
                        ButtonSize::Sm,
                        palette,
                    )
                    .debug_selector(|| "notif-load-more".into())
                    .rounded_full()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_more(Domain::Notification, cx);
                    }));
                    return container
                        .flex()
                        .justify_center()
                        .pb_6()
                        .child(load_more)
                        .into_any_element();
                }

                let settings = |label: &'static str, variant| {
                    ui_button(
                        "notif-open-settings-btn",
                        label,
                        variant,
                        ButtonSize::Sm,
                        palette,
                    )
                    .rounded_full()
                    .on_click(cx.listener(|_, _, window, cx| {
                        cx.emit(PageEvent::OpenControl(
                            ControlTab::Interconnect,
                            window.window_handle(),
                        ));
                    }))
                };
                container
                    .pb_2p5()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .when_some(banner_info.filter(|_| show_top_banner), |el, (title, _)| {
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
                                        .child(match current_locale() {
                                            Locale::ZhCn => {
                                                format!("{title}，不再接收新的手机通知")
                                            }
                                            Locale::EnUs => {
                                                format!("{title}. New phone notifications are paused.")
                                            }
                                        }),
                                )
                                .child(settings(tr("设置", "Settings"), ButtonVariant::Subtle)),
                        )
                    })
                    .when(notifications.is_empty(), |el| {
                        let empty = match banner_info.filter(|_| query_empty) {
                            Some((title, subtitle)) => PageLayout::empty_state(
                                SidebarNavItem::Notifications,
                                title,
                                subtitle,
                                palette,
                            )
                            .child(div().pt_3().child(settings(
                                tr("前往开启", "Enable"),
                                ButtonVariant::AccentTint,
                            ))),
                            None => PageLayout::empty_state(
                                SidebarNavItem::Notifications,
                                empty_title.clone(),
                                empty_subtitle.clone(),
                                palette,
                            ),
                        };
                        el.child(empty)
                    })
                    .into_any_element()
            }),
        );
        layout
            .scope_title_page(title, palette, tools, menu, cx)
            .bg(palette.list_canvas)
            .child(PageLayout::body().child(PageLayout::record_list(list)))
    }
}

/// 生成写明全部通知条数的清空确认文案。
fn notifications_clear_confirm_label(total_count: usize) -> String {
    match current_locale() {
        Locale::ZhCn => format!("确认清空全部 {total_count} 条通知"),
        Locale::EnUs => format!("Clear All {total_count} Notifications"),
    }
}

#[cfg(test)]
mod entity_tests {
    use super::*;
    use crate::application_api::{AppSnapshot, NotificationHistoryView, NotificationSource};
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
                snapshot
                    .notifications
                    .push(NotificationHistoryView::from_json(&serde_json::json!({
                        "id": id, "title": "示例通知",
                        "content": if id % 3 == 0 { "" } else { "两行示例\n第二行" },
                        "verify_code": if id % 3 == 1 { "示例验证码" } else { "" },
                    })));
            }
            NotificationsView::new(
                ViewServices::with_snapshot(backend.client.clone(), snapshot, cx),
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(850.0), px(510.0)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-card-0").is_some());
        assert!(cx.debug_bounds("notif-card-99").is_none());
        view.update(cx, |view, cx| {
            view.cards_built.set(0);
            let max_y = view.list.state.max_offset_for_scrollbar().y;
            assert!(max_y > px(6000.0));
            view.list
                .state
                .set_offset_from_scrollbar(gpui::point(px(0.), -max_y));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-load-more").is_some());
        assert!(cx.debug_bounds("notif-card-99").is_some());
        view.read_with(cx, |view, _| {
            assert!((1..30).contains(&view.cards_built.get()))
        });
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

    #[gpui::test]
    fn clear_button_hides_on_device_scope_or_search_and_resets_confirm(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        backend.client.system().shutdown();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut snapshot = AppSnapshot {
                cross_device_flow_enabled: true,
                notification_relay_enabled: true,
                ..Default::default()
            };
            for (id, device) in [(1, "示例手机"), (2, "示例平板")] {
                snapshot
                    .notifications
                    .push(NotificationHistoryView::from_json(&serde_json::json!({
                        "id": id,
                        "device_name": device,
                        "title": format!("示例通知 {id}"),
                        "content": "示例正文",
                    })));
                snapshot.notification_sources.push(NotificationSource {
                    id,
                    peer_id: format!("example-peer-{id}"),
                    device_name: device.into(),
                });
            }
            NotificationsView::new(
                ViewServices::with_snapshot(backend.client.clone(), snapshot, cx),
                cx,
            )
        });
        view.update(cx, |view, cx| view.on_activate(cx));
        cx.simulate_resize(gpui::size(px(850.0), px(510.0)));
        cx.run_until_parked();

        // 全部设备且无搜索词时展示全局清空入口，点击后进入确认态。
        let clear = cx.debug_bounds("notif-clear").unwrap();
        cx.simulate_click(clear.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-clear").is_none());
        assert!(cx.debug_bounds("notif-clear-confirm").is_some());

        // 切换为单设备筛选时隐藏全局清空入口并重置确认态。
        let scope = cx.debug_bounds("page-scope").unwrap();
        cx.simulate_click(scope.center(), Default::default());
        cx.run_until_parked();
        let device = cx.debug_bounds("notif-scope-device-0").unwrap();
        cx.simulate_click(device.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-clear").is_none());
        assert!(cx.debug_bounds("notif-clear-confirm").is_none());

        // 切回全部设备后恢复图标态，不再保留旧确认态。
        let scope = cx.debug_bounds("page-scope").unwrap();
        cx.simulate_click(scope.center(), Default::default());
        cx.run_until_parked();
        let all = cx.debug_bounds("notif-scope-all").unwrap();
        cx.simulate_click(all.center(), Default::default());
        cx.run_until_parked();
        let clear = cx.debug_bounds("notif-clear").unwrap();
        assert!(cx.debug_bounds("notif-clear-confirm").is_none());

        // 再次进入确认态后输入搜索词，清空入口隐藏并重置确认态。
        cx.simulate_click(clear.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-clear-confirm").is_some());
        let search = cx.debug_bounds("page-search").unwrap();
        cx.simulate_click(search.center(), Default::default());
        cx.simulate_keystrokes("x");
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-clear").is_none());
        assert!(cx.debug_bounds("notif-clear-confirm").is_none());

        // 清空搜索词后恢复图标态。
        let search_clear = cx.debug_bounds("page-search-clear").unwrap();
        cx.simulate_click(search_clear.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notif-clear").is_some());
        assert!(cx.debug_bounds("notif-clear-confirm").is_none());
    }
}
