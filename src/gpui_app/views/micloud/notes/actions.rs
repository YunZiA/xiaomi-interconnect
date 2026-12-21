//! 云笔记编辑与保存动作。

use super::CloudNotesView;
use crate::gpui_app::components::reset_scroll;
use crate::gpui_app::store::Confirmable;
use gpui::Context;

impl CloudNotesView {
    /// 以程序方式静默填充笔记标题与正文输入框，不派发 `Changed` 事件，并根据回收站状态切换只读保护。
    pub(crate) fn set_note_inputs_programmatically(
        &mut self,
        subject: String,
        body: String,
        read_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.note_title_input.update(cx, |input, cx| {
            input.set_read_only(read_only, cx);
            input.set_text_silent(subject, cx);
        });
        self.note_body_input.update(cx, |input, cx| {
            input.set_read_only(read_only, cx);
            input.set_text_silent(body, cx);
        });
    }

    /// 比较当前输入框文本与基准快照，判定当前笔记是否存在真正待保存的修改。
    pub(super) fn is_dirty(&self, cx: &gpui::App) -> bool {
        let title = self.note_title_input.read(cx).text();
        let body = self.note_body_input.read(cx).text();
        editor_is_dirty(
            self.selected_note_id.as_deref(),
            self.note_trash_mode,
            self.note_editor_base.as_ref(),
            &title,
            &body,
        )
    }

    /// 离开云笔记页面时在后台触发自动保存，不阻断用户向其他一级模块切换视图。
    pub(crate) fn auto_save_dirty_note_in_background(&mut self, cx: &mut Context<Self>) {
        if !self.auto_save_pending || self.active || self.note_saving || self.cloud_syncing(cx) {
            return;
        }
        self.auto_save_pending = false;
        if self.is_dirty(cx) {
            self.save_current_cloud_note(cx);
        }
    }

    /// 在笔记页内部切换条目或目录前，若有真实未保存修改则先触发保存并保留当前编辑区直到云端确认。
    pub(crate) fn flush_dirty_note_if_needed(&mut self, cx: &mut Context<Self>) -> bool {
        if self.note_saving {
            self.show_toast("正在保存当前笔记，请稍候…", cx);
            return false;
        }
        if self.is_dirty(cx) {
            self.save_current_cloud_note(cx);
            return false;
        }
        true
    }

    pub(crate) fn select_cloud_note(&mut self, note_id: Option<String>, cx: &mut Context<Self>) {
        if !self.flush_dirty_note_if_needed(cx) {
            return;
        }
        self.note_load_generation = self.note_load_generation.wrapping_add(1);
        let generation = self.note_load_generation;
        self.note_editor_base = None;
        self.confirm.clear();
        reset_scroll("official-note-doc-scroll");
        self.selected_note_id = note_id.clone();
        let in_trash = self.note_trash_mode;
        let snapshot = self.cloud_snapshot(cx);
        if let Some(ref id) = note_id {
            if id == "__new__" {
                self.set_note_inputs_programmatically(String::new(), String::new(), false, cx);
            } else if let Some(note) = snapshot
                .notes
                .iter()
                .find(|n| &n.sync_id == id)
                .or_else(|| snapshot.deleted_notes.iter().find(|n| &n.sync_id == id))
                .cloned()
            {
                self.set_note_inputs_programmatically(note.subject, note.content, true, cx);
                if !in_trash {
                    self.load_note_detail(id.clone(), generation, None, cx);
                }
            } else {
                self.set_note_inputs_programmatically(String::new(), String::new(), true, cx);
            }
        } else {
            self.set_note_inputs_programmatically(String::new(), String::new(), true, cx);
        }
        cx.notify();
    }

