//! 剪贴板历史列表视图与记录详情子页面（单栏极简工具条、虚拟化滚动、单击即复制与清空保护）。

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, svg,
};

use crate::gpui_app::backend::{ClipboardItemView, DaemonClient, HistoryFilter};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, SegmentedOption, SegmentedSize,
    WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt, render_clipboard_row, reset_scroll, ui_button,
    ui_empty_state_card, ui_icon_button, ui_segmented_control,
};
use crate::gpui_app::components::{scroll_view, virtual_scroll_list};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::theme::ThemePalette;
use gpui::ClipboardItem;

use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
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
        let search_input = cx.new(|cx| TextInput::new(cx, "搜索剪贴板…", false).with_tab_index(10));
        let item_detail_text_input = cx.new(|cx| {
            TextInput::new(cx, "", false)
                .with_multiline(true)
                .with_read_only(true)
        });
        cx.subscribe(&search_input, |this, _, event: &TextInputEvent, cx| {
            let (TextInputEvent::Changed(text) | TextInputEvent::Submitted(text)) = event;
            this.search_query = text.clone();
            reset_scroll("clipboard-virtual-list");
            cx.notify();
        })
        .detach();
        cx.observe(&services.runtime, |this, runtime, cx| {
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
    pub(crate) fn filtered_history(&self, cx: &App) -> Vec<ClipboardItemView> {
        let mut items: Vec<ClipboardItemView> = self
            .snapshot(cx)
            .history
            .iter()
            .filter(|item| item.matches_filter(self.filter, &self.search_query))
            .cloned()
            .collect();
        if self.clipboard_sort_asc {
            items.reverse();
        }
        items
    }
}
impl WorkspacePage for ClipboardView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.filter = HistoryFilter::All;
        reset_scroll("clipboard-virtual-list");
        cx.notify();
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.detail_id.is_some() {
            return false;
        }
        if !self.search_query.is_empty() || self.search_open {
            self.search_query.clear();
            self.search_open = false;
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
        self.refresh_now(cx);
        self.show_toast("已刷新状态", cx);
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
        let items = Arc::new(self.filtered_history(cx));
        let filtered_len = items.len();
        let has_history = !self.snapshot(cx).history.is_empty();
        let sort_asc = self.clipboard_sort_asc;
        let clear_confirming = self.confirm.as_deref() == Some("clear_clipboard");
        let compact = window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 单层 44px 可拖拽顶栏：搜索 + 分类分段 + 排序切换 + 清空历史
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
                            .flex_1()
                            .min_w_0()
                            .max_w(px(260.0))
                            .h(px(30.0))
                            .px_2p5()
                            .rounded(px(8.0))
                            .bg(palette.input_bg)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                svg()
                                    .path("icons/search.svg")
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(palette.text_muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_size(px(13.0))
                                    .text_color(palette.text_primary)
                                    .child(self.search_input.clone()),
                            )
                            .when(!self.search_query.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id("clipboard-search-clear-btn")
                                        .w(px(18.0))
                                        .h(px(18.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette.surface_subtle))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.search_query.clear();
                                            this.search_input.update(cx, |i, cx| i.clear(cx));
                                            reset_scroll("clipboard-virtual-list");
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child("×"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(ui_segmented_control(
                                SegmentedSize::Md,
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
                                            reset_scroll("clipboard-virtual-list");
                                            cx.notify();
                                        })),
                                    })
                                    .collect(),
                            )),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                ui_icon_button(
                                    "clipboard-sort-header",
                                    "icons/sort.svg",
                                    if sort_asc {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .when(sort_asc, |b| b.bg(palette.accent_bg))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.clipboard_sort_asc = !this.clipboard_sort_asc;
                                        reset_scroll("clipboard-virtual-list");
                                        this.show_toast(
                                            if this.clipboard_sort_asc {
                                                "已切换为最早记录优先"
                                            } else {
                                                "已切换为最新记录优先"
                                            },
                                            cx,
                                        );
                                        cx.notify();
                                    },
                                )),
                            )
                            .when(has_history, |row| {
                                if clear_confirming {
                                    row.child(
                                        ui_button(
                                            "bottom-clear-rose-btn",
                                            "确认清空",
                                            ButtonVariant::DangerTint,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                if this.request_confirm("clear_clipboard", cx) {
                                                    this.clear_history(cx);
                                                }
                                            }),
                                        ),
                                    )
                                } else {
                                    row.child(
                                        ui_icon_button(
                                            "bottom-clear-rose-btn",
                                            "icons/trash.svg",
                                            palette.text_secondary,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                if this.request_confirm("clear_clipboard", cx) {
                                                    this.clear_history(cx);
                                                }
                                            }),
                                        ),
                                    )
                                }
                            }),
                    ),
            )
            // 虚拟化滚动记录列表
            .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(
                if filtered_len == 0 {
                    div()
                        .w_full()
                        .px(outer_px)
                        .pt_2()
                        .child(ui_empty_state_card(
                            if !self.search_query.is_empty() {
                                "没有匹配的剪贴板记录"
                            } else {
                                "暂无剪贴板记录"
                            },
                            "",
                            true,
                            palette,
                        ))
                        .into_any_element()
                } else {
                    let items_for_list = items.clone();
                    virtual_scroll_list(
                        "clipboard-virtual-list",
                        filtered_len,
                        cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                            range
                                .map(|idx| {
                                    let item = items_for_list[idx].clone();
                                    div()
                                        .w_full()
                                        .h(px(42.0))
                                        .px(outer_px)
                                        .child(
                                            this.render_resources_clipboard_row(item, palette, cx),
                                        )
                                        .into_any_element()
                                })
                                .collect()
                        }),
                    )
                    .into_any_element()
                },
            ))
    }

    fn render_resources_clipboard_row(
        &self,
        item: ClipboardItemView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        render_clipboard_row(
            item,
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
        let compact = window_width < 880.0;

        scroll_view(
            "item-detail-scroll",
            div()
                .w_full()
                .px(if compact { px(20.0) } else { px(28.0) })
                .pt_2()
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
                                .text_size(px(12.5))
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
                                        if is_fav { "已收藏" } else { "收藏" },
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
                                            "所在目录",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    DaemonClient::open_local_path(&dir_path)
                                                {
                                                    this.show_toast(
                                                        format!("打开目录失败：{err}"),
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
                                        "复制",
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
                                            "确认删除"
                                        } else {
                                            "删除"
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
                            .rounded(px(10.0))
                            .bg(palette.warning_bg)
                            .text_size(px(12.5))
                            .text_color(palette.warning)
                            .child("本地缓存文件已被系统清理或移动，当前仅保留原始路径记录。"),
                    )
                })
                .child(if item.is_image() && exists {
                    div()
                        .id("item-detail-content-image")
                        .w_full()
                        .p_4()
                        .rounded(px(12.0))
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
                        .rounded(px(12.0))
                        .bg(palette.surface)
                        .text_size(px(14.0))
                        .line_height(px(22.0))
                        .text_color(palette.text_primary)
                        .child(self.item_detail_text_input.clone())
                        .into_any_element()
                }),
        )
    }
}
