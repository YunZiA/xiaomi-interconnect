//! 左栏仅对快照下标筛选、排序。摘要、日期与置顶图标只为可见行构建。

use std::sync::Arc;

use gpui::{div, prelude::*, px, Context, Div, FontWeight, MouseButton};

use super::{editor, CloudNotesView, PageLayout, ThemePalette};
use crate::application_api::{CloudNoteView, CloudSnapshot};
use crate::gpui_app::components::{
    editor_search_box, reset_scroll, virtual_scroll_list_parts, FONT_BODY_COMPACT, FONT_BODY_SM,
    FONT_MD, FONT_TITLE, RADIUS_DIALOG,
};
use crate::gpui_app::views::micloud::{
    format_official_note_list_date, icon_svg, render_cloud_error_banner,
};
use crate::i18n::tr;

impl CloudNotesView {
    pub(super) fn scope_title(
        &self,
        layout: PageLayout,
        label: String,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let open = self.note_scope_menu_open;
        div().flex().child(
            div()
                .id("note-scope-btn")
                .debug_selector(|| "page-scope".into())
                .group("notes-scope")
                .min_w_0()
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.note_scope_menu_open = !this.note_scope_menu_open;
                    cx.notify();
                }))
                .child(
                    layout
                        .title(label, palette)
                        .min_w_0()
                        .group_hover("notes-scope", move |s| s.text_color(palette.accent)),
                )
                .child(icon_svg(
                    if open {
                        "icons/chevron_down.svg"
                    } else {
                        "icons/chevron_right.svg"
                    },
                    16.0,
                    if open {
                        palette.accent
                    } else {
                        palette.text_secondary
                    },
                )),
        )
    }

    fn search_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let created = self.note_sort_by_create;
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .pb_2()
            .child(
                editor_search_box(&self.note_search_input, palette, cx)
                    .flex_1()
                    .min_w_0(),
            )
            .when(!self.note_trash_mode && self.editor_available(cx), |row| {
                row.child(
                    editor::tool(
                        "note-sort-toggle-btn",
                        "notes/sort.svg",
                        if created {
                            tr("切换为按修改时间排序", "Sort by modified time")
                        } else {
                            tr("切换为按创建时间排序", "Sort by created time")
                        },
                        if created {
                            palette.accent
                        } else {
                            palette.text_primary
                        },
                        palette,
                    )
                    .size(px(34.0))
                    .rounded_full()
                    .bg(palette.input_bg)
                    .when(created, |b| b.bg(palette.accent_bg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.note_sort_by_create = !this.note_sort_by_create;
                        reset_scroll("official-note-list-scroll");
                        this.show_toast(
                            if this.note_sort_by_create {
                                tr("已按创建时间排序", "Sorted by created time")
                            } else {
                                tr("已按修改时间排序", "Sorted by modified time")
                            },
                            cx,
                        );
                        cx.notify();
                    })),
                )
                .child(
                    editor::tool(
                        "note-create-circle-btn",
                        "notes/add.svg",
                        tr("新建笔记", "New Note"),
                        palette.text_primary,
                        palette,
                    )
                    .size(px(34.0))
                    .rounded_full()
                    .bg(palette.input_bg)
                    .on_click(cx.listener(|this, _, window, cx| this.new_note(window, cx))),
                )
            })
    }

    pub(super) fn note_list(
        &self,
        snapshot: Arc<CloudSnapshot>,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let trash = self.note_trash_mode;
        let created = self.note_sort_by_create;
        let query = self.note_search_input.read(cx).text().trim().to_lowercase();
        let notes = if trash {
            &snapshot.deleted_notes
        } else {
            &snapshot.notes
        };
        let indices = visible_notes(
            notes,
            self.selected_note_folder_id.as_deref(),
            &query,
            trash,
            created,
        );
        let list = div().child(self.search_row(palette, cx)).when_some(
            render_cloud_error_banner(&self.services, "note-err", palette, cx),
            |col, banner| col.child(div().pb_2().child(banner)),
        );
        let viewport = div().flex_1().min_h_0().overflow_hidden();
        if indices.is_empty() {
            return list.child(
                viewport
                    .pt_16()
                    .text_center()
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(palette.text_muted)
                    .child(if !query.is_empty() {
                        tr("没有符合的笔记", "No matching notes")
                    } else if self.cloud_syncing(cx) {
                        tr("正在同步云笔记…", "Syncing notes…")
                    } else if trash {
                        tr("最近删除为空", "Recently Deleted is empty")
                    } else {
                        tr("暂无笔记", "No notes yet")
                    }),
            );
        }

        let selected = self.selected_note_id.clone();
        let view = cx.weak_entity();
        let (rows, track) = virtual_scroll_list_parts(
            "official-note-list-scroll",
            indices.len(),
            move |range, _, _| {
                let notes = if trash {
                    &snapshot.deleted_notes
                } else {
                    &snapshot.notes
                };
                let is_selected = |idx: usize| selected.as_ref() == Some(&notes[idx].sync_id);
                range
                    .map(|row| {
                        let note = &notes[indices[row]];
                        let id = note.sync_id.clone();
                        let active = is_selected(indices[row]);
                        let separator =
                            !active && indices.get(row + 1).is_some_and(|&idx| !is_selected(idx));
                        let weak = view.clone();
                        note_row(
                            note,
                            note_date(note, trash, created),
                            active,
                            separator,
                            palette,
                        )
                        .id(("fon-note-item", row))
                        .debug_selector(move || format!("note-row-{row}"))
                        .cursor_pointer()
                        .when(!active, |item| {
                            item.hover(move |s| s.bg(palette.surface_hover))
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.select_cloud_note(Some(id.clone()), cx);
                            });
                        })
                    })
                    .collect()
            },
        );
        // 悬停时将滑块放进分栏留白，避免盖住行尾与选中项的圆角。
        let gutter = px(10.0);
        let track = track
            .right(-gutter)
            .invisible()
            .group_hover("note-rows", |style| style.visible());
        list.child(
            viewport
                .group("note-rows")
                .mr(-gutter)
                .pr(gutter)
                .child(rows.child(track)),
        )
    }
}

