//! 自绘文本编辑与可选中只读文本组件（支持单行、自动折行多行与只读选择复制模式）。

use std::collections::VecDeque;
use std::ops::Range;

use gpui::{
    actions, div, prelude::*, px, App, Bounds, ClipboardItem, Context, CursorStyle,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, KeyBinding, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine, SharedString, Window,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::gpui_app::theme::{current_theme_mode, ThemePalette};

mod ime;
mod layout;
mod paragraph;
mod rich;
use layout::TextElement;
pub(crate) use rich::NoteDraft;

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
        ToggleBold,
        ToggleItalic,
        ToggleUnderline,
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
        crate::gpui_app::platform_key_binding("secondary-a", SelectAll, Some("TextInput"), cx),
        crate::gpui_app::platform_key_binding("secondary-v", Paste, Some("TextInput"), cx),
        crate::gpui_app::platform_key_binding("secondary-c", Copy, Some("TextInput"), cx),
        crate::gpui_app::platform_key_binding("secondary-x", Cut, Some("TextInput"), cx),
        crate::gpui_app::platform_key_binding("secondary-z", Undo, Some("TextInput"), cx),
        crate::gpui_app::platform_key_binding("secondary-b", ToggleBold, Some("NoteBody"), cx),
        crate::gpui_app::platform_key_binding("secondary-i", ToggleItalic, Some("NoteBody"), cx),
        crate::gpui_app::platform_key_binding("secondary-u", ToggleUnderline, Some("NoteBody"), cx),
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
    rich: Option<rich::RichState>,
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
    origin: Point<Pixels>,
    height: Pixels,
    decoration: Option<paragraph::Decoration>,
    shaped: ShapedLine,
    doc_range: Range<usize>,
    /// 是否为所属逻辑行的最后一段（软折行中间段为 `false`，逻辑行末尾段为 `true`）。
    is_logical_end: bool,
}

/// 输入框占位文案来源：支持静态字符串与随语言实时派生的函数指针。
enum PlaceholderSource {
    Static(SharedString),
    Dynamic(fn() -> &'static str),
}

impl PlaceholderSource {
    fn resolve(&self) -> SharedString {
        match self {
            Self::Static(text) => text.clone(),
            Self::Dynamic(resolver) => SharedString::from(resolver()),
        }
    }
}

pub struct TextInput {
    note: Option<Box<rich::Note>>,
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: PlaceholderSource,
    obscure: bool,
    multiline: bool,
    horizontal_scroll: bool,
    read_only: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_visual_lines: Vec<VisualLine>,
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
        Self::from_placeholder_source(cx, PlaceholderSource::Static(placeholder.into()), obscure)
    }

    /// 创建随当前界面语言实时更新占位文案的输入框（切换语言时不丢失焦点与草稿）。
    pub fn new_localized(
        cx: &mut Context<Self>,
        placeholder: fn() -> &'static str,
        obscure: bool,
    ) -> Self {
        Self::from_placeholder_source(cx, PlaceholderSource::Dynamic(placeholder), obscure)
    }

