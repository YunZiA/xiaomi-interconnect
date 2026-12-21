//! 小米云服务状态同步、笔记自动保存、待办编辑、相册媒体与查找设备动作逻辑。

use std::path::PathBuf;

use gpui::{Context, PathPromptOptions};

use crate::gpui_app::backend::{
    CloudFindDeviceView, CloudMediaView, CloudTodoView, CloudTransferTaskView, FIND_CMD_LOCATE,
    save_cached_cloud_snapshot,
};
use crate::gpui_app::components::reset_scroll;
use crate::gpui_app::workspace::{CloudGalleryTab, InterconnectWorkspace};

impl InterconnectWorkspace {
    /// 以程序方式填充笔记标题与正文输入框，期间抑制 `note_dirty` 脏标记触发，并根据回收站状态切换只读保护。
    pub(crate) fn set_note_inputs_programmatically(
        &mut self,
        subject: String,
        body: String,
        read_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.suppress_note_dirty = true;
        self.note_title_input.update(cx, |input, cx| {
            input.set_read_only(read_only, cx);
            input.set_text(subject, cx);
        });
        self.note_body_input.update(cx, |input, cx| {
            input.set_read_only(read_only, cx);
            input.set_text(body, cx);
        });
        self.suppress_note_dirty = false;
        self.note_dirty = false;
    }

