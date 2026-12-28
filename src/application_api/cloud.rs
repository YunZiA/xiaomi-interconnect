//! 云请求绑定发起时的账号和凭据代次。即使重新登录同一个账号，旧请求也不能写回。

use super::{
    client::{ClientBackend, CloudApi},
    map_tiles::TileCache,
    AppClient, AppError, AppResult, CloudContentScope, CloudSnapshot,
};
use crate::ipc::protocol::{CloudSimpleOp, RpcRequest, RpcResponse};
use crate::services::micloud::{
    self, CloudAlbumView, CloudFindDeviceView, CloudMediaView, CloudNoteFolderView, CloudNoteView,
    CloudTodoView, CloudTransferTaskView, MiCloudAccountClient,
};
use std::{future::Future, path::PathBuf, sync::Arc};

/// 仅在当前账号代次内处理，禁止在 IPC 调试信息中展开验证码。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum CloudAuthorization {
    Send,
    Verify(String),
}

impl std::fmt::Debug for CloudAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Send => "Send",
            Self::Verify(_) => "Verify(***)",
        })
    }
}

impl Drop for CloudAuthorization {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        if let Self::Verify(code) = self {
            code.zeroize();
        }
    }
}

#[test]
fn verification_code_is_redacted_in_ipc_debug_output() {
    let request = RpcRequest::CloudAuthorize {
        uid: "fixture-user".into(),
        generation: 1,
        action: CloudAuthorization::Verify("012345".into()),
    };
    assert!(!format!("{request:?}").contains("012345"));
    let data = serde_json::to_vec(&request).unwrap();
    let decoded: RpcRequest = serde_json::from_slice(&data).unwrap();
    let RpcRequest::CloudAuthorize { action, .. } = decoded else {
        panic!()
    };
    assert!(matches!(&action, CloudAuthorization::Verify(code) if code == "012345"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum FindCommand {
    Ring,
    StopRing,
}

#[derive(Clone)]
pub(crate) struct CloudSession {
    client: AppClient,
    generation: u64,
    uid: String,
    pub(crate) content_scope: CloudContentScope,
}

impl CloudApi<'_> {
    pub(crate) fn session(&self, uid: &str) -> CloudSession {
        self.session_with_generation(uid, self.0.account().generation())
    }

    /// 按调用方指定的账号代次复原云会话，供 IPC 服务端维持跨代防覆盖不变量。
    pub(crate) fn session_with_generation(&self, uid: &str, generation: u64) -> CloudSession {
        CloudSession {
            client: self.0.clone(),
            generation,
            uid: uid.into(),
            content_scope: CloudContentScope::Plain,
        }
    }

    pub(crate) fn load_snapshot(&self, uid: &str) -> Option<CloudSnapshot> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::CloudLoadSnapshot {
                uid: uid.to_owned(),
            }) {
                Ok(RpcResponse::CloudSnapshotOpt(snapshot)) => snapshot,
                _ => None,
            };
        }
        micloud::load_cached_cloud_snapshot(
            &self
                .0
                .runtime()
                .expect("CloudApi::load_snapshot 进程内路径缺少 Runtime")
                .config
                .data_dir,
            uid,
        )
    }

    pub(crate) fn map_tile_cache(&self) -> Arc<TileCache> {
        let data_dir = match &self.0.backend {
            ClientBackend::InProcess(rt) => rt.config.data_dir.as_path(),
            ClientBackend::Ipc(ipc) => ipc.data_dir(),
        };
        Arc::new(TileCache::new(data_dir.join("map_tiles")))
    }
}

impl CloudSession {
    /// 内容请求绑定界面所见的授权代次。同步、验证、配额和查找设备独立于此限制。
    pub(crate) fn with_content_scope(mut self, scope: CloudContentScope) -> Self {
        self.content_scope = scope;
        self
    }

    pub(crate) fn is_current(&self) -> bool {
        match &self.client.backend {
            ClientBackend::InProcess(rt) => {
                !rt.is_closed()
                    && rt
                        .current_credential()
                        .is_some_and(|cred| cred.user_id == self.uid)
                    && self.generation == rt.account_session_generation()
            }
            ClientBackend::Ipc(ipc) => {
                !ipc.is_disconnected()
                    && ipc.current_uid().as_deref() == Some(self.uid.as_str())
                    && self.generation == ipc.account_generation()
            }
        }
    }

    /// 本地业务变更写入缓存。同步失败留下的临时保护标记不会延续到后续已确认变更。
    pub(crate) fn save_snapshot(&self, snapshot: Arc<CloudSnapshot>) {
        self.save_snapshot_inner(snapshot, false);
    }

    /// 写入全量同步结果。状态未知时保留本轮标记，禁止它覆盖尚未读完的旧缓存。
    pub(crate) fn save_snapshot_after_sync(&self, snapshot: Arc<CloudSnapshot>) {
        self.save_snapshot_inner(snapshot, true);
    }

