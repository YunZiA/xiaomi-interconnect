//! 小米一键手机热点（`com.xiaomi.hyperConnect:LyraAccountApService`）协议与服务实现。
//!
//! 协议与报文结构对应 macOS `HyperConnectSDK.framework`：
//! - `HCNCProtocolHeader`（`0x9633f4..0x963640`）
//! - `HCNCOpenHotspotBackMessagePayload` 及其子类（`0x9636bc..0x964410`）
//! - `HCNCMessageManager`（`0x9647f4..0x964c58`）
//! - `HCNCHotspotManager`（`0x957f40..0x963350`）

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use anyhow::{bail, Result};
use crate::host::lock_policy::{CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex};
use interconnect_core::sdk::{ChannelLeaseId, ChannelLeaseKey, DeliveryReceipt};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::services::{service_mask, InterconnectService};

pub(crate) mod ble_gatt;
pub(crate) mod remote_state;

pub(crate) use remote_state::{HotspotAction, HotspotToken};

pub const HOTSPOT_SERVICE_NAME: &str = "LyraAccountApService";
pub const HOTSPOT_FULL_SERVICE_NAME: &str = "com.xiaomi.hyperConnect:LyraAccountApService";
pub const HOTSPOT_PROTOCOL_VERSION: u8 = 3;
pub const HOTSPOT_HEADER_LEN: usize = 4;
pub const HOTSPOT_DEFAULT_LINE_TYPE: u8 = 3;

/// `HCNCProtocolHeader.messageType` 报文类型常量（对应 `HCNCMessageManager` 与 `factoryMethodPayload:`）。
pub mod msg_type {
    /// 电脑 -> 手机：请求手机开启个人热点（`HCNCOpenHotspotBackRequestOpenMessagePayload`）。
    pub const REQUEST_OPEN_HOTSPOT: u8 = 1;
    /// 手机 -> 电脑：热点开启进度或错误码（`HCNCOpenHotspotBackOpeningStatusMessagePayload`，`0` 表示正在开启中，非零表示开启失败错误码）。
    pub const RESPONSE_OPENING_STATUS: u8 = 2;
    /// 手机 -> 电脑：手机热点开启成功，返回 SSID、密码及可选扩展尾字节（`HCNCOpenHotspotBackOpenSuccessMessagePayload`）。
    pub const RESPONSE_OPEN_SUCCESS: u8 = 3;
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

/// 将字节切片前 `max_bytes` 字节格式化为空格分隔的小写十六进制，超出上限时追加 ` ..`。
fn format_hex_prefix(bytes: &[u8], max_bytes: usize) -> String {
    let shown = bytes.len().min(max_bytes);
    let mut out = String::with_capacity(shown.saturating_mul(3) + 3);
    for (idx, byte) in bytes[..shown].iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02x}"));
    }
    if bytes.len() > max_bytes {
        out.push_str(" ..");
    }
    out
}

/// 生成脱敏的热点协议帧头摘要，仅包含长度、4 字节协议头及最多前 4 字节载荷元数据前缀，
/// 避免在解析失败日志中泄露 SSID 或密码。
pub(crate) fn format_payload_header_summary(payload: &[u8]) -> String {
    if payload.len() < HOTSPOT_HEADER_LEN {
        return format!(
            "raw_len={} prefix=[{}]",
            payload.len(),
            format_hex_prefix(payload, HOTSPOT_HEADER_LEN)
        );
    }
    let version = payload[0];
    let message_type = payload[1];
    let declared_len = u16::from_be_bytes([payload[2], payload[3]]);
    let body = &payload[HOTSPOT_HEADER_LEN..];
    format!(
        "raw_len={} version={} msg_type={} declared_len={} body_len={} meta_prefix=[{}]",
        payload.len(),
        version,
        message_type,
        declared_len,
        body.len(),
        format_hex_prefix(body, 4)
    )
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

/// 热点开启成功响应载荷 `HCNCOpenHotspotBackOpenSuccessMessagePayload`（`message_type = 3`）。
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
    /// `type = 3`：手机通知热点已开启并返回 SSID 与密码。
    OpenSuccess(OpenHotspotSuccessPayload),
    /// `type = 2`：手机上报热点开启状态或错误码（`0` 表示开启中，非零表示开启失败错误码）。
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
        let declared_len = usize::from(header.payload_length);
        let raw_body = &bytes[HOTSPOT_HEADER_LEN..];
        if declared_len > raw_body.len() {
            bail!(
                "HotspotMessage payload truncated: header={} > body={}",
                header.payload_length,
                raw_body.len()
            );
        }
        let body = &raw_body[..declared_len];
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

/// 本机自动连接手机个人热点 Wi-Fi 的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HotspotWifiState {
    #[default]
    Idle,
    Connecting,
    Connected,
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
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub route_status: Option<u32>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub wifi_state: HotspotWifiState,
    #[serde(default)]
    pub wifi_error: Option<String>,
    #[serde(default)]
    pub status_event_id: u64,
    #[serde(default)]
    pub status_message: Option<String>,
}

