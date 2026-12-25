//! 基于 `shared_channel` 的设备信息共享（`ServiceType = 128`）。
//!
//! 对齐 `com.milink.service` 中的 `com.milink.deviceprofile`：
//! * `SharedChannelReceiver` 将 `EXTRA_SHARE_CHANNEL_DATA` 路由给 profile 服务，
//!   首字节为命令字（`0x00` 请求 / `0x01` 响应，对应 `z9.a.f51992a` / `f51993b`）。
//! * 请求格式：`[0x00, serviceType]`。
//! * 响应格式：`[0x01, serviceType, battery, chargingState]`；仅当 `serviceType & 0x80`
//!   置位时才携带电量与充电状态字节（目前已确认的类型仅 `DEVICE_INFO_SERVICE_TYPE = 128`，
//!   对应 `DeviceProfileManagerProxy.i`）。
//! * 按对端缓存 `RemoteDeviceInfo{devId, battery, chargingState, updateTime}`；
//!   `InitialSync` 门控会记录首次同步完成状态。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::services::shared_channel::router::SharedChannelHandler;
use crate::services::{service_mask, InterconnectService};

/// 对应 `Constants.ServiceType.DEVICE_INFO_SERVICE_TYPE`。
pub const DEVICE_INFO_SERVICE_TYPE: u8 = 128;

/// 预留状态码模块（对应 `Constants.Code`）。
pub mod code {
}

/// 命令字节（对应 `z9.a`）。
pub const CMD_REQUEST: u8 = 0;
pub const CMD_RESPONSE: u8 = 1;

/// 对端设备信息快照（对应 `api/RemoteDeviceInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDeviceInfo {
    pub dev_id: String,
    pub battery: Option<u8>,
    pub charging_state: Option<u8>,
    pub update_time: Option<u64>,
    /// 云端只是上次上报的状态，不能据此推断本地在线或已连接。
    pub from_cloud: bool,
}

impl RemoteDeviceInfo {
    pub fn is_charging(&self) -> bool {
        self.charging_state.map(|state| state != 0).unwrap_or(false)
    }
}

/// 单帧 deviceprofile 共享通道报文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceProfilePacket {
    /// `[0x00, serviceType]` 请求帧。
    Request { service_type: u8 },
    /// `[0x01, serviceType, battery, chargingState]` 响应帧。
    Response {
        service_type: u8,
        battery: Option<u8>,
        charging_state: Option<u8>,
    },
}

impl DeviceProfilePacket {
#[cfg(target_os = "linux")]
    pub fn request(service_type: u8) -> Self {
        Self::Request { service_type }
    }

