use super::{client::DeviceApi, AppClient, AppResult, DeviceInfo, DeviceState};
use crate::ipc::protocol::{RpcRequest, RpcResponse};
use crate::runtime::sync_state::SyncState;

impl DeviceApi<'_> {
    /// 只等待刷新请求提交，设备出现由订阅通知。
    pub(crate) async fn refresh(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::DeviceRefresh).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(|runtime| {
                runtime.request_ble_refresh();
                Ok(())
            })
            .await
    }

    pub(crate) fn snapshot(&self) -> DeviceState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::DeviceSnapshot) {
                Ok(RpcResponse::DeviceState(state)) => state,
                _ => DeviceState {
                    service_running: false,
                    transport_ready: false,
                    local_monitor_running: false,
                    phase: "disconnected".into(),
                    connected_device_count: 0,
                    device_id: String::new(),
                    app_version: env!("CARGO_PKG_VERSION").into(),
                    build_id: ipc.server_build_id().to_owned(),
                    service_start_count: 0,
                    pending_event_count: 0,
                    diagnostic: None,
                    last_error: None,
                    devices: Vec::new().into(),
                    ble: Default::default(),
                    p2p: Default::default(),
                },
            };
        }
        let runtime = self
            .0
            .runtime()
            .expect("DeviceApi::snapshot 进程内路径缺少 Runtime");
        let service = self.0.diagnostics().sample();
        let (phase, diagnostic) = match &service.state {
            SyncState::DiscoveryOnly { .. } => ("discovery_only", None),
            SyncState::IdentityBootstrapping { .. } => ("identity_bootstrapping", None),
            SyncState::AwaitingTrustedIdentity { reason, .. } => (
                "awaiting_trusted_identity",
                (!reason.is_empty()).then(|| reason.clone()),
            ),
            SyncState::MessageCenterReady { .. } => ("message_center_ready", None),
            SyncState::Failed { reason, .. } => {
                ("failed", (!reason.is_empty()).then(|| reason.clone()))
            }
        };
        let (ble, p2p) = self.0.diagnostics().radios(&service);
        let profiles = runtime.plugin_host.deviceprofile.remote_devices();
        let devices = service
            .devices
            .iter()
            .map(|item| {
                let mut device = DeviceInfo::from_snapshot_item(item);
                device.battery = profiles
                    .iter()
                    .find(|info| info.dev_id.eq_ignore_ascii_case(&device.id))
                    .and_then(|info| info.battery)
                    .filter(|value| *value <= 100);
                device
            })
            .collect::<Vec<_>>()
            .into();
        DeviceState {
            service_running: service.service_running,
            transport_ready: service.transport_ready,
            local_monitor_running: service.clipboard_monitor_running,
            connected_device_count: service.connected_device_count,
            phase: phase.into(),
            device_id: runtime.config.device_id.clone(),
            app_version: service.app_version.into(),
            build_id: service.build_id.into(),
            service_start_count: service.service_start_count,
            pending_event_count: service.pending_event_count as u64,
            diagnostic: diagnostic.or(service.wlan_listener_error),
            last_error: service.last_error.filter(|s| !s.is_empty()),
            devices,
            ble,
            p2p,
        }
    }
}
