use super::{client::DeviceApi, AppResult, DeviceInfo, DeviceState};
use crate::runtime::sync_state::SyncState;

impl DeviceApi<'_> {
    /// 只等待刷新请求提交，设备出现由订阅通知。
    pub(crate) async fn refresh(&self) -> AppResult<()> {
        self.0
            .run(|runtime| {
                runtime.request_ble_refresh();
                Ok(())
            })
            .await
    }

    pub(crate) fn snapshot(&self) -> DeviceState {
        let runtime = &self.0.runtime;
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
