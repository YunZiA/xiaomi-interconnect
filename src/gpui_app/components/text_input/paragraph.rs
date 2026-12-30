//! 段落排版和非文字装饰。前缀不进入字节坐标，软折行只在首行绘制编号或勾选框。

use super::{layout::wrap, *};
use crate::note_document::{Align, Kind, Marks, Object, Paragraph, Styles, MAX_INDENT, OBJECT};
use gpui::{
    fill, point, size, App, Font, Hsla, RenderImage, StrikethroughStyle, TextAlign, TextRun,
    UnderlineStyle,
};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct NoteColors {
    pub(super) task_checked: Hsla,
    pub(super) task_check_fg: Hsla,
    pub(super) link: Hsla,
}

#[derive(Clone)]
pub(super) enum Decoration {
    Prefix(ShapedLine),
    Task(Option<ShapedLine>),
    Quote,
    Rule(Pixels),
    Image(Arc<RenderImage>, Pixels),
    Attachment(ShapedLine),
}

impl Decoration {
    pub(super) fn paint(
        &self,
        pos: Point<Pixels>,
        h: Pixels,
        color: Hsla,
        note_colors: NoteColors,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            Self::Task(check) => {
                let left = pos.x - px(23.);
                let area = Bounds::new(
                    point(left, pos.y + (h - px(15.)) * 0.5),
                    size(px(15.), px(15.)),
                );
                let tint = if check.is_some() {
                    note_colors.task_checked
                } else {
                    color.opacity(0.62)
                };
                window.paint_quad(gpui::quad(
                    area,
                    px(4.),
                    if check.is_some() {
                        tint
                    } else {
                        tint.opacity(0.)
                    },
                    px(1.5),
                    tint,
                    Default::default(),
                ));
                if let Some(label) = check {
                    let x = left + (px(15.) - label.width) * 0.5;
                    let _ = label.paint(point(x, pos.y), h, TextAlign::Left, None, window, cx);
                }
            }
            Self::Prefix(label) | Self::Attachment(label) => {
                let x = match self {
                    Self::Prefix(_) => pos.x - label.width - px(8.),
                    _ => pos.x,
                };
                let _ = label.paint(point(x, pos.y), h, TextAlign::Left, None, window, cx);
            }
            Self::Quote => window.paint_quad(fill(
                Bounds::new(
                    point(pos.x - px(15.), pos.y + px(1.)),
                    size(px(3.), h - px(2.)),
                ),
                color.opacity(0.38),
            )),
            Self::Rule(width) => window.paint_quad(fill(
                Bounds::new(point(pos.x, pos.y + h * 0.5), size(*width, px(1.))),
                color.opacity(0.25),
            )),
            Self::Image(img, width) => {
                let area = Bounds::new(point(pos.x, pos.y + px(4.)), size(*width, h - px(8.)));
                let _ = window.paint_image(area, area, px(6.).into(), img.clone(), 0, false);
            }
        }
    }
}

fn styled_run(
    len: usize,
    font: &Font,
    color: Hsla,
    link_color: Hsla,
    p: Paragraph,
    m: &Marks,
    marked: bool,
) -> TextRun {
    let mut font = font.clone();
    if p.heading != 0 || m.bold {
        font = font.bold();
    }
    if m.italic {
        font = font.italic();
    }
    let checked = matches!(p.kind, Kind::Task(true));
    let mut color = if checked || p.kind == Kind::Quote {
        color.opacity(0.68)
    } else {
        color
    };
    let background_color = m
        .highlight
        .map(|value| crate::gpui_app::theme::note_highlight_bg(value, color));
    if m.link.is_some() {
        color = link_color;
    }
    TextRun {
        len,
        font,
        color,
        background_color,
        underline: (marked || m.underline || m.link.is_some()).then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: false,
        }),
        strikethrough: (m.strike || checked).then_some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(color),
        }),
    }
}

pub(super) fn runs(
    range: Range<usize>,
    styles: Option<&Styles>,
    marked: Option<&Range<usize>>,
    font: &Font,
    color: Hsla,
    link_color: Hsla,
    p: Paragraph,
) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut add = |r: Range<usize>, m: &Marks| {
        let mut push = |len, ime| runs.push(styled_run(len, font, color, link_color, p, m, ime));
        if let Some(mark) = marked.filter(|mark| mark.start < r.end && mark.end > r.start) {
            if r.start < mark.start {
                push(mark.start - r.start, false);
            }
            push(mark.end.min(r.end) - mark.start.max(r.start), true);
            if mark.end < r.end {
                push(r.end - mark.end, false);
            }
        } else {
            push(r.len(), false);
        }
    };
    if let Some(styles) =
        styles.filter(|s| !range.is_empty() && s.runs(range.clone()).next().is_some())
    {
        for (r, m) in styles.runs(range) {
            add(r, m);
        }
    } else {
        add(range, &Marks::default());
    }
    runs
}

