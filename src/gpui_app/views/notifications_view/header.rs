//! 通知页将设备筛选合入标题。条数按设备范围统计，只在菜单中展示，不受搜索和分页影响。

use super::{NotificationDeviceScope, NotificationsView, PageLayout, ThemePalette};
use crate::gpui_app::components::render_popover_menu_row;
use crate::gpui_app::components::tokens::{FONT_CAPTION, FONT_CAPTION_COMPACT};
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, svg, Context, Div, ElementId, MouseButton, Stateful};

impl NotificationsView {
    pub(super) fn scope_title(&self) -> &str {
        if self.selected_device == NotificationDeviceScope::All {
            return SidebarNavItem::Notifications.label();
        }
        self.scope_index
            .options
            .iter()
            .find(|opt| opt.scope.matches_option(&self.selected_device))
            .map_or(SidebarNavItem::Notifications.label(), |opt| &opt.label)
    }

    pub(super) fn device_selector(
        &self,
        layout: PageLayout,
        label: String,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let open = self.device_menu_open;
        div().child(
            div()
                .id("notif-device-scope-btn")
                .debug_selector(|| "page-scope".into())
                .group("notif-scope")
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.device_menu_open = !this.device_menu_open;
                    cx.notify();
                }))
                .child(
                    layout
                        .title(label, palette)
                        .max_w(px(if layout.compact { 190.0 } else { 250.0 }))
                        .group_hover("notif-scope", move |s| s.text_color(palette.accent)),
                )
                .child(
                    svg()
                        .path(if open {
                            "icons/chevron_up.svg"
                        } else {
                            "icons/chevron_down.svg"
                        })
                        .size(px(16.0))
                        .flex_shrink_0()
                        .text_color(if open {
                            palette.accent
                        } else {
                            palette.text_secondary
                        })
                        .group_hover("notif-scope", move |s| s.text_color(palette.accent)),
                ),
        )
    }

    pub(super) fn device_menu(
        &self,
        total: usize,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let row = |id: ElementId, label: &str, scope: NotificationDeviceScope, count: usize| {
            render_popover_menu_row(
                id,
                label,
                scope.matches_option(&self.selected_device),
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.device_menu_open = false;
                    this.selected_device = scope.clone();
                    this.update_query(cx);
                    this.confirm.clear();
                    this.list.top();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(FONT_CAPTION_COMPACT))
                    .text_color(palette.text_muted)
                    .child(match current_locale() {
                        Locale::ZhCn => format!("{count} 条"),
                        Locale::EnUs => count.to_string(),
                    }),
            )
        };
        let options = &self.scope_index.options;
        PageLayout::menu("notif-device-scope-popover", palette)
            .child(
                row(
                    "notif-dev-pop-all".into(),
                    tr("全部设备", "All Devices"),
                    NotificationDeviceScope::All,
                    total,
                )
                .debug_selector(|| "notif-scope-all".into()),
            )
            .when(!options.is_empty(), |menu| {
                menu.child(div().w_full().h(px(6.0)))
                    .children(options.iter().enumerate().map(|(idx, opt)| {
                        row(
                            ("notif-dev-pop-item", idx).into(),
                            &opt.label,
                            opt.scope.clone(),
                            opt.count,
                        )
                        .debug_selector(|| format!("notif-scope-device-{idx}"))
                    }))
            })
            .when(options.is_empty(), |menu| {
                menu.child(
                    div()
                        .px_3()
                        .py_1p5()
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.text_muted)
                        .child(tr("暂无已发现设备", "No devices found")),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_api::{AppSnapshot, NotificationSource};
    use crate::gpui_app::components::SIDEBAR_WIDTH_PX;
    use crate::gpui_app::store::{test_support::TestBackend, ViewServices};
    use crate::gpui_app::views::page::WorkspacePage;
    use gpui::TestAppContext;

    #[gpui::test]
    fn title_switches_device_without_displacing_search(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let long_name = "长名称示例手机".repeat(8);
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut snapshot = AppSnapshot::default();
            for (id, name) in [(1, long_name.as_str()), (2, "示例平板")] {
                snapshot.notification_sources.push(NotificationSource {
                    id,
                    device_name: name.into(),
                    peer_id: format!("example-peer-{id}"),
                });
            }
            let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
            NotificationsView::new(services, cx)
        });
        view.update(cx, |view, cx| view.on_activate(cx));
        let mut size = crate::gpui_app::workspace_window_sizes(true).1;
        size.width -= px(SIDEBAR_WIDTH_PX + 2.0);
        cx.simulate_resize(size);
        cx.run_until_parked();

        let title = cx.debug_bounds("page-title").unwrap();
        assert_eq!(cx.debug_bounds("page-scope"), Some(title));
        let search = cx.debug_bounds("page-search").unwrap();
        assert!(cx.debug_bounds("notif-scope-all").is_none());
        cx.simulate_click(title.center(), Default::default());
        cx.run_until_parked();
        let device = cx.debug_bounds("notif-scope-device-0").unwrap();
        cx.simulate_click(device.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("page-scope-menu").is_none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.scope_title(), long_name);
            assert_eq!(view.scope_index.ids.as_ref().unwrap().len(), 1);
        });
        let selected = cx.debug_bounds("page-title").unwrap();
        assert!(selected.right() < search.left());
        assert_eq!(cx.debug_bounds("page-search"), Some(search));

        cx.simulate_click(selected.center(), Default::default());
        cx.run_until_parked();
        let all = cx.debug_bounds("notif-scope-all").unwrap();
        cx.simulate_click(all.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("page-title"), Some(title));
        view.read_with(cx, |view, _| {
            assert_eq!(view.scope_title(), SidebarNavItem::Notifications.label());
            assert!(view.scope_index.ids.is_none());
        });
    }
}
