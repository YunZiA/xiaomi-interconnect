//! 小米云待办双栏视图（左栏独立搜索/状态筛选列表，右栏快速新建与选中项详情编辑）。

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px,
};

use super::{format_timestamp_ms, icon_svg};
use crate::gpui_app::backend::CloudTodoView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, WindowDragExt, card_bg as comp_card_bg, ui_button, ui_channel_badge,
    ui_icon_button, ui_status_pill,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, SidebarNavItem, scroll_view};

impl InterconnectWorkspace {
    pub(crate) fn render_cloud_todos_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let search_q = self.todo_search_input.read(cx).text().trim().to_lowercase();
        let filter_done = self.todo_filter_done;

        let unfinished: Vec<_> = self
            .cloud_snapshot
            .todos
            .iter()
            .filter(|t| {
                !t.is_finish
                    && filter_done != Some(true)
                    && (search_q.is_empty() || t.title.to_lowercase().contains(&search_q))
            })
            .cloned()
            .collect();
        let finished: Vec<_> = self
            .cloud_snapshot
            .todos
            .iter()
            .filter(|t| {
                t.is_finish
                    && filter_done != Some(false)
                    && (search_q.is_empty() || t.title.to_lowercase().contains(&search_q))
            })
            .cloned()
            .collect();

