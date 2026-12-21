//! 自绘文本编辑与可选中只读文本组件（支持单行、自动折行多行与只读选择复制模式）。

use std::collections::VecDeque;
use std::ops::Range;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, Hsla, InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px,
    relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::gpui_app::theme::{ThemePalette, current_theme_mode};

actions!(
    gpui_text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        Submit,
        Undo,
    ]
);

pub fn bind_text_input_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("up", Up, Some("TextInput")),
        KeyBinding::new("down", Down, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        KeyBinding::new("shift-up", SelectUp, Some("TextInput")),
        KeyBinding::new("shift-down", SelectDown, Some("TextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("TextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("TextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("TextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("TextInput")),
        KeyBinding::new("ctrl-z", Undo, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("enter", Submit, Some("TextInput")),
    ]);
}

#[derive(Clone, Debug)]
pub enum TextInputEvent {
    Changed(String),
    Submitted(String),
}

const MAX_UNDO_HISTORY: usize = 128;

/// 保存一条可逆编辑；`replaced_range` 指向当前文本中撤销时要替换的字节范围。
struct UndoEntry {
    replaced_range: Range<usize>,
    previous_text: String,
    previous_selection: Range<usize>,
    selection_reversed: bool,
}

impl UndoEntry {
    fn restore(self, content: &str) -> (String, Range<usize>, bool) {
        let mut restored = String::with_capacity(
            content.len() - self.replaced_range.len() + self.previous_text.len(),
        );
        restored.push_str(&content[..self.replaced_range.start]);
        restored.push_str(&self.previous_text);
        restored.push_str(&content[self.replaced_range.end..]);
        (restored, self.previous_selection, self.selection_reversed)
    }
}

/// 折行后的一条视觉行，记录排版字形与对应文档字节区间 `[start, end)`（不含 `\n`）。
#[derive(Clone)]
struct VisualLine {
    shaped: ShapedLine,
    doc_range: Range<usize>,
    /// 是否为所属逻辑行的最后一段（软折行中间段为 `false`，逻辑行末尾段为 `true`）。
    is_logical_end: bool,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    obscure: bool,
    multiline: bool,
    read_only: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_visual_lines: Vec<VisualLine>,
    last_line_height: Pixels,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    undo_stack: VecDeque<UndoEntry>,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        obscure: bool,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.into(),
            obscure,
            multiline: false,
            read_only: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_visual_lines: Vec::new(),
            last_line_height: px(20.0),
            last_bounds: None,
            is_selecting: false,
            undo_stack: VecDeque::new(),
        }
    }

    /// 开启多行编辑与按宽度软折行模式（`Enter` 插入换行符，高度随视觉行数自适应）。
    pub fn with_multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        if multiline {
            self.obscure = false;
        }
        self
    }

    /// 开启只读模式：禁止任何文本修改，但保留鼠标拖选、`Ctrl+A` 全选与 `Ctrl+C` 复制能力。
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// 动态切换输入框只读保护状态。
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.read_only != read_only {
            self.read_only = read_only;
            cx.notify();
        }
    }

    pub fn is_obscured(&self) -> bool {
        self.obscure
    }

    pub fn toggle_obscure(&mut self, cx: &mut Context<Self>) {
        if !self.multiline {
            self.obscure = !self.obscure;
            cx.notify();
        }
    }

    /// 将当前输入框注册为所属 `FocusScope` 内的 Tab 焦点停靠点。
    ///
    /// GPUI 默认 `tab_stop == false`，必须同时设置 `tab_stop(true)` 与 `tab_index(index)`。
    pub fn with_tab_index(mut self, index: isize) -> Self {
        self.focus_handle = self.focus_handle.clone().tab_stop(true).tab_index(index);
        self
    }

    pub fn text(&self) -> String {
        self.content.to_string()
    }

    /// 以程序方式静默更新输入框文本并重置光标，不派发 `TextInputEvent::Changed`。
    ///
    /// 供表单/编辑器在加载或回写服务端数据时使用，避免 GPUI 延迟 effect 在宿主方法返回后误触发脏标记。
    pub fn set_text_silent(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.undo_stack.clear();
        let incoming: SharedString = text.into();
        let normalized: SharedString = if self.multiline {
            if incoming.contains('\r') {
                incoming.replace("\r\n", "\n").replace('\r', "\n").into()
            } else {
                incoming
            }
        } else if incoming.contains('\n') || incoming.contains('\r') {
            incoming
                .replace("\r\n", " ")
                .replace(['\n', '\r'], " ")
                .into()
        } else {
            incoming
        };
        self.content = normalized;
        let len = if self.read_only {
            0
        } else {
            self.content.len()
        };
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        cx.notify();
    }

    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.set_text_silent(text, cx);
        cx.emit(TextInputEvent::Changed(self.content.to_string()));
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_text("", cx);
    }

    fn display_text(&self) -> SharedString {
        if self.obscure && !self.content.is_empty() {
            let count = self.content.graphemes(true).count();
            "•".repeat(count).into()
        } else {
            self.content.clone()
        }
    }

    fn map_raw_to_display_offset(&self, raw_offset: usize) -> usize {
        if self.obscure && !self.content.is_empty() {
            let graphemes = self.content[..raw_offset.min(self.content.len())]
                .graphemes(true)
                .count();
            graphemes * "•".len()
        } else {
            raw_offset.min(self.content.len())
        }
    }

    fn map_display_to_raw_offset(&self, display_offset: usize) -> usize {
        if self.obscure && !self.content.is_empty() {
            let grapheme_idx = display_offset / "•".len();
            self.content
                .grapheme_indices(true)
                .nth(grapheme_idx)
                .map(|(i, _)| i)
                .unwrap_or(self.content.len())
        } else {
            display_offset.min(self.content.len())
        }
    }

    /// 查找文档字节偏移所属的视觉行下标及行内相对字节偏移。
    fn visual_line_for_display_offset(&self, display_offset: usize) -> Option<(usize, usize)> {
        if self.last_visual_lines.is_empty() {
            return None;
        }
        for (idx, vl) in self.last_visual_lines.iter().enumerate() {
            let in_line = display_offset >= vl.doc_range.start
                && (display_offset < vl.doc_range.end
                    || (vl.is_logical_end && display_offset == vl.doc_range.end));
            if in_line {
                return Some((
                    idx,
                    (display_offset - vl.doc_range.start).min(vl.shaped.text.len()),
                ));
            }
        }
        let last_idx = self.last_visual_lines.len() - 1;
        let last_len = self.last_visual_lines[last_idx].shaped.text.len();
        Some((last_idx, last_len))
    }

    fn vertical_target_offset(&self, delta_lines: isize) -> Option<usize> {
        if !self.multiline || self.last_visual_lines.is_empty() {
            return None;
        }
        let cur_disp = self.map_raw_to_display_offset(self.cursor_offset());
        let (line_idx, local_off) = self.visual_line_for_display_offset(cur_disp)?;
        let cur_x = self.last_visual_lines[line_idx]
            .shaped
            .x_for_index(local_off);
        if delta_lines < 0 {
            if line_idx == 0 {
                return Some(0);
            }
            let target_idx = line_idx.saturating_sub((-delta_lines) as usize);
            let vl = &self.last_visual_lines[target_idx];
            let target_local = vl.shaped.closest_index_for_x(cur_x);
            Some(self.map_display_to_raw_offset(vl.doc_range.start + target_local))
        } else {
            let step = delta_lines as usize;
            if line_idx + step >= self.last_visual_lines.len() {
                return Some(self.content.len());
            }
            let target_idx = line_idx + step;
            let vl = &self.last_visual_lines[target_idx];
            let target_local = vl.shaped.closest_index_for_x(cur_x);
            Some(self.map_display_to_raw_offset(vl.doc_range.start + target_local))
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.vertical_target_offset(-1) {
            self.move_to(target, cx);
        } else {
            cx.propagate();
        }
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.vertical_target_offset(1) {
            self.move_to(target, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.vertical_target_offset(-1) {
            self.select_to(target, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.vertical_target_offset(1) {
            self.select_to(target, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            let cur = self.cursor_offset().min(self.content.len());
            let line_start = self.content[..cur]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(0);
            self.move_to(line_start, cx);
        } else {
            self.move_to(0, cx);
        }
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            let cur = self.cursor_offset().min(self.content.len());
            let line_end = self.content[cur..]
                .find('\n')
                .map(|i| cur + i)
                .unwrap_or(self.content.len());
            self.move_to(line_end, cx);
        } else {
            self.move_to(self.content.len(), cx);
        }
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            if !self.read_only {
                self.replace_text_in_range(None, "\n", window, cx);
            }
        } else {
            cx.emit(TextInputEvent::Submitted(self.content.to_string()));
        }
    }

    fn record_undo(
        &mut self,
        replaced_range: Range<usize>,
        inserted_len: usize,
        update_marked_edit: bool,
    ) {
        let current_range = replaced_range.start..replaced_range.start + inserted_len;
        if update_marked_edit {
            if let Some(last) = self.undo_stack.back_mut() {
                last.replaced_range = current_range;
                return;
            }
        }
        if self.undo_stack.len() == MAX_UNDO_HISTORY {
            let _ = self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(UndoEntry {
            replaced_range: current_range,
            previous_text: self.content[replaced_range].to_owned(),
            previous_selection: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        });
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(entry) = self.undo_stack.pop_back() else {
            return;
        };
        let (content, selection, selection_reversed) = entry.restore(&self.content);
        self.content = content.into();
        self.selected_range = selection;
        self.selection_reversed = selection_reversed;
        self.marked_range = None;
        self.is_selecting = false;
        cx.emit(TextInputEvent::Changed(self.content.to_string()));
        cx.notify();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let sanitized = if self.multiline {
                text.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                text.replace("\r\n", " ").replace(['\n', '\r'], " ")
            };
            self.replace_text_in_range(None, &sanitized, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() && !self.obscure {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if !self.selected_range.is_empty() && !self.obscure {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let clamped = offset.min(self.content.len());
        self.selected_range = clamped..clamped;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() || self.last_visual_lines.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        let line_h = f32::from(self.last_line_height).max(1.0);
        let rel_y = (f32::from(position.y) - f32::from(bounds.top())).max(0.0);
        let line_idx = ((rel_y / line_h).floor() as usize)
            .min(self.last_visual_lines.len().saturating_sub(1));
        let vl = &self.last_visual_lines[line_idx];
        let local_idx = vl.shaped.closest_index_for_x(position.x - bounds.left());
        self.map_display_to_raw_offset(vl.doc_range.start + local_idx)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = offset.min(self.content.len());
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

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

struct TextElement {
    input: Entity<TextInput>,
    placeholder_color: Hsla,
    selection_color: Hsla,
    cursor_color: Hsla,
}

struct PrepaintState {
    paint_lines: Vec<VisualLine>,
    hit_lines: Vec<VisualLine>,
    line_height: Pixels,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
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
            return (window.request_layout(style, [], cx), ());
        }

        let input_entity = self.input.clone();
        let placeholder_col = self.placeholder_color;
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
                let (measure_str, col) = if content.is_empty() {
                    (input.placeholder.as_ref(), placeholder_col)
                } else {
                    (content.as_ref(), text_style.color)
                };
                let visual = shape_document_lines(
                    measure_str,
                    text_style.font(),
                    col,
                    None,
                    font_size,
                    wrap_w,
                    window,
                );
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
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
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

        let (paint_lines, hit_lines) = if content.is_empty() {
            let placeholder_lines = shape_document_lines(
                input.placeholder.as_ref(),
                style.font(),
                self.placeholder_color,
                None,
                font_size,
                wrap_w,
                window,
            );
            let empty_hit = shape_document_lines(
                "",
                style.font(),
                style.color,
                None,
                font_size,
                None,
                window,
            );
            (placeholder_lines, empty_hit)
        } else {
            let shaped_doc = shape_document_lines(
                content.as_ref(),
                style.font(),
                style.color,
                input.marked_range.as_ref(),
                font_size,
                wrap_w,
                window,
            );
            (shaped_doc.clone(), shaped_doc)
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

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());
        div()
            .flex()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::undo))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            // 点击输入框以外的任意位置（面板空白、按钮、其他控件）立即失焦，
            // 插入光标随之停止绘制；面板内阻止冒泡也不会挡住这里。
            .on_mouse_down_out(cx.listener(|input, _, window, cx| {
                if input.focus_handle.is_focused(window) {
                    window.blur(cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .child(TextElement {
                input: cx.entity(),
                placeholder_color: palette.text_muted,
                selection_color: palette.accent_bg,
                cursor_color: palette.accent,
            })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod undo_tests {
    use super::UndoEntry;

    #[test]
    fn undo_restores_replaced_unicode_text_and_selection() {
        let entry = UndoEntry {
            replaced_range: 1..3,
            previous_text: "电脑".to_owned(),
            previous_selection: 1..7,
            selection_reversed: false,
        };

        let (text, selection, reversed) = entry.restore("APCB");
        assert_eq!(text, "A电脑B");
        assert_eq!(selection, 1..7);
        assert!(!reversed);
    }

    #[test]
    fn undo_removes_inserted_text() {
        let entry = UndoEntry {
            replaced_range: 1..4,
            previous_text: String::new(),
            previous_selection: 1..1,
            selection_reversed: false,
        };

        let (text, selection, _) = entry.restore("AabcB");
        assert_eq!(text, "AB");
        assert_eq!(selection, 1..1);
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::{TextInput, bind_text_input_keys};
    use gpui::{
        AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, MouseButton,
        ParentElement, Render, Styled, TestAppContext, Window, div, point, px,
    };

    struct TextInputTestView {
        focus_handle: FocusHandle,
        input: Entity<TextInput>,
        second_input: Entity<TextInput>,
    }

    impl Render for TextInputTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .size_full()
                .track_focus(&self.focus_handle)
                .child(
                    // 模拟控制中心面板：面板自身吞掉鼠标按下的冒泡，窗口根节点因此收不到
                    // 焦点转移，只有输入框自己的「外部按下」逻辑才能让它失焦。
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(self.input.clone())
                        .child(self.second_input.clone())
                        .child(div().w_full().h(px(100.0))),
                )
        }
    }

    #[gpui::test]
    fn click_outside_blurs_input_and_keeps_undo(cx: &mut TestAppContext) {
        cx.update(|cx| bind_text_input_keys(cx));
        let (view, cx) = cx.add_window_view(|_, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(cx, "", false);
                input.set_text("电脑名称", cx);
                input
            });
            let second_input = cx.new(|cx| {
                let mut input = TextInput::new(cx, "", false);
                input.set_text("另一项", cx);
                input
            });
            TextInputTestView {
                focus_handle: cx.focus_handle(),
                input,
                second_input,
            }
        });
        let (root_focus, input_focus, second_focus) = cx.update(|_, app| {
            let view = view.read(app);
            (
                view.focus_handle.clone(),
                view.input.read(app).focus_handle.clone(),
                view.second_input.read(app).focus_handle.clone(),
            )
        });
        cx.update(|window, cx| {
            window.focus(&root_focus, cx);
            window.activate_window();
            assert!(!input_focus.is_focused(window));
        });

        // 点击输入框取焦，随后验证撤销仍然有效。
        cx.simulate_click(point(px(40.0), px(10.0)), Default::default());
        cx.update(|window, _| assert!(input_focus.is_focused(window)));
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_keystrokes("x");
        view.update(cx, |view, cx| assert_eq!(view.input.read(cx).text(), "x"));
        cx.simulate_keystrokes("ctrl-z");
        view.update(cx, |view, cx| {
            assert_eq!(view.input.read(cx).text(), "电脑名称")
        });

        // 面板内空白处按下：焦点必须离开输入框，插入光标随之停止绘制。
        cx.simulate_click(point(px(40.0), px(60.0)), Default::default());
        cx.update(|window, _| assert!(!input_focus.is_focused(window)));
        cx.simulate_input("x");
        view.update(cx, |view, cx| {
            assert_eq!(view.input.read(cx).text(), "电脑名称")
        });

        // 点击另一个输入框仍应正常把焦点转移过去。
        cx.simulate_click(point(px(40.0), px(35.0)), Default::default());
        cx.update(|window, _| assert!(second_focus.is_focused(window)));
    }

    #[gpui::test]
    fn multiline_enter_and_readonly_guard_work(cx: &mut TestAppContext) {
        cx.update(|cx| bind_text_input_keys(cx));
        let (view, cx) = cx.add_window_view(|_, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(cx, "正文", false).with_multiline(true);
                input.set_text("第一行", cx);
                input
            });
            let second_input = cx.new(|cx| {
                let mut input = TextInput::new(cx, "", false)
                    .with_multiline(true)
                    .with_read_only(true);
                input.set_text("只读第一行\n只读第二行", cx);
                input
            });
            TextInputTestView {
                focus_handle: cx.focus_handle(),
                input,
                second_input,
            }
        });
        let (multi_focus, readonly_focus) = cx.update(|_, app| {
            let v = view.read(app);
            (
                v.input.read(app).focus_handle.clone(),
                v.second_input.read(app).focus_handle.clone(),
            )
        });
        cx.update(|window, cx| {
            window.focus(&multi_focus, cx);
            window.activate_window();
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_input("第二行");
        view.update(cx, |v, cx| {
            assert_eq!(v.input.read(cx).text(), "第一行\n第二行");
        });

        cx.update(|window, cx| window.focus(&readonly_focus, cx));
        cx.simulate_keystrokes("ctrl-a backspace");
        cx.simulate_input("篡改");
        view.update(cx, |v, cx| {
            assert_eq!(v.second_input.read(cx).text(), "只读第一行\n只读第二行");
        });
    }

    #[gpui::test]
    fn set_text_silent_does_not_emit_changed_after_effect_flush(cx: &mut TestAppContext) {
        use super::TextInputEvent;

        struct SilentHostView {
            input: Entity<TextInput>,
            changed_count: usize,
        }

        impl Render for SilentHostView {
            fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
                div().child(self.input.clone())
            }
        }

        let (view, cx) = cx.add_window_view(|_, cx| {
            let input = cx.new(|cx| TextInput::new(cx, "标题", false));
            cx.subscribe(&input, |this: &mut SilentHostView, _, event: &TextInputEvent, _| {
                if let TextInputEvent::Changed(_) = event {
                    this.changed_count += 1;
                }
            })
            .detach();
            SilentHostView {
                input,
                changed_count: 0,
            }
        });

        view.update(cx, |v, cx| {
            v.input.update(cx, |i, cx| i.set_text_silent("示例标题", cx));
        });
        cx.run_until_parked();
        view.read_with(cx, |v, cx| {
            assert_eq!(v.changed_count, 0);
            assert_eq!(v.input.read(cx).text(), "示例标题");
        });

        view.update(cx, |v, cx| {
            v.input.update(cx, |i, cx| i.set_text("修改标题", cx));
        });
        cx.run_until_parked();
        view.read_with(cx, |v, cx| {
            assert_eq!(v.changed_count, 1);
            assert_eq!(v.input.read(cx).text(), "修改标题");
        });
    }
}