/// 前后换行被删除时，附件仍各自占一条视觉行，原始字节选区不受影响。
fn fragments<'a>(text: &'a str, styles: Option<&Styles>) -> Vec<(usize, usize, &'a str, bool)> {
    let mut fragments = Vec::new();
    let mut offset = 0;
    for (index, line) in text.split('\n').enumerate() {
        let end = offset + line.len();
        if let Some(s) = styles.filter(|_| line.contains(OBJECT)) {
            for (&key, _) in s.objects.range(offset..end) {
                if key > offset {
                    fragments.push((index, offset, &text[offset..key], false));
                }
                offset = key + OBJECT.len_utf8();
                fragments.push((index, key, &text[key..offset], offset == end));
            }
        }
        if offset < end || line.is_empty() {
            fragments.push((index, offset, &text[offset..end], true));
        }
        offset = end + 1;
    }
    fragments
}

pub(super) fn shape_document_lines(
    text: &str,
    font: Font,
    color: Hsla,
    note_colors: NoteColors,
    marked: Option<&Range<usize>>,
    font_size: Pixels,
    width: Option<Pixels>,
    input: &TextInput,
    window: &mut Window,
) -> Vec<VisualLine> {
    let mut lines = Vec::new();
    let mut y = px(0.);
    let mut numbers = [0u32; MAX_INDENT as usize + 1];
    let styles = input.styles();
    for (index, offset, line, last) in fragments(text, styles) {
        let first = offset == 0 || text.as_bytes()[offset - 1] == b'\n';
        let p = styles
            .and_then(|s| s.paragraphs.get(index))
            .copied()
            .unwrap_or_default();
        let depth = p.indent as usize;
        numbers[depth + 1..].fill(0);
        if first {
            if p.kind == Kind::Number {
                numbers[depth] += 1;
            } else {
                numbers[depth] = 0;
            }
        }
        let mut height = window.line_height()
            + px(match p.heading {
                1 => 10.,
                2 => 6.,
                3 => 3.,
                _ => 0.,
            });
        let fs = font_size
            + px(match p.heading {
                1 => 10.,
                2 => 6.,
                3 => 3.,
                _ => 0.,
            });
        let label = |s: String, size, tint| {
            let run = styled_run(
                s.len(),
                &font,
                tint,
                note_colors.link,
                Paragraph::default(),
                &Marks::default(),
                false,
            );
            window
                .text_system()
                .shape_line(s.into(), size, &[run], None)
        };
        let (mut decoration, gap) = match p.kind {
            Kind::Bullet => (
                Some(Decoration::Prefix(label("•".into(), px(18.), color))),
                px(20.),
            ),
            Kind::Number => {
                let n = label(format!("{}.", numbers[depth]), font_size, color);
                let gap = n.width + px(10.);
                (Some(Decoration::Prefix(n)), gap)
            }
            Kind::Task(done) => (
                Some(Decoration::Task(done.then(|| {
                    label("✓".into(), px(14.), note_colors.task_check_fg)
                }))),
                px(25.),
            ),
            Kind::Quote => (Some(Decoration::Quote), px(16.)),
            Kind::Text => (None, px(0.)),
        };
        let indent = px(p.indent as f32 * 22.) + gap;
        let available = width.map(|w| (w - indent).max(px(25.)));
        let mut object_width = None;
        let object = styles
            .and_then(|s| s.objects.get(&offset))
            .filter(|_| line.len() == OBJECT.len_utf8() && line.starts_with(OBJECT));
        if let Some(object) = object {
            let max_width = available.unwrap_or(px(320.));
            decoration = Some(match object {
                Object::Rule => {
                    object_width = Some(max_width);
                    Decoration::Rule(max_width)
                }
                Object::Image { id, .. } => {
                    if let Some(img) = input.note.as_ref().and_then(|note| note.images.get(id)) {
                        let sz = img.size(0);
                        let w = (sz.width.0 as f32).max(1.);
                        let h = (sz.height.0 as f32).max(1.);
                        let scale = (f32::from(max_width) / w).min(400. / h).min(1.);
                        height = px(h * scale + 8.);
                        object_width = Some(px(w * scale));
                        Decoration::Image(img.clone(), px(w * scale))
                    } else {
                        Decoration::Attachment(label(
                            crate::i18n::tr("▧  图片", "▧  Image").into(),
                            font_size,
                            color.opacity(0.65),
                        ))
                    }
                }
                Object::Extension(raw) => Decoration::Attachment(label(
                    if raw.starts_with("<sound") {
                        crate::i18n::tr("♫  录音", "♫  Audio")
                    } else {
                        crate::i18n::tr("附件", "Attachment")
                    }
                    .into(),
                    font_size,
                    color.opacity(0.65),
                )),
            });
        }
        let runs = runs(
            offset..offset + line.len(),
            styles.filter(|_| !input.content.is_empty() && !input.obscure),
            marked,
            &font,
            color,
            note_colors.link,
            p,
        );
        let shaped = window
            .text_system()
            .shape_line(line.to_string().into(), fs, &runs, None);
        for (i, mut vl) in wrap(shaped, offset, available).into_iter().enumerate() {
            let free = available.map_or(px(0.), |width| {
                (width - object_width.unwrap_or(vl.shaped.width)).max(px(0.))
            });
            let x = indent
                + match p.align {
                    Align::Left => px(0.),
                    Align::Center => free * 0.5,
                    Align::Right => free,
                };
            vl.origin = point(x, y);
            vl.height = height;
            vl.is_logical_end &= last;
            if (i == 0 && (first || object.is_some())) || p.kind == Kind::Quote {
                vl.decoration = decoration.clone();
            }
            lines.push(vl);
            y += height;
        }
    }
    lines
}
