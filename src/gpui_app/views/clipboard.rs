//! 剪贴板历史列表视图与记录详情子页面（单栏极简工具条、虚拟化滚动、单击即复制与清空保护）。

use crate::gpui_app::components::tokens::{
    FONT_BODY_LG, FONT_BODY_SM, RADIUS_CARD, RADIUS_CARD_SM,
};
use std::path::PathBuf;

use gpui::{
    div, img, prelude::*, px, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled,
};

use crate::application_api::{
    events::Domain, ClipboardItemView, HistoryFilter, HistoryQuery, SystemApi,
};
use crate::gpui_app::components::{
    render_clipboard_row, reset_scroll, ui_button, ui_clear_history_button_with_scope,
    ui_icon_button, ui_segmented_control, ButtonSize, ButtonVariant, ClipboardRowScope,
    IconButtonExt, SegmentedOption, SegmentedSize,
};
use crate::gpui_app::components::{scroll_view, virtual_scroll_list_parts};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use gpui::ClipboardItem;

use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{App, Entity, Focusable, Render, Window};

mod actions;

pub(crate) struct ClipboardView {
    services: ViewServices,
    confirm: ConfirmGuard,
    detail_id: Option<i64>,
    filter: HistoryFilter,
    search_input: Entity<TextInput>,
    search_query: String,
    search_open: bool,
    clipboard_sort_asc: bool,
    item_detail_text_input: Entity<TextInput>,
}
impl_page_services!(ClipboardView);
impl ClipboardView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("搜索剪贴板…", "Search clipboard…"), false)
                .with_tab_index(10)
        });
        let item_detail_text_input = cx.new(|cx| {
            TextInput::new(cx, "", false)
                .with_multiline(true)
                .with_read_only(true)
        });
        cx.subscribe(&search_input, |this, _, event: &TextInputEvent, cx| {
            let (TextInputEvent::Changed(text) | TextInputEvent::Submitted(text)) = event;
            this.search_query = text.clone();
            this.confirm.clear();
            this.update_query(cx);
            reset_scroll("clipboard-virtual-list");
            cx.notify();
        })
        .detach();
        cx.subscribe(&services.runtime, |this, runtime, domain, cx| {
            if !matches!(
                domain,
                Domain::Clipboard | Domain::Settings | Domain::Account
            ) {
                return;
            }
            if let Some(detail_id) = this.detail_id {
                if !runtime
                    .read(cx)
                    .snapshot()
                    .history
                    .iter()
                    .any(|item| item.id == detail_id)
                {
                    this.detail_id = None;
                    this.confirm.clear();
                    cx.emit(PageEvent::CloseItemDetail);
                }
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            detail_id: None,
            filter: HistoryFilter::All,
            search_input,
            search_query: String::new(),
            search_open: false,
            clipboard_sort_asc: false,
            item_detail_text_input,
        }
    }
    /// 根据记录 ID 从当前快照历史动态解析详情项，确保收藏、时间等变更单源实时反映。
    pub(crate) fn active_detail(&self, cx: &App) -> Option<ClipboardItemView> {
        let id = self.detail_id?;
        self.snapshot(cx)
            .history
            .iter()
            .find(|item| item.id == id)
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn detail_id_for_test(&self) -> Option<i64> {
        self.detail_id
    }
    fn request_detail(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        cx.emit(PageEvent::OpenItemDetail(item));
    }
    pub(crate) fn show_detail(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        self.item_detail_text_input
            .update(cx, |input, cx| input.set_text(item.content.clone(), cx));
        self.confirm.clear();
        reset_scroll("item-detail-scroll");
        self.detail_id = Some(item.id);
        cx.notify();
    }
    pub(crate) fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.detail_id = None;
        self.clear_confirmation(cx);
        cx.notify();
    }
    fn update_query(&self, cx: &mut Context<Self>) {
        self.query_history(
            Domain::Clipboard,
            HistoryQuery::Clipboard {
                filter: self.filter,
                search: self.search_query.trim().to_string(),
                ascending: self.clipboard_sort_asc,
            },
            cx,
        );
    }
}
impl WorkspacePage for ClipboardView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.filter = HistoryFilter::All;
        self.confirm.clear();
        self.update_query(cx);
        reset_scroll("clipboard-virtual-list");
        cx.notify();
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.clear_confirmation(cx);
        self.query_history(Domain::Clipboard, HistoryQuery::Hidden, cx);
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.detail_id.is_some() {
            return false;
        }
        if !self.search_query.is_empty() || self.search_open {
            self.search_query.clear();
            self.search_open = false;
            self.confirm.clear();
            self.search_input.update(cx, |input, cx| input.clear(cx));
            cx.notify();
            return true;
        }
        false
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.search_open = true;
        window.focus(&self.search_input.read(cx).focus_handle(cx), cx);
        cx.notify();
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(Domain::Clipboard, cx);
        self.show_toast(tr("正在刷新状态", "Refreshing…"), cx);
    }
}
impl Render for ClipboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let width = f32::from(window.bounds().size.width);
        if let Some(item) = self.active_detail(cx) {
            self.render_item_detail_subpage(&item, palette, width, cx)
                .into_any_element()
        } else {
            self.render_clipboard_view(palette, width, cx)
                .into_any_element()
        }
    }
}

