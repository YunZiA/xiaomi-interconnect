//! 小米云笔记视图（双栏列表、多行正文编辑与文件夹分类浮层）。

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage, deferred, div, img, prelude::*, px,
};

use super::render_cloud_error_banner;
use super::{format_official_editor_meta, format_official_note_list_date, icon_svg};
use crate::gpui_app::backend::{CloudNoteView, DaemonClient};
use crate::gpui_app::components::reset_scroll;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt,
    render_popover_menu_row, ui_button, ui_icon_button, ui_popover_backdrop, ui_popover_surface,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
use crate::gpui_app::{assets::sidebar_icon, components::scroll_view, workspace::SidebarNavItem};
use gpui::{Entity, Focusable, Render, Window};

mod actions;

pub(crate) struct CloudNotesView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    active: bool,
    selected_note_folder_id: Option<String>,
    selected_note_id: Option<String>,
    note_editor_base: Option<CloudNoteView>,
    note_load_generation: u64,
    note_title_input: Entity<TextInput>,
    note_body_input: Entity<TextInput>,
    note_folder_input: Entity<TextInput>,
    note_search_input: Entity<TextInput>,
    note_saving: bool,
    // 仅表示离开页面后尚待调度的保存任务，不表示编辑内容是否有变化。
    auto_save_pending: bool,
    note_trash_mode: bool,
    note_scope_menu_open: bool,
    show_old_notes_notice: bool,
    note_sort_by_create: bool,
}

impl_page_services!(CloudNotesView);

impl CloudNotesView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let note_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索笔记", false).with_tab_index(10));
        let note_title_input = cx.new(|cx| {
            TextInput::new(cx, "未命名笔记", false)
                .with_tab_index(11)
                .with_read_only(true)
        });
        let note_body_input = cx.new(|cx| {
            TextInput::new(cx, "在此输入笔记内容（支持回车换行）…", false)
                .with_multiline(true)
                .with_tab_index(12)
                .with_read_only(true)
        });
        let note_folder_input =
            cx.new(|cx| TextInput::new(cx, "请输入文件夹名称", false).with_tab_index(13));
        cx.subscribe(&note_search_input, |_, _, _: &TextInputEvent, cx| {
            reset_scroll("official-note-list-scroll");
            cx.notify();
        })
        .detach();
        cx.subscribe(
            &note_title_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submitted(_) => this.save_current_cloud_note(cx),
            },
        )
        .detach();
        cx.subscribe(&note_body_input, |_, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&note_folder_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.create_cloud_note_folder(cx);
            }
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.reset_account(cx);
            }
            if this.active
                && !cloud.read(cx).syncing()
                && this.selected_note_id.is_none()
                && !this.note_trash_mode
            {
                this.select_first_note(cx);
            }
            this.auto_save_dirty_note_in_background(cx);
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            active: false,
            selected_note_folder_id: None,
            selected_note_id: None,
            note_editor_base: None,
            note_load_generation: 0,
            note_title_input,
            note_body_input,
            note_folder_input,
            note_search_input,
            note_saving: false,
            auto_save_pending: false,
            note_trash_mode: false,
            note_scope_menu_open: false,
            show_old_notes_notice: false,
            note_sort_by_create: false,
        }
    }

    fn reset_account(&mut self, cx: &mut Context<Self>) {
        self.selected_note_id = None;
        self.selected_note_folder_id = None;
        self.note_editor_base = None;
        self.note_load_generation = self.note_load_generation.wrapping_add(1);
        self.note_saving = false;
        self.auto_save_pending = false;
        self.note_trash_mode = false;
        self.note_scope_menu_open = false;
        self.confirm.clear();
        self.set_note_inputs_programmatically(String::new(), String::new(), true, cx);
        self.note_search_input.update(cx, |i, cx| i.clear(cx));
        self.note_folder_input.update(cx, |i, cx| i.clear(cx));
    }

    fn select_first_note(&mut self, cx: &mut Context<Self>) {
        let first = self
            .cloud_snapshot(cx)
            .notes
            .first()
            .map(|note| note.sync_id.clone());
        if first.is_some() {
            self.select_cloud_note(first, cx);
        }
    }
}

impl WorkspacePage for CloudNotesView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        self.auto_save_pending = false;
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
        if self.selected_note_id.is_none() && !self.note_trash_mode {
            self.select_first_note(cx);
        }
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.auto_save_pending = self.is_dirty(cx);
        self.auto_save_dirty_note_in_background(cx);
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }
    fn has_open_popover(&self) -> bool {
        self.note_scope_menu_open
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.note_scope_menu_open {
            self.note_scope_menu_open = false;
            self.clear_confirmation(cx);
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if !self.note_search_input.read(cx).text().is_empty() {
            self.note_search_input.update(cx, |i, cx| i.clear(cx));
            cx.notify();
            return true;
        }
        false
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.focus(&self.note_search_input.read(cx).focus_handle(cx), cx);
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudNotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_cloud_notes_view(palette, f32::from(window.bounds().size.width), cx)
    }
}

