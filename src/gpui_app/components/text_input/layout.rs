//! 文本整形、软折行及光标绘制。

use super::{
    paragraph::{shape_document_lines, Decoration, NoteColors},
    TextInput, VisualLine,
};
use gpui::{
    fill, point, prelude::*, px, relative, size, App, AvailableSpace, Bounds, ElementId,
    ElementInputHandler, Entity, GlobalElementId, Hsla, InspectorElementId, LayoutId, PaintQuad,
    Pixels, SharedString, Style, Window,
};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

/// 先沿字素边界软折行，再由段落排版统一确定每行位置和高度。
pub(super) fn wrap(
    shaped: gpui::ShapedLine,
    doc_offset: usize,
    wrap_width: Option<Pixels>,
) -> Vec<VisualLine> {
    let line_len = shaped.text.len();

    let Some(max_w) = wrap_width.filter(|w| *w > px(24.0)) else {
        return vec![VisualLine {
            origin: Default::default(),
            height: px(0.),
            decoration: None,
            shaped,
            doc_range: doc_offset..(doc_offset + line_len),
            is_logical_end: true,
        }];
    };

    if line_len == 0 || shaped.width <= max_w {
        return vec![VisualLine {
            origin: Default::default(),
            height: px(0.),
            decoration: None,
            shaped,
            doc_range: doc_offset..(doc_offset + line_len),
            is_logical_end: true,
        }];
    }

    let mut out = Vec::new();
    let mut remaining = shaped;
    let mut cur_offset = doc_offset;
    while !remaining.text.is_empty() && remaining.width > max_w {
        let raw_idx = remaining
            .closest_index_for_x(max_w)
            .min(remaining.text.len());
        let snapped = remaining
            .text
            .grapheme_indices(true)
            .take_while(|(i, _)| *i <= raw_idx)
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        let split_idx = if snapped > 0 {
            snapped
        } else {
            remaining
                .text
                .grapheme_indices(true)
                .nth(1)
                .map(|(i, _)| i)
                .unwrap_or(remaining.text.len())
        };
        if split_idx == 0 || split_idx >= remaining.text.len() {
            break;
        }
        let (prefix, suffix) = remaining.split_at(split_idx);
        out.push(VisualLine {
            origin: Default::default(),
            height: px(0.),
            decoration: None,
            shaped: prefix,
            doc_range: cur_offset..(cur_offset + split_idx),
            is_logical_end: false,
        });
        cur_offset += split_idx;
        remaining = suffix;
    }

    let rem_len = remaining.text.len();
    out.push(VisualLine {
        origin: Default::default(),
        height: px(0.),
        decoration: None,
        shaped: remaining,
        doc_range: cur_offset..(cur_offset + rem_len),
        is_logical_end: true,
    });
    out
}

pub(super) struct TextElement {
    pub(super) input: Entity<TextInput>,
    pub(super) placeholder_color: Hsla,
    pub(super) selection_color: Hsla,
    pub(super) cursor_color: Hsla,
    pub(super) note_colors: NoteColors,
}

pub(super) struct PrepaintState {
    paint_lines: Vec<VisualLine>,
    hit_lines: Vec<VisualLine>,
    color: Hsla,
    note_colors: NoteColors,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

#[derive(PartialEq)]
struct ShapeRequest {
    text: SharedString,
    font: gpui::Font,
    color: Hsla,
    note_colors: NoteColors,
    marked_range: Option<Range<usize>>,
    font_size: Pixels,
    wrap_width: Option<Pixels>,
}

impl ShapeRequest {
    fn for_input(
        input: &TextInput,
        text_style: &gpui::TextStyle,
        font_size: Pixels,
        placeholder_color: Hsla,
        note_colors: NoteColors,
        wrap_width: Option<Pixels>,
    ) -> (Self, bool) {
        let content = input.display_text();
        let empty = content.is_empty();
        let request = Self {
            text: if empty {
                input.placeholder_text()
            } else {
                content
            },
            font: text_style.font(),
            color: if empty {
                placeholder_color
            } else {
                text_style.color
            },
            note_colors,
            marked_range: if empty {
                None
            } else {
                input.display_marked_range()
            },
            font_size,
            wrap_width,
        };
        (request, empty)
    }

