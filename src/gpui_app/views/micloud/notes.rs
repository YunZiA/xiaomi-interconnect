//! 云笔记页面持有当前选择、草稿和文件夹菜单，列表与正文共用同一版云快照。

use gpui::{deferred, div, prelude::*, px, Context, Entity, Focusable, MouseButton, Render, Window};

use super::{display_note_folder_name, editor};
use crate::application_api::{CloudContentScope, CloudNoteView};
use crate::gpui_app::components::{
    render_popover_menu_row, reset_scroll, ui_button, ui_input_frame, ui_popover_backdrop,
    ButtonSize, ButtonVariant, InputFrameStyle, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT,
    RADIUS_SM,
};
use crate::gpui_app::store::{ConfirmGuard, Confirmable, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::SidebarNavItem;
use crate::i18n::tr;

mod actions;
mod authorization;
mod document;
mod images;
mod list;
#[cfg(all(test, debug_assertions))]
mod tests;
mod toolbar;

/// 云笔记工具栏当前展开的格式下拉菜单类型，与文件夹范围菜单互斥。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoteFormatMenu {
    Heading,
    List,
    More,
}

pub(crate) struct CloudNotesView {
    services: ViewServices,
    confirm: ConfirmGuard,
    account_generation: u64,
    content_scope: CloudContentScope,
    drafts: authorization::Drafts,
    /// 原笔记已变化时恢复为副本，等待用户明确保存，离开页面不自动创建新笔记。
    recovered_copy: bool,
    active: bool,
    selected_note_folder_id: Option<String>,
    selected_note_id: Option<String>,
    note_editor_base: Option<CloudNoteView>,
    note_load_generation: u64,
    note_title_input: Entity<TextInput>,
    note_body_input: Entity<TextInput>,
    note_folder_input: Entity<TextInput>,
    note_search_input: Entity<TextInput>,
    note_saving: bool,
    // 仅表示离开页面后尚待调度的保存任务，不表示编辑内容是否有变化。
    auto_save_pending: bool,
    note_trash_mode: bool,
    note_scope_menu_open: bool,
    note_format_menu: Option<NoteFormatMenu>,
    note_sort_by_create: bool,
}

impl_page_services!(CloudNotesView);

impl CloudNotesView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let note_search_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("搜索笔记", "Search notes"), false).with_tab_index(10)
        });
        let note_title_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("未命名笔记", "Untitled Note"), false)
                .with_tab_index(11)
                .with_read_only(true)
        });
        let note_body_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("开始记录…", "Start writing…"), false)
                .with_multiline(true)
                .with_tab_index(12)
                .with_read_only(true)
        });
        let note_folder_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("请输入文件夹名称", "Folder name"), false)
                .with_tab_index(13)
        });
        cx.subscribe(&note_search_input, |_, _, _: &TextInputEvent, cx| {
            reset_scroll("official-note-list-scroll");
            cx.notify();
        })
        .detach();
        cx.subscribe(
            &note_title_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submitted(_) => this.save_current_cloud_note(cx),
            },
        )
        .detach();
        // 光标移动也会改变当前段落与字形按钮的选中状态。
        cx.observe(&note_body_input, |_, _, cx| cx.notify())
            .detach();
        cx.subscribe(&note_folder_input, |this, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                this.create_cloud_note_folder(cx);
            }
        })
        .detach();
        let account_generation = services.cloud.read(cx).account_generation();
        let content_scope = services.cloud_snapshot(cx).content_scope();
        cx.observe(&services.cloud, |this, cloud, cx| {
            let generation = cloud.read(cx).account_generation();
            let scope = cloud.read(cx).snapshot().content_scope();
            if this.account_generation != generation {
                this.account_generation = generation;
                this.content_scope = scope;
                this.drafts = Default::default();
                this.reset_editor(cx);
            } else if this.content_scope != scope {
                this.change_authorization(scope, cx);
            }
            if this.active
                && scope != CloudContentScope::Locked
                && !cloud.read(cx).syncing()
                && this.selected_note_id.is_none()
                && !this.note_trash_mode
            {
                this.select_first_note(cx);
            }
            this.auto_save_dirty_note_in_background(cx);
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            account_generation,
            content_scope,
            drafts: Default::default(),
            recovered_copy: false,
            active: false,
            selected_note_folder_id: None,
            selected_note_id: None,
            note_editor_base: None,
            note_load_generation: 0,
            note_title_input,
            note_body_input,
            note_folder_input,
            note_search_input,
            note_saving: false,
            auto_save_pending: false,
            note_trash_mode: false,
            note_scope_menu_open: false,
            note_format_menu: None,
            note_sort_by_create: false,
        }
    }

    fn reset_editor(&mut self, cx: &mut Context<Self>) {
        self.recovered_copy = false;
        self.selected_note_id = None;
        self.selected_note_folder_id = None;
        self.note_editor_base = None;
        self.note_load_generation = self.note_load_generation.wrapping_add(1);
        self.note_saving = false;
        self.auto_save_pending = false;
        self.note_trash_mode = false;
        self.note_scope_menu_open = false;
        self.note_format_menu = None;
        self.confirm.clear();
        self.set_note_inputs_programmatically(String::new(), String::new(), true, cx);
        self.note_search_input.update(cx, |i, cx| i.clear(cx));
        self.note_folder_input.update(cx, |i, cx| i.clear(cx));
    }

    fn select_first_note(&mut self, cx: &mut Context<Self>) {
        let first = self
            .cloud_snapshot(cx)
            .notes
            .first()
            .map(|note| note.sync_id.clone());
        if first.is_some() {
            self.select_cloud_note(first, cx);
        }
    }
}

