//! 宽窗保持单行工具栏，窄窗按文字和段落分组换行，右端预留文件操作与窗口控件。

use gpui::{div, prelude::*, px, Context, Div, Focusable, MouseButton};

use super::{editor, CloudNoteView, CloudNotesView, PageLayout, ThemePalette};
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::store::Confirmable;
use crate::i18n::tr;
use crate::note_document::Format;

const FORMATS: [(Format, &str, &str, &str, &str); 18] = [
    (Format::Image, "note-image", "notes/image.svg", "插入图片", "Insert image"),
    (
        Format::Highlight,
        "note-highlight",
        "notes/highlight.svg",
        "荧光笔",
        "Highlight",
    ),
    (Format::Heading(1), "note-h1", "notes/h1.svg", "一级标题", "Heading 1"),
    (Format::Heading(2), "note-h2", "notes/h2.svg", "二级标题", "Heading 2"),
    (Format::Heading(3), "note-h3", "notes/h3.svg", "三级标题", "Heading 3"),
    (Format::Bold, "note-bold", "notes/bold.svg", "粗体", "Bold"),
    (Format::Italic, "note-italic", "notes/italic.svg", "斜体", "Italic"),
    (
        Format::Underline,
        "note-underline",
        "notes/underline.svg",
        "下划线",
        "Underline",
    ),
    (Format::Task, "note-task", "notes/task.svg", "任务清单", "Checklist"),
    (Format::Strike, "note-strike", "notes/strike.svg", "删除线", "Strikethrough"),
    (
        Format::Bullet,
        "note-bullet",
        "notes/bullet.svg",
        "无序列表",
        "Bulleted list",
    ),
    (
        Format::Number,
        "note-number",
        "notes/number.svg",
        "有序列表",
        "Numbered list",
    ),
    (Format::Rule, "note-rule", "notes/rule.svg", "分隔线", "Divider"),
    (Format::Quote, "note-quote", "notes/quote.svg", "引用", "Quote"),
    (
        Format::Center,
        "note-center",
        "notes/center.svg",
        "居中对齐",
        "Align center",
    ),
    (Format::Right, "note-right", "notes/right.svg", "右对齐", "Align right"),
    (
        Format::Indent,
        "note-indent",
        "notes/indent.svg",
        "增加缩进",
        "Increase indent",
    ),
    (
        Format::Outdent,
        "note-outdent",
        "notes/outdent.svg",
        "减少缩进",
        "Decrease indent",
    ),
];

#[cfg(test)]
#[test]
fn note_icons_are_embedded_and_render_at_toolbar_size() {
    use crate::gpui_app::assets::{embedded_bytes, EmbeddedImages};
    let renderer = gpui::SvgRenderer::new(std::sync::Arc::new(EmbeddedImages));
    let paths = FORMATS.iter().map(|item| item.2).chain([
        "notes/add.svg",
        "notes/sort.svg",
        "notes/pin.svg",
        "notes/sync.svg",
        "notes/save.svg",
        "notes/reload.svg",
        "notes/trash.svg",
        "notes/paper.svg",
    ]);
    for path in paths {
        let bytes = embedded_bytes(path).unwrap_or_else(|| panic!("缺少笔记图标 {path}"));
        let image = renderer.render_single_frame(&bytes, 1.0).unwrap();
        assert!(
            image
                .as_bytes(0)
                .unwrap()
                .chunks_exact(4)
                .any(|pixel| pixel[3] > 0),
            "{path}"
        );
    }
}

