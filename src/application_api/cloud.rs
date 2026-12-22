//! 云请求绑定发起时的账号和凭据代次。即使重新登录同一个账号，旧请求也不能写回。

use super::{
    client::CloudApi, map_tiles::TileCache, AppClient, AppError, AppResult, CloudSnapshot,
};
use crate::services::micloud::{
    self, CloudAlbumView, CloudFindDeviceView, CloudMediaView, CloudNoteFolderView, CloudNoteView,
    CloudTodoView, CloudTransferTaskView, MiCloudAccountClient,
};
use std::{future::Future, path::PathBuf, sync::Arc};

#[derive(Clone, Copy)]
pub(crate) enum FindCommand {
    Ring,
    StopRing,
}

#[derive(Clone)]
pub(crate) struct CloudSession {
    client: AppClient,
    generation: u64,
    uid: String,
}

impl CloudApi<'_> {
    pub(crate) fn session(&self, uid: &str) -> CloudSession {
        CloudSession {
            client: self.0.clone(),
            generation: self.0.account().generation(),
            uid: uid.into(),
        }
    }

    pub(crate) fn load_snapshot(&self, uid: &str) -> Option<CloudSnapshot> {
        micloud::load_cached_cloud_snapshot(&self.0.runtime.config.data_dir, uid)
    }

    pub(crate) fn map_tile_cache(&self) -> Arc<TileCache> {
        Arc::new(TileCache::new(
            self.0.runtime.config.data_dir.join("map_tiles"),
        ))
    }
}

impl CloudSession {
    pub(crate) fn is_current(&self) -> bool {
        let rt = &self.client.runtime;
        !rt.is_closed()
            && rt
                .current_credential()
                .is_some_and(|cred| cred.user_id == self.uid)
            && self.generation == rt.account_session_generation()
    }

    /// 后台写入与退登共用账号锁。在锁内检查提交序号，避免晚调度的旧快照覆盖新内容。
    pub(crate) fn save_snapshot(&self, snapshot: Arc<CloudSnapshot>) {
        use std::sync::atomic::Ordering;
        if snapshot.user_id != self.uid || !self.is_current() {
            return;
        }
        let rt = self.client.runtime.clone();
        let generation = self.generation;
        let writes = self.client.cloud_write.clone();
        let previous = writes.fetch_add(1, Ordering::AcqRel);
        crate::host::async_rt::shared_runtime().spawn_blocking(move || {
            rt.with_account_cache_write_for_generation(&snapshot.user_id, generation, || {
                if writes.load(Ordering::Acquire) == previous.wrapping_add(1) {
                    micloud::save_cached_cloud_snapshot(&rt.config.data_dir, &snapshot);
                }
            });
        });
    }

    fn authenticated(&self) -> AppResult<MiCloudAccountClient> {
        let rt = self.client.active_runtime()?;
        let cred = rt.current_credential().ok_or(AppError::NotLoggedIn)?;
        if cred.user_id != self.uid || self.generation != rt.account_session_generation() {
            return Err(AppError::Cancelled);
        }
        let token = cred
            .pass_token
            .filter(|s| !s.trim().is_empty())
            .ok_or(AppError::NotLoggedIn)?;
        let owner = Arc::downgrade(rt);
        let uid = self.uid.clone();
        let generation = self.generation;
        Ok(MiCloudAccountClient::new(
            cred.user_id,
            token,
            cred.c_user_id,
            rt.config.data_dir.clone(),
        )
        .with_cache_gate(Arc::new(move |write| {
            owner.upgrade().is_some_and(|rt| {
                rt.with_account_cache_write_for_generation(&uid, generation, write)
            })
        })))
    }

