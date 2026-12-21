//! 云相册、媒体和上传下载动作。

use super::CloudGalleryTab;
use super::CloudGalleryView;
use crate::gpui_app::backend::{CloudMediaView, CloudTransferTaskView};
use gpui::{Context, PathPromptOptions};
use std::path::PathBuf;

impl CloudGalleryView {
    /// 返回当前相册子标签/相册筛选条件下正在展示的媒体序列，供灯箱翻页与键盘左右键保持严格一致。
    pub(crate) fn active_gallery_media_list(&self, cx: &gpui::App) -> Vec<CloudMediaView> {
        if self.gallery_subtab == CloudGalleryTab::Trash {
            return self.cloud_snapshot(cx).deleted_medias.clone();
        }
        let sel_album = self.selected_album_id.as_deref();
        let only_videos = self.gallery_subtab == CloudGalleryTab::Videos;
        self.cloud_snapshot(cx)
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
        let list = self.active_gallery_media_list(cx);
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
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move { mc.create_album(&name).await })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(album) => {
                        this.album_create_open = false;
                        this.album_new_input.update(cx, |i, cx| i.clear(cx));
                        this.selected_album_id = Some(album.album_id.clone());
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.albums.push(album);
                        });
                        this.persist_cloud(cx);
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
        let client = self.cloud_session(cx);
        let session = client.clone();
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
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.albums.retain(|a| a.album_id != album_id);
                        });
                        if this.selected_album_id.as_deref() == Some(album_id.as_str()) {
                            this.selected_album_id = None;
                        }
                        this.persist_cloud(cx);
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
        let save_dir = PathBuf::from(&self.snapshot(cx).mishare_save_dir);
        let client = self.cloud_session(cx);
        let session = client.clone();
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
                if !session.cloud_session_is_current() {
                    return;
                }
                this.gallery_busy_id = None;
                match res {
                    Ok(dest) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) =
                                snapshot.medias.iter_mut().find(|m| m.file_id == file_id)
                            {
                                slot.local_download_path = Some(dest.clone());
                            }
                        });
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.transfers.insert(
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
                        });
                        this.persist_cloud(cx);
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
        let client = self.cloud_session(cx);
        let session = client.clone();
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
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        let active_list = this.active_gallery_media_list(cx);
                        let fallback_next = active_list
                            .iter()
                            .position(|m| m.file_id == file_id)
                            .and_then(|idx| {
                                active_list
                                    .get(idx + 1)
                                    .or_else(|| idx.checked_sub(1).and_then(|p| active_list.get(p)))
                            })
                            .map(|m| m.file_id.clone());
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(pos) =
                                snapshot.medias.iter().position(|m| m.file_id == file_id)
                            {
                                let mut removed = snapshot.medias.remove(pos);
                                removed.delete_time = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                snapshot.deleted_medias.insert(0, removed);
                            }
                        });
                        if this.lightbox_media_id.as_deref() == Some(file_id.as_str()) {
                            this.lightbox_media_id = fallback_next;
                        }
                        this.persist_cloud(cx);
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
        let client = self.cloud_session(cx);
        let session = client.clone();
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
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(pos) = snapshot
                                .deleted_medias
                                .iter()
                                .position(|m| m.file_id == file_id)
                            {
                                let mut recovered = snapshot.deleted_medias.remove(pos);
                                recovered.delete_time = 0;
                                snapshot.medias.insert(0, recovered);
                            }
                        });
                        this.persist_cloud(cx);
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
        let client = self.cloud_session(cx);
        let session = client.clone();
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
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.deleted_medias.retain(|m| m.file_id != file_id);
                        });
                        if this.lightbox_media_id.as_deref() == Some(file_id.as_str()) {
                            this.lightbox_media_id = None;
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
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            if !session.cloud_session_is_current() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.set_busy_message(
                    Some(format!(
                        "开始上传 {} 个文件，可到「传输列表」查看进度…",
                        paths.len()
                    )),
                    cx,
                );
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
                if !session.cloud_session_is_current() {
                    return;
                }
                this.set_busy_message(None, cx);
                match res {
                    Ok((tasks, albums, medias)) => {
                        let count = tasks.len();
                        for t in tasks {
                            this.update_cloud(cx, false, |snapshot| {
                                snapshot.transfers.insert(0, t);
                            });
                        }
                        this.update_cloud(cx, false, |snapshot| snapshot.albums = albums);
                        this.update_cloud(cx, false, |snapshot| snapshot.medias = medias);
                        this.persist_cloud(cx);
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
}
