//! 系统控制与无线自检诊断 RPC 分发。

use std::sync::Arc;

use crate::application_api::{AppClient, AppResult};
use crate::application_events::Domain;
use crate::ipc::protocol::{RpcResponse, SystemRpc};

use super::super::ServerState;

pub(super) async fn handle(
    state: Arc<ServerState>,
    client: AppClient,
    req: SystemRpc,
) -> AppResult<RpcResponse> {
    match req {
        SystemRpc::ActivateUi => {
            (state.on_activate_ui)();
            Ok(RpcResponse::Unit)
        }
        SystemRpc::OpenMiShareSend { paths } => {
            if !paths.is_empty() {
                state.enqueue_or_broadcast_open_mishare_send(paths);
                (state.on_activate_ui)();
            }
            Ok(RpcResponse::Unit)
        }
        SystemRpc::SystemShutdown => {
            (state.on_shutdown)();
            Ok(RpcResponse::Unit)
        }
        SystemRpc::RefreshFirewallCache => {
            crate::platform::firewall::invalidate_firewall_cache();
            state.runtime.changes.notify(Domain::Device);
            Ok(RpcResponse::Unit)
        }
        SystemRpc::RunWifiSelfTest { include_stage2 } => {
            let report = client
                .diagnostics()
                .run_wifi_self_test(include_stage2)
                .await?;
            Ok(RpcResponse::WifiSelfTestReport(report))
        }
        SystemRpc::CancelWifiSelfTest => {
            let report = client.diagnostics().cancel_wifi_self_test().await?;
            Ok(RpcResponse::WifiSelfTestReport(report))
        }
    }
}