/// 管理 `com.xiaomi.hyperConnect:LyraAccountApService` 的一键手机热点服务（对应 `HCNCHotspotManager`）。
pub struct HotspotService {
    /// 锁顺序约定：始终先获取 `remote` 再获取 `devices`，并在释放全部锁后再调用 `self.changed()`。
    remote: CriticalMutex<remote_state::HotspotRemoteBook>,
    devices: CriticalRwLock<HashMap<String, HotspotDeviceState>>,
    peer_services: CacheMutex<HashMap<String, String>>,
    observer: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    business_wake: LatchMutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    outbound: LatchMutex<VecDeque<Vec<u8>>>,
    outbound_by_peer: LatchMutex<HashMap<String, VecDeque<Vec<u8>>>>,
}

impl Default for HotspotService {
    fn default() -> Self {
        Self::new()
    }
}

impl HotspotService {
    pub fn new() -> Self {
        Self {
            remote: CriticalMutex::new(remote_state::HotspotRemoteBook::default(), "热点远端操作账本"),
            devices: CriticalRwLock::new(HashMap::new(), "热点设备状态表"),
            peer_services: CacheMutex::new_default("热点对端服务名缓存"),
            observer: Default::default(),
            business_wake: LatchMutex::new(None),
            outbound: LatchMutex::new(VecDeque::new()),
            outbound_by_peer: LatchMutex::new(HashMap::new()),
        }
    }

    /// 绑定业务循环唤醒回调，用于热点状态变化或出站入队时立即触发对账与刷新。
    pub(crate) fn set_business_wake(&self, wake: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.business_wake.with(|slot| *slot = Some(wake));
    }

    fn wake_business(&self) {
        if let Some(wake) = self.business_wake.with(|slot| slot.clone()) {
            wake();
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
        self.wake_business();
    }

    pub(crate) fn has_pending_outbound(&self) -> bool {
        self.outbound.with(|q| !q.is_empty())
            || self
                .outbound_by_peer
                .with(|queues| queues.values().any(|q| !q.is_empty()))
    }

    pub(crate) fn has_active_work(&self) -> bool {
        self.has_pending_outbound()
            || self.devices.read().ok().is_some_and(|devs| {
                devs.values()
                    .any(|d| matches!(d.phase, HotspotPhase::Opening | HotspotPhase::Closing))
            })
    }

    /// 记录对端在 `business_services` 中实际宣告的热点服务全名（例如 `<package>:LyraAccountApService`）。
    pub(crate) fn record_peer_service(&self, peer_id: &str, full_service_name: String) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let trimmed = full_service_name.trim();
        if key.is_empty() || trimmed.is_empty() {
            return;
        }
        self.peer_services.lock().insert(key, trimmed.to_owned());
    }

    /// 解析发送给对端时使用的热点服务全名；若对端未宣告则回退至默认规范名。
    pub(crate) fn resolve_peer_service(&self, peer_id: &str, fallback_device_id: &str) -> String {
        let services = self.peer_services.lock();
        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        if let Some(found) = services.get(&peer_key) {
            return found.clone();
        }
        let fallback_key = crate::continuity::netbus::peer::canonical_peer_key(fallback_device_id);
        if let Some(found) = services.get(&fallback_key) {
            return found.clone();
        }
        HOTSPOT_FULL_SERVICE_NAME.to_owned()
    }

