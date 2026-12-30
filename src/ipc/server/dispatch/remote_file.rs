//! 远程文件领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{RemoteFileRpc, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(client: AppClient, req: RemoteFileRpc) -> AppResult<RpcResponse> {
    match req {
        RemoteFileRpc::Status => {
            let states = client.remote_file().status().await?;
            Ok(RpcResponse::RemoteFileDevices(states))
        }
        RemoteFileRpc::StatusSnapshot => {
            let states = client.remote_file().status_snapshot().await?;
            Ok(RpcResponse::RemoteFileDevices(states))
        }
        RemoteFileRpc::Connect { device } => {
            let (device_id, states) = client.remote_file().connect(&device).await?;
            Ok(RpcResponse::RemoteFileConnected { device_id, states })
        }
        RemoteFileRpc::List { device, path } => {
            let (path, entries) = client.remote_file().list(&device, &path).await?;
            Ok(RpcResponse::RemoteFileListed { path, entries })
        }
        RemoteFileRpc::Category { id, category } => {
            let entries =
                run_blocking_rpc(move || client.remote_file().category(&id, category)).await?;
            Ok(RpcResponse::RemoteFileEntries(entries))
        }
        RemoteFileRpc::Search { id, query } => {
            let entries = client.remote_file().search(id, query).await?;
            Ok(RpcResponse::RemoteFileEntries(entries))
        }
        RemoteFileRpc::Mkdir { id, path } => {
            client.remote_file().mkdir(id, path).await?;
            Ok(RpcResponse::Unit)
        }
        RemoteFileRpc::Rename {
            id,
            source,
            destination,
        } => {
            client
                .remote_file()
                .rename(id, source, destination)
                .await?;
            Ok(RpcResponse::Unit)
        }
        RemoteFileRpc::Delete { id, path, is_dir } => {
            client.remote_file().delete(id, path, is_dir).await?;
            Ok(RpcResponse::Unit)
        }
        RemoteFileRpc::Download { id, path, dir } => {
            let saved = client.remote_file().download(id, path, dir).await?;
            Ok(RpcResponse::Path(saved))
        }
        RemoteFileRpc::Upload { id, path, dir, identity_revision } => {
            let revision = identity_revision.ok_or(crate::application_api::AppError::Cancelled)?;
            let remote = client.remote_file().upload(&id, &path, &dir, revision).await?;
            Ok(RpcResponse::Text(remote))
        }
        RemoteFileRpc::MountOpen { id } => {
            let mount_path = client.remote_file().mount_open(id).await?;
            Ok(RpcResponse::Text(mount_path))
        }
        RemoteFileRpc::Writeback { url, path } => {
            client.remote_file().writeback(url, path).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