    /// 后台写入与退登共用账号锁。同步分配单调写序号并在锁内严格单调提交，避免乱序旧快照覆盖新内容。
    fn save_snapshot_inner(&self, snapshot: Arc<CloudSnapshot>, preserve_unconfirmed: bool) {
        use std::sync::atomic::Ordering;
        if snapshot.user_id != self.uid || !self.is_current() {
            return;
        }
        let snapshot = if !preserve_unconfirmed && snapshot.sync_errors.content_unconfirmed {
            let mut snapshot = (*snapshot).clone();
            snapshot.sync_errors.content_unconfirmed = false;
            Arc::new(snapshot)
        } else {
            snapshot
        };
        // 受保护快照只需通知后台清理旧缓存，无需为落盘回传解密后的正文和缩略图。
        let snapshot = if snapshot.content_scope() != CloudContentScope::Plain {
            Arc::new(CloudSnapshot {
                user_id: self.uid.clone(),
                e2ee_enabled: true,
                ..Default::default()
            })
        } else {
            snapshot
        };
        let write_seq = self
            .client
            .cloud_write
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if let Some(ipc) = self.client.ipc_client() {
            ipc.send_unawaited(RpcRequest::CloudSaveSnapshot {
                uid: self.uid.clone(),
                generation: self.generation,
                write_seq,
                snapshot: (*snapshot).clone(),
            });
            return;
        }
        let session = self.clone();
        let writer_epoch = self.client.cloud_writer_epoch;
        crate::host::async_rt::shared_runtime().spawn_blocking(crate::host::logging::Trace::inherit(move || {
            session.save_snapshot_with_order(snapshot, writer_epoch, write_seq);
        }));
    }

    /// 按 `(writer_epoch, write_seq)` 严格单调提交云快照缓存，由守护进程 `Runtime` 统一裁决落盘。
    pub(crate) fn save_snapshot_with_order(
        &self,
        snapshot: Arc<CloudSnapshot>,
        writer_epoch: u64,
        write_seq: u64,
    ) {
        if snapshot.user_id != self.uid || !self.is_current() {
            return;
        }
        let Some(rt) = self.client.runtime().cloned() else {
            return;
        };
        rt.commit_cloud_snapshot(
            &snapshot.user_id,
            self.generation,
            writer_epoch,
            write_seq,
            &snapshot,
        );
    }

    fn authenticated(&self) -> AppResult<MiCloudAccountClient> {
        let rt = self.client.active_runtime()?;
        let cred = rt.current_credential().ok_or(AppError::NotLoggedIn)?;
        if cred.user_id != self.uid || self.generation != rt.account_session_generation() {
            return Err(AppError::Cancelled);
        }
        rt.cloud_client_for_generation(&self.uid, self.generation).ok_or(AppError::NotLoggedIn)
    }

