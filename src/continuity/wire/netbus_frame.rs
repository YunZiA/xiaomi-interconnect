//! Confirmed Xiaomi NetBus physical/logical protobuf and physical-reuse
//! routing envelopes.
//!
//! Current HyperOS builds use four confirmed payload classes over a physical
//! transport:
//!
//! * `TransDataType == 1`: a protobuf `MiConnectFrame` whose V0 branch contains
//!   one `PhysConnFrame`. The initial request/response exchange synchronizes
//!   device and network information before a logical channel may be opened.
//! * `TransDataType == 2`: a protobuf `MiConnectFrame` containing one or more
//!   `LogiConnFrame` values. Logical protocol messages (request, response,
//!   acknowledgement, disconnect and sync-info) use this path.
//! * `TransDataType == 4` (`payload`): one destination logical-network-id byte
//!   followed by application payload bytes.
//! * `TransDataType == 5` (`payload-v2`): the destination byte, an encryption
//!   marker byte, then application payload bytes. Current MessageCenter peers
//!   advertise this format so encrypted traffic carries marker `1`.
//!
//! The protobuf schemas below were recovered from Xiaomi's current native SDK
//! and cross-checked against its own parser/serializer. The strict decoder
//! rejects unknown fields, mixed physical/logical branches, mismatched enum and
//! oneof discriminators, and physical message kinds whose body schema has not
//! yet been recovered. Decoding a physical sync response is not by itself an
//! authentication decision; the later logical and DeviceAuth stages remain
//! mandatory.

use anyhow::{anyhow, bail, Context};
use prost::{Enumeration, Message, Oneof};
use rand::Rng;
use sha2::{Digest, Sha256};

/// Safety cap for a complete protobuf `MiConnectFrame`.
pub const MAX_MICONNECT_FRAME_LEN: usize = 1024 * 1024;
/// Safety cap for a serialized logical-connection inner protocol frame.
pub const MAX_LOGI_CONN_INNER_FRAME_LEN: usize = 256 * 1024;
/// Safety cap for request/response private data and sync credentials.
pub const MAX_LOGI_CONN_PRIVATE_DATA_LEN: usize = 64 * 1024;
/// Maximum number of logical frames accepted in one `MiConnectFrame`.
pub const MAX_LOGI_CONN_FRAMES: usize = 64;
/// Maximum number of network records accepted in one physical sync frame.
pub const MAX_PHYS_CONN_NETWORK_INFOS: usize = 64;
/// Safety cap for physical-connection identifiers and display strings.
pub const MAX_PHYS_CONN_STRING_LEN: usize = 4096;
/// Sync-info traces from Xiaomi's same-account path carry a full SHA-256 UID
/// hash rather than the shortened discovery hash.
pub const SYNC_INFO_UID_HASH_LEN: usize = 32;
/// Native `AccountModule::GetUidFeature` generates an eight-byte challenge.
pub const SYNC_INFO_UID_FEATURE_LEN: usize = 8;
/// 本机声明的 Wi-Fi 能力位基数（不含 Wi-Fi Direct 能力）。
///
/// 抓包得到的原生客户端取值是 `0x0078_BCEF`（即 `WIFI_CAPABILITIES_BASE | WIFI_CAPABILITIES_P2P_BITS`），
/// 其中四个位（`0x0060_0C00`）声明了 Wi-Fi Direct 能力。当平台具备可用的 P2P 接入后端且未显式禁用
/// （`MISHARE_P2P != never`）时必须合并 [`WIFI_CAPABILITIES_P2P_BITS`]：手机端 `com.miui.mishare.connectivity`
/// （`J1/q.java`）在向电脑（`device_type = 4`，`pcmanager:miLyraShareTransfer`）发送文件时固定调用
/// `p2pConnect()`（`connectMediumType = 32`）且无 WLAN 回退分支；若能力位缺少 P2P 标志，手机侧
/// `ServerClientSelectorP2P::ExecuteByLocal` 会直接以 `status = 36018`（`p2p nego wifi capability not supported`）
/// 拒绝建链并在界面提示「PC正忙」。
pub const WIFI_CAPABILITIES_BASE: u32 = 0x0018_B0EF;

/// Wi-Fi Direct 能力位：`bit10` / `bit11` 是使能门，`bit21` / `bit22` 是能力标志。
///
/// 手机侧判定位于 `libmicontinuity.so`：`QosDecisionBase::CheckP2pMedium` 与
/// `ServerClientSelectorP2P::FilterRolePairsByAbilitySupport` 检查 `bit10`、`bit11`、`bit21`、`bit22`
/// （掩码 `0x0060_0C00`）；与 [`WIFI_CAPABILITIES_BASE`] 按位或后还原原生能力值 `0x0078_BCEF`。
pub const WIFI_CAPABILITIES_P2P_BITS: u32 = 0x0060_0C00;
/// Native `TransDataType` used for protobuf physical protocol frames.
pub const TRANS_DATA_TYPE_PHYSICAL_PROTOCOL: u8 = 1;
/// Native `TransDataType` used for protobuf logical protocol frames.
pub const TRANS_DATA_TYPE_LOGICAL_PROTOCOL: u8 = 2;
/// Native `TransDataType::payload` used for the original connected
/// physical-reuse payload envelope.
pub const TRANS_DATA_TYPE_LOGICAL_PAYLOAD: u8 = 4;
/// Native `TransDataType::payload-v2`. Compared with type 4, this envelope
/// carries an additional byte declaring whether the user payload is encrypted.
pub const TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum MiConnectVersion {
    V0 = 0,
}

#[derive(Clone, PartialEq, Message)]
pub struct MiConnectFrame {
    #[prost(enumeration = "MiConnectVersion", tag = "1")]
    pub version: i32,
    #[prost(message, optional, tag = "2")]
    pub frame_v0: Option<V0Frame>,
}

#[derive(Clone, PartialEq, Message)]
pub struct V0Frame {
    #[prost(message, repeated, tag = "1")]
    pub logi_conn_frames: Vec<LogiConnFrame>,
    #[prost(message, optional, tag = "2")]
    pub phys_conn_frame: Option<PhysConnFrame>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum PhysConnFrameType {
    Unknown = 0,
    SyncDeviceInfoRequest = 1,
    SyncDeviceInfoResponse = 2,
    UpdateDeviceInfo = 3,
    KeepAliveRequest = 4,
    KeepAliveResponse = 5,
    DisconnectRequest = 6,
    DisconnectResponse = 7,
    // Xiaomi added this frame later and retained enum value 8 / oneof tag 10.
    UpdateNetworkInfo = 8,
}

/// Physical-connection protocol envelope.
///
/// During the device-info sync exchange, each sender places its own locally
/// allocated physical-connection id in `phys_conn_id`; the two endpoint ids are
/// therefore distinct and must be retained separately. Native heartbeat frames
/// leave this outer field at zero and carry the routed connection id in their
/// body. Neither value is the KCP conversation id, which is fixed at
/// `0x12345678`.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnFrame {
    #[prost(uint32, tag = "1")]
    pub phys_conn_id: u32,
    #[prost(enumeration = "PhysConnFrameType", tag = "2")]
    pub frame_type: i32,
    #[prost(oneof = "phys_conn_frame::Frame", tags = "3, 4, 5, 6, 7, 8, 9, 10")]
    pub frame: Option<phys_conn_frame::Frame>,
}

