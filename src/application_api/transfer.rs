use super::{client::TransferApi, AppError, AppResult, MiShareTransferView, TransferState, Update};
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
    ) -> AppResult<AcceptedTransfers> {
        if paths.iter().any(|path| path.to_str().is_none()) {
            return Err(AppError::InvalidInput);
        }
        self.0
            .run(move |rt| {
                let batch = rt.send_mishare_files(&paths, target.as_deref().unwrap_or(""))?;
                Ok(AcceptedTransfers {
                    ids: batch.transfer_ids,
                })
            })
            .await
    }

    pub(crate) fn list(&self) -> Vec<MiShareTransferView> {
        self.0
            .runtime
            .file_transfer
            .list_transfers()
            .iter()
            .map(MiShareTransferView::from_transfer_progress)
            .collect()
    }

    pub(crate) fn task(&self, id: &str) -> Option<MiShareTransferView> {
        self.0
            .runtime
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
        self.0
            .runtime
            .mishare_save_dir()
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_save_dir)
    }

    pub(crate) fn default_save_dir() -> PathBuf {
        crate::host::config::default_system_download_dir()
    }

    pub(crate) async fn clear(&self) -> AppResult<()> {
        self.0.run(|rt| Ok(rt.clear_mishare_transfers()?)).await
    }

    pub(crate) async fn cancel(&self, id: String) -> AppResult<()> {
        self.0
            .run(move |rt| Ok(rt.cancel_mishare_transfer(&id)?))
            .await
    }

    pub(crate) async fn remove(&self, id: String) -> AppResult<()> {
        self.0
            .run(move |rt| Ok(rt.remove_mishare_transfer(&id)?))
            .await
    }
}
