//! 自动更新领域应用接口：为 GPUI 视图屏蔽进程内 Runtime 与跨进程 IPC 传输差异。

use std::path::PathBuf;

use super::{client::UpdaterApi, AppResult, UpdaterState};
use crate::host::updater::{ApplyAction, UpdateChannel};
use crate::ipc::protocol::updater_rpc;

/// 应用更新指令返回结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpdaterApplyOutcome {
    pub restarting: bool,
    pub opened_path: Option<PathBuf>,
}

impl UpdaterApi<'_> {
    pub(crate) fn snapshot(&self) -> UpdaterState {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_blocking(updater_rpc::Snapshot)
                .unwrap_or_else(|_| UpdaterState {
                    updater: Default::default(),
                });
        }
        let rt = self
            .0
            .runtime()
            .expect("UpdaterApi::snapshot 进程内路径缺少 Runtime");
        UpdaterState {
            updater: rt.updater_view(),
        }
    }

    pub(crate) async fn set_channel(&self, channel: UpdateChannel) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::SetChannel { channel }).await;
        }
        self.0
            .run(move |rt| Ok(rt.set_update_channel(channel)?))
            .await
    }

    pub(crate) async fn set_auto_check(&self, enabled: bool) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::SetAutoCheck { enabled }).await;
        }
        self.0
            .run(move |rt| Ok(rt.set_auto_check_updates(enabled)?))
            .await
    }

    pub(crate) async fn set_auto_download(&self, enabled: bool) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(updater_rpc::SetAutoDownload { enabled })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_auto_download_updates(enabled)?))
            .await
    }

    pub(crate) async fn ignore_build(&self, build_id: Option<String>) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::IgnoreBuild { build_id }).await;
        }
        self.0
            .run(move |rt| Ok(rt.set_ignored_update_build(build_id)?))
            .await
    }

    pub(crate) async fn check_now(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::CheckNow).await;
        }
        self.0
            .run(|rt| {
                rt.check_for_updates_now();
                Ok(())
            })
            .await
    }

    pub(crate) async fn start_download(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::StartDownload).await;
        }
        self.0.run(|rt| Ok(rt.start_update_download()?)).await
    }

    pub(crate) async fn cancel_download(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::CancelDownload).await;
        }
        self.0
            .run(|rt| {
                rt.cancel_update_download();
                Ok(())
            })
            .await
    }

    pub(crate) async fn apply_ready(&self, reopen_ui: bool) -> AppResult<UpdaterApplyOutcome> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(updater_rpc::ApplyReady { reopen_ui }).await;
        }
        self.0
            .run(move |rt| match rt.apply_ready_update(reopen_ui)? {
                ApplyAction::RestartScheduled => {
                    rt.shutdown_daemon_runtime();
                    Ok(UpdaterApplyOutcome {
                        restarting: true,
                        opened_path: None,
                    })
                }
                ApplyAction::OpenedExternal(path) => Ok(UpdaterApplyOutcome {
                    restarting: false,
                    opened_path: Some(path),
                }),
            })
            .await
    }
}
