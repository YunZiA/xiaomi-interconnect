//! 文本整形、软折行及光标绘制。

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use gpui::{App, AvailableSpace, Bounds, ElementId, ElementInputHandler, Entity, GlobalElementId, Hsla, InspectorElementId, LayoutId, PaintQuad, Pixels, SharedString, Style, TextRun, UnderlineStyle, Window, fill, point, prelude::*, px, relative, size};
use unicode_segmentation::UnicodeSegmentation;
use super::{TextInput, VisualLine};

/// 将单段不含 `\n` 的文本排版，并在指定宽度下按字素边界折行为一条或多条 `VisualLine`。
fn shape_and_wrap_logical_line(
    line_str: &str,
    doc_offset: usize,
    base_font: gpui::Font,
    text_color: Hsla,
    marked_range: Option<&Range<usize>>,
    font_size: Pixels,
    wrap_width: Option<Pixels>,
    window: &mut Window,
) -> Vec<VisualLine> {
    let line_len = line_str.len();
    let base_run = TextRun {
        len: line_len,
        font: base_font,
        color: text_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };

    let runs: Vec<TextRun> = if line_len == 0 {
        vec![base_run]
    } else if let Some(marked) = marked_range {
        let line_end = doc_offset + line_len;
        if marked.end > doc_offset && marked.start < line_end {
            let m_start = marked.start.saturating_sub(doc_offset).min(line_len);
            let m_end = marked.end.saturating_sub(doc_offset).min(line_len);
            vec![
                TextRun {
                    len: m_start,
                    ..base_run.clone()
                },
                TextRun {
                    len: m_end.saturating_sub(m_start),
                    underline: Some(UnderlineStyle {
                        color: Some(base_run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..base_run.clone()
                },
                TextRun {
                    len: line_len.saturating_sub(m_end),
                    ..base_run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect()
        } else {
            vec![base_run]
        }
    } else {
        vec![base_run]
    };

    let shaped = window.text_system().shape_line(
        SharedString::from(line_str.to_owned()),
        font_size,
        &runs,
        None,
    );

    let Some(max_w) = wrap_width.filter(|w| *w > px(24.0)) else {
        return vec![VisualLine {
            shaped,
            doc_range: doc_offset..(doc_offset + line_len),
            is_logical_end: true,
        }];
    };

    if line_len == 0 || shaped.width <= max_w {
        return vec![VisualLine {
            shaped,
            doc_range: doc_offset..(doc_offset + line_len),
            is_logical_end: true,
        }];
    }

    let mut out = Vec::new();
    let mut remaining = shaped;
    let mut cur_offset = doc_offset;
    while !remaining.text.is_empty() && remaining.width > max_w {
        let raw_idx = remaining.closest_index_for_x(max_w).min(remaining.text.len());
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
            shaped: prefix,
            doc_range: cur_offset..(cur_offset + split_idx),
            is_logical_end: false,
        });
        cur_offset += split_idx;
        remaining = suffix;
    }

    let rem_len = remaining.text.len();
    out.push(VisualLine {
        shaped: remaining,
        doc_range: cur_offset..(cur_offset + rem_len),
        is_logical_end: true,
    });
    out
}

fn shape_document_lines(
    text: &str,
    base_font: gpui::Font,
    text_color: Hsla,
    marked_range: Option<&Range<usize>>,
    font_size: Pixels,
    wrap_width: Option<Pixels>,
    window: &mut Window,
) -> Vec<VisualLine> {
    let mut lines = Vec::new();
    let mut doc_offset = 0usize;
    for logical in text.split('\n') {
        let wrapped = shape_and_wrap_logical_line(
            logical,
            doc_offset,
            base_font.clone(),
            text_color,
            marked_range,
            font_size,
            wrap_width,
            window,
        );
        lines.extend(wrapped);
        doc_offset += logical.len() + 1;
    }
    if lines.is_empty() {
        lines.extend(shape_and_wrap_logical_line(
            "",
            0,
            base_font,
            text_color,
            None,
            font_size,
            None,
            window,
        ));
    }
    lines
}

pub(super) struct TextElement {
    pub(super) input: Entity<TextInput>,
    pub(super) placeholder_color: Hsla,
    pub(super) selection_color: Hsla,
    pub(super) cursor_color: Hsla,
}

pub(super) struct PrepaintState {
    paint_lines: Vec<VisualLine>,
    hit_lines: Vec<VisualLine>,
    line_height: Pixels,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

#[derive(PartialEq)]
struct ShapeRequest {
    text: SharedString,
    font: gpui::Font,
    color: Hsla,
    marked_range: Option<Range<usize>>,
    font_size: Pixels,
    wrap_width: Option<Pixels>,
}

impl ShapeRequest {
    fn shape(&self, window: &mut Window) -> Vec<VisualLine> {
        shape_document_lines(
            self.text.as_ref(),
            self.font.clone(),
            self.color,
            self.marked_range.as_ref(),
            self.font_size,
            self.wrap_width,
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
                let content = input.display_text();
                let text_style = window.text_style();
                let font_size = text_style.font_size.to_pixels(window.rem_size());
                let line_h = window.line_height();
                let (text, color, marked_range) = if content.is_empty() {
                    (input.placeholder.clone(), placeholder_col, None)
                } else {
                    (content, text_style.color, input.marked_range.clone())
                };
                let request = ShapeRequest {
                    text,
                    font: text_style.font(),
                    color,
                    marked_range,
                    font_size,
                    wrap_width: wrap_w,
                };
                let mut cache = measured_lines.borrow_mut();
                if cache.as_ref().is_none_or(|(previous, _)| previous != &request) {
                    let visual = request.shape(window);
                    *cache = Some((request, visual));
                }
                let visual = &cache.as_ref().expect("测量结果已经填充").1;
                let line_count = visual.len().max(1) as f32;
                let width = wrap_w.unwrap_or_else(|| {
                    visual
                        .iter()
                        .map(|vl| vl.shaped.width)
                        .fold(px(0.0), |a, b| if b > a { b } else { a })
                });
                size(width, line_h * line_count)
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
        let content = input.display_text();
        let multiline = input.multiline;
        let read_only = input.read_only;
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let wrap_w = multiline.then_some(bounds.size.width);

        let empty = content.is_empty();
        let request = ShapeRequest {
            text: if empty { input.placeholder.clone() } else { content },
            font: style.font(),
            color: if empty { self.placeholder_color } else { style.color },
            marked_range: if empty { None } else { input.marked_range.clone() },
            font_size,
            wrap_width: wrap_w,
        };
        let measured = request_layout.lines.borrow_mut().take();
        let paint_lines = match measured {
            Some((previous, lines)) if previous == request => lines,
            _ => request.shape(window),
        };

        let hit_lines = if empty {
            let empty_hit = shape_document_lines(
                "",
                style.font(),
                style.color,
                None,
                font_size,
                None,
                window,
            );
            empty_hit
        } else {
            paint_lines.clone()
        };

        let mapped_cursor = input.map_raw_to_display_offset(cursor);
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
                        ok.then(|| (idx, (mapped_cursor - vl.doc_range.start).min(vl.shaped.text.len())))
                    })
                    .unwrap_or_else(|| {
                        let last = hit_lines.len().saturating_sub(1);
                        (last, hit_lines.get(last).map(|v| v.shaped.text.len()).unwrap_or(0))
                    });
                if let Some(vl) = hit_lines.get(c_line) {
                    let cursor_x = vl.shaped.x_for_index(c_local);
                    let y_top = bounds.top() + line_height * (c_line as f32);
                    cursor_quad = Some(fill(
                        Bounds::new(
                            point(bounds.left() + cursor_x, y_top),
                            size(px(1.5), line_height),
                        ),
                        self.cursor_color,
                    ));
                }
            }
        } else {
            for (idx, vl) in hit_lines.iter().enumerate() {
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
                    let x1 = bounds.left() + vl.shaped.x_for_index(l_start);
                    let mut x2 = bounds.left() + vl.shaped.x_for_index(l_end);
                    if mapped_end > vl.doc_range.end && vl.is_logical_end {
                        x2 = (x2 + px(6.0)).min(bounds.right());
                    }
                    if x2 > x1 {
                        let y_top = bounds.top() + line_height * (idx as f32);
                        selections.push(fill(
                            Bounds::from_corners(
                                point(x1, y_top),
                                point(x2, y_top + line_height),
                            ),
                            self.selection_color,
                        ));
                    }
                }
            }
        }

        PrepaintState {
            paint_lines,
            hit_lines,
            line_height,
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
        for quad in prepaint.selections.drain(..) {
            window.paint_quad(quad);
        }
        let line_height = prepaint.line_height;
        for (idx, vl) in prepaint.paint_lines.drain(..).enumerate() {
            let origin = point(bounds.origin.x, bounds.origin.y + line_height * (idx as f32));
            let _ = vl
                .shaped
                .paint(origin, line_height, gpui::TextAlign::Left, None, window, cx);
        }

        // 仅焦点仍属于输入框时绘制插入光标，失焦后立即隐藏。
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let hit_lines = std::mem::take(&mut prepaint.hit_lines);
        self.input.update(cx, |input, _cx| {
            input.last_visual_lines = hit_lines;
            input.last_line_height = line_height;
            input.last_bounds = Some(bounds);
        });
    }
}