    fn load_note_detail(
        &mut self,
        id: String,
        generation: u64,
        draft: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move { mc.get_note_detail(&id).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() || this.note_load_generation != generation {
                    return;
                }
                if let Some((subject, body)) = draft {
                    if this.note_title_input.read(cx).text() != subject
                        || this.note_body_input.read(cx).text() != body
                    {
                        this.show_toast("重新加载期间笔记已修改，仍保留本地草稿", cx);
                        return;
                    }
                }
                match result {
                    Ok(mut detail) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) = snapshot
                                .notes
                                .iter_mut()
                                .find(|n| n.sync_id == detail.sync_id)
                            {
                                detail.folder_name = slot.folder_name.clone();
                                *slot = detail.clone();
                            }
                        });
                        this.set_note_inputs_programmatically(
                            detail.subject.clone(),
                            detail.content.clone(),
                            false,
                            cx,
                        );
                        this.note_editor_base = Some(detail);
                    }
                    Err(err) => this.show_toast(format!("加载完整云笔记失败：{err}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 发生冲突时允许用户明确放弃草稿并拉取新版本；拉取失败仍保留原编辑内容。
    pub(crate) fn reload_current_cloud_note(&mut self, cx: &mut Context<Self>) {
        if self.note_saving || self.note_trash_mode {
            return;
        }
        let Some(id) = self.selected_note_id.clone().filter(|id| id != "__new__") else {
            return;
        };
        if self.is_dirty(cx) && !self.request_confirm("note_reload_discard", cx) {
            return;
        }
        let draft = (
            self.note_title_input.read(cx).text(),
            self.note_body_input.read(cx).text(),
        );
        self.note_load_generation = self.note_load_generation.wrapping_add(1);
        self.load_note_detail(id, self.note_load_generation, Some(draft), cx);
    }

    pub(crate) fn save_current_cloud_note(&mut self, cx: &mut Context<Self>) {
        // 账号切换可能先于页面的 Store 观察回调，旧账号草稿不能提交给新账号。
        if self.account_generation != self.runtime.read(cx).account_generation() {
            return;
        }
        if self.note_saving || self.note_trash_mode || self.selected_note_id.is_none() {
            return;
        }
        if self.cloud_syncing(cx) {
            self.show_toast("正在同步云服务，请稍后保存笔记", cx);
            return;
        }
        let client = self.cloud_session(cx);
        if !client.cloud_session_is_current() {
            self.show_toast("账号已变化，无法保存笔记", cx);
            return;
        }
        let existing_note = if self.selected_note_id.as_deref() == Some("__new__") {
            None
        } else {
            let Some(note) = self.note_editor_base.clone() else {
                self.show_toast("完整笔记尚未加载，无法保存", cx);
                return;
            };
            Some(note)
        };
        let subject = self.note_title_input.read(cx).text().trim().to_owned();
        let content = self.note_body_input.read(cx).text();
        if subject.is_empty() && content.trim().is_empty() {
            self.show_toast("笔记标题和正文不能同时为空", cx);
            return;
        }
        let final_subject = subject;
        let folder_id = self
            .selected_note_folder_id
            .clone()
            .unwrap_or_else(|| "0".to_owned());
        self.note_saving = true;
        self.note_load_generation = self.note_load_generation.wrapping_add(1);
        cx.notify();
        let session = client.clone();
        let submitted_subject = final_subject.clone();
        let submitted_content = content.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        if let Some(ref existing) = existing_note {
                            mc.update_note(existing, &final_subject, &content, &existing.folder_id)
                                .await
                        } else {
                            mc.create_note(&final_subject, &content, &folder_id).await
                        }
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                this.note_saving = false;
                match res {
                    Ok(saved) => {
                        let sid = saved.sync_id.clone();
                        this.note_editor_base = Some(saved.clone());
                        let edited_during_save = this.note_title_input.read(cx).text().trim()
                            != submitted_subject
                            || this.note_body_input.read(cx).text() != submitted_content;
                        if !edited_during_save {
                            this.set_note_inputs_programmatically(
                                saved.subject.clone(),
                                saved.content.clone(),
                                false,
                                cx,
                            );
                        }
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) = snapshot.notes.iter_mut().find(|n| n.sync_id == sid)
                            {
                                *slot = saved;
                            } else {
                                snapshot.notes.insert(0, saved);
                            }
                        });
                        this.selected_note_id = Some(sid);
                        this.persist_cloud(cx);
                        this.show_toast("云笔记已保存并同步", cx);
                        this.auto_save_dirty_note_in_background(cx);
                    }
                    Err(err) => {
                        this.auto_save_pending = false;
                        this.show_toast(format!("保存云笔记失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_cloud_note(
        &mut self,
        sync_id: String,
        sync_tag: String,
        cx: &mut Context<Self>,
    ) {
        if self.note_saving {
            self.show_toast("请等待笔记保存结束", cx);
            return;
        }
        let client = self.cloud_session(cx);
        let session = client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.delete_note_or_folder(&sid_clone, &sync_tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(pos) =
                                snapshot.notes.iter().position(|n| n.sync_id == sync_id)
                            {
                                let mut removed = snapshot.notes.remove(pos);
                                removed.deleted_at = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                removed.folder_name = "最近删除".to_owned();
                                snapshot.deleted_notes.insert(0, removed);
                            }
                        });
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            // 删除已经确认，不能让被删除条目的草稿触发一次新的保存请求。
                            this.selected_note_id = None;
                            this.note_editor_base = None;
                            let next = this
                                .cloud_snapshot(cx)
                                .notes
                                .first()
                                .map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        this.persist_cloud(cx);
                        this.show_toast("已移入最近删除", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("删除云笔记失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn create_cloud_note_folder(&mut self, cx: &mut Context<Self>) {
        let name = self.note_folder_input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            self.show_toast("请输入新文件夹名称", cx);
            return;
        }
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(
                        |mc| async move { mc.create_note_folder(&name).await },
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(folder) => {
                        this.note_folder_input.update(cx, |i, cx| i.clear(cx));
                        this.selected_note_folder_id = Some(folder.sync_id.clone());
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.note_folders.insert(0, folder);
                        });
                        this.persist_cloud(cx);
                        this.show_toast("已创建云笔记文件夹", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("创建文件夹失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_cloud_note_folder(
        &mut self,
        sync_id: String,
        sync_tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.delete_note_or_folder(&sid_clone, &sync_tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.note_folders.retain(|f| f.sync_id != sync_id);
                        });
                        if this.selected_note_folder_id.as_deref() == Some(sync_id.as_str()) {
                            this.selected_note_folder_id = None;
                        }
                        this.persist_cloud(cx);
                        this.show_toast("已删除文件夹", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("删除文件夹失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn restore_cloud_note(&mut self, sync_id: String, cx: &mut Context<Self>) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client
                        .run_micloud_blocking(|mc| async move { mc.restore_note(&sid_clone).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(pos) = snapshot
                                .deleted_notes
                                .iter()
                                .position(|n| n.sync_id == sync_id)
                            {
                                let mut restored = snapshot.deleted_notes.remove(pos);
                                restored.deleted_at = 0;
                                snapshot.notes.insert(0, restored);
                            }
                        });
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            let next = this
                                .cloud_snapshot(cx)
                                .deleted_notes
                                .first()
                                .map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        this.persist_cloud(cx);
                        this.show_toast("已恢复", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("恢复失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn purge_cloud_note(
        &mut self,
        sync_id: String,
        sync_tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.purge_note_or_folder(&sid_clone, &sync_tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.deleted_notes.retain(|n| n.sync_id != sync_id);
                        });
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            let next = this
                                .cloud_snapshot(cx)
                                .deleted_notes
                                .first()
                                .map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        this.persist_cloud(cx);
                        this.show_toast("已永久删除", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("永久删除失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn editor_is_dirty(
    selected: Option<&str>,
    in_trash: bool,
    base: Option<&crate::gpui_app::backend::CloudNoteView>,
    title: &str,
    body: &str,
) -> bool {
    if in_trash || selected.is_none() {
        return false;
    }
    if selected == Some("__new__") {
        return !title.trim().is_empty() || !body.trim().is_empty();
    }
    base.is_some_and(|base| title.trim() != base.subject.trim() || body != base.content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpui_app::views::page::WorkspacePage;
    use crate::gpui_app::{
        backend::{AppSnapshot, CloudNoteView},
        store::{ViewServices, test_support::TestBackend},
    };
    use gpui::{AppContext, TestAppContext};

    #[gpui::test]
    fn dirty_state_tracks_actual_editor_text_without_flags(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let view = cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            CloudNotesView::new(services, cx)
        });
        let base = CloudNoteView {
            subject: "示例标题".into(),
            content: "正文".into(),
            ..Default::default()
        };
        view.update(cx, |view, cx| {
            view.selected_note_id = Some("example".into());
            view.note_editor_base = Some(base.clone());
            view.set_note_inputs_programmatically(
                base.subject.clone(),
                base.content.clone(),
                false,
                cx,
            );
            assert!(!view.is_dirty(cx));
            view.note_body_input
                .update(cx, |input, cx| input.set_text("修改", cx));
            assert!(view.is_dirty(cx));
            view.note_body_input
                .update(cx, |input, cx| input.set_text("正文", cx));
            assert!(!view.is_dirty(cx));

            view.active = true;
            view.note_saving = true;
            view.note_body_input
                .update(cx, |input, cx| input.set_text("保存中的新修改", cx));
            view.on_deactivate(cx);
            assert!(!view.active);
            assert!(view.auto_save_pending);
            view.note_saving = false;
            view.note_body_input
                .update(cx, |input, cx| input.set_text("正文", cx));
            view.auto_save_dirty_note_in_background(cx);
            assert!(!view.auto_save_pending);
            assert!(!view.is_dirty(cx));
        });
        assert!(!editor_is_dirty(Some("__new__"), false, None, " ", ""));
        assert!(editor_is_dirty(Some("__new__"), false, None, "", "新内容"));
        assert!(!editor_is_dirty(
            Some("example"),
            true,
            Some(&base),
            "",
            "新内容"
        ));
    }
}
