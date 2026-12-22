//! 小米一键手机热点（`com.xiaomi.hyperConnect:LyraAccountApService`）协议与服务实现。
//!
//! 协议与报文结构对应 macOS `HyperConnectSDK.framework`：
//! - `HCNCProtocolHeader`（`0x9633f4..0x963640`）
//! - `HCNCOpenHotspotBackMessagePayload` 及其子类（`0x9636bc..0x964410`）
//! - `HCNCMessageManager`（`0x9647f4..0x964c58`）
//! - `HCNCHotspotManager`（`0x957f40..0x963350`）

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, RwLock};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::services::{service_mask, InterconnectService};

pub const HOTSPOT_SERVICE_NAME: &str = "LyraAccountApService";
pub const HOTSPOT_FULL_SERVICE_NAME: &str = "com.xiaomi.hyperConnect:LyraAccountApService";
pub const HOTSPOT_PROTOCOL_VERSION: u8 = 3;
pub const HOTSPOT_HEADER_LEN: usize = 4;
pub const HOTSPOT_DEFAULT_LINE_TYPE: u8 = 3;

/// `HCNCProtocolHeader.messageType` 报文类型常量（对应 `HCNCMessageManager` 与 `factoryMethodPayload:`）。
pub mod msg_type {
    /// 电脑 -> 手机：请求手机开启个人热点（`HCNCOpenHotspotBackRequestOpenMessagePayload`）。
    pub const REQUEST_OPEN_HOTSPOT: u8 = 1;
    /// 手机 -> 电脑：手机热点开启成功，返回 SSID 与密码（`HCNCOpenHotspotBackOpenSuccessMessagePayload`）。
    pub const RESPONSE_OPEN_SUCCESS: u8 = 2;
    /// 手机 -> 电脑：热点开启进度或错误码（`HCNCOpenHotspotBackOpeningStatusMessagePayload`）。
    pub const RESPONSE_OPENING_STATUS: u8 = 3;
    /// 手机 -> 电脑：手机网络与 SoftAP 可用状态（`HCNCOpenHotspotBackNetworkingStatusPayload`）。
    pub const RESPONSE_NETWORKING_STATUS: u8 = 5;
    /// 电脑 -> 手机：查询手机网络状态（`getRequestNetworkingStatusMessageData`）。
    pub const REQUEST_NETWORKING_STATUS: u8 = 6;
    /// 手机 -> 电脑：手机移动网络状态（`HCNCHotspotGetMiPhoneNetworkStatusPayload`）。
    pub const RESPONSE_MI_PHONE_NETWORK_STATUS: u8 = 7;
    /// 电脑 -> 手机：开启手机自动热点开关（`getReqeustOpenAutoHotspotSwitchMessageData`）。
    pub const REQUEST_OPEN_AUTO_HOTSPOT_SWITCH: u8 = 8;
    /// 电脑 -> 手机：请求手机关闭个人热点（`getRequestCloseHotspotMessageDataWithAutoHotspot`）。
    pub const REQUEST_CLOSE_HOTSPOT: u8 = 20;
    /// 电脑 -> 手机：查询已连接手机热点的设备数量（`getRequestMiDeviceLinkedDevNumbersMessageData`）。
    pub const REQUEST_LINKED_DEVICE_NUMBERS: u8 = 23;
    /// 手机 -> 电脑：返回已连接手机热点的设备数量（`HCNCGetMiDeviceLinkedDeviceNumbersPayload`）。
    pub const RESPONSE_LINKED_DEVICE_NUMBERS: u8 = 24;
}

/// 4 字节热点协议帧头（`[version: u8][message_type: u8][payload_len: u16_be]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotspotProtocolHeader {
    pub version: u8,
    pub message_type: u8,
    pub payload_length: u16,
}

impl HotspotProtocolHeader {
    pub fn new(message_type: u8, payload_length: u16) -> Self {
        Self {
            version: HOTSPOT_PROTOCOL_VERSION,
            message_type,
            payload_length,
        }
    }

    pub fn encode(&self) -> [u8; HOTSPOT_HEADER_LEN] {
        let len_be = self.payload_length.to_be_bytes();
        [self.version, self.message_type, len_be[0], len_be[1]]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HOTSPOT_HEADER_LEN {
            bail!(
                "HotspotProtocolHeader too short: {} < {}",
                bytes.len(),
                HOTSPOT_HEADER_LEN
            );
        }
        let version = bytes[0];
        let message_type = bytes[1];
        let payload_length = u16::from_be_bytes([bytes[2], bytes[3]]);
        Ok(Self {
            version,
            message_type,
            payload_length,
        })
    }
}