    pub fn device_state(&self, device_id: &str) -> Option<HotspotDeviceState> {
        let target = self.remote.lock().ok()?.resolve_target_key(device_id);
        self.devices.read().ok()?.get(&target).cloned()
    }

    /// 仅返回用户已发起关联的这轮操作和本机连接状态，不向互传暴露热点凭据。
    /// 关闭、重新开启或关联失败后，旧任务不能继续等待这台手机。
    pub(crate) fn wifi_session(&self, device_id: &str) -> Option<(u64, HotspotWifiState)> {
        let remote = self.remote.lock().ok()?;
        let target = remote.resolve_target_key(device_id);
        let token = remote.current_token_id(&target)?;
        let devices = self.devices.read().ok()?;
        let device = devices.get(&target)?;
        (device.phase == HotspotPhase::Active
            && matches!(device.wifi_state, HotspotWifiState::Connecting | HotspotWifiState::Connected))
            .then_some((token, device.wifi_state))
    }

    pub fn all_device_states(&self) -> Vec<HotspotDeviceState> {
        let Ok(devices) = self.devices.read() else {
            return Vec::new();
        };
        let mut states: Vec<_> = devices.values().cloned().collect();
        states.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        states
    }

    /// 启动一次受令牌与交付凭据追踪的热点开启操作，返回 `(token, RequestOpen 帧)`。
    pub(crate) fn begin_open(
        &self,
        target_device_id: &str,
        canonical_peer: &str,
        auto_type: u8,
        frequency_band: u8,
    ) -> (HotspotToken, Vec<u8>) {
        let frame = HotspotMessage::RequestOpen(RequestOpenHotspotPayload {
            auto_type,
            frequency_band,
            line_type: HOTSPOT_DEFAULT_LINE_TYPE,
        })
        .encode();
        let token = {
            let Ok(mut remote) = self.remote.lock() else {
                return (
                    HotspotToken {
                        trace: crate::host::logging::Trace::background(
                            crate::host::logging::Operation::Hotspot,
                        ),
                        peer: crate::continuity::netbus::peer::canonical_peer_key(canonical_peer),
                        target: crate::continuity::netbus::peer::canonical_peer_key(
                            target_device_id,
                        ),
                        id: 0,
                    },
                    frame,
                );
            };
            let token = remote.begin_open(
                target_device_id,
                canonical_peer,
                frame.clone(),
                Instant::now(),
            );
            if let Ok(mut devs) = self.devices.write() {
                let entry = devs
                    .entry(token.target.clone())
                    .or_insert_with(|| HotspotDeviceState {
                        device_id: token.target.clone(),
                        ..Default::default()
                    });
                remote_state::reset_device_to_idle(entry);
                entry.phase = HotspotPhase::Opening;
            }
            token
        };
        self.changed();
        (token, frame)
    }

    /// 启动一次热点关闭操作，立即清理敏感凭据并返回 `(token, RequestCloseHotspot 帧, 是否需要远端发送关闭)`。
    pub(crate) fn begin_close(
        &self,
        target_device_id: &str,
        canonical_peer: &str,
    ) -> (HotspotToken, Vec<u8>, bool) {
        let frame = HotspotMessage::RequestCloseHotspot.encode();
        let (token, need_remote_close) = {
            let Ok(mut remote) = self.remote.lock() else {
                return (
                    HotspotToken {
                        trace: crate::host::logging::Trace::background(
                            crate::host::logging::Operation::Hotspot,
                        ),
                        peer: crate::continuity::netbus::peer::canonical_peer_key(canonical_peer),
                        target: crate::continuity::netbus::peer::canonical_peer_key(
                            target_device_id,
                        ),
                        id: 0,
                    },
                    frame,
                    false,
                );
            };
            let target_key = remote.resolve_target_key(target_device_id);
            let Ok(mut devs) = self.devices.write() else {
                let (token, need_remote) = remote.begin_close(
                    &target_key,
                    canonical_peer,
                    frame.clone(),
                    false,
                    Instant::now(),
                );
                return (token, frame, need_remote);
            };
            let was_active = devs
                .get(&target_key)
                .is_some_and(|d| d.phase == HotspotPhase::Active);
            let (token, need_remote) = remote.begin_close(
                &target_key,
                canonical_peer,
                frame.clone(),
                was_active,
                Instant::now(),
            );
            if let Some(entry) = devs.get_mut(&token.target) {
                remote_state::reset_device_to_idle(entry);
                if need_remote {
                    entry.phase = HotspotPhase::Closing;
                }
            }
            (token, need_remote)
        };
        self.changed();
        (token, frame, need_remote_close)
    }

