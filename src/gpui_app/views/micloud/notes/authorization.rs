//! 授权切换时将未提交的编辑移出界面。草稿只属于当前登录代次，不进入云快照。

use super::*;
use crate::gpui_app::text_input::NoteDraft;

struct Draft {
    title: String,
    body: NoteDraft,
    folder: Option<String>,
    base: Option<CloudNoteView>,
    recovered_copy: bool,
}

/// 保护关闭后允许另写普通笔记，不能覆盖暂存的受保护草稿。
#[derive(Default)]
pub(super) struct Drafts {
    plain: Option<Draft>,
    protected: Option<Draft>,
}

impl CloudNotesView {
    pub(super) fn has_suspended_draft(&self) -> bool {
        self.drafts.protected.is_some() || self.drafts.plain.is_some()
    }

    /// Store 通知可能还在排队，渲染、保存和异步回填都要核对当前快照。
    pub(super) fn editor_available(&self, cx: &gpui::App) -> bool {
        self.account_generation == self.runtime.read(cx).account_generation()
            && self.content_scope != CloudContentScope::Locked
            && self.content_scope == self.cloud_snapshot(cx).content_scope()
    }

    pub(super) fn change_authorization(
        &mut self,
        scope: CloudContentScope,
        cx: &mut Context<Self>,
    ) {
        if self.is_dirty(cx) {
            let draft = Draft {
                title: self.note_title_input.read(cx).text(),
                body: self
                    .note_body_input
                    .update(cx, |input, cx| input.take_note_draft(cx)),
                folder: self.selected_note_folder_id.take(),
                base: self.note_editor_base.take(),
                recovered_copy: self.recovered_copy,
            };
            match self.content_scope {
                CloudContentScope::Plain => self.drafts.plain = Some(draft),
                CloudContentScope::Authorized(_) => self.drafts.protected = Some(draft),
                CloudContentScope::Locked => {}
            }
        }
        self.reset_editor(cx);
        self.content_scope = scope;
        let draft = match scope {
            CloudContentScope::Locked => return,
            CloudContentScope::Plain => self.drafts.plain.take(),
            CloudContentScope::Authorized(_) => self
                .drafts
                .protected
                .take()
                .or_else(|| self.drafts.plain.take()),
        };
        let Some(draft) = draft else { return };
        let snapshot = self.cloud_snapshot(cx);
        // 云端已变化或原笔记已删除时，草稿只能另存，不能套用新版本号覆盖云端。
        let had_base = draft.base.is_some();
        self.note_editor_base = draft.base.filter(|base| {
            !base.sync_tag.is_empty()
                && snapshot
                    .notes
                    .iter()
                    .any(|note| note.sync_id == base.sync_id && note.sync_tag == base.sync_tag)
        });
        self.recovered_copy = draft.recovered_copy || (had_base && self.note_editor_base.is_none());
        self.selected_note_id = Some(
            self.note_editor_base
                .as_ref()
                .map_or_else(|| "__new__".to_owned(), |note| note.sync_id.clone()),
        );
        self.selected_note_folder_id = draft.folder.filter(|id| {
            id == "0"
                || snapshot
                    .note_folders
                    .iter()
                    .any(|folder| &folder.sync_id == id)
        });
        self.note_title_input.update(cx, |input, cx| {
            input.set_read_only(false, cx);
            input.set_text_silent(draft.title, cx);
        });
        self.note_body_input.update(cx, |input, cx| {
            input.set_read_only(false, cx);
            input.restore_note_draft(draft.body, cx);
        });
        self.load_note_images(cx);
    }
}
