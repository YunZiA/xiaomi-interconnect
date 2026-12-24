//! 云笔记的编辑模型。文字只保存可见内容，格式范围与输入框共用 UTF-8 字节坐标。
//! 每个换行符对应一个新段落，嵌入对象只占一个替换字符，删除和撤销沿用文本选区。

use std::{collections::BTreeMap, ops::Range, sync::Arc};

mod codec;
#[cfg(test)]
mod tests;
pub(crate) use codec::{decode, plain_text, snippet};

pub(crate) const OBJECT: char = '\u{fffc}';
pub(crate) const MAX_INDENT: u8 = 6;
/// 单张图片的原始字节上限，给跨进程传输的 Base64 编码留出空间。
pub(crate) const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Image,
    Highlight,
    Heading(u8),
    Bold,
    Italic,
    Underline,
    Task,
    Strike,
    Bullet,
    Number,
    Rule,
    Quote,
    Center,
    Right,
    Indent,
    Outdent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    Text,
    Task(bool),
    Bullet,
    Number,
    Quote,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Align {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Paragraph {
    /// 0 为正文，1 到 3 为标题。
    pub heading: u8,
    pub kind: Kind,
    /// 额外缩进级数，从 0 开始，云端字段从 1 开始。
    pub indent: u8,
    pub align: Align,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// 按 RGBA 存储，空值表示无荧光笔。
    pub highlight: Option<u32>,
    pub link: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Object {
    Rule,
    Image {
        id: Arc<str>,
        source: Option<Arc<str>>,
    },
    /// 当前无法编辑的附件或扩展节点不解构，写回时原样恢复。
    Extension(Arc<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    range: Range<usize>,
    marks: Marks,
}

/// 连续同样式的区间合并存储，撤销历史无需为每个字符复制一份样式。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Styles {
    spans: Vec<Span>,
    pub paragraphs: Vec<Paragraph>,
    pub objects: BTreeMap<usize, Object>,
}

impl Format {
    pub fn inline(self) -> bool {
        matches!(
            self,
            Self::Bold | Self::Italic | Self::Underline | Self::Strike | Self::Highlight
        )
    }

    fn active(self, m: &Marks, p: Paragraph) -> bool {
        match self {
            Self::Bold => m.bold,
            Self::Italic => m.italic,
            Self::Underline => m.underline,
            Self::Strike => m.strike,
            Self::Highlight => m.highlight.is_some(),
            Self::Heading(n) => p.heading == n,
            Self::Task => matches!(p.kind, Kind::Task(_)),
            Self::Number => p.kind == Kind::Number,
            Self::Bullet => p.kind == Kind::Bullet,
            Self::Quote => p.kind == Kind::Quote,
            Self::Center => p.align == Align::Center,
            Self::Right => p.align == Align::Right,
            _ => false,
        }
    }

    pub fn set_mark(self, m: &mut Marks, on: bool) {
        match self {
            Self::Bold => m.bold = on,
            Self::Italic => m.italic = on,
            Self::Underline => m.underline = on,
            Self::Strike => m.strike = on,
            Self::Highlight => m.highlight = on.then_some(0xffe783ff),
            _ => {}
        }
    }

    fn set_paragraph(self, p: &mut Paragraph, on: bool) {
        match self {
            Self::Heading(level) => p.heading = if on { level } else { 0 },
            Self::Indent => p.indent = (p.indent + 1).min(MAX_INDENT),
            Self::Outdent => p.indent = p.indent.saturating_sub(1),
            Self::Center => p.align = if on { Align::Center } else { Align::Left },
            Self::Right => p.align = if on { Align::Right } else { Align::Left },
            Self::Task | Self::Bullet | Self::Number | Self::Quote => {
                p.kind = match (self, on) {
                    (Self::Task, true) => Kind::Task(matches!(p.kind, Kind::Task(true))),
                    (Self::Bullet, true) => Kind::Bullet,
                    (Self::Number, true) => Kind::Number,
                    (Self::Quote, true) => Kind::Quote,
                    _ => Kind::Text,
                }
            }
            _ => {}
        }
    }
}

fn push_span(spans: &mut Vec<Span>, range: Range<usize>, marks: Marks) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = spans
        .last_mut()
        .filter(|s| s.marks == marks && s.range.end == range.start)
    {
        last.range.end = range.end;
    } else {
        spans.push(Span { range, marks });
    }
}

pub(crate) fn paragraph_index(text: &str, pos: usize) -> usize {
    text.as_bytes()[..pos]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

fn selected_paragraphs(text: &str, range: &Range<usize>) -> Range<usize> {
    let first = paragraph_index(text, range.start);
    let last = paragraph_index(text, range.end.saturating_sub(1).max(range.start));
    first..last + 1
}

impl Styles {
    pub fn image_ids(&self) -> impl Iterator<Item = &Arc<str>> {
        self.objects.values().filter_map(|obj| match obj {
            Object::Image { id, .. } => Some(id),
            _ => None,
        })
    }

    pub fn resolve_image(&mut self, local: &str, remote: &Arc<str>) {
        for obj in self.objects.values_mut() {
            if let Object::Image { id, source } = obj {
                if id.as_ref() == local {
                    *id = remote.clone();
                    *source = None;
                }
            }
        }
    }

    pub fn runs(&self, range: Range<usize>) -> impl Iterator<Item = (Range<usize>, &Marks)> {
        let start = self.spans.partition_point(|s| s.range.end <= range.start);
        self.spans[start..]
            .iter()
            .take_while(move |s| s.range.start < range.end)
            .map(move |s| {
                (
                    s.range.start.max(range.start)..s.range.end.min(range.end),
                    &s.marks,
                )
            })
    }

    pub fn typing_marks(&self, text: &str, pos: usize) -> Marks {
        let i = if pos > 0 && text.as_bytes()[pos - 1] != b'\n' {
            pos - 1
        } else {
            pos
        };
        self.runs(i..i + 1)
            .next()
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    pub fn active(
        &self,
        text: &str,
        range: &Range<usize>,
        typing: Option<&Marks>,
        f: Format,
    ) -> bool {
        if f.inline() {
            if range.is_empty() {
                return f.active(
                    typing.unwrap_or(&self.typing_marks(text, range.start)),
                    Paragraph::default(),
                );
            }
            return text[range.clone()].contains(|c| c != '\n')
                && self
                    .runs(range.clone())
                    .filter(|(r, _)| text[r.clone()].contains(|c| c != '\n'))
                    .all(|(_, m)| f.active(m, Paragraph::default()));
        }
        self.paragraphs[selected_paragraphs(text, range)]
            .iter()
            .all(|p| f.active(&Marks::default(), *p))
    }

    pub fn can_apply(&self, text: &str, range: &Range<usize>, f: Format) -> bool {
        if !matches!(f, Format::Indent | Format::Outdent) {
            return true;
        }
        let selected = &self.paragraphs[selected_paragraphs(text, range)];
        match f {
            Format::Indent => selected.iter().any(|p| p.indent < MAX_INDENT),
            Format::Outdent => selected.iter().any(|p| p.indent > 0),
            _ => true,
        }
    }

    pub fn apply(&mut self, text: &str, range: Range<usize>, f: Format) {
        let on = !self.active(text, &range, None, f);
        if f.inline() {
            let mut spans = Vec::new();
            for part in [0..range.start, range.clone(), range.end..text.len()] {
                for (r, m) in self.runs(part) {
                    let mut marks = m.clone();
                    if range.contains(&r.start) {
                        f.set_mark(&mut marks, on);
                    }
                    push_span(&mut spans, r, marks);
                }
            }
            self.spans = spans;
        } else {
            for p in &mut self.paragraphs[selected_paragraphs(text, &range)] {
                f.set_paragraph(p, on);
            }
        }
    }

    /// 与文本替换同步执行，换行继承段落，标题末尾回车恢复正文，新待办始终未勾选。
    pub fn replace(
        &mut self,
        text: &str,
        range: Range<usize>,
        inserted: &str,
        typing: Option<&Marks>,
    ) {
        let mut spans = Vec::new();
        for (r, m) in self.runs(0..range.start) {
            push_span(&mut spans, r, m.clone());
        }
        let end = range.start + inserted.len();
        let marks = typing
            .cloned()
            .unwrap_or_else(|| self.typing_marks(text, range.start));
        push_span(&mut spans, range.start..end, marks);
        for (r, m) in self.runs(range.end..text.len()) {
            push_span(
                &mut spans,
                r.start - range.end + end..r.end - range.end + end,
                m.clone(),
            );
        }
        self.spans = spans;
        let tail = self.objects.split_off(&range.end);
        self.objects.retain(|&k, _| k < range.start);
        self.objects
            .extend(tail.into_iter().map(|(k, v)| (k - range.end + end, v)));

        let first = paragraph_index(text, range.start);
        let last = paragraph_index(text, range.end);
        let mut next = self.paragraphs[first];
        if text[range.end..].split('\n').next() == Some("") {
            next.heading = 0;
        }
        if matches!(next.kind, Kind::Task(_)) {
            next.kind = Kind::Task(false);
        }
        self.paragraphs.splice(
            first + 1..last + 1,
            std::iter::repeat_n(next, inserted.matches('\n').count()),
        );
    }
}
