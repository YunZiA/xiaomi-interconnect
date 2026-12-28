//! 笔记专用编辑状态。文字沿用输入框、输入法和撤销栈，普通表单不分配格式或图片缓存。

use super::{paragraph::Decoration, *};
use crate::note_document::{
    self, paragraph_index, Format, Kind, Marks, Object, Paragraph, Styles, OBJECT,
};
use gpui::RenderImage;
use std::{collections::HashMap, sync::Arc};

#[derive(Clone)]
pub(super) struct RichState {
    styles: Arc<Styles>,
    pub(super) typing: Option<Marks>,
}

pub(super) struct Note {
    pub state: RichState,
    pub reveal_cursor: bool,
    pub scroll: gpui::ScrollHandle,
    source: String,
    base: (SharedString, Arc<Styles>),
    pub images: HashMap<Arc<str>, Arc<RenderImage>>,
    /// 仅保留在当前笔记内，保存时只上传仍在正文里的图片。
    pending: HashMap<Arc<str>, Arc<[u8]>>,
}

/// 暂存编辑中的富文本和待上传图片，不持有输入焦点、撤销历史或云端图片预览。
pub(crate) struct NoteDraft {
    content: SharedString,
    note: Option<Box<Note>>,
}

impl TextInput {
    /// 将未保存的内容移出编辑器，云端图片需在下次授权后重新加载。
    pub(crate) fn take_note_draft(&mut self, cx: &mut Context<Self>) -> NoteDraft {
        let mut note = self.note.take();
        if let Some(n) = &mut note {
            n.images.retain(|id, _| n.pending.contains_key(id));
        }
        let content = self.content.clone();
        self.set_text_silent("", cx);
        NoteDraft { content, note }
    }

    /// 调用方确认账号和授权后恢复草稿，保留图片的临时引用及原始排版。
    pub(crate) fn restore_note_draft(&mut self, draft: NoteDraft, cx: &mut Context<Self>) {
        self.set_text_silent(draft.content, cx);
        self.note = draft.note;
    }

    pub(crate) fn set_note_document(
        &mut self,
        source: String,
        scroll: gpui::ScrollHandle,
        cx: &mut Context<Self>,
    ) {
        let (text, styles) = note_document::decode(&source);
        self.set_text_silent(text, cx);
        let styles = Arc::new(styles);
        self.note = Some(Box::new(Note {
            scroll,
            reveal_cursor: false,
            state: RichState {
                styles: styles.clone(),
                typing: None,
            },
            source,
            base: (self.content.clone(), styles),
            images: HashMap::new(),
            pending: HashMap::new(),
        }));
    }

    pub(super) fn styles(&self) -> Option<&Styles> {
        self.note.as_ref().map(|n| n.state.styles.as_ref())
    }

    /// 未改正文时保留原始片段、属性顺序和换行，避免仅改标题也重写附件。
    pub(crate) fn note_content(&self) -> String {
        let Some(n) = &self.note else {
            return self.text();
        };
        if n.base.0 == self.content && n.base.1 == n.state.styles {
            return n.source.clone();
        }
        n.state.styles.encode(&self.content, &n.source)
    }

    pub(super) fn replace_styles(&mut self, range: Range<usize>, inserted: &str) {
        if let Some(n) = &mut self.note {
            Arc::make_mut(&mut n.state.styles).replace(
                &self.content,
                range,
                inserted,
                n.state.typing.as_ref(),
            );
        }
    }

    pub(crate) fn format_active(&self, format: Format) -> bool {
        self.note.as_ref().is_some_and(|n| {
            n.state.styles.active(
                &self.content,
                &self.selected_range,
                n.state.typing.as_ref(),
                format,
            )
        })
    }

    pub(crate) fn can_format(&self, format: Format) -> bool {
        !self.read_only
            && self.marked_range.is_none()
            && self
                .styles()
                .is_some_and(|s| s.can_apply(&self.content, &self.selected_range, format))
    }

