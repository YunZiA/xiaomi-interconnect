//! 小米云待办双栏视图（左栏独立搜索/状态筛选列表，右栏快速新建与选中项详情编辑）。

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px,
};

use super::render_cloud_error_banner;
use super::{format_timestamp_ms, icon_svg};
use crate::gpui_app::backend::CloudTodoView;
use crate::gpui_app::components::reset_scroll;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, CheckboxShape, HEADER_HEIGHT_PX, SegmentedOption, SegmentedSize,
    WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt, card_bg as comp_card_bg, ui_button, ui_checkbox,
    ui_icon_button, ui_segmented_control,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
use crate::gpui_app::{components::scroll_view, workspace::SidebarNavItem};
use gpui::{Entity, Focusable, Render, Window};

mod actions;

pub(crate) struct CloudTodosView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    todo_filter_done: Option<bool>,
    todo_search_input: Entity<TextInput>,
    todo_new_input: Entity<TextInput>,
    todo_edit_input: Entity<TextInput>,
    todo_completed_expanded: bool,
    selected_todo_id: Option<String>,
}

impl_page_services!(CloudTodosView);

impl CloudTodosView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let todo_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索待办…", false).with_tab_index(10));
        let todo_new_input =
            cx.new(|cx| TextInput::new(cx, "输入新待办事项，回车添加…", false).with_tab_index(11));
        let todo_edit_input =
            cx.new(|cx| TextInput::new(cx, "编辑待办内容…", false).with_tab_index(12));
        cx.subscribe(&todo_search_input, |_, _, _: &TextInputEvent, cx| {
            reset_scroll("official-todo-left-scroll");
            cx.notify();
        })
        .detach();
        cx.subscribe(&todo_new_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.submit_new_cloud_todo(cx);
            }
        })
        .detach();
        cx.subscribe(&todo_edit_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.save_selected_cloud_todo(cx);
            }
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.selected_todo_id = None;
                this.confirm.clear();
                this.todo_new_input.update(cx, |i, cx| i.clear(cx));
                this.todo_edit_input.update(cx, |i, cx| i.clear(cx));
                this.todo_search_input.update(cx, |i, cx| i.clear(cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            todo_filter_done: None,
            todo_search_input,
            todo_new_input,
            todo_edit_input,
            todo_completed_expanded: true,
            selected_todo_id: None,
        }
    }
}

impl WorkspacePage for CloudTodosView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.todo_search_input.read(cx).text().is_empty() {
            self.todo_search_input.update(cx, |i, cx| i.clear(cx));
            cx.notify();
            true
        } else {
            false
        }
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.focus(&self.todo_search_input.read(cx).focus_handle(cx), cx);
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudTodosView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_cloud_todos_view(palette, cx)
    }
}

impl CloudTodosView {
    pub(crate) fn render_cloud_todos_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let search_q = self.todo_search_input.read(cx).text().trim().to_lowercase();
        let filter_done = self.todo_filter_done;

        let unfinished: Vec<_> = self
            .cloud_snapshot(cx)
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
            .cloud_snapshot(cx)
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
            self.cloud_snapshot(cx)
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
            // 左栏 220px 待办列表面板
            .child(
                div()
                    .relative()
                    .w(px(220.0))
                    .flex_shrink_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .border_r_1()
                    .border_color(palette.row_divider)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(px(HEADER_HEIGHT_PX))
                            .px_3()
                            .flex()
                            .items_center()
                            .justify_between()
                            .window_drag_area()
                            .child(
                                div()
                                    .pl_1()
                                    .text_size(px(15.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_primary)
                                    .child("待办"),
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
                                        .on_click(
                                            cx.listener(|_, _, _, cx| {
                                                cx.emit(PageEvent::Navigate(
                                                    SidebarNavItem::CloudNotes,
                                                ));
                                            }),
                                        ),
                                    )
                                    .child(
                                        ui_icon_button(
                                            "todo-sync-btn",
                                            "icons/refresh.svg",
                                            if self.cloud_syncing(cx) {
                                                palette.accent
                                            } else {
                                                palette.text_secondary
                                            },
                                            palette,
                                        )
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.sync_cloud_all(cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    // 独立搜索框（不再与右栏新建框共用同一 Entity）
                    .child(
                        div().w_full().px_3().pt_1().pb_2().child(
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
                        div().w_full().px_3().pb_2().child(ui_segmented_control(
                            SegmentedSize::Sm,
                            true,
                            palette,
                            [
                                ("todo-flt-all", "全部", None),
                                ("todo-flt-open", "未完成", Some(false)),
                                ("todo-flt-done", "已完成", Some(true)),
                            ]
                            .into_iter()
                            .map(|(id, label, val)| SegmentedOption {
                                id: id.into(),
                                label: label.into(),
                                selected: filter_done == val,
                                on_click: Box::new(cx.listener(move |this, _, _, cx| {
                                    this.todo_filter_done = val;
                                    cx.notify();
                                })),
                            })
                            .collect(),
                        )),
                    )
                    .when_some(
                        render_cloud_error_banner(&self.services, "todo-err", palette, cx),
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
                                                } else if self.cloud_syncing(cx) {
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
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation()
                                                    })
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
                                        .when(
                                            completed_expanded,
                                            |col2| {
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
                                            },
                                        )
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
                            .h(px(HEADER_HEIGHT_PX))
                            .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                            .flex_shrink_0()
                            .window_drag_area(),
                    )
                    .child({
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
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.submit_new_cloud_todo(cx);
                                            }),
                                        ),
                                    ),
                            )
                            // 选中待办详情编辑区
                            .when_some(selected_todo, |col, todo| {
                                let del_id = todo.sync_id.clone();
                                let del_etag = todo.e_tag.clone();
                                col.child(
                                    div()
                                        .w_full()
                                        .max_w(px(560.0))
                                        .p_4()
                                        .rounded(px(12.0))
                                        .bg(card_bg)
                                        .flex()
                                        .flex_col()
                                        .gap_3()
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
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
                                                    ui_button(
                                                        "todo-detail-save-btn",
                                                        "保存",
                                                        ButtonVariant::Primary,
                                                        ButtonSize::Sm,
                                                        palette,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.save_selected_cloud_todo(cx);
                                                    })),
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
                                        ),
                                )
                            })
                    }),
            )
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
                        ui_checkbox(
                            ("compact-todo-chk", row_idx),
                            item.is_finish,
                            CheckboxShape::Circle,
                            palette,
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_cloud_todo(toggle_item.clone(), cx);
                        })),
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
