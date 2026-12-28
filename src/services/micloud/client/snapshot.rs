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
        let (
            quota_res,
            find_res,
            todo_res,
            note_res,
            del_note_res,
            mut gallery_res,
            mut del_gallery_res,
        ) = tokio::join!(
            self.fetch_quota(),
            self.list_find_devices(),
            self.list_todos(),
            self.list_notes_and_folders(),
            self.list_deleted_notes(),
            self.list_gallery(5),
            self.list_deleted_gallery(),
        );

        let protected = self.request_protected();
        let scope = match self.checked_keys() {
            Ok(Some(keys)) => CloudContentScope::Authorized(keys.authorization_id),
            Ok(None) => CloudContentScope::Plain,
            Err(_) => CloudContentScope::Locked,
        };
        let previous_scope = previous.content_scope();
        let mut errors = CloudSyncErrors::default();
        let todos_loaded = todo_res.is_ok();
        let notes_loaded = note_res.is_ok() && del_note_res.is_ok();
        let gallery_loaded = gallery_res.is_ok();
        let deleted_gallery_loaded = del_gallery_res.is_ok();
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
        let retained_non_content = errors.retained_cache;
        // 查询失败时将旧快照与并行分支的结果分开，发布前只允许恢复原有的普通缓存。
        let fallback = if scope == CloudContentScope::Locked {
            Some(std::mem::take(&mut previous))
        } else {
            if previous_scope != scope {
                previous.clear_content();
            }
            None
        };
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
        if protected && prefetch_thumbs > 0 {
            if let Ok((_, media)) = &mut gallery_res {
                thumbnails::reuse_previews(&previous.medias, media, prefetch_thumbs);
            }
            if let Ok(media) = &mut del_gallery_res {
                thumbnails::reuse_previews(&previous.deleted_medias, media, 8);
            }
        }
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

        let mut snap = CloudSnapshot {
            user_id: self.user_id.clone(),
            synced_at_ms: now_ms(),
            e2ee_enabled: protected || !errors.e2ee_modules.is_empty(),
            authorization_id: None,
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
        if self.validate_snapshot(&mut snap) {
            finish_todos(todos_loaded);
            finish_notes(notes_loaded);
            finish_gallery(gallery_loaded && deleted_gallery_loaded);
        } else {
            snap.sync_errors.retained_cache = retained_non_content;
            if let Some(previous) = fallback {
                self.retain_plain_cache(&mut snap, previous)?;
            }
        }
        let errors = &snap.sync_errors;
        // 返回整轮错误会让界面继续使用旧快照。只有可读范围未变化时才能这样保留旧数据。
        if errors.modules.len() == 7
            && snap.content_scope() != CloudContentScope::Locked
            && snap.content_scope() == previous_scope
        {
            anyhow::bail!("全部云服务同步失败：{}", errors.modules.join("；"));
        }
        Ok(snap)
    }

    /// Unknown 只表示本次查询没有结论，不能用它恢复写权限，也不能复用受保护的内容。
    fn retain_plain_cache(
        &self,
        snap: &mut CloudSnapshot,
        previous: CloudSnapshot,
    ) -> anyhow::Result<()> {
        if !matches!(
            self.content_state.get().map(|s| s.as_ref()),
            Some(e2ee::State::Unknown)
        ) || snap.content_scope() != CloudContentScope::Plain
            || self.request_protected()
        {
            return Ok(());
        }
        self.check_account()?;
        snap.sync_errors.content_unconfirmed = true;
        if previous.user_id != self.user_id || cache::protected_content(&previous) {
            return Ok(());
        }
        snap.sync_errors.retained_cache |= !previous.notes.is_empty()
            || !previous.note_folders.is_empty()
            || !previous.deleted_notes.is_empty()
            || !previous.todos.is_empty()
            || !previous.albums.is_empty()
            || !previous.medias.is_empty()
            || !previous.deleted_medias.is_empty()
            || !previous.transfers.is_empty();
        *snap = CloudSnapshot {
            synced_at_ms: snap.synced_at_ms,
            quota: std::mem::take(&mut snap.quota),
            find_devices: std::mem::take(&mut snap.find_devices),
            sync_errors: std::mem::take(&mut snap.sync_errors),
            ..previous
        };
        Ok(())
    }

    /// 查找设备与缩略图都可能晚于正文返回。即使共享状态已切回普通模式，也必须复核原请求。
    pub(super) fn validate_snapshot(&self, snap: &mut CloudSnapshot) -> bool {
        let keys = self.checked_keys();
        if !snap.sync_errors.e2ee_modules.is_empty()
            || keys.as_ref().is_err_and(|e| cloud_e2ee_notice(e).is_some())
        {
            snap.lock_content();
            return false;
        }
        let Ok(keys) = keys else {
            snap.e2ee_enabled |= self.request_protected();
            snap.authorization_id = None;
            snap.clear_content();
            return false;
        };
        snap.e2ee_enabled |= keys.is_some();
        snap.authorization_id = keys.map(|k| k.authorization_id);
        true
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
    fn unconfirmed_status_preserves_only_same_account_plain_cache() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let uid = "example-offline-user";
        let client =
            MiCloudAccountClient::new(uid.into(), String::new(), String::new(), dir.path().into());
        assert!(client.content_state.set(Default::default()).is_ok());
        let mut previous = CloudSnapshot {
            user_id: uid.into(),
            ..Default::default()
        };
        previous.notes.push(Default::default());
        previous.transfers.push(Default::default());
        save_cached_cloud_snapshot(dir.path(), &previous);
        let mut snap = CloudSnapshot {
            user_id: uid.into(),
            ..Default::default()
        };
        snap.quota.total_bytes = 100;
        snap.notes.push(CloudNoteView {
            content: "本轮结果".into(),
            ..Default::default()
        });
        assert!(!client.validate_snapshot(&mut snap));
        assert!(snap.notes.is_empty());
        client.retain_plain_cache(&mut snap, previous.clone())?;
        assert_eq!(snap.notes, previous.notes);
        assert_eq!(snap.transfers, previous.transfers);
        assert_eq!(snap.quota.total_bytes, 100);
        assert!(snap.sync_errors.retained_cache);
        assert!(client.checked_keys().is_err());

        // 读盘比同步晚时，跨 IPC 返回的空结果也不能覆盖磁盘。
        let mut empty = CloudSnapshot {
            user_id: uid.into(),
            ..Default::default()
        };
        client.retain_plain_cache(&mut empty, CloudSnapshot::default())?;
        let wire = serde_json::to_vec(&empty)?;
        save_cached_cloud_snapshot(dir.path(), &serde_json::from_slice(&wire)?);
        assert_eq!(
            load_cached_cloud_snapshot(dir.path(), uid).unwrap(),
            previous
        );
        previous.e2ee_enabled = true;
        previous.authorization_id = Some(7);
        client.retain_plain_cache(&mut empty, previous.clone())?;
        assert!(empty.notes.is_empty() && empty.transfers.is_empty());
        previous.e2ee_enabled = false;
        previous.authorization_id = None;
        previous.user_id = "example-other-user".into();
        client.retain_plain_cache(&mut empty, previous)?;
        assert!(empty.notes.is_empty() && empty.transfers.is_empty());
        Ok(())
    }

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