impl WorkspacePage for CloudNotesView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        self.auto_save_pending = false;
        if self.cloud_snapshot(cx).synced_at_ms == 0 {
            self.sync_cloud_all(cx);
        }
        if self.selected_note_id.is_none() && !self.note_trash_mode {
            self.select_first_note(cx);
        }
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.auto_save_pending = !self.recovered_copy && self.is_dirty(cx);
        self.auto_save_dirty_note_in_background(cx);
        self.close_popovers(cx);
        self.clear_confirmation(cx);
    }
    fn has_open_popover(&self) -> bool {
        self.note_scope_menu_open || self.note_format_menu.is_some()
    }
    fn close_popovers(&mut self, cx: &mut Context<Self>) {
        if self.note_scope_menu_open || self.note_format_menu.is_some() {
            self.note_scope_menu_open = false;
            self.note_format_menu = None;
            self.clear_confirmation(cx);
            cx.notify();
        }
    }
    fn handle_escape(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_open_popover() {
            self.close_popovers(cx);
            return true;
        }
        if !self.note_search_input.read(cx).text().is_empty() {
            self.note_search_input.update(cx, |i, cx| i.clear(cx));
            cx.notify();
            return true;
        }
        false
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.focus(&self.note_search_input.read(cx).focus_handle(cx), cx);
        true
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_cloud_all(cx);
    }
}

impl Render for CloudNotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_cloud_notes_view(palette, f32::from(window.bounds().size.width), cx)
    }
}

impl CloudNotesView {
    pub(crate) fn render_cloud_notes_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_trash = self.note_trash_mode;
        let selected_folder = self.selected_note_folder_id.as_deref();
        let layout = PageLayout::new(window_width);
        let snapshot = self.cloud_snapshot(cx);
        let active_note = self.selected_note_id.as_ref().and_then(|id| {
            if id == "__new__" {
                None
            } else if in_trash {
                snapshot.deleted_notes.iter().find(|n| &n.sync_id == id)
            } else {
                snapshot.notes.iter().find(|n| &n.sync_id == id)
            }
        });

        let scope_label = if in_trash {
            tr("最近删除", "Recently Deleted").to_string()
        } else if let Some(fid) = selected_folder {
            if fid == "0" {
                tr("未分类", "Uncategorized").to_string()
            } else {
                snapshot
                    .note_folders
                    .iter()
                    .find(|f| f.sync_id == fid)
                    .map(|f| display_note_folder_name(&f.name).to_string())
                    .unwrap_or_else(|| tr("文件夹", "Folder").to_string())
            }
        } else {
            tr("全部笔记", "All Notes").to_string()
        };