        let selected_todo = self.selected_todo_id.as_ref().and_then(|sid| {
            self.cloud_snapshot
                .todos
                .iter()
                .find(|t| &t.sync_id == sid)
                .cloned()
        });
        let completed_expanded = self.todo_completed_expanded || filter_done == Some(true);
        let card_bg = comp_card_bg(palette);

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_row()
            // 左栏 240px 待办列表面板
            .child(
                div()
                    .relative()
                    .w(px(240.0))
                    .flex_shrink_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .border_r_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(px(46.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .justify_between()
                            .window_drag_area()
                            .child(
                                div()
                                    .id("todo-scope-btn")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.note_scope_menu_open = !this.note_scope_menu_open;
                                        cx.notify();
                                    }))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(15.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child("待办"),
                                    )
                                    .child(icon_svg(
                                        "icons/chevron_down.svg",
                                        13.5,
                                        palette.text_secondary,
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        ui_button(
                                            "todo-switch-note-btn",
                                            "笔记",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .px_2p5()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.select_sidebar_item(
                                                SidebarNavItem::CloudNotes,
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        ui_icon_button(
                                            "todo-sync-btn",
                                            "icons/refresh.svg",
                                            if self.cloud_syncing {
                                                palette.accent
                                            } else {
                                                palette.text_secondary
                                            },
                                            palette,
                                        )
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sync_cloud_all(cx);
                                        })),
                                    ),
                            ),
                    )
                    // 独立搜索框（不再与右栏新建框共用同一 Entity）
                    .child(
                        div()
                            .w_full()
                            .px_3()
                            .pt_1()
                            .pb_2()
                            .child(
                                div()
                                    .w_full()
                                    .h(px(28.0))
                                    .px_2p5()
                                    .rounded(px(7.0))
                                    .bg(palette.input_bg)
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(icon_svg("icons/search.svg", 13.0, palette.text_muted))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .text_color(palette.text_primary)
                                            .child(self.todo_search_input.clone()),
                                    ),
                            ),
                    )
                    // 状态筛选胶囊（全部 / 未完成 / 已完成）
                    .child(
                        div()
                            .w_full()
                            .px_3()
                            .pb_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(
                                [
                                    ("todo-flt-all", "全部", None),
                                    ("todo-flt-open", "未完成", Some(false)),
                                    ("todo-flt-done", "已完成", Some(true)),
                                ]
                                .into_iter()
                                .map(|(id, label, val)| {
                                    let active = filter_done == val;
                                    div()
                                        .id(id)
                                        .flex_1()
                                        .h(px(25.0))
                                        .rounded(px(6.0))
                                        .bg(if active {
                                            palette.accent_bg
                                        } else {
                                            palette.surface_subtle
                                        })
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            if active {
                                                s
                                            } else {
                                                s.bg(palette.surface_hover)
                                            }
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.todo_filter_done = val;
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(12.0))
                                        .font_weight(if active {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(if active {
                                            palette.accent
                                        } else {
                                            palette.text_secondary
                                        })
                                        .child(label)
                                }),
                            ),
                    )
                    .when_some(
                        self.render_cloud_error_banner("todo-err", palette, cx),
                        |col, banner| col.child(div().px_3().pb_2().child(banner)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(scroll_view(
                                "official-todo-left-scroll",
                                div()
                                    .w_full()
                                    .px_3()
                                    .pb_4()
                                    .gap_1()
                                    .when(unfinished.is_empty() && finished.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .w_full()
                                                .py_16()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(13.0))
                                                .text_color(palette.text_muted)
                                                .child(if !search_q.is_empty() {
                                                    "无匹配待办"
                                                } else if self.cloud_syncing {
                                                    "正在同步云待办…"
                                                } else {
                                                    "暂无待办"
                                                }),
                                        )
                                    })
                                    .children(unfinished.into_iter().enumerate().map(
                                        |(idx, item)| {
                                            self.render_compact_todo_row(idx, item, palette, cx)
                                        },
                                    ))
                                    .when(!finished.is_empty(), |col| {
                                        col.when(filter_done.is_none(), |c| {
                                            c.child(
                                                div()
                                                    .id("todo-completed-section-hdr")
                                                    .mt_3()
                                                    .px_2()
                                                    .py_1p5()
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        |_, _, cx| cx.stop_propagation(),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.todo_completed_expanded =
                                                            !this.todo_completed_expanded;
                                                        cx.notify();
                                                    }))
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .child(
                                                        div()
                                                            .text_size(px(12.5))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(palette.text_muted)
                                                            .child(format!(
                                                                "已完成 {}",
                                                                finished.len()
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .text_color(palette.text_muted)
                                                            .child(if completed_expanded {
                                                                "收起"
                                                            } else {
                                                                "展开"
                                                            }),
                                                    ),
                                            )
                                        })
                                        .when(completed_expanded, |col2| {
                                            col2.children(finished.into_iter().enumerate().map(
                                                |(idx, item)| {
                                                    self.render_compact_todo_row(
                                                        10_000 + idx,
                                                        item,
                                                        palette,
                                                        cx,
                                                    )
                                                },
                                            ))
                                        })
                                    }),
                            )),
                    ),
            )
            // 右栏：顶部窗口拖拽条 + 新建待办 + 选中待办详情编辑卡
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(px(46.0))
                            .pr(px(136.0))
                            .flex_shrink_0()
                            .window_drag_area(),
                    )
                    .child({
                        let open_total = self
                            .cloud_snapshot
                            .todos
                            .iter()
                            .filter(|t| !t.is_finish)
                            .count();
                        let done_total = self
                            .cloud_snapshot
                            .todos
                            .iter()
                            .filter(|t| t.is_finish)
                            .count();
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .px_8()
                            .pt_2()
                            .pb_8()
                            .flex()
                            .flex_col()
                            .gap_4()
                            // 快速新建栏（扁平无框卡片）
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(560.0))
                                    .px_3p5()
                                    .py_2()
                                    .rounded(px(10.0))
                                    .bg(card_bg)
                                    .flex()
                                    .items_center()
                                    .gap_2p5()
                                    .child(icon_svg("icons/plus.svg", 15.0, palette.accent))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(13.5))
                                            .text_color(palette.text_primary)
                                            .child(self.todo_new_input.clone()),
                                    )
                                    .child(
                                        ui_button(
                                            "todo-right-add-btn",
                                            "添加",
                                            ButtonVariant::AccentTint,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_new_cloud_todo(cx);
                                        })),
                                    ),
                            )
                            // 选中待办详情编辑区
                            .child(if let Some(todo) = selected_todo {
                                let toggle_todo = todo.clone();
                                let del_id = todo.sync_id.clone();
                                let del_etag = todo.e_tag.clone();
                                div()
                                    .w_full()
                                    .max_w(px(560.0))
                                    .p_4()
                                    .rounded(px(12.0))
                                    .bg(card_bg)
                                    .flex()
                                    .flex_col()
                                    .gap_3p5()
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(if todo.is_finish {
                                                        ui_channel_badge("已完成", palette)
                                                    } else {
                                                        ui_status_pill("进行中", palette)
                                                    })
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .text_color(palette.text_muted)
                                                            .child(format_timestamp_ms(
                                                                if todo.updated_at > 0 {
                                                                    todo.updated_at
                                                                } else {
                                                                    todo.created_at
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                ui_icon_button(
                                                    "todo-detail-close-btn",
                                                    "icons/close.svg",
                                                    palette.text_muted,
                                                    palette,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.select_cloud_todo(None, cx);
                                                })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.0))
                                            .bg(palette.input_bg)
                                            .text_size(px(14.0))
                                            .text_color(palette.text_primary)
                                            .child(self.todo_edit_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        ui_button(
                                                            "todo-detail-save-btn",
                                                            "保存",
                                                            ButtonVariant::Primary,
                                                            ButtonSize::Sm,
                                                            palette,
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, _, cx| {
                                                                this.save_selected_cloud_todo(cx);
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        ui_button(
                                                            "todo-detail-toggle-btn",
                                                            if todo.is_finish {
                                                                "设为未完成"
                                                            } else {
                                                                "标记完成"
                                                            },
                                                            ButtonVariant::Subtle,
                                                            ButtonSize::Sm,
                                                            palette,
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.toggle_cloud_todo(
                                                                    toggle_todo.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            )
                                            .child(
                                                ui_icon_button(
                                                    "todo-detail-del-btn",
                                                    "icons/trash.svg",
                                                    palette.text_secondary,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_cloud_todo(
                                                        del_id.clone(),
                                                        del_etag.clone(),
                                                        cx,
                                                    );
                                                })),
                                            ),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .px_1()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_muted)
                                    .child(format!(
                                        "待完成 {open_total} 项  ·  已完成 {done_total} 项"
                                    ))
                                    .into_any_element()
                            })
                    }),
            )
            .when(self.note_scope_menu_open, |root| {
                root.child(self.render_note_scope_popover(palette, cx))
            })
    }

    fn render_compact_todo_row(
        &self,
        row_idx: usize,
        item: CloudTodoView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_selected = self.selected_todo_id.as_deref() == Some(item.sync_id.as_str());
        let select_item = item.clone();
        let toggle_item = item.clone();
        let del_id = item.sync_id.clone();
        let del_etag = item.e_tag.clone();

        div()
            .id(("compact-todo-row", row_idx))
            .w_full()
            .px_3()
            .py_2p5()
            .rounded(px(10.0))
            .bg(if is_selected {
                palette.surface_subtle
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| {
                if is_selected {
                    s
                } else {
                    s.bg(palette.surface_hover)
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_cloud_todo(Some(select_item.clone()), cx);
            }))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .id(("compact-todo-chk", row_idx))
                            .w(px(18.0))
                            .h(px(18.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .border_1()
                            .border_color(if item.is_finish {
                                palette.accent_solid
                            } else {
                                palette.border
                            })
                            .bg(if item.is_finish {
                                palette.accent_solid
                            } else {
                                gpui::transparent_black()
                            })
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_cloud_todo(toggle_item.clone(), cx);
                            }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(item.is_finish, |chk| {
                                chk.child(icon_svg("icons/check.svg", 11.0, gpui::white()))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(if is_selected {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if item.is_finish {
                                palette.text_muted
                            } else {
                                palette.text_primary
                            })
                            .child(item.title.clone()),
                    ),
            )
            .child(
                div()
                    .id(("compact-todo-del", row_idx))
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(palette.danger_bg).text_color(palette.danger))
                    .text_size(px(12.0))
                    .text_color(palette.text_muted)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.delete_cloud_todo(del_id.clone(), del_etag.clone(), cx);
                    }))
                    .child("×"),
            )
    }
}