    pub fn response(service_type: u8, battery: Option<(u8, u8)>) -> Self {
        Self::Response {
            service_type,
            battery: battery.map(|(level, _)| level),
            charging_state: battery.map(|(_, state)| state),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Request { service_type } => vec![CMD_REQUEST, *service_type],
            Self::Response {
                service_type,
                battery,
                charging_state,
            } => {
                if service_type & 0x80 != 0 {
                    vec![
                        CMD_RESPONSE,
                        *service_type,
                        battery.unwrap_or(0),
                        charging_state.unwrap_or(0),
                    ]
                } else {
                    vec![CMD_RESPONSE, *service_type]
                }
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let bytes = if bytes.len() >= 3
            && matches!(bytes[0], 0x02 | 0x05)
            && matches!(bytes[1], CMD_REQUEST | CMD_RESPONSE)
        {
            &bytes[1..]
        } else {
            bytes
        };
        let command = *bytes
            .first()
            .ok_or_else(|| anyhow::anyhow!("empty deviceprofile payload"))?;
        let service_type = *bytes
            .get(1)
            .ok_or_else(|| anyhow::anyhow!("truncated deviceprofile payload"))?;
        match command {
            CMD_REQUEST => {
                if bytes.len() != 2 {
                    anyhow::bail!("deviceprofile request must be exactly 2 bytes");
                }
                Ok(Self::Request { service_type })
            }
            CMD_RESPONSE => {
                if service_type & 0x80 != 0 {
                    if bytes.len() < 4 {
                        anyhow::bail!(
                            "deviceprofile response with battery must be at least 4 bytes"
                        );
                    }
                    Ok(Self::Response {
                        service_type,
                        battery: Some(bytes[2]),
                        charging_state: Some(bytes[3]),
                    })
                } else {
                    if bytes.len() != 2 {
                        anyhow::bail!("deviceprofile response without battery must be 2 bytes");
                    }
                    Ok(Self::Response {
                        service_type,
                        battery: None,
                        charging_state: None,
                    })
                }
            }
            other => anyhow::bail!("unknown deviceprofile command 0x{other:02X}"),
        }
    }
}

/// 宿主注入的本机电量提供钩子：返回 `(百分比, 充电状态)`。
pub type BatteryProvider = Arc<dyn Fn() -> Option<(u8, u8)> + Send + Sync>;

/// 仅保存已接收的设备信息与首次同步标记；恢复时必须同时清空，避免显示已完成的空快照。
#[derive(Default)]
struct DeviceProfileState {
    remote: HashMap<String, RemoteDeviceInfo>,
    cloud: HashMap<String, RemoteDeviceInfo>,
    initial_sync_done: bool,
}

/// 设备信息共享服务。
pub struct DeviceProfileService {
    battery: Option<BatteryProvider>,
    state: Mutex<DeviceProfileState>,
}

impl DeviceProfileService {
    pub fn new() -> Self {
        Self {
            battery: None,
            state: Mutex::new(DeviceProfileState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DeviceProfileState> {
        crate::host::lock_policy::reset_cache(&self.state, "设备电量快照")
    }


    /// 启动装配时注入宿主电池探测；业务不访问平台设备文件或电源 API。
    pub fn with_battery_provider(mut self, provider: BatteryProvider) -> Self {
        self.battery = Some(provider);
        self
    }

    fn local_battery(&self) -> Option<(u8, u8)> {
        self.battery.as_ref().and_then(|provider| provider()).filter(|(level, _)| *level <= 100)
    }

    /// 查询指定对端的缓存设备信息（对应 `DeviceProfileManager.getRemoteDeviceInfo(devId)`）。
    pub fn remote_device_info(&self, device_id: &str) -> Option<RemoteDeviceInfo> {
        self.remote_devices().into_iter().find(|info| info.dev_id.eq_ignore_ascii_case(device_id))
    }

    pub fn remote_devices(&self) -> Vec<RemoteDeviceInfo> {
        let state = self.state();
        merge::combine(&state.remote, &state.cloud, unix_millis())
    }

    pub fn initial_sync_done(&self) -> bool {
        self.state().initial_sync_done
    }

    /// 处理来自 `shared_channel` 的单条入站设备信息载荷。
    pub fn handle_data(
        &self,
        device_id: &str,
        _channel_id: i32,
        data: &[u8],
    ) -> Option<Vec<u8>> {
        let packet = match DeviceProfilePacket::decode(data) {
            Ok(packet) => packet,
            Err(error) => {
                tracing::debug!(%device_id, %error, "deviceprofile payload rejected");
                return None;
            }
        };
        match packet {
            DeviceProfilePacket::Request { service_type } => {
                if service_type != DEVICE_INFO_SERVICE_TYPE {
                    tracing::debug!(
                        %device_id,
                        service_type,
                        "deviceprofile request for unsupported service type"
                    );
                    return None;
                }
                // 该类型要求 0..=100 的真实百分比，协议未确认未知电量哨兵。
                let battery = self.local_battery()?;
                Some(DeviceProfilePacket::response(DEVICE_INFO_SERVICE_TYPE, Some(battery)).encode())
            }
            DeviceProfilePacket::Response {
                service_type,
                battery,
                charging_state,
            } => {
                if service_type != DEVICE_INFO_SERVICE_TYPE {
                    return None;
                }
                let mut state = self.state();
                let entry = state.remote
                    .entry(device_id.to_ascii_uppercase())
                    .or_insert_with(|| RemoteDeviceInfo {
                        dev_id: device_id.to_owned(),
                        ..Default::default()
                    });
                if battery.is_some_and(|level| level <= 100) {
                    entry.battery = battery;
                    entry.charging_state = charging_state;
                    entry.update_time = Some(unix_millis());
                }
                state.initial_sync_done = true;
                None
            }
        }
    }
}

mod merge;
pub(crate) mod cloud;

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

impl SharedChannelHandler for DeviceProfileService {
    fn handler_name(&self) -> &'static str {
        "deviceprofile"
    }

    fn handle_data(&self, device_id: &str, channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
        DeviceProfileService::handle_data(self, device_id, channel_id, data)
    }
}

impl InterconnectService for DeviceProfileService {
    fn service_name(&self) -> &'static str {
        "deviceprofile"
    }

    fn service_mask(&self) -> u32 {
        service_mask::DEVICE_PROFILE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_profile_snapshot_resets_sync_marker_and_rebuilds_from_next_response() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let service = DeviceProfileService::new();
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut state = service.state.lock().unwrap();
            state.initial_sync_done = true;
            state.remote.insert("fixture-old-peer".into(), RemoteDeviceInfo::default());
            panic!("模拟同步快照更新中断");
        })).is_err());
        assert!(service.remote_devices().is_empty());
        assert!(!service.initial_sync_done());
        let frame = DeviceProfilePacket::response(DEVICE_INFO_SERVICE_TYPE, Some((50, 0))).encode();
        service.handle_data("fixture-new-peer", 1, &frame);
        assert!(service.initial_sync_done());
        assert!(service.remote_device_info("fixture-old-peer").is_none());
        assert_eq!(service.remote_device_info("fixture-new-peer").unwrap().battery, Some(50));
    }

    #[test]
    fn device_info_uses_provider_and_does_not_report_unknown_as_empty_battery() {
        let request = DeviceProfilePacket::Request { service_type: DEVICE_INFO_SERVICE_TYPE }.encode();
        let absent = DeviceProfileService::new();
        assert_eq!(absent.handle_data("fixture-peer", 1, &request), None);
        let supplied = DeviceProfileService::new().with_battery_provider(Arc::new(|| Some((76, 1))));
        assert_eq!(supplied.handle_data("fixture-peer", 1, &request), Some(vec![CMD_RESPONSE, DEVICE_INFO_SERVICE_TYPE, 76, 1]));
        let invalid = DeviceProfileService::new().with_battery_provider(Arc::new(|| Some((255, 1))));
        assert_eq!(invalid.handle_data("fixture-peer", 1, &request), None);
    }
}

