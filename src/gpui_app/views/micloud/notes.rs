//! 小米云笔记视图（双栏列表、多行正文编辑与文件夹分类浮层）。

use gpui::{
    BoxShadow, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, StyledImage, deferred, div, img, point, prelude::*, px,
    rgba,
};

use super::{
    format_official_editor_meta, format_official_note_list_date, icon_svg,
    open_url_in_system_browser,
};
use crate::gpui_app::backend::CloudNoteView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, WindowDragExt, ui_button, ui_icon_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    InterconnectWorkspace, SidebarNavItem, scroll_view, sidebar_icon,
};

impl InterconnectWorkspace {
    pub(crate) fn render_cloud_notes_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_trash = self.note_trash_mode;
        let selected_folder = self.selected_note_folder_id.as_deref();
        let search_q = self.note_search_input.read(cx).text().trim().to_lowercase();
        let compact_toolbar = self.window_width < 920.0;

        let mut notes_list: Vec<CloudNoteView> = if in_trash {
            self.cloud_snapshot.deleted_notes.clone()
        } else {
            self.cloud_snapshot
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

        let active_note = self.selected_note_id.as_ref().and_then(|id| {
            if id == "__new__" {
                None
            } else if in_trash {
                self.cloud_snapshot
                    .deleted_notes
                    .iter()
                    .find(|n| &n.sync_id == id)
            } else {
                self.cloud_snapshot.notes.iter().find(|n| &n.sync_id == id)
            }
        });

        let scope_label = if in_trash {
            "最近删除".to_string()
        } else if let Some(fid) = selected_folder {
            if fid == "0" {
                "未分类".to_string()
            } else {
                self.cloud_snapshot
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
            // 左栏：240px 笔记列表面板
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
                    // 1. 顶部分类菜单触发器 + 待办快捷切换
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
                                            .max_w(px(124.0))
                                            .truncate()
                                            .text_size(px(15.5))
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.select_sidebar_item(
                                                SidebarNavItem::CloudTodos,
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        ui_icon_button(
                                            "note-sync-btn",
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
                                    .on_click(cx.listener(|this, _, _, cx| {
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
                                    })),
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.note_scope_menu_open = false;
                                        this.select_cloud_note(Some("__new__".to_string()), cx);
                                    })),
                                )
                            }),
                    )
                    // 3. 同步异常横幅（如有）
                    .when_some(
                        self.render_cloud_error_banner("note-err", palette, cx),
                        |col, banner| col.child(div().px_3().pb_2().child(banner)),
                    )
                    // 4. 旧版笔记网页入口提示卡
                    .when(self.show_old_notes_notice, |col| {
                        col.child(
                            div()
                                .px_3()
                                .pb_2()
                                .child(
                                    div()
                                        .w_full()
                                        .p_3()
                                        .rounded(px(12.0))
                                        .bg(palette.surface_subtle)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(px(12.0))
                                                        .text_color(palette.text_secondary)
                                                        .child("旧版笔记暂不支持应用内查看，"),
                                                )
                                                .child(
                                                    div()
                                                        .id("old-notes-web-link")
                                                        .cursor_pointer()
                                                        .text_size(px(12.0))
                                                        .text_color(palette.accent)
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            |_, _, cx| cx.stop_propagation(),
                                                        )
                                                        .on_click(|_, _, _| {
                                                            open_url_in_system_browser(
                                                                "https://i.mi.com/note/h5",
                                                            );
                                                        })
                                                        .child("前往网页查看"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("old-notes-notice-close")
                                                .w(px(18.0))
                                                .h(px(18.0))
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    |_, _, cx| cx.stop_propagation(),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show_old_notes_notice = false;
                                                    cx.notify();
                                                }))
                                                .child(
                                                    img(close_icon)
                                                        .w(px(13.0))
                                                        .h(px(13.0))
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
                                                } else if self.cloud_syncing {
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
                                        let date_str = format_official_note_list_date(if in_trash {
                                            note.deleted_at
                                        } else if self.note_sort_by_create {
                                            note.create_date
                                        } else {
                                            note.modify_date
                                        });

                                        div()
                                            .id(("fon-note-item", idx))
                                            .w_full()
                                            .px_3p5()
                                            .py_3()
                                            .rounded(px(10.0))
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
                                                    .truncate()
                                                    .text_size(px(14.5))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(palette.text_primary)
                                                    .child(display_title),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .truncate()
                                                    .text_size(px(13.0))
                                                    .text_color(palette.text_secondary)
                                                    .child(display_sub),
                                            )
                                            .child(
                                                div()
                                                    .pt_0p5()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .text_color(palette.text_muted)
                                                            .child(date_str),
                                                    )
                                                    .when(note.sticky_time > 0, |row| {
                                                        row.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(palette.warning_bg)
                                                                .text_size(px(10.5))
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(palette.warning)
                                                                .child("置顶"),
                                                        )
                                                    }),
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
                            .h(px(46.0))
                            .pl(if compact_toolbar { px(14.0) } else { px(24.0) })
                            .pr(px(136.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .overflow_hidden()
                            .window_drag_area()
                            .when(!in_trash, |bar| {
                                let md_tools: &[(&'static str, &'static str, &'static str)] =
                                    if compact_toolbar {
                                        &[
                                            ("ntb-h1", "H1", "# "),
                                            ("ntb-b", "B", "**粗体**"),
                                            ("ntb-todo", "待办", "- [ ] "),
                                            ("ntb-ul", "列表", "- "),
                                        ]
                                    } else {
                                        &[
                                            ("ntb-h1", "H1", "# "),
                                            ("ntb-h2", "H2", "## "),
                                            ("ntb-b", "B", "**粗体**"),
                                            ("ntb-i", "I", "*斜体*"),
                                            ("ntb-todo", "☑", "- [ ] "),
                                            ("ntb-ul", "≡", "- "),
                                            ("ntb-hr", "—", "\n---\n"),
                                        ]
                                    };
                                let save_label = if self.note_saving {
                                    "保存中…"
                                } else if self.note_dirty {
                                    "保存 *"
                                } else {
                                    "保存"
                                };
                                let save_variant = if self.note_dirty {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Subtle
                                };
                                bar.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_0p5()
                                        .children(md_tools.iter().copied().map(
                                            |(id, icon_txt, md)| {
                                                ui_button(
                                                    id,
                                                    icon_txt,
                                                    ButtonVariant::Ghost,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .px_2()
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation()
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.append_cloud_note_markdown(md, cx);
                                                }))
                                            },
                                        )),
                                )
                                .child({
                                    let grp = div()
                                        .flex_shrink_0()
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
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_current_cloud_note(cx);
                                            })),
                                        );
                                    if let Some(n) = active_note.cloned() {
                                        let sid = n.sync_id.clone();
                                        let stag = n.sync_tag.clone();
                                        grp.child(
                                            ui_icon_button(
                                                "ntb-delete-icon",
                                                "icons/trash.svg",
                                                palette.text_secondary,
                                                palette,
                                            )
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_cloud_note(
                                                    sid.clone(),
                                                    stag.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    } else {
                                        grp
                                    }
                                })
                            })
                            .when(in_trash, |bar| {
                                if let Some(n) = active_note.cloned() {
                                    let rec_id = n.sync_id.clone();
                                    let purge_id = n.sync_id.clone();
                                    let purge_tag = n.sync_tag.clone();
                                    let confirm_key = format!("note_purge:{purge_id}");
                                    let confirming =
                                        self.confirm_token.as_deref() == Some(confirm_key.as_str());
                                    bar.child(
                                        div()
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
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation()
                                                })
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
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation()
                                                })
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
                                            .when(self.note_dirty && !in_trash, |row| {
                                                row.child(
                                                    div()
                                                        .px_2()
                                                        .py(px(1.0))
                                                        .rounded_full()
                                                        .bg(palette.accent_bg)
                                                        .text_size(px(11.0))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(palette.accent)
                                                        .child("未保存修改 (Ctrl+S)"),
                                                )
                                            })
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
        deferred(
            div()
                .id("note-scope-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_scope_popovers(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_scope_popovers(cx);
                    }),
                )
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .id("note-scope-popover")
                        .occlude()
                        .absolute()
                        .top(px(50.0))
                        .left(px(12.0))
                        .w(px(232.0))
                        .p_2p5()
                        .rounded(px(16.0))
                        .bg(palette.elevated_bg)
                        .border_1()
                        .border_color(palette.border)
                        .shadow(vec![BoxShadow {
                            color: rgba(0x00000024).into(),
                            blur_radius: px(28.0),
                            spread_radius: px(0.0),
                            offset: point(px(0.0), px(8.0)),
                            inset: false,
                        }])
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(self.render_popover_menu_row(
                            "pop-scope-all",
                            "全部笔记",
                            !self.note_trash_mode
                                && self.selected_note_folder_id.is_none()
                                && self.sidebar_nav == SidebarNavItem::CloudNotes,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = false;
                                this.selected_note_folder_id = None;
                                let next = this.cloud_snapshot.notes.first().map(|n| n.sync_id.clone());
                                this.select_sidebar_item(SidebarNavItem::CloudNotes, cx);
                                this.select_cloud_note(next, cx);
                            }),
                        ))
                        .child(self.render_popover_menu_row(
                            "pop-scope-uncat",
                            "未分类",
                            !self.note_trash_mode
                                && self.selected_note_folder_id.as_deref() == Some("0")
                                && self.sidebar_nav == SidebarNavItem::CloudNotes,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = false;
                                this.selected_note_folder_id = Some("0".to_string());
                                let next = this
                                    .cloud_snapshot
                                    .notes
                                    .iter()
                                    .find(|n| n.folder_id == "0")
                                    .map(|n| n.sync_id.clone());
                                this.select_sidebar_item(SidebarNavItem::CloudNotes, cx);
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
                        .when(self.cloud_snapshot.note_folders.is_empty(), |pop| {
                            pop.child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_muted)
                                    .child("暂无自定义文件夹"),
                            )
                        })
                        .children(self.cloud_snapshot.note_folders.iter().enumerate().map(
                            |(idx, folder)| {
                                let fid = folder.sync_id.clone();
                                let del_fid = folder.sync_id.clone();
                                let del_tag = folder.sync_tag.clone();
                                let confirm_key = format!("folder_del:{del_fid}");
                                let confirming =
                                    self.confirm_token.as_deref() == Some(confirm_key.as_str());
                                let active = !self.note_trash_mode
                                    && self.selected_note_folder_id.as_deref()
                                        == Some(folder.sync_id.as_str());
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div().flex_1().min_w_0().child(self.render_popover_menu_row(
                                            format!("pop-folder-{idx}"),
                                            &folder.name,
                                            active,
                                            palette,
                                            cx.listener(move |this, _, _, cx| {
                                                this.note_scope_menu_open = false;
                                                this.note_trash_mode = false;
                                                this.selected_note_folder_id = Some(fid.clone());
                                                let next = this
                                                    .cloud_snapshot
                                                    .notes
                                                    .iter()
                                                    .find(|n| n.folder_id == fid)
                                                    .map(|n| n.sync_id.clone());
                                                this.select_sidebar_item(
                                                    SidebarNavItem::CloudNotes,
                                                    cx,
                                                );
                                                this.select_cloud_note(next, cx);
                                            }),
                                        )),
                                    )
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.create_cloud_note_folder(cx);
                                    })),
                                ),
                        )
                        .child(self.render_popover_menu_row(
                            "pop-scope-trash",
                            "最近删除",
                            self.note_trash_mode && self.sidebar_nav == SidebarNavItem::CloudNotes,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = true;
                                this.selected_note_folder_id = None;
                                let next = this
                                    .cloud_snapshot
                                    .deleted_notes
                                    .first()
                                    .map(|n| n.sync_id.clone());
                                this.select_sidebar_item(SidebarNavItem::CloudNotes, cx);
                                this.select_cloud_note(next, cx);
                            }),
                        ))
                        .child(div().my_1().w_full().h(px(1.0)).bg(palette.border))
                        .child(self.render_popover_menu_row(
                            "pop-scope-todo",
                            "待办",
                            self.sidebar_nav == SidebarNavItem::CloudTodos,
                            palette,
                            cx.listener(|this, _, _, cx| {
                                this.note_scope_menu_open = false;
                                this.select_sidebar_item(SidebarNavItem::CloudTodos, cx);
                            }),
                        )),
                ),
        )
    }
}