impl CloudNotesView {
    pub(crate) fn render_cloud_notes_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_trash = self.note_trash_mode;
        let selected_folder = self.selected_note_folder_id.as_deref();
        let search_q = self.note_search_input.read(cx).text().trim().to_lowercase();
        let compact_toolbar = window_width < 920.0;

        let mut notes_list: Vec<CloudNoteView> = if in_trash {
            self.cloud_snapshot(cx).deleted_notes.clone()
        } else {
            self.cloud_snapshot(cx)
                .notes
                .iter()
                .filter(|n| match selected_folder {
                    None => true,
                    Some(fid) => n.folder_id == fid,
                })
                .cloned()
                .collect()
        };

        if !search_q.is_empty() {
            notes_list.retain(|n| {
                n.subject.to_lowercase().contains(&search_q)
                    || n.snippet.to_lowercase().contains(&search_q)
                    || n.content.to_lowercase().contains(&search_q)
            });
        }

        if !in_trash {
            if self.note_sort_by_create {
                notes_list.sort_by(|a, b| {
                    b.sticky_time
                        .cmp(&a.sticky_time)
                        .then_with(|| b.create_date.cmp(&a.create_date))
                });
            } else {
                notes_list.sort_by(|a, b| {
                    b.sticky_time
                        .cmp(&a.sticky_time)
                        .then_with(|| b.modify_date.cmp(&a.modify_date))
                });
            }
        }

        let snapshot = self.cloud_snapshot(cx);
        let active_note = self.selected_note_id.as_ref().and_then(|id| {
            if id == "__new__" {
                None
            } else if in_trash {
                snapshot.deleted_notes.iter().find(|n| &n.sync_id == id)
            } else {
                snapshot.notes.iter().find(|n| &n.sync_id == id)
            }
        });

        let scope_label = if in_trash {
            "最近删除".to_string()
        } else if let Some(fid) = selected_folder {
            if fid == "0" {
                "未分类".to_string()
            } else {
                self.cloud_snapshot(cx)
                    .note_folders
                    .iter()
                    .find(|f| f.sync_id == fid)
                    .map(|f| f.name.clone())
                    .unwrap_or_else(|| "文件夹".to_string())
            }
        } else {
            "全部笔记".to_string()
        };

        let close_icon = sidebar_icon(if palette.is_dark {
            "modal_close_dark.png"
        } else {
            "modal_close.png"
        });

