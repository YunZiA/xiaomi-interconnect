use super::{client::HotspotApi, AppResult, HotspotDeviceView, HotspotState};
use crate::ipc::protocol::hotspot_rpc;

impl HotspotApi<'_> {
    pub(crate) fn snapshot(&self) -> HotspotState {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_blocking(hotspot_rpc::Snapshot)
                .unwrap_or_else(|_| HotspotState {
                    hotspot_devices: Vec::new(),
                });
        }
        HotspotState {
            hotspot_devices: self
                .0
                .runtime()
                .expect("HotspotApi::snapshot 进程内路径缺少 Runtime")
                .plugin_host
                .hotspot
                .all_device_states()
                .iter()
                .map(HotspotDeviceView::from_device_state)
                .collect(),
        }
    }

    pub(crate) async fn set_enabled(&self, device_id: String, enabled: bool) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(hotspot_rpc::SetEnabled { device_id, enabled })
                .await;
        }
        self.0
            .run(move |rt| {
                if enabled {
                    rt.start_hotspot(&device_id, 0, 0)?;
                } else {
                    rt.stop_hotspot(&device_id)?;
                }
                Ok(())
            })
            .await
    }

    /// 手动请求本机连接指定设备已开启的个人热点 Wi-Fi。
    pub(crate) async fn connect_wifi(&self, device_id: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(hotspot_rpc::ConnectWifi { device_id }).await;
        }
        self.0
            .run(move |rt| {
                rt.connect_hotspot_wifi(&device_id)?;
                Ok(())
            })
            .await
    }
}