    fn shape(&self, input: &TextInput, window: &mut Window) -> Vec<VisualLine> {
        shape_document_lines(
            self.text.as_ref(),
            self.font.clone(),
            self.color,
            self.note_colors,
            self.marked_range.as_ref(),
            self.font_size,
            self.wrap_width,
            input,
            window,
        )
    }
}

/// 布局测量与实际绘制只共享同一帧的字形；宽度、内容或字样不一致时重新排版。
#[derive(Default)]
pub(super) struct Measurement {
    lines: Rc<RefCell<Option<(ShapeRequest, Vec<VisualLine>)>>>,
}

impl Element for TextElement {
    type RequestLayoutState = Measurement;
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let multiline = self.input.read(cx).multiline;
        if !multiline {
            let mut style = Style::default();
            style.size.width = relative(1.).into();
            style.size.height = window.line_height().into();
            return (window.request_layout(style, [], cx), Measurement::default());
        }

        let input_entity = self.input.clone();
        let placeholder_col = self.placeholder_color;
        let note_colors = self.note_colors;
        let measurement = Measurement::default();
        let measured_lines = measurement.lines.clone();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, cx| {
                let wrap_w = known_dimensions.width.or(match available_space.width {
                    AvailableSpace::Definite(w) => Some(w),
                    _ => None,
                });
                let input = input_entity.read(cx);
                let text_style = window.text_style();
                let font_size = text_style.font_size.to_pixels(window.rem_size());
                let line_h = window.line_height();
                let (request, _) = ShapeRequest::for_input(
                    input,
                    &text_style,
                    font_size,
                    placeholder_col,
                    note_colors,
                    wrap_w,
                );
                let mut cache = measured_lines.borrow_mut();
                if cache
                    .as_ref()
                    .is_none_or(|(previous, _)| previous != &request)
                {
                    let visual = request.shape(input, window);
                    *cache = Some((request, visual));
                }
                let visual = &cache.as_ref().expect("测量结果已经填充").1;
                let height = visual.last().map_or(line_h, |vl| vl.origin.y + vl.height);
                let width = wrap_w.unwrap_or_else(|| {
                    visual
                        .iter()
                        .map(|vl| vl.shaped.width)
                        .fold(px(0.0), |a, b| if b > a { b } else { a })
                });
                size(width, height)
            },
        );
        (layout_id, measurement)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let multiline = input.multiline;
        let read_only = input.read_only;
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let wrap_w = multiline.then_some(bounds.size.width);

        let (request, empty) = ShapeRequest::for_input(
            input,
            &style,
            font_size,
            self.placeholder_color,
            self.note_colors,
            wrap_w,
        );
        let measured = request_layout.lines.borrow_mut().take();
        let mut paint_lines = match measured {
            Some((previous, lines)) if previous == request => lines,
            _ => request.shape(input, window),
        };

        let mapped_cursor = input.map_raw_to_display_offset(cursor);
        if input.horizontal_scroll && !multiline && !empty {
            if let Some(line) = paint_lines.first_mut() {
                // 绘制、鼠标命中和输入法候选框共用同一行原点，光标仍在可视范围内时保持原位。
                let width = (bounds.size.width - px(1.5)).max(px(0.));
                let previous = input
                    .last_visual_lines
                    .first()
                    .map_or(px(0.), |line| -line.origin.x);
                let caret = line.shaped.x_for_index(mapped_cursor);
                let max_offset = (line.shaped.width - width).max(px(0.));
                line.origin.x = -previous
                    .clamp(caret - width, caret)
                    .clamp(px(0.), max_offset);
            }
        }

        let hit_lines = if empty {
            let empty_hit = shape_document_lines(
                "",
                style.font(),
                style.color,
                self.note_colors,
                None,
                font_size,
                wrap_w,
                input,
                window,
            );
            empty_hit
        } else {
            paint_lines.clone()
        };

        let mapped_start = input.map_raw_to_display_offset(selected_range.start);
        let mapped_end = input.map_raw_to_display_offset(selected_range.end);

        let mut selections = Vec::new();
        let mut cursor_quad = None;