impl CloudNotesView {
    pub(super) fn toolbar(
        &self,
        layout: PageLayout,
        note: Option<&CloudNoteView>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> (Div, Option<Div>) {
        let tools = div();
        if !self.editor_available(cx) {
            return (tools, None);
        }
        if self.note_trash_mode {
            return (
                tools.children(note.map(|n| self.trash_actions(n, palette, cx))),
                None,
            );
        }
        let draft = self.selected_note_id.as_deref() == Some("__new__");
        if !draft && note.is_none() {
            return (tools, None);
        }

        let actions = self.document_actions(note, palette, cx);
        let inset = f32::from(layout.inset);
        let right = layout.content_width - editor::list_width(layout);
        let safe = (WIN_CONTROLS_SAFE_RIGHT_PX - inset).max(0.0);
        // 预留栏间距、组间距和三个文件按钮。新建笔记保存后不改变格式按钮位置。
        let controls = if self.confirm.is_confirming("note_reload_discard") {
            160.0
        } else {
            92.0
        };
        let available = right - inset * 1.2 - safe - 12.0 - controls;
        let width = right - inset * 1.2;
        let enabled = draft || self.note_editor_base.is_some();
        let min_width = 24.0 * FORMATS.len() as f32 + 10.0;
        let row = |items, width| self.format_bar(items, width, enabled, palette, cx);
        let left = px(inset * 1.2 - 8.0);
        if available >= min_width {
            let all = row(&FORMATS, available).debug_selector(|| "note-formats".into());
            (tools.child(all.ml(left)).child(actions), None)
        } else if width < min_width && available >= 8.0 * 24.0 + 10.0 {
            let top = row(&FORMATS[..8], available).debug_selector(|| "note-formats".into());
            let bottom = row(&FORMATS[8..], width);
            (
                tools.child(top.ml(left)).child(actions),
                Some(bottom.mb_2()),
            )
        } else {
            let all = row(&FORMATS, width).debug_selector(|| "note-formats".into());
            (tools.child(actions), Some(all.mb_2()))
        }
    }

    fn format_bar(
        &self,
        items: &[(Format, &'static str, &'static str, &'static str, &'static str)],
        width: f32,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let columns = if width < 24.0 * items.len() as f32 + 10.0 {
            10
        } else {
            items.len()
        };
        let button_width = ((width - 10.0) / columns as f32).floor().min(37.0);
        let input = self.note_body_input.read(cx);
        let mut bar = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for group in items.chunks(columns) {
            let mut row = div().flex().items_center();
            for &(format, id, path, label_zh, label_en) in group {
                let enabled = enabled && input.can_format(format);
                let active = input.format_active(format);
                let tint = if active {
                    palette.accent
                } else {
                    palette.text_primary
                };
                if format == Format::Highlight {
                    row = row.child(div().mx(px(4.0)).w(px(1.0)).h(px(16.0)).bg(palette.border));
                }
                row = row.child(
                    editor::tool(id, path, tr(label_zh, label_en), tint, palette)
                        .when(active, |b| b.bg(palette.accent_bg))
                        .w(px(button_width))
                        .when(!enabled, |b| b.opacity(0.38).cursor_default())
                        .when(enabled, |b| {
                            b.on_click(cx.listener(move |this, _, window, cx| {
                                if format == Format::Image {
                                    this.pick_note_image(window, cx);
                                    return;
                                }
                                this.note_body_input.update(cx, |input, cx| {
                                    input.apply_format(format, window, cx);
                                    window.focus(&input.focus_handle(cx), cx);
                                });
                            }))
                        }),
                );
            }
            bar = bar.child(row);
        }
        bar
    }

    fn document_actions(
        &self,
        note: Option<&CloudNoteView>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let dirty = self.is_dirty(cx);
        let mut bar = PageLayout::actions().ml_auto().child(
            editor::tool(
                "ntb-save-icon",
                "notes/save.svg",
                if self.note_saving {
                    tr("保存中…", "Saving…")
                } else {
                    tr("保存笔记", "Save note")
                },
                if dirty {
                    palette.accent
                } else {
                    palette.text_primary
                },
                palette,
            )
            .when(dirty, |b| b.bg(palette.accent_bg))
            .when(!dirty || self.note_saving, |b| {
                b.opacity(0.45).cursor_default()
            })
            .when(dirty && !self.note_saving, |b| {
                b.on_click(cx.listener(|this, _, _, cx| this.save_current_cloud_note(cx)))
            }),
        );
        if let Some(note) = note {
            let id = note.sync_id.clone();
            let tag = note.sync_tag.clone();
            let discard = self.confirm.is_confirming("note_reload_discard");
            let reload = if discard {
                ui_button(
                    "ntb-reload",
                    tr("确认放弃草稿", "Discard Draft"),
                    ButtonVariant::DangerTint,
                    ButtonSize::Sm,
                    palette,
                )
            } else {
                editor::tool(
                    "ntb-reload",
                    "notes/reload.svg",
                    tr("重新加载这篇笔记", "Reload note"),
                    palette.text_primary,
                    palette,
                )
            };
            bar = bar
                .child(
                    reload
                        .on_click(cx.listener(|this, _, _, cx| this.reload_current_cloud_note(cx))),
                )
                .child(PageLayout::trailing_icon(
                    editor::tool(
                        "ntb-delete-icon",
                        "notes/trash.svg",
                        tr("移入最近删除", "Move to Recently Deleted"),
                        palette.text_primary,
                        palette,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.delete_cloud_note(id.clone(), tag.clone(), cx);
                    })),
                ));
        }
        bar
    }

    fn trash_actions(
        &self,
        note: &CloudNoteView,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let restore_id = note.sync_id.clone();
        let id = note.sync_id.clone();
        let tag = note.sync_tag.clone();
        let key = format!("note_purge:{id}");
        let confirming = self.confirm.is_confirming(&key);
        PageLayout::actions()
            .ml_auto()
            .child(
                ui_button(
                    "ntb-restore-btn",
                    tr("恢复", "Restore"),
                    ButtonVariant::AccentTint,
                    ButtonSize::Sm,
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.restore_cloud_note(restore_id.clone(), cx);
                })),
            )
            .child(
                ui_button(
                    "ntb-purge-btn",
                    if confirming {
                        tr("确认永久删除", "Confirm Permanent Delete")
                    } else {
                        tr("永久删除", "Delete Permanently")
                    },
                    ButtonVariant::DangerTint,
                    ButtonSize::Sm,
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.request_confirm(key.clone(), cx) {
                        this.purge_cloud_note(id.clone(), tag.clone(), cx);
                    }
                })),
            )
    }
}