        let title = editor::heading(
            layout,
            self.scope_title(layout, scope_label, palette, cx),
            SidebarNavItem::CloudTodos,
            self.cloud_syncing(cx),
            palette,
            cx,
        );
        let (tools, formats) = self.toolbar(layout, active_note, palette, cx);
        let list = self.note_list(snapshot.clone(), palette, cx);
        let document = self.document(layout, active_note, formats, palette, cx);
        let menu = self
            .note_scope_menu_open
            .then(|| self.render_note_scope_popover(palette, cx));
        let format_backdrop = (self.note_format_menu.is_some() && !self.note_scope_menu_open)
            .then(|| {
                let weak = cx.weak_entity();
                deferred(ui_popover_backdrop("note-format-backdrop", move |_, cx| {
                    let _ = weak.update(cx, |page, cx| page.close_popovers(cx));
                }))
            });
        layout
            .scope_title_page(title, palette, tools, menu, cx)
            .children(format_backdrop)
            .child(editor::body(layout, list, document))
            .child(editor::divider(layout, palette))
    }

    fn new_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editor_available(cx) {
            return;
        }
        self.note_scope_menu_open = false;
        self.note_format_menu = None;
        self.select_cloud_note(Some("__new__".into()), cx);
        if self.selected_note_id.as_deref() == Some("__new__") && !self.note_saving {
            window.focus(&self.note_title_input.read(cx).focus_handle(cx), cx);
        }
    }

    /// 文件夹选择菜单内也可新建和删除文件夹。
    fn render_note_scope_popover(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        PageLayout::menu("note-scope-popover", palette)
            .child(render_popover_menu_row(
                "pop-scope-all",
                tr("全部笔记", "All Notes"),
                !self.note_trash_mode && self.selected_note_folder_id.is_none(),
                palette,
                cx.listener(|this, _, _, cx| {
                    if !this.flush_dirty_note_if_needed(cx) {
                        return;
                    }
                    this.note_scope_menu_open = false;
                    this.note_trash_mode = false;
                    this.selected_note_folder_id = None;
                    let next = this
                        .cloud_snapshot(cx)
                        .notes
                        .first()
                        .map(|n| n.sync_id.clone());
                    reset_scroll("official-note-list-scroll");
                    this.select_cloud_note(next, cx);
                }),
            ))
            .child(render_popover_menu_row(
                "pop-scope-uncat",
                tr("未分类", "Uncategorized"),
                !self.note_trash_mode && self.selected_note_folder_id.as_deref() == Some("0"),
                palette,
                cx.listener(|this, _, _, cx| {
                    if !this.flush_dirty_note_if_needed(cx) {
                        return;
                    }
                    this.note_scope_menu_open = false;
                    this.note_trash_mode = false;
                    this.selected_note_folder_id = Some("0".to_string());
                    let next = this
                        .cloud_snapshot(cx)
                        .notes
                        .iter()
                        .find(|n| n.folder_id == "0")
                        .map(|n| n.sync_id.clone());
                    reset_scroll("official-note-list-scroll");
                    this.select_cloud_note(next, cx);
                }),
            ))
            .child(
                div()
                    .px_3()
                    .pt_1p5()
                    .pb_0p5()
                    .text_size(px(FONT_CAPTION))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_muted)
                    .child(tr("我的文件夹", "My Folders")),
            )
            .when(self.cloud_snapshot(cx).note_folders.is_empty(), |pop| {
                pop.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_size(px(FONT_BODY_SM))
                        .text_color(palette.text_muted)
                        .child(tr("暂无自定义文件夹", "No custom folders")),
                )
            })
            .children(self.cloud_snapshot(cx).note_folders.iter().enumerate().map(
                |(idx, folder)| {
                    let fid = folder.sync_id.clone();
                    let del_fid = folder.sync_id.clone();
                    let del_tag = folder.sync_tag.clone();
                    let confirm_key = format!("folder_del:{del_fid}");
                    let confirming = self.confirm.as_deref() == Some(confirm_key.as_str());
                    let active = !self.note_trash_mode
                        && self.selected_note_folder_id.as_deref() == Some(folder.sync_id.as_str());
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_1().min_w_0().child(render_popover_menu_row(
                            format!("pop-folder-{idx}"),
                            display_note_folder_name(&folder.name),
                            active,
                            palette,
                            cx.listener(move |this, _, _, cx| {
                                if !this.flush_dirty_note_if_needed(cx) {
                                    return;
                                }
                                this.note_scope_menu_open = false;
                                this.note_trash_mode = false;
                                this.selected_note_folder_id = Some(fid.clone());
                                let next = this
                                    .cloud_snapshot(cx)
                                    .notes
                                    .iter()
                                    .find(|n| n.folder_id == fid)
                                    .map(|n| n.sync_id.clone());
                                reset_scroll("official-note-list-scroll");
                                this.select_cloud_note(next, cx);
                            }),
                        )))
                        .child(
                            div()
                                .id(("del-note-folder", idx))
                                .px_1p5()
                                .py_1()
                                .rounded(px(RADIUS_SM))
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.danger_bg))
                                .text_size(px(FONT_CAPTION_COMPACT))
                                .text_color(palette.danger)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.request_confirm(confirm_key.clone(), cx) {
                                        this.delete_cloud_note_folder(
                                            del_fid.clone(),
                                            del_tag.clone(),
                                            cx,
                                        );
                                    }
                                }))
                                .child(if confirming {
                                    tr("确认", "Confirm")
                                } else {
                                    tr("删除", "Delete")
                                }),
                        )
                },
            ))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        ui_input_frame(InputFrameStyle::Compact, palette)
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .child(self.note_folder_input.clone()),
                    )
                    .child(
                        ui_button(
                            "pop-add-folder-btn",
                            tr("新建", "Create"),
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "note-add-folder".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.create_cloud_note_folder(cx);
                        })),
                    ),
            )
            .child(render_popover_menu_row(
                "pop-scope-trash",
                tr("最近删除", "Recently Deleted"),
                self.note_trash_mode,
                palette,
                cx.listener(|this, _, _, cx| {
                    if !this.flush_dirty_note_if_needed(cx) {
                        return;
                    }
                    this.note_scope_menu_open = false;
                    this.note_trash_mode = true;
                    this.selected_note_folder_id = None;
                    let next = this
                        .cloud_snapshot(cx)
                        .deleted_notes
                        .first()
                        .map(|n| n.sync_id.clone());
                    reset_scroll("official-note-list-scroll");
                    this.select_cloud_note(next, cx);
                }),
            ))
    }
}
