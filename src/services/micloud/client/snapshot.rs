//! 云空间配额、并发快照同步与局部失败合并。

use super::*;

impl MiCloudAccountClient {
    pub async fn fetch_quota(&self) -> anyhow::Result<CloudQuotaView> {
        let mut out = CloudQuotaView::default();
        if let Ok(reloc) = self
            .micloud_request(
                "GET",
                HOST_RELOCATION,
                "/mic/redirect/v1/user/relocation",
                &BTreeMap::new(),
            )
            .await
        {
            out.dc = reloc
                .get("DC")
                .and_then(Value::as_str)
                .unwrap_or("CN")
                .to_string();
        }
        let data = self
            .micloud_request(
                "GET",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/quota",
                &BTreeMap::new(),
            )
            .await?;
        out.total_bytes = data
            .get("Total")
            .or_else(|| data.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.used_bytes = data
            .get("Used")
            .or_else(|| data.get("used"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.gallery_used_bytes = data
            .get("GalleryUsed")
            .or_else(|| data.get("galleryUsed"))
            .or_else(|| data.get("ImageUsed"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(out)
    }

    /// 一键同步云服务快照；失败模块保留旧缓存，由调用方在确认账号会话后落盘。
    pub async fn sync_all_snapshot(
        &self,
        prefetch_thumbs: usize,
        mut previous: CloudSnapshot,
    ) -> anyhow::Result<CloudSnapshot> {
        if previous.user_id != self.user_id {
            previous = CloudSnapshot::default();
        }
        let (quota_res, find_res, todo_res, note_res, del_note_res, gallery_res, del_gallery_res) = tokio::join!(
            self.fetch_quota(),
            self.list_find_devices(),
            self.list_todos(),
            self.list_notes_and_folders(),
            self.list_deleted_notes(),
            self.list_gallery(5),
            self.list_deleted_gallery(),
        );

        let mut errors = Vec::new();
        let quota = keep_previous_on_error(
            quota_res,
            std::mem::take(&mut previous.quota),
            "云空间配额",
            1,
            &mut errors,
        );
        let find_devices = keep_previous_on_error(
            find_res,
            std::mem::take(&mut previous.find_devices),
            "查找设备",
            2,
            &mut errors,
        );
        let todos = keep_previous_on_error(
            todo_res,
            std::mem::take(&mut previous.todos),
            "待办",
            3,
            &mut errors,
        );
        let (note_folders, notes) = keep_previous_on_error(
            note_res,
            (
                std::mem::take(&mut previous.note_folders),
                std::mem::take(&mut previous.notes),
            ),
            "笔记",
            4,
            &mut errors,
        );
        let deleted_notes = keep_previous_on_error(
            del_note_res,
            std::mem::take(&mut previous.deleted_notes),
            "已删除笔记",
            5,
            &mut errors,
        );
        let (albums, mut medias) = keep_previous_on_error(
            gallery_res,
            (
                std::mem::take(&mut previous.albums),
                std::mem::take(&mut previous.medias),
            ),
            "相册",
            6,
            &mut errors,
        );
        let mut deleted_medias = keep_previous_on_error(
            del_gallery_res,
            std::mem::take(&mut previous.deleted_medias),
            "已删除相册",
            7,
            &mut errors,
        );
        if errors.len() == 7 {
            anyhow::bail!("全部云服务同步失败：{}", errors.join("；"));
        }

        if prefetch_thumbs > 0 {
            if !medias.is_empty() {
                self.prefetch_media_thumbnails(&mut medias, prefetch_thumbs)
                    .await;
            }
            if !deleted_medias.is_empty() {
                self.prefetch_media_thumbnails(&mut deleted_medias, 8).await;
            }
        }

        let snap = CloudSnapshot {
            user_id: self.user_id.clone(),
            synced_at_ms: now_ms(),
            e2ee_enabled: self.e2ee_enabled.load(std::sync::atomic::Ordering::Relaxed),
            quota,
            find_devices,
            todos,
            note_folders,
            notes,
            albums,
            medias,
            deleted_notes,
            deleted_medias,
            transfers: previous.transfers,
            sync_errors: errors,
        };
        Ok(snap)
    }
}

/// 单模块同步失败时保留旧快照，并向脱敏日志记录稳定的错误分类码与模块序号（`1..=7`）。
pub(super) fn keep_previous_on_error<T>(
    result: anyhow::Result<T>,
    previous: T,
    module: &str,
    module_ordinal: u64,
    errors: &mut Vec<String>,
) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            let reason_code = request::classify_cloud_error(&error).as_log_code();
            tracing::warn!(
                code = reason_code,
                count = module_ordinal,
                %error,
                module,
                "云服务模块同步失败，保留已有快照"
            );
            errors.push(module.to_owned());
            previous
        }
    }
}
