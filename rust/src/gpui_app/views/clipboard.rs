use std::path::PathBuf;

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, rgb, rgba, transparent_black,
};

use crate::gpui_app::backend::{ClipboardItemView, HistoryFilter};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    InlineSubpage, InterconnectWorkspace, resolve_clipboard_item_icon, scroll_view,
    sidebar_icon_path,
};

impl InterconnectWorkspace {
    /// RIGHT PANE: Clipboard Table View (`剪贴板`)
    pub(crate) fn render_clipboard_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let items = self.filtered_history();
        let selected_item = items
            .iter()
            .find(|i| Some(i.id) == self.selected_clip_id)
            .or_else(|| items.first())
            .cloned();

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // Top Search Bar + Segmented Filter Pills Row
            .child(
                div()
                    .w_full()
                    .pt_4()
                    .px_7()
                    .pb_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(36.0))
                            .px_3()
                            .rounded(px(9.0))
                            .bg(palette.surface)
                            .border_1()
                            .border_color(palette.border.opacity(0.6))
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                img(sidebar_icon_path(if palette.is_dark {
                                    "search_icon_dark.png"
                                } else {
                                    "search_icon.png"
                                }))
                                .w(px(15.0))
                                .h(px(15.0))
                                .flex_shrink_0()
                                .object_fit(gpui::ObjectFit::Contain),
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
                                        .w(px(20.0))
                                        .h(px(20.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette.surface_subtle))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.search_query.clear();
                                            this.search_input.update(cx, |i, cx| i.clear(cx));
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
                            .h(px(36.0))
                            .p_1()
                            .rounded(px(9.0))
                            .bg(palette.surface)
                            .border_1()
                            .border_color(palette.border.opacity(0.6))
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .children(HistoryFilter::ALL.into_iter().map(|filter| {
                                let selected = self.filter == filter;
                                div()
                                    .id(("filter-chip", filter as usize))
                                    .h_full()
                                    .px_3()
                                    .rounded(px(6.5))
                                    .bg(if selected {
                                        if palette.is_dark {
                                            rgba(0x3478F638).into()
                                        } else {
                                            gpui::white()
                                        }
                                    } else {
                                        transparent_black()
                                    })
                                    .cursor_pointer()
                                    .hover(|s| {
                                        if selected {
                                            s
                                        } else {
                                            s.bg(palette.surface_hover)
                                        }
                                    })
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        gpui::FontWeight::BOLD
                                    } else {
                                        gpui::FontWeight::MEDIUM
                                    })
                                    .text_color(if selected {
                                        rgb(0x3478F6).into()
                                    } else {
                                        palette.text_secondary
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.filter = filter;
                                        cx.notify();
                                    }))
                                    .child(filter.label())
                            })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(32.0))
                    .flex_shrink_0()
                    .px_10()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(palette.text_muted)
                            .child("内容  ⌄"),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex()
                            .justify_end()
                            .text_size(px(12.0))
                            .text_color(palette.text_muted)
                            .child("来源设备"),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex()
                            .justify_end()
                            .text_size(px(12.0))
                            .text_color(palette.text_muted)
                            .child("类型"),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex()
                            .justify_end()
                            .text_size(px(12.0))
                            .text_color(palette.text_muted)
                            .child("时间"),
                    )
                    .child(div().w(px(20.0)).flex_shrink_0()),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(scroll_view(
                        "clipboard-resources-list",
                        div().px_7().pb_4().child(if items.is_empty() {
                            div()
                                .w_full()
                                .py_20()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(14.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(palette.text_primary)
                                        .child("暂无剪贴板记录"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(palette.text_secondary)
                                        .child("在本机或已连接的小米手机上复制内容，会自动出现在此处"),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .children(items.into_iter().map(|item| {
                                    self.render_resources_clipboard_row(item, palette, cx)
                                }))
                                .into_any_element()
                        }),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .h(px(58.0))
                    .flex_shrink_0()
                    .px_7()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(palette.text_secondary)
                            .child(
                                self.toast_message
                                    .clone()
                                    .or_else(|| self.busy_message.clone())
                                    .unwrap_or_default(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .when_some(selected_item.clone(), |bar, sel| {
                                let sel_detail = sel.clone();
                                let sel_copy = sel.clone();
                                bar.child(
                                    div()
                                        .id("bottom-info-circle-btn")
                                        .w(px(34.0))
                                        .h(px(34.0))
                                        .rounded_full()
                                        .bg(palette.surface)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette.surface_elevated))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.subpage = Some(InlineSubpage::ItemDetail(
                                                sel_detail.clone(),
                                            ));
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_secondary)
                                        .child("i"),
                                )
                                .child(
                                    div()
                                        .id("bottom-copy-pill-btn")
                                        .h(px(34.0))
                                        .px_4()
                                        .rounded(px(8.0))
                                        .bg(palette.surface)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(palette.surface_elevated))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_record(sel_copy.clone(), cx);
                                        }))
                                        .flex()
                                        .items_center()
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_primary)
                                        .child("复制选中"),
                                )
                            })
                            .child(
                                div()
                                    .id("bottom-clear-rose-btn")
                                    .h(px(34.0))
                                    .px_4()
                                    .rounded(px(8.0))
                                    .bg(palette.danger_bg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clear_history(cx);
                                    }))
                                    .flex()
                                    .items_center()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.danger)
                                    .child("清空历史"),
                            ),
                    ),
            )
    }

    /// Single Borderless Row in the Clipboard View
    pub(crate) fn render_resources_clipboard_row(
        &self,
        item: ClipboardItemView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = item.id;
        let is_selected = self.selected_clip_id == Some(id);
        let item_for_click = item.clone();
        let item_for_detail = item.clone();

        let kind_str = item.kind_label;
        let type_icon_path = resolve_clipboard_item_icon(&item);
        let source_short = item.source_short.clone();
        let single_line_preview = item.single_line_preview.clone();
        div()
            .id(("res-clip-row", id as usize))
            .w_full()
            .h(px(46.0))
            .px_3()
            .rounded(px(8.0))
            .overflow_hidden()
            .bg(if is_selected {
                palette.surface
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .hover(|s| {
                if is_selected {
                    s
                } else {
                    s.bg(palette.surface_hover)
                }
            })
            .on_click(cx.listener(move |this, e: &gpui::ClickEvent, _, cx| {
                this.selected_clip_id = Some(id);
                if e.click_count() == 2 {
                    this.subpage = Some(InlineSubpage::ItemDetail(item_for_detail.clone()));
                    cx.notify();
                } else {
                    this.copy_record(item_for_click.clone(), cx);
                }
            }))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(28.0))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap_3p5()
                    .child(
                        img(type_icon_path)
                            .w(px(28.0))
                            .h(px(28.0))
                            .flex_shrink_0()
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .line_clamp(1)
                            .text_size(px(13.5))
                            .text_color(palette.text_primary)
                            .child(single_line_preview),
                    ),
            )
            .child(
                div()
                    .w(px(72.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .text_size(px(13.0))
                            .text_color(palette.text_secondary)
                            .child(source_short),
                    ),
            )
            .child(
                div()
                    .w(px(72.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .text_size(px(13.0))
                    .text_color(palette.text_secondary)
                    .child(kind_str),
            )
            .child(
                div()
                    .w(px(72.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(13.0))
                            .text_color(palette.text_secondary)
                            .child(item.relative_time()),
                    ),
            )
            .child(
                div()
                    .id(("fav-star", id as usize))
                    .w(px(20.0))
                    .h(px(20.0))
                    .flex_shrink_0()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.surface_subtle))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_favorite(id, cx);
                    }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .text_color(if item.is_favorite {
                        rgb(0xF59E0B).into()
                    } else {
                        palette.text_muted.opacity(0.6)
                    })
                    .child(if item.is_favorite { "★" } else { "☆" }),
            )
    }

    pub(crate) fn render_item_detail_subpage(
        &self,
        item: &ClipboardItemView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let item_copy = item.clone();
        let item_del_id = item.id;
        let exists = item.file_exists();

        scroll_view(
            "item-detail-scroll",
            div()
                .w_full()
                .px_12()
                .pt_5()
                .pb_8()
                .gap_4()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(palette.text_secondary)
                                .child(format!(
                                    "{}  ·  {}  ·  {}",
                                    item.source_label(),
                                    item.relative_time(),
                                    item.mime_type
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("detail-copy-btn")
                                        .px_3p5()
                                        .py_1p5()
                                        .rounded(px(8.0))
                                        .bg(palette.surface)
                                        .cursor_pointer()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_primary)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_record(item_copy.clone(), cx);
                                        }))
                                        .child("复制"),
                                )
                                .child(
                                    div()
                                        .id("detail-del-btn")
                                        .px_3p5()
                                        .py_1p5()
                                        .rounded(px(8.0))
                                        .bg(palette.danger_bg)
                                        .cursor_pointer()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.danger)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_record(item_del_id, cx);
                                        }))
                                        .child("删除记录"),
                                ),
                        ),
                )
                .child(if item.is_image() && exists {
                    div()
                        .w_full()
                        .p_4()
                        .rounded(px(10.0))
                        .bg(palette.surface)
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
                        .w_full()
                        .p_5()
                        .rounded(px(10.0))
                        .bg(palette.surface)
                        .overflow_hidden()
                        .text_size(px(14.0))
                        .text_color(palette.text_primary)
                        .child(item.content.clone())
                        .into_any_element()
                }),
        )
    }
}
