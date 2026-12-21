//! Device profile sharing over `shared_channel` (ServiceType 128).
//!
//! Mirrors `com.milink.deviceprofile` from `com.milink.service`:
//! * `SharedChannelReceiver` routes `EXTRA_SHARE_CHANNEL_DATA` to the profile
//!   service; the first byte is the command
//!   (`0x00` request / `0x01` response — `z9.a.f51992a`/`f51993b`).
//! * Request: `[0x00, serviceType]`.
//! * Response: `[0x01, serviceType, battery, chargingState]`; the battery
//!   bytes are only present when `serviceType & 0x80` is set, which is true
//!   for the only confirmed type, `DEVICE_INFO_SERVICE_TYPE = 128`
//!   (`DeviceProfileManagerProxy.i`).
//! * `RemoteDeviceInfo{devId, battery, chargingState, updateTime}` is cached
//!   per peer; `InitialSync` gates callers until the first sync completes or
//!   its timeout elapses (`api/InitialSync.java`).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::services::shared_channel::router::SharedChannelHandler;
use crate::services::{service_mask, InterconnectService};

/// `Constants.ServiceType.DEVICE_INFO_SERVICE_TYPE`.
pub const DEVICE_INFO_SERVICE_TYPE: u8 = 128;

/// `Constants.Code` results.
pub mod code {
    pub const SUCCESS: i32 = 0;
    pub const FAIL_INIT: i32 = 10;
    pub const FAIL_SHARED_CHANNEL: i32 = 11;
    pub const FAIL_SEND_PACKET: i32 = 12;
}

/// Command bytes (`z9.a`).
pub const CMD_REQUEST: u8 = 0;
pub const CMD_RESPONSE: u8 = 1;

/// `api/RemoteDeviceInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDeviceInfo {
    pub dev_id: String,
    pub battery: Option<u8>,
    pub charging_state: Option<u8>,
    pub update_time: Option<u64>,
}

impl RemoteDeviceInfo {
    pub fn is_charging(&self) -> bool {
        self.charging_state.map(|state| state != 0).unwrap_or(false)
    }
}

/// One deviceprofile shared-channel frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceProfilePacket {
    /// `[0x00, serviceType]`.
    Request { service_type: u8 },
    /// `[0x01, serviceType, battery, chargingState]`.
    Response {
        service_type: u8,
        battery: Option<u8>,
        charging_state: Option<u8>,
    },
}

impl DeviceProfilePacket {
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

