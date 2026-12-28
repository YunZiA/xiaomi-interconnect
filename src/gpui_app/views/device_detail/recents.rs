//! 最近应用默认显示一行图标，展开后提供带名称的应用列表。剪贴板使用工作台通用的单行摘要。

use gpui::{
    div, img, prelude::*, px, Context, Div, FontWeight, ObjectFit, Role, Stateful, StyledImage,
};

use super::super::recent_apps::RecentAppsSync;
use super::{AppSnapshot, DetailHint, DeviceDetail, InterconnectView};
use crate::application_api::{events::Domain, RecentAppView};
use crate::gpui_app::components::{
    render_clipboard_row, virtual_scroll_list_parts, ClipboardRowScope, FONT_BODY_LG, FONT_CAPTION,
    RADIUS_CONTROL, RADIUS_MD,
};
use crate::gpui_app::views::page::PageEvent;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};

pub(super) const APP_PREVIEW_LIMIT: usize = 4;

impl DeviceDetail<'_> {
    pub(super) fn recent_apps(
        &self,
        apps: Vec<RecentAppView>,
        expanded: bool,
        sync: &RecentAppsSync,
        cx: &mut Context<InterconnectView>,
    ) -> Option<Div> {
        if !self.device.supports_mirror() && apps.is_empty() {
            return None;
        }
        let palette = self.palette;
        let count = apps.len();
        let has_more = count > APP_PREVIEW_LIMIT;
        let loading = sync.loading();
        let name = self.device.name.clone();
        let key = "dev-detail-query-recent-apps-btn";
        let refresh = div()
            .id(key)
            .debug_selector(|| key.into())
            .role(Role::Button)
            .aria_label(tr("刷新最近应用", "Refresh recent apps"))
            .h(px(28.0))
            .px_1p5()
            .flex()
            .items_center()
            .rounded(px(RADIUS_MD))
            .text_color(palette.text_secondary)
            .child(if loading {
                tr("同步中…", "Syncing…")
            } else {
                tr("刷新", "Refresh")
            })
            .ml_auto()
            .when(count > 0 && !expanded, |button| {
                button
                    .invisible()
                    .group_hover("recent-apps", |s| s.visible())
            })
            .when(!loading, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(palette.surface_hover).text_color(palette.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_recent_apps(Some(name.clone()), cx);
                    }))
            });
        let entries = apps
            .into_iter()
            .take(if expanded { count } else { APP_PREVIEW_LIMIT })
            .enumerate()
            .map(|(index, app)| self.recent_app(index, app, expanded, cx));
        let mut header = div()
            .w_full()
            .pl(px(18.0))
            .pr_3()
            .h(px(34.0))
            .flex()
            .items_center()
            .text_size(px(FONT_CAPTION))
            .text_color(if expanded || palette.is_dark {
                palette.text_secondary
            } else {
                palette.text_muted
            })
            .child(if count == 0 && !loading {
                tr("暂无最近应用", "No recent apps")
            } else {
                tr("最近应用", "Recent Apps")
            });
        let grid = if expanded {
            Some(
                div()
                    .debug_selector(|| "dev-detail-app-grid".into())
                    .w_full()
                    .px_3()
                    .flex()
                    .flex_wrap()
                    .children(entries),
            )
        } else {
            if count > 0 {
                header = header.child(div().ml_3().flex().children(entries));
            }
            None
        };
        header = header
            .when(sync.available(), |row| row.child(refresh))
            .when(has_more, |row| {
                row.child(
                    div()
                        .id("dev-detail-all-apps")
                        .debug_selector(|| "dev-detail-all-apps".into())
                        .role(Role::Button)
                        .aria_expanded(expanded)
                        .aria_label(if expanded {
                            tr("收起最近应用", "Collapse recent apps")
                        } else {
                            tr("查看全部最近应用", "View all recent apps")
                        })
                        .when(sync.available(), |button| button.ml_2())
                        .when(!sync.available(), |button| button.ml_auto())
                        .w(px(60.0))
                        .h(px(28.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(RADIUS_MD))
                        .cursor_pointer()
                        .text_color(palette.accent)
                        .hover(move |s| s.bg(palette.surface_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.recent_apps_expanded = !this.recent_apps_expanded;
                            cx.notify();
                        }))
                        .child(if expanded {
                            tr("收起", "Less")
                        } else {
                            tr("查看全部", "View All")
                        }),
                )
            });
        Some(
            div()
                .group("recent-apps")
                .debug_selector(|| "dev-detail-recent-apps".into())
                .w_full()
                .flex()
                .flex_col()
                .child(header)
                .children(grid),
        )
    }

    fn recent_app(
        &self,
        index: usize,
        app: RecentAppView,
        expanded: bool,
        cx: &mut Context<InterconnectView>,
    ) -> Stateful<Div> {
        let palette = self.palette;
        let id = self.device.id.clone();
        let label = app.display_name().to_string();
        let launch_label = label.clone();
        let package = app.package_name;
        let initial = label
            .chars()
            .next()
            .unwrap_or(match current_locale() {
                Locale::ZhCn => '应',
                Locale::EnUs => 'A',
            });
        let fallback = move || {
            div()
                .size(px(22.0))
                .flex_shrink_0()
                .rounded(px(RADIUS_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.subtle_btn_bg)
                .text_color(palette.text_secondary)
                .text_size(px(FONT_CAPTION))
                .font_weight(FontWeight::MEDIUM)
                .child(initial.to_string())
                .into_any_element()
        };
        let icon = if let Some(path) = app.app_icon_path {
            img(path)
                .size(px(22.0))
                .flex_shrink_0()
                .aspect_square()
                .rounded(px(RADIUS_CONTROL))
                .object_fit(ObjectFit::Contain)
                .with_fallback(fallback)
                .into_any_element()
        } else {
            fallback()
        };
        div()
            .id(("dev-detail-open-recent-app-btn", index))
            .debug_selector(|| format!("dev-detail-app-{index}"))
            .role(Role::Button)
            .aria_label(match current_locale() {
                Locale::ZhCn => format!("在独立窗口打开{label}"),
                Locale::EnUs => format!("Open {label} in a standalone window"),
            })
            .w(px(if expanded { 128.0 } else { 38.0 }))
            .h(px(if expanded { 38.0 } else { 34.0 }))
            .rounded(px(RADIUS_MD))
            .flex()
            .items_center()
            .when(!expanded, |button| button.justify_center())
            .when(expanded, |button| button.px_1p5().gap_2())
            .cursor_pointer()
            .text_color(palette.text_primary)
            .text_size(px(FONT_CAPTION))
            .child(icon)
            .when(expanded, |button| {
                button.child(div().min_w_0().truncate().child(label.clone()))
            })
            .hover(move |s| s.bg(palette.surface_hover))
            .tooltip(move |_, cx| cx.new(|_| DetailHint(label.clone(), palette)).into())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.launch_recent_app(id.clone(), package.clone(), launch_label.clone(), cx);
            }))
    }

    pub(super) fn clipboard(
        &self,
        snapshot: &AppSnapshot,
        visible_rows: usize,
        cx: &mut Context<InterconnectView>,
    ) -> Div {
        let palette = self.palette;
        let items = snapshot.history.clone();
        let count = items.len();
        let more = snapshot.history_more;
        let heading = div()
            .debug_selector(|| "dev-detail-clipboard-heading".into())
            .w_full()
            .h(px(26.0))
            .pl_3()
            .pr_2()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(FONT_BODY_LG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(tr("最近剪贴板", "Recent Clipboard")),
            )
            .when(more || count > visible_rows, |row| {
                row.child(
                    div()
                        .id("dev-detail-all-clip-btn")
                        .debug_selector(|| "dev-detail-all-clip-btn".into())
                        .role(Role::Button)
                        .aria_label(tr("查看全部剪贴板记录", "View all clipboard history"))
                        .px_1()
                        .h_full()
                        .flex()
                        .items_center()
                        .rounded(px(RADIUS_MD))
                        .text_color(palette.accent)
                        .cursor_pointer()
                        .hover(move |style| style.bg(palette.surface_hover))
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PageEvent::Navigate(SidebarNavItem::Clipboard));
                        }))
                        .child(tr("查看全部", "View All")),
                )
            });
        div()
            .debug_selector(|| "dev-detail-clipboard".into())
            .w_full()
            .border_t_1()
            .border_color(palette.border)
            .pt_3()
            .flex()
            .flex_col()
            .gap_1p5()
            .text_size(px(FONT_CAPTION))
            .text_color(palette.text_secondary)
            .child(heading)
            .map(|section| {
                if count == 0 {
                    return section.child(
                        div()
                            .py_4()
                            .text_center()
                            .child(tr("暂无剪贴板记录", "No clipboard history")),
                    );
                }
                let height =
                    ClipboardRowScope::SingleDevice.row_height() * count.min(visible_rows) as f32;
                let (rows, track) = virtual_scroll_list_parts(
                    super::CLIPBOARD_SCROLL,
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        if more && count.saturating_sub(range.end) <= 2 {
                            this.load_more(Domain::Clipboard, cx);
                        }
                        range
                            .map(|index| {
                                render_clipboard_row(
                                    items[index].clone(),
                                    ClipboardRowScope::SingleDevice,
                                    palette,
                                    cx,
                                    |_, item, cx| cx.emit(PageEvent::CopyClipboard(item)),
                                    |_, id, cx| cx.emit(PageEvent::ToggleClipboardFavorite(id)),
                                    |_, item, cx| cx.emit(PageEvent::OpenItemDetail(item)),
                                )
                            })
                            .collect()
                    }),
                );
                section.child(
                    rows.group(super::CLIPBOARD_SCROLL)
                        .debug_selector(|| "dev-detail-clipboard-list".into())
                        .flex_shrink_0()
                        .h(height)
                        .when(count > visible_rows, |rows| {
                            rows.child(
                                track
                                    .debug_selector(|| "dev-detail-clipboard-track".into())
                                    .invisible()
                                    .group_hover(super::CLIPBOARD_SCROLL, |style| style.visible()),
                            )
                        }),
                )
            })
    }
}
