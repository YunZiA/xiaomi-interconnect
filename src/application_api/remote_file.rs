//! 远程文件的桌面投影只保留目录和可用性信息，挂载凭据留在服务内部。

use super::{client::RemoteFileApi, AppError, AppResult};
use crate::host::slow_io::SlowSubsystem;
use crate::ipc::protocol::remote_file_rpc;
use crate::services::remote_file as service;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum RemoteFileCategory {
    All,
    Image,
    Video,
    Audio,
    Document,
    Archive,
}

impl From<service::RemoteFileCategory> for RemoteFileCategory {
    fn from(value: service::RemoteFileCategory) -> Self {
        use service::RemoteFileCategory::*;
        match value {
            All => Self::All,
            Image => Self::Image,
            Video => Self::Video,
            Audio => Self::Audio,
            Document => Self::Document,
            Archive => Self::Archive,
        }
    }
}

impl From<RemoteFileCategory> for service::RemoteFileCategory {
    fn from(value: RemoteFileCategory) -> Self {
        use RemoteFileCategory::*;
        match value {
            All => Self::All,
            Image => Self::Image,
            Video => Self::Video,
            Audio => Self::Audio,
            Document => Self::Document,
            Archive => Self::Archive,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RemoteDeviceFileState {
    pub device_id: String,
    pub device_name: String,
    pub reachable: bool,
    pub mount_ready: bool,
    pub auth_status: String,
    pub indexed_file_count: usize,
    pub storage_info: Vec<StorageInfo>,
    pub last_error: Option<String>,
}

impl RemoteDeviceFileState {
    /// 动态按当前界面语言映射已知连接错误提示。
    pub(crate) fn localized_error(&self) -> Option<String> {
        self.last_error
            .as_deref()
            .map(crate::i18n::errors::localize_remote_file_hint)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StorageInfo {
    /// 存储总量和可用量均以字节为单位。
    pub total_size: u64,
    pub available_size: u64,
}

/// 一个查询结果由页面和虚拟列表共享，行回调只借用可见条目。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RemoteFileEntry {
    pub name: String,
    pub path: String,
    pub parent_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub category: RemoteFileCategory,
    pub mirror_resource_url: Option<String>,
    pub local_cache_path: Option<String>,
}

/// 通道诊断可能包含对端原文、路径或挂载凭据。仅选择固定提示，原文不进入页面或 IPC。
fn connection_hint(detail: &str) -> &'static str {
    if detail.contains("WLAN 认证") || detail.contains("WLAN 互联会话") {
        "尚未与手机建立局域网连接，请确认两台设备在同一网络"
    } else if detail.contains("超时") || detail.contains("timeout") || detail.contains("timed out")
    {
        "手机文件服务响应超时，请检查网络和手机互联设置后重试"
    } else if detail.contains("手机端拒绝") || detail.contains("信任校验失败") {
        "手机未允许文件访问，请检查手机互联权限后重试"
    } else if detail.contains("手机端需要确认") || detail.contains("请按手机提示") {
        "请在手机上确认文件访问请求"
    } else if detail.contains("通道断开") || detail.contains("主动断开") {
        "手机文件服务连接已断开，请重新连接"
    } else if detail.contains("SMB 文件服务未就绪") {
        if detail.contains("code=522") {
            crate::i18n::errors::REMOTE_FILE_SMB_INIT_FAILED
        } else {
            crate::i18n::errors::REMOTE_FILE_SMB_UNAVAILABLE
        }
    } else {
        "无法连接手机文件服务，请检查网络和手机互联设置后重试"
    }
}

fn devices(states: Vec<service::RemoteDeviceFileState>) -> Vec<RemoteDeviceFileState> {
    states
        .into_iter()
        .map(|s| RemoteDeviceFileState {
            device_id: s.device_id,
            device_name: s.device_name,
            reachable: !s.peer_ip.is_empty(),
            mount_ready: s.samba_info.is_some(),
            indexed_file_count: s.indexed_file_count,
            storage_info: s
                .storage_info
                .into_iter()
                .map(|i| StorageInfo {
                    total_size: i.total_size,
                    available_size: i.available_size,
                })
                .collect(),
            last_error: if let Some(block) = s.channel_block {
                Some(match block {
                    service::RemoteFileChannelBlock::Unregistered => {
                        crate::i18n::errors::REMOTE_FILE_UNREGISTERED.into()
                    }
                    service::RemoteFileChannelBlock::Unsupported => {
                        "手机当前不支持远程文件通道".into()
                    }
                })
            } else if s.auth_status == "waiting_phone_confirm" {
                Some("请在手机上确认文件访问请求".into())
            } else if s.auth_status == "rejected" {
                Some("手机未允许文件访问，请检查手机互联权限后重试".into())
            } else {
                s.last_error
                    .as_deref()
                    .map(|detail| connection_hint(detail).into())
            },
            auth_status: s.auth_status,
        })
        .collect()
}

fn entries(files: Vec<service::RemoteFileEntry>) -> Vec<RemoteFileEntry> {
    files
        .into_iter()
        .map(|e| RemoteFileEntry {
            name: e.name,
            path: e.path,
            parent_path: e.parent_path,
            is_dir: e.is_dir,
            size: e.size,
            category: e.category.into(),
            mirror_resource_url: e.mirror_resource_url,
            local_cache_path: e.local_cache_path,
        })
        .collect()
}

impl RemoteFileApi<'_> {
    /// 查询会为已发现且尚未挂载的设备尝试连接。
    pub(crate) async fn status(&self) -> AppResult<Vec<RemoteDeviceFileState>> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(remote_file_rpc::Status).await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, |rt| {
                Ok(devices(rt.remote_file_status()))
            })
            .await
    }