    fn edit_styles(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Styles, &str)) {
        self.record_undo(0..0, 0, false);
        let state = &mut self.note.as_mut().unwrap().state;
        edit(Arc::make_mut(&mut state.styles), &self.content);
        state.typing = None;
        cx.emit(TextInputEvent::Changed(self.text()));
        cx.notify();
    }

    pub(crate) fn apply_format(
        &mut self,
        format: Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_format(format) {
            return;
        }
        let range = self.selected_range.clone();
        match format {
            Format::Image => return,
            Format::Rule => self.insert_object(Object::Rule, window, cx),
            _ if range.is_empty() && format.inline() => {
                let on = !self.format_active(format);
                let state = &mut self.note.as_mut().unwrap().state;
                let marks = state
                    .typing
                    .get_or_insert_with(|| state.styles.typing_marks(&self.content, range.start));
                format.set_mark(marks, on);
                cx.notify();
            }
            _ => self.edit_styles(cx, |styles, text| styles.apply(text, range, format)),
        }
    }

    pub(super) fn exit_paragraph(&mut self, enter: bool, cx: &mut Context<Self>) -> bool {
        let Some(styles) = self.styles() else {
            return false;
        };
        let pos = self.cursor_offset();
        if !self.selected_range.is_empty()
            || self.marked_range.is_some()
            || (pos != 0 && !self.content[..pos].ends_with('\n'))
            || (enter && pos != self.content.len() && !self.content[pos..].starts_with('\n'))
        {
            return false;
        }
        let index = paragraph_index(&self.content, pos);
        if styles.paragraphs[index] == Paragraph::default() {
            return false;
        }
        self.edit_styles(cx, |s, _| s.paragraphs[index] = Paragraph::default());
        true
    }

    pub(super) fn toggle_task_at(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_format(Format::Task) {
            return false;
        }
        let Some(bounds) = self.last_bounds else {
            return false;
        };
        let Some(line) = self.last_visual_lines.iter().find(|l| {
            let start = bounds.origin + l.origin;
            matches!(l.decoration, Some(Decoration::Task(_)))
                && position.y >= start.y
                && position.y < start.y + l.height
                && position.x >= start.x - px(25.)
                && position.x < start.x
        }) else {
            return false;
        };
        let index = paragraph_index(&self.content, line.doc_range.start.min(self.content.len()));
        self.edit_styles(cx, |s, _| {
            if let Some(Paragraph {
                kind: Kind::Task(done),
                ..
            }) = s.paragraphs.get_mut(index)
            {
                *done = !*done;
            }
        });
        true
    }

    fn insert_object(&mut self, object: Object, window: &mut Window, cx: &mut Context<Self>) {
        let start = self.selected_range.start;
        let prefix = if start > 0 && !self.content[..start].ends_with('\n') {
            "\n"
        } else {
            ""
        };
        self.replace_text_in_range(None, &format!("{prefix}{OBJECT}\n"), window, cx);
        let offset = start + prefix.len();
        let index = paragraph_index(&self.content, offset);
        let state = &mut self.note.as_mut().unwrap().state;
        let styles = Arc::make_mut(&mut state.styles);
        styles.objects.insert(offset, object);
        styles.paragraphs[index] = Paragraph::default();
        state.typing = None;
    }

    pub(crate) fn insert_image(
        &mut self,
        data: Arc<[u8]>,
        image: Arc<RenderImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_format(Format::Image) {
            return;
        }
        let id: Arc<str> = format!("local-{}", uuid::Uuid::new_v4()).into();
        let note = self.note.as_mut().unwrap();
        note.images.insert(id.clone(), image);
        note.pending.insert(id.clone(), data);
        self.insert_object(Object::Image { id, source: None }, window, cx);
    }

    pub(crate) fn pending_images(&self) -> Vec<(Arc<str>, Arc<[u8]>)> {
        let Some(n) = &self.note else {
            return Vec::new();
        };
        n.state
            .styles
            .image_ids()
            .filter_map(|id| n.pending.get(id).map(|data| (id.clone(), data.clone())))
            .collect()
    }

    pub(crate) fn missing_note_images(&self) -> Vec<Arc<str>> {
        let Some(n) = &self.note else {
            return Vec::new();
        };
        n.state
            .styles
            .image_ids()
            .filter(|id| !n.images.contains_key(*id))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn cache_note_image(
        &mut self,
        id: Arc<str>,
        image: Arc<RenderImage>,
        cx: &mut Context<Self>,
    ) {
        if let Some(note) = self.note.as_mut() {
            note.images.insert(id, image);
            cx.notify();
        }
    }

    /// 上传完成时用户可能仍在输入，同时替换当前状态和撤销历史中的临时引用。
    pub(crate) fn resolve_note_image(&mut self, local: &Arc<str>, remote: &Arc<str>) {
        let Some(n) = &mut self.note else {
            return;
        };
        n.pending.remove(local);
        if let Some(image) = n.images.remove(local) {
            n.images.insert(remote.clone(), image);
        }
        for state in std::iter::once(&mut n.state)
            .chain(self.undo_stack.iter_mut().filter_map(|e| e.rich.as_mut()))
        {
            if state.styles.image_ids().any(|id| id == local) {
                Arc::make_mut(&mut state.styles).resolve_image(local, remote);
            }
        }
    }
}