    fn from_placeholder_source(
        cx: &mut Context<Self>,
        placeholder: PlaceholderSource,
        obscure: bool,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            note: None,
            content: "".into(),
            placeholder,
            obscure,
            multiline: false,
            horizontal_scroll: false,
            read_only: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_visual_lines: Vec::new(),
            last_bounds: None,
            is_selecting: false,
            undo_stack: VecDeque::new(),
        }
    }

    /// 读取当前生效的占位文案（动态源按当前语言即时求值）。
    pub fn placeholder_text(&self) -> SharedString {
        self.placeholder.resolve()
    }

    /// 开启多行编辑与按宽度软折行模式（`Enter` 插入换行符，高度随视觉行数自适应）。
    pub fn with_multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        if multiline {
            self.obscure = false;
        }
        self
    }

    /// 单行文字超出可用宽度时，让可视区域跟随光标或正在移动的选区端点。
    pub(crate) fn with_horizontal_scroll(mut self) -> Self {
        self.horizontal_scroll = true;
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

    /// 显式设置密码遮罩状态（多行输入框不支持遮罩，调用时忽略）。
    pub fn set_obscured(&mut self, obscured: bool, cx: &mut Context<Self>) {
        if !self.multiline && self.obscure != obscured {
            self.obscure = obscured;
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
        self.last_visual_lines.clear();
        self.last_bounds = None;
        self.is_selecting = false;
        self.note = None;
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
        let mut clamped = raw_offset.min(self.content.len());
        while clamped > 0 && !self.content.is_char_boundary(clamped) {
            clamped -= 1;
        }
        if self.obscure && !self.content.is_empty() {
            let total = self.content.graphemes(true).count();
            let graphemes = self.content[..clamped].graphemes(true).count().min(total);
            graphemes * "•".len()
        } else {
            clamped
        }
    }

    /// 将原始字节坐标下的输入法预编辑范围投影到显示文本坐标。
    ///
    /// 密码遮罩模式下显示文本由 3 字节 `"•"` 组成；直接传递原始字节范围会导致 `TextRun`
    /// 切在多字节字符内部或越界，进而触发 Windows DirectWrite 切片 panic。
    fn display_marked_range(&self) -> Option<Range<usize>> {
        let range = self.marked_range.as_ref()?;
        let start = self.map_raw_to_display_offset(range.start);
        let end = self.map_raw_to_display_offset(range.end);
        (start < end).then_some(start..end)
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
        let cur_x = self.last_visual_lines[line_idx].origin.x
            + self.last_visual_lines[line_idx]
                .shaped
                .x_for_index(local_off);
        if delta_lines < 0 {
            if line_idx == 0 {
                return Some(0);
            }
            let target_idx = line_idx.saturating_sub((-delta_lines) as usize);
            let vl = &self.last_visual_lines[target_idx];
            let target_local = vl.shaped.closest_index_for_x(cur_x - vl.origin.x);
            Some(self.map_display_to_raw_offset(vl.doc_range.start + target_local))
        } else {
            let step = delta_lines as usize;
            if line_idx + step >= self.last_visual_lines.len() {
                return Some(self.content.len());
            }
            let target_idx = line_idx + step;
            let vl = &self.last_visual_lines[target_idx];
            let target_local = vl.shaped.closest_index_for_x(cur_x - vl.origin.x);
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
            let line_start = self.content[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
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
        if self.exit_paragraph(false, cx) {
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
            if !self.read_only && !self.exit_paragraph(true, cx) {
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
        if let Some(n) = &mut self.note {
            n.reveal_cursor = true;
        }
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
            rich: self.note.as_ref().map(|n| n.state.clone()),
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
        let Some(mut entry) = self.undo_stack.pop_back() else {
            return;
        };
        if let (Some(note), Some(state)) = (&mut self.note, entry.rich.take()) {
            note.state = state;
            note.reveal_cursor = true;
        }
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
        if self.toggle_task_at(event.position, cx) {
            return;
        }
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
        if let Some(note) = &mut self.note {
            note.state.typing = None;
            note.reveal_cursor = true;
        }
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
        let rel_y = position.y - bounds.top();
        let line_idx = self
            .last_visual_lines
            .partition_point(|vl| vl.origin.y + vl.height <= rel_y)
            .min(self.last_visual_lines.len().saturating_sub(1));
        let vl = &self.last_visual_lines[line_idx];
        let local_idx = vl
            .shaped
            .closest_index_for_x(position.x - bounds.left() - vl.origin.x);
        self.map_display_to_raw_offset(vl.doc_range.start + local_idx)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if let Some(note) = &mut self.note {
            note.state.typing = None;
        }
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

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(current_theme_mode(), window.appearance());
        div()
            .flex()
            .key_context(if self.note.is_some() {
                "TextInput NoteBody"
            } else {
                "TextInput"
            })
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
            .on_action(cx.listener(|input, _: &ToggleBold, window, cx| {
                input.apply_format(crate::note_document::Format::Bold, window, cx)
            }))
            .on_action(cx.listener(|input, _: &ToggleItalic, window, cx| {
                input.apply_format(crate::note_document::Format::Italic, window, cx)
            }))
            .on_action(cx.listener(|input, _: &ToggleUnderline, window, cx| {
                input.apply_format(crate::note_document::Format::Underline, window, cx)
            }))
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
            .when(self.horizontal_scroll && !self.multiline, |field| {
                field.overflow_hidden()
            })
            .child(TextElement {
                input: cx.entity(),
                placeholder_color: palette.text_muted,
                selection_color: palette.accent_bg,
                cursor_color: palette.accent,
                note_colors: paragraph::NoteColors {
                    task_checked: palette.note_task_checked,
                    task_check_fg: palette.note_task_check_fg,
                    link: palette.note_link,
                },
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
            rich: None,
            replaced_range: 1..3,
            previous_text: "电脑".to_owned(),
            previous_selection: 1..7,
            selection_reversed: false,
        };

        let (text, selection, reversed) = entry.restore("APCB");
        assert_eq!(text, "A电脑B");
        assert_eq!(selection, 1..7);
        assert!(!reversed);

        let inserted = UndoEntry {
            rich: None,
            replaced_range: 1..4,
            previous_text: String::new(),
            previous_selection: 1..1,
            selection_reversed: false,
        };
        let (removed_text, removed_selection, _) = inserted.restore("AabcB");
        assert_eq!(removed_text, "AB");
        assert_eq!(removed_selection, 1..1);
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::{bind_text_input_keys, TextInput};
    use gpui::{
        div, point, px, AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
        MouseButton, ParentElement, Render, Styled, TestAppContext, Window,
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
    fn single_line_scroll_keeps_caret_and_hit_testing_together(cx: &mut TestAppContext) {
        cx.update(bind_text_input_keys);
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut input = TextInput::new(cx, "", false).with_horizontal_scroll();
            input.set_text("示例电脑".repeat(5), cx);
            input
        });
        cx.simulate_resize(gpui::size(px(96.), px(40.)));
        cx.update(|window, cx| {
            let focus = input.read(cx).focus_handle.clone();
            window.focus(&focus, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            let line = &input.last_visual_lines[0];
            let bounds = input.last_bounds.unwrap();
            assert!(line.origin.x < px(0.));
            let caret = line.origin.x + line.shaped.x_for_index(input.cursor_offset());
            assert!(caret > px(0.) && caret < bounds.size.width);
            let end = point(bounds.left() + caret, bounds.top() + line.height / 2.);
            assert_eq!(input.index_for_mouse_position(end), input.content.len());
        });
        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.last_visual_lines[0].origin.x, px(0.));
        });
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
        #[cfg(target_os = "macos")]
        cx.simulate_keystrokes("cmd-a");
        #[cfg(not(target_os = "macos"))]
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_keystrokes("x");
        view.update(cx, |view, cx| assert_eq!(view.input.read(cx).text(), "x"));
        #[cfg(target_os = "macos")]
        cx.simulate_keystrokes("cmd-z");
        #[cfg(not(target_os = "macos"))]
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
        #[cfg(target_os = "macos")]
        cx.simulate_keystrokes("cmd-a backspace");
        #[cfg(not(target_os = "macos"))]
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
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().child(self.input.clone())
            }
        }

        let (view, cx) = cx.add_window_view(|_, cx| {
            let input = cx.new(|cx| TextInput::new(cx, "标题", false));
            cx.subscribe(
                &input,
                |this: &mut SilentHostView, _, event: &TextInputEvent, _| {
                    if let TextInputEvent::Changed(_) = event {
                        this.changed_count += 1;
                    }
                },
            )
            .detach();
            SilentHostView {
                input,
                changed_count: 0,
            }
        });

        view.update(cx, |v, cx| {
            v.input
                .update(cx, |i, cx| i.set_text_silent("示例标题", cx));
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

    #[gpui::test]
    fn password_ime_marked_range_maps_to_display_char_boundaries(cx: &mut TestAppContext) {
        use super::paragraph;
        use crate::note_document::Paragraph;
        use gpui::{black, EntityInputHandler, Font};

        let assert_display_runs_valid =
            |input: &TextInput, expected_display: &str, expected_runs: &[(usize, bool)]| {
                let display = input.display_text();
                assert_eq!(display.as_ref(), expected_display);
                let runs = paragraph::runs(
                    0..display.len(),
                    None,
                    input.display_marked_range().as_ref(),
                    &Font::default(),
                    black(),
                    black(),
                    Paragraph::default(),
                );
                let mut offset = 0usize;
                let actual: Vec<(usize, bool)> = runs
                    .iter()
                    .map(|run| {
                        assert!(display.is_char_boundary(offset));
                        assert!(display.is_char_boundary(offset + run.len));
                        let _ = &display[offset..offset + run.len];
                        offset += run.len;
                        (run.len, run.underline.is_some())
                    })
                    .collect();
                assert_eq!(offset, display.len());
                assert_eq!(actual, expected_runs);
            };

        // 反例校验：若未做坐标映射而把原始 0..1 直接传入 3 字节 `"•"`，首段 run 会落在字符内部。
        let raw_bad_runs = paragraph::runs(
            0.."•".len(),
            None,
            Some(&(0..1)),
            &Font::default(),
            black(),
            black(),
            Paragraph::default(),
        );
        assert_eq!(raw_bad_runs[0].len, 1);
        assert!(!"•".is_char_boundary(raw_bad_runs[0].len));

        let (input, cx) = cx.add_window_view(|_, cx| TextInput::new(cx, "密码", true));
        cx.update(|window, cx| {
            let focus = input.read(cx).focus_handle.clone();
            window.focus(&focus, cx);
        });
        cx.run_until_parked();

        // 1. 空密码框内通过输入法输入单字节 ASCII 预编辑 `"a"`（Windows 闪退精确复现场景）。
        input.update_in(cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "a", None, window, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.marked_range, Some(0..1));
            assert_eq!(input.display_marked_range(), Some(0..3));
            assert_eq!(input.last_visual_lines[0].shaped.text.as_ref(), "•");
            assert_display_runs_valid(input, "•", &[(3, true)]);
        });

        // 2. 提交 `"12"` 后继续追加预编辑 `"ni"`。
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "12", window, cx);
            input.replace_and_mark_text_in_range(None, "ni", None, window, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content.as_ref(), "12ni");
            assert_eq!(input.marked_range, Some(2..4));
            assert_eq!(input.display_marked_range(), Some(6..12));
            assert_eq!(input.last_visual_lines[0].shaped.text.as_ref(), "••••");
            assert_display_runs_valid(input, "••••", &[(6, false), (6, true)]);
        });

        // 3. 已有 `"1234"` 时在偏移 2 处插入 4 字节 emoji 预编辑 `"😀"`。
        input.update_in(cx, |input, window, cx| {
            input.set_text_silent("1234", cx);
            input.move_to(2, cx);
            input.replace_and_mark_text_in_range(None, "😀", None, window, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content.as_ref(), "12😀34");
            assert_eq!(input.marked_range, Some(2..6));
            assert_eq!(input.display_marked_range(), Some(6..9));
            assert_eq!(input.last_visual_lines[0].shaped.text.as_ref(), "•••••");
            assert_display_runs_valid(input, "•••••", &[(6, false), (3, true), (6, false)]);
        });

        // 4. 取消预编辑标记后恢复单段无下划线显示。
        input.update_in(cx, |input, window, cx| {
            input.unmark_text(window, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.display_marked_range(), None);
            assert_display_runs_valid(input, "•••••", &[(15, false)]);
        });
    }
}
