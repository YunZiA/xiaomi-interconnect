//! 云笔记单行收敛工具栏：标题样式下拉、高频字形组、插入/列表/更多格式下拉，以及固定在右端的保存状态与文档操作。

use gpui::{deferred, div, prelude::*, px, Context, Div, Focusable, FontWeight, MouseButton, Role};

use super::super::icon_svg;
use super::{editor, CloudNoteView, CloudNotesView, NoteFormatMenu, PageLayout, ThemePalette};
use crate::gpui_app::components::{
    ui_button, ui_popover_surface, ButtonSize, ButtonVariant, ToolHint, FONT_BODY_LG, FONT_BODY_SM,
    FONT_CAPTION, RADIUS_CARD_SM, RADIUS_CONTROL, RADIUS_SM, WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::store::Confirmable;
use crate::note_document::Format;

type FormatEntry = (Format, &'static str, &'static str, fn() -> &'static str);

/// 全部 18 项格式图标清单，保留给图标嵌入回归测试校验。
#[cfg(test)]
const FORMATS: [FormatEntry; 18] = [
    (Format::Image, "note-image", "notes/image.svg", || tr!(note_format::insert_image)),
    (Format::Highlight, "note-highlight", "notes/highlight.svg", || tr!(note_format::highlight)),
    (Format::Heading(1), "note-h1", "notes/h1.svg", || tr!(note_format::heading_1)),
    (Format::Heading(2), "note-h2", "notes/h2.svg", || tr!(note_format::heading_2)),
    (Format::Heading(3), "note-h3", "notes/h3.svg", || tr!(note_format::heading_3)),
    (Format::Bold, "note-bold", "notes/bold.svg", || tr!(note_format::bold)),
    (Format::Italic, "note-italic", "notes/italic.svg", || tr!(note_format::italic)),
    (Format::Underline, "note-underline", "notes/underline.svg", || tr!(note_format::underline)),
    (Format::Task, "note-task", "notes/task.svg", || tr!(note_format::checklist)),
    (Format::Strike, "note-strike", "notes/strike.svg", || tr!(note_format::strikethrough)),
    (Format::Bullet, "note-bullet", "notes/bullet.svg", || tr!(note_format::bulleted_list)),
    (Format::Number, "note-number", "notes/number.svg", || tr!(note_format::numbered_list)),
    (Format::Rule, "note-rule", "notes/rule.svg", || tr!(note_format::divider)),
    (Format::Quote, "note-quote", "notes/quote.svg", || tr!(note_format::quote)),
    (Format::Center, "note-center", "notes/center.svg", || tr!(note_format::align_center)),
    (Format::Right, "note-right", "notes/right.svg", || tr!(note_format::align_right)),
    (Format::Indent, "note-indent", "notes/indent.svg", || tr!(note_format::increase_indent)),
    (Format::Outdent, "note-outdent", "notes/outdent.svg", || tr!(note_format::decrease_indent)),
];

const INLINE_FORMATS: [FormatEntry; 3] = [
    (Format::Bold, "note-bold", "notes/bold.svg", || tr!(note_format::bold)),
    (Format::Italic, "note-italic", "notes/italic.svg", || tr!(note_format::italic)),
    (Format::Underline, "note-underline", "notes/underline.svg", || tr!(note_format::underline)),
];

const HEADING_ITEMS: [FormatEntry; 3] = [
    (Format::Heading(1), "note-h1", "notes/h1.svg", || tr!(note_format::heading_1)),
    (Format::Heading(2), "note-h2", "notes/h2.svg", || tr!(note_format::heading_2)),
    (Format::Heading(3), "note-h3", "notes/h3.svg", || tr!(note_format::heading_3)),
];

const LIST_ITEMS: [FormatEntry; 2] = [
    (Format::Bullet, "note-bullet", "notes/bullet.svg", || tr!(note_format::bulleted_list)),
    (Format::Number, "note-number", "notes/number.svg", || tr!(note_format::numbered_list)),
];

const MORE_FORMATS: [FormatEntry; 8] = [
    (Format::Highlight, "note-highlight", "notes/highlight.svg", || tr!(note_format::highlight)),
    (Format::Strike, "note-strike", "notes/strike.svg", || tr!(note_format::strikethrough)),
    (Format::Quote, "note-quote", "notes/quote.svg", || tr!(note_format::quote)),
    (Format::Rule, "note-rule", "notes/rule.svg", || tr!(note_format::divider)),
    (Format::Center, "note-center", "notes/center.svg", || tr!(note_format::align_center)),
    (Format::Right, "note-right", "notes/right.svg", || tr!(note_format::align_right)),
    (Format::Indent, "note-indent", "notes/indent.svg", || tr!(note_format::increase_indent)),
    (Format::Outdent, "note-outdent", "notes/outdent.svg", || tr!(note_format::decrease_indent)),
];

/// 单行收敛工具栏在顶栏内联排布所需的最小宽度（逻辑像素）。
const SINGLE_ROW_MIN_WIDTH_PX: f32 = 264.0;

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
                .iter()
                .skip(3)
                .step_by(4)
                .any(|&alpha| alpha > 0),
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
        // 预留栏间距、组间距、保存状态文本和三个文件按钮；窄窗自动退避至正文上方单行显示。
        let controls = if self.confirm.is_confirming("note_reload_discard") {
            212.0
        } else {
            152.0
        };
        let available = right - inset * 1.2 - safe - 12.0 - controls;
        let enabled = draft || self.note_editor_base.is_some();
        let format_row = self
            .single_row_format_bar(enabled, palette, cx)
            .debug_selector(|| "note-formats".into());
        let left = px(inset * 1.2 - 8.0);
        if available >= SINGLE_ROW_MIN_WIDTH_PX {
            (tools.child(format_row.ml(left)).child(actions), None)
        } else {
            (tools.child(actions), Some(format_row.mb_2()))
        }
    }

    /// 单行主格式工具栏：标题样式下拉 | 加粗/斜体/下划线 | 图片/任务清单/列表下拉/更多格式下拉。
    fn single_row_format_bar(
        &self,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let sep = || div().mx(px(3.0)).w(px(1.0)).h(px(16.0)).bg(palette.border);
        let mut row = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.heading_dropdown(enabled, palette, cx))
            .child(sep());

        for entry in INLINE_FORMATS {
            row = row.child(self.format_icon_tool(entry, enabled, palette, cx));
        }

        row.child(sep())
            .child(self.format_icon_tool(
                (
                    Format::Image,
                    "note-image",
                    "notes/image.svg",
                    || tr!(note_format::insert_image),
                ),
                enabled,
                palette,
                cx,
            ))
            .child(self.format_icon_tool(
                (
                    Format::Task,
                    "note-task",
                    "notes/task.svg",
                    || tr!(note_format::checklist),
                ),
                enabled,
                palette,
                cx,
            ))
            .child(self.list_dropdown(enabled, palette, cx))
            .child(self.more_formats_dropdown(enabled, palette, cx))
    }

    fn format_icon_tool(
        &self,
        (format, id, path, label): FormatEntry,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let input = self.note_body_input.read(cx);
        let can_apply = enabled && input.can_format(format);
        let active = input.format_active(format);
        let tint = if active {
            palette.accent
        } else {
            palette.text_primary
        };
        editor::tool(id, path, label(), tint, palette)
            .w(px(26.0))
            .when(active, |b| b.bg(palette.accent_bg))
            .when(!can_apply, |b| b.opacity(0.38).cursor_default())
            .when(can_apply, |b| {
                b.on_click(cx.listener(move |this, _, window, cx| {
                    this.note_format_menu = None;
                    if format == Format::Image {
                        this.pick_note_image(window, cx);
                        return;
                    }
                    this.note_body_input.update(cx, |input, cx| {
                        input.apply_format(format, window, cx);
                        window.focus(&input.focus_handle(cx), cx);
                    });
                    cx.notify();
                }))
            })
    }

    /// 标题样式下拉按钮与浮层菜单（正文 / H1 / H2 / H3）。
    fn heading_dropdown(
        &self,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let input = self.note_body_input.read(cx);
        let active_level = [1u8, 2, 3]
            .into_iter()
            .find(|&lvl| input.format_active(Format::Heading(lvl)));
        let label = match active_level {
            Some(1) => "H1",
            Some(2) => "H2",
            Some(3) => "H3",
            _ => tr!(notes::text),
        };
        let can_apply = enabled && input.can_format(Format::Heading(1));
        let open = !self.note_scope_menu_open
            && self.note_format_menu == Some(NoteFormatMenu::Heading);
        let highlighted = active_level.is_some() || open;
        let fg = if highlighted {
            palette.accent
        } else {
            palette.text_primary
        };
        let hint = tr!(notes::heading_style);

        let trigger = div()
            .id("note-heading-btn")
            .debug_selector(|| "note-heading-btn".into())
            .role(Role::Button)
            .aria_label(hint)
            .h(px(28.0))
            .px_2()
            .rounded(px(RADIUS_CONTROL))
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(FONT_CAPTION))
            .font_weight(if active_level.is_some() {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(fg)
            .when(highlighted, |b| b.bg(palette.accent_bg))
            .when(!can_apply, |b| b.opacity(0.38).cursor_default())
            .when(can_apply, |b| {
                b.cursor_pointer()
                    .hover(move |s| s.bg(palette.surface_hover))
                    .active(move |s| s.bg(palette.selection_overlay))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.note_scope_menu_open = false;
                        this.note_format_menu =
                            if this.note_format_menu == Some(NoteFormatMenu::Heading) {
                                None
                            } else {
                                Some(NoteFormatMenu::Heading)
                            };
                        cx.notify();
                    }))
            })
            .tooltip(move |_, cx| cx.new(|_| ToolHint(hint.into(), palette)).into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(label)
            .child(icon_svg(
                if open {
                    "icons/chevron_up.svg"
                } else {
                    "icons/chevron_down.svg"
                },
                11.0,
                fg,
            ));

        let menu = open.then(|| {
            let mut pop = ui_popover_surface("note-heading-popover", palette)
                .debug_selector(|| "note-heading-popover".into())
                .left_0()
                .w(px(144.0))
                .p_1p5()
                .rounded(px(RADIUS_CARD_SM))
                .gap_0p5()
                .child(self.heading_body_menu_row(active_level, palette, cx));

            for entry in HEADING_ITEMS {
                pop = pop.child(self.format_menu_row(entry, enabled, palette, cx));
            }
            deferred(pop.absolute().top_full().mt_1p5()).with_priority(1)
        });

        div().relative().child(trigger).children(menu)
    }

    fn heading_body_menu_row(
        &self,
        active_level: Option<u8>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let active = active_level.is_none();
        let label = tr!(notes::text);
        div()
            .id("note-heading-body")
            .debug_selector(|| "note-heading-body".into())
            .role(Role::Button)
            .aria_label(label)
            .w_full()
            .h(px(30.0))
            .px_2()
            .rounded(px(RADIUS_SM))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .cursor_pointer()
            .when(active, |r| r.bg(palette.accent_bg))
            .hover(move |s| s.bg(palette.surface_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.note_format_menu = None;
                this.note_body_input.update(cx, |input, cx| {
                    if let Some(level) = active_level {
                        input.apply_format(Format::Heading(level), window, cx);
                    }
                    window.focus(&input.focus_handle(cx), cx);
                });
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(FONT_CAPTION))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active {
                                palette.accent
                            } else {
                                palette.text_secondary
                            })
                            .child("T"),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_BODY_SM))
                            .text_color(if active {
                                palette.accent
                            } else {
                                palette.text_primary
                            })
                            .child(label),
                    ),
            )
            .when(active, |r| {
                r.child(icon_svg("icons/check.svg", 13.0, palette.accent))
            })
    }

    /// 列表下拉按钮（无序列表 / 有序列表）。
    fn list_dropdown(
        &self,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let input = self.note_body_input.read(cx);
        let bullet_active = input.format_active(Format::Bullet);
        let number_active = input.format_active(Format::Number);
        let any_active = bullet_active || number_active;
        let can_apply =
            enabled && (input.can_format(Format::Bullet) || input.can_format(Format::Number));
        let open = !self.note_scope_menu_open
            && self.note_format_menu == Some(NoteFormatMenu::List);
        let highlighted = any_active || open;
        let fg = if highlighted {
            palette.accent
        } else {
            palette.text_primary
        };
        let icon = if number_active {
            "notes/number.svg"
        } else {
            "notes/bullet.svg"
        };
        let hint = tr!(notes::list_style);

        let trigger = div()
            .id("note-list-btn")
            .debug_selector(|| "note-list-btn".into())
            .role(Role::Button)
            .aria_label(hint)
            .h(px(28.0))
            .px_1p5()
            .rounded(px(RADIUS_CONTROL))
            .flex()
            .items_center()
            .gap_0p5()
            .when(highlighted, |b| b.bg(palette.accent_bg))
            .when(!can_apply, |b| b.opacity(0.38).cursor_default())
            .when(can_apply, |b| {
                b.cursor_pointer()
                    .hover(move |s| s.bg(palette.surface_hover))
                    .active(move |s| s.bg(palette.selection_overlay))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.note_scope_menu_open = false;
                        this.note_format_menu =
                            if this.note_format_menu == Some(NoteFormatMenu::List) {
                                None
                            } else {
                                Some(NoteFormatMenu::List)
                            };
                        cx.notify();
                    }))
            })
            .tooltip(move |_, cx| cx.new(|_| ToolHint(hint.into(), palette)).into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(icon_svg(icon, 18.0, fg))
            .child(icon_svg(
                if open {
                    "icons/chevron_up.svg"
                } else {
                    "icons/chevron_down.svg"
                },
                10.0,
                fg,
            ));

        let menu = open.then(|| {
            let mut pop = ui_popover_surface("note-list-popover", palette)
                .debug_selector(|| "note-list-popover".into())
                .left_0()
                .w(px(144.0))
                .p_1p5()
                .rounded(px(RADIUS_CARD_SM))
                .gap_0p5();
            for entry in LIST_ITEMS {
                pop = pop.child(self.format_menu_row(entry, enabled, palette, cx));
            }
            deferred(pop.absolute().top_full().mt_1p5()).with_priority(1)
        });

        div().relative().child(trigger).children(menu)
    }

    /// 更多格式下拉按钮（荧光笔、删除线、引用、分隔线、居中/右对齐、增减缩进）。
    fn more_formats_dropdown(
        &self,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let input = self.note_body_input.read(cx);
        let any_active = MORE_FORMATS
            .iter()
            .any(|item| input.format_active(item.0));
        let can_apply = enabled && MORE_FORMATS.iter().any(|item| input.can_format(item.0));
        let open = !self.note_scope_menu_open
            && self.note_format_menu == Some(NoteFormatMenu::More);
        let highlighted = any_active || open;
        let fg = if highlighted {
            palette.accent
        } else {
            palette.text_primary
        };
        let hint = tr!(notes::more_formats);

        let trigger = div()
            .id("note-more-formats")
            .debug_selector(|| "note-more-formats".into())
            .role(Role::Button)
            .aria_label(hint)
            .size(px(28.0))
            .rounded(px(RADIUS_CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(FONT_BODY_LG))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(fg)
            .when(highlighted, |b| b.bg(palette.accent_bg))
            .when(!can_apply, |b| b.opacity(0.38).cursor_default())
            .when(can_apply, |b| {
                b.cursor_pointer()
                    .hover(move |s| s.bg(palette.surface_hover))
                    .active(move |s| s.bg(palette.selection_overlay))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.note_scope_menu_open = false;
                        this.note_format_menu =
                            if this.note_format_menu == Some(NoteFormatMenu::More) {
                                None
                            } else {
                                Some(NoteFormatMenu::More)
                            };
                        cx.notify();
                    }))
            })
            .tooltip(move |_, cx| cx.new(|_| ToolHint(hint.into(), palette)).into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child("···");

        let menu = open.then(|| {
            let mut pop = ui_popover_surface("note-more-popover", palette)
                .debug_selector(|| "note-more-popover".into())
                .right_0()
                .w(px(164.0))
                .p_1p5()
                .rounded(px(RADIUS_CARD_SM))
                .gap_0p5();
            for entry in MORE_FORMATS {
                pop = pop.child(self.format_menu_row(entry, enabled, palette, cx));
            }
            deferred(pop.absolute().top_full().mt_1p5()).with_priority(1)
        });

        div().relative().child(trigger).children(menu)
    }

    fn format_menu_row(
        &self,
        (format, id, path, label): FormatEntry,
        enabled: bool,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let input = self.note_body_input.read(cx);
        let can_apply = enabled && input.can_format(format);
        let active = input.format_active(format);
        let label = label();
        let fg = if active {
            palette.accent
        } else {
            palette.text_primary
        };
        div()
            .id(id)
            .debug_selector(move || id.into())
            .role(Role::Button)
            .aria_label(label)
            .w_full()
            .h(px(30.0))
            .px_2()
            .rounded(px(RADIUS_SM))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .when(active, |r| r.bg(palette.accent_bg))
            .when(!can_apply, |r| r.opacity(0.38).cursor_default())
            .when(can_apply, |r| {
                r.cursor_pointer()
                    .hover(move |s| s.bg(palette.surface_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.note_format_menu = None;
                        this.note_body_input.update(cx, |input, cx| {
                            input.apply_format(format, window, cx);
                            window.focus(&input.focus_handle(cx), cx);
                        });
                        cx.notify();
                    }))
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon_svg(path, 16.0, fg))
                    .child(
                        div()
                            .text_size(px(FONT_BODY_SM))
                            .text_color(fg)
                            .child(label),
                    ),
            )
            .when(active, |r| {
                r.child(icon_svg("icons/check.svg", 13.0, palette.accent))
            })
    }

    fn document_actions(
        &self,
        note: Option<&CloudNoteView>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let dirty = self.is_dirty(cx);
        let save_status = if self.note_saving {
            tr!(notes::saving)
        } else if dirty {
            tr!(notes::unsaved)
        } else {
            tr!(notes::saved)
        };
        let mut bar = PageLayout::actions()
            .ml_auto()
            .child(
                div()
                    .debug_selector(|| "note-save-status".into())
                    .mr_1()
                    .text_size(px(FONT_CAPTION))
                    .whitespace_nowrap()
                    .text_color(if self.note_saving || dirty {
                        palette.accent
                    } else {
                        palette.text_muted
                    })
                    .child(save_status),
            )
            .child(
                editor::tool(
                    "ntb-save-icon",
                    "notes/save.svg",
                    if self.note_saving {
                        tr!(notes::saving)
                    } else {
                        tr!(notes::save_note)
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
                    tr!(notes::discard_draft),
                    ButtonVariant::DangerTint,
                    ButtonSize::Sm,
                    palette,
                )
            } else {
                editor::tool(
                    "ntb-reload",
                    "notes/reload.svg",
                    tr!(notes::reload_note),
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
                        tr!(notes::move_to_recently_deleted),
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
                    tr!(notes::restore),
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
                        tr!(notes::confirm_permanent_delete)
                    } else {
                        tr!(common::delete_permanently)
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