/// 请求开启热点载荷 `HCNCOpenHotspotBackRequestOpenMessagePayload`（`message_type = 1`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestOpenHotspotPayload {
    pub auto_type: u8,
    pub frequency_band: u8,
    pub line_type: u8,
}

impl Default for RequestOpenHotspotPayload {
    fn default() -> Self {
        Self {
            auto_type: 0,
            frequency_band: 0,
            line_type: HOTSPOT_DEFAULT_LINE_TYPE,
        }
    }
}

/// 热点开启成功响应载荷 `HCNCOpenHotspotBackOpenSuccessMessagePayload`（`message_type = 2`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenHotspotSuccessPayload {
    pub auto_type: u8,
    pub battery: u8,
    pub encrypt_type: u8,
    pub frequency_band: u8,
    pub ssid: String,
    pub password: String,
}

/// 手机网络状态响应载荷 `HCNCOpenHotspotBackNetworkingStatusPayload`（`message_type = 5`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkingStatusPayload {
    pub auto_type: u8,
    pub online: u8,
    pub offline_reason: u8,
    pub softap_disable_reason: u8,
    pub network_type: u8,
}

/// 解析后的 `HCNCOpenHotspotMessage` 热点协议消息帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotspotMessage {
    /// `type = 1`：电脑请求手机开启个人热点。
    RequestOpen(RequestOpenHotspotPayload),
    /// `type = 2`：手机通知热点已开启并返回 SSID 与密码。
    OpenSuccess(OpenHotspotSuccessPayload),
    /// `type = 3`：手机上报热点开启状态或错误码。
    OpeningStatus { error_status: u8 },
    /// `type = 5`：手机上报移动网络与 SoftAP 状态。
    NetworkingStatus(NetworkingStatusPayload),
    /// `type = 6`：电脑查询手机网络状态。
    RequestNetworkingStatus,
    /// `type = 7`：手机上报移动蜂窝网络状态。
    MiPhoneNetworkStatus { status: u8 },
    /// `type = 8`：电脑请求开启手机自动热点开关。
    RequestOpenAutoHotspotSwitch,
    /// `type = 20`：电脑请求关闭手机个人热点。
    RequestCloseHotspot,
    /// `type = 23`：电脑查询手机热点已连接客户端数量。
    RequestLinkedDeviceNumbers,
    /// `type = 24`：手机返回热点已连接客户端数量。
    LinkedDeviceNumbers { count: u8 },
    /// 未识别的未来扩展报文类型。
    Unknown { message_type: u8, payload: Vec<u8> },
}

impl HotspotMessage {
    pub fn message_type(&self) -> u8 {
        match self {
            Self::RequestOpen(_) => msg_type::REQUEST_OPEN_HOTSPOT,
            Self::OpenSuccess(_) => msg_type::RESPONSE_OPEN_SUCCESS,
            Self::OpeningStatus { .. } => msg_type::RESPONSE_OPENING_STATUS,
            Self::NetworkingStatus(_) => msg_type::RESPONSE_NETWORKING_STATUS,
            Self::RequestNetworkingStatus => msg_type::REQUEST_NETWORKING_STATUS,
            Self::MiPhoneNetworkStatus { .. } => msg_type::RESPONSE_MI_PHONE_NETWORK_STATUS,
            Self::RequestOpenAutoHotspotSwitch => msg_type::REQUEST_OPEN_AUTO_HOTSPOT_SWITCH,
            Self::RequestCloseHotspot => msg_type::REQUEST_CLOSE_HOTSPOT,
            Self::RequestLinkedDeviceNumbers => msg_type::REQUEST_LINKED_DEVICE_NUMBERS,
            Self::LinkedDeviceNumbers { .. } => msg_type::RESPONSE_LINKED_DEVICE_NUMBERS,
            Self::Unknown { message_type, .. } => *message_type,
        }
    }