        if selected_range.is_empty() {
            if !read_only {
                let (c_line, c_local) = hit_lines
                    .iter()
                    .enumerate()
                    .find_map(|(idx, vl)| {
                        let ok = mapped_cursor >= vl.doc_range.start
                            && (mapped_cursor < vl.doc_range.end
                                || (vl.is_logical_end && mapped_cursor == vl.doc_range.end));
                        ok.then(|| {
                            (
                                idx,
                                (mapped_cursor - vl.doc_range.start).min(vl.shaped.text.len()),
                            )
                        })
                    })
                    .unwrap_or_else(|| {
                        let last = hit_lines.len().saturating_sub(1);
                        (
                            last,
                            hit_lines
                                .get(last)
                                .map(|v| v.shaped.text.len())
                                .unwrap_or(0),
                        )
                    });
                if let Some(vl) = hit_lines.get(c_line) {
                    let cursor_x = vl.shaped.x_for_index(c_local);
                    let y_top = bounds.top() + vl.origin.y;
                    cursor_quad = Some(fill(
                        Bounds::new(
                            point(
                                (bounds.left() + vl.origin.x + cursor_x)
                                    .min(bounds.right() - px(1.5)),
                                y_top,
                            ),
                            size(px(1.5), vl.height),
                        ),
                        self.cursor_color,
                    ));
                }
            }
        } else {
            for vl in &hit_lines {
                let line_sel_limit = if vl.is_logical_end {
                    vl.doc_range.end + 1
                } else {
                    vl.doc_range.end
                };
                if mapped_end > vl.doc_range.start && mapped_start < line_sel_limit {
                    let l_start = mapped_start
                        .saturating_sub(vl.doc_range.start)
                        .min(vl.shaped.text.len());
                    let l_end = mapped_end
                        .saturating_sub(vl.doc_range.start)
                        .min(vl.shaped.text.len());
                    let x1 = bounds.left() + vl.origin.x + vl.shaped.x_for_index(l_start);
                    let mut x2 = bounds.left() + vl.origin.x + vl.shaped.x_for_index(l_end);
                    if let Some(Decoration::Image(_, width) | Decoration::Rule(width)) =
                        &vl.decoration
                    {
                        x2 = x1 + *width;
                    }
                    if mapped_end > vl.doc_range.end && vl.is_logical_end {
                        x2 = (x2 + px(6.0)).min(bounds.right());
                    }
                    if x2 > x1 {
                        let y_top = bounds.top() + vl.origin.y;
                        selections.push(fill(
                            Bounds::from_corners(point(x1, y_top), point(x2, y_top + vl.height)),
                            self.selection_color,
                        ));
                    }
                }
            }
        }

        PrepaintState {
            paint_lines,
            hit_lines,
            color: style.color,
            note_colors: self.note_colors,
            cursor: cursor_quad,
            selections,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for vl in &prepaint.paint_lines {
            let origin = bounds.origin + vl.origin;
            let _ = vl.shaped.paint_background(
                origin,
                vl.height,
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            );
            if let Some(decoration) = &vl.decoration {
                decoration.paint(
                    origin,
                    vl.height,
                    prepaint.color,
                    prepaint.note_colors,
                    window,
                    cx,
                );
            }
        }
        for quad in prepaint.selections.drain(..) {
            window.paint_quad(quad);
        }
        for vl in prepaint.paint_lines.drain(..) {
            if matches!(
                vl.decoration,
                Some(Decoration::Image(..) | Decoration::Rule(_) | Decoration::Attachment(_))
            ) {
                continue;
            }
            let origin = bounds.origin + vl.origin;
            let _ = vl
                .shaped
                .paint(origin, vl.height, gpui::TextAlign::Left, None, window, cx);
        }

        // 仅焦点仍属于输入框时绘制插入光标，失焦后立即隐藏。
        let caret = prepaint.cursor.as_ref().map(|q| q.bounds);
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let hit_lines = std::mem::take(&mut prepaint.hit_lines);
        self.input.update(cx, |input, cx| {
            input.last_visual_lines = hit_lines;
            input.last_bounds = Some(bounds);
            let Some(note) = &mut input.note else {
                return;
            };
            // 仅响应刚刚发生的编辑或光标移动，手动滚动阅读时不把视口拉回。
            if !std::mem::take(&mut note.reveal_cursor) || !focus_handle.is_focused(window) {
                return;
            }
            let Some(caret) = caret else {
                return;
            };
            let viewport = note.scroll.bounds();
            let delta = if caret.bottom() > viewport.bottom() {
                viewport.bottom() - caret.bottom() - px(8.)
            } else if caret.top() < viewport.top() {
                viewport.top() - caret.top() + px(8.)
            } else {
                return;
            };
            let mut offset = note.scroll.offset();
            offset.y = (offset.y + delta).clamp(-note.scroll.max_offset().y, px(0.));
            note.scroll.set_offset(offset);
            cx.notify();
        });
    }
}