    /// 在切换笔记或离开笔记页前，若当前笔记存在未保存的非空修改，自动在后台提交保存以免丢失编辑内容。
    pub(crate) fn flush_dirty_note_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.note_dirty || self.note_trash_mode || self.note_saving {
            return;
        }
        let subject = self.note_title_input.read(cx).text().trim().to_owned();
        let content = self.note_body_input.read(cx).text();
        self.note_dirty = false;
        if subject.is_empty() && content.trim().is_empty() {
            return;
        }
        let folder_id = self
            .selected_note_folder_id
            .clone()
            .unwrap_or_else(|| "0".to_owned());
        let existing_note = self.selected_note_id.as_ref().and_then(|id| {
            if id == "__new__" {
                None
            } else {
                self.cloud_snapshot
                    .notes
                    .iter()
                    .find(|n| &n.sync_id == id)
                    .cloned()
            }
        });
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        if let Some(ref existing) = existing_note {
                            mc.update_note(existing, &subject, &content, &existing.folder_id)
                                .await
                        } else {
                            mc.create_note(&subject, &content, &folder_id).await
                        }
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(saved) = res {
                    let sid = saved.sync_id.clone();
                    if let Some(slot) = this
                        .cloud_snapshot
                        .notes
                        .iter_mut()
                        .find(|n| n.sync_id == sid)
                    {
                        *slot = saved;
                    } else {
                        this.cloud_snapshot.notes.insert(0, saved);
                    }
                    save_cached_cloud_snapshot(&this.cloud_snapshot);
                    this.show_toast("已自动保存笔记修改", cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn sync_cloud_all(&mut self, cx: &mut Context<Self>) {
        if self.cloud_syncing {
            return;
        }
        self.flush_dirty_note_if_needed(cx);
        self.cloud_syncing = true;
        self.cloud_error = None;
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move { mc.sync_all_snapshot(16).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.cloud_syncing = false;
                match res {
                    Ok(snap) => {
                        let had_selection = this.selected_note_id.is_some();
                        this.cloud_snapshot = snap;
                        if !had_selection {
                            if let Some(first) = this.cloud_snapshot.notes.first().cloned() {
                                this.selected_note_id = Some(first.sync_id);
                                this.set_note_inputs_programmatically(
                                    first.subject,
                                    first.content,
                                    false,
                                    cx,
                                );
                            }
                        }
                        if this.selected_cloud_find_fid.is_none() {
                            this.selected_cloud_find_fid =
                                this.cloud_snapshot.find_devices.first().map(|d| d.fid.clone());
                        }
                        this.show_toast("已同步小米云服务数据", cx);
                    }
                    Err(err) => {
                        let msg = format!("{err}");
                        this.cloud_error = Some(msg.clone());
                        this.show_toast(format!("云服务同步失败：{msg}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn select_cloud_note(&mut self, note_id: Option<String>, cx: &mut Context<Self>) {
        if self.selected_note_id != note_id {
            self.flush_dirty_note_if_needed(cx);
        }
        self.confirm_token = None;
        reset_scroll("official-note-doc-scroll");
        self.selected_note_id = note_id.clone();
        let in_trash = self.note_trash_mode;
        if let Some(ref id) = note_id {
            if id == "__new__" {
                self.set_note_inputs_programmatically(String::new(), String::new(), false, cx);
            } else if let Some(note) = self
                .cloud_snapshot
                .notes
                .iter()
                .find(|n| &n.sync_id == id)
                .or_else(|| {
                    self.cloud_snapshot
                        .deleted_notes
                        .iter()
                        .find(|n| &n.sync_id == id)
                })
                .cloned()
            {
                self.set_note_inputs_programmatically(note.subject, note.content, in_trash, cx);
            }
        } else {
            self.set_note_inputs_programmatically(String::new(), String::new(), in_trash, cx);
        }
        cx.notify();
    }

    pub(crate) fn save_current_cloud_note(&mut self, cx: &mut Context<Self>) {
        if self.note_saving || self.note_trash_mode {
            return;
        }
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
        let existing_note = self.selected_note_id.as_ref().and_then(|id| {
            if id == "__new__" {
                None
            } else {
                self.cloud_snapshot
                    .notes
                    .iter()
                    .find(|n| &n.sync_id == id)
                    .cloned()
            }
        });

        self.note_saving = true;
        cx.notify();
        let client = self.client.clone();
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
                this.note_saving = false;
                match res {
                    Ok(saved) => {
                        let sid = saved.sync_id.clone();
                        if let Some(slot) = this
                            .cloud_snapshot
                            .notes
                            .iter_mut()
                            .find(|n| n.sync_id == sid)
                        {
                            *slot = saved;
                        } else {
                            this.cloud_snapshot.notes.insert(0, saved);
                        }
                        this.selected_note_id = Some(sid);
                        this.note_dirty = false;
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("云笔记已保存并同步", cx);
                    }
                    Err(err) => {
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
        self.note_dirty = false;
        let client = self.client.clone();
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
                match res {
                    Ok(()) => {
                        if let Some(pos) = this
                            .cloud_snapshot
                            .notes
                            .iter()
                            .position(|n| n.sync_id == sync_id)
                        {
                            let mut removed = this.cloud_snapshot.notes.remove(pos);
                            removed.deleted_at = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            removed.folder_name = "最近删除".to_owned();
                            this.cloud_snapshot.deleted_notes.insert(0, removed);
                        }
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            let next =
                                this.cloud_snapshot.notes.first().map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client
                        .run_micloud_blocking(|mc| async move { mc.create_note_folder(&name).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(folder) => {
                        this.note_folder_input.update(cx, |i, cx| i.clear(cx));
                        this.selected_note_folder_id = Some(folder.sync_id.clone());
                        this.cloud_snapshot.note_folders.insert(0, folder);
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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
        let client = self.client.clone();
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
                match res {
                    Ok(()) => {
                        this.cloud_snapshot
                            .note_folders
                            .retain(|f| f.sync_id != sync_id);
                        if this.selected_note_folder_id.as_deref() == Some(sync_id.as_str()) {
                            this.selected_note_folder_id = None;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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

    pub(crate) fn select_cloud_todo(
        &mut self,
        item: Option<CloudTodoView>,
        cx: &mut Context<Self>,
    ) {
        self.confirm_token = None;
        if let Some(todo) = item {
            self.selected_todo_id = Some(todo.sync_id);
            let title = todo.title;
            self.todo_edit_input.update(cx, |i, cx| i.set_text(title, cx));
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
            .cloud_snapshot
            .todos
            .iter()
            .find(|t| &t.sync_id == sid)
            .cloned()
        else {
            return;
        };
        let new_title = self.todo_edit_input.read(cx).text().trim().to_owned();
        if new_title.is_empty() {
            self.show_toast("待办内容不能为空", cx);
            return;
        }
        if new_title == existing.title {
            self.show_toast("待办内容未变更", cx);
            return;
        }
        let is_finish = existing.is_finish;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.update_todo(&existing, &new_title, is_finish).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(updated) => {
                        if let Some(slot) = this
                            .cloud_snapshot
                            .todos
                            .iter_mut()
                            .find(|t| t.sync_id == updated.sync_id)
                        {
                            *slot = updated;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("已保存待办修改", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("保存待办失败：{err}"), cx);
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
            self.show_toast("请输入待办事项内容", cx);
            return;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move { mc.create_todo(&title).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(todo) => {
                        this.todo_new_input.update(cx, |i, cx| i.clear(cx));
                        let clone_for_select = todo.clone();
                        this.cloud_snapshot.todos.insert(0, todo);
                        this.select_cloud_todo(Some(clone_for_select), cx);
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("已添加云待办", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("添加云待办失败：{err}"), cx);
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
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.update_todo(&item, &title, next_finish).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(updated) => {
                        if let Some(slot) = this
                            .cloud_snapshot
                            .todos
                            .iter_mut()
                            .find(|t| t.sync_id == updated.sync_id)
                        {
                            *slot = updated;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                    }
                    Err(err) => {
                        this.show_toast(format!("更新待办状态失败：{err}"), cx);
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
        let client = self.client.clone();
        let sid_clone = sync_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.delete_todo(&sid_clone, &e_tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.cloud_snapshot.todos.retain(|t| t.sync_id != sync_id);
                        if this.selected_todo_id.as_deref() == Some(sync_id.as_str()) {
                            this.select_cloud_todo(None, cx);
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("已删除待办事项", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("删除待办失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 返回当前相册子标签/相册筛选条件下正在展示的媒体序列，供灯箱翻页与键盘左右键保持严格一致。
    pub(crate) fn active_gallery_media_list(&self) -> Vec<CloudMediaView> {
        if self.gallery_subtab == CloudGalleryTab::Trash {
            return self.cloud_snapshot.deleted_medias.clone();
        }
        let sel_album = self.selected_album_id.as_deref();
        let only_videos = self.gallery_subtab == CloudGalleryTab::Videos;
        self.cloud_snapshot
            .medias
            .iter()
            .filter(|m| {
                if only_videos && m.media_type != "video" {
                    return false;
                }
                match sel_album {
                    None => true,
                    Some("100") => m.media_type == "video",
                    Some(aid) => m.group_id == aid,
                }
            })
            .cloned()
            .collect()
    }

    pub(crate) fn step_lightbox_media(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(ref cur_id) = self.lightbox_media_id else {
            return;
        };
        let list = self.active_gallery_media_list();
        let Some(cur_idx) = list.iter().position(|m| &m.file_id == cur_id) else {
            return;
        };
        let next_idx = cur_idx as isize + delta;
        if next_idx >= 0 && (next_idx as usize) < list.len() {
            self.lightbox_media_id = Some(list[next_idx as usize].file_id.clone());
            cx.notify();
        }
    }

    pub(crate) fn create_cloud_album(&mut self, cx: &mut Context<Self>) {
        let name = self.album_new_input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            self.show_toast("请输入新相册名称", cx);
            return;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move { mc.create_album(&name).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(album) => {
                        this.album_new_input.update(cx, |i, cx| i.clear(cx));
                        this.selected_album_id = Some(album.album_id.clone());
                        this.cloud_snapshot.albums.push(album);
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("已创建云相册", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("创建云相册失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_cloud_album(
        &mut self,
        album_id: String,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let aid_clone = album_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.delete_album(&aid_clone, &tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.cloud_snapshot
                            .albums
                            .retain(|a| a.album_id != album_id);
                        if this.selected_album_id.as_deref() == Some(album_id.as_str()) {
                            this.selected_album_id = None;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("已删除云相册", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("删除云相册失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn download_cloud_media(&mut self, media: CloudMediaView, cx: &mut Context<Self>) {
        if self.gallery_busy_id.is_some() {
            return;
        }
        let file_id = media.file_id.clone();
        let file_name = media.file_name.clone();
        let file_size = media.size;
        self.gallery_busy_id = Some(file_id.clone());
        let save_dir = PathBuf::from(&self.snapshot.mishare_save_dir);
        let client = self.client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.download_media(&media, &save_dir).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.gallery_busy_id = None;
                match res {
                    Ok(dest) => {
                        if let Some(slot) = this
                            .cloud_snapshot
                            .medias
                            .iter_mut()
                            .find(|m| m.file_id == file_id)
                        {
                            slot.local_download_path = Some(dest.clone());
                        }
                        this.cloud_snapshot.transfers.insert(
                            0,
                            CloudTransferTaskView {
                                task_id: format!("dl-{file_id}"),
                                file_name,
                                size: file_size,
                                is_upload: false,
                                status: "completed".to_owned(),
                                finished_at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0),
                                local_path: Some(dest.clone()),
                            },
                        );
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast(format!("下载完成：{}", dest.display()), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("下载失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_cloud_media(
        &mut self,
        file_id: String,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let fid_clone = file_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.delete_media(&fid_clone, &tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        let active_list = this.active_gallery_media_list();
                        let fallback_next = active_list
                            .iter()
                            .position(|m| m.file_id == file_id)
                            .and_then(|idx| {
                                active_list
                                    .get(idx + 1)
                                    .or_else(|| idx.checked_sub(1).and_then(|p| active_list.get(p)))
                            })
                            .map(|m| m.file_id.clone());
                        if let Some(pos) = this
                            .cloud_snapshot
                            .medias
                            .iter()
                            .position(|m| m.file_id == file_id)
                        {
                            let mut removed = this.cloud_snapshot.medias.remove(pos);
                            removed.delete_time = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            this.cloud_snapshot.deleted_medias.insert(0, removed);
                        }
                        if this.lightbox_media_id.as_deref() == Some(file_id.as_str()) {
                            this.lightbox_media_id = fallback_next;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("删除成功，已移入「最近删除」", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("删除失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn recover_cloud_media(
        &mut self,
        file_id: String,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let fid_clone = file_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.recover_media(&fid_clone, &tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        if let Some(pos) = this
                            .cloud_snapshot
                            .deleted_medias
                            .iter()
                            .position(|m| m.file_id == file_id)
                        {
                            let mut recovered = this.cloud_snapshot.deleted_medias.remove(pos);
                            recovered.delete_time = 0;
                            this.cloud_snapshot.medias.insert(0, recovered);
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast("恢复完成", cx);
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

    pub(crate) fn purge_cloud_media(
        &mut self,
        file_id: String,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let fid_clone = file_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.purge_media(&fid_clone, &tag).await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.cloud_snapshot
                            .deleted_medias
                            .retain(|m| m.file_id != file_id);
                        if this.lightbox_media_id.as_deref() == Some(file_id.as_str()) {
                            this.lightbox_media_id = None;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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

    pub(crate) fn restore_cloud_note(&mut self, sync_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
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
                match res {
                    Ok(()) => {
                        if let Some(pos) = this
                            .cloud_snapshot
                            .deleted_notes
                            .iter()
                            .position(|n| n.sync_id == sync_id)
                        {
                            let mut restored = this.cloud_snapshot.deleted_notes.remove(pos);
                            restored.deleted_at = 0;
                            this.cloud_snapshot.notes.insert(0, restored);
                        }
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            let next = this
                                .cloud_snapshot
                                .deleted_notes
                                .first()
                                .map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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
        let client = self.client.clone();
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
                match res {
                    Ok(()) => {
                        this.cloud_snapshot
                            .deleted_notes
                            .retain(|n| n.sync_id != sync_id);
                        if this.selected_note_id.as_deref() == Some(sync_id.as_str()) {
                            let next = this
                                .cloud_snapshot
                                .deleted_notes
                                .first()
                                .map(|n| n.sync_id.clone());
                            this.select_cloud_note(next, cx);
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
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

    pub(crate) fn append_cloud_note_markdown(
        &mut self,
        snippet: &str,
        cx: &mut Context<Self>,
    ) {
        if self.note_trash_mode {
            return;
        }
        let cur = self.note_body_input.read(cx).text();
        let next = if cur.is_empty() || cur.ends_with('\n') {
            format!("{cur}{snippet}")
        } else {
            format!("{cur}\n{snippet}")
        };
        self.note_body_input.update(cx, |i, cx| i.set_text(next, cx));
        self.note_dirty = true;
        cx.notify();
    }

    pub(crate) fn prompt_and_upload_cloud_media(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("上传到小米云相册".into()),
        });
        let group_id = self
            .selected_album_id
            .clone()
            .filter(|id| id != "100")
            .unwrap_or_else(|| "1".to_owned());
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.busy_message =
                    Some(format!("开始上传 {} 个文件，可到「传输列表」查看进度…", paths.len()));
                cx.notify();
            });
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        let mut uploaded_tasks = Vec::new();
                        for p in &paths {
                            let fname = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("upload.jpg")
                                .to_owned();
                            let fsize = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                            let fid = mc.upload_media(p, &group_id).await?;
                            uploaded_tasks.push(CloudTransferTaskView {
                                task_id: format!("up-{fid}"),
                                file_name: fname,
                                size: fsize,
                                is_upload: true,
                                status: "completed".to_owned(),
                                finished_at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0),
                                local_path: Some(p.clone()),
                            });
                        }
                        let (albums, mut medias) = mc.list_gallery(3).await?;
                        mc.prefetch_media_thumbnails(&mut medias, 12).await;
                        Ok((uploaded_tasks, albums, medias))
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy_message = None;
                match res {
                    Ok((tasks, albums, medias)) => {
                        let count = tasks.len();
                        for t in tasks {
                            this.cloud_snapshot.transfers.insert(0, t);
                        }
                        this.cloud_snapshot.albums = albums;
                        this.cloud_snapshot.medias = medias;
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast(format!("上传完成 ({count} 个文件)"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("上传失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_cloud_find_command(
        &mut self,
        dev: CloudFindDeviceView,
        cmd: i32,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let name = dev.display_name.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.send_find_device_command(
                            &dev.user_id,
                            &dev.fid,
                            dev.default_component_id,
                            cmd,
                        )
                        .await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.show_toast(format!("已向「{name}」发送{label}指令"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("发送{label}指令失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_cloud_find_device(
        &mut self,
        dev: CloudFindDeviceView,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let name = dev.display_name.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        if dev.can_locate {
                            let _ = mc
                                .send_find_device_command(
                                    &dev.user_id,
                                    &dev.fid,
                                    dev.default_component_id,
                                    FIND_CMD_LOCATE,
                                )
                                .await;
                        }
                        mc.get_find_device_status(&dev.user_id, &dev.fid, true)
                            .await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(updated) => {
                        if let Some(slot) = this
                            .cloud_snapshot
                            .find_devices
                            .iter_mut()
                            .find(|d| d.fid == updated.fid)
                        {
                            *slot = updated;
                        }
                        save_cached_cloud_snapshot(&this.cloud_snapshot);
                        this.show_toast(format!("已刷新「{name}」定位与电量状态"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("刷新「{name}」状态失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
