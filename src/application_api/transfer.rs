use super::{
    client::{ClientBackend, TransferApi},
    AppClient, AppError, AppResult, MiShareSendMode, MiShareTransferView, TransferState, Update,
};
use crate::ipc::protocol::{RpcRequest, RpcResponse};
use std::path::PathBuf;

/// 已登记的本地任务号。对端同意接收、业务完成分别由任务的传输阶段和终态表示。
pub(crate) struct AcceptedTransfers {
    pub(crate) ids: Vec<String>,
}

impl TransferApi<'_> {
    pub(crate) async fn send_files(
        &self,
        target: Option<String>,
        paths: Vec<PathBuf>,
        mode: MiShareSendMode,
    ) -> AppResult<AcceptedTransfers> {
        if paths.iter().any(|path| path.to_str().is_none()) {
            return Err(AppError::InvalidInput);
        }
        if let Some(ipc) = self.0.ipc_client() {
            let request = match mode {
                MiShareSendMode::Auto => RpcRequest::TransferSendFiles { target, paths },
                MiShareSendMode::P2pOnly { device_mode, account_generation } => RpcRequest::TransferSendDirect {
                    target: target.ok_or(AppError::InvalidInput)?, paths, device_mode, account_generation,
                },
            };
            return match ipc.request_async(request).await? {
                RpcResponse::AcceptedTransfers { ids } => Ok(AcceptedTransfers { ids }),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                let batch = rt.send_mishare_files(&paths, target.as_deref().unwrap_or(""), mode)?;
                Ok(AcceptedTransfers {
                    ids: batch.transfer_ids,
                })
            })
            .await
    }

    pub(crate) fn list(&self) -> Vec<MiShareTransferView> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::TransferList) {
                Ok(RpcResponse::Transfers(items)) => items,
                _ => Vec::new(),
            };
        }
        self.0
            .runtime()
            .expect("TransferApi::list 进程内路径缺少 Runtime")
            .file_transfer
            .list_transfers()
            .iter()
            .map(MiShareTransferView::from_transfer_progress)
            .collect()
    }

    pub(crate) fn task(&self, id: &str) -> Option<MiShareTransferView> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::TransferTask { id: id.to_owned() }) {
                Ok(RpcResponse::TransferTask(item)) => item,
                _ => None,
            };
        }
        self.0
            .runtime()
            .expect("TransferApi::task 进程内路径缺少 Runtime")
            .file_transfer
            .get_progress(id)
            .as_ref()
            .map(MiShareTransferView::from_transfer_progress)
    }

    pub(super) fn update(&self, tasks: Option<Vec<String>>) -> Update {
        match tasks {
            None => TransferState {
                transfers: self.list().into(),
            }
            .into(),
            Some(ids) => Update::Tasks(
                ids.into_iter()
                    .map(|id| {
                        let row = self.task(&id);
                        (id, row)
                    })
                    .collect(),
            ),
        }
    }

    pub(crate) fn save_dir(&self) -> PathBuf {
        match &self.0.backend {
            ClientBackend::InProcess(rt) => rt
                .mishare_save_dir()
                .map(PathBuf::from)
                .unwrap_or_else(Self::default_save_dir),
            ClientBackend::Ipc(ipc) => ipc.mishare_save_dir(),
        }
    }

    pub(crate) fn default_save_dir() -> PathBuf {
        crate::host::config::default_system_download_dir()
    }

    pub(crate) async fn clear(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::TransferClear).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0.run(|rt| Ok(rt.clear_mishare_transfers()?)).await
    }

    pub(crate) async fn cancel(&self, id: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::TransferCancel { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.cancel_mishare_transfer(&id)?))
            .await
    }

    pub(crate) async fn remove(&self, id: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::TransferRemove { id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.remove_mishare_transfer(&id)?))
            .await
    }

    /// 回传互传接收确认弹窗的用户决策；仅在 IPC 模式下经守护进程确认令牌表投递。
    pub(crate) async fn reply_receive_prompt(
        &self,
        prompt_id: String,
        accepted: bool,
    ) -> AppResult<bool> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::TransferReplyReceivePrompt {
                    prompt_id,
                    accepted,
                })
                .await?
            {
                RpcResponse::Bool(decided) => Ok(decided),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        Ok(false)
    }
}
