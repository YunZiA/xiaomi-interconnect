use super::{client::HotspotApi, AppResult, HotspotDeviceView, HotspotState};

impl HotspotApi<'_> {
    pub(crate) fn snapshot(&self) -> HotspotState {
        HotspotState {
            hotspot_devices: self
                .0
                .runtime
                .plugin_host
                .hotspot
                .all_device_states()
                .iter()
                .map(HotspotDeviceView::from_device_state)
                .collect(),
        }
    }

    pub(crate) async fn set_enabled(&self, device_id: String, enabled: bool) -> AppResult<()> {
        self.0
            .run(move |rt| {
                if enabled {
                    rt.start_hotspot(&device_id, 0, 0)?;
                } else {
                    rt.stop_hotspot(&device_id);
                }
                Ok(())
            })
            .await
    }
}