    pub(crate) fn is_operation_current(&self, token: &HotspotToken) -> bool {
        self.remote
            .lock()
            .map(|remote| remote.is_current(token))
            .unwrap_or(false)
    }

    pub(crate) fn bind_wlan_delivery(
        &self,
        token: &HotspotToken,
        lease: ChannelLeaseId,
        receipt: DeliveryReceipt,
        trust: u32,
    ) -> bool {
        let bound = {
            let Ok(mut remote) = self.remote.lock() else {
                return false;
            };
            let bound = remote.bind_wlan_delivery(token, lease, receipt, trust);
            if bound {
                if let Ok(mut devs) = self.devices.write() {
                    if let Some(entry) = devs.get_mut(&token.target) {
                        entry.transport = Some("wlan".to_owned());
                    }
                }
            }
            bound
        };
        if bound {
            self.changed();
        }
        bound
    }

    pub(crate) fn mark_ble_attempt(&self, token: &HotspotToken) {
        let marked = {
            let Ok(mut remote) = self.remote.lock() else {
                return;
            };
            let marked = remote.mark_ble_attempt(token);
            if marked {
                if let Ok(mut devs) = self.devices.write() {
                    if let Some(entry) = devs.get_mut(&token.target) {
                        entry.transport = Some("ble".to_owned());
                    }
                }
            }
            marked
        };
        if marked {
            self.changed();
        }
    }

    pub(crate) fn record_logical_channel_failure(
        &self,
        peer_id: &str,
        lease: Option<ChannelLeaseKey>,
        trust_level: u32,
        status: Option<u32>,
        detail: String,
    ) {
        if let Ok(mut remote) = self.remote.lock() {
            let _ = remote.record_logical_channel_failure(
                peer_id,
                lease,
                trust_level,
                status,
                detail,
            );
        }
    }

    pub(crate) fn last_route_failure(&self, token: &HotspotToken) -> (Option<u32>, Option<String>) {
        self.remote
            .lock()
            .map(|remote| remote.last_route_failure(token))
            .unwrap_or((None, None))
    }

    pub(crate) fn mark_open_failed(
        &self,
        token: &HotspotToken,
        route_status: Option<u32>,
        message: impl Into<String>,
    ) {
        let message = message.into();
        let updated = {
            let Ok(mut remote) = self.remote.lock() else {
                return;
            };
            if !remote.mark_terminal(token) {
                false
            } else {
                let event_id = remote.next_status_event_id();
                let Ok(mut devs) = self.devices.write() else {
                    return;
                };
                let entry = devs
                    .entry(token.target.clone())
                    .or_insert_with(|| HotspotDeviceState {
                        device_id: token.target.clone(),
                        ..Default::default()
                    });
                entry.phase = HotspotPhase::Failed;
                entry.route_status = route_status;
                entry.error_message = Some(message.clone());
                entry.status_event_id = event_id;
                entry.status_message = Some(message);
                true
            }
        };
        if updated {
            self.changed();
        }
    }