fn note_date(note: &CloudNoteView, trash: bool, created: bool) -> i64 {
    if trash {
        note.deleted_at
    } else if created {
        note.create_date
    } else {
        note.modify_date
    }
}

fn visible_notes(
    notes: &[CloudNoteView],
    folder: Option<&str>,
    query: &str,
    trash: bool,
    created: bool,
) -> Vec<usize> {
    let mut indices: Vec<_> = (0..notes.len())
        .filter(|&idx| {
            let note = &notes[idx];
            (trash || folder.is_none_or(|id| note.folder_id == id))
                && (query.is_empty()
                    || note.subject.to_lowercase().contains(query)
                    || [&note.snippet, &note.content].iter().any(|s| {
                        crate::note_document::plain_text(s)
                            .to_lowercase()
                            .contains(query)
                    }))
        })
        .collect();
    if !trash {
        indices.sort_by_key(|&idx| {
            let note = &notes[idx];
            std::cmp::Reverse((note.sticky_time, note_date(note, false, created)))
        });
    }
    indices
}

#[cfg(test)]
#[test]
fn pinned_notes_stay_first_when_sorting_filtered_results() {
    let notes = [(1, 2, 0), (3, 1, 0), (2, 3, 1)]
        .into_iter()
        .map(|(create_date, modify_date, sticky_time)| CloudNoteView {
            folder_id: "example".into(),
            content: "Weekend".into(),
            create_date,
            modify_date,
            sticky_time,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let results = |created| visible_notes(&notes, Some("example"), "week", false, created);
    assert_eq!(results(false), [2, 0, 1]);
    assert_eq!(results(true), [2, 1, 0]);
    assert!(visible_notes(&notes, Some("other"), "", false, false).is_empty());
    assert_eq!(visible_notes(&notes, None, "", true, true), [0, 1, 2]);
}

fn note_row(
    note: &CloudNoteView,
    date: i64,
    active: bool,
    separator: bool,
    palette: ThemePalette,
) -> Div {
    let title = note.subject.trim();
    let snippet = if note.snippet.trim().is_empty() {
        &note.content
    } else {
        &note.snippet
    };
    let preview = crate::note_document::plain_text(snippet)
        .chars()
        .take(160)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    div()
        .relative()
        .w_full()
        .h(px(96.0))
        .px(px(15.0))
        .py(px(13.0))
        .rounded(px(RADIUS_DIALOG))
        .when(active, |row| {
            row.bg(if palette.is_dark {
                palette.selection_overlay
            } else {
                palette.selection_overlay.opacity(0.72)
            })
        })
        .flex()
        .flex_col()
        .child(
            div()
                .truncate()
                .text_size(px(FONT_TITLE))
                .line_height(px(22.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(if title.is_empty() {
                    tr("新建笔记", "New Note").to_string()
                } else {
                    title.to_string()
                }),
        )
        .child(
            div()
                .truncate()
                .text_size(px(FONT_MD))
                .line_height(px(21.0))
                .text_color(palette.text_secondary)
                .child(preview),
        )
        .child(
            div()
                .mt_auto()
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(FONT_BODY_SM))
                .line_height(px(18.0))
                .text_color(palette.text_muted)
                .child(format_official_note_list_date(date))
                .when(note.sticky_time > 0, |row| {
                    row.child(icon_svg("notes/pin.svg", 14.0, palette.favorite_star))
                }),
        )
        .when(separator, |row| {
            row.child(
                div()
                    .absolute()
                    .bottom_0()
                    .left(px(15.0))
                    .right(px(15.0))
                    .h(px(1.0))
                    .bg(palette.border)
                    .opacity(0.65),
            )
        })
}
