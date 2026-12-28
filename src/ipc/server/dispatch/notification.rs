//! 通知与中继领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{NotificationRpc, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(client: AppClient, req: NotificationRpc) -> AppResult<RpcResponse> {
    match req {
        NotificationRpc::HistoryPage { read } => {
            let page = run_blocking_rpc(move || client.notification().history_page(read)).await?;
            Ok(RpcResponse::NotificationState(page))
        }
        NotificationRpc::Relay => Ok(RpcResponse::RelayState(client.notification().relay())),
        NotificationRpc::Delete { ids } => {
            client.notification().delete(ids).await?;
            Ok(RpcResponse::Unit)
        }
        NotificationRpc::Clear => {
            client.notification().clear().await?;
            Ok(RpcResponse::Unit)
        }
    }
}
