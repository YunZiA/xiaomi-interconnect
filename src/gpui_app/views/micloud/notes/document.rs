//! 文档的标题、修改时间、字数与正文共用滚动视口，排版工具始终固定。

use gpui::{div, prelude::*, px, Context, Div, Focusable, FontWeight};
use unicode_segmentation::UnicodeSegmentation;

use super::{CloudNoteView, CloudNotesView, PageLayout, ThemePalette};
use crate::gpui_app::components::{scroll_view, FONT_BODY_SM, FONT_TITLE};
use crate::gpui_app::views::micloud::{format_timestamp_ms, icon_svg};

fn character_count(text: &str) -> usize {
    text.graphemes(true)
        .filter(|g| !g.trim().is_empty() && !g.starts_with(crate::note_document::OBJECT))
        .count()
}

impl CloudNotesView {
    pub(super) fn document(
        &self,
        layout: PageLayout,
        note: Option<&CloudNoteView>,
        formats: Option<Div>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        if !self.editor_available(cx) || self.selected_note_id.is_none() {
            return self.empty_document(palette, cx);
        }

        let body_width = layout.content_width - super::editor::list_width(layout);
        let inset = px(((body_width - 340.0) * 0.11).clamp(8.0, 42.0));
        let count = character_count(&self.note_body_input.read(cx).text());
        let status = if self.note_trash_mode {
            Some("只读")
        } else if self.note_saving {
            Some("保存中…")
        } else if self.recovered_copy {
            Some("草稿已恢复，保存为新笔记")
        } else if self.is_dirty(cx) {
            Some("未保存")
        } else if note.is_some() && self.note_editor_base.is_none() {
            Some("只读预览")
        } else {
            None
        };
        let metadata = div()
            .debug_selector(|| "note-meta".into())
            .mt_1p5()
            .mb_5()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(FONT_BODY_SM))
            .line_height(px(20.0))
            .text_color(palette.text_muted)
            .when_some(note.filter(|n| n.modify_date > 0), |row, n| {
                row.child(format_timestamp_ms(n.modify_date))
                    .child(div().w(px(1.0)).h(px(12.0)).bg(palette.border))
            })
            .child(format!("{count} 字"))
            .when_some(status, |row, label| {
                row.child(div().text_color(palette.text_secondary).child(label))
            });

        let page = div()
            .pt_2()
            .pb_10()
            .px(inset)
            .text_color(palette.text_primary)
            .child(
                div()
                    .debug_selector(|| "note-title".into())
                    .w_full()
                    .overflow_hidden()
                    .text_size(px(if layout.compact { 24.0 } else { 26.0 }))
                    .line_height(px(36.0))
                    .font_weight(FontWeight::BOLD)
                    .child(self.note_title_input.clone()),
            )
            .child(metadata)
            .child(
                div()
                    .id("note-body")
                    .debug_selector(|| "note-body".into())
                    .w_full()
                    .min_h(px(240.0))
                    .text_size(px(16.0))
                    .line_height(px(30.0))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.note_body_input.read(cx).focus_handle(cx), cx);
                    }))
                    .child(self.note_body_input.clone()),
            );
        div().children(formats).child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(scroll_view("official-note-doc-scroll", page)),
        )
    }

    fn empty_document(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let locked = !self.editor_available(cx);
        let can_create = !locked && !self.note_trash_mode && !self.cloud_syncing(cx);
        div().justify_center().items_center().pb_10().child(
            div()
                .id("note-empty")
                .flex()
                .flex_col()
                .gap_3()
                .items_center()
                .text_size(px(FONT_TITLE))
                .text_color(palette.text_muted)
                .when(can_create, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.text_color(palette.accent))
                        .on_click(cx.listener(|this, _, window, cx| this.new_note(window, cx)))
                })
                .child(icon_svg(
                    "notes/paper.svg",
                    56.0,
                    if can_create {
                        palette.favorite_star
                    } else {
                        palette.text_muted
                    },
                ))
                .child(if locked && self.has_suspended_draft() {
                    "笔记已锁定，草稿暂存在内存中"
                } else if locked {
                    "笔记已锁定"
                } else if can_create {
                    "新建笔记"
                } else {
                    "未选择笔记"
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_ignores_line_breaks_and_keeps_combined_characters_together() {
        assert_eq!(character_count("可乐\n\n盘子"), 4);
        assert_eq!(character_count(" e\u{301}  👩‍💻\t"), 2);
    }
}