    /// 编码为线缆格式（对应 `HCNCMessageManager` 与 `HCNCOpenHotspotMessage::getMessageData`）。
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        match self {
            Self::RequestOpen(req) => {
                payload.push(req.auto_type);
                payload.push(req.frequency_band);
                payload.push(req.line_type);
            }
            Self::OpenSuccess(ok) => {
                let ssid_bytes = ok.ssid.as_bytes();
                let pwd_bytes = ok.password.as_bytes();
                payload.push(ok.auto_type);
                payload.push(ok.battery);
                payload.push(ok.encrypt_type);
                payload.push(ok.frequency_band);
                payload.push(ssid_bytes.len() as u8);
                payload.extend_from_slice(ssid_bytes);
                payload.push(pwd_bytes.len() as u8);
                payload.extend_from_slice(pwd_bytes);
            }
            Self::OpeningStatus { error_status } => {
                payload.push(*error_status);
            }
            Self::NetworkingStatus(st) => {
                payload.push(st.auto_type);
                payload.push(st.online);
                payload.push(st.offline_reason);
                payload.push(st.softap_disable_reason);
                payload.push(st.network_type);
            }
            Self::MiPhoneNetworkStatus { status } => {
                payload.push(*status);
            }
            Self::LinkedDeviceNumbers { count } => {
                payload.push(*count);
            }
            Self::RequestNetworkingStatus
            | Self::RequestOpenAutoHotspotSwitch
            | Self::RequestCloseHotspot
            | Self::RequestLinkedDeviceNumbers => {}
            Self::Unknown { payload: raw, .. } => {
                payload.extend_from_slice(raw);
            }
        }
        let header = HotspotProtocolHeader::new(self.message_type(), payload.len() as u16);
        let mut out = Vec::with_capacity(HOTSPOT_HEADER_LEN + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&payload);
        out
    }

    /// 从线缆帧解码（对应 `+[HCNCOpenHotspotBackMessagePayload factoryMethodPayload:]`）。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let header = HotspotProtocolHeader::decode(bytes)?;
        let body = &bytes[HOTSPOT_HEADER_LEN..];
        if (header.payload_length as usize) > body.len() {
            bail!(
                "HotspotMessage payload truncated: header={} > body={}",
                header.payload_length,
                body.len()
            );
        }
        match header.message_type {
            msg_type::REQUEST_OPEN_HOTSPOT => {
                if body.len() < 3 {
                    bail!("RequestOpenHotspot payload requires 3 bytes");
                }
                Ok(Self::RequestOpen(RequestOpenHotspotPayload {
                    auto_type: body[0],
                    frequency_band: body[1],
                    line_type: body[2],
                }))
            }
            msg_type::RESPONSE_OPEN_SUCCESS => {
                if body.len() < 6 {
                    bail!("OpenHotspotSuccess payload requires at least 6 bytes");
                }
                let auto_type = body[0];
                let battery = body[1];
                let encrypt_type = body[2];
                let frequency_band = body[3];
                let ssid_len = body[4] as usize;
                if body.len() <= 5 + ssid_len {
                    bail!("OpenHotspotSuccess SSID length out of bounds");
                }
                let ssid = String::from_utf8_lossy(&body[5..5 + ssid_len]).into_owned();
                let pwd_len_offset = 5 + ssid_len;
                let pwd_len = body[pwd_len_offset] as usize;
                let pwd_start = pwd_len_offset + 1;
                if body.len() < pwd_start + pwd_len {
                    bail!("OpenHotspotSuccess password length out of bounds");
                }
                let password =
                    String::from_utf8_lossy(&body[pwd_start..pwd_start + pwd_len]).into_owned();
                Ok(Self::OpenSuccess(OpenHotspotSuccessPayload {
                    auto_type,
                    battery,
                    encrypt_type,
                    frequency_band,
                    ssid,
                    password,
                }))
            }
            msg_type::RESPONSE_OPENING_STATUS => {
                let error_status = body.first().copied().unwrap_or(0);
                Ok(Self::OpeningStatus { error_status })
            }
            msg_type::RESPONSE_NETWORKING_STATUS => {
                if body.len() < 5 {
                    bail!("NetworkingStatus payload requires 5 bytes");
                }
                Ok(Self::NetworkingStatus(NetworkingStatusPayload {
                    auto_type: body[0],
                    online: body[1],
                    offline_reason: body[2],
                    softap_disable_reason: body[3],
                    network_type: body[4],
                }))
            }
            msg_type::REQUEST_NETWORKING_STATUS => Ok(Self::RequestNetworkingStatus),
            msg_type::RESPONSE_MI_PHONE_NETWORK_STATUS => {
                let status = body.first().copied().unwrap_or(0);
                Ok(Self::MiPhoneNetworkStatus { status })
            }
            msg_type::REQUEST_OPEN_AUTO_HOTSPOT_SWITCH => Ok(Self::RequestOpenAutoHotspotSwitch),
            msg_type::REQUEST_CLOSE_HOTSPOT => Ok(Self::RequestCloseHotspot),
            msg_type::REQUEST_LINKED_DEVICE_NUMBERS => Ok(Self::RequestLinkedDeviceNumbers),
            msg_type::RESPONSE_LINKED_DEVICE_NUMBERS => {
                let count = body.first().copied().unwrap_or(0);
                Ok(Self::LinkedDeviceNumbers { count })
            }
            other => Ok(Self::Unknown {
                message_type: other,
                payload: body.to_vec(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HotspotPhase {
    #[default]
    Idle,
    Opening,
    Active,
    Closing,
    Failed,
}

/// [`HotspotService`] 按设备维度追踪的手机个人热点状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotspotDeviceState {
    pub device_id: String,
    pub phase: HotspotPhase,
    pub ssid: String,
    pub password: String,
    pub battery: Option<u8>,
    pub encrypt_type: Option<u8>,
    pub frequency_band: Option<u8>,
    pub error_status: Option<u8>,
    pub online: Option<bool>,
    pub network_type: Option<u8>,
    pub softap_disable_reason: Option<u8>,
    pub linked_device_numbers: Option<u8>,
}

/// 管理 `com.xiaomi.hyperConnect:LyraAccountApService` 的一键手机热点服务（对应 `HCNCHotspotManager`）。
pub struct HotspotService {
    devices: RwLock<HashMap<String, HotspotDeviceState>>,
    observer: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    outbound: Mutex<VecDeque<Vec<u8>>>,
    outbound_by_peer: Mutex<HashMap<String, VecDeque<Vec<u8>>>>,
}

impl Default for HotspotService {
    fn default() -> Self {
        Self::new()
    }
}

impl HotspotService {
    pub fn new() -> Self {
        Self {
            devices: RwLock::new(HashMap::new()),
            observer: Default::default(),
            outbound: Mutex::new(VecDeque::new()),
            outbound_by_peer: Mutex::new(HashMap::new()),
        }
    }

    /// 服务装配时注册一次，异步响应与本地请求都在释放设备锁后通知。
    pub(crate) fn observe_state(&self, callback: impl Fn() + Send + Sync + 'static) {
        assert!(self.observer.set(Box::new(callback)).is_ok());
    }

    fn changed(&self) {
        if let Some(observer) = self.observer.get() {
            observer();
        }
    }

    pub fn device_state(&self, device_id: &str) -> Option<HotspotDeviceState> {
        let id = crate::continuity::netbus::peer::canonical_peer_key(device_id);
        self.devices.read().unwrap().get(&id).cloned()
    }

    pub fn all_device_states(&self) -> Vec<HotspotDeviceState> {
        self.devices.read().unwrap().values().cloned().collect()
    }

    /// 入队开启手机个人热点请求（`messageType = 1`）。
    pub fn queue_start_hotspot(&self, device_id: &str, auto_type: u8, frequency_band: u8) -> Vec<u8> {
        let device_id = crate::continuity::netbus::peer::canonical_peer_key(device_id);
        {
            let mut devs = self.devices.write().unwrap();
            let entry = devs
                .entry(device_id.clone())
                .or_insert_with(|| HotspotDeviceState {
                    device_id: device_id.clone(),
                    ..Default::default()
                });
            entry.phase = HotspotPhase::Opening;
            entry.error_status = None;
        }
        let frame = HotspotMessage::RequestOpen(RequestOpenHotspotPayload {
            auto_type,
            frequency_band,
            line_type: HOTSPOT_DEFAULT_LINE_TYPE,
        })
        .encode();
        self.queue_for_peer(&device_id, frame.clone());
        self.changed();
        frame
    }

    /// 入队关闭手机个人热点请求（`messageType = 20`），并将本地状态复位为 `Idle`。
    pub fn queue_close_hotspot(&self, device_id: &str) -> Vec<u8> {
        let device_id = crate::continuity::netbus::peer::canonical_peer_key(device_id);
        let mut devs = self.devices.write().unwrap();
        if let Some(entry) = devs.get_mut(&device_id) {
            entry.phase = HotspotPhase::Idle;
        } else {
            for entry in devs.values_mut() {
                if entry.device_id.eq_ignore_ascii_case(&device_id) {
                    entry.phase = HotspotPhase::Idle;
                }
            }
        }
        drop(devs);
        let frame = HotspotMessage::RequestCloseHotspot.encode();
        self.queue_for_peer(&device_id, frame.clone());
        self.changed();
        frame
    }

    /// 入队查询手机网络状态请求（`messageType = 6`）。
    pub fn queue_query_networking_status(&self) -> Vec<u8> {
        let frame = HotspotMessage::RequestNetworkingStatus.encode();
        self.outbound.lock().unwrap().push_back(frame.clone());
        frame
    }

    /// 定向入队查询手机网络状态请求（按对等设备分桶，避免多设备串包）。
    pub fn queue_query_networking_status_for(&self, device_id: &str) -> Vec<u8> {
        let frame = HotspotMessage::RequestNetworkingStatus.encode();
        self.queue_for_peer(device_id, frame.clone());
        frame
    }

    /// 入队开启手机自动热点开关请求（`messageType = 8`）。
    pub fn queue_enable_auto_hotspot_switch(&self) -> Vec<u8> {
        let frame = HotspotMessage::RequestOpenAutoHotspotSwitch.encode();
        self.outbound.lock().unwrap().push_back(frame.clone());
        frame
    }

    /// 定向入队开启手机自动热点开关请求。
    pub fn queue_enable_auto_hotspot_switch_for(&self, device_id: &str) -> Vec<u8> {
        let frame = HotspotMessage::RequestOpenAutoHotspotSwitch.encode();
        self.queue_for_peer(device_id, frame.clone());
        frame
    }

    /// 入队查询手机热点已连接设备数请求（`messageType = 23`）。
    pub fn queue_query_linked_devices(&self) -> Vec<u8> {
        let frame = HotspotMessage::RequestLinkedDeviceNumbers.encode();
        self.outbound.lock().unwrap().push_back(frame.clone());
        frame
    }

    /// 定向入队查询手机热点已连接设备数请求。
    pub fn queue_query_linked_devices_for(&self, device_id: &str) -> Vec<u8> {
        let frame = HotspotMessage::RequestLinkedDeviceNumbers.encode();
        self.queue_for_peer(device_id, frame.clone());
        frame
    }

    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        self.outbound.lock().unwrap().drain(..).collect()
    }

    pub(crate) fn requeue_outbound(&self, packets: Vec<Vec<u8>>) {
        let mut queue = self.outbound.lock().unwrap();
        for packet in packets.into_iter().rev() {
            queue.push_front(packet);
        }
    }

    fn queue_for_peer(&self, peer: &str, bytes: Vec<u8>) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.lock().unwrap().entry(peer).or_default().push_back(bytes);
    }

    /// 定向热点控制不得被其他设备上的通道消费。
    pub(crate) fn drain_outbound_for(&self, peer: &str) -> Vec<Vec<u8>> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.lock().unwrap().remove(&peer).map_or_else(Vec::new, |queue| queue.into_iter().collect())
    }

    pub(crate) fn requeue_outbound_for(&self, peer: &str, packets: Vec<Vec<u8>>) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        let mut queues = self.outbound_by_peer.lock().unwrap();
        let queue = queues.entry(peer).or_default();
        for packet in packets.into_iter().rev() { queue.push_front(packet); }
    }

    /// 处理来自对端 `peer_id` 的 `LyraAccountApService` 入站载荷。
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> Result<HotspotMessage> {
        let msg = HotspotMessage::decode(payload)?;
        let peer_id = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let mut devs = self.devices.write().unwrap();
        let entry = devs
            .entry(peer_id.clone())
            .or_insert_with(|| HotspotDeviceState {
                device_id: peer_id.clone(),
                ..Default::default()
            });
        match &msg {
            HotspotMessage::OpenSuccess(ok) => {
                info!(
                    peer_id,
                    ssid = %ok.ssid,
                    battery = ok.battery,
                    band = ok.frequency_band,
                    "Phone hotspot opened successfully"
                );
                entry.phase = HotspotPhase::Active;
                entry.ssid = ok.ssid.clone();
                entry.password = ok.password.clone();
                entry.battery = Some(ok.battery);
                entry.encrypt_type = Some(ok.encrypt_type);
                entry.frequency_band = Some(ok.frequency_band);
                entry.error_status = Some(0);
            }
            HotspotMessage::OpeningStatus { error_status } => {
                debug!(peer_id, error_status, "Phone hotspot opening status received");
                entry.error_status = Some(*error_status);
                if *error_status != 0 {
                    entry.phase = HotspotPhase::Failed;
                }
            }
            HotspotMessage::NetworkingStatus(st) => {
                entry.online = Some(st.online != 0);
                entry.network_type = Some(st.network_type);
                entry.softap_disable_reason = Some(st.softap_disable_reason);
            }
            HotspotMessage::MiPhoneNetworkStatus { status } => {
                entry.network_type = Some(*status);
            }
            HotspotMessage::LinkedDeviceNumbers { count } => {
                entry.linked_device_numbers = Some(*count);
            }
            _ => {}
        }
        drop(devs);
        self.changed();
        Ok(msg)
    }
}

