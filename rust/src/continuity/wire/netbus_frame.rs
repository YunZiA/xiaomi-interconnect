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
use rand::{rngs::OsRng, RngCore};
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

/// NetBus data types whose payload formats have been confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ConfirmedTransDataType {
    PhysicalProtocol = TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
    LogicalProtocol = TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    LogicalPayload = TRANS_DATA_TYPE_LOGICAL_PAYLOAD,
    LogicalPayloadV2 = TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
}

impl TryFrom<u8> for ConfirmedTransDataType {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => Ok(Self::PhysicalProtocol),
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL => Ok(Self::LogicalProtocol),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD => Ok(Self::LogicalPayload),
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => Ok(Self::LogicalPayloadV2),
            _ => bail!("unsupported Xiaomi NetBus TransDataType {value}"),
        }
    }
}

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
    #[prost(oneof = "logi_conn_inner_frame::Frame", tags = "2, 3, 4, 5, 6, 7, 9, 10")]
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
    #[prost(string, tag = "5")]
    pub ip_addr: String,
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
    pub local_score: u32,
    #[prost(uint32, tag = "6")]
    pub remote_score: u32,
    #[prost(uint32, tag = "7")]
    pub channel: u32,
    #[prost(uint32, tag = "8")]
    pub flags: u32,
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

    pub fn encode_private_data(&self) -> anyhow::Result<Vec<u8>> {
        let mut encoded = Vec::with_capacity(self.encoded_len());
        self.encode(&mut encoded)
            .context("encode Xiaomi logical confirm-info private data")?;
        Ok(encoded)
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct LogiConnRequestOptions {
    #[prost(uint32, tag = "1")]
    pub network_card: u32,
    #[prost(uint32, tag = "2")]
    pub wifi_bandwidth_mode: u32,
    #[prost(uint32, tag = "3")]
    pub p2p_beacon_interval: u32,
    #[prost(message, optional, tag = "4")]
    pub tcp_tunnel_profile: Option<TcpTunnelProfile>,
    /// Recovered uint32 tag whose public semantic name is unavailable in the
    /// stripped native protobuf descriptor.
    #[prost(uint32, tag = "5")]
    pub field5_unknown: u32,
}

/// Optional TCP tunnel routing profile carried by a logical request.
///
/// The three string names are retained in Xiaomi's UTF-8 verifier metadata;
/// tags 4 and 5 are confirmed uint32 values but their names are stripped.
#[derive(Clone, PartialEq, Message)]
pub struct TcpTunnelProfile {
    #[prost(string, tag = "1")]
    pub source_address: String,
    #[prost(string, tag = "2")]
    pub destination_address: String,
    #[prost(string, tag = "3")]
    pub proxy_address: String,
    #[prost(uint32, tag = "4")]
    pub field4_unknown: u32,
    #[prost(uint32, tag = "5")]
    pub field5_unknown: u32,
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
        OsRng.fill_bytes(&mut challenge);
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
        _ => bail!("Xiaomi logical inner frame type {:?} does not match its protobuf body", frame_type),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> LogiConnInnerFrame {
        request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: "svc".into(),
            private_data: vec![0xaa],
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 0,
            field7_enabled: true,
            options: vec![0x08, 0x01, 0x10, 0x02, 0x18, 0x03],
        })
    }

    #[test]
    fn generic_local_slave_confirm_info_preserves_present_zero_fields() {
        let encoded = ConfirmInfoFrame::generic_local_slave()
            .encode_private_data()
            .unwrap();
        assert_eq!(encoded, [0x08, 0x00, 0x10, 0x00]);

        let decoded = ConfirmInfoFrame::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.field1_unknown, Some(0));
        assert_eq!(decoded.field2_unknown, Some(0));
    }

    fn sync_info() -> LogiConnInnerFrame {
        sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: 7,
            service_name: String::new(),
            uid_feature: Some(UidFeatureInfo {
                field1_unknown: vec![0x11; SYNC_INFO_UID_FEATURE_LEN],
                uid_hash: vec![0x55; SYNC_INFO_UID_HASH_LEN],
            }),
            encrypted_cred: vec![0x66; 143],
            field7_unknown: 0,
            field8_unknown: Vec::new(),
        })
    }

    fn embedded_auth_sync_info() -> LogiConnInnerFrame {
        let embedded =
            encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
                key_index: 9,
                data: vec![0x42; 32],
            }))
            .unwrap();
        sync_info_inner_frame(LogiConnSyncInfoFrame {
            timeout: 10_000,
            trust_level: 0x10,
            device_key: 0,
            service_name: "00150323".into(),
            uid_feature: Some(UidFeatureInfo {
                field1_unknown: vec![0x11; 8],
                uid_hash: vec![0x55; SYNC_INFO_UID_HASH_LEN],
            }),
            encrypted_cred: Vec::new(),
            field7_unknown: 0,
            field8_unknown: embedded,
        })
    }

    fn physical_sync_request() -> PhysConnSyncDeviceInfoRequestFrame {
        PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: 1_000,
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: "pc-id".into(),
                has_temp_device_id: false,
                temp_device_id: String::new(),
                device_type: 4,
                device_name: "Linux".into(),
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 7,
                wifi_capabilities: Some(WifiCapabilites { value: 0x1234_5678 }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 0x100,
            conn_private_data: vec![0xaa],
            request_medium_group: 0x80,
            network_infos: vec![NetworkInfo {
                medium_type: 0x100,
                state: 2,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            }],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        }
    }

    #[test]
    fn recovered_physical_leaf_messages_have_exact_wire_types() {
        assert_eq!(OptionalBool { value: true }.encode_to_vec(), [0x08, 0x01]);
        assert_eq!(
            WifiCapabilites { value: 0x1234_5678 }.encode_to_vec(),
            [0x0d, 0x78, 0x56, 0x34, 0x12]
        );
        assert_eq!(
            PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: true }),
            }
            .encode_to_vec(),
            [0x0a, 0x02, 0x08, 0x01]
        );
    }

    #[test]
    fn physical_sync_response_tag_five_is_result_code_not_medium_group() {
        let response = PhysConnSyncDeviceInfoResponseFrame {
            timestamp_ms: 1,
            device_info: None,
            local_medium_type: 0,
            conn_private_data: Vec::new(),
            result_code: 128,
            network_infos: Vec::new(),
            field7_unknown: Vec::new(),
        };
        assert_eq!(response.encode_to_vec(), [0x08, 0x01, 0x28, 0x80, 0x01]);
    }

    #[test]
    fn hyperos4_device_extensions_and_update_frame_roundtrip() {
        let frame = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: Vec::new(),
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 0,
                    frame_type: PhysConnFrameType::UpdateDeviceInfo as i32,
                    frame: Some(phys_conn_frame::Frame::UpdateDeviceInfo(
                        PhysConnUpdateDeviceInfoFrame {
                            device_info: Some(DeviceInfo {
                                device_id: "01020304".into(),
                                device_type: 1,
                                device_name: "Xiaomi 17".into(),
                                field13_unknown: 0x100,
                                field14_unknown: 1,
                                field15_unknown: "pudding".into(),
                                field16_unknown: "SM8850".into(),
                                ..Default::default()
                            }),
                            field3_unknown: vec![0xaa; 44],
                        },
                    )),
                }),
            }),
        };
        let encoded = encode_checked_miconnect_frame(&frame).unwrap();
        assert_eq!(decode_miconnect_frame(&encoded).unwrap(), frame);
    }

    #[test]
    fn physical_heartbeat_uses_native_enum_and_oneof_numbers() {
        let request = PhysConnKeepAliveRequestFrame {
            timestamp_ms: 1_000,
            heartbeat_flags: 7,
            reference_timestamp_ms: 900,
            field4_unknown: 0x2a,
        };
        let encoded = build_miconnect_physical_keep_alive_request(request.clone()).unwrap();
        let decoded = decode_miconnect_frame(&encoded).unwrap();
        let physical = decoded.frame_v0.unwrap().phys_conn_frame.unwrap();
        assert_eq!(physical.phys_conn_id, 0);
        assert_eq!(physical.frame_type, 4);
        assert_eq!(
            physical.frame,
            Some(phys_conn_frame::Frame::KeepAliveRequest(request.clone()))
        );

        let response = build_miconnect_physical_keep_alive_response(&request, 1_010).unwrap();
        let decoded = decode_miconnect_frame(&response).unwrap();
        let physical = decoded.frame_v0.unwrap().phys_conn_frame.unwrap();
        assert_eq!(physical.phys_conn_id, 0);
        assert_eq!(physical.frame_type, 5);
        assert_eq!(
            physical.frame,
            Some(phys_conn_frame::Frame::KeepAliveResponse(
                PhysConnKeepAliveResponseFrame {
                    timestamp_ms: 1_010,
                    heartbeat_flags: 7,
                    echo_timestamp_ms: 1_000,
                    field4_unknown: 0x2a,
                }
            ))
        );
    }

    #[test]
    fn physical_heartbeat_rejects_missing_timestamp() {
        let request = PhysConnKeepAliveRequestFrame {
            timestamp_ms: 0,
            heartbeat_flags: 0,
            reference_timestamp_ms: 0,
            field4_unknown: 0,
        };
        let frame = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: Vec::new(),
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 0,
                    frame_type: PhysConnFrameType::KeepAliveRequest as i32,
                    frame: Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
                }),
            }),
        };
        assert!(encode_checked_miconnect_frame(&frame).is_err());
    }

    #[test]
    fn physical_disconnect_request_and_response_roundtrip_strictly() {
        let request = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: Vec::new(),
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 0,
                    frame_type: PhysConnFrameType::DisconnectRequest as i32,
                    frame: Some(phys_conn_frame::Frame::DisconnectRequest(
                        PhysConnDisconnectionRequestFrame { timestamp_ms: 1234 },
                    )),
                }),
            }),
        };
        let encoded_request = encode_checked_miconnect_frame(&request).unwrap();
        assert_eq!(decode_miconnect_frame(&encoded_request).unwrap(), request);

        let response =
            build_miconnect_physical_disconnect_response(&PhysConnDisconnectionRequestFrame {
                timestamp_ms: 1234,
            })
            .unwrap();
        let decoded = decode_miconnect_frame(&response).unwrap();
        let physical = decoded.frame_v0.unwrap().phys_conn_frame.unwrap();
        assert_eq!(
            physical.frame_type,
            PhysConnFrameType::DisconnectResponse as i32
        );
        assert!(matches!(
            physical.frame,
            Some(phys_conn_frame::Frame::DisconnectResponse(
                PhysConnDisconnectionResponseFrame { timestamp_ms: 1234 }
            ))
        ));
    }

    #[test]
    fn physical_sync_request_roundtrips_strictly() {
        let request = physical_sync_request();
        let encoded = build_miconnect_physical_sync_request(0x2a, request.clone()).unwrap();
        assert_eq!(
            hex::encode(&encoded),
            "123e123c082a10011a3608e8071219120570632d6964280432054c696e7578480752050d785634121880022201aa2880013209088002100218012a003a020a00"
        );
        let decoded = decode_miconnect_frame(&encoded).unwrap();
        let physical = decoded.frame_v0.unwrap().phys_conn_frame.unwrap();
        assert_eq!(physical.phys_conn_id, 0x2a);
        assert_eq!(
            PhysConnFrameType::try_from(physical.frame_type).unwrap(),
            PhysConnFrameType::SyncDeviceInfoRequest
        );
        assert_eq!(
            physical.frame,
            Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request))
        );
    }

    #[test]
    fn request_options_have_exact_recovered_field_numbers() {
        let encoded = encode_logi_conn_inner_frame(&request()).unwrap();
        assert_eq!(
            hex::encode(encoded),
            "08011219080112037376631a01aa201028904e38015206080110021803"
        );
    }

    #[test]
    fn hyperos_request_without_optional_private_data_roundtrips() {
        let frame = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: "00150323".into(),
            private_data: Vec::new(),
            trust_level: 16,
            timeout: 10_000,
            request_conn_type: 128,
            field7_enabled: true,
            options: Vec::new(),
        });
        let encoded = encode_logi_conn_inner_frame(&frame).unwrap();
        assert_eq!(
            hex::encode(&encoded),
            "0801121412083030313530333233201028904e3080013801"
        );
        assert_eq!(decode_logi_conn_inner_frame(&encoded).unwrap(), frame);
    }

    #[test]
    fn logical_inner_roundtrips_strictly() {
        for frame in [
            request(),
            response_inner_frame(LogiConnResponseFrame {
                status: 0,
                private_data: vec![1, 2, 3],
                field3_enabled: true,
                tunnel_capacity: None,
                description: String::new(),
            }),
            response_ack_inner_frame(LogiConnResponseAckFrame {
                status: 0,
                private_data: Vec::new(),
                first_sequence: 0,
                options: None,
            }),
            disconnect_inner_frame(LogiConnDisconnectFrame {
                status: 4,
                reason: String::new(),
            }),
            sync_info(),
        ] {
            let encoded = encode_logi_conn_inner_frame(&frame).unwrap();
            assert_eq!(decode_logi_conn_inner_frame(&encoded).unwrap(), frame);
        }
    }

    #[test]
    fn encryption_rule_matches_native_is_need_encrypt_frame() {
        assert!(LogiConnInnerType::Request.needs_d2d_encryption());
        assert!(LogiConnInnerType::Response.needs_d2d_encryption());
        assert!(LogiConnInnerType::ResponseAck.needs_d2d_encryption());
        assert!(!LogiConnInnerType::Disconnect.needs_d2d_encryption());
        assert!(!LogiConnInnerType::SyncInfo.needs_d2d_encryption());
        assert!(!LogiConnInnerType::AuthHandshake.needs_d2d_encryption());
    }

    #[test]
    fn miconnect_logical_frame_roundtrips() {
        let inner = encode_logi_conn_inner_frame(&request()).unwrap();
        let encoded = build_miconnect_logical_frame(3, 9, 0x1234, true, &inner).unwrap();
        let decoded = decode_miconnect_frame(&encoded).unwrap();
        let logical = &decoded.frame_v0.unwrap().logi_conn_frames[0];
        assert_eq!(logical.local_id, 3);
        assert_eq!(logical.remote_id, 9);
        assert_eq!(logical.logi_conn_id, 0x1234);
        assert!(logical.encrypt);
        assert_eq!(logical.data, inner);
    }

    #[test]
    fn protobuf_overhead_changes_with_varint_width() {
        let short = build_miconnect_logical_frame(1, 2, 1, false, b"x").unwrap();
        let wide = build_miconnect_logical_frame(1, 2, u32::MAX, false, b"x").unwrap();
        assert_eq!(wide.len() - short.len(), 4);
    }

    #[test]
    fn setup_may_use_zero_byte_ids_but_not_zero_connection_id() {
        assert!(build_miconnect_logical_frame(0, 0, 1, false, b"x").is_ok());
        assert!(build_miconnect_logical_frame(1, 1, 0, false, b"x").is_err());
    }

    #[test]
    fn physical_reuse_envelope_is_exact_remote_id_prefix() {
        let encoded = encode_phys_reuse_payload(0x2a, b"payload").unwrap();
        assert_eq!(encoded, b"\x2apayload");
        let (local_id, user_data) = decode_phys_reuse_payload(&encoded).unwrap();
        assert_eq!(local_id, 0x2a);
        assert_eq!(user_data, b"payload");
    }

    #[test]
    fn physical_reuse_v2_envelope_carries_encryption_marker() {
        let encrypted = encode_phys_reuse_payload_v2(0x2a, true, b"ciphertext").unwrap();
        assert_eq!(encrypted, b"\x2a\x01ciphertext");
        let (local_id, is_encrypted, user_data) = decode_phys_reuse_payload_v2(&encrypted).unwrap();
        assert_eq!(local_id, 0x2a);
        assert!(is_encrypted);
        assert_eq!(user_data, b"ciphertext");

        let plaintext = encode_phys_reuse_payload_v2(0x2a, false, b"payload").unwrap();
        let (_, is_encrypted, user_data) = decode_phys_reuse_payload_v2(&plaintext).unwrap();
        assert!(!is_encrypted);
        assert_eq!(user_data, b"payload");
    }

    #[test]
    fn physical_reuse_v2_rejects_invalid_prefixes() {
        assert!(encode_phys_reuse_payload_v2(0, true, b"x").is_err());
        assert!(encode_phys_reuse_payload_v2(1, true, b"").is_err());
        assert!(decode_phys_reuse_payload_v2(&[]).is_err());
        assert!(decode_phys_reuse_payload_v2(&[1, 1]).is_err());
        assert!(decode_phys_reuse_payload_v2(&[0, 1, 2]).is_err());
        assert!(decode_phys_reuse_payload_v2(&[1, 2, 3]).is_err());
    }

    #[test]
    fn physical_reuse_rejects_unroutable_or_empty_data() {
        assert!(encode_phys_reuse_payload(0, b"x").is_err());
        assert!(encode_phys_reuse_payload(1, b"").is_err());
        assert!(decode_phys_reuse_payload(&[]).is_err());
        assert!(decode_phys_reuse_payload(&[0]).is_err());
        assert!(decode_phys_reuse_payload(&[1]).is_err());
    }

    #[test]
    fn mismatched_type_and_oneof_is_rejected() {
        let bad = LogiConnInnerFrame {
            frame_type: LogiConnInnerType::Response as i32,
            frame: Some(logi_conn_inner_frame::Frame::Request(
                LogiConnRequestFrame {
                    further_confirm: false,
                    service_name: "svc".into(),
                    private_data: vec![1],
                    trust_level: 0x10,
                    timeout: 10_000,
                    request_conn_type: 0,
                    field7_enabled: true,
                    options: Vec::new(),
                },
            )),
            upgrade: None,
        };
        assert!(encode_logi_conn_inner_frame(&bad).is_err());
    }

    #[test]
    fn auth_handshake_wire_shape_is_exact() {
        let frame = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 12,
            data: vec![0xaa, 0xbb],
        });
        let encoded = encode_logi_conn_inner_frame(&frame).unwrap();
        assert_eq!(
            encoded,
            [0x08, 0x06, 0x3a, 0x06, 0x08, 0x0c, 0x12, 0x02, 0xaa, 0xbb]
        );
        assert_eq!(decode_logi_conn_inner_frame(&encoded).unwrap(), frame);
    }

    #[test]
    fn auth_handshake_rejects_zero_index_empty_or_oversized_data() {
        let zero_index = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 0,
            data: vec![1],
        });
        assert!(encode_logi_conn_inner_frame(&zero_index).is_err());

        let empty = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 1,
            data: Vec::new(),
        });
        assert!(encode_logi_conn_inner_frame(&empty).is_err());

        let oversized = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 1,
            data: vec![0; MAX_LOGI_CONN_PRIVATE_DATA_LEN + 1],
        });
        assert!(encode_logi_conn_inner_frame(&oversized).is_err());

        assert!(decode_logi_conn_inner_frame(&[0x08, 0x06, 0x3a, 0x00]).is_err());
    }

    #[test]
    fn noncanonical_varints_are_rejected() {
        // Explicitly encoding enum value zero is non-canonical and semantically
        // invalid, even though permissive protobuf decoders accept it.
        assert!(decode_logi_conn_inner_frame(&[0x08, 0x00]).is_err());
    }

    #[test]
    fn invalid_physical_shapes_and_out_of_range_byte_ids_are_rejected() {
        assert!(build_miconnect_physical_sync_request(0, physical_sync_request()).is_err());

        let mixed = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: vec![LogiConnFrame {
                    local_id: 1,
                    remote_id: 1,
                    logi_conn_id: 1,
                    encrypt: false,
                    data: vec![1],
                }],
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 1,
                    frame_type: PhysConnFrameType::SyncDeviceInfoRequest as i32,
                    frame: Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(
                        physical_sync_request(),
                    )),
                }),
            }),
        };
        assert!(encode_checked_miconnect_frame(&mixed).is_err());

        let mismatched = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: Vec::new(),
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 1,
                    frame_type: PhysConnFrameType::SyncDeviceInfoResponse as i32,
                    frame: Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(
                        physical_sync_request(),
                    )),
                }),
            }),
        };
        assert!(encode_checked_miconnect_frame(&mismatched).is_err());

        let network_update = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: Vec::new(),
                phys_conn_frame: Some(PhysConnFrame {
                    phys_conn_id: 1,
                    frame_type: PhysConnFrameType::UpdateNetworkInfo as i32,
                    frame: Some(phys_conn_frame::Frame::UpdateNetworkInfo(
                        UnsupportedPhysConnFrameBody {},
                    )),
                }),
            }),
        };
        assert!(encode_checked_miconnect_frame(&network_update).is_ok());

        let bad_id = MiConnectFrame {
            version: MiConnectVersion::V0 as i32,
            frame_v0: Some(V0Frame {
                logi_conn_frames: vec![LogiConnFrame {
                    local_id: 256,
                    remote_id: 1,
                    logi_conn_id: 1,
                    encrypt: false,
                    data: vec![1],
                }],
                phys_conn_frame: None,
            }),
        }
        .encode_to_vec();
        assert!(decode_miconnect_frame(&bad_id).is_err());
    }

    #[test]
    fn uid_feature_matches_native_double_hash_shape() {
        let challenge = [0x31; SYNC_INFO_UID_FEATURE_LEN];
        let feature =
            UidFeatureInfo::for_account_uid_with_challenge("123456789", challenge).unwrap();
        let account_digest = Sha256::digest(b"123456789");
        let mut expected = Sha256::new();
        expected.update(challenge);
        expected.update(account_digest);

        assert_eq!(feature.field1_unknown, challenge);
        assert_eq!(feature.uid_hash, expected.finalize().as_slice());
        assert!(feature.matches_account_uid("123456789"));
        assert!(!feature.matches_account_uid("987654321"));
    }

    #[test]
    fn sync_info_accepts_legacy_or_embedded_auth_bootstrap() {
        let legacy = sync_info();
        let encoded = encode_logi_conn_inner_frame(&legacy).unwrap();
        assert_eq!(decode_logi_conn_inner_frame(&encoded).unwrap(), legacy);

        let mut reciprocal = embedded_auth_sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = reciprocal.frame.as_mut() else {
            unreachable!()
        };
        sync.service_name.clear();
        sync.field8_unknown.clear();
        let encoded = encode_logi_conn_inner_frame(&reciprocal).unwrap();
        assert_eq!(decode_logi_conn_inner_frame(&encoded).unwrap(), reciprocal);

        let embedded = embedded_auth_sync_info();
        let encoded = encode_logi_conn_inner_frame(&embedded).unwrap();
        let decoded = decode_logi_conn_inner_frame(&encoded).unwrap();
        assert_eq!(decoded, embedded);
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = decoded.frame.as_ref() else {
            unreachable!()
        };
        let nested = decode_sync_info_embedded_frame(sync).unwrap().unwrap();
        assert_eq!(
            LogiConnInnerType::try_from(nested.frame_type).unwrap(),
            LogiConnInnerType::AuthHandshake
        );
    }

    #[test]
    fn sync_info_rejects_incomplete_or_invalid_bootstrap() {
        let mut bad = sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = bad.frame.as_mut() else {
            unreachable!()
        };
        sync.uid_feature.as_mut().unwrap().uid_hash.pop();
        assert!(encode_logi_conn_inner_frame(&bad).is_err());

        let mut bad = sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = bad.frame.as_mut() else {
            unreachable!()
        };
        sync.encrypted_cred.clear();
        assert!(encode_logi_conn_inner_frame(&bad).is_err());

        let mut quick = embedded_auth_sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = quick.frame.as_mut() else {
            unreachable!()
        };
        sync.device_key = 7;
        sync.encrypted_cred = vec![0x66; 143];
        sync.field8_unknown = vec![0x77; 52];
        let encoded = encode_logi_conn_inner_frame(&quick).unwrap();
        let decoded = decode_logi_conn_inner_frame(&encoded).unwrap();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = decoded.frame.as_ref() else {
            unreachable!()
        };
        assert!(decode_sync_info_embedded_frame(sync).unwrap().is_none());

        let mut bad = embedded_auth_sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = bad.frame.as_mut() else {
            unreachable!()
        };
        sync.field8_unknown = encode_logi_conn_inner_frame(&request()).unwrap();
        assert!(encode_logi_conn_inner_frame(&bad).is_err());

        let mut bad = embedded_auth_sync_info();
        let Some(logi_conn_inner_frame::Frame::SyncInfo(sync)) = bad.frame.as_mut() else {
            unreachable!()
        };
        sync.field8_unknown.push(0);
        assert!(encode_logi_conn_inner_frame(&bad).is_err());
    }

    #[test]
    fn confirmed_trans_data_types_are_exact_and_strict() {
        assert_eq!(ConfirmedTransDataType::PhysicalProtocol as u8, 1);
        assert_eq!(ConfirmedTransDataType::LogicalProtocol as u8, 2);
        assert_eq!(ConfirmedTransDataType::LogicalPayload as u8, 4);
        assert_eq!(ConfirmedTransDataType::LogicalPayloadV2 as u8, 5);
        assert_eq!(
            ConfirmedTransDataType::try_from(1).unwrap(),
            ConfirmedTransDataType::PhysicalProtocol
        );
        assert_eq!(
            ConfirmedTransDataType::try_from(2).unwrap(),
            ConfirmedTransDataType::LogicalProtocol
        );
        assert_eq!(
            ConfirmedTransDataType::try_from(4).unwrap(),
            ConfirmedTransDataType::LogicalPayload
        );
        assert_eq!(
            ConfirmedTransDataType::try_from(5).unwrap(),
            ConfirmedTransDataType::LogicalPayloadV2
        );
        assert!(ConfirmedTransDataType::try_from(0).is_err());
        assert!(ConfirmedTransDataType::try_from(3).is_err());
        assert!(ConfirmedTransDataType::try_from(6).is_err());
    }

}