    /// 异步调用通过共享 Tokio 执行器运行，完成时再校验账号。
    async fn run<T, F, Fut>(&self, f: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(MiCloudAccountClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let trace = crate::host::logging::Trace::background(crate::host::logging::Operation::Cloud);
        let result = crate::host::async_rt::spawn(trace.scope(f(self.authenticated()?)))
            .await
            .map_err(|_| AppError::Internal("cloud_worker".into()))?;
        if !self.is_current() {
            return Err(AppError::Cancelled);
        }
        if let Err(error) = &result {
            if let Some(message) = micloud::cloud_e2ee_notice(error) {
                return Err(AppError::CloudAuthorizationRequired(message.to_owned()));
            }
            if let Some(message) = micloud::cloud_edit_notice(error) {
                return Err(AppError::PreconditionFailed(message.to_owned()));
            }
        }
        Ok(result?)
    }

    /// 发送和交付都要检查同一次授权，防止旧请求跨越密钥轮换或保护模式切换。
    async fn run_content<T, F, Fut>(&self, f: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(MiCloudAccountClient) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let scope = self.content_scope;
        self.run(move |mc| async move {
            mc.require_content_scope(scope).await?;
            let result = f(mc.clone()).await;
            mc.require_content_scope(scope).await?;
            result
        })
        .await
    }

    /// 发码时返回可提示用户查看的可信设备机型，验证成功后返回空列表。
    pub(crate) async fn authorize(&self, mut action: CloudAuthorization) -> AppResult<Vec<String>> {
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudAuthorize {
                    uid: self.uid.clone(),
                    generation: self.generation,
                    action,
                })
                .await?
            {
                RpcResponse::CloudAuthorized(models) => Ok(models),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.run(|mc| async move {
            match &mut action {
                CloudAuthorization::Send => mc.send_cloud_code().await,
                CloudAuthorization::Verify(code) => {
                    mc.verify_cloud_code(zeroize::Zeroizing::new(std::mem::take(code)))
                        .await?;
                    Ok(Vec::new())
                }
            }
        })
        .await
    }

    pub(crate) async fn sync(&self, previous: CloudSnapshot) -> AppResult<CloudSnapshot> {
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudSync {
                    uid: self.uid.clone(),
                    generation: self.generation,
                    previous,
                })
                .await?
            {
                RpcResponse::CloudSnapshot(snapshot) => Ok(snapshot),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.run(|mc| async move { mc.sync_all_snapshot(16, previous).await })
            .await
    }

    pub(crate) async fn send_find_command(
        &self,
        device: CloudFindDeviceView,
        command: FindCommand,
    ) -> AppResult<()> {
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudSendFindCommand {
                    uid: self.uid.clone(),
                    generation: self.generation,
                    device,
                    command,
                })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let (component, cmd) = match command {
            FindCommand::Ring => (device.default_component_id, micloud::FIND_CMD_RING),
            FindCommand::StopRing => (
                device.stop_ring_component_id.unwrap_or(device.default_component_id),
                micloud::FIND_CMD_STOP_RING,
            ),
        };
        self.run(|mc| async move {
            mc.send_find_device_command(
                &device.user_id,
                &device.fid,
                component,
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
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudRefreshFindDevice {
                    uid: self.uid.clone(),
                    generation: self.generation,
                    device,
                })
                .await?
            {
                RpcResponse::CloudFindDevice(updated) => Ok(updated),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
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
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudSaveNote {
                    scope: self.content_scope,
                    uid: self.uid.clone(),
                    generation: self.generation,
                    existing,
                    subject,
                    content,
                    folder_id,
                })
                .await?
            {
                RpcResponse::CloudNote(note) => Ok(note),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.run_content(move |mc| async move {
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
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudUpdateTodo {
                    scope: self.content_scope,
                    uid: self.uid.clone(),
                    generation: self.generation,
                    item,
                    title,
                    done,
                })
                .await?
            {
                RpcResponse::CloudTodo(todo) => Ok(todo),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.run_content(move |mc| async move { mc.update_todo(&item, &title, done).await })
            .await
    }

    pub(crate) async fn download_media(
        &self,
        media: CloudMediaView,
        dir: PathBuf,
    ) -> AppResult<(PathBuf, CloudTransferTaskView)> {
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudDownloadMedia {
                    scope: self.content_scope,
                    uid: self.uid.clone(),
                    generation: self.generation,
                    media,
                    dir,
                })
                .await?
            {
                RpcResponse::CloudDownloadedMedia { path, task } => Ok((path, task)),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.run_content(move |mc| async move {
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
        if let Some(ipc) = self.client.ipc_client() {
            return match ipc
                .request_async(RpcRequest::CloudUploadMedia {
                    scope: self.content_scope,
                    uid: self.uid.clone(),
                    generation: self.generation,
                    paths,
                    album_id,
                })
                .await?
            {
                RpcResponse::CloudUploadedMedia {
                    tasks,
                    albums,
                    media,
                } => Ok((tasks, albums, media)),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let session = self.clone();
        self.run_content(move |mc| async move {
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
    ($($name:ident($($arg:ident),+) -> $result:ty => ($op:ident, $resp:pat => $extract:expr);)+) => {
        impl CloudSession {
            $(pub(crate) async fn $name(&self, $($arg: String),+) -> AppResult<$result> {
                if let Some(ipc) = self.client.ipc_client() {
                    return match ipc
                        .request_async(RpcRequest::CloudSimpleCommand {
                            scope: self.content_scope,
                            uid: self.uid.clone(),
                            generation: self.generation,
                            op: CloudSimpleOp::$op { $($arg),+ },
                        })
                        .await?
                    {
                        $resp => Ok($extract),
                        _ => Err(AppClient::unexpected_ipc_response()),
                    };
                }
                self.run_content(move |mc| async move { mc.$name($(&$arg),+).await }).await
            })+
        }
    };
}

cloud_commands! {
    create_album(name) -> CloudAlbumView => (CreateAlbum, RpcResponse::CloudAlbum(v) => v);
    delete_album(id, tag) -> () => (DeleteAlbum, RpcResponse::Unit => ());
    delete_media(id, tag) -> () => (DeleteMedia, RpcResponse::Unit => ());
    recover_media(id, tag) -> () => (RecoverMedia, RpcResponse::Unit => ());
    purge_media(id, tag) -> () => (PurgeMedia, RpcResponse::Unit => ());
    get_note_detail(id) -> CloudNoteView => (GetNoteDetail, RpcResponse::CloudNote(v) => v);
    get_note_image(id) -> String => (GetNoteImage, RpcResponse::Text(v) => v);
    get_media_thumbnail(id) -> String => (GetMediaThumbnail, RpcResponse::Text(v) => v);
    upload_note_image(data) -> String => (UploadNoteImage, RpcResponse::Text(v) => v);
    delete_note_or_folder(id, tag) -> () => (DeleteNoteOrFolder, RpcResponse::Unit => ());
    create_note_folder(name) -> CloudNoteFolderView => (CreateNoteFolder, RpcResponse::CloudNoteFolder(v) => v);
    restore_note(id) -> () => (RestoreNote, RpcResponse::Unit => ());
    purge_note_or_folder(id, tag) -> () => (PurgeNoteOrFolder, RpcResponse::Unit => ());
    create_todo(title) -> CloudTodoView => (CreateTodo, RpcResponse::CloudTodo(v) => v);
    delete_todo(id, tag) -> () => (DeleteTodo, RpcResponse::Unit => ());
}