    /// 获取当前可见设备已登记的文件服务状态，跟进连接时不触发设备注册或重连。
    pub(crate) async fn status_snapshot(&self) -> AppResult<Vec<RemoteDeviceFileState>> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(remote_file_rpc::StatusSnapshot).await;
        }
        self.0
            .run(|rt| Ok(devices(rt.remote_file_status_snapshot())))
            .await
    }

    pub(crate) async fn connect(
        &self,
        device: &str,
    ) -> AppResult<(String, Vec<RemoteDeviceFileState>)> {
        let id = device.to_owned();
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Connect { device: id })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                let (id, states) = rt.remote_file_connect(&id).map_err(|err| {
                    if err.code == "remote_file_connect_failed" {
                        AppError::RemoteFileConnectFailed(connection_hint(&err.message).into())
                    } else {
                        AppError::from(err)
                    }
                })?;
                Ok((id, devices(states)))
            })
            .await
    }

    pub(crate) async fn list(
        &self,
        device: &str,
        path: &str,
    ) -> AppResult<(String, Vec<RemoteFileEntry>)> {
        let (id, path) = (device.to_owned(), path.to_owned());
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::List { device: id, path })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                let (path, files) = rt.remote_file_list(&id, &path)?;
                Ok((path, entries(files)))
            })
            .await
    }

    pub(crate) fn category(
        &self,
        id: &str,
        category: RemoteFileCategory,
    ) -> AppResult<Vec<RemoteFileEntry>> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_blocking(remote_file_rpc::Category {
                id: id.to_owned(),
                category,
            });
        }
        Ok(entries(
            self.0
                .active_runtime()?
                .remote_file_category(id, category.into()),
        ))
    }

    pub(crate) async fn search(
        &self,
        id: String,
        query: String,
    ) -> AppResult<Vec<RemoteFileEntry>> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(remote_file_rpc::Search { id, query }).await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                Ok(entries(rt.remote_file_search(&id, &query)))
            })
            .await
    }

    pub(crate) async fn mkdir(&self, id: String, path: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(remote_file_rpc::Mkdir { id, path }).await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                rt.remote_file_mkdir(&id, &path)?;
                Ok(())
            })
            .await
    }

    /// 源路径和目标路径均为同一设备上的完整远程路径，目标可位于其他目录。
    pub(crate) async fn rename(
        &self,
        id: String,
        source: String,
        destination: String,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Rename {
                    id,
                    source,
                    destination,
                })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                Ok(rt.remote_file_rename(&id, &source, &destination)?)
            })
            .await
    }

    pub(crate) async fn delete(&self, id: String, path: String, is_dir: bool) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Delete { id, path, is_dir })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                rt.remote_file_delete(&id, &path, is_dir)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn download(
        &self,
        id: String,
        path: String,
        dir: Option<PathBuf>,
    ) -> AppResult<PathBuf> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Download { id, path, dir })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                Ok(rt.remote_file_download(&id, &path, dir.as_deref())?)
            })
            .await
    }

    /// 整批文件共用选择时的身份代次，排队或重试不能自动改用新的业务归属。
    pub(crate) async fn upload(
        &self, id: &str, path: &Path, dir: &str, identity_revision: u64,
    ) -> AppResult<String> {
        if identity_revision == 0 {
            return Err(AppError::Cancelled);
        }
        let (id, path, dir) = (id.to_owned(), path.to_owned(), dir.to_owned());
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Upload { id, path, dir, identity_revision: Some(identity_revision) })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                Ok(rt.remote_file_upload(&id, &path, &dir, identity_revision)?)
            })
            .await
    }

    pub(crate) async fn mount_open(&self, id: String) -> AppResult<String> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(remote_file_rpc::MountOpen { id }).await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                Ok(rt.remote_file_mount_open(&id)?)
            })
            .await
    }

    pub(crate) async fn writeback(&self, url: String, path: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(remote_file_rpc::Writeback { url, path })
                .await;
        }
        self.0
            .run_slow(SlowSubsystem::RemoteFs, move |rt| {
                rt.remote_file_writeback(&url, Path::new(&path))?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_service_has_the_same_safe_hint_for_manual_and_automatic_connections() {
        use crate::i18n::{with_test_locale, Locale};

        let detail = "模拟对端原文：手机端拒绝、超时";
        let projected = devices(vec![service::RemoteDeviceFileState {
            channel_block: Some(service::RemoteFileChannelBlock::Unregistered),
            auth_status: "error".into(),
            last_error: Some(detail.into()),
            ..Default::default()
        }]);
        let error = AppError::from_code_with_message("remote_file_service_unregistered", detail);
        for (locale, expected) in [(Locale::ZhCn, "未注册"), (Locale::EnUs, "registered")] {
            with_test_locale(locale, || {
                let hint = projected[0].localized_error().unwrap();
                assert_eq!(error.to_string(), hint);
                assert!(hint.contains("15021") && hint.contains(expected));
                assert!(!hint.contains("拒绝") && !hint.contains("模拟对端原文"));
            });
        }
    }

    #[test]
    fn remote_file_hints_never_expose_channel_diagnostics() {
        for (status, unsupported, reason, expected) in [
            ("error", false, "通道协商超时", "响应超时"),
            ("error", false, "未完成 WLAN 认证", "局域网"),
            ("error", true, "通道协商超时", "不支持"),
            ("rejected", false, "拒绝", "权限"),
            ("waiting_phone_confirm", false, "确认", "手机上确认"),
            ("rejected(522)", false, "手机端 SMB 文件服务未就绪 (code=522)，已自动使用索引通道", "522"),
            ("rejected(521)", false, "手机端 SMB 文件服务未就绪 (code=521)，已自动使用索引通道", "只读目录索引"),
            ("error", false, "未知故障", "无法连接"),
        ] {
            let projected = devices(vec![service::RemoteDeviceFileState {
                auth_status: status.into(),
                channel_block: unsupported.then_some(service::RemoteFileChannelBlock::Unsupported),
                last_error: Some(format!("{reason} fixture-private-detail")),
                ..Default::default()
            }]);
            let hint = projected[0].last_error.as_deref().unwrap();
            assert!(hint.contains(expected), "{hint}");
            assert!(!hint.contains("fixture-private-detail"));
        }
    }

    #[test]
    fn smb_unavailable_hint_localizes_for_522_and_generic_codes() {
        use crate::i18n::{with_test_locale, Locale};

        let projected_522 = devices(vec![service::RemoteDeviceFileState {
            auth_status: "rejected(522)".into(),
            last_error: Some("手机端 SMB 文件服务未就绪 (code=522)，已自动使用索引通道".into()),
            ..Default::default()
        }]);
        let projected_other = devices(vec![service::RemoteDeviceFileState {
            auth_status: "rejected(523)".into(),
            last_error: Some("手机端 SMB 文件服务未就绪 (code=523)，已自动使用索引通道".into()),
            ..Default::default()
        }]);
        with_test_locale(Locale::ZhCn, || {
            let h522 = projected_522[0].localized_error().unwrap();
            let hother = projected_other[0].localized_error().unwrap();
            assert!(h522.contains("522") && h522.contains("只读目录索引"), "{h522}");
            assert!(!hother.contains("522") && hother.contains("只读目录索引"), "{hother}");
        });
        with_test_locale(Locale::EnUs, || {
            let h522 = projected_522[0].localized_error().unwrap();
            let hother = projected_other[0].localized_error().unwrap();
            assert!(h522.contains("522") && h522.contains("read-only"), "{h522}");
            assert!(!hother.contains("522") && hother.contains("read-only"), "{hother}");
        });
    }
}
