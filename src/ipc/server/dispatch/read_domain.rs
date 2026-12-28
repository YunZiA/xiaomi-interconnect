//! 统一领域读取分发：Tier 0 纯内存域直接在异步 worker 内联读取，
//! 仅设备探测与 SQLite 历史域派发至阻塞池。

use crate::application_api::{AppClient, AppResult};
use crate::application_events::Domain;
use crate::ipc::protocol::{ReadDomainRpc, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(client: AppClient, req: ReadDomainRpc) -> AppResult<RpcResponse> {
    match req {
        ReadDomainRpc::Read {
            domain,
            tasks,
            history,
        } => {
            // Tier 0 纯内存域直接在异步 worker 内联读取，仅设备探测与 SQLite 历史域派发至阻塞池。
            let update = match domain {
                Domain::Account
                | Domain::Transfer
                | Domain::Mirror
                | Domain::Relay
                | Domain::Ring
                | Domain::Hotspot
                | Domain::Settings
                | Domain::Updater => client.read_domain(domain, tasks, history)?,
                Domain::Device | Domain::Clipboard | Domain::Notification => {
                    run_blocking_rpc(move || client.read_domain(domain, tasks, history)).await?
                }
            };
            Ok(RpcResponse::Update(update))
        }
    }
}
