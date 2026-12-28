//! 互传领域 RPC 分发。

use std::sync::Arc;

use crate::application_api::{AppClient, AppResult, MiShareSendMode};
use crate::ipc::protocol::{RpcResponse, TransferRpc};

use super::super::ServerState;

pub(super) async fn handle(
    state: Arc<ServerState>,
    client: AppClient,
    req: TransferRpc,
) -> AppResult<RpcResponse> {
    match req {
        TransferRpc::SendFiles { target, paths } => {
            let accepted = client
                .transfer()
                .send_files(target, paths, MiShareSendMode::Auto)
                .await?;
            Ok(RpcResponse::AcceptedTransfers { ids: accepted.ids })
        }
        TransferRpc::SendDirect {
            target,
            paths,
            device_mode,
            account_generation,
        } => {
            let mode = MiShareSendMode::P2pOnly {
                device_mode,
                account_generation,
            };
            let accepted = client.transfer().send_files(Some(target), paths, mode).await?;
            Ok(RpcResponse::AcceptedTransfers { ids: accepted.ids })
        }
        TransferRpc::List => Ok(RpcResponse::Transfers(client.transfer().list())),
        TransferRpc::Task { id } => Ok(RpcResponse::TransferTask(client.transfer().task(&id))),
        TransferRpc::Clear => {
            client.transfer().clear().await?;
            Ok(RpcResponse::Unit)
        }
        TransferRpc::Cancel { id } => {
            client.transfer().cancel(id).await?;
            Ok(RpcResponse::Unit)
        }
        TransferRpc::Remove { id } => {
            client.transfer().remove(id).await?;
            Ok(RpcResponse::Unit)
        }
        TransferRpc::ReplyReceivePrompt {
            prompt_id,
            accepted,
        } => {
            let decided = state.confirmations.decide_prompt(&prompt_id, accepted);
            Ok(RpcResponse::Bool(decided))
        }
    }
}
