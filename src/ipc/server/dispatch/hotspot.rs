//! 便携热点领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{HotspotRpc, RpcResponse};

pub(super) async fn handle(client: AppClient, req: HotspotRpc) -> AppResult<RpcResponse> {
    match req {
        HotspotRpc::Snapshot => Ok(RpcResponse::HotspotState(client.hotspot().snapshot())),
        HotspotRpc::SetEnabled { device_id, enabled } => {
            client.hotspot().set_enabled(device_id, enabled).await?;
            Ok(RpcResponse::Unit)
        }
        HotspotRpc::ConnectWifi { device_id } => {
            client.hotspot().connect_wifi(device_id).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
