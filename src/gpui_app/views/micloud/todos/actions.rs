//! 云待办增删改动作。

use super::CloudTodosView;
use crate::application_api::CloudTodoView;
use crate::i18n::{current_locale, tr, Locale};
use gpui::Context;

impl CloudTodosView {
    pub(crate) fn select_cloud_todo(
        &mut self,
        item: Option<CloudTodoView>,
        cx: &mut Context<Self>,
    ) {
        self.confirm.clear();
        if let Some(todo) = item {
            self.selected_todo_id = Some(todo.sync_id);
            let title = todo.title;
            self.todo_edit_input
                .update(cx, |i, cx| i.set_text(title, cx));
        } else {
            self.selected_todo_id = None;
            self.todo_edit_input.update(cx, |i, cx| i.clear(cx));
        }
        cx.notify();
    }

    pub(crate) fn save_selected_cloud_todo(&mut self, cx: &mut Context<Self>) {
        let Some(ref sid) = self.selected_todo_id else {
            return;
        };
        let Some(existing) = self
            .cloud_snapshot(cx)
            .todos
            .iter()
            .find(|t| &t.sync_id == sid)
            .cloned()
        else {
            return;
        };
        let new_title = self.todo_edit_input.read(cx).text().trim().to_owned();
        if new_title.is_empty() {
            self.show_toast(tr("待办内容不能为空", "Task cannot be empty"), cx);
            return;
        }
        if new_title == existing.title {
            self.show_toast(tr("待办内容未变更", "No changes to save"), cx);
            return;
        }
        let is_finish = existing.is_finish;
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.update_todo(existing, new_title, is_finish).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                match res {
                    Ok(updated) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) = snapshot
                                .todos
                                .iter_mut()
                                .find(|t| t.sync_id == updated.sync_id)
                            {
                                *slot = updated;
                            }
                        });
                        this.persist_cloud(cx);
                        this.show_toast(tr("已保存待办修改", "Task saved"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("保存待办失败：{err}"),
                                Locale::EnUs => format!("Failed to save task: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_new_cloud_todo(&mut self, cx: &mut Context<Self>) {
        let title = self.todo_new_input.read(cx).text().trim().to_owned();
        if title.is_empty() {
            self.show_toast(tr("请输入待办事项内容", "Please enter a task"), cx);
            return;
        }
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.create_todo(title).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                match res {
                    Ok(todo) => {
                        this.todo_new_input.update(cx, |i, cx| i.clear(cx));
                        let clone_for_select = todo.clone();
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.todos.insert(0, todo);
                        });
                        this.select_cloud_todo(Some(clone_for_select), cx);
                        this.persist_cloud(cx);
                        this.show_toast(tr("已添加云待办", "Task added"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("添加云待办失败：{err}"),
                                Locale::EnUs => format!("Failed to add task: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_cloud_todo(&mut self, item: CloudTodoView, cx: &mut Context<Self>) {
        let next_finish = !item.is_finish;
        let title = item.title.clone();
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.update_todo(item, title, next_finish).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                match res {
                    Ok(updated) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) = snapshot
                                .todos
                                .iter_mut()
                                .find(|t| t.sync_id == updated.sync_id)
                            {
                                *slot = updated;
                            }
                        });
                        this.persist_cloud(cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("更新待办状态失败：{err}"),
                                Locale::EnUs => format!("Failed to update task: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_cloud_todo(
        &mut self,
        sync_id: String,
        e_tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = client.delete_todo(sid_clone, e_tag).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.todos.retain(|t| t.sync_id != sync_id);
                        });
                        if this.selected_todo_id.as_deref() == Some(sync_id.as_str()) {
                            this.select_cloud_todo(None, cx);
                        }
                        this.persist_cloud(cx);
                        this.show_toast(tr("已删除待办事项", "Task deleted"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("删除待办失败：{err}"),
                                Locale::EnUs => format!("Failed to delete task: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