impl ClipboardView {
    pub(crate) fn render_clipboard_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.snapshot(cx);
        let filtered_len = snapshot.history.len();
        let loaded_clearable = snapshot.history.iter().filter(|i| !i.is_favorite).count();
        let clearable_count = if snapshot.history_more {
            snapshot.history_clearable_count.max(loaded_clearable)
        } else {
            loaded_clearable
        };
        let has_favorites =
            snapshot.history_has_favorites || snapshot.history.iter().any(|i| i.is_favorite);
        let show_clear = self.filter == HistoryFilter::All
            && self.search_query.trim().is_empty()
            && clearable_count > 0;
        let sort_asc = self.clipboard_sort_asc;
        let clear_confirming = self.confirm.as_deref() == Some("clear_clipboard");
        let layout = PageLayout::for_records(window_width);
        let filters = ui_segmented_control(
            SegmentedSize::Page,
            false,
            palette,
            HistoryFilter::ALL
                .into_iter()
                .map(|filter| SegmentedOption {
                    id: ("filter-chip", filter as usize).into(),
                    label: filter.label().into(),
                    selected: self.filter == filter,
                    on_click: Box::new(cx.listener(move |this, _, _, cx| {
                        this.filter = filter;
                        this.confirm.clear();
                        this.update_query(cx);
                        reset_scroll("clipboard-virtual-list");
                        cx.notify();
                    })),
                })
                .collect(),
        );