pub mod phys_conn_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Frame {
        #[prost(message, tag = "3")]
        SyncDeviceInfoRequest(PhysConnSyncDeviceInfoRequestFrame),
        #[prost(message, tag = "4")]
        SyncDeviceInfoResponse(PhysConnSyncDeviceInfoResponseFrame),
        #[prost(message, tag = "5")]
        UpdateDeviceInfo(PhysConnUpdateDeviceInfoFrame),
        #[prost(message, tag = "6")]
        KeepAliveRequest(PhysConnKeepAliveRequestFrame),
        #[prost(message, tag = "7")]
        KeepAliveResponse(PhysConnKeepAliveResponseFrame),
        #[prost(message, tag = "8")]
        DisconnectRequest(PhysConnDisconnectionRequestFrame),
        #[prost(message, tag = "9")]
        DisconnectResponse(PhysConnDisconnectionResponseFrame),
        #[prost(message, tag = "10")]
        UpdateNetworkInfo(UnsupportedPhysConnFrameBody),
    }
}

/// HyperOS sends this informational update after the physical route is live.
/// OS4 keeps the full device descriptor and a transport-specific extension in
/// the update body; both are retained so strict protobuf round-tripping does
/// not turn a harmless update into a protocol failure.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnUpdateDeviceInfoFrame {
    #[prost(message, optional, tag = "2")]
    pub device_info: Option<DeviceInfo>,
    #[prost(bytes = "vec", tag = "3")]
    pub field3_unknown: Vec<u8>,
}

/// Tag-only placeholder used solely to identify unsupported oneof branches.
/// Strict validation always rejects these branches; an actual non-empty body
/// also fails the canonical re-encode check because unknown fields are dropped.
#[derive(Clone, PartialEq, Message)]
pub struct UnsupportedPhysConnFrameBody {}

/// Native physical disconnect request. Xiaomi's `DisconnectBean` contains one
/// timestamp and both request/response protobufs use it as uint64 tag 1.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnDisconnectionRequestFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
}

/// Native physical disconnect response. The receiver echoes the request's
/// timestamp through the same one-field `DisconnectBean` representation.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnDisconnectionResponseFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
}

/// Native physical heartbeat request. The field layout is shared with the
/// response and was recovered from both protobuf serializers and
/// `KeepAliveBean` conversion code. A normal request sets `timestamp_ms` and
/// `heartbeat_flags`; the other fields are optional heartbeat metadata.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnKeepAliveRequestFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
    #[prost(uint32, tag = "2")]
    pub heartbeat_flags: u32,
    #[prost(uint64, tag = "3")]
    pub reference_timestamp_ms: u64,
    #[prost(uint32, tag = "4")]
    pub field4_unknown: u32,
}

/// Native physical heartbeat response. `echo_timestamp_ms` is copied from the
/// request's `timestamp_ms`, allowing the requester to calculate round-trip
/// time. `heartbeat_flags` and the optional fourth field are also echoed.
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnKeepAliveResponseFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
    #[prost(uint32, tag = "2")]
    pub heartbeat_flags: u32,
    #[prost(uint64, tag = "3")]
    pub echo_timestamp_ms: u64,
    #[prost(uint32, tag = "4")]
    pub field4_unknown: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct PhysConnSyncDeviceInfoRequestFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
    #[prost(message, optional, tag = "2")]
    pub device_info: Option<DeviceInfo>,
    #[prost(uint32, tag = "3")]
    pub local_medium_type: u32,
    /// Native protobuf stores this as a length-delimited string. It is modeled
    /// as bytes because transport-specific private data is not guaranteed UTF-8.
    #[prost(bytes = "vec", tag = "4")]
    pub conn_private_data: Vec<u8>,
    #[prost(uint32, tag = "5")]
    pub request_medium_group: u32,
    #[prost(message, repeated, tag = "6")]
    pub network_infos: Vec<NetworkInfo>,
    #[prost(message, optional, tag = "7")]
    pub ext_options: Option<PhysConnExtOptions>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PhysConnSyncDeviceInfoResponseFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
    #[prost(message, optional, tag = "2")]
    pub device_info: Option<DeviceInfo>,
    #[prost(uint32, tag = "3")]
    pub local_medium_type: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub conn_private_data: Vec<u8>,
    /// Native physical-connection result code. Zero means that the peer
    /// accepted the device-information exchange. This is deliberately not the
    /// request frame's tag-5 `request_medium_group`; the two messages reuse the
    /// same field number with different semantics.
    #[prost(uint32, tag = "5")]
    pub result_code: u32,
    #[prost(message, repeated, tag = "6")]
    pub network_infos: Vec<NetworkInfo>,
    /// HyperOS 4 uses response tag 7 for transport-specific status metadata
    /// when the peer rejects a physical route. Preserve it so the frame can
    /// still pass the canonical protobuf round-trip check.
    #[prost(bytes = "vec", tag = "7")]
    pub field7_unknown: Vec<u8>,
}

