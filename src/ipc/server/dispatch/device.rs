//! 设备领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{DeviceRpc, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(client: AppClient, req: DeviceRpc) -> AppResult<RpcResponse> {
    match req {
        DeviceRpc::Refresh => {
            client.device().refresh().await?;
            Ok(RpcResponse::Unit)
        }
        DeviceRpc::CloudPeers { target, change } => {
            let options = client.device().cloud_peer_options(target, change).await?;
            Ok(RpcResponse::CloudPeerOptions(options))
        }
        DeviceRpc::Snapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.device().snapshot())).await?;
            Ok(RpcResponse::DeviceState(snapshot))
        }
    }
}
