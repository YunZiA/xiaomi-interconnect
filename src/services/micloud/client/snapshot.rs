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
        let finish_todos = self.content_access.todos.begin_sync();
        let finish_notes = self.content_access.notes.begin_sync();
        let finish_gallery = self.content_access.gallery.begin_sync();
        let (quota_res, find_res, todo_res, note_res, del_note_res, gallery_res, del_gallery_res) = tokio::join!(
            self.fetch_quota(),
            self.list_find_devices(),
            self.list_todos(),
            self.list_notes_and_folders(),
            self.list_deleted_notes(),
            self.list_gallery(5),
            self.list_deleted_gallery(),
        );

        let protected = self.content_access.protected();
        if previous.e2ee_enabled != protected || (protected && self.checked_keys().is_err()) {
            previous.clear_content();
        }
        let mut errors = CloudSyncErrors::default();
        let gallery_loaded = gallery_res.is_ok();
        let deleted_gallery_loaded = del_gallery_res.is_ok();
        finish_todos(todo_res.is_ok());
        finish_notes(note_res.is_ok() && del_note_res.is_ok());
        finish_gallery(gallery_loaded && deleted_gallery_loaded);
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
        if errors.modules.len() == 7 && errors.e2ee_modules.is_empty() {
            anyhow::bail!("全部云服务同步失败：{}", errors.modules.join("；"));
        }

        // 失败时沿用的媒体不属于本轮结果，不再拿旧记录向受限接口请求缩略图。
        if prefetch_thumbs > 0 {
            if gallery_loaded && !medias.is_empty() {
                self.prefetch_media_thumbnails(&mut medias, prefetch_thumbs)
                    .await;
            }
            if deleted_gallery_loaded && !deleted_medias.is_empty() {
                self.prefetch_media_thumbnails(&mut deleted_medias, 8).await;
            }
        }

        // 预取也会遇到尚未授权的密钥版本，此时必须展示验证入口。
        let protected = protected || self.content_access.protected();
        if protected
            && errors.e2ee_modules.is_empty()
            && self
                .checked_keys()
                .is_err_and(|e| cloud_e2ee_notice(&e).is_some())
        {
            for name in ["待办", "笔记", "已删除笔记", "相册", "已删除相册"] {
                if !errors.modules.iter().any(|m| m == name) {
                    errors.modules.push(name.into());
                }
                errors.e2ee_modules.push(name.into());
            }
        }
        let mut snap = CloudSnapshot {
            user_id: self.user_id.clone(),
            synced_at_ms: now_ms(),
            e2ee_enabled: protected || !errors.e2ee_modules.is_empty(),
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
        // 并行分支可能在其他模块已解密后撤销授权，不向界面发布这些迟到的明文。
        if snap.e2ee_enabled && self.checked_keys().is_err() {
            snap.clear_content();
        }
        Ok(snap)
    }
}

/// 单模块同步失败时保留旧快照，并向脱敏日志记录稳定的错误分类码与模块序号（`1..=7`）。
pub(super) fn keep_previous_on_error<T: Default + PartialEq>(
    result: anyhow::Result<T>,
    previous: T,
    module: &str,
    module_ordinal: u64,
    errors: &mut CloudSyncErrors,
) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            let reason = request::classify_cloud_error(&error);
            tracing::warn!(
                code = reason.as_log_code(),
                count = module_ordinal,
                "云服务模块同步失败"
            );
            errors.modules.push(module.to_owned());
            if reason == request::CloudSyncReason::E2eeRequired {
                errors.e2ee_modules.push(module.to_owned());
            }
            errors.retained_cache |= previous != T::default();
            previous
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use request::{tagged_cloud_error, CloudSyncReason};

    #[test]
    fn only_failed_modules_with_data_count_as_retained_cache() {
        let mut errors = CloudSyncErrors::default();
        let quota = CloudQuotaView {
            total_bytes: 1024,
            ..Default::default()
        };
        keep_previous_on_error(Ok(quota.clone()), quota, "云空间配额", 1, &mut errors);
        let blocked = tagged_cloud_error(CloudSyncReason::E2eeRequired, "模拟错误");
        let notes = keep_previous_on_error(
            Err(blocked.context("模拟请求上下文")),
            (
                Vec::<CloudNoteFolderView>::new(),
                Vec::<CloudNoteView>::new(),
            ),
            "笔记",
            4,
            &mut errors,
        );
        assert!(notes.0.is_empty() && notes.1.is_empty());
        assert!(!errors.retained_cache);

        let unsupported = tagged_cloud_error(CloudSyncReason::Unsupported, "模拟状态不匹配");
        assert!(cloud_e2ee_notice(&unsupported).is_none());
        let gallery = keep_previous_on_error(
            Err(unsupported),
            (
                vec![CloudAlbumView::default()],
                Vec::<CloudMediaView>::new(),
            ),
            "相册",
            6,
            &mut errors,
        );
        assert_eq!(gallery.0.len(), 1);
        assert!(errors.retained_cache);
        assert_eq!(errors.modules, ["笔记", "相册"]);
        assert_eq!(errors.e2ee_modules, ["笔记"]);
    }

    #[test]
    fn snapshot_json_preserves_encryption_details_and_reads_legacy_module_lists() {
        let mut snapshot = CloudSnapshot::default();
        snapshot.sync_errors.modules.push("待办".into());
        snapshot.sync_errors.e2ee_modules.push("待办".into());
        snapshot.sync_errors.retained_cache = true;
        let mut wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(wire["sync_errors"], json!(["待办"]));
        assert_eq!(
            serde_json::from_value::<CloudSnapshot>(wire.clone()).unwrap(),
            snapshot
        );

        let legacy = wire.as_object_mut().unwrap();
        legacy.remove("e2ee_modules");
        legacy.remove("retained_cache");
        let old = serde_json::from_value::<CloudSnapshot>(wire).unwrap();
        assert_eq!(old.sync_errors.modules, ["待办"]);
        assert!(old.sync_errors.e2ee_modules.is_empty());
        assert!(!old.sync_errors.retained_cache);
    }
}
