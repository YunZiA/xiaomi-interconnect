//! IPC 服务端领域分发入口：按分层子枚举将请求路由至对应业务模块，
//! 并保持 Tier 0 纯内存内联直读与 Tier 1 阻塞池派发的分流契约。

mod account;
mod clipboard;
mod cloud;
mod device;
mod hotspot;
mod mirror;
mod notification;
mod read_domain;
mod remote_file;
mod ring;
mod settings;
mod system;
mod transfer;
mod updater;

use std::collections::HashMap;
use std::sync::Arc;

use crate::application_api::{AppError, AppResult, LoginSession};
use crate::host::lock_policy::LatchMutex;

use super::{ConnectionQrSessions, ServerState};
use crate::ipc::protocol::{RpcRequest, RpcResponse};

/// 将涉及设备探测或 SQLite 同步 I/O 的 Tier 1 请求派发至共享阻塞池，继承当前请求追踪上下文。
pub(super) async fn run_blocking_rpc<T, F>(work: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> AppResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(crate::host::logging::Trace::inherit(work))
        .await
        .map_err(|err| {
            if err.is_cancelled() {
                AppError::Cancelled
            } else {
                AppError::Internal("ipc_blocking_worker".into())
            }
        })?
}

pub(super) async fn dispatch_request(
    state: Arc<ServerState>,
    login_sessions: Arc<LatchMutex<HashMap<u64, LoginSession>>>,
    qr_sessions: Arc<LatchMutex<ConnectionQrSessions>>,
    cloud_writer_epoch: u64,
    op: RpcRequest,
) -> AppResult<RpcResponse> {
    let client = state.client.clone();
    match op {
        RpcRequest::ReadDomain(req) => read_domain::handle(client, req).await,
        RpcRequest::Account(req) => {
            account::handle(state, client, login_sessions, qr_sessions, req).await
        }
        RpcRequest::Device(req) => device::handle(client, req).await,
        RpcRequest::Clipboard(req) => clipboard::handle(client, req).await,
        RpcRequest::Transfer(req) => transfer::handle(state, client, req).await,
        RpcRequest::Mirror(req) => mirror::handle(client, req).await,
        RpcRequest::RemoteFile(req) => remote_file::handle(client, req).await,
        RpcRequest::Notification(req) => notification::handle(client, req).await,
        RpcRequest::Ring(req) => ring::handle(client, req).await,
        RpcRequest::Hotspot(req) => hotspot::handle(client, req).await,
        RpcRequest::Cloud(req) => cloud::handle(client, cloud_writer_epoch, req).await,
        RpcRequest::Settings(req) => settings::handle(client, req).await,
        RpcRequest::Updater(req) => updater::handle(state, client, req).await,
        RpcRequest::System(req) => system::handle(state, client, req).await,
    }
}
