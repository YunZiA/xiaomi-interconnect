//! 平台输入法、UTF-16 范围与预编辑文本处理。

use std::ops::Range;
use gpui::{Bounds, Context, EntityInputHandler, Pixels, UTF16Selection, Window, point};
use super::{TextInput, TextInputEvent};

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let filtered: String;
        let insert_text = if !self.multiline && (new_text.contains('\n') || new_text.contains('\r')) {
            filtered = new_text.replace("\r\n", " ").replace(['\n', '\r'], " ");
            filtered.as_str()
        } else {
            new_text
        };

        let update_marked_edit = self.marked_range.is_some();
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.record_undo(range.clone(), insert_text.len(), update_marked_edit);
        self.content = (self.content[0..range.start].to_owned()
            + insert_text
            + &self.content[range.end..])
            .into();
        self.selected_range = range.start + insert_text.len()..range.start + insert_text.len();
        self.marked_range.take();
        cx.emit(TextInputEvent::Changed(self.content.to_string()));
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let clean_holder: String;
        let clean_text = if !self.multiline && (new_text.contains('\n') || new_text.contains('\r'))
        {
            clean_holder = new_text.replace("\r\n", " ").replace(['\n', '\r'], " ");
            clean_holder.as_str()
        } else {
            new_text
        };

        let update_marked_edit = self.marked_range.is_some();
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.record_undo(range.clone(), clean_text.len(), update_marked_edit);
        self.content =
            (self.content[0..range.start].to_owned() + clean_text + &self.content[range.end..])
                .into();
        if !clean_text.is_empty() {
            self.marked_range = Some(range.start..range.start + clean_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .map(|new_range| new_range.start + range.start..new_range.end + range.end)
            .unwrap_or_else(|| range.start + clean_text.len()..range.start + clean_text.len());

        cx.emit(TextInputEvent::Changed(self.content.to_string()));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.last_visual_lines.is_empty() {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        let disp_start = self.map_raw_to_display_offset(range.start);
        let disp_end = self.map_raw_to_display_offset(range.end);
        let (start_line, start_local) = self.visual_line_for_display_offset(disp_start)?;
        let (end_line, end_local) = self.visual_line_for_display_offset(disp_end)?;
        let line_h = self.last_line_height;
        let y_top = bounds.top() + line_h * (start_line as f32);
        let y_bottom = bounds.top() + line_h * ((end_line + 1) as f32);
        let x_left = bounds.left() + self.last_visual_lines[start_line].shaped.x_for_index(start_local);
        let x_right = if start_line == end_line {
            bounds.left() + self.last_visual_lines[end_line].shaped.x_for_index(end_local)
        } else {
            bounds.right()
        };
        Some(Bounds::from_corners(
            point(x_left, y_top),
            point(x_right, y_bottom),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let _ = self.last_bounds?.localize(&point)?;
        let raw_idx = self.index_for_mouse_position(point);
        Some(self.offset_to_utf16(raw_idx))
    }
}