/// Device identity advertised inside the physical sync exchange.
///
/// A few field semantics remain intentionally named conservatively where the
/// native SDK always writes a default value. Their protobuf numbers and wire
/// types are nevertheless confirmed byte-for-byte.
#[derive(Clone, PartialEq, Message)]
pub struct DeviceInfo {
    #[prost(uint32, tag = "1")]
    pub field1_unknown: u32,
    #[prost(string, tag = "2")]
    pub device_id: String,
    #[prost(bool, tag = "3")]
    pub has_temp_device_id: bool,
    #[prost(string, tag = "4")]
    pub temp_device_id: String,
    #[prost(uint32, tag = "5")]
    pub device_type: u32,
    #[prost(string, tag = "6")]
    pub device_name: String,
    #[prost(uint32, tag = "7")]
    pub field7_unknown: u32,
    #[prost(string, tag = "8")]
    pub field8_unknown: String,
    #[prost(uint32, tag = "9")]
    pub group_id: u32,
    #[prost(message, optional, tag = "10")]
    pub wifi_capabilities: Option<WifiCapabilites>,
    /// Length-delimited native extension observed on newer Xiaomi endpoints.
    /// Its public semantic name is stripped from the lite descriptor.
    #[prost(bytes = "vec", optional, tag = "11")]
    pub field11_unknown: Option<Vec<u8>>,
    /// Second length-delimited native extension observed alongside tag 11.
    #[prost(bytes = "vec", optional, tag = "12")]
    pub field12_unknown: Option<Vec<u8>>,
    /// HyperOS 4 adds the advertised LAN medium to the physical device
    /// descriptor. Keep the field even though its public semantic name is
    /// absent from the stripped native descriptor; dropping it makes the
    /// protobuf fail the canonical round-trip check.
    #[prost(uint32, tag = "13")]
    pub field13_unknown: u32,
    /// HyperOS 4 physical descriptors carry one additional numeric capability
    /// flag after the LAN medium field.
    #[prost(uint32, tag = "14")]
    pub field14_unknown: u32,
    /// HyperOS 4 publishes the device's short host name in this extension.
    #[prost(string, tag = "15")]
    pub field15_unknown: String,
    /// HyperOS 4 publishes the chipset/model label in this extension.
    #[prost(string, tag = "16")]
    pub field16_unknown: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct WifiCapabilites {
    #[prost(fixed32, tag = "1")]
    pub value: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct NetworkInfo {
    #[prost(uint32, tag = "1")]
    pub medium_type: u32,
    #[prost(uint32, tag = "2")]
    pub state: u32,
    #[prost(bool, tag = "3")]
    pub connected: bool,
    #[prost(message, optional, tag = "5")]
    pub is_owner: Option<OptionalBool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OptionalBool {
    #[prost(bool, tag = "1")]
    pub value: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct PhysConnExtOptions {
    #[prost(message, optional, tag = "1")]
    pub exclusive_conn: Option<OptionalBool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnFrame {
    #[prost(uint32, tag = "1")]
    pub local_id: u32,
    #[prost(uint32, tag = "2")]
    pub remote_id: u32,
    #[prost(uint32, tag = "3")]
    pub logi_conn_id: u32,
    #[prost(bool, tag = "4")]
    pub encrypt: bool,
    #[prost(bytes = "vec", tag = "5")]
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum LogiConnInnerType {
    Unknown = 0,
    Request = 1,
    Response = 2,
    ResponseAck = 3,
    Disconnect = 4,
    SyncInfo = 5,
    AuthHandshake = 6,
    Upgrade = 7,
    ClientIntroduction = 8,
    ClientIntroductionAck = 9,
}

impl LogiConnInnerType {
    /// Xiaomi's `IsNeedEncryptFrame` returns true for request, response,
    /// response-ack and upgrade, and false for disconnect, sync-info and auth-handshake.
    pub fn needs_d2d_encryption(self) -> bool {
        matches!(
            self,
            Self::Request | Self::Response | Self::ResponseAck | Self::Upgrade
        )
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnInnerFrame {
    #[prost(enumeration = "LogiConnInnerType", tag = "1")]
    pub frame_type: i32,
    #[prost(
        oneof = "logi_conn_inner_frame::Frame",
        tags = "2, 3, 4, 5, 6, 7, 9, 10"
    )]
    pub frame: Option<logi_conn_inner_frame::Frame>,
    #[prost(message, optional, tag = "8")]
    pub upgrade: Option<LogiConnUpgradeFrame>,
}

pub mod logi_conn_inner_frame {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Frame {
        #[prost(message, tag = "2")]
        Request(LogiConnRequestFrame),
        #[prost(message, tag = "3")]
        Response(LogiConnResponseFrame),
        #[prost(message, tag = "4")]
        ResponseAck(LogiConnResponseAckFrame),
        #[prost(message, tag = "5")]
        Disconnect(LogiConnDisconnectFrame),
        #[prost(message, tag = "6")]
        SyncInfo(LogiConnSyncInfoFrame),
        #[prost(message, tag = "7")]
        AuthHandshake(AuthHandshakeFrame),
        #[prost(bytes, tag = "9")]
        ClientIntroduction(Vec<u8>),
        #[prost(bytes, tag = "10")]
        ClientIntroductionAck(Vec<u8>),
    }
}
#[derive(Clone, PartialEq, Message)]
pub struct LogiConnUpgradeFrame {
    #[prost(int32, tag = "1")]
    pub frame_type: i32,
    #[prost(message, optional, tag = "2")]
    pub server_available: Option<LogiConnServerAvailableFrame>,
    #[prost(message, optional, tag = "3")]
    pub server_query: Option<LogiConnServerQueryFrame>,
    #[prost(message, optional, tag = "4")]
    pub client_introduction: Option<LogiConnClientIntroductionFrame>,
    #[prost(message, optional, tag = "5")]
    pub client_introduction_ack: Option<LogiConnClientIntroductionAckFrame>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnServerQueryFrame {
    #[prost(message, optional, tag = "1")]
    pub client_config: Option<ConnectMediumClientConfig>,
    #[prost(bool, tag = "2")]
    pub can_be_client: bool,
    #[prost(bool, optional, tag = "3")]
    pub can_be_server: Option<bool>,
    #[prost(uint32, tag = "4")]
    pub role_select_type: u32,
    #[prost(message, optional, tag = "5")]
    pub p2p_role_pair: Option<LogiConnQueryP2pRolePairFrame>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnServerAvailableFrame {
    #[prost(message, optional, tag = "1")]
    pub server_config: Option<ConnectMediumServerConfig>,
    #[prost(bool, tag = "2")]
    pub can_be_server: bool,
    #[prost(bytes = "vec", tag = "3")]
    pub private_data: Vec<u8>,
    #[prost(uint32, tag = "4")]
    pub role_select_type: u32,
    #[prost(message, optional, tag = "5")]
    pub p2p_role_pair: Option<LogiConnAvailableP2pRolePairFrame>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnClientIntroductionFrame {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub private_data: Vec<u8>,
    #[prost(bool, tag = "3")]
    pub need_ack: bool,
    #[prost(string, tag = "4")]
    pub ip_addr: String,
    #[prost(message, optional, tag = "5")]
    pub client_config: Option<ConnectMediumClientConfig>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnClientIntroductionAckFrame {
    #[prost(string, tag = "1")]
    pub device_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectMediumClientConfig {
    #[prost(uint32, tag = "1")]
    pub medium_type: u32,
    #[prost(uint32, tag = "2")]
    pub frequency: u32,
    #[prost(uint32, tag = "3")]
    pub band_or_cap: u32,
    #[prost(string, tag = "4")]
    pub mac_addr: String,
    /// 原生序列化器标注为 `wlan_info` 的不透明 WLAN 配置；不能填入 IP 地址。
    #[prost(string, tag = "5")]
    pub wlan_info: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectMediumServerConfig {
    #[prost(uint32, tag = "1")]
    pub medium_type: u32,
    #[prost(message, optional, tag = "4")]
    pub kcp_config: Option<KcpConfig>,
    #[prost(message, optional, tag = "5")]
    pub wifi_p2p_config: Option<WifiP2pConfig>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KcpConfig {
    #[prost(string, tag = "1")]
    pub ip_addr: String,
    #[prost(uint32, tag = "2")]
    pub port: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct WifiP2pConfig {
    #[prost(string, tag = "1")]
    pub ssid: String,
    #[prost(string, tag = "2")]
    pub pwd: String,
    #[prost(uint32, tag = "3")]
    pub auth_type: u32,
    #[prost(uint32, tag = "4")]
    pub band_type: u32,
    #[prost(uint32, tag = "5")]
    pub device_type: u32,
    #[prost(uint32, tag = "6")]
    pub channel: u32,
    #[prost(message, optional, tag = "7")]
    pub wifi_capabilities: Option<WifiCapabilites>,
    #[prost(message, optional, tag = "8")]
    pub kcp_server: Option<KcpConfig>,
    #[prost(string, tag = "9")]
    pub local_ip: String,
    #[prost(string, tag = "10")]
    pub mac_addr: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnQueryP2pRolePairFrame {
    #[prost(uint32, tag = "1")]
    pub medium_type: u32,
    #[prost(uint32, tag = "2")]
    pub sub_medium_type: u32,
    #[prost(message, repeated, tag = "3")]
    pub role_pairs: Vec<LogiConnP2pRolePairInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnAvailableP2pRolePairFrame {
    #[prost(uint32, tag = "1")]
    pub medium_type: u32,
    #[prost(uint32, tag = "2")]
    pub sub_medium_type: u32,
    #[prost(message, optional, tag = "3")]
    pub role_pair_info: Option<LogiConnP2pRolePairInfo>,
}

#[derive(Clone, PartialEq, Message)]
/// 原生 `P2pRolePairInfo` 的字段 5..8 描述双方网卡类型和链路传输模式，
/// 语义来自 libmicontinuity 的 `ToString`；频率应填入 `ConnectMediumClientConfig`。
pub struct LogiConnP2pRolePairInfo {
    #[prost(int32, tag = "1")]
    pub role_pair_type: i32,
    #[prost(uint32, tag = "2")]
    pub priority: u32,
    #[prost(bool, tag = "3")]
    pub can_be_client: bool,
    #[prost(bool, tag = "4")]
    pub can_be_server: bool,
    #[prost(uint32, tag = "5")]
    pub client_network_card_type: u32,
    #[prost(uint32, tag = "6")]
    pub client_link_trans_mode: u32,
    #[prost(uint32, tag = "7")]
    pub server_network_card_type: u32,
    #[prost(uint32, tag = "8")]
    pub server_link_trans_mode: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnRequestFrame {
    #[prost(bool, tag = "1")]
    pub further_confirm: bool,
    #[prost(string, tag = "2")]
    pub service_name: String,
    #[prost(bytes = "vec", tag = "3")]
    pub private_data: Vec<u8>,
    #[prost(uint32, tag = "4")]
    pub trust_level: u32,
    #[prost(uint32, tag = "5")]
    pub timeout: u32,
    #[prost(uint32, tag = "6")]
    pub request_conn_type: u32,
    /// Native `SetConnRequestFrame` always writes this recovered tag as true.
    /// Its public semantic name is absent from the stripped lite descriptor.
    #[prost(bool, tag = "7")]
    pub field7_enabled: bool,
    #[prost(bytes = "vec", tag = "10")]
    pub options: Vec<u8>,
}

/// MessageCenter connection-role hint carried as the request private data.
///
/// Xiaomi's native `ConnectionClassic::StartConnect` omits this private data
/// when the local endpoint is a master. A non-watch slave instead calls
/// `FrameCreator::CreateConfirmInfoFrame(0, 0)`, whose proto2 wire form is
/// `08 00 10 00`. Presence is therefore significant, and `Option<u32>` keeps
/// that exact representation with prost.
#[derive(Clone, PartialEq, Message)]
pub struct ConfirmInfoFrame {
    #[prost(uint32, optional, tag = "1")]
    pub field1_unknown: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub field2_unknown: Option<u32>,
}

impl ConfirmInfoFrame {
    /// Native default confirmation data used when the local endpoint is a
    /// non-watch slave. Master endpoints omit request private data entirely.
    pub fn generic_local_slave() -> Self {
        Self {
            field1_unknown: Some(0),
            field2_unknown: Some(0),
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnResponseFrame {
    #[prost(uint32, tag = "1")]
    pub status: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub private_data: Vec<u8>,
    /// Native `SetConnResponseFrame` always writes this recovered tag as true.
    #[prost(bool, tag = "3")]
    pub field3_enabled: bool,
    #[prost(message, optional, tag = "4")]
    pub tunnel_capacity: Option<TunnelCapacity>,
    #[prost(string, tag = "8")]
    pub description: String,
}

/// TCP tunnel capabilities returned by the accepting peer.
#[derive(Clone, PartialEq, Message)]
pub struct TunnelCapacity {
    #[prost(bool, tag = "1")]
    pub field1_enabled: bool,
    #[prost(bool, tag = "2")]
    pub field2_enabled: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnResponseAckFrame {
    #[prost(uint32, tag = "1")]
    pub status: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub private_data: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub first_sequence: u64,
    #[prost(message, optional, tag = "4")]
    pub options: Option<LogiConnResponseAckOptions>,
}

/// Options returned in the final response acknowledgement.
#[derive(Clone, PartialEq, Message)]
pub struct LogiConnResponseAckOptions {
    #[prost(uint32, tag = "1")]
    pub field1_unknown: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnDisconnectFrame {
    #[prost(uint32, tag = "1")]
    pub status: u32,
    #[prost(string, tag = "2")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnSyncInfoFrame {
    #[prost(uint32, tag = "1")]
    pub timeout: u32,
    #[prost(uint32, tag = "2")]
    pub trust_level: u32,
    #[prost(uint32, tag = "3")]
    pub device_key: u32,
    #[prost(string, tag = "4")]
    pub service_name: String,
    #[prost(message, optional, tag = "5")]
    pub uid_feature: Option<UidFeatureInfo>,
    #[prost(bytes = "vec", tag = "6")]
    pub encrypted_cred: Vec<u8>,
    #[prost(uint32, tag = "7")]
    pub field7_unknown: u32,
    /// Bootstrap bytes carried by Xiaomi SyncInfo tag 8.
    ///
    /// The meaning is selected by the legacy D2D fields: when `device_key` and
    /// `encrypted_cred` are absent, this may contain one canonical plaintext
    /// DeviceAuth `AuthHandshake`; when they are present, current HyperOS puts
    /// a D2D-encrypted `Request` inner frame here for quick connect. The public
    /// protobuf field name is stripped in the native SDK, so this member keeps
    /// its wire-oriented compatibility name. Call
    /// [`decode_sync_info_embedded_frame`] only for the first-contact form.
    #[prost(bytes = "vec", tag = "8")]
    pub field8_unknown: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UidFeatureInfo {
    /// Eight-byte random challenge generated for each logical connection.
    #[prost(bytes = "vec", tag = "1")]
    pub field1_unknown: Vec<u8>,
    /// `SHA256(challenge || SHA256(raw Xiaomi account UID))`.
    #[prost(bytes = "vec", tag = "2")]
    pub uid_hash: Vec<u8>,
}

impl UidFeatureInfo {
    /// Build the exact account feature generated by native
    /// `AccountModule::GetUidFeature` for a first-contact SyncInfo frame.
    pub fn for_account_uid(account_uid: &str) -> anyhow::Result<Self> {
        let mut challenge = [0u8; SYNC_INFO_UID_FEATURE_LEN];
        rand::rng().fill_bytes(&mut challenge);
        Self::for_account_uid_with_challenge(account_uid, challenge)
    }

    fn for_account_uid_with_challenge(
        account_uid: &str,
        challenge: [u8; SYNC_INFO_UID_FEATURE_LEN],
    ) -> anyhow::Result<Self> {
        if account_uid.is_empty()
            || account_uid.len() > 512
            || account_uid.chars().any(char::is_control)
        {
            bail!("invalid Xiaomi account UID for logical sync-info");
        }
        let account_digest = Sha256::digest(account_uid.as_bytes());
        let mut digest = Sha256::new();
        digest.update(challenge);
        digest.update(account_digest);
        Ok(Self {
            field1_unknown: challenge.to_vec(),
            uid_hash: digest.finalize().to_vec(),
        })
    }

    /// Verify an observed UID feature without exposing either identifier or
    /// digest to logs. This is a routing hint only; AccountPair certificates
    /// remain the authentication decision.
    pub fn matches_account_uid(&self, account_uid: &str) -> bool {
        let Ok(challenge) = self.field1_unknown.as_slice().try_into() else {
            return false;
        };
        Self::for_account_uid_with_challenge(account_uid, challenge)
            .is_ok_and(|expected| expected.uid_hash == self.uid_hash)
    }
}

/// Device-auth handshake bytes carried inside an unencrypted logical
/// protocol frame.
///
/// The body itself belongs to Xiaomi's DeviceAuth handshake and is protected by
/// that protocol. `key_index` identifies the sender's generated D2D-key slot;
/// the peer stores it as its `their_index` before delivering `data` to
/// DeviceAuth.
#[derive(Clone, PartialEq, Message)]
pub struct AuthHandshakeFrame {
    #[prost(uint32, tag = "1")]
    pub key_index: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

/// Build the canonical type-1 physical device-info sync request sent as the
/// first KCP message by the physical-connection initiator.
pub fn build_miconnect_physical_sync_request(
    phys_conn_id: u32,
    request: PhysConnSyncDeviceInfoRequestFrame,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        phys_conn_id,
        PhysConnFrameType::SyncDeviceInfoRequest,
        phys_conn_frame::Frame::SyncDeviceInfoRequest(request),
    )
}

/// Build the canonical type-1 physical device-info sync response.
pub fn build_miconnect_physical_sync_response(
    phys_conn_id: u32,
    response: PhysConnSyncDeviceInfoResponseFrame,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        phys_conn_id,
        PhysConnFrameType::SyncDeviceInfoResponse,
        phys_conn_frame::Frame::SyncDeviceInfoResponse(response),
    )
}

/// Build the native physical heartbeat request. Xiaomi leaves the outer
/// `PhysConnFrame.phys_conn_id` at zero for heartbeat traffic.
pub fn build_miconnect_physical_keep_alive_request(
    request: PhysConnKeepAliveRequestFrame,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        0,
        PhysConnFrameType::KeepAliveRequest,
        phys_conn_frame::Frame::KeepAliveRequest(request),
    )
}

/// Build a response that echoes the request fields exactly as Xiaomi's native
/// `SendKeepAliveResponse` path does.
pub fn build_miconnect_physical_keep_alive_response(
    request: &PhysConnKeepAliveRequestFrame,
    timestamp_ms: u64,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        0,
        PhysConnFrameType::KeepAliveResponse,
        phys_conn_frame::Frame::KeepAliveResponse(PhysConnKeepAliveResponseFrame {
            timestamp_ms,
            heartbeat_flags: request.heartbeat_flags,
            echo_timestamp_ms: request.timestamp_ms,
            field4_unknown: request.field4_unknown,
        }),
    )
}

/// Build Xiaomi's physical disconnect response by echoing the request
/// timestamp exactly, matching the native `DisconnectBean` conversion path.
pub fn build_miconnect_physical_disconnect_response(
    request: &PhysConnDisconnectionRequestFrame,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        0,
        PhysConnFrameType::DisconnectResponse,
        phys_conn_frame::Frame::DisconnectResponse(PhysConnDisconnectionResponseFrame {
            timestamp_ms: request.timestamp_ms,
        }),
    )
}

fn build_miconnect_physical_frame(
    phys_conn_id: u32,
    frame_type: PhysConnFrameType,
    body: phys_conn_frame::Frame,
) -> anyhow::Result<Vec<u8>> {
    let frame = MiConnectFrame {
        version: MiConnectVersion::V0 as i32,
        frame_v0: Some(V0Frame {
            logi_conn_frames: Vec::new(),
            phys_conn_frame: Some(PhysConnFrame {
                phys_conn_id,
                frame_type: frame_type as i32,
                frame: Some(body),
            }),
        }),
    };
    encode_checked_miconnect_frame(&frame)
}

/// Build a canonical type-2 `MiConnectFrame` containing exactly one logical
/// frame.  `local_id` or `remote_id` may be zero during connection setup; the
/// full logical connection id must already have been allocated.
pub fn build_miconnect_logical_frame(
    local_id: u8,
    remote_id: u8,
    logi_conn_id: u32,
    encrypt: bool,
    data: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if logi_conn_id == 0 {
        bail!("Xiaomi logical connection id must not be zero");
    }
    validate_blob(
        "Xiaomi logical frame data",
        data,
        MAX_LOGI_CONN_INNER_FRAME_LEN,
    )?;

    let frame = MiConnectFrame {
        version: MiConnectVersion::V0 as i32,
        frame_v0: Some(V0Frame {
            logi_conn_frames: vec![LogiConnFrame {
                local_id: local_id.into(),
                remote_id: remote_id.into(),
                logi_conn_id,
                encrypt,
                data: data.to_vec(),
            }],
            phys_conn_frame: None,
        }),
    };
    encode_checked_miconnect_frame(&frame)
}

/// Encode an already-constructed supported frame after applying all safety and
/// semantic checks.
pub fn encode_checked_miconnect_frame(frame: &MiConnectFrame) -> anyhow::Result<Vec<u8>> {
    validate_miconnect_frame(frame)?;
    let encoded = frame.encode_to_vec();
    if encoded.len() > MAX_MICONNECT_FRAME_LEN {
        bail!(
            "Xiaomi MiConnectFrame is too large: {} bytes (max {MAX_MICONNECT_FRAME_LEN})",
            encoded.len()
        );
    }
    Ok(encoded)
}

/// Strictly decode a canonical supported `MiConnectFrame`.
///
/// Protobuf normally ignores unknown fields and accepts non-minimal varints.
/// Re-encoding and byte-comparing here prevents hidden/ambiguous data from
/// entering the connection state machine.
pub fn decode_miconnect_frame(bytes: &[u8]) -> anyhow::Result<MiConnectFrame> {
    validate_blob("Xiaomi MiConnectFrame", bytes, MAX_MICONNECT_FRAME_LEN)?;
    let decoded = MiConnectFrame::decode(bytes).context("decode Xiaomi MiConnectFrame")?;
    validate_miconnect_frame(&decoded)?;
    Ok(decoded)
}

/// Build a canonical logical protocol inner frame.
pub fn encode_logi_conn_inner_frame(frame: &LogiConnInnerFrame) -> anyhow::Result<Vec<u8>> {
    validate_logi_conn_inner_frame(frame)?;
    let encoded = frame.encode_to_vec();
    if encoded.len() > MAX_LOGI_CONN_INNER_FRAME_LEN {
        bail!(
            "Xiaomi logical inner frame is too large: {} bytes (max {MAX_LOGI_CONN_INNER_FRAME_LEN})",
            encoded.len()
        );
    }
    Ok(encoded)
}

/// Strictly decode a canonical, supported logical protocol inner frame.
pub fn decode_logi_conn_inner_frame(bytes: &[u8]) -> anyhow::Result<LogiConnInnerFrame> {
    validate_blob(
        "Xiaomi logical inner frame",
        bytes,
        MAX_LOGI_CONN_INNER_FRAME_LEN,
    )?;
    let decoded = LogiConnInnerFrame::decode(bytes).context("decode Xiaomi logical inner frame")?;
    validate_logi_conn_inner_frame(&decoded)?;
    Ok(decoded)
}

/// Decode the optional plaintext DeviceAuth frame piggybacked in SyncInfo tag 8.
///
/// Current Xiaomi phone builds use this form on a first connection: the
/// `device_key`/`encrypted_cred` pair is absent and tag 8 contains one canonical
/// plaintext `AuthHandshake` inner frame. On a quick connection the same tag is
/// instead D2D ciphertext for a `Request`; this helper deliberately returns
/// `None` for that form so ciphertext is never parsed as protobuf before it has
/// been authenticated and decrypted by the selected key context.
pub fn decode_sync_info_embedded_frame(
    sync_info: &LogiConnSyncInfoFrame,
) -> anyhow::Result<Option<LogiConnInnerFrame>> {
    let has_quick_key = sync_info.device_key != 0 || !sync_info.encrypted_cred.is_empty();
    if sync_info.field8_unknown.is_empty() || has_quick_key {
        return Ok(None);
    }
    if sync_info.field8_unknown.len() > MAX_LOGI_CONN_PRIVATE_DATA_LEN {
        bail!("Xiaomi logical sync-info embedded frame is too large");
    }
    let embedded = decode_logi_conn_inner_frame(&sync_info.field8_unknown)
        .context("decode Xiaomi logical sync-info embedded frame")?;
    if LogiConnInnerType::try_from(embedded.frame_type)? != LogiConnInnerType::AuthHandshake {
        bail!("Xiaomi logical sync-info embedded frame is not AuthHandshake");
    }
    Ok(Some(embedded))
}

/// Construct a request frame without exposing protobuf discriminator details to
/// callers.
pub fn request_inner_frame(request: LogiConnRequestFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::Request as i32,
        frame: Some(logi_conn_inner_frame::Frame::Request(request)),
        upgrade: None,
    }
}

pub fn response_inner_frame(response: LogiConnResponseFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::Response as i32,
        frame: Some(logi_conn_inner_frame::Frame::Response(response)),
        upgrade: None,
    }
}

pub fn response_ack_inner_frame(response_ack: LogiConnResponseAckFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::ResponseAck as i32,
        frame: Some(logi_conn_inner_frame::Frame::ResponseAck(response_ack)),
        upgrade: None,
    }
}

pub fn disconnect_inner_frame(disconnect: LogiConnDisconnectFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::Disconnect as i32,
        frame: Some(logi_conn_inner_frame::Frame::Disconnect(disconnect)),
        upgrade: None,
    }
}

pub fn sync_info_inner_frame(sync_info: LogiConnSyncInfoFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::SyncInfo as i32,
        frame: Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)),
        upgrade: None,
    }
}

pub fn auth_handshake_inner_frame(auth: AuthHandshakeFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::AuthHandshake as i32,
        frame: Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)),
        upgrade: None,
    }
}

pub fn upgrade_inner_frame(upgrade: LogiConnUpgradeFrame) -> LogiConnInnerFrame {
    LogiConnInnerFrame {
        frame_type: LogiConnInnerType::Upgrade as i32,
        frame: None,
        upgrade: Some(upgrade),
    }
}

/// Serialize the exact one-byte routing envelope used by native
/// `LogiConnDataDisposer::ToData` for type-4 physical-reuse traffic.
///
/// `destination_local_id` is the sender's stored *remote* logical-network id;
/// at the receiving peer it is interpreted as that peer's local id.
pub fn encode_phys_reuse_payload(
    destination_local_id: u8,
    user_data: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if destination_local_id == 0 {
        bail!("Xiaomi physical-reuse destination logical id must not be zero");
    }
    validate_blob(
        "Xiaomi physical-reuse user data",
        user_data,
        MAX_MICONNECT_FRAME_LEN - 1,
    )?;
    let mut encoded = Vec::with_capacity(1 + user_data.len());
    encoded.push(destination_local_id);
    encoded.extend_from_slice(user_data);
    Ok(encoded)
}

/// Decode the type-4 physical-reuse routing byte and borrow the user payload.
pub fn decode_phys_reuse_payload(bytes: &[u8]) -> anyhow::Result<(u8, &[u8])> {
    validate_blob(
        "Xiaomi physical-reuse payload",
        bytes,
        MAX_MICONNECT_FRAME_LEN,
    )?;
    let (&destination_local_id, user_data) = bytes
        .split_first()
        .ok_or_else(|| anyhow!("empty Xiaomi physical-reuse payload"))?;
    if destination_local_id == 0 {
        bail!("Xiaomi physical-reuse destination logical id must not be zero");
    }
    if user_data.is_empty() {
        bail!("Xiaomi physical-reuse user data is empty");
    }
    Ok((destination_local_id, user_data))
}

/// Serialize Xiaomi's native type-5 (`payload-v2`) physical-reuse envelope.
///
/// Native `LogiConnPhysReuse::SendPayloadByLogiConnId` prepends the remote
/// logical-network id followed by one byte carrying the encryption marker.
/// The marker is `1` when `DoLogiSendPayloadFrame` supplied D2D ciphertext and
/// `0` only for an explicitly permitted no-security payload.
pub fn encode_phys_reuse_payload_v2(
    destination_local_id: u8,
    encrypted: bool,
    user_data: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if destination_local_id == 0 {
        bail!("Xiaomi physical-reuse destination logical id must not be zero");
    }
    validate_blob(
        "Xiaomi physical-reuse v2 user data",
        user_data,
        MAX_MICONNECT_FRAME_LEN - 2,
    )?;
    let mut encoded = Vec::with_capacity(2 + user_data.len());
    encoded.push(destination_local_id);
    encoded.push(u8::from(encrypted));
    encoded.extend_from_slice(user_data);
    Ok(encoded)
}

/// Decode Xiaomi's type-5 (`payload-v2`) routing and encryption prefix.
pub fn decode_phys_reuse_payload_v2(bytes: &[u8]) -> anyhow::Result<(u8, bool, &[u8])> {
    validate_blob(
        "Xiaomi physical-reuse v2 payload",
        bytes,
        MAX_MICONNECT_FRAME_LEN,
    )?;
    if bytes.len() < 3 {
        bail!("Xiaomi physical-reuse v2 payload is too short");
    }
    let destination_local_id = bytes[0];
    if destination_local_id == 0 {
        bail!("Xiaomi physical-reuse destination logical id must not be zero");
    }
    let encrypted = match bytes[1] {
        0 => false,
        1 => true,
        marker => bail!("invalid Xiaomi physical-reuse v2 encryption marker {marker}"),
    };
    Ok((destination_local_id, encrypted, &bytes[2..]))
}

fn validate_miconnect_frame(frame: &MiConnectFrame) -> anyhow::Result<()> {
    let version = MiConnectVersion::try_from(frame.version).map_err(|_| {
        anyhow!(
            "unsupported Xiaomi MiConnectFrame version {}",
            frame.version
        )
    })?;
    if version != MiConnectVersion::V0 {
        bail!("unsupported Xiaomi MiConnectFrame version");
    }

    let frame_v0 = frame
        .frame_v0
        .as_ref()
        .ok_or_else(|| anyhow!("Xiaomi MiConnectFrame is missing frame_v0"))?;
    let has_logical = !frame_v0.logi_conn_frames.is_empty();
    let has_physical = frame_v0.phys_conn_frame.is_some();
    match (has_logical, has_physical) {
        (false, false) => bail!("Xiaomi MiConnectFrame contains no V0 frame body"),
        (true, true) => bail!("Xiaomi MiConnectFrame mixes physical and logical branches"),
        (false, true) => validate_phys_conn_frame(frame_v0.phys_conn_frame.as_ref().unwrap()),
        (true, false) => validate_logi_conn_frames(&frame_v0.logi_conn_frames),
    }
}

fn validate_logi_conn_frames(frames: &[LogiConnFrame]) -> anyhow::Result<()> {
    if frames.len() > MAX_LOGI_CONN_FRAMES {
        bail!(
            "Xiaomi MiConnectFrame contains too many logical frames: {} (max {MAX_LOGI_CONN_FRAMES})",
            frames.len()
        );
    }

    for logical in frames {
        if logical.local_id > u8::MAX.into() || logical.remote_id > u8::MAX.into() {
            bail!("Xiaomi logical-network ids must fit in one byte");
        }
        if logical.logi_conn_id == 0 {
            bail!("Xiaomi logical connection id must not be zero");
        }
        validate_blob(
            "Xiaomi logical frame data",
            &logical.data,
            MAX_LOGI_CONN_INNER_FRAME_LEN,
        )?;
    }
    Ok(())
}

fn validate_phys_conn_frame(frame: &PhysConnFrame) -> anyhow::Result<()> {
    use phys_conn_frame::Frame;

    let frame_type = PhysConnFrameType::try_from(frame.frame_type).map_err(|_| {
        anyhow!(
            "unsupported Xiaomi physical frame type {}",
            frame.frame_type
        )
    })?;
    let body = frame
        .frame
        .as_ref()
        .ok_or_else(|| anyhow!("Xiaomi physical frame body is missing"))?;

    match (frame_type, body) {
        (PhysConnFrameType::SyncDeviceInfoRequest, Frame::SyncDeviceInfoRequest(request)) => {
            if frame.phys_conn_id == 0 {
                bail!("Xiaomi physical sync request connection id must not be zero");
            }
            validate_phys_sync_request(request)
        }
        (PhysConnFrameType::SyncDeviceInfoResponse, Frame::SyncDeviceInfoResponse(response)) => {
            if frame.phys_conn_id == 0 {
                bail!("Xiaomi physical sync response connection id must not be zero");
            }
            validate_phys_sync_response(response)
        }
        (PhysConnFrameType::KeepAliveRequest, Frame::KeepAliveRequest(request)) => {
            validate_phys_keep_alive_request(request)
        }
        (PhysConnFrameType::KeepAliveResponse, Frame::KeepAliveResponse(response)) => {
            validate_phys_keep_alive_response(response)
        }
        (PhysConnFrameType::DisconnectRequest, Frame::DisconnectRequest(request)) => {
            validate_phys_disconnect_timestamp(request.timestamp_ms)
        }
        (PhysConnFrameType::DisconnectResponse, Frame::DisconnectResponse(response)) => {
            validate_phys_disconnect_timestamp(response.timestamp_ms)
        }
        (PhysConnFrameType::Unknown, _) => bail!("Xiaomi physical frame type is unknown"),
        (PhysConnFrameType::UpdateDeviceInfo, Frame::UpdateDeviceInfo(update)) => {
            if let Some(device_info) = update.device_info.as_ref() {
                validate_device_info(device_info)?;
            }
            validate_blob(
                "Xiaomi physical device-update extension",
                &update.field3_unknown,
                MAX_PHYS_CONN_STRING_LEN,
            )
        }
        (PhysConnFrameType::UpdateNetworkInfo, Frame::UpdateNetworkInfo(_)) => Ok(()),
        _ => bail!("Xiaomi physical frame type does not match its protobuf body"),
    }
}

fn validate_phys_disconnect_timestamp(timestamp_ms: u64) -> anyhow::Result<()> {
    if timestamp_ms == 0 {
        bail!("Xiaomi physical disconnect timestamp must not be zero");
    }
    Ok(())
}

fn validate_phys_keep_alive_request(request: &PhysConnKeepAliveRequestFrame) -> anyhow::Result<()> {
    if request.timestamp_ms == 0 {
        bail!("Xiaomi heartbeat request timestamp must not be zero");
    }
    Ok(())
}

fn validate_phys_keep_alive_response(
    response: &PhysConnKeepAliveResponseFrame,
) -> anyhow::Result<()> {
    if response.timestamp_ms == 0 || response.echo_timestamp_ms == 0 {
        bail!("Xiaomi heartbeat response timestamps must not be zero");
    }
    Ok(())
}

fn validate_phys_sync_request(request: &PhysConnSyncDeviceInfoRequestFrame) -> anyhow::Result<()> {
    validate_phys_sync_common(
        request.timestamp_ms,
        request.device_info.as_ref(),
        request.local_medium_type,
        &request.conn_private_data,
        &request.network_infos,
    )?;
    // `request_medium_group` can be zero for an unknown/new transport. For
    // Wi-Fi LAN the current native mapping is 0x100 -> 0x80.
    Ok(())
}

fn validate_phys_sync_response(
    response: &PhysConnSyncDeviceInfoResponseFrame,
) -> anyhow::Result<()> {
    validate_phys_sync_common(
        response.timestamp_ms,
        response.device_info.as_ref(),
        response.local_medium_type,
        &response.conn_private_data,
        &response.network_infos,
    )?;
    // Non-zero values are valid peer error responses on the wire. Callers must
    // inspect `result_code` before treating the physical connection as ready.
    Ok(())
}

fn validate_phys_sync_common(
    timestamp_ms: u64,
    device_info: Option<&DeviceInfo>,
    local_medium_type: u32,
    conn_private_data: &[u8],
    network_infos: &[NetworkInfo],
) -> anyhow::Result<()> {
    if timestamp_ms == 0 {
        bail!("Xiaomi physical sync timestamp must not be zero");
    }
    let device_info =
        device_info.ok_or_else(|| anyhow!("Xiaomi physical sync device info is missing"))?;
    validate_device_info(device_info)?;
    if local_medium_type == 0 {
        bail!("Xiaomi physical sync local medium type must not be zero");
    }
    validate_private_data("Xiaomi physical connection private data", conn_private_data)?;
    if network_infos.len() > MAX_PHYS_CONN_NETWORK_INFOS {
        bail!(
            "Xiaomi physical sync contains too many network records: {} (max {MAX_PHYS_CONN_NETWORK_INFOS})",
            network_infos.len()
        );
    }
    for network_info in network_infos {
        validate_network_info(network_info)?;
    }
    Ok(())
}

fn validate_device_info(info: &DeviceInfo) -> anyhow::Result<()> {
    validate_phys_string("Xiaomi physical device id", &info.device_id, false)?;
    validate_phys_string(
        "Xiaomi physical temporary device id",
        &info.temp_device_id,
        true,
    )?;
    validate_phys_string("Xiaomi physical device name", &info.device_name, true)?;
    validate_phys_string(
        "Xiaomi physical device metadata",
        &info.field8_unknown,
        true,
    )?;
    if info
        .field11_unknown
        .as_ref()
        .is_some_and(|value| value.len() > MAX_PHYS_CONN_STRING_LEN)
        || info
            .field12_unknown
            .as_ref()
            .is_some_and(|value| value.len() > MAX_PHYS_CONN_STRING_LEN)
    {
        bail!("Xiaomi physical device extension length is invalid");
    }
    if info.device_type == 0 {
        bail!("Xiaomi physical device type must not be zero");
    }
    if info.has_temp_device_id != !info.temp_device_id.is_empty() {
        bail!("Xiaomi physical temporary-device-id presence flag is inconsistent");
    }
    Ok(())
}

fn validate_network_info(info: &NetworkInfo) -> anyhow::Result<()> {
    if info.medium_type == 0 {
        bail!("Xiaomi physical network medium type must not be zero");
    }
    Ok(())
}

fn validate_phys_string(label: &str, value: &str, allow_empty: bool) -> anyhow::Result<()> {
    if (!allow_empty && value.is_empty()) || value.len() > MAX_PHYS_CONN_STRING_LEN {
        bail!("{label} length is invalid");
    }
    if value.as_bytes().contains(&0) {
        bail!("{label} contains NUL");
    }
    Ok(())
}

fn validate_logi_conn_inner_frame(frame: &LogiConnInnerFrame) -> anyhow::Result<()> {
    use logi_conn_inner_frame::Frame;

    let frame_type = LogiConnInnerType::try_from(frame.frame_type).map_err(|_| {
        anyhow!(
            "unsupported Xiaomi logical inner frame type {}",
            frame.frame_type
        )
    })?;
    if frame_type == LogiConnInnerType::Upgrade {
        if frame.upgrade.is_none() {
            bail!("Xiaomi logical inner frame upgrade body is missing");
        }
        return Ok(());
    }
    let body = frame
        .frame
        .as_ref()
        .ok_or_else(|| anyhow!("Xiaomi logical inner frame body is missing"))?;

    match (frame_type, body) {
        (LogiConnInnerType::Request, Frame::Request(request)) => validate_request(request),
        (LogiConnInnerType::Response, Frame::Response(response)) => validate_private_data(
            "Xiaomi logical response private data",
            &response.private_data,
        ),
        (LogiConnInnerType::ResponseAck, Frame::ResponseAck(response_ack)) => {
            validate_private_data(
                "Xiaomi logical response-ack private data",
                &response_ack.private_data,
            )
        }
        (LogiConnInnerType::Disconnect, Frame::Disconnect(_)) => Ok(()),
        (LogiConnInnerType::SyncInfo, Frame::SyncInfo(sync_info)) => validate_sync_info(sync_info),
        (LogiConnInnerType::AuthHandshake, Frame::AuthHandshake(auth)) => {
            validate_auth_handshake(auth)
        }
        (LogiConnInnerType::ClientIntroduction, Frame::ClientIntroduction(data)) => {
            validate_private_data("Xiaomi logical client-introduction data", data)
        }
        (LogiConnInnerType::ClientIntroductionAck, Frame::ClientIntroductionAck(data)) => {
            validate_private_data("Xiaomi logical client-introduction-ack data", data)
        }
        (LogiConnInnerType::Unknown, _) => bail!("Xiaomi logical inner frame type is unknown"),
        _ => bail!(
            "Xiaomi logical inner frame type {:?} does not match its protobuf body",
            frame_type
        ),
    }
}

fn validate_request(request: &LogiConnRequestFrame) -> anyhow::Result<()> {
    if request.service_name.is_empty() || request.service_name.len() > 255 {
        bail!("Xiaomi logical request service name length is invalid");
    }
    if request.service_name.as_bytes().contains(&0) {
        bail!("Xiaomi logical request service name contains NUL");
    }
    // MessageCenter masters omit request private_data, while generic slave
    // endpoints use the canonical four-byte ConfirmInfo form. Service-specific
    // request validation applies the role-aware constraint later.
    validate_private_data("Xiaomi logical request private data", &request.private_data)?;
    if request.trust_level == 0 {
        bail!("Xiaomi logical request trust level must not be zero");
    }
    if request.timeout == 0 {
        bail!("Xiaomi logical request timeout must not be zero");
    }
    Ok(())
}

fn validate_sync_info(sync_info: &LogiConnSyncInfoFrame) -> anyhow::Result<()> {
    if sync_info.timeout == 0 {
        bail!("Xiaomi logical sync-info timeout must not be zero");
    }
    if sync_info.trust_level == 0 {
        bail!("Xiaomi logical sync-info trust level must not be zero");
    }
    if sync_info.service_name.len() > 255 || sync_info.service_name.as_bytes().contains(&0) {
        bail!("Xiaomi logical sync-info service name is invalid");
    }
    let uid_feature = sync_info
        .uid_feature
        .as_ref()
        .ok_or_else(|| anyhow!("Xiaomi logical sync-info UID feature is missing"))?;
    if uid_feature.uid_hash.len() != SYNC_INFO_UID_HASH_LEN {
        bail!("Xiaomi logical sync-info UID hash must be {SYNC_INFO_UID_HASH_LEN} bytes");
    }
    if uid_feature.field1_unknown.len() != SYNC_INFO_UID_FEATURE_LEN {
        bail!("Xiaomi logical sync-info UID challenge must be {SYNC_INFO_UID_FEATURE_LEN} bytes");
    }

    let has_device_key = sync_info.device_key != 0;
    let has_encrypted_cred = !sync_info.encrypted_cred.is_empty();
    if has_device_key != has_encrypted_cred {
        bail!(
            "Xiaomi logical sync-info legacy device key and encrypted credential must appear together"
        );
    }
    if has_encrypted_cred {
        validate_private_data(
            "Xiaomi logical sync-info encrypted credential",
            &sync_info.encrypted_cred,
        )?;
    }

    let has_quick_bootstrap = has_device_key && has_encrypted_cred;
    if has_quick_bootstrap {
        // Native DoRequestQuickConnect reuses tag 8 for an AES-GCM envelope
        // containing the serialized Request. It is intentionally opaque here:
        // route-specific code must resolve `device_key`, authenticate the
        // envelope, then call `decode_logi_conn_inner_frame` on the plaintext.
        if !sync_info.field8_unknown.is_empty() {
            validate_private_data(
                "Xiaomi logical sync-info encrypted quick-connect request",
                &sync_info.field8_unknown,
            )?;
        }
    } else {
        let _ = decode_sync_info_embedded_frame(sync_info)?;
    }
    // The accepting peer's reciprocal SyncInfo can be UID-feature-only and
    // therefore carries neither first-contact nor quick-connect bootstrap.
    Ok(())
}

fn validate_auth_handshake(auth: &AuthHandshakeFrame) -> anyhow::Result<()> {
    // DeviceKeyManager::GenerateKeyIndex increments a process-wide u32 and
    // explicitly skips zero on wraparound, so zero is never a valid generated
    // slot identifier.
    if auth.key_index == 0 {
        bail!("Xiaomi logical auth-handshake key index must not be zero");
    }
    validate_blob(
        "Xiaomi logical auth-handshake data",
        &auth.data,
        MAX_LOGI_CONN_PRIVATE_DATA_LEN,
    )
}

fn validate_private_data(label: &str, bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.len() > MAX_LOGI_CONN_PRIVATE_DATA_LEN {
        bail!(
            "{label} is too large: {} bytes (max {MAX_LOGI_CONN_PRIVATE_DATA_LEN})",
            bytes.len()
        );
    }
    Ok(())
}

fn validate_blob(label: &str, bytes: &[u8], max_len: usize) -> anyhow::Result<()> {
    if bytes.is_empty() {
        bail!("{label} is empty");
    }
    if bytes.len() > max_len {
        bail!(
            "{label} is too large: {} bytes (max {max_len})",
            bytes.len()
        );
    }
    Ok(())
}
