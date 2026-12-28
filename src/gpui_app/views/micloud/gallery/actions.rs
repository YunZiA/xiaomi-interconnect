//! 云相册、媒体和上传下载动作。

use super::CloudGalleryView;
use crate::application_api::CloudMediaView;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{Context, PathPromptOptions};
use std::path::PathBuf;

impl CloudGalleryView {
    pub(crate) fn step_lightbox_media(&mut self, delta: isize, cx: &mut Context<Self>) {
        let snapshot = self.cloud_snapshot(cx);
        self.refresh_index(&snapshot);
        let Some(ref cur_id) = self.lightbox_media_id else {
            return;
        };
        if let Some(next) = self.index.media(&snapshot, cur_id, delta) {
            self.lightbox_media_id = Some(next.file_id.clone());
            cx.notify();
        }
    }

    pub(crate) fn create_cloud_album(&mut self, cx: &mut Context<Self>) {
        let name = self.album_new_input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            self.show_toast(tr("请输入新相册名称", "Please enter an album name"), cx);
            return;
        }
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.create_album(name).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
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
                        this.show_toast(tr("已创建云相册", "Album created"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("创建云相册失败：{err}"),
                                Locale::EnUs => format!("Failed to create album: {err}"),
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
            let res = client.delete_album(aid_clone, tag).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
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
                        this.show_toast(tr("已删除云相册", "Album deleted"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("删除云相册失败：{err}"),
                                Locale::EnUs => format!("Failed to delete album: {err}"),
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

    pub(crate) fn download_cloud_media(&mut self, media: CloudMediaView, cx: &mut Context<Self>) {
        if self.gallery_busy_id.is_some() {
            return;
        }
        let file_id = media.file_id.clone();
        self.gallery_busy_id = Some(file_id.clone());
        let save_dir = PathBuf::from(&self.snapshot(cx).mishare_save_dir);
        let client = self.cloud_session(cx);
        let session = client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = client.download_media(media, save_dir).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                this.gallery_busy_id = None;
                match res {
                    Ok((dest, task)) => {
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) =
                                snapshot.medias.iter_mut().find(|m| m.file_id == file_id)
                            {
                                slot.local_download_path = Some(dest.clone());
                            }
                        });
                        this.update_cloud(cx, false, |snapshot| {
                            snapshot.transfers.insert(0, task);
                        });
                        this.persist_cloud(cx);
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("下载完成：{}", dest.display()),
                                Locale::EnUs => format!("Downloaded: {}", dest.display()),
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("下载失败：{err}"),
                                Locale::EnUs => format!("Download failed: {err}"),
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
            let res = client.delete_media(fid_clone, tag).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
                match res {
                    Ok(()) => {
                        let snapshot = this.cloud_snapshot(cx);
                        this.refresh_index(&snapshot);
                        let fallback_next = this.index.media(&snapshot, &file_id, 1)
                            .or_else(|| this.index.media(&snapshot, &file_id, -1))
                            .map(|m| m.file_id.clone());
                        drop(snapshot);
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
                        this.show_toast(
                            tr("删除成功，已移入「最近删除」", "Moved to Recently Deleted"),
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("删除失败：{err}"),
                                Locale::EnUs => format!("Delete failed: {err}"),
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
            let res = client.recover_media(fid_clone, tag).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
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
                        this.show_toast(tr("恢复完成", "Restored"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("恢复失败：{err}"),
                                Locale::EnUs => format!("Restore failed: {err}"),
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

    pub(crate) fn purge_cloud_media(
        &mut self,
        file_id: String,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        self.purged_file_ids.push(file_id.clone());
        let client = self.cloud_session(cx);
        let session = client.clone();
        let fid_clone = file_id.clone();
        cx.spawn(async move |this, cx| {
            let res = client.purge_media(fid_clone, tag).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &res, cx) {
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
                        this.show_toast(tr("已永久删除", "Permanently deleted"), cx);
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("永久删除失败：{err}"),
                                Locale::EnUs => format!("Permanent delete failed: {err}"),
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

    pub(super) fn can_upload(&self, cx: &Context<Self>) -> bool {
        self.content_scope != super::CloudContentScope::Locked
            && self.cloud_snapshot(cx).content_scope() == self.content_scope
            && self.busy_message(cx).is_none()
    }

    pub(crate) fn prompt_and_upload_cloud_media(&mut self, cx: &mut Context<Self>) {
        if !self.can_upload(cx) {
            return;
        }
        self.upload_generation = self.upload_generation.wrapping_add(1);
        let generation = self.upload_generation;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr("上传到小米云相册", "Upload to Xiaomi Cloud Photos").into()),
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
            if !session.is_current() {
                return;
            }
            let started = this.update(cx, |this, cx| {
                if generation != this.upload_generation || !this.can_upload(cx) {
                    return false;
                }
                this.set_busy_message(
                    Some(match current_locale() {
                        Locale::ZhCn => format!(
                            "开始上传 {} 个文件，可到「传输列表」查看进度…",
                            paths.len()
                        ),
                        Locale::EnUs => format!(
                            "Uploading {} file(s); check Transfers for progress…",
                            paths.len()
                        ),
                    }),
                    cx,
                );
                cx.notify();
                true
            });
            if !matches!(started, Ok(true)) {
                return;
            }
            let res = client.upload_media(paths, group_id).await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.upload_generation {
                    return;
                }
                this.set_busy_message(None, cx);
                cx.notify();
                if !this.accept_cloud_result(&session, &res, cx) {
                    return;
                }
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
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("上传完成 ({count} 个文件)"),
                                Locale::EnUs => format!("Uploaded {count} file(s)"),
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("上传失败：{err}"),
                                Locale::EnUs => format!("Upload failed: {err}"),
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
