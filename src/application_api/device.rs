use super::{client::DeviceApi, AppClient, AppResult, CloudPeerOptions, DeviceInfo, DeviceState};
use crate::ipc::protocol::{RpcRequest, RpcResponse};
use crate::runtime::sync_state::SyncState;

impl DeviceApi<'_> {
    /// 未传变更时只刷新候选列表。变更携带的是后台签发的当前设备选择范围和目标摘要。
    pub(crate) async fn cloud_peer_options(
        &self, target: String, change: Option<(String, Option<String>)>,
    ) -> AppResult<CloudPeerOptions> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::DeviceCloudPeers { target, change }).await? {
                RpcResponse::CloudPeerOptions(options) => Ok(options),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let runtime = self.0.active_runtime()?.clone();
        let trace = crate::host::logging::Trace::background(crate::host::logging::Operation::Device);
        let result = crate::host::async_rt::spawn(trace.scope(async move {
            runtime.cloud_peer_options(&target, change).await
        })).await.map_err(|_| super::AppError::Cancelled)?;
        result.map_err(|_| super::AppError::Internal("cloud_peer_unavailable".into()))
    }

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
                    firewall: Default::default(),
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
        let firewall = self.0.diagnostics().firewall(&service);
        let profiles = runtime.plugin_host.deviceprofile.remote_devices();
        let devices = service
            .devices
            .iter()
            .map(|item| {
                let mut device = DeviceInfo::from_snapshot_item(item);
                let profile = profiles.iter().find(|info| info.dev_id.eq_ignore_ascii_case(&device.id))
                    .or_else(|| {
                        if profiles.is_empty() { return None; }
                        let id = runtime.resolve_sdk_peer(&device.id)?.to_string();
                        profiles.iter().find(|info| info.dev_id.eq_ignore_ascii_case(&id))
                    });
                if let Some(info) = profile {
                    device.battery = info.battery.filter(|value| *value <= 100);
                    device.battery_charging = info.charging_state.map(|v| v != 0);
                    device.battery_updated_ms = info.update_time;
                    device.battery_from_cloud = info.from_cloud;
                }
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
            device_id: runtime.local_application_id(),
            app_version: service.app_version.into(),
            build_id: service.build_id.into(),
            service_start_count: service.service_start_count,
            pending_event_count: service.pending_event_count as u64,
            diagnostic: diagnostic.or(service.wlan_listener_error),
            last_error: service.last_error.filter(|s| !s.is_empty()),
            devices,
            ble,
            p2p,
            firewall,
        }
    }
}
