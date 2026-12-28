//! 自动更新领域 RPC 分发。

use std::sync::Arc;

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{RpcResponse, UpdaterRpc};

use super::super::ServerState;

pub(super) async fn handle(
    state: Arc<ServerState>,
    client: AppClient,
    req: UpdaterRpc,
) -> AppResult<RpcResponse> {
    match req {
        UpdaterRpc::Snapshot => Ok(RpcResponse::UpdaterState(client.updater().snapshot())),
        UpdaterRpc::SetChannel { channel } => {
            client.updater().set_channel(channel).await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::SetAutoCheck { enabled } => {
            client.updater().set_auto_check(enabled).await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::SetAutoDownload { enabled } => {
            client.updater().set_auto_download(enabled).await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::IgnoreBuild { build_id } => {
            client.updater().ignore_build(build_id).await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::CheckNow => {
            client.updater().check_now().await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::StartDownload => {
            client.updater().start_download().await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::CancelDownload => {
            client.updater().cancel_download().await?;
            Ok(RpcResponse::Unit)
        }
        UpdaterRpc::ApplyReady { reopen_ui } => {
            let outcome = client.updater().apply_ready(reopen_ui).await?;
            if outcome.restarting {
                (state.on_shutdown)();
            }
            Ok(RpcResponse::UpdaterApplied {
                restarting: outcome.restarting,
                opened_path: outcome.opened_path,
            })
        }
    }
}