        let body_text = self.note_body_input.read(cx).text();
        let char_count = body_text.chars().count();
        let modify_ts = active_note.map(|n| n.modify_date).unwrap_or(0);
        let sort_by_create = self.note_sort_by_create;

        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_row()
            // 左栏：220px 笔记列表面板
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
                    // 1. 顶部分类菜单触发器 + 待办快捷切换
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
                                    .id("note-scope-btn")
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
                                            .max_w(px(110.0))
                                            .truncate()
                                            .text_size(px(15.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(scope_label),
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
                                            "note-switch-todo-btn",
                                            "待办",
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
                                                    SidebarNavItem::CloudTodos,
                                                ));
                                            }),
                                        ),
                                    )
                                    .child(
                                        ui_icon_button(
                                            "note-sync-btn",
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
                    // 2. 搜索栏 + 排序切换 + 新建图标按钮
                    .child(
                        div()
                            .w_full()
                            .px_3()
                            .pt_0p5()
                            .pb_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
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
                                            .child(self.note_search_input.clone()),
                                    ),
                            )
                            .when(!in_trash, |row| {
                                row.child(
                                    ui_icon_button(
                                        "note-sort-toggle-btn",
                                        "icons/sort.svg",
                                        if sort_by_create {
                                            palette.accent
                                        } else {
                                            palette.text_secondary
                                        },
                                        palette,
                                    )
                                    .when(sort_by_create, |b| b.bg(palette.accent_bg))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.note_sort_by_create = !this.note_sort_by_create;
                                            this.show_toast(
                                                if this.note_sort_by_create {
                                                    "已切换为按创建时间排序"
                                                } else {
                                                    "已切换为按修改时间排序"
                                                },
                                                cx,
                                            );
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    ui_icon_button(
                                        "note-create-circle-btn",
                                        "icons/plus.svg",
                                        palette.text_primary,
                                        palette,
                                    )
                                    .bg(palette.subtle_btn_bg)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.note_scope_menu_open = false;
                                            this.select_cloud_note(Some("__new__".to_string()), cx);
                                        },
                                    )),
                                )
                            }),
                    )
                    // 3. 同步异常横幅（如有）
                    .when_some(
                        render_cloud_error_banner(&self.services, "note-err", palette, cx),
                        |col, banner| col.child(div().px_3().pb_2().child(banner)),
                    )
                    // 4. 旧版笔记网页入口提示条
                    .when(self.show_old_notes_notice, |col| {
                        col.child(
                            div().px_3().pb_1p5().child(
                                div()
                                    .w_full()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(8.0))
                                    .bg(palette.surface_subtle)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(palette.text_secondary)
                                                    .child("旧版笔记 ·"),
                                            )
                                            .child(
                                                div()
                                                    .id("old-notes-web-link")
                                                    .cursor_pointer()
                                                    .text_size(px(11.5))
                                                    .text_color(palette.accent)
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation()
                                                    })
                                                    .on_click(|_, _, _| {
                                                        DaemonClient::open_external_url(
                                                            "https://i.mi.com/note/h5",
                                                        );
                                                    })
                                                    .child("网页查看"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("old-notes-notice-close")
                                            .w(px(16.0))
                                            .h(px(16.0))
                                            .flex_shrink_0()
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show_old_notes_notice = false;
                                                cx.notify();
                                            }))
                                            .child(
                                                img(close_icon)
                                                    .w(px(12.0))
                                                    .h(px(12.0))
                                                    .object_fit(gpui::ObjectFit::Contain),
                                            ),
                                    ),
                            ),
                        )
                    })
                    // 5. 笔记列表
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(scroll_view(
                                "official-note-list-scroll",
                                div()
                                    .w_full()
                                    .px_3()
                                    .pb_4()
                                    .gap_0p5()
                                    .when(notes_list.is_empty(), |col| {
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
                                                    "没有符合的笔记"
                                                } else if self.cloud_syncing(cx) {
                                                    "正在同步云笔记…"
                                                } else {
                                                    "暂无笔记"
                                                }),
                                        )
                                    })
                                    .children(notes_list.iter().enumerate().map(|(idx, note)| {
                                        let is_sel = self.selected_note_id.as_deref()
                                            == Some(note.sync_id.as_str());
                                        let nid = note.sync_id.clone();
                                        let display_title = if note.subject.trim().is_empty() {
                                            "新建笔记".to_string()
                                        } else {
                                            note.subject.clone()
                                        };
                                        let display_sub = if !note.snippet.trim().is_empty() {
                                            note.snippet.clone()
                                        } else {
                                            note.content
                                                .lines()
                                                .find(|l| !l.trim().is_empty())
                                                .unwrap_or("无附加内容")
                                                .to_string()
                                        };
                                        let date_str =
                                            format_official_note_list_date(if in_trash {
                                                note.deleted_at
                                            } else if self.note_sort_by_create {
                                                note.create_date
                                            } else {
                                                note.modify_date
                                            });

                                        div()
                                            .id(("fon-note-item", idx))
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.0))
                                            .bg(if is_sel {
                                                palette.surface_subtle
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                if is_sel {
                                                    s
                                                } else {
                                                    s.bg(palette.surface_hover)
                                                }
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.note_scope_menu_open = false;
                                                this.select_cloud_note(Some(nid.clone()), cx);
                                            }))
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(13.5))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(palette.text_primary)
                                                            .child(display_title),
                                                    )
                                                    .when(note.sticky_time > 0, |row| {
                                                        row.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px_1p5()
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(palette.warning_bg)
                                                                .text_size(px(10.0))
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(palette.warning)
                                                                .child("置顶"),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .truncate()
                                                    .text_size(px(12.0))
                                                    .text_color(palette.text_muted)
                                                    .child(format!("{date_str}  ·  {display_sub}")),
                                            )
                                    })),
                            )),
                    ),
            )
            // 右栏：工具栏 + 多行无边框文档编辑区
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(px(HEADER_HEIGHT_PX))
                            .pl(if compact_toolbar { px(16.0) } else { px(24.0) })
                            .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .overflow_hidden()
                            .window_drag_area()
                            .when(!in_trash, |bar| {
                                let save_label = if self.note_saving {
                                    "保存中…"
                                } else if self.is_dirty(cx) {
                                    "保存 *"
                                } else {
                                    "保存"
                                };
                                let save_variant = if self.is_dirty(cx) {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Subtle
                                };
                                let mut grp = div()
                                    .flex_shrink_0()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        ui_button(
                                            "ntb-save-icon",
                                            save_label,
                                            save_variant,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.save_current_cloud_note(cx);
                                            }),
                                        ),
                                    );
                                if let Some(n) = active_note.cloned() {
                                    let sid = n.sync_id.clone();
                                    let stag = n.sync_tag.clone();
                                    let reload_confirming =
                                        self.confirm.as_deref() == Some("note_reload_discard");
                                    grp = grp
                                        .child(if reload_confirming {
                                            ui_button(
                                                "ntb-reload",
                                                "确认放弃草稿",
                                                ButtonVariant::DangerTint,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reload_current_cloud_note(cx);
                                            }))
                                            .into_any_element()
                                        } else {
                                            ui_icon_button(
                                                "ntb-reload",
                                                "icons/refresh.svg",
                                                palette.text_secondary,
                                                palette,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reload_current_cloud_note(cx);
                                            }))
                                            .into_any_element()
                                        })
                                        .child(
                                            ui_icon_button(
                                                "ntb-delete-icon",
                                                "icons/trash.svg",
                                                palette.text_secondary,
                                                palette,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.delete_cloud_note(
                                                        sid.clone(),
                                                        stag.clone(),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        );
                                }
                                bar.child(grp)
                            })
                            .when(in_trash, |bar| {
                                if let Some(n) = active_note.cloned() {
                                    let rec_id = n.sync_id.clone();
                                    let purge_id = n.sync_id.clone();
                                    let purge_tag = n.sync_tag.clone();
                                    let confirm_key = format!("note_purge:{purge_id}");
                                    let confirming =
                                        self.confirm.as_deref() == Some(confirm_key.as_str());
                                    bar.child(
                                        div()
                                            .flex_shrink_0()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                ui_button(
                                                    "ntb-restore-btn",
                                                    "恢复",
                                                    ButtonVariant::AccentTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.restore_cloud_note(rec_id.clone(), cx);
                                                })),
                                            )
                                            .child(
                                                ui_button(
                                                    "ntb-purge-btn",
                                                    if confirming {
                                                        "确认永久删除"
                                                    } else {
                                                        "永久删除"
                                                    },
                                                    ButtonVariant::DangerTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if this.request_confirm(confirm_key.clone(), cx)
                                                    {
                                                        this.purge_cloud_note(
                                                            purge_id.clone(),
                                                            purge_tag.clone(),
                                                            cx,
                                                        );
                                                    }
                                                })),
                                            ),
                                    )
                                } else {
                                    bar
                                }
                            }),
                    )
                    // 文档编辑画布（支持真实多行输入、折行与滚动）
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(scroll_view(
                                "official-note-doc-scroll",
                                div()
                                    .w_full()
                                    .px(if compact_toolbar { px(28.0) } else { px(48.0) })
                                    .pt_5()
                                    .pb_10()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .w_full()
                                            .text_size(px(23.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(self.note_title_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .mt_2()
                                            .mb_4()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .text_color(palette.text_muted)
                                                    .child(format_official_editor_meta(
                                                        modify_ts, char_count,
                                                    )),
                                            )
                                            .when(in_trash, |row| {
                                                row.child(
                                                    div()
                                                        .px_2()
                                                        .py(px(1.0))
                                                        .rounded_full()
                                                        .bg(palette.surface_subtle)
                                                        .text_size(px(11.0))
                                                        .text_color(palette.text_muted)
                                                        .child("回收站只读预览"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_h(px(320.0))
                                            .text_size(px(15.0))
                                            .line_height(px(24.0))
                                            .text_color(palette.text_primary)
                                            .child(self.note_body_input.clone()),
                                    ),
                            )),
                    ),
            )
            .when(self.note_scope_menu_open, |root| {
                root.child(self.render_note_scope_popover(palette, cx))
            })
    }

    /// 笔记/待办分类切换浮层菜单（支持新建与删除自定义文件夹）。
    pub(super) fn render_note_scope_popover(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let weak = cx.weak_entity();
        deferred(
            ui_popover_backdrop("note-scope-backdrop", move |_, cx| {
                let _ = weak.update(cx, |this, cx| this.close_popovers(cx));
            })
            .child(
                ui_popover_surface("note-scope-popover", palette)
                    .absolute()
                    .top(px(46.0))
                    .left(px(12.0))
                    .w(px(220.0))
                    .p_2p5()
                    .rounded(px(16.0))
                        .gap_1()
                        .child(render_popover_menu_row(
                            "pop-scope-all",
                            "全部笔记",
                            !self.note_trash_mode && self.selected_note_folder_id.is_none(),
                            palette,
                            cx.listener(|this, _, _, cx| {
                                if !this.flush_dirty_note_if_needed(cx) {
                                    return;
                                }
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = false;
                                this.selected_note_folder_id = None;
                                let next = this
                                    .cloud_snapshot(cx)
                                    .notes
                                    .first()
                                    .map(|n| n.sync_id.clone());
                                reset_scroll("official-note-list-scroll");
                                this.select_cloud_note(next, cx);
                            }),
                        ))
                        .child(render_popover_menu_row(
                            "pop-scope-uncat",
                            "未分类",
                            !self.note_trash_mode
                                && self.selected_note_folder_id.as_deref() == Some("0"),
                            palette,
                            cx.listener(|this, _, _, cx| {
                                if !this.flush_dirty_note_if_needed(cx) {
                                    return;
                                }
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = false;
                                this.selected_note_folder_id = Some("0".to_string());
                                let next = this
                                    .cloud_snapshot(cx)
                                    .notes
                                    .iter()
                                    .find(|n| n.folder_id == "0")
                                    .map(|n| n.sync_id.clone());
                                reset_scroll("official-note-list-scroll");
                                this.select_cloud_note(next, cx);
                            }),
                        ))
                        .child(
                            div()
                                .px_3()
                                .pt_1p5()
                                .pb_0p5()
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_muted)
                                .child("我的文件夹"),
                        )
                        .when(self.cloud_snapshot(cx).note_folders.is_empty(), |pop| {
                            pop.child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_muted)
                                    .child("暂无自定义文件夹"),
                            )
                        })
                        .children(self.cloud_snapshot(cx).note_folders.iter().enumerate().map(
                            |(idx, folder)| {
                                let fid = folder.sync_id.clone();
                                let del_fid = folder.sync_id.clone();
                                let del_tag = folder.sync_tag.clone();
                                let confirm_key = format!("folder_del:{del_fid}");
                                let confirming =
                                    self.confirm.as_deref() == Some(confirm_key.as_str());
                                let active = !self.note_trash_mode
                                    && self.selected_note_folder_id.as_deref()
                                        == Some(folder.sync_id.as_str());
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(div().flex_1().min_w_0().child(render_popover_menu_row(
                                        format!("pop-folder-{idx}"),
                                        &folder.name,
                                        active,
                                        palette,
                                        cx.listener(move |this, _, _, cx| {
                                            if !this.flush_dirty_note_if_needed(cx) {
                                                return;
                                            }
                                            this.note_scope_menu_open = false;
                                            this.note_trash_mode = false;
                                            this.selected_note_folder_id = Some(fid.clone());
                                            let next = this
                                                .cloud_snapshot(cx)
                                                .notes
                                                .iter()
                                                .find(|n| n.folder_id == fid)
                                                .map(|n| n.sync_id.clone());
                                            reset_scroll("official-note-list-scroll");
                                            this.select_cloud_note(next, cx);
                                        }),
                                    )))
                                    .child(
                                        div()
                                            .id(("del-note-folder", idx))
                                            .px_1p5()
                                            .py_1()
                                            .rounded(px(6.0))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(palette.danger_bg))
                                            .text_size(px(11.5))
                                            .text_color(palette.danger)
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if this.request_confirm(confirm_key.clone(), cx) {
                                                    this.delete_cloud_note_folder(
                                                        del_fid.clone(),
                                                        del_tag.clone(),
                                                        cx,
                                                    );
                                                }
                                            }))
                                            .child(if confirming { "确认" } else { "删除" }),
                                    )
                            },
                        ))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .h(px(28.0))
                                        .px_2()
                                        .rounded(px(7.0))
                                        .bg(palette.input_bg)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .child(self.note_folder_input.clone()),
                                )
                                .child(
                                    ui_button(
                                        "pop-add-folder-btn",
                                        "新建",
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.create_cloud_note_folder(cx);
                                        },
                                    )),
                                ),
                        )
                        .child(render_popover_menu_row(
                            "pop-scope-trash",
                            "最近删除",
                            self.note_trash_mode,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                if !this.flush_dirty_note_if_needed(cx) {
                                    return;
                                }
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = true;
                                this.selected_note_folder_id = None;
                                let next = this
                                    .cloud_snapshot(cx)
                                    .deleted_notes
                                    .first()
                                    .map(|n| n.sync_id.clone());
                                reset_scroll("official-note-list-scroll");
                                this.select_cloud_note(next, cx);
                            }),
                        )),
                ),
        )
    }
}