impl InterconnectService for HotspotService {
    fn service_name(&self) -> &'static str {
        HOTSPOT_SERVICE_NAME
    }

    fn service_mask(&self) -> u32 {
        service_mask::HOTSPOT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotspot_requests_are_not_shared_between_devices() {
        let service = HotspotService::new();
        let start = service.queue_start_hotspot("ABCDEF01", 0, 2);
        let stop = service.queue_close_hotspot("ABCDEF02");
        assert_eq!(service.drain_outbound_for("abcdef01"), vec![start]);
        assert_eq!(service.drain_outbound_for("ABCDEF02"), vec![stop]);
        assert!(service.drain_outbound().is_empty());
    }

    #[test]
    fn encode_request_messages_match_mac_hcnc_message_manager_bytes() {
        let start = HotspotMessage::RequestOpen(RequestOpenHotspotPayload {
            auto_type: 0,
            frequency_band: 0,
            line_type: 3,
        })
        .encode();
        assert_eq!(start, vec![0x03, 0x01, 0x00, 0x03, 0x00, 0x00, 0x03]);

        let close = HotspotMessage::RequestCloseHotspot.encode();
        assert_eq!(close, vec![0x03, 0x14, 0x00, 0x00]);

        let net_status = HotspotMessage::RequestNetworkingStatus.encode();
        assert_eq!(net_status, vec![0x03, 0x06, 0x00, 0x00]);

        let auto_sw = HotspotMessage::RequestOpenAutoHotspotSwitch.encode();
        assert_eq!(auto_sw, vec![0x03, 0x08, 0x00, 0x00]);

        let linked = HotspotMessage::RequestLinkedDeviceNumbers.encode();
        assert_eq!(linked, vec![0x03, 0x17, 0x00, 0x00]);
    }

    #[test]
    fn open_success_and_status_payloads_roundtrip_and_update_service() {
        let svc = HotspotService::new();
        let req = svc.queue_start_hotspot("DEV_PHONE_1", 0, 2);
        assert_eq!(req, vec![0x03, 0x01, 0x00, 0x03, 0x00, 0x02, 0x03]);
        assert_eq!(
            svc.device_state("DEV_PHONE_1").unwrap().phase,
            HotspotPhase::Opening
        );

        let success_msg = HotspotMessage::OpenSuccess(OpenHotspotSuccessPayload {
            auto_type: 0,
            battery: 85,
            encrypt_type: 2,
            frequency_band: 2,
            ssid: "Xiaomi_15_Pro".into(),
            password: "{{SECRET_tpgvsq2k}}".into(),
        });
        let raw = success_msg.encode();
        let parsed = svc.handle_payload("DEV_PHONE_1", &raw).expect("decode ok");
        assert_eq!(parsed, success_msg);

        let st = svc.device_state("DEV_PHONE_1").expect("device state");
        assert_eq!(st.phase, HotspotPhase::Active);
        assert_eq!(st.ssid, "Xiaomi_15_Pro");
        assert_eq!(st.password, "{{SECRET_tpgvsq2k}}");
        assert_eq!(st.battery, Some(85));
    }
}