    pub(crate) fn mark_close_finished(&self, token: &HotspotToken) {
        let updated = {
            let Ok(mut remote) = self.remote.lock() else {
                return;
            };
            if remote.current_token_id(&token.target) != Some(token.id) {
                return;
            }
            let _ = remote.mark_terminal(token);
            let Ok(mut devs) = self.devices.write() else {
                return;
            };
            if let Some(entry) = devs.get_mut(&token.target) {
                if matches!(entry.phase, HotspotPhase::Closing | HotspotPhase::Opening) {
                    remote_state::reset_device_to_idle(entry);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if updated {
            self.changed();
        }
    }

    /// 旧关闭操作迟到或用户已重新请求开启时，不能再用旧的网络信息回连。
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn closed_for_return(&self, token: &HotspotToken) -> bool {
        let Ok(remote) = self.remote.lock() else {
            return false;
        };
        let Ok(devs) = self.devices.read() else {
            return false;
        };
        remote.current_token_id(&token.target) == Some(token.id)
            && !remote.is_current(token)
            && devs
                .get(&token.target)
                .is_some_and(|device| device.phase == HotspotPhase::Idle)
    }

    pub(crate) fn current_active_wifi_target(
        &self,
        device_id: &str,
    ) -> Option<(String, u64, String, String, Option<u8>)> {
        let remote = self.remote.lock().ok()?;
        let target = remote.resolve_target_key(device_id);
        let token_id = remote.current_token_id(&target).unwrap_or(0);
        let devs = self.devices.read().ok()?;
        let dev = devs.get(&target)?;
        if dev.phase != HotspotPhase::Active || dev.ssid.trim().is_empty() {
            return None;
        }
        Some((
            target,
            token_id,
            dev.ssid.clone(),
            dev.password.clone(),
            dev.encrypt_type,
        ))
    }

    pub(crate) fn is_wifi_connect_still_valid(&self, device_id: &str, token_id: u64) -> bool {
        let Ok(remote) = self.remote.lock() else {
            return false;
        };
        let target = remote.resolve_target_key(device_id);
        if token_id != 0 && remote.current_token_id(&target) != Some(token_id) {
            return false;
        }
        self.devices
            .read()
            .ok()
            .and_then(|devs| {
                devs.get(&target)
                    .map(|d| d.phase == HotspotPhase::Active && !d.ssid.trim().is_empty())
            })
            .unwrap_or(false)
    }

    pub(crate) fn mark_wifi_connecting(&self, device_id: &str, token_id: u64) -> bool {
        let updated = {
            let Ok(remote) = self.remote.lock() else {
                return false;
            };
            let target = remote.resolve_target_key(device_id);
            if token_id != 0 && remote.current_token_id(&target) != Some(token_id) {
                false
            } else if let Ok(mut devs) = self.devices.write() {
                if let Some(entry) = devs.get_mut(&target) {
                    if entry.phase == HotspotPhase::Active && !entry.ssid.trim().is_empty() {
                        entry.wifi_state = HotspotWifiState::Connecting;
                        entry.wifi_error = None;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        };
        if updated {
            self.changed();
        }
        updated
    }

    pub(crate) fn mark_wifi_connected(&self, device_id: &str, token_id: u64, ssid: &str) {
        let updated = {
            let Ok(mut remote) = self.remote.lock() else {
                return;
            };
            let target = remote.resolve_target_key(device_id);
            if token_id != 0 && remote.current_token_id(&target) != Some(token_id) {
                false
            } else {
                let event_id = remote.next_status_event_id();
                if let Ok(mut devs) = self.devices.write() {
                    if let Some(entry) = devs.get_mut(&target) {
                        if entry.phase == HotspotPhase::Active {
                            entry.wifi_state = HotspotWifiState::Connected;
                            entry.wifi_error = None;
                            entry.status_event_id = event_id;
                            entry.status_message = Some(format!("已自动连接手机热点「{ssid}」"));
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if updated {
            self.changed();
        }
    }

    pub(crate) fn mark_wifi_failed(&self, device_id: &str, token_id: u64, error: String) {
        let updated = {
            let Ok(mut remote) = self.remote.lock() else {
                return;
            };
            let target = remote.resolve_target_key(device_id);
            if token_id != 0 && remote.current_token_id(&target) != Some(token_id) {
                false
            } else {
                let event_id = remote.next_status_event_id();
                if let Ok(mut devs) = self.devices.write() {
                    if let Some(entry) = devs.get_mut(&target) {
                        if entry.phase == HotspotPhase::Active {
                            entry.wifi_state = HotspotWifiState::Failed;
                            entry.wifi_error = Some(error.clone());
                            entry.status_event_id = event_id;
                            entry.status_message = Some(error);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if updated {
            self.changed();
        }
    }

    pub(crate) fn reconcile(&self) -> (Vec<HotspotAction>, bool) {
        let (actions, changed) = {
            let Ok(mut remote) = self.remote.lock() else {
                return (Vec::new(), false);
            };
            let Ok(mut devs) = self.devices.write() else {
                return (Vec::new(), false);
            };
            remote.reconcile(&mut devs, Instant::now())
        };
        if changed {
            self.changed();
        }
        (actions, changed)
    }

    pub(crate) fn clear_runtime_state(&self) {
        let mut had_any = false;
        self.remote.teardown(|remote| {
            remote.clear();
            self.devices.teardown(|devs| {
                had_any = !devs.is_empty();
                devs.clear();
            });
            self.peer_services.lock().clear();
        });
        if had_any {
            self.changed();
        }
    }

    /// 入队开启手机个人热点请求（`messageType = 1`）。
    pub fn queue_start_hotspot(&self, device_id: &str, auto_type: u8, frequency_band: u8) -> Vec<u8> {
        let device_id = crate::continuity::netbus::peer::canonical_peer_key(device_id);
        if let Ok(mut devs) = self.devices.write() {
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
        if let Ok(mut devs) = self.devices.write() {
            if let Some(entry) = devs.get_mut(&device_id) {
                entry.phase = HotspotPhase::Idle;
            } else {
                for entry in devs.values_mut() {
                    if entry.device_id.eq_ignore_ascii_case(&device_id) {
                        entry.phase = HotspotPhase::Idle;
                    }
                }
            }
        }
        let frame = HotspotMessage::RequestCloseHotspot.encode();
        self.queue_for_peer(&device_id, frame.clone());
        self.changed();
        frame
    }

    /// 入队查询手机网络状态请求（`messageType = 6`）。
    pub fn queue_query_networking_status(&self) -> Vec<u8> {
        let frame = HotspotMessage::RequestNetworkingStatus.encode();
        self.outbound.with(|q| q.push_back(frame.clone()));
        self.wake_business();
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
        self.outbound.with(|q| q.push_back(frame.clone()));
        self.wake_business();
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
        self.outbound.with(|q| q.push_back(frame.clone()));
        self.wake_business();
        frame
    }

    /// 定向入队查询手机热点已连接设备数请求。
    pub fn queue_query_linked_devices_for(&self, device_id: &str) -> Vec<u8> {
        let frame = HotspotMessage::RequestLinkedDeviceNumbers.encode();
        self.queue_for_peer(device_id, frame.clone());
        frame
    }

    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        self.outbound.with(|q| q.drain(..).collect())
    }

    pub(crate) fn requeue_outbound(&self, packets: Vec<Vec<u8>>) {
        self.outbound.with(|queue| {
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }

    fn queue_for_peer(&self, peer: &str, bytes: Vec<u8>) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.with(|queues| {
            queues.entry(peer).or_default().push_back(bytes);
        });
        self.wake_business();
    }

    /// 定向热点控制不得被其他设备上的通道消费。
    pub(crate) fn drain_outbound_for(&self, peer: &str) -> Vec<Vec<u8>> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.with(|queues| {
            queues
                .remove(&peer)
                .map_or_else(Vec::new, |queue| queue.into_iter().collect())
        })
    }

    pub(crate) fn requeue_outbound_for(&self, peer: &str, packets: Vec<Vec<u8>>) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound_by_peer.with(|queues| {
            let queue = queues.entry(peer).or_default();
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }

    /// 处理来自对端 `peer_id` 的 `LyraAccountApService` 入站载荷。
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> Result<HotspotMessage> {
        self.handle_payload_leased(peer_id, None, payload)
    }

    /// 处理携带可选租约上下文的 `LyraAccountApService` 入站载荷，并按别名映射回写目标设备状态。
    pub(crate) fn handle_payload_leased(
        &self,
        peer_id: &str,
        _lease: Option<&ChannelLeaseId>,
        payload: &[u8],
    ) -> Result<HotspotMessage> {
        let header = HotspotProtocolHeader::decode(payload)?;
        let body = &payload[HOTSPOT_HEADER_LEN..];
        let msg = HotspotMessage::decode(payload)?;
        {
            let mut remote = self.remote.lock()?;
            let target_key = remote.resolve_target_key(peer_id);
            let mut devs = self.devices.write()?;
            let entry = devs
                .entry(target_key.clone())
                .or_insert_with(|| HotspotDeviceState {
                    device_id: target_key.clone(),
                    ..Default::default()
                });
            match &msg {
                HotspotMessage::OpenSuccess(ok) => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        auto_type = ok.auto_type,
                        battery = ok.battery,
                        encrypt_type = ok.encrypt_type,
                        band = ok.frequency_band,
                        ssid_len = ok.ssid.len(),
                        pwd_len = ok.password.len(),
                        "手机个人热点已开启"
                    );
                    entry.phase = HotspotPhase::Active;
                    entry.ssid = ok.ssid.clone();
                    entry.password = ok.password.clone();
                    entry.battery = Some(ok.battery);
                    entry.encrypt_type = Some(ok.encrypt_type);
                    entry.frequency_band = Some(ok.frequency_band);
                    entry.error_status = Some(0);
                    entry.error_message = None;
                    entry.route_status = None;
                    entry.wifi_state = HotspotWifiState::Idle;
                    entry.wifi_error = None;
                    remote.mark_completed_open(
                        &target_key,
                        ok.ssid.clone(),
                        ok.password.clone(),
                        Some(ok.encrypt_type),
                    );
                }
                HotspotMessage::OpeningStatus { error_status } => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        error_status,
                        body_len = body.len(),
                        body_hex = %format_hex_prefix(body, 16),
                        "收到手机热点开启状态回包"
                    );
                    entry.error_status = Some(*error_status);
                    if *error_status != 0 {
                        remote.mark_peer_terminal(&target_key);
                        let event_id = remote.next_status_event_id();
                        let message = format!("手机开启个人热点失败（错误码 {error_status}）");
                        entry.phase = HotspotPhase::Failed;
                        entry.error_message = Some(message.clone());
                        entry.status_event_id = event_id;
                        entry.status_message = Some(message);
                    }
                }
                HotspotMessage::NetworkingStatus(st) => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        auto_type = st.auto_type,
                        online = st.online,
                        offline_reason = st.offline_reason,
                        softap_disable_reason = st.softap_disable_reason,
                        network_type = st.network_type,
                        "收到手机热点网络状态回包"
                    );
                    entry.online = Some(st.online != 0);
                    entry.network_type = Some(st.network_type);
                    entry.softap_disable_reason = Some(st.softap_disable_reason);
                }
                HotspotMessage::MiPhoneNetworkStatus { status } => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        status,
                        "收到手机移动网络状态回包"
                    );
                    entry.network_type = Some(*status);
                }
                HotspotMessage::LinkedDeviceNumbers { count } => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        count,
                        "收到手机热点已连设备数回包"
                    );
                    entry.linked_device_numbers = Some(*count);
                }
                HotspotMessage::Unknown {
                    message_type,
                    payload: raw,
                } => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        message_type,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        body_len = raw.len(),
                        prefix_hex = %format_hex_prefix(raw, 6),
                        "收到未识别的手机热点协议消息"
                    );
                }
                _ => {
                    info!(
                        target = %target_key,
                        version = header.version,
                        message_type = header.message_type,
                        declared_len = header.payload_length,
                        raw_len = payload.len(),
                        "收到手机热点协议帧"
                    );
                }
            }
        }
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

    #[test]
    fn payload_header_summary_redacts_credentials_and_formats_status() {
        let mut malformed_open = vec![0x03, msg_type::RESPONSE_OPEN_SUCCESS, 0x00, 0x20];
        // 4 字节元数据后紧跟 SSID 长度与模拟密码字节，摘要只允许包含前 4 字节元数据。
        malformed_open.extend_from_slice(&[0x00, 0x55, 0x02, 0x02, 0x04]);
        malformed_open.extend_from_slice(b"Demo");
        malformed_open.push(0x08);
        malformed_open.extend_from_slice(b"Pass9999");

        let open_summary = format_payload_header_summary(&malformed_open);
        assert!(open_summary.contains("version=3"));
        assert!(open_summary.contains("msg_type=3"));
        assert!(open_summary.contains("declared_len=32"));
        assert!(open_summary.contains("meta_prefix=[00 55 02 02 ..]"));
        assert!(!open_summary.contains("50 61 73 73"));
        assert!(!open_summary.contains("Pass"));

        let status_frame = [0x03, msg_type::RESPONSE_OPENING_STATUS, 0x00, 0x01, 0x02];
        let status_summary = format_payload_header_summary(&status_frame);
        assert_eq!(
            status_summary,
            "raw_len=5 version=3 msg_type=2 declared_len=1 body_len=1 meta_prefix=[02]"
        );
    }

    #[test]
    fn opening_progress_followed_by_v2_open_success_with_trailing_bytes_activates_and_queues_wifi()
    {
        let svc = HotspotService::new();
        let (_token, _req) = svc.begin_open("DEV_HOTSPOT_REG", "DEV_HOTSPOT_REG", 0, 0);
        assert_eq!(
            svc.device_state("DEV_HOTSPOT_REG").unwrap().phase,
            HotspotPhase::Opening
        );

        // 第 1 帧：version=2, msg_type=2 (OpeningStatus), error_status=0（正在开启中）。
        let progress_frame = [0x02, 0x02, 0x00, 0x01, 0x00];
        let progress = svc
            .handle_payload("DEV_HOTSPOT_REG", &progress_frame)
            .expect("progress frame should decode");
        assert_eq!(progress, HotspotMessage::OpeningStatus { error_status: 0 });
        assert_eq!(
            svc.device_state("DEV_HOTSPOT_REG").unwrap().phase,
            HotspotPhase::Opening
        );

        // 第 2 帧：version=2, msg_type=3 (OpenSuccess)，含虚构 SSID/密码与 21 字节扩展尾字节。
        let ssid = b"ExamplePhoneAP";
        let password = b"FixturePass1234";
        let mut body = vec![0x02, 59, 0x02, 0x04, ssid.len() as u8];
        body.extend_from_slice(ssid);
        body.push(password.len() as u8);
        body.extend_from_slice(password);
        body.extend_from_slice(&[0x00; 21]);
        let mut success_frame = vec![0x02, 0x03];
        success_frame.extend_from_slice(&(body.len() as u16).to_be_bytes());
        success_frame.extend_from_slice(&body);

        let decoded = svc
            .handle_payload("DEV_HOTSPOT_REG", &success_frame)
            .expect("v2 open success with trailing bytes should decode");
        assert_eq!(
            decoded,
            HotspotMessage::OpenSuccess(OpenHotspotSuccessPayload {
                auto_type: 2,
                battery: 59,
                encrypt_type: 2,
                frequency_band: 4,
                ssid: "ExamplePhoneAP".into(),
                password: "FixturePass1234".into(),
            })
        );

        let st = svc.device_state("DEV_HOTSPOT_REG").unwrap();
        assert_eq!(st.phase, HotspotPhase::Active);
        assert_eq!(st.ssid, "ExamplePhoneAP");
        assert_eq!(st.password, "FixturePass1234");
        assert_eq!(st.battery, Some(59));
        assert_eq!(st.encrypt_type, Some(2));
        assert_eq!(st.frequency_band, Some(4));

        let (actions, _) = svc.reconcile();
        assert!(matches!(
            actions.as_slice(),
            [HotspotAction::AutoConnectWifi {
                target,
                ssid,
                password,
                encrypt_type: Some(2),
                ..
            }] if target == "DEV_HOTSPOT_REG"
                && ssid == "ExamplePhoneAP"
                && password == "FixturePass1234"
        ));

        // 真正携带非零错误码的 msg_type=2 仍应标记为 Failed。
        let (_err_token, _) = svc.begin_open("DEV_HOTSPOT_ERR", "DEV_HOTSPOT_ERR", 0, 0);
        let err_frame = [0x02, 0x02, 0x00, 0x01, 0x02];
        let err_msg = svc
            .handle_payload("DEV_HOTSPOT_ERR", &err_frame)
            .expect("error status frame should decode");
        assert_eq!(err_msg, HotspotMessage::OpeningStatus { error_status: 2 });
        let err_state = svc.device_state("DEV_HOTSPOT_ERR").unwrap();
        assert_eq!(err_state.phase, HotspotPhase::Failed);
        assert_eq!(err_state.error_status, Some(2));
    }
}
