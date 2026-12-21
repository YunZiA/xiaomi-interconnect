//! 剪贴板历史列表视图与记录详情子页面（单栏极简工具条、虚拟化滚动、单击即复制与清空保护）。

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::*, px, rgb, svg, transparent_black,
};

use crate::gpui_app::backend::{ClipboardItemView, HistoryFilter};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, reset_scroll, ui_button, ui_detail_icon_button, ui_empty_state_card,
    ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    InterconnectWorkspace, resolve_clipboard_item_icon, scroll_view, virtual_scroll_list,
};

impl InterconnectWorkspace {
    pub(crate) fn render_clipboard_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let items = Arc::new(self.filtered_history());
        let filtered_len = items.len();
        let has_history = !self.snapshot.history.is_empty();
        let sort_asc = self.clipboard_sort_asc;
        let clear_confirming = self.confirm_token.as_deref() == Some("clear_clipboard");
        let compact = self.window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            // 单行精炼工具栏：搜索 + 分类分段 + 排序切换 + 清空历史
            .child(
                div()
                    .w_full()
                    .pt_2()
                    .px(outer_px)
                    .pb_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2p5()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(32.0))
                            .px_3()
                            .rounded(px(8.0))
                            .bg(palette.input_bg)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                svg()
                                    .path("icons/search.svg")
                                    .size(px(14.0))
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
                            .h(px(32.0))
                            .p(px(3.0))
                            .rounded(px(8.0))
                            .bg(palette.input_bg)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .children(HistoryFilter::ALL.into_iter().map(|filter| {
                                let selected = self.filter == filter;
                                div()
                                    .id(("filter-chip", filter as usize))
                                    .h_full()
                                    .px_2p5()
                                    .rounded(px(6.0))
                                    .bg(if selected {
                                        if palette.is_dark {
                                            palette.surface_hover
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
                                    .text_size(px(12.0))
                                    .font_weight(if selected {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        palette.text_primary
                                    } else {
                                        palette.text_secondary
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.filter = filter;
                                        reset_scroll("clipboard-virtual-list");
                                        cx.notify();
                                    }))
                                    .child(filter.label())
                            })),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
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
                                .on_click(cx.listener(|this, _, _, cx| {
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
                                })),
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.request_confirm("clear_clipboard", cx) {
                                                this.clear_history(cx);
                                            }
                                        })),
                                    )
                                } else {
                                    row.child(
                                        ui_icon_button(
                                            "bottom-clear-rose-btn",
                                            "icons/trash.svg",
                                            palette.text_secondary,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.request_confirm("clear_clipboard", cx) {
                                                this.clear_history(cx);
                                            }
                                        })),
                                    )
                                }
                            }),
                    ),
            )
            // 虚拟化滚动记录列表
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(if filtered_len == 0 {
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
                                            .h(px(44.0))
                                            .px(outer_px)
                                            .child(
                                                this.render_resources_clipboard_row(
                                                    item, palette, cx,
                                                ),
                                            )
                                            .into_any_element()
                                    })
                                    .collect()
                            }),
                        )
                        .into_any_element()
                    }),
            )
    }

    /// 剪贴板单行：整行点击直接复制（核心高频动作），右侧合并来源时间与星标/详情图标。
    pub(crate) fn render_resources_clipboard_row(
        &self,
        item: ClipboardItemView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = item.id;
        let item_for_copy = item.clone();
        let item_for_detail = item.clone();

        let type_icon_path = resolve_clipboard_item_icon(&item);
        let single_line_preview = item.single_line_preview.clone();
        let meta_text = if item.source_short.trim().is_empty() {
            item.relative_time()
        } else {
            format!("{} · {}", item.source_short, item.relative_time())
        };

        div()
            .id(("res-clip-row", id as usize))
            .w_full()
            .h(px(42.0))
            .px_3()
            .rounded(px(8.0))
            .overflow_hidden()
            .cursor_pointer()
            .hover(|s| s.bg(palette.surface_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.copy_record(item_for_copy.clone(), cx);
            }))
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
                    .gap_3()
                    .child(
                        img(type_icon_path)
                            .w(px(24.0))
                            .h(px(24.0))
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
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .max_w(px(150.0))
                            .truncate()
                            .pr_1()
                            .text_size(px(12.0))
                            .text_color(palette.text_muted)
                            .child(meta_text),
                    )
                    .child(
                        div()
                            .id(("fav-star", id as usize))
                            .w(px(24.0))
                            .h(px(24.0))
                            .flex_shrink_0()
                            .rounded(px(6.0))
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
                            .child(
                                svg()
                                    .path(if item.is_favorite {
                                        "icons/star_filled.svg"
                                    } else {
                                        "icons/star.svg"
                                    })
                                    .size(px(14.5))
                                    .text_color(if item.is_favorite {
                                        rgb(0xF59E0B)
                                    } else {
                                        palette.text_muted.opacity(0.65).into()
                                    }),
                            ),
                    )
                    .child(
                        ui_detail_icon_button(("clip-row-detail-btn", id as usize), palette)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_item_detail(item_for_detail.clone(), cx);
                            })),
                    ),
            )
    }

    pub(crate) fn render_item_detail_subpage(
        &self,
        item: &ClipboardItemView,
        palette: ThemePalette,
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
        let del_confirming = self.confirm_token.as_deref() == Some(del_confirm_key.as_str());
        let compact = self.window_width < 880.0;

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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_favorite(item_fav_id, cx);
                                    })),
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(err) =
                                                crate::host::file_manager::open_path(&dir_path)
                                            {
                                                this.show_toast(
                                                    format!("打开目录失败：{err}"),
                                                    cx,
                                                );
                                            }
                                        })),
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_record(item_copy.clone(), cx);
                                    })),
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.request_confirm(del_confirm_key.clone(), cx) {
                                            this.delete_record(item_del_id, cx);
                                        }
                                    })),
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
