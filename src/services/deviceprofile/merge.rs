//! 云端电量按本机身份维护，重新关联时先撤销旧结果。在线状态和机型仍由已认证连接维护。

use super::{DeviceProfileService, RemoteDeviceInfo};
use std::collections::HashMap;

pub(super) fn combine(
    local: &HashMap<String, RemoteDeviceInfo>,
    cloud: &HashMap<String, RemoteDeviceInfo>,
    now_ms: u64,
) -> Vec<RemoteDeviceInfo> {
    let mut merged = local.clone();
    for (id, backup) in cloud {
        let use_cloud = merged.get(id).is_none_or(|live| {
            live.battery.is_none() || (live.update_time.is_some_and(|ts| now_ms.saturating_sub(ts) > 120_000)
                && backup.update_time > live.update_time)
        });
        if use_cloud {
            merged.insert(id.clone(), backup.clone());
        }
    }
    merged.into_values().collect()
}

impl DeviceProfileService {
    pub(crate) fn clear_peer_status(&self) {
        *self.state() = Default::default();
    }

    /// 未提供充电状态时保留未知。缺少上报时间的记录不能覆盖已有带时间的读数。
    pub(crate) fn update_cloud_battery(
        &self, id: &str, level: u8, charging: Option<bool>, update_ms: Option<u64>,
    ) {
        if level > 100 || id.is_empty() { return; }
        let key = id.to_ascii_uppercase();
        let mut state = self.state();
        if state.cloud.get(&key).is_some_and(|old| old.update_time > update_ms) { return; }
        state.cloud.insert(key, RemoteDeviceInfo {
            dev_id: id.to_owned(),
            battery: Some(level),
            charging_state: charging.map(u8::from),
            update_time: update_ms,
            from_cloud: true,
        });
    }

    pub(crate) fn forget_cloud_battery(&self, id: &str) {
        self.state().cloud.remove(&id.to_ascii_uppercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_local_beats_cloud_until_stale_and_older_cloud_never_replaces_newer() {
        let service = DeviceProfileService::new();
        service.update_cloud_battery("fixture", 62, Some(true), Some(130_000));
        service.update_cloud_battery("FIXTURE", 41, None, Some(80_000));
        let backup = service.remote_device_info("fixture").unwrap();
        assert_eq!(backup.battery, Some(62));
        assert!(backup.from_cloud && backup.is_charging());
        service.handle_data("fixture", 0, &[1, 128, 48, 0]);
        let mut state = service.state();
        state.remote.get_mut("FIXTURE").unwrap().update_time = Some(10_000);
        assert_eq!(combine(&state.remote, &state.cloud, 110_000)[0].battery, Some(48));
        assert_eq!(combine(&state.remote, &state.cloud, 140_000)[0].battery, Some(62));
        drop(state);
        service.clear_peer_status();
        assert!(service.remote_devices().is_empty());
    }
}