        layout
            .page(
                SidebarNavItem::Clipboard,
                palette,
                div()
                    .child(PageLayout::search(&self.search_input, palette, cx))
                    .child(
                        PageLayout::actions()
                            .child({
                                let sort_hint = if sort_asc {
                                    tr("切换为最新记录优先", "Sort newest first")
                                } else {
                                    tr("切换为最早记录优先", "Sort oldest first")
                                };
                                let sort = ui_icon_button(
                                    "clipboard-sort-header",
                                    "icons/sort.svg",
                                    if sort_asc {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .with_hint(sort_hint, palette)
                                .debug_selector(|| "clipboard-sort".into())
                                .when(sort_asc, |b| b.bg(palette.accent_bg))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.clipboard_sort_asc = !this.clipboard_sort_asc;
                                        this.update_query(cx);
                                        reset_scroll("clipboard-virtual-list");
                                        this.show_toast(
                                            if this.clipboard_sort_asc {
                                                tr("已切换为最早记录优先", "Sorted oldest first")
                                            } else {
                                                tr("已切换为最新记录优先", "Sorted newest first")
                                            },
                                            cx,
                                        );
                                        cx.notify();
                                    },
                                ));
                                if show_clear {
                                    sort
                                } else {
                                    PageLayout::trailing_icon(sort)
                                }
                            })
                            .when(show_clear, |row| {
                                let confirm_label = clipboard_clear_confirm_label(
                                    clearable_count,
                                    has_favorites,
                                );
                                row.child(
                                    ui_clear_history_button_with_scope(
                                        "bottom-clear-rose-btn",
                                        tr("清空剪贴板历史", "Clear clipboard history"),
                                        confirm_label,
                                        clear_confirming,
                                        palette,
                                    )
                                    .when(!clear_confirming, |button| {
                                        PageLayout::trailing_icon(button)
                                            .debug_selector(|| "clipboard-clear".into())
                                    })
                                    .when(clear_confirming, |button| {
                                        button.debug_selector(|| "clipboard-clear-confirm".into())
                                    })
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            if this.request_confirm("clear_clipboard", cx) {
                                                this.clear_history(cx);
                                            }
                                        },
                                    )),
                                )
                            }),
                    ),
            )
            .bg(palette.list_canvas)
            .child(layout.filters().child(filters))
            .child(PageLayout::body().child(if filtered_len == 0 {
                div()
                    .w_full()
                    .px(layout.inset)
                    .child(PageLayout::empty_state(
                        SidebarNavItem::Clipboard,
                        if !self.search_query.is_empty() {
                            tr("没有匹配的剪贴板记录", "No matching clipboard items")
                        } else {
                            tr("暂无剪贴板记录", "No clipboard history")
                        },
                        "",
                        palette,
                    ))
                    .into_any_element()
            } else {
                let items_for_list = snapshot.history.clone();
                let more = snapshot.history_more;
                PageLayout::record_list(virtual_scroll_list_parts(
                    "clipboard-virtual-list",
                    filtered_len,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        if more && range.end.saturating_add(5) >= filtered_len {
                            this.load_more(Domain::Clipboard, cx);
                        }
                        range
                            .map(|idx| {
                                let item = items_for_list[idx].clone();
                                layout
                                    .record_slot()
                                    .child(this.render_resources_clipboard_row(item, palette, cx))
                                    .into_any_element()
                            })
                            .collect()
                    }),
                ))
                .into_any_element()
            }))
    }

    fn render_resources_clipboard_row(
        &self,
        item: ClipboardItemView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        render_clipboard_row(
            item,
            ClipboardRowScope::AllDevices,
            palette,
            cx,
            Self::copy_record,
            Self::toggle_favorite,
            Self::request_detail,
        )
    }

    pub(crate) fn render_item_detail_subpage(
        &self,
        item: &ClipboardItemView,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let item_copy = item.clone();
        let item_image_copy = item.clone();
        let item_fav_id = item.id;
        let item_del_id = item.id;
        let is_fav = item.is_favorite;
        let exists = item.file_exists();
        let is_media_or_file = item.is_file() || item.is_image();
        let local_parent_dir = if is_media_or_file && exists {
            let p = PathBuf::from(&item.content);
            p.parent().map(|d| d.to_path_buf()).or(Some(p))
        } else {
            None
        };
        let del_confirm_key = format!("clip_del:{item_del_id}");
        let del_confirming = self.confirm.as_deref() == Some(del_confirm_key.as_str());
        let layout = PageLayout::new(window_width);

        scroll_view(
            "item-detail-scroll",
            div()
                .w_full()
                .px(layout.inset)
                .pb_6()
                .gap_3()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(FONT_BODY_SM))
                                .text_color(palette.text_secondary)
                                .child(if item.is_file() {
                                    format!(
                                        "{}  ·  {}  ·  {}",
                                        item.source_label(),
                                        item.relative_time(),
                                        item.mime_type
                                    )
                                } else {
                                    format!("{}  ·  {}", item.source_label(), item.relative_time())
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap_1p5()
                                .child(
                                    ui_button(
                                        "detail-fav-btn",
                                        if is_fav {
                                            tr("已收藏", "Favorited")
                                        } else {
                                            tr("收藏", "Favorite")
                                        },
                                        if is_fav {
                                            ButtonVariant::AccentTint
                                        } else {
                                            ButtonVariant::Subtle
                                        },
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.toggle_favorite(item_fav_id, cx);
                                        },
                                    )),
                                )
                                .when_some(local_parent_dir, |row, dir_path| {
                                    row.child(
                                        ui_button(
                                            "detail-open-dir-btn",
                                            tr("所在目录", "Show in Folder"),
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    SystemApi::open_local_path(&dir_path)
                                                {
                                                    this.show_toast(
                                                        match current_locale() {
                                                            Locale::ZhCn => {
                                                                format!("打开目录失败：{err}")
                                                            }
                                                            Locale::EnUs => {
                                                                format!(
                                                                    "Failed to open folder: {err}"
                                                                )
                                                            }
                                                        },
                                                        cx,
                                                    );
                                                }
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    ui_button(
                                        "detail-copy-btn",
                                        tr("复制", "Copy"),
                                        ButtonVariant::Primary,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.copy_record(item_copy.clone(), cx);
                                        },
                                    )),
                                )
                                .child(
                                    ui_button(
                                        "detail-del-btn",
                                        if del_confirming {
                                            tr("确认删除", "Confirm Delete")
                                        } else {
                                            tr("删除", "Delete")
                                        },
                                        ButtonVariant::DangerTint,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            if this.request_confirm(del_confirm_key.clone(), cx) {
                                                this.delete_record(item_del_id, cx);
                                            }
                                        },
                                    )),
                                ),
                        ),
                )
                .when(is_media_or_file && !exists, |col| {
                    col.child(
                        div()
                            .w_full()
                            .px_4()
                            .py_2p5()
                            .rounded(px(RADIUS_CARD_SM))
                            .bg(palette.warning_bg)
                            .text_size(px(FONT_BODY_SM))
                            .text_color(palette.warning)
                            .child(tr(
                                "本地缓存文件已被系统清理或移动，当前仅保留原始路径记录。",
                                "The cached local file was moved or removed; only the original path remains.",
                            )),
                    )
                })
                .child(if item.is_image() && exists {
                    div()
                        .id("item-detail-content-image")
                        .w_full()
                        .p_4()
                        .rounded(px(RADIUS_CARD))
                        .bg(palette.surface)
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.surface_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_record(item_image_copy.clone(), cx);
                        }))
                        .flex()
                        .justify_center()
                        .child(
                            img(PathBuf::from(&item.content))
                                .max_h(px(440.0))
                                .object_fit(gpui::ObjectFit::Contain),
                        )
                        .into_any_element()
                } else {
                    div()
                        .id("item-detail-content-text")
                        .w_full()
                        .min_h(px(140.0))
                        .p_4()
                        .rounded(px(RADIUS_CARD))
                        .bg(palette.surface)
                        .text_size(px(FONT_BODY_LG))
                        .line_height(px(22.0))
                        .text_color(palette.text_primary)
                        .child(self.item_detail_text_input.clone())
                        .into_any_element()
                }),
        )
    }
}

/// 按是否存在收藏项生成明确标注清空范围与条数的确认文案。
fn clipboard_clear_confirm_label(clearable_count: usize, has_favorites: bool) -> String {
    match (current_locale(), has_favorites) {
        (Locale::ZhCn, true) => format!("确认清空 {clearable_count} 条非收藏"),
        (Locale::EnUs, true) => format!("Clear {clearable_count} (Keep Favorites)"),
        (Locale::ZhCn, false) => format!("确认清空全部 {clearable_count} 条"),
        (Locale::EnUs, false) => format!("Clear All {clearable_count} Items"),
    }
}

#[cfg(test)]
mod tests {
    use super::clipboard_clear_confirm_label;

    #[test]
    fn clear_confirm_label_reports_scope_and_count() {
        let with_fav = clipboard_clear_confirm_label(5, true);
        assert!(with_fav.contains('5'));
        assert!(with_fav.contains("非收藏") || with_fav.contains("Keep Favorites"));

        let without_fav = clipboard_clear_confirm_label(3, false);
        assert!(without_fav.contains('3'));
        assert!(without_fav.contains("全部") || without_fav.contains("All"));
    }
}