    /// 异步调用通过共享 Tokio 执行器运行，完成时再校验账号。
    async fn run<T, F, Fut>(&self, f: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(MiCloudAccountClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let result = crate::host::async_rt::spawn(f(self.authenticated()?))
            .await
            .map_err(|_| AppError::Internal("cloud_worker".into()))?;
        if !self.is_current() {
            return Err(AppError::Cancelled);
        }
        Ok(result?)
    }

    pub(crate) async fn sync(&self, previous: CloudSnapshot) -> AppResult<CloudSnapshot> {
        self.run(|mc| async move { mc.sync_all_snapshot(16, previous).await })
            .await
    }

    pub(crate) async fn send_find_command(
        &self,
        device: CloudFindDeviceView,
        command: FindCommand,
    ) -> AppResult<()> {
        let cmd = match command {
            FindCommand::Ring => micloud::FIND_CMD_RING,
            FindCommand::StopRing => micloud::FIND_CMD_STOP_RING,
        };
        self.run(|mc| async move {
            mc.send_find_device_command(
                &device.user_id,
                &device.fid,
                device.default_component_id,
                cmd,
            )
            .await
        })
        .await
    }

    /// 定位指令不可用时仍可读取设备最后上报的电量和位置。
    pub(crate) async fn refresh_find_device(
        &self,
        device: CloudFindDeviceView,
    ) -> AppResult<CloudFindDeviceView> {
        self.run(|mc| async move {
            if device.can_locate {
                let _ = mc
                    .send_find_device_command(
                        &device.user_id,
                        &device.fid,
                        device.default_component_id,
                        micloud::FIND_CMD_LOCATE,
                    )
                    .await;
            }
            mc.get_find_device_status(&device.user_id, &device.fid, true)
                .await
        })
        .await
    }

    pub(crate) async fn save_note(
        &self,
        existing: Option<CloudNoteView>,
        subject: String,
        content: String,
        folder_id: String,
    ) -> AppResult<CloudNoteView> {
        self.run(|mc| async move {
            match existing {
                Some(note) => {
                    mc.update_note(&note, &subject, &content, &note.folder_id)
                        .await
                }
                None => mc.create_note(&subject, &content, &folder_id).await,
            }
        })
        .await
    }

    pub(crate) async fn update_todo(
        &self,
        item: CloudTodoView,
        title: String,
        done: bool,
    ) -> AppResult<CloudTodoView> {
        self.run(|mc| async move { mc.update_todo(&item, &title, done).await })
            .await
    }

    pub(crate) async fn download_media(
        &self,
        media: CloudMediaView,
        dir: PathBuf,
    ) -> AppResult<(PathBuf, CloudTransferTaskView)> {
        self.run(|mc| async move {
            let path = mc.download_media(&media, &dir).await?;
            Ok((
                path.clone(),
                CloudTransferTaskView {
                    task_id: format!("dl-{}", media.file_id),
                    file_name: media.file_name,
                    size: media.size,
                    is_upload: false,
                    status: "completed".into(),
                    finished_at: chrono::Utc::now().timestamp_millis(),
                    local_path: Some(path),
                },
            ))
        })
        .await
    }

    pub(crate) async fn upload_media(
        &self,
        paths: Vec<PathBuf>,
        album_id: String,
    ) -> AppResult<(
        Vec<CloudTransferTaskView>,
        Vec<CloudAlbumView>,
        Vec<CloudMediaView>,
    )> {
        let session = self.clone();
        self.run(|mc| async move {
            let mut tasks = Vec::new();
            for path in paths {
                if !session.is_current() {
                    return Err(AppError::Cancelled.into());
                }
                let fid = mc.upload_media(&path, &album_id).await?;
                tasks.push(CloudTransferTaskView {
                    task_id: format!("up-{fid}"),
                    file_name: path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("upload.jpg")
                        .into(),
                    size: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                    is_upload: true,
                    status: "completed".into(),
                    finished_at: chrono::Utc::now().timestamp_millis(),
                    local_path: Some(path),
                });
            }
            let (albums, mut media) = mc.list_gallery(3).await?;
            mc.prefetch_media_thumbnails(&mut media, 12).await;
            Ok((tasks, albums, media))
        })
        .await
    }
}

// 简单命令统一在账号代次检查内执行，不向页面交出云客户端。
macro_rules! cloud_commands {
    ($($name:ident($($arg:ident),+) -> $result:ty;)+) => {
        impl CloudSession {
            $(pub(crate) async fn $name(&self, $($arg: String),+) -> AppResult<$result> {
                self.run(|mc| async move { mc.$name($(&$arg),+).await }).await
            })+
        }
    };
}

cloud_commands! {
    create_album(name) -> CloudAlbumView;
    delete_album(id, tag) -> ();
    delete_media(id, tag) -> ();
    recover_media(id, tag) -> ();
    purge_media(id, tag) -> ();
    get_note_detail(id) -> CloudNoteView;
    delete_note_or_folder(id, tag) -> ();
    create_note_folder(name) -> CloudNoteFolderView;
    restore_note(id) -> ();
    purge_note_or_folder(id, tag) -> ();
    create_todo(title) -> CloudTodoView;
    delete_todo(id, tag) -> ();
}