    /// Encode the 10-byte battery response layout used by
    /// `DeviceProfileManagerService.c` (`[0x01, serviceType, battery, charging, 0..0]`).
    pub fn encode_padded(&self) -> Vec<u8> {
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
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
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

/// Host hook reporting the local battery: `(percentage, charging_state)`.
pub type BatteryProvider = Arc<dyn Fn() -> Option<(u8, u8)> + Send + Sync>;

/// `api/InitialSync` — one-shot gate with timeout.
#[derive(Debug)]
struct InitialSyncGate {
    state: Mutex<InitialSyncState>,
    signal: Condvar,
    timeout: Duration,
}

#[derive(Debug, Default)]
struct InitialSyncState {
    done: bool,
    success: bool,
    started: Option<Instant>,
}

impl InitialSyncGate {
    fn new(timeout: Duration) -> Self {
        Self {
            state: Mutex::new(InitialSyncState::default()),
            signal: Condvar::new(),
            timeout,
        }
    }

    fn begin(&self) {
        let mut state = self.state.lock().unwrap();
        state.started = Some(Instant::now());
    }

    fn finish(&self, success: bool) {
        let mut state = self.state.lock().unwrap();
        state.done = true;
        state.success = success;
        self.signal.notify_all();
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        *state = InitialSyncState::default();
    }

    /// `waitForInitIfNeed` — `true` when a sync completed successfully.
    fn wait(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.unwrap_or(self.timeout);
        let mut state = self.state.lock().unwrap();
        let started = match state.started {
            Some(started) => started,
            None => {
                state.started = Some(Instant::now());
                Instant::now()
            }
        };
        loop {
            if state.done {
                return state.success;
            }
            let elapsed = started.elapsed();
            if elapsed >= deadline {
                return false;
            }
            let (next, _) = self
                .signal
                .wait_timeout(state, deadline - elapsed)
                .unwrap();
            state = next;
        }
    }

    fn is_done(&self) -> bool {
        self.state.lock().unwrap().done
    }
}

/// Device profile service.
pub struct DeviceProfileService {
    local_device_id: String,
    battery: Mutex<Option<BatteryProvider>>,
    remote: Mutex<HashMap<String, RemoteDeviceInfo>>,
    initial_sync: InitialSyncGate,
}

impl DeviceProfileService {
    pub fn new(local_device_id: impl Into<String>, initial_sync_timeout: Duration) -> Self {
        Self {
            local_device_id: local_device_id.into(),
            battery: Mutex::new(None),
            remote: Mutex::new(HashMap::new()),
            initial_sync: InitialSyncGate::new(initial_sync_timeout),
        }
    }

    pub fn local_device_id(&self) -> &str {
        &self.local_device_id
    }

    pub fn set_battery_provider(&self, provider: BatteryProvider) {
        *self.battery.lock().unwrap() = Some(provider);
    }

    fn local_battery(&self) -> Option<(u8, u8)> {
        self.battery
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|provider| provider())
    }

    /// Request payload asking `device_id` to report `DEVICE_INFO_SERVICE_TYPE`.
    pub fn build_device_info_request(&self) -> Vec<u8> {
        DeviceProfilePacket::request(DEVICE_INFO_SERVICE_TYPE).encode()
    }

    /// `DeviceProfileManager.getRemoteDeviceInfo(devId)`.
    pub fn remote_device_info(&self, device_id: &str) -> Option<RemoteDeviceInfo> {
        self.remote.lock().unwrap().get(device_id).cloned()
    }

    pub fn remote_devices(&self) -> Vec<RemoteDeviceInfo> {
        self.remote.lock().unwrap().values().cloned().collect()
    }

    pub fn initial_sync_done(&self) -> bool {
        self.initial_sync.is_done()
    }

    /// `InitialSync.waitForInitIfNeed` for callers that must wait.
    pub fn wait_for_initial_sync(&self, timeout: Option<Duration>) -> bool {
        self.initial_sync.wait(timeout)
    }

    pub fn reset_initial_sync(&self) {
        self.initial_sync.reset();
    }

    /// Handle one inbound shared-channel payload for this business.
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
                let battery = self.local_battery();
                Some(DeviceProfilePacket::response(DEVICE_INFO_SERVICE_TYPE, battery).encode())
            }
            DeviceProfilePacket::Response {
                service_type,
                battery,
                charging_state,
            } => {
                if service_type != DEVICE_INFO_SERVICE_TYPE {
                    return None;
                }
                let mut remote = self.remote.lock().unwrap();
                let entry = remote
                    .entry(device_id.to_owned())
                    .or_insert_with(|| RemoteDeviceInfo {
                        dev_id: device_id.to_owned(),
                        ..Default::default()
                    });
                if battery.is_some() {
                    entry.battery = battery;
                    entry.charging_state = charging_state;
                    entry.update_time = Some(unix_millis());
                }
                drop(remote);
                self.initial_sync.finish(true);
                None
            }
        }
    }
}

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

    async fn on_start(&self) -> anyhow::Result<()> {
        self.initial_sync.begin();
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        _peer_id: &str,
        _transport: &dyn crate::transport::TransportConnection,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> anyhow::Result<()> {
        self.handle_data(peer_id, 0, payload);
        Ok(())
    }

    async fn on_connection_closed(&self, _peer_id: &str) {}

    async fn on_stop(&self) -> anyhow::Result<()> {
        self.remote.lock().unwrap().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_roundtrip_and_reject_malformed() {
        let request = DeviceProfilePacket::request(DEVICE_INFO_SERVICE_TYPE);
        assert_eq!(request.encode(), [0x00, 0x80]);
        assert_eq!(DeviceProfilePacket::decode(&[0x00, 0x80]).unwrap(), request);

        let response = DeviceProfilePacket::response(DEVICE_INFO_SERVICE_TYPE, Some((87, 1)));
        assert_eq!(response.encode(), [0x01, 0x80, 87, 1]);
        assert_eq!(
            response.encode_padded(),
            [0x01, 0x80, 87, 1, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            DeviceProfilePacket::decode(&[0x01, 0x80, 87, 1]).unwrap(),
            response
        );
        assert_eq!(
            DeviceProfilePacket::decode(&[0x01, 0x80, 87, 1, 0, 0, 0, 0, 0, 0]).unwrap(),
            response
        );
        assert!(DeviceProfilePacket::decode(&[]).is_err());
        assert!(DeviceProfilePacket::decode(&[0x00]).is_err());
        assert!(DeviceProfilePacket::decode(&[0x00, 0x80, 1]).is_err());
        assert!(DeviceProfilePacket::decode(&[0x01, 0x80, 1]).is_err());
        assert!(DeviceProfilePacket::decode(&[0x07, 0x80]).is_err());
    }

    #[test]
    fn request_returns_local_battery_and_response_updates_cache() {
        let service = DeviceProfileService::new("linux-did", Duration::from_millis(50));
        service.set_battery_provider(Arc::new(|| Some((64, 0))));

        let reply = service
            .handle_data("phone", 1, &[0x00, 0x80])
            .expect("device info response");
        assert_eq!(reply, [0x01, 0x80, 64, 0]);
        assert!(!service.initial_sync_done());

        service.handle_data("phone", 1, &[0x01, 0x80, 92, 1]);
        let remote = service.remote_device_info("phone").unwrap();
        assert_eq!(remote.battery, Some(92));
        assert!(remote.is_charging());
        assert!(remote.update_time.is_some());
        assert!(service.initial_sync_done());

        assert!(service.handle_data("phone", 1, &[0x00, 0x42]).is_none());
    }

    #[test]
    fn initial_sync_times_out_without_response() {
        let service = DeviceProfileService::new("linux-did", Duration::from_millis(30));
        assert!(!service.wait_for_initial_sync(Some(Duration::from_millis(40))));
        service.handle_data("phone", 0, &[0x01, 0x80, 10, 0]);
        assert!(service.wait_for_initial_sync(Some(Duration::from_millis(10))));
    }
}
