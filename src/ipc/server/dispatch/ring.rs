//! 查找响铃领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{RingRpc, RpcResponse};

pub(super) async fn handle(client: AppClient, req: RingRpc) -> AppResult<RpcResponse> {
    match req {
        RingRpc::Snapshot => Ok(RpcResponse::RingState(client.ring().snapshot())),
        RingRpc::Start { device_id, name } => {
            client.ring().start(device_id, name).await?;
            Ok(RpcResponse::Unit)
        }
        RingRpc::Stop { device_id } => {
            client.ring().stop(device_id).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
