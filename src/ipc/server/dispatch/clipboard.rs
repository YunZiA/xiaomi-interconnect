//! 剪贴板领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{ClipboardRpc, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(client: AppClient, req: ClipboardRpc) -> AppResult<RpcResponse> {
    match req {
        ClipboardRpc::HistoryPage { read } => {
            let page = run_blocking_rpc(move || client.clipboard().history_page(read)).await?;
            Ok(RpcResponse::ClipboardState(page))
        }
        ClipboardRpc::WriteText { text } => {
            client.clipboard().write_text(text).await?;
            Ok(RpcResponse::Unit)
        }
        ClipboardRpc::CopyItem { item } => {
            client.clipboard().copy_item(item).await?;
            Ok(RpcResponse::Unit)
        }
        ClipboardRpc::ToggleFavorite { id } => {
            client.clipboard().toggle_favorite(id).await?;
            Ok(RpcResponse::Unit)
        }
        ClipboardRpc::DeleteRecord { id } => {
            client.clipboard().delete_record(id).await?;
            Ok(RpcResponse::Unit)
        }
        ClipboardRpc::ClearHistory => {
            client.clipboard().clear_history().await?;
            Ok(RpcResponse::Unit)
        }
    }
}
