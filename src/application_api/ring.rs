use super::{client::RingApi, AppClient, AppResult, RingOperation, RingState};
use crate::ipc::protocol::{RpcRequest, RpcResponse};

impl RingApi<'_> {
    pub(crate) fn snapshot(&self) -> RingState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::RingSnapshot) {
                Ok(RpcResponse::RingState(state)) => state,
                _ => RingState {
                    ringfind_active: false,
                    ringfind_status_event_id: 0,
                    ringfind_status_message: None,
                    ringfind_operations: Vec::new(),
                },
            };
        }
        let service = self
            .0
            .runtime()
            .expect("RingApi::snapshot 进程内路径缺少 Runtime")
            .plugin_host
            .ringfind
            .impl_handle();
        let status = service.latest_status_event();
        RingState {
            ringfind_active: service.is_ringing() || service.has_remote_activity(),
            ringfind_status_event_id: status.as_ref().map_or(0, |(id, _)| *id),
            ringfind_status_message: status.map(|(_, message)| message).filter(|s| !s.is_empty()),
            ringfind_operations: service
                .remote_snapshots()
                .into_iter()
                .map(|op| RingOperation {
                    target: op.target,
                    operation_id: op.operation_id,
                    start: op.start,
                    phase: op.phase.into(),
                })
                .collect(),
        }
    }

    /// 成功只表示已发起请求。手机确认后阶段才变为 Ringing。
    pub(crate) async fn start(&self, device_id: String, name: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::RingStart { device_id, name })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.start_ringfind(crate::paths::platform_name(), &name, &device_id)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn stop(&self, device_id: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::RingStop { device_id }).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.stop_ringfind(&device_id);
                Ok(())
            })
            .await
    }
}
