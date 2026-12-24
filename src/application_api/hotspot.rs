use super::{client::HotspotApi, AppClient, AppResult, HotspotDeviceView, HotspotState};
use crate::ipc::protocol::{RpcRequest, RpcResponse};

impl HotspotApi<'_> {
    pub(crate) fn snapshot(&self) -> HotspotState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::HotspotSnapshot) {
                Ok(RpcResponse::HotspotState(state)) => state,
                _ => HotspotState {
                    hotspot_devices: Vec::new(),
                },
            };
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
            return match ipc
                .request_async(RpcRequest::HotspotSetEnabled { device_id, enabled })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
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
            return match ipc
                .request_async(RpcRequest::HotspotConnectWifi { device_id })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                rt.connect_hotspot_wifi(&device_id)?;
                Ok(())
            })
            .await
    }
}
