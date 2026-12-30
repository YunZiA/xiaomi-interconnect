//! 投屏领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{MirrorRpc, RpcResponse};

pub(super) async fn handle(client: AppClient, req: MirrorRpc) -> AppResult<RpcResponse> {
    match req {
        MirrorRpc::Snapshot => Ok(RpcResponse::MirrorSnapshot(client.mirror().snapshot())),
        MirrorRpc::OpenScreen { device, ip } => {
            client.mirror().open_screen(device, ip).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::StopDevice { device, ip } => {
            client.mirror().stop_device(device, ip).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::CloseSession { id } => {
            client.mirror().close_session(id).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::Navigate { id, command } => {
            client.mirror().navigate(id, command).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::RequestIdr { id } => {
            client.mirror().request_idr(id).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::SetAudioRouting { id, on_pc } => {
            client.mirror().set_audio_routing(id, on_pc).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::QueryRecentApps { device } => {
            client.mirror().query_recent_apps(device).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::OpenApp { device, package } => {
            client.mirror().open_app(device, package).await?;
            Ok(RpcResponse::Unit)
        }
        MirrorRpc::UnlockPhone { device } => {
            client.mirror().unlock_phone(device).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
